//! Plugin sandbox documents hosted by the native shell.
//!
//! The MCP App / Gen UI / extension-view sandbox is an iframe whose document is
//! served by this module through the `witcode-sandbox` custom protocol instead of
//! Electron's `<webview>` guest:
//!
//! - `/<sandbox>/<id>/shell?init=<n>` — trusted relay shell. It embeds the
//!   plugin document in a sandboxed iframe and relays raw JSON-RPC between that
//!   iframe and the host renderer over a `MessageChannel`.
//! - `/<sandbox>/<id>/content?init=<n>` — the plugin HTML exactly as registered,
//!   with the effective CSP and `Permissions-Policy` response headers.
//!
//! Registrations are owned by the window that created them, carry a monotonic
//! `initId` and are released explicitly (`witcode_sandbox_release_content`) or on
//! window destruction. The registry is bounded; when full it fails closed
//! instead of silently evicting a live page.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tauri::http::{HeaderName, HeaderValue, Method, Request, Response, StatusCode};
use tauri::{Manager, State, WebviewWindow, Window, WindowEvent};

use crate::PLUGIN_SANDBOX_SCHEME;

pub const SANDBOX_MAX_DOCUMENTS: usize = 64;
pub const SANDBOX_MAX_HTML_BYTES: usize = 16 * 1024 * 1024;
pub const SANDBOX_DOCUMENT_TTL: Duration = Duration::from_secs(2 * 60 * 60);
pub const SANDBOX_ID_MAX_CHARS: usize = 128;

/// Permissions the MCP Apps contract allows a resource to declare, in the
/// canonical order used for the iframe `allow` attribute.
pub const SANDBOX_PERMISSIONS: [&str; 4] =
    ["camera", "microphone", "geolocation", "clipboardWrite"];

const ALLOW_TOKENS: [&str; 4] = ["camera", "microphone", "geolocation", "clipboard-write"];

/// Fixed CSP for the relay shell: it may run its inline script and frame the
/// same-origin content document, nothing else.
const SHELL_CSP: &str = "default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; frame-src 'self' http://witcode-sandbox.localhost witcode-sandbox://localhost; base-uri 'none'; form-action 'none'; object-src 'none'";

/// CSP / relaxations supplied with a sandbox registration (resource-level
/// `_meta["witcode/csp"]` merged by the host bridge already).
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SandboxCspInput {
    #[serde(default)]
    pub connect_domains: Vec<String>,
    #[serde(default)]
    pub resource_domains: Vec<String>,
    #[serde(default)]
    pub frame_domains: Vec<String>,
    #[serde(default)]
    pub base_uri_domains: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SandboxCspRelaxationsInput {
    #[serde(default)]
    pub unsafe_eval: bool,
    #[serde(default)]
    pub wasm_unsafe_eval: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SandboxContentInfo {
    pub sandbox_id: String,
    pub init_id: u64,
    pub shell_url: String,
}

struct SandboxDocument {
    owner_web_contents_id: i64,
    init_id: u64,
    html: Vec<u8>,
    csp_header: String,
    permissions: Vec<String>,
    created_at: Instant,
}

/// Bounded, owner-scoped registry of sandbox documents.
#[derive(Default)]
pub struct SandboxDocumentStore {
    documents: Mutex<HashMap<String, SandboxDocument>>,
    next_init_id: AtomicU64,
}

impl std::fmt::Debug for SandboxDocumentStore {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SandboxDocumentStore")
            .field("documents", &self.document_count())
            .finish()
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Stable, non-zero renderer id derived from the window label.
///
/// Electron uses the guest window id; the Tauri renderer is the owner, so a
/// deterministic hash of its window label gives the same "same window" checks
/// without introducing a second identity source.
pub fn owner_web_contents_id(window_label: &str) -> i64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in window_label.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    let value = (hash & 0x7fff_ffff) as i64;
    if value == 0 {
        1
    } else {
        value
    }
}

pub fn is_valid_sandbox_id(value: &str) -> bool {
    if value.is_empty() || value.len() > SANDBOX_ID_MAX_CHARS {
        return false;
    }
    let mut chars = value.chars();
    match chars.next() {
        Some(first) if first.is_ascii_alphanumeric() => {}
        _ => return false,
    }
    value
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.' | '-'))
}

fn validate_domain(raw: &str) -> Result<String, String> {
    let domain = raw.trim();
    if domain.is_empty() {
        return Err("sandbox CSP domains must not be empty".to_owned());
    }
    if domain.chars().count() > 2048 {
        return Err("sandbox CSP domain is too long".to_owned());
    }
    if !domain.chars().all(|ch| {
        ch.is_ascii_alphanumeric() || matches!(ch, '*' | '.' | ':' | '/' | '_' | '-' | '[' | ']')
    }) {
        return Err(format!("invalid sandbox CSP domain: {domain}"));
    }
    Ok(domain.to_owned())
}

fn validate_domains(raw: &[String], label: &str) -> Result<Vec<String>, String> {
    raw.iter()
        .map(|value| validate_domain(value).map_err(|error| format!("{label}: {error}")))
        .collect()
}

fn normalize_permissions(raw: &[String]) -> Result<Vec<String>, String> {
    for permission in raw {
        if !SANDBOX_PERMISSIONS.contains(&permission.as_str()) {
            return Err(format!("unsupported sandbox permission: {permission}"));
        }
    }
    let mut normalized = Vec::new();
    for permission in SANDBOX_PERMISSIONS {
        if raw.iter().any(|value| value.as_str() == permission) {
            normalized.push(permission.to_owned());
        }
    }
    Ok(normalized)
}

fn allow_tokens(permissions: &[String]) -> Vec<&'static str> {
    let mut tokens = Vec::new();
    for (index, permission) in SANDBOX_PERMISSIONS.iter().enumerate() {
        if permissions
            .iter()
            .any(|value| value.as_str() == *permission)
        {
            tokens.push(ALLOW_TOKENS[index]);
        }
    }
    tokens
}

/// Builds the effective CSP header for a plugin document.
pub fn build_content_csp(
    csp: &SandboxCspInput,
    relaxations: &SandboxCspRelaxationsInput,
) -> Result<String, String> {
    let connect = validate_domains(&csp.connect_domains, "connectDomains")?;
    let resource = validate_domains(&csp.resource_domains, "resourceDomains")?;
    let frame = validate_domains(&csp.frame_domains, "frameDomains")?;
    let base = validate_domains(&csp.base_uri_domains, "baseUriDomains")?;

    let mut script = vec!["'self'".to_owned(), "'unsafe-inline'".to_owned()];
    if relaxations.unsafe_eval {
        script.push("'unsafe-eval'".to_owned());
    }
    if relaxations.wasm_unsafe_eval {
        script.push("'wasm-unsafe-eval'".to_owned());
    }
    script.extend(resource.iter().cloned());

    let mut style = vec!["'self'".to_owned(), "'unsafe-inline'".to_owned()];
    style.extend(resource.iter().cloned());

    let mut img = vec!["'self'".to_owned(), "data:".to_owned(), "blob:".to_owned()];
    img.extend(resource.iter().cloned());

    let mut font = vec!["'self'".to_owned(), "data:".to_owned()];
    font.extend(resource.iter().cloned());

    let mut media = vec!["'self'".to_owned(), "data:".to_owned(), "blob:".to_owned()];
    media.extend(resource.iter().cloned());

    let mut worker = vec!["'self'".to_owned(), "blob:".to_owned()];
    worker.extend(resource.iter().cloned());

    let mut connect_src = vec!["'self'".to_owned()];
    connect_src.extend(connect);

    let mut frame_src = vec!["'self'".to_owned()];
    frame_src.extend(frame);

    let mut base_uri = vec!["'self'".to_owned()];
    base_uri.extend(base);

    Ok([
        "default-src 'self'".to_owned(),
        format!("script-src {}", script.join(" ")),
        format!("style-src {}", style.join(" ")),
        format!("img-src {}", img.join(" ")),
        format!("font-src {}", font.join(" ")),
        format!("media-src {}", media.join(" ")),
        format!("worker-src {}", worker.join(" ")),
        format!("connect-src {}", connect_src.join(" ")),
        format!("frame-src {}", frame_src.join(" ")),
        format!("base-uri {}", base_uri.join(" ")),
        "form-action 'self'".to_owned(),
        "object-src 'none'".to_owned(),
    ]
    .join("; "))
}

fn permissions_policy(permissions: &[String]) -> String {
    SANDBOX_PERMISSIONS
        .iter()
        .zip(ALLOW_TOKENS.iter())
        .map(|(permission, token)| {
            if permissions.iter().any(|value| value == permission) {
                format!("{token}=(self)")
            } else {
                format!("{token}=()")
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn shell_url(sandbox_id: &str, init_id: u64) -> String {
    if cfg!(windows) {
        format!("http://witcode-sandbox.localhost/sandbox/{sandbox_id}/shell?init={init_id}")
    } else {
        format!("witcode-sandbox://localhost/sandbox/{sandbox_id}/shell?init={init_id}")
    }
}

impl SandboxDocumentStore {
    pub fn new() -> Self {
        Self::default()
    }

    fn prune_expired(documents: &mut HashMap<String, SandboxDocument>) {
        let ttl = SANDBOX_DOCUMENT_TTL;
        documents.retain(|_, document| document.created_at.elapsed() < ttl);
    }

    /// Registers one plugin document and returns the relay shell URL.
    pub fn register(
        &self,
        owner_web_contents_id: i64,
        sandbox_id: &str,
        html: String,
        csp: Option<&SandboxCspInput>,
        relaxations: Option<&SandboxCspRelaxationsInput>,
        permissions: &[String],
    ) -> Result<SandboxContentInfo, String> {
        if !is_valid_sandbox_id(sandbox_id) {
            return Err(format!("invalid sandbox id: {sandbox_id}"));
        }
        if html.is_empty() {
            return Err("sandbox html must not be empty".to_owned());
        }
        if html.len() > SANDBOX_MAX_HTML_BYTES {
            return Err(format!(
                "sandbox html is too large ({} bytes, cap {SANDBOX_MAX_HTML_BYTES})",
                html.len()
            ));
        }
        let default_csp = SandboxCspInput::default();
        let default_relaxations = SandboxCspRelaxationsInput::default();
        let csp_header = build_content_csp(
            csp.unwrap_or(&default_csp),
            relaxations.unwrap_or(&default_relaxations),
        )?;
        let permissions = normalize_permissions(permissions)?;

        let mut documents = lock(&self.documents);
        if let Some(existing) = documents.get(sandbox_id) {
            if existing.owner_web_contents_id != owner_web_contents_id {
                return Err("sandbox id is owned by another window".to_owned());
            }
        } else {
            if documents.len() >= SANDBOX_MAX_DOCUMENTS {
                Self::prune_expired(&mut documents);
            }
            if documents.len() >= SANDBOX_MAX_DOCUMENTS {
                return Err(format!(
                    "sandbox document capacity reached ({SANDBOX_MAX_DOCUMENTS}); release an unused page first"
                ));
            }
        }
        let init_id = self.next_init_id.fetch_add(1, Ordering::SeqCst) + 1;
        documents.insert(
            sandbox_id.to_owned(),
            SandboxDocument {
                owner_web_contents_id,
                init_id,
                html: html.into_bytes(),
                csp_header,
                permissions,
                created_at: Instant::now(),
            },
        );
        Ok(SandboxContentInfo {
            sandbox_id: sandbox_id.to_owned(),
            init_id,
            shell_url: shell_url(sandbox_id, init_id),
        })
    }

    /// Releases a registration. A stale `init_id` (older than the current
    /// registration for the same sandbox id) is ignored.
    pub fn release(
        &self,
        owner_web_contents_id: i64,
        sandbox_id: &str,
        init_id: Option<u64>,
    ) -> bool {
        let mut documents = lock(&self.documents);
        let Some(document) = documents.get(sandbox_id) else {
            return false;
        };
        if document.owner_web_contents_id != owner_web_contents_id {
            return false;
        }
        if let Some(init_id) = init_id {
            if document.init_id > init_id {
                return false;
            }
        }
        documents.remove(sandbox_id).is_some()
    }

    pub fn clear_owner(&self, owner_web_contents_id: i64) {
        lock(&self.documents)
            .retain(|_, document| document.owner_web_contents_id != owner_web_contents_id);
    }

    pub fn document_count(&self) -> usize {
        lock(&self.documents).len()
    }

    fn shell_snapshot(&self, sandbox_id: &str, init_id: u64) -> Option<Vec<String>> {
        let documents = lock(&self.documents);
        let document = documents.get(sandbox_id)?;
        if document.init_id != init_id {
            return None;
        }
        Some(document.permissions.clone())
    }

    fn content_snapshot(
        &self,
        sandbox_id: &str,
        init_id: u64,
    ) -> Option<(Vec<u8>, String, Vec<String>)> {
        let documents = lock(&self.documents);
        let document = documents.get(sandbox_id)?;
        if document.init_id != init_id {
            return None;
        }
        Some((
            document.html.clone(),
            document.csp_header.clone(),
            document.permissions.clone(),
        ))
    }
}

fn set_header(response: &mut Response<Vec<u8>>, name: &'static str, value: &str) {
    let Ok(name) = HeaderName::from_bytes(name.as_bytes()) else {
        return;
    };
    if let Ok(value) = HeaderValue::from_str(value) {
        response.headers_mut().insert(name, value);
    }
}

fn html_response(body: Vec<u8>, csp: &str) -> Response<Vec<u8>> {
    let mut response = Response::new(body);
    *response.status_mut() = StatusCode::OK;
    set_header(&mut response, "content-type", "text/html; charset=utf-8");
    set_header(&mut response, "cache-control", "no-store");
    set_header(&mut response, "x-content-type-options", "nosniff");
    set_header(&mut response, "referrer-policy", "no-referrer");
    set_header(&mut response, "content-security-policy", csp);
    response
}

fn error_response(status: StatusCode, message: &str) -> Response<Vec<u8>> {
    let mut response = Response::new(message.as_bytes().to_vec());
    *response.status_mut() = status;
    set_header(&mut response, "content-type", "text/plain; charset=utf-8");
    set_header(&mut response, "cache-control", "no-store");
    set_header(&mut response, "x-content-type-options", "nosniff");
    response
}

fn parse_init(query: Option<&str>) -> Option<u64> {
    let query = query?;
    for pair in query.split('&') {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        if key == "init" {
            return value.parse::<u64>().ok();
        }
    }
    None
}

fn shell_html(allow: &[&'static str]) -> String {
    let allow_attr = if allow.is_empty() {
        String::new()
    } else {
        format!(" allow=\"{}\"", allow.join("; "))
    };
    SANDBOX_SHELL_HTML.replace("__WITCODE_ALLOW_ATTR__", &allow_attr)
}

/// Handles one `witcode-sandbox` protocol request.
pub fn handle_sandbox_request(
    store: &SandboxDocumentStore,
    request: &Request<Vec<u8>>,
) -> Response<Vec<u8>> {
    if request.method() != Method::GET {
        return error_response(StatusCode::METHOD_NOT_ALLOWED, "method not allowed");
    }
    let uri = request.uri();
    let Some(rest) = uri.path().strip_prefix("/sandbox/") else {
        return error_response(StatusCode::NOT_FOUND, "sandbox document not found");
    };
    let parts: Vec<&str> = rest.split('/').collect();
    let (sandbox_id, asset) = match parts.as_slice() {
        [sandbox_id, "shell"] => (*sandbox_id, "shell"),
        [sandbox_id, "content"] => (*sandbox_id, "content"),
        _ => {
            return error_response(StatusCode::NOT_FOUND, "sandbox document not found");
        }
    };
    if !is_valid_sandbox_id(sandbox_id) {
        return error_response(StatusCode::NOT_FOUND, "sandbox document not found");
    }
    let Some(init_id) = parse_init(uri.query()) else {
        return error_response(StatusCode::NOT_FOUND, "sandbox document not found");
    };

    match asset {
        "shell" => {
            let Some(permissions) = store.shell_snapshot(sandbox_id, init_id) else {
                return error_response(StatusCode::NOT_FOUND, "sandbox document not found");
            };
            let allow = allow_tokens(&permissions);
            html_response(shell_html(&allow).into_bytes(), SHELL_CSP)
        }
        _ => {
            let Some((html, csp, permissions)) = store.content_snapshot(sandbox_id, init_id) else {
                return error_response(StatusCode::NOT_FOUND, "sandbox document not found");
            };
            let mut response = html_response(html, &csp);
            set_header(
                &mut response,
                "permissions-policy",
                &permissions_policy(&permissions),
            );
            response
        }
    }
}

/// Registers the `witcode-sandbox://` scheme on the Tauri builder.
pub fn attach_sandbox_protocol<R: tauri::Runtime>(
    builder: tauri::Builder<R>,
    store: Arc<SandboxDocumentStore>,
) -> tauri::Builder<R> {
    builder.register_uri_scheme_protocol(PLUGIN_SANDBOX_SCHEME, move |_ctx, request| {
        handle_sandbox_request(&store, &request)
    })
}

/// Returns the stable owner id of the calling window's renderer.
#[tauri::command]
pub fn witcode_sandbox_owner(window: WebviewWindow) -> i64 {
    owner_web_contents_id(window.label())
}

/// Registers one sandbox document for the calling window.
#[tauri::command]
pub fn witcode_sandbox_register_content(
    window: WebviewWindow,
    store: State<'_, Arc<SandboxDocumentStore>>,
    sandbox_id: String,
    html: String,
    csp: Option<SandboxCspInput>,
    csp_relaxations: Option<SandboxCspRelaxationsInput>,
    permissions: Option<Vec<String>>,
) -> Result<SandboxContentInfo, String> {
    store.register(
        owner_web_contents_id(window.label()),
        &sandbox_id,
        html,
        csp.as_ref(),
        csp_relaxations.as_ref(),
        permissions.as_deref().unwrap_or_default(),
    )
}

/// Releases a sandbox document registration owned by the calling window.
#[tauri::command]
pub fn witcode_sandbox_release_content(
    window: WebviewWindow,
    store: State<'_, Arc<SandboxDocumentStore>>,
    sandbox_id: String,
    init_id: Option<u64>,
) -> Result<bool, String> {
    Ok(store.release(owner_web_contents_id(window.label()), &sandbox_id, init_id))
}

/// Window teardown hook. Must be called from `on_window_event`.
pub fn handle_window_event<R: tauri::Runtime>(window: &Window<R>, event: &WindowEvent) {
    if matches!(event, WindowEvent::Destroyed) {
        if let Some(store) = window.app_handle().try_state::<Arc<SandboxDocumentStore>>() {
            store.clear_owner(owner_web_contents_id(window.label()));
        }
    }
}

/// Trusted relay shell. The only dynamic value is the inner iframe `allow`
/// attribute, injected at `__WITCODE_ALLOW_ATTR__`.
const SANDBOX_SHELL_HTML: &str = r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>Plugin sandbox</title>
<style>html,body{margin:0;padding:0;width:100%;height:100%;background:transparent;overflow:hidden}#witcode-plugin-frame{display:block;width:100%;height:100%;border:0;background:transparent}</style>
</head>
<body>
<iframe id="witcode-plugin-frame" title="Plugin UI" sandbox="allow-scripts allow-forms allow-popups allow-modals allow-pointer-lock"__WITCODE_ALLOW_ATTR__></iframe>
<script>
(function () {
  "use strict";
  var CHANNEL = "witcode-sandbox";
  var path = location.pathname;
  var params = new URLSearchParams(location.search);
  var sandboxId = path.split("/")[2] || "";
  var initId = Number(params.get("init") || "0");
  var frame = document.getElementById("witcode-plugin-frame");
  var hostWindow = window.parent;
  var port = null;
  var frameReady = false;
  var loadedOnce = false;
  var fromFrame = [];
  var toFrame = [];

  function post(type, extra) {
    var message = { channel: CHANNEL, type: type, sandboxId: sandboxId, initId: initId };
    if (extra) {
      for (var key in extra) {
        if (Object.prototype.hasOwnProperty.call(extra, key)) message[key] = extra[key];
      }
    }
    hostWindow.postMessage(message, "*");
  }

  function forwardToHost(data) {
    if (port) {
      try { port.postMessage(data); } catch (_error) {}
      return;
    }
    if (fromFrame.length < 256) fromFrame.push(data);
  }

  function forwardToFrame(data) {
    if (!frameReady || !frame.contentWindow) {
      if (toFrame.length < 256) toFrame.push(data);
      return;
    }
    try { frame.contentWindow.postMessage(data, "*"); } catch (_error) {}
  }

  function flushToFrame() {
    var pending = toFrame.splice(0, toFrame.length);
    for (var index = 0; index < pending.length; index += 1) {
      try { frame.contentWindow.postMessage(pending[index], "*"); } catch (_error) {}
    }
  }

  function flushToHost() {
    if (!port) return;
    var pending = fromFrame.splice(0, fromFrame.length);
    for (var index = 0; index < pending.length; index += 1) {
      try { port.postMessage(pending[index]); } catch (_error) {}
    }
  }

  window.addEventListener("message", function (event) {
    if (event.source === frame.contentWindow) {
      forwardToHost(event.data);
      return;
    }
    if (event.source !== hostWindow) return;
    var data = event.data;
    if (!data || typeof data !== "object" || data.channel !== CHANNEL) return;
    if (data.type === "connect" && event.ports && event.ports.length > 0) {
      if (port) return;
      port = event.ports[0];
      port.onmessage = function (messageEvent) { forwardToFrame(messageEvent.data); };
      if (typeof port.start === "function") port.start();
      flushToHost();
      post("port-connected");
    }
  });

  frame.addEventListener("load", function () {
    frameReady = true;
    if (loadedOnce) post("plugin-reload");
    loadedOnce = true;
    flushToFrame();
    post("plugin-load");
  });

  frame.addEventListener("error", function () {
    post("content-error", { message: "sandbox content failed to load" });
  });

  var contentUrl = path.replace(/\/shell$/, "/content") + location.search;
  frame.src = contentUrl;
  post("ready");
})();
</script>
</body>
</html>
"#;

#[cfg(test)]
mod tests {
    use super::*;

    fn get(uri: &str) -> Request<Vec<u8>> {
        Request::builder()
            .method("GET")
            .uri(uri)
            .body(Vec::new())
            .expect("request")
    }

    fn header<'a>(response: &'a Response<Vec<u8>>, name: &str) -> &'a str {
        response
            .headers()
            .get(name)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("")
    }

    fn register(store: &SandboxDocumentStore, id: &str) -> SandboxContentInfo {
        store
            .register(
                7,
                id,
                "<!doctype html><title>plugin</title>".to_owned(),
                None,
                None,
                &[],
            )
            .expect("register")
    }

    #[test]
    fn owner_ids_are_stable_non_zero_and_distinct() {
        let main = owner_web_contents_id("main");
        assert_eq!(main, owner_web_contents_id("main"));
        assert!(main > 0);
        assert_ne!(main, owner_web_contents_id("secondary"));
    }

    #[test]
    fn sandbox_ids_match_the_registry_pattern() {
        assert!(is_valid_sandbox_id("sandbox-1"));
        assert!(is_valid_sandbox_id("a"));
        assert!(is_valid_sandbox_id("A_.-9"));
        assert!(!is_valid_sandbox_id(""));
        assert!(!is_valid_sandbox_id("-leading"));
        assert!(!is_valid_sandbox_id(".leading"));
        assert!(!is_valid_sandbox_id("has space"));
        assert!(!is_valid_sandbox_id("has/slash"));
        assert!(!is_valid_sandbox_id("quote'"));
        assert!(!is_valid_sandbox_id(&"a".repeat(SANDBOX_ID_MAX_CHARS + 1)));
    }

    #[test]
    fn register_serve_and_release_round_trip() {
        let store = SandboxDocumentStore::new();
        let info = register(&store, "sandbox-1");
        assert_eq!(info.sandbox_id, "sandbox-1");
        assert!(info.init_id > 0);
        assert!(info.shell_url.contains("sandbox-1"));
        assert!(info.shell_url.contains(&format!("init={}", info.init_id)));

        let shell = handle_sandbox_request(
            &store,
            &get(&format!(
                "http://witcode-sandbox.localhost/sandbox/sandbox-1/shell?init={}",
                info.init_id
            )),
        );
        assert_eq!(shell.status(), StatusCode::OK);
        assert_eq!(header(&shell, "content-type"), "text/html; charset=utf-8");
        assert_eq!(header(&shell, "x-content-type-options"), "nosniff");
        assert!(header(&shell, "content-security-policy").contains("frame-src"));
        let body = String::from_utf8(shell.body().clone()).unwrap();
        assert!(body.contains("witcode-plugin-frame"));
        assert!(body.contains("/content"));

        let content = handle_sandbox_request(
            &store,
            &get(&format!(
                "http://witcode-sandbox.localhost/sandbox/sandbox-1/content?init={}",
                info.init_id
            )),
        );
        assert_eq!(content.status(), StatusCode::OK);
        assert_eq!(
            String::from_utf8(content.body().clone()).unwrap(),
            "<!doctype html><title>plugin</title>"
        );
        let csp = header(&content, "content-security-policy");
        assert!(csp.contains("default-src 'self'"));
        assert!(csp.contains("script-src 'self' 'unsafe-inline'"));
        assert!(csp.contains("object-src 'none'"));
        assert!(header(&content, "permissions-policy").contains("camera=()"));

        let stale = handle_sandbox_request(
            &store,
            &get(&format!(
                "http://witcode-sandbox.localhost/sandbox/sandbox-1/content?init={}",
                info.init_id + 1
            )),
        );
        assert_eq!(stale.status(), StatusCode::NOT_FOUND);
        let missing_init = handle_sandbox_request(
            &store,
            &get("http://witcode-sandbox.localhost/sandbox/sandbox-1/content"),
        );
        assert_eq!(missing_init.status(), StatusCode::NOT_FOUND);
        let unknown = handle_sandbox_request(
            &store,
            &get("http://witcode-sandbox.localhost/sandbox/unknown/content?init=1"),
        );
        assert_eq!(unknown.status(), StatusCode::NOT_FOUND);
        let post = Request::builder()
            .method("POST")
            .uri("http://witcode-sandbox.localhost/sandbox/sandbox-1/content?init=1")
            .body(Vec::new())
            .unwrap();
        assert_eq!(
            handle_sandbox_request(&store, &post).status(),
            StatusCode::METHOD_NOT_ALLOWED
        );

        assert!(!store.release(8, "sandbox-1", Some(info.init_id)));
        assert!(store.release(7, "sandbox-1", Some(info.init_id)));
        assert_eq!(store.document_count(), 0);
    }

    #[test]
    fn stale_release_does_not_kill_a_newer_registration() {
        let store = SandboxDocumentStore::new();
        let first = register(&store, "sandbox-1");
        let second = register(&store, "sandbox-1");
        assert!(second.init_id > first.init_id);
        assert!(!store.release(7, "sandbox-1", Some(first.init_id)));
        assert_eq!(store.document_count(), 1);
        assert!(store.release(7, "sandbox-1", Some(second.init_id)));
        assert_eq!(store.document_count(), 0);
        assert!(!store.release(7, "sandbox-1", None));
    }

    #[test]
    fn csp_domains_relaxations_and_permissions_are_rendered() {
        let store = SandboxDocumentStore::new();
        let csp = SandboxCspInput {
            connect_domains: vec!["https://api.example.com".to_owned()],
            resource_domains: vec!["https://cdn.example.com".to_owned()],
            frame_domains: vec!["https://frames.example.com".to_owned()],
            base_uri_domains: vec!["https://base.example.com".to_owned()],
        };
        let relaxations = SandboxCspRelaxationsInput {
            unsafe_eval: true,
            wasm_unsafe_eval: true,
        };
        let info = store
            .register(
                7,
                "sandbox-csp",
                "<title>csp</title>".to_owned(),
                Some(&csp),
                Some(&relaxations),
                &["camera".to_owned(), "clipboardWrite".to_owned()],
            )
            .unwrap();
        let content = handle_sandbox_request(
            &store,
            &get(&format!(
                "http://witcode-sandbox.localhost/sandbox/sandbox-csp/content?init={}",
                info.init_id
            )),
        );
        let header_value = header(&content, "content-security-policy");
        assert!(header_value.contains("connect-src 'self' https://api.example.com"));
        assert!(header_value.contains(
            "script-src 'self' 'unsafe-inline' 'unsafe-eval' 'wasm-unsafe-eval' https://cdn.example.com"
        ));
        assert!(header_value.contains("frame-src 'self' https://frames.example.com"));
        assert!(header_value.contains("base-uri 'self' https://base.example.com"));
        assert!(header_value.contains("img-src 'self' data: blob: https://cdn.example.com"));
        assert!(header_value.contains("worker-src 'self' blob: https://cdn.example.com"));
        let policy = header(&content, "permissions-policy");
        assert!(policy.contains("camera=(self)"));
        assert!(policy.contains("clipboard-write=(self)"));
        assert!(policy.contains("microphone=()"));

        let shell = handle_sandbox_request(
            &store,
            &get(&format!(
                "http://witcode-sandbox.localhost/sandbox/sandbox-csp/shell?init={}",
                info.init_id
            )),
        );
        let body = String::from_utf8(shell.body().clone()).unwrap();
        assert!(body.contains("allow=\"camera; clipboard-write\""));
    }

    #[test]
    fn csp_injection_and_unknown_permissions_are_rejected() {
        let store = SandboxDocumentStore::new();
        for domain in [
            "https://a.example; script-src *",
            "https://a.example 'unsafe-eval'",
            "https://a.example\nscript-src *",
            "",
        ] {
            let csp = SandboxCspInput {
                connect_domains: vec![domain.to_owned()],
                ..SandboxCspInput::default()
            };
            let error = store
                .register(
                    7,
                    "sandbox-bad",
                    "<p>x</p>".to_owned(),
                    Some(&csp),
                    None,
                    &[],
                )
                .expect_err("malicious domain must be rejected");
            assert!(error.contains("connectDomains") || error.contains("domain"));
        }
        let error = store
            .register(
                7,
                "sandbox-bad",
                "<p>x</p>".to_owned(),
                None,
                None,
                &["notAPermission".to_owned()],
            )
            .expect_err("unknown permission must be rejected");
        assert!(error.contains("unsupported sandbox permission"));
        assert_eq!(store.document_count(), 0);
    }

    #[test]
    fn owner_scope_capacity_and_size_limits_fail_closed() {
        let store = SandboxDocumentStore::new();
        for index in 0..SANDBOX_MAX_DOCUMENTS {
            store
                .register(
                    7,
                    &format!("sandbox-{index}"),
                    "<p>x</p>".to_owned(),
                    None,
                    None,
                    &[],
                )
                .unwrap();
        }
        let error = store
            .register(
                7,
                "sandbox-overflow",
                "<p>x</p>".to_owned(),
                None,
                None,
                &[],
            )
            .expect_err("capacity must fail closed");
        assert!(error.contains("capacity"));
        assert_eq!(store.document_count(), SANDBOX_MAX_DOCUMENTS);

        store.clear_owner(7);
        assert_eq!(store.document_count(), 0);
        assert!(store
            .register(7, "sandbox-a", "<p>a</p>".to_owned(), None, None, &[])
            .is_ok());
        assert!(store
            .register(8, "sandbox-a", "<p>b</p>".to_owned(), None, None, &[])
            .is_err());
        let too_large = "x".repeat(SANDBOX_MAX_HTML_BYTES + 1);
        let error = store
            .register(7, "sandbox-big", too_large, None, None, &[])
            .expect_err("oversized html must be rejected");
        assert!(error.contains("too large"));
        let empty = store
            .register(7, "sandbox-empty", String::new(), None, None, &[])
            .expect_err("empty html must be rejected");
        assert!(empty.contains("must not be empty"));
    }
}
