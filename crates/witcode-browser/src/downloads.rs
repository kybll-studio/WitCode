//! Download filename sanitization, dangerous extension/MIME detection, and per-tab download
//! limits aligned with opencode's `apps/browser-engine/src/downloads.rs` and
//! `crates/browser-policy/src/download.rs`.
//!
//! Limits: 5 MiB (`MAX_FILE_BYTES`) and 64 files per tab (`MAX_TAB_FILES`) for agent downloads.
//! Human downloads (and right-click "Save image as…") never count against the agent limits and
//! never enter agent-readable staging; they require an OS save confirmation, bounded to 4 pending
//! dialogs per tab and 16 across the engine. Dangerous executable/script/installer extensions and
//! MIME types are detected after bidi-stripping and are blocked for agent downloads and flagged for
//! human confirmation.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::tabs::{is_bidi_control, TabId};
use crate::url_policy::{
    download_url_allowed, is_unc_or_device_path, is_windows_device_name, path_within_os,
    strip_verbatim_prefix,
};

/// Maximum size of one agent download file.
pub const MAX_FILE_BYTES: u64 = 5 * 1024 * 1024;
/// Maximum number of agent download files held for one tab.
pub const MAX_TAB_FILES: usize = 64;
/// Maximum concurrent pending OS Save dialogs per tab.
pub const MAX_PENDING_SAVES_PER_TAB: usize = 4;
/// Maximum concurrent pending OS Save dialogs across the entire engine.
pub const MAX_PENDING_SAVES_TOTAL: usize = 16;
/// Maximum queued "Save image as…" URL markers per tab.
pub const MAX_PENDING_SAVE_IMAGES: usize = 8;
/// How long a right-click "Save image as…" marker remains valid.
pub const SAVE_IMAGE_TTL_MS: u64 = 30_000;
/// Maximum character count for a sanitized download filename (preserving the trailing extension).
pub const MAX_DOWNLOAD_NAME_CHARS: usize = 120;
/// Maximum character count for a reported download MIME type.
const MAX_DOWNLOAD_MIME_CHARS: usize = 128;

/// Sanitizes an untrusted download filename for safe UI display and cross-OS storage.
///
/// - Strips Unicode bidi overrides/isolates/marks and control characters,
/// - Replaces filesystem-unsafe characters (`< > : " / \ | ? *`) with `_`,
/// - Drops leading spaces and trailing dots/spaces,
/// - Preserves at most the trailing 120 characters (keeping the extension intact),
/// - Replaces empty / `.` / `..` with `file`,
/// - Prefixes `_` onto Windows reserved device names (`CON`, `NUL.txt`, `COM1`, `COM¹`, …).
pub fn sanitize_download_name(raw: &str) -> String {
    let bounded = tail_bytes(raw, 4096);
    let mut cleaned = String::with_capacity(bounded.len());
    if bounded.is_ascii() {
        for b in bounded.bytes() {
            let out_b = if matches!(
                b,
                b'<' | b'>' | b':' | b'"' | b'/' | b'\\' | b'|' | b'?' | b'*'
            ) || b.is_ascii_control()
            {
                b'_'
            } else {
                b
            };
            cleaned.push(char::from(out_b));
        }
    } else {
        for c in bounded.chars() {
            if is_bidi_control(c) {
                continue;
            }
            if matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') || c.is_control() {
                cleaned.push('_');
            } else {
                cleaned.push(c);
            }
        }
    }
    let trimmed = cleaned.trim_start_matches(' ').trim_end_matches(['.', ' ']);
    let tail = tail_chars(trimmed, MAX_DOWNLOAD_NAME_CHARS)
        .trim_start_matches(' ')
        .trim_end_matches(['.', ' ']);
    if tail.is_empty() || tail == "." || tail == ".." {
        return "file".to_owned();
    }
    let stem = tail.split('.').next().unwrap_or_default().trim_end();
    if is_windows_device_name(stem) {
        let mut out = String::with_capacity(tail.len() + 1);
        out.push('_');
        let at_limit = if tail.is_ascii() {
            tail.len() >= MAX_DOWNLOAD_NAME_CHARS
        } else {
            tail.chars().nth(MAX_DOWNLOAD_NAME_CHARS - 1).is_some()
        };
        if at_limit {
            if let Some(first) = tail.chars().next() {
                out.push_str(&tail[first.len_utf8()..]);
            }
        } else {
            out.push_str(tail);
        }
        let keep = out.trim_end_matches(['.', ' ']).len();
        out.truncate(keep);
        return out;
    }
    if tail.len() == cleaned.len() {
        cleaned
    } else {
        tail.to_owned()
    }
}

/// Sanitizes and bounds a reported download MIME type for wire transport and UI display.
pub fn sanitize_download_mime(raw: &str) -> String {
    let clean: String = raw
        .chars()
        .filter(|&c| !is_bidi_control(c) && !c.is_control())
        .take(MAX_DOWNLOAD_MIME_CHARS)
        .collect();
    let trimmed = clean.trim();
    if trimmed.is_empty() {
        "application/octet-stream".to_owned()
    } else {
        trimmed.to_owned()
    }
}

/// Returns `true` when `name` ends in an OS executable, script, installer, bundle, shortcut, or
/// disk-image extension that must never be written silently or suggested un-neutralized.
pub fn is_dangerous_download_extension(name: &str) -> bool {
    let clean = sanitize_download_name(name);
    let Some((stem, ext)) = clean.rsplit_once('.') else {
        return false;
    };
    if stem.is_empty() || ext.is_empty() {
        return false;
    }
    let mut buf = [0u8; 24];
    if !ext.is_ascii() || ext.len() > buf.len() {
        return false;
    }
    for (dst, &src) in buf.iter_mut().zip(ext.as_bytes()) {
        *dst = src.to_ascii_lowercase();
    }
    let ext = std::str::from_utf8(&buf[..ext.len()]).unwrap_or_default();
    matches!(
        ext,
        // Windows executables, installers, scripts, shortcuts, disk images
        "exe"
            | "bat"
            | "cmd"
            | "com"
            | "cpl"
            | "pif"
            | "scr"
            | "ps1"
            | "psm1"
            | "psd1"
            | "ps1xml"
            | "msi"
            | "msp"
            | "mst"
            | "msix"
            | "msixbundle"
            | "appx"
            | "appxbundle"
            | "lnk"
            | "url"
            | "scf"
            | "inf"
            | "ins"
            | "isp"
            | "reg"
            | "msc"
            | "vbs"
            | "vbe"
            | "vb"
            | "wsf"
            | "wsh"
            | "hta"
            | "jse"
            | "chm"
            | "sct"
            | "wsc"
            | "application"
            | "gadget"
            | "diagcab"
            | "settingcontent-ms"
            | "library-ms"
            | "searchconnector-ms"
            | "shb"
            | "shs"
            | "dll"
            | "sys"
            | "drv"
            | "ocx"
            | "jar"
            | "jnlp"
            | "iso"
            | "img"
            | "vhd"
            | "vhdx"
            // macOS bundles, installers, scripts, internet/terminal launchers
            | "app"
            | "dmg"
            | "pkg"
            | "mpkg"
            | "command"
            | "tool"
            | "action"
            | "workflow"
            | "terminal"
            | "scpt"
            | "applescript"
            | "osa"
            | "inetloc"
            | "webloc"
            | "fileloc"
            // Linux / Unix scripts, packages, desktop launchers
            | "sh"
            | "bash"
            | "zsh"
            | "csh"
            | "ksh"
            | "run"
            | "desktop"
            | "appimage"
            | "deb"
            | "rpm"
    )
}

/// Returns `true` when `mime` denotes a directly-executable binary, installer, or OS shell script.
pub fn is_dangerous_download_mime(mime: &str) -> bool {
    let base = mime.split(';').next().unwrap_or_default().trim();
    let mut buf = [0u8; 64];
    if !base.is_ascii() || base.len() > buf.len() {
        return false;
    }
    for (dst, &src) in buf.iter_mut().zip(base.as_bytes()) {
        *dst = src.to_ascii_lowercase();
    }
    let base = std::str::from_utf8(&buf[..base.len()]).unwrap_or_default();
    matches!(
        base,
        "application/x-msdownload"
            | "application/x-msdos-program"
            | "application/x-dosexec"
            | "application/x-executable"
            | "application/x-mach-binary"
            | "application/x-elf"
            | "application/x-sharedlib"
            | "application/x-msi"
            | "application/x-ms-shortcut"
            | "application/x-bat"
            | "application/x-csh"
            | "application/x-sh"
            | "application/x-shellscript"
            | "text/x-shellscript"
            | "application/hta"
            | "application/x-apple-diskimage"
            | "application/java-archive"
            | "application/x-java-jnlp-file"
            | "application/x-powershell"
            | "application/vnd.microsoft.portable-executable"
    )
}

/// Returns `true` when either the sanitized filename extension or the MIME type is executable.
pub fn is_dangerous_download(name: &str, mime: &str) -> bool {
    is_dangerous_download_extension(name) || is_dangerous_download_mime(mime)
}

fn tail_chars(s: &str, max_chars: usize) -> &str {
    if max_chars == 0 {
        return "";
    }
    if s.is_ascii() {
        return &s[s.len().saturating_sub(max_chars)..];
    }
    match s.char_indices().rev().nth(max_chars - 1) {
        Some((idx, _)) => &s[idx..],
        None => s,
    }
}

fn tail_bytes(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut start = s.len() - max_bytes;
    while start < s.len() && !s.is_char_boundary(start) {
        start += 1;
    }
    &s[start..]
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DownloadState {
    Pending,
    Completed,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DownloadFailure {
    TooLarge,
    TooMany,
    Dangerous,
    Canceled,
    Interrupted(String),
    ContextBlocked,
    UrlNotAllowed,
    SaveDialogUnavailable,
    InvalidPath,
    FileFailed,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DownloadRecord {
    pub id: u64,
    pub tab_id: TabId,
    pub name: String,
    pub mime: String,
    pub url: Option<String>,
    pub bytes: u64,
    pub total_bytes: Option<u64>,
    pub state: DownloadState,
    pub path: Option<PathBuf>,
    pub error: Option<DownloadFailure>,
    pub dangerous: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DownloadRequest {
    pub tab_id: TabId,
    pub url: String,
    pub original_url: Option<String>,
    pub suggested_name: String,
    pub mime: String,
    pub total_bytes: Option<u64>,
    pub agent_driven: bool,
    pub is_save_image: bool,
    /// Preview/Artifact tabs block downloads completely.
    pub blocked_context: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DownloadDecision {
    AgentStarted(DownloadRecord),
    HumanSaveRequired {
        request_id: u64,
        tab_id: TabId,
        name: String,
        mime: String,
        executable: bool,
    },
    Rejected {
        reason: DownloadFailure,
        name: String,
        mime: String,
        record: Option<DownloadRecord>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DownloadProgressAction {
    None,
    Cancel,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DownloadUpdate {
    pub record: DownloadRecord,
    pub action: DownloadProgressAction,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SaveAnswer {
    Accepted {
        request_id: u64,
        path: PathBuf,
    },
    Canceled {
        request_id: u64,
    },
    Rejected {
        request_id: u64,
        reason: DownloadFailure,
    },
}

#[derive(Clone, Debug)]
struct PendingSave {
    tab_id: TabId,
    name: String,
    mime: String,
    executable: bool,
}

/// Read-only view of a pending human Save dialog.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingSaveInfo {
    pub request_id: u64,
    pub tab_id: TabId,
    pub name: String,
    pub mime: String,
    pub executable: bool,
}

/// In-memory download tracker enforcing per-tab limits, cancellation and pending save dialogs.
#[derive(Debug, Default)]
pub struct DownloadManager {
    next_file_id: u64,
    next_save_request_id: u64,
    files: BTreeMap<u64, DownloadRecord>,
    pending_saves: HashMap<u64, PendingSave>,
    pending_save_images: BTreeMap<TabId, VecDeque<(String, u64)>>,
    forbidden_roots: Vec<PathBuf>,
}

impl DownloadManager {
    pub fn new() -> Self {
        Self {
            next_file_id: 1,
            next_save_request_id: 1,
            files: BTreeMap::new(),
            pending_saves: HashMap::new(),
            pending_save_images: BTreeMap::new(),
            forbidden_roots: Vec::new(),
        }
    }

    /// Creates a manager whose human save paths must never land inside `forbidden_roots`.
    pub fn with_forbidden_roots(roots: Vec<PathBuf>) -> Self {
        let mut manager = Self::new();
        manager.forbidden_roots = roots;
        manager
    }

    pub fn begin_download(&mut self, req: DownloadRequest) -> DownloadDecision {
        let name = sanitize_download_name(&req.suggested_name);
        let mime = sanitize_download_mime(&req.mime);
        if req.blocked_context {
            return DownloadDecision::Rejected {
                reason: DownloadFailure::ContextBlocked,
                name,
                mime,
                record: None,
            };
        }
        let url_ok = download_url_allowed(&req.url)
            && req
                .original_url
                .as_deref()
                .is_none_or(|orig| orig.is_empty() || download_url_allowed(orig));
        if !url_ok {
            return DownloadDecision::Rejected {
                reason: DownloadFailure::UrlNotAllowed,
                name,
                mime,
                record: None,
            };
        }
        let dangerous = is_dangerous_download(&name, &mime);
        let agent_path = req.agent_driven && !req.is_save_image;

        if !agent_path {
            let tab_count = self
                .pending_saves
                .values()
                .filter(|p| p.tab_id == req.tab_id)
                .count();
            if tab_count >= MAX_PENDING_SAVES_PER_TAB
                || self.pending_saves.len() >= MAX_PENDING_SAVES_TOTAL
            {
                return DownloadDecision::Rejected {
                    reason: DownloadFailure::SaveDialogUnavailable,
                    name,
                    mime,
                    record: None,
                };
            }
            let request_id = self.next_save_request_id;
            self.next_save_request_id = self.next_save_request_id.saturating_add(1);
            self.pending_saves.insert(
                request_id,
                PendingSave {
                    tab_id: req.tab_id.clone(),
                    name: name.clone(),
                    mime: mime.clone(),
                    executable: dangerous,
                },
            );
            return DownloadDecision::HumanSaveRequired {
                request_id,
                tab_id: req.tab_id,
                name,
                mime,
                executable: dangerous,
            };
        }

        let id = self.next_file_id;
        self.next_file_id = self.next_file_id.saturating_add(1);
        let base_record = DownloadRecord {
            id,
            tab_id: req.tab_id.clone(),
            name: name.clone(),
            mime: mime.clone(),
            url: if req.url.is_empty() {
                None
            } else {
                Some(req.url.clone())
            },
            bytes: 0,
            total_bytes: req.total_bytes,
            state: DownloadState::Pending,
            path: None,
            error: None,
            dangerous,
        };
        if dangerous {
            return DownloadDecision::Rejected {
                reason: DownloadFailure::Dangerous,
                name,
                mime,
                record: None,
            };
        }
        if req.total_bytes.is_some_and(|total| total > MAX_FILE_BYTES) {
            let mut failed = base_record;
            failed.state = DownloadState::Failed;
            failed.error = Some(DownloadFailure::TooLarge);
            return DownloadDecision::Rejected {
                reason: DownloadFailure::TooLarge,
                name,
                mime,
                record: Some(failed),
            };
        }
        if self.tab_file_count(&req.tab_id) >= MAX_TAB_FILES {
            let mut failed = base_record;
            failed.state = DownloadState::Failed;
            failed.error = Some(DownloadFailure::TooMany);
            return DownloadDecision::Rejected {
                reason: DownloadFailure::TooMany,
                name,
                mime,
                record: Some(failed),
            };
        }
        self.files.insert(id, base_record.clone());
        DownloadDecision::AgentStarted(base_record)
    }

    /// Records progress/completion for an agent download id.
    pub fn on_progress(
        &mut self,
        id: u64,
        received_bytes: u64,
        total_bytes: Option<u64>,
        complete: bool,
        canceled: bool,
        interrupted: Option<&str>,
    ) -> Option<DownloadUpdate> {
        let record = self.files.get_mut(&id)?;
        if record.state != DownloadState::Pending {
            return None;
        }
        if let Some(total) = total_bytes {
            record.total_bytes = Some(total);
        }
        record.bytes = received_bytes;
        let mut action = DownloadProgressAction::None;
        if received_bytes > MAX_FILE_BYTES {
            record.state = DownloadState::Failed;
            record.error = Some(DownloadFailure::TooLarge);
            action = DownloadProgressAction::Cancel;
        } else if complete {
            record.state = DownloadState::Completed;
        } else if canceled {
            record.state = DownloadState::Failed;
            record.error = Some(DownloadFailure::Canceled);
        } else if let Some(reason) = interrupted {
            record.state = DownloadState::Failed;
            record.error = Some(DownloadFailure::Interrupted(reason.to_owned()));
        }
        Some(DownloadUpdate {
            record: record.clone(),
            action,
        })
    }

    /// Marks a tracked record failed with `failure` regardless of its previous state. Used by
    /// the platform bridge when on-disk verification of a terminal agent download finds a
    /// missing/over-limit file or an invalid target. Unknown ids are a no-op.
    pub fn mark_failed(&mut self, id: u64, failure: DownloadFailure) -> Option<DownloadRecord> {
        let record = self.files.get_mut(&id)?;
        record.state = DownloadState::Failed;
        record.error = Some(failure);
        Some(record.clone())
    }

    /// Cancels one pending download; returns the failed record and a cancellation request.
    pub fn cancel_download(&mut self, id: u64) -> Option<DownloadRecord> {
        let record = self.files.get_mut(&id)?;
        if record.state != DownloadState::Pending {
            return None;
        }
        record.state = DownloadState::Failed;
        record.error = Some(DownloadFailure::Canceled);
        Some(record.clone())
    }

    /// Cancels and removes every download, pending save and save-image marker for `tab_id`.
    pub fn cancel_tab(&mut self, tab_id: &TabId) -> Vec<DownloadRecord> {
        let ids: Vec<u64> = self
            .files
            .iter()
            .filter(|(_, r)| &r.tab_id == tab_id)
            .map(|(id, _)| *id)
            .collect();
        let mut removed = Vec::with_capacity(ids.len());
        for id in ids {
            if let Some(mut record) = self.files.remove(&id) {
                if record.state == DownloadState::Pending {
                    record.state = DownloadState::Failed;
                    record.error = Some(DownloadFailure::Canceled);
                }
                removed.push(record);
            }
        }
        self.pending_saves.retain(|_, p| &p.tab_id != tab_id);
        self.pending_save_images.remove(tab_id);
        removed
    }

    /// Cancels only pending OS Save dialogs for a tab (e.g. when its context suspends).
    pub fn cancel_pending_saves_for_tab(&mut self, tab_id: &TabId) -> Vec<u64> {
        let ids: Vec<u64> = self
            .pending_saves
            .iter()
            .filter(|(_, p)| &p.tab_id == tab_id)
            .map(|(id, _)| *id)
            .collect();
        for id in &ids {
            self.pending_saves.remove(id);
        }
        ids
    }

    /// Resolves a held human Save dialog. `path == None` cancels the download.
    pub fn answer_save(&mut self, request_id: u64, path: Option<&Path>) -> Option<SaveAnswer> {
        self.pending_saves.remove(&request_id)?;
        let Some(path) = path else {
            return Some(SaveAnswer::Canceled { request_id });
        };
        let raw = path.to_str()?;
        match validate_user_save_path(raw, &self.forbidden_roots) {
            Ok(clean) => Some(SaveAnswer::Accepted {
                request_id,
                path: clean,
            }),
            Err(reason) => Some(SaveAnswer::Rejected { request_id, reason }),
        }
    }

    pub fn record(&self, id: u64) -> Option<&DownloadRecord> {
        self.files.get(&id)
    }

    pub fn records(&self) -> impl Iterator<Item = &DownloadRecord> {
        self.files.values()
    }

    pub fn tab_file_count(&self, tab_id: &TabId) -> usize {
        self.files.values().filter(|r| &r.tab_id == tab_id).count()
    }

    pub fn pending_save_count(&self, tab_id: &TabId) -> usize {
        self.pending_saves
            .values()
            .filter(|p| &p.tab_id == tab_id)
            .count()
    }

    pub fn pending_save_total(&self) -> usize {
        self.pending_saves.len()
    }

    /// Pending OS Save dialog for `request_id`, if still open.
    pub fn pending_save(&self, request_id: u64) -> Option<PendingSaveInfo> {
        self.pending_saves
            .get(&request_id)
            .map(|pending| PendingSaveInfo {
                request_id,
                tab_id: pending.tab_id.clone(),
                name: pending.name.clone(),
                mime: pending.mime.clone(),
                executable: pending.executable,
            })
    }

    /// All currently pending OS Save dialogs, ordered by request id.
    pub fn pending_saves(&self) -> Vec<PendingSaveInfo> {
        let mut ids: Vec<u64> = self.pending_saves.keys().copied().collect();
        ids.sort_unstable();
        ids.into_iter()
            .filter_map(|id| self.pending_save(id))
            .collect()
    }

    /// Records a verified right-click "Save image as…" URL so it always routes to the human Save
    /// dialog even on an agent-driven tab.
    pub fn mark_pending_save_image(&mut self, tab_id: &TabId, url: &str, now_ms: u64) {
        let norm = strip_url_fragment(url).to_owned();
        let queue = self.pending_save_images.entry(tab_id.clone()).or_default();
        while queue
            .front()
            .is_some_and(|(_, at)| now_ms.saturating_sub(*at) > SAVE_IMAGE_TTL_MS)
        {
            queue.pop_front();
        }
        if queue.len() >= MAX_PENDING_SAVE_IMAGES {
            queue.pop_front();
        }
        queue.push_back((norm, now_ms));
    }

    pub fn take_pending_save_image(
        &mut self,
        tab_id: &TabId,
        original_url: &str,
        url: &str,
        now_ms: u64,
    ) -> bool {
        let orig = strip_url_fragment(original_url);
        let current = strip_url_fragment(url);
        let Some(queue) = self.pending_save_images.get_mut(tab_id) else {
            return false;
        };
        while queue
            .front()
            .is_some_and(|(_, at)| now_ms.saturating_sub(*at) > SAVE_IMAGE_TTL_MS)
        {
            queue.pop_front();
        }
        let pos = queue
            .iter()
            .position(|(u, _)| (!orig.is_empty() && u == orig) || u == current);
        let matched = pos.map(|i| queue.remove(i)).is_some();
        if queue.is_empty() {
            self.pending_save_images.remove(tab_id);
        }
        matched
    }

    /// Drops all tracked state (before shutdown) and returns removed file records.
    pub fn close_all(&mut self) -> Vec<DownloadRecord> {
        self.pending_saves.clear();
        self.pending_save_images.clear();
        std::mem::take(&mut self.files).into_values().collect()
    }
}

fn strip_url_fragment(url: &str) -> &str {
    url.split('#').next().unwrap_or(url)
}

/// Validates a human-chosen save destination (mirrors opencode `validate_user_save_path`).
pub fn validate_user_save_path(
    raw: &str,
    forbidden_roots: &[PathBuf],
) -> Result<PathBuf, DownloadFailure> {
    if raw.is_empty()
        || raw.contains('\0')
        || raw.trim() != raw
        || raw.contains('"')
        || is_unc_or_device_path(raw)
    {
        return Err(DownloadFailure::InvalidPath);
    }
    let path = Path::new(raw);
    if !path.is_absolute() {
        return Err(DownloadFailure::InvalidPath);
    }
    let Some(file_name) = path.file_name().and_then(|n| n.to_str()) else {
        return Err(DownloadFailure::InvalidPath);
    };
    if file_name.is_empty()
        || file_name == "."
        || file_name == ".."
        || file_name
            .chars()
            .any(|c| is_bidi_control(c) || c.is_control())
    {
        return Err(DownloadFailure::InvalidPath);
    }
    #[cfg(windows)]
    if file_name.contains(':') {
        return Err(DownloadFailure::InvalidPath);
    }
    let stem = file_name.split('.').next().unwrap_or_default().trim_end();
    if is_windows_device_name(stem) {
        return Err(DownloadFailure::InvalidPath);
    }
    let Some(parent) = path.parent() else {
        return Err(DownloadFailure::InvalidPath);
    };
    let parent_meta = std::fs::metadata(parent).map_err(|_| DownloadFailure::InvalidPath)?;
    if !parent_meta.is_dir() {
        return Err(DownloadFailure::InvalidPath);
    }
    let canon_parent = std::fs::canonicalize(parent).map_err(|_| DownloadFailure::InvalidPath)?;
    let clean_parent = strip_verbatim_prefix(&canon_parent).ok_or(DownloadFailure::InvalidPath)?;
    for forbidden in forbidden_roots {
        let normalized = normalize_root(forbidden);
        if path_within_os(&clean_parent, &normalized) {
            return Err(DownloadFailure::InvalidPath);
        }
    }
    let target = clean_parent.join(file_name);
    if let Ok(meta) = std::fs::symlink_metadata(&target) {
        if meta.is_dir() || is_symlink_or_reparse(&meta) {
            return Err(DownloadFailure::InvalidPath);
        }
    }
    Ok(target)
}

fn normalize_root(dir: &Path) -> PathBuf {
    let raw = if let Ok(canon) = std::fs::canonicalize(dir) {
        canon
    } else if let (Some(parent), Some(name)) = (dir.parent(), dir.file_name()) {
        if let Ok(canon_parent) = std::fs::canonicalize(parent) {
            canon_parent.join(name)
        } else {
            dir.to_path_buf()
        }
    } else {
        dir.to_path_buf()
    };
    strip_verbatim_prefix(&raw).unwrap_or(raw)
}

fn is_symlink_or_reparse(meta: &std::fs::Metadata) -> bool {
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        if (meta.file_attributes() & 0x0400) != 0 {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tab(id: &str) -> TabId {
        TabId::new(id).unwrap()
    }

    fn agent_req(tab_id: &TabId, name: &str, url: &str) -> DownloadRequest {
        DownloadRequest {
            tab_id: tab_id.clone(),
            url: url.into(),
            original_url: None,
            suggested_name: name.into(),
            mime: "application/octet-stream".into(),
            total_bytes: Some(1024),
            agent_driven: true,
            is_save_image: false,
            blocked_context: false,
        }
    }

    #[test]
    fn constants_match_opencode_limits() {
        assert_eq!(MAX_FILE_BYTES, 5 * 1024 * 1024);
        assert_eq!(MAX_TAB_FILES, 64);
        assert_eq!(MAX_PENDING_SAVES_PER_TAB, 4);
        assert_eq!(MAX_PENDING_SAVES_TOTAL, 16);
        assert_eq!(MAX_PENDING_SAVE_IMAGES, 8);
        assert_eq!(SAVE_IMAGE_TTL_MS, 30_000);
        assert_eq!(MAX_DOWNLOAD_NAME_CHARS, 120);
    }

    #[test]
    fn sanitize_name_strips_bidi_and_unsafe_chars() {
        assert_eq!(
            sanitize_download_name("invoice_\u{202E}fdp.exe"),
            "invoice_fdp.exe"
        );
        assert_eq!(
            sanitize_download_name("a<b>c:d\"e/f\\g|h?i*j.txt"),
            "a_b_c_d_e_f_g_h_i_j.txt"
        );
        assert_eq!(sanitize_download_name("   report.pdf . . "), "report.pdf");
        assert_eq!(sanitize_download_name(".."), "file");
        assert_eq!(sanitize_download_name(""), "file");
        assert_eq!(sanitize_download_name("CON"), "_CON");
        assert_eq!(sanitize_download_name("nul.txt"), "_nul.txt");
        assert_eq!(sanitize_download_name("COM1"), "_COM1");
        assert_eq!(sanitize_download_name("LPT¹.log"), "_LPT¹.log");
    }

    #[test]
    fn sanitize_name_preserves_trailing_extension_when_truncating() {
        let long = format!("{}.pdf", "a".repeat(300));
        let clean = sanitize_download_name(&long);
        assert_eq!(clean.chars().count(), MAX_DOWNLOAD_NAME_CHARS);
        assert!(clean.ends_with(".pdf"));
    }

    #[test]
    fn sanitize_mime() {
        assert_eq!(
            sanitize_download_mime(" text/plain ; charset=utf-8 "),
            "text/plain ; charset=utf-8"
        );
        assert_eq!(sanitize_download_mime(""), "application/octet-stream");
        assert_eq!(sanitize_download_mime("a\u{202E}b"), "ab");
    }

    #[test]
    fn dangerous_extensions_detected() {
        for name in [
            "setup.exe",
            "RUN.BAT",
            "script.Cmd",
            "installer.msi",
            "evil.ps1",
            "loader.scr",
            "shortcut.lnk",
            "page.hta",
            "lib.dll",
            "pkg.deb",
            "app.appimage",
            "doc.jar",
            "disk.iso",
            "launch.command",
            "x.vbs",
            "y.reg",
            "z.sh",
            "invoice_\u{202E}fdp.exe",
            "setup.exe ",
        ] {
            assert!(
                is_dangerous_download_extension(name),
                "expected dangerous: {name}"
            );
        }
        for name in [
            "report.pdf",
            "photo.png",
            "notes.txt",
            "archive.zip",
            "data.json",
            "README",
            "file.exe.txt",
            "noext",
        ] {
            assert!(
                !is_dangerous_download_extension(name),
                "expected safe: {name}"
            );
        }
    }

    #[test]
    fn dangerous_mime_detected() {
        assert!(is_dangerous_download_mime("application/x-msdownload"));
        assert!(is_dangerous_download_mime(
            "Application/X-Dosexec; charset=binary"
        ));
        assert!(is_dangerous_download_mime("text/x-shellscript"));
        assert!(is_dangerous_download_mime(
            "application/vnd.microsoft.portable-executable"
        ));
        assert!(!is_dangerous_download_mime("text/plain"));
        assert!(!is_dangerous_download_mime("image/png"));
        assert!(is_dangerous_download(
            "payload.bin",
            "application/x-msdownload"
        ));
        assert!(is_dangerous_download(
            "payload.exe",
            "application/octet-stream"
        ));
        assert!(!is_dangerous_download(
            "payload.bin",
            "application/octet-stream"
        ));
    }

    #[test]
    fn agent_download_start_and_progress() {
        let mut manager = DownloadManager::new();
        let t1 = tab("tab-1");
        let decision =
            manager.begin_download(agent_req(&t1, "data.csv", "https://example.com/data.csv"));
        let DownloadDecision::AgentStarted(record) = decision else {
            panic!("expected started");
        };
        assert_eq!(record.id, 1);
        assert_eq!(record.state, DownloadState::Pending);
        assert_eq!(manager.tab_file_count(&t1), 1);

        let update = manager
            .on_progress(1, 512, Some(1024), false, false, None)
            .unwrap();
        assert_eq!(update.record.bytes, 512);
        assert_eq!(update.record.state, DownloadState::Pending);
        assert_eq!(update.action, DownloadProgressAction::None);

        let update = manager
            .on_progress(1, 1024, Some(1024), true, false, None)
            .unwrap();
        assert_eq!(update.record.state, DownloadState::Completed);
        assert_eq!(update.action, DownloadProgressAction::None);
        assert!(manager.on_progress(1, 0, None, true, false, None).is_none());
    }

    #[test]
    fn agent_download_too_large_rejected_by_total_and_progress() {
        let mut manager = DownloadManager::new();
        let t1 = tab("tab-1");
        let mut req = agent_req(&t1, "big.bin", "https://example.com/big.bin");
        req.total_bytes = Some(MAX_FILE_BYTES + 1);
        let decision = manager.begin_download(req);
        match decision {
            DownloadDecision::Rejected { reason, record, .. } => {
                assert_eq!(reason, DownloadFailure::TooLarge);
                let record = record.unwrap();
                assert_eq!(record.state, DownloadState::Failed);
                assert_eq!(record.error, Some(DownloadFailure::TooLarge));
            }
            _ => panic!("expected too large rejection"),
        }
        assert_eq!(manager.tab_file_count(&t1), 0);

        // Unknown size initially, then exceeds the cap during progress.
        let DownloadDecision::AgentStarted(rec) =
            manager.begin_download(agent_req(&t1, "stream.bin", "https://example.com/stream"))
        else {
            panic!("expected started");
        };
        let update = manager
            .on_progress(rec.id, MAX_FILE_BYTES + 1, None, false, false, None)
            .unwrap();
        assert_eq!(update.action, DownloadProgressAction::Cancel);
        assert_eq!(update.record.state, DownloadState::Failed);
        assert_eq!(update.record.error, Some(DownloadFailure::TooLarge));
    }

    #[test]
    fn agent_download_dangerous_and_bad_url_and_context_blocked() {
        let mut manager = DownloadManager::new();
        let t1 = tab("tab-1");
        let decision =
            manager.begin_download(agent_req(&t1, "setup.exe", "https://example.com/setup.exe"));
        assert!(matches!(
            decision,
            DownloadDecision::Rejected {
                reason: DownloadFailure::Dangerous,
                record: None,
                ..
            }
        ));
        assert_eq!(manager.tab_file_count(&t1), 0);

        let decision = manager.begin_download(agent_req(&t1, "data.csv", "file:///C:/secret.csv"));
        assert!(matches!(
            decision,
            DownloadDecision::Rejected {
                reason: DownloadFailure::UrlNotAllowed,
                ..
            }
        ));
        let decision =
            manager.begin_download(agent_req(&t1, "page.html", "witcode-html://1.a.b/x"));
        assert!(matches!(
            decision,
            DownloadDecision::Rejected {
                reason: DownloadFailure::UrlNotAllowed,
                ..
            }
        ));

        let mut req = agent_req(&t1, "data.csv", "https://example.com/data.csv");
        req.blocked_context = true;
        let decision = manager.begin_download(req);
        assert!(matches!(
            decision,
            DownloadDecision::Rejected {
                reason: DownloadFailure::ContextBlocked,
                ..
            }
        ));
    }

    #[test]
    fn agent_download_allowed_url_schemes() {
        let mut manager = DownloadManager::new();
        let t1 = tab("tab-1");
        for (i, url) in [
            "http://example.com/a.txt",
            "https://example.com/a.txt",
            "data:text/plain;base64,aGk=",
            "blob:https://example.com/uuid",
            "blob:null/uuid",
        ]
        .iter()
        .enumerate()
        {
            let decision = manager.begin_download(agent_req(&t1, &format!("f{i}.txt"), url));
            assert!(
                matches!(decision, DownloadDecision::AgentStarted(_)),
                "expected url {url} allowed"
            );
        }
    }

    #[test]
    fn tab_file_limit_is_64() {
        let mut manager = DownloadManager::new();
        let t1 = tab("tab-1");
        for i in 0..MAX_TAB_FILES {
            let decision = manager.begin_download(agent_req(
                &t1,
                &format!("f{i}.bin"),
                "https://example.com/f",
            ));
            assert!(
                matches!(decision, DownloadDecision::AgentStarted(_)),
                "file {i}"
            );
        }
        assert_eq!(manager.tab_file_count(&t1), MAX_TAB_FILES);
        let decision =
            manager.begin_download(agent_req(&t1, "overflow.bin", "https://example.com/f"));
        match decision {
            DownloadDecision::Rejected { reason, record, .. } => {
                assert_eq!(reason, DownloadFailure::TooMany);
                let record = record.unwrap();
                assert_eq!(record.state, DownloadState::Failed);
                assert_eq!(record.error, Some(DownloadFailure::TooMany));
            }
            _ => panic!("expected too many"),
        }
        assert_eq!(manager.tab_file_count(&t1), MAX_TAB_FILES);

        // Another tab has its own budget.
        let t2 = tab("tab-2");
        assert!(matches!(
            manager.begin_download(agent_req(&t2, "ok.bin", "https://example.com/f")),
            DownloadDecision::AgentStarted(_)
        ));
    }

    #[test]
    fn cancel_download_and_cancel_tab() {
        let mut manager = DownloadManager::new();
        let t1 = tab("tab-1");
        let DownloadDecision::AgentStarted(a) =
            manager.begin_download(agent_req(&t1, "a.bin", "https://example.com/a"))
        else {
            panic!();
        };
        let DownloadDecision::AgentStarted(b) =
            manager.begin_download(agent_req(&t1, "b.bin", "https://example.com/b"))
        else {
            panic!();
        };
        let canceled = manager.cancel_download(a.id).unwrap();
        assert_eq!(canceled.state, DownloadState::Failed);
        assert_eq!(canceled.error, Some(DownloadFailure::Canceled));
        assert!(manager.cancel_download(a.id).is_none());

        let removed = manager.cancel_tab(&t1);
        assert_eq!(removed.len(), 2);
        let second = removed.iter().find(|r| r.id == b.id).unwrap();
        assert_eq!(second.state, DownloadState::Failed);
        assert_eq!(second.error, Some(DownloadFailure::Canceled));
        assert_eq!(manager.tab_file_count(&t1), 0);
    }

    #[test]
    fn interrupted_progress_marks_failed() {
        let mut manager = DownloadManager::new();
        let t1 = tab("tab-1");
        let DownloadDecision::AgentStarted(rec) =
            manager.begin_download(agent_req(&t1, "a.bin", "https://example.com/a"))
        else {
            panic!();
        };
        let update = manager
            .on_progress(rec.id, 10, None, false, false, Some("network"))
            .unwrap();
        assert_eq!(update.record.state, DownloadState::Failed);
        assert_eq!(
            update.record.error,
            Some(DownloadFailure::Interrupted("network".into()))
        );
        let DownloadDecision::AgentStarted(rec_b) =
            manager.begin_download(agent_req(&t1, "b.bin", "https://example.com/b"))
        else {
            panic!("expected started");
        };
        let update = manager
            .on_progress(rec_b.id, 10, None, false, true, None)
            .unwrap();
        assert_eq!(update.record.error, Some(DownloadFailure::Canceled));
    }

    #[test]
    fn human_downloads_require_save_dialog_and_bypass_agent_limits() {
        let mut manager = DownloadManager::new();
        let t1 = tab("tab-1");
        // Agent tab + SaveImage routes to human save dialog as well.
        let mut req = agent_req(&t1, "photo.png", "https://example.com/photo.png");
        req.is_save_image = true;
        let decision = manager.begin_download(req);
        let DownloadDecision::HumanSaveRequired {
            request_id,
            name,
            executable,
            ..
        } = decision
        else {
            panic!("expected save dialog");
        };
        assert_eq!(name, "photo.png");
        assert!(!executable);
        assert_eq!(manager.pending_save_count(&t1), 1);
        assert_eq!(manager.tab_file_count(&t1), 0);

        // Dangerous executable is flagged for the human confirmation.
        let mut human = agent_req(&t1, "setup.exe", "https://example.com/setup.exe");
        human.agent_driven = false;
        human.total_bytes = Some(MAX_FILE_BYTES * 2);
        let DownloadDecision::HumanSaveRequired {
            request_id: rid2,
            executable,
            ..
        } = manager.begin_download(human)
        else {
            panic!();
        };
        assert!(executable);
        let canceled = manager.answer_save(rid2, None).unwrap();
        assert_eq!(canceled, SaveAnswer::Canceled { request_id: rid2 });
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("photo.png");
        let accepted = manager.answer_save(request_id, Some(&target)).unwrap();
        assert!(matches!(accepted, SaveAnswer::Accepted { .. }));
        assert_eq!(manager.pending_save_total(), 0);
    }

    #[test]
    fn human_pending_save_limits() {
        let mut manager = DownloadManager::new();
        let t1 = tab("tab-1");
        for i in 0..MAX_PENDING_SAVES_PER_TAB {
            let mut req = agent_req(&t1, &format!("f{i}.png"), "https://example.com/f");
            req.agent_driven = false;
            assert!(matches!(
                manager.begin_download(req),
                DownloadDecision::HumanSaveRequired { .. }
            ));
        }
        let mut req = agent_req(&t1, "f5.png", "https://example.com/f");
        req.agent_driven = false;
        assert!(matches!(
            manager.begin_download(req),
            DownloadDecision::Rejected {
                reason: DownloadFailure::SaveDialogUnavailable,
                ..
            }
        ));

        // Total cap across tabs.
        let mut manager = DownloadManager::new();
        for t in 0..4 {
            let tid = tab(&format!("tab-{t}"));
            for i in 0..4 {
                let mut req = agent_req(&tid, &format!("f{i}.png"), "https://example.com/f");
                req.agent_driven = false;
                assert!(matches!(
                    manager.begin_download(req),
                    DownloadDecision::HumanSaveRequired { .. }
                ));
            }
        }
        assert_eq!(manager.pending_save_total(), MAX_PENDING_SAVES_TOTAL);
        let extra = tab("tab-extra");
        let mut req = agent_req(&extra, "x.png", "https://example.com/f");
        req.agent_driven = false;
        assert!(matches!(
            manager.begin_download(req),
            DownloadDecision::Rejected {
                reason: DownloadFailure::SaveDialogUnavailable,
                ..
            }
        ));
    }

    #[test]
    fn save_image_markers_are_bounded_and_expire() {
        let mut manager = DownloadManager::new();
        let t1 = tab("tab-1");
        for i in 0..10 {
            manager.mark_pending_save_image(
                &t1,
                &format!("https://example.com/img{i}.png#frag"),
                i * 10,
            );
        }
        // Oldest two evicted at capacity 8; the first five entries are also older than TTL at 90ms?
        // TTL is 30s here, so only capacity applies.
        assert!(!manager.take_pending_save_image(&t1, "", "https://example.com/img0.png", 100));
        assert!(manager.take_pending_save_image(
            &t1,
            "https://example.com/img2.png",
            "https://example.com/img2.png",
            100
        ));
        // Markers expire after TTL (last marker was recorded at t=90ms).
        assert!(!manager.take_pending_save_image(
            &t1,
            "",
            "https://example.com/img9.png",
            SAVE_IMAGE_TTL_MS + 1_000
        ));
    }

    #[test]
    fn validate_user_save_path_rejects_bad_and_forbidden() {
        let dir = tempfile::tempdir().unwrap();
        let ok = dir.path().join("report.pdf");
        let cleaned = validate_user_save_path(ok.to_str().unwrap(), &[]).unwrap();
        assert_eq!(cleaned, ok);

        let forbidden = vec![dir.path().to_path_buf()];
        assert_eq!(
            validate_user_save_path(ok.to_str().unwrap(), &forbidden).unwrap_err(),
            DownloadFailure::InvalidPath
        );

        #[cfg(windows)]
        {
            assert!(validate_user_save_path(r"C:\temp\CON.txt", &[]).is_err());
            assert!(validate_user_save_path(r"C:\temp\a.txt:stream", &[]).is_err());
            assert!(validate_user_save_path(r"\\server\share\x.txt", &[]).is_err());
        }
        assert!(validate_user_save_path("relative/file.txt", &[]).is_err());
        assert!(validate_user_save_path("", &[]).is_err());
    }
}
