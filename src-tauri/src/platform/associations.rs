//! System file associations: `getFileApplications` and `openFileWithApplication`.
//!
//! Windows enumerates the file type's registered applications from the registry — the per-user
//! `UserChoice` default ProgId, `OpenWithProgids` and the `OpenWithList` MRU — and launches the
//! selected association through `ShellExecuteEx` with an explicit file class, so the renderer's
//! opaque application id can never be turned into a command line. Registry access sits behind
//! [`RegistryReader`] so enumeration, ordering and validation stay unit-testable.
//!
//! Remote targets and directories have no local association list. Platforms without a native
//! enumerator answer with an empty list and an explicit "not supported" open result.

use serde_json::{json, Value};

/// Upper bound on applications returned for one file type.
pub const MAX_FILE_APPLICATIONS: usize = 12;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FilePathKind {
    File,
    Directory,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileApplicationTarget {
    pub path: String,
    pub path_kind: FilePathKind,
    pub is_remote: bool,
}

/// Parses the contract's `FileApplicationTarget` object.
pub fn parse_file_application_target(
    method: &str,
    value: &Value,
) -> Result<FileApplicationTarget, String> {
    let Value::Object(object) = value else {
        return Err(format!(
            "invalid arguments for {method}: target must be an object"
        ));
    };
    let path = match object.get("path") {
        Some(Value::String(path)) => path.trim().to_owned(),
        Some(_) => {
            return Err(format!(
                "invalid arguments for {method}: path must be a string"
            ));
        }
        None => return Err(format!("invalid arguments for {method}: missing path")),
    };
    if path.is_empty() {
        return Err(format!(
            "invalid arguments for {method}: path must not be empty"
        ));
    }
    let path_kind = match object.get("pathKind") {
        Some(Value::String(kind)) if kind == "file" => FilePathKind::File,
        Some(Value::String(kind)) if kind == "directory" => FilePathKind::Directory,
        Some(_) => {
            return Err(format!(
                "invalid arguments for {method}: pathKind must be \"file\" or \"directory\""
            ));
        }
        None => return Err(format!("invalid arguments for {method}: missing pathKind")),
    };
    if let Some(workspace_identity) = object.get("workspaceIdentity") {
        if !workspace_identity.is_null() && !workspace_identity.is_string() {
            return Err(format!(
                "invalid arguments for {method}: workspaceIdentity must be a string"
            ));
        }
    }
    let is_remote = match object.get("remoteTarget") {
        None | Some(Value::Null) => false,
        Some(Value::Object(_)) => true,
        Some(_) => {
            return Err(format!(
                "invalid arguments for {method}: remoteTarget must be an object"
            ));
        }
    };
    Ok(FileApplicationTarget {
        path,
        path_kind,
        is_remote,
    })
}

/// Lowercase `.ext` used for association lookups; `None` for extensionless names.
pub fn normalized_extension(path: &str) -> Option<String> {
    let name = path.rsplit(['/', '\\']).next().unwrap_or("");
    let dot = name.rfind('.')?;
    if dot == 0 || dot + 1 == name.len() {
        return None;
    }
    let extension = &name[dot + 1..];
    let valid = extension
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-'));
    valid.then(|| format!(".{}", extension.to_ascii_lowercase()))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RegistryHive {
    CurrentUser,
    LocalMachine,
    Classes,
}

/// Minimal read-only registry surface used by association enumeration.
pub trait RegistryReader {
    /// Reads a string value; `name == None` reads the key's default value.
    fn read_string(&self, hive: RegistryHive, key: &str, name: Option<&str>) -> Option<String>;
    /// Lists value names (the default value has an empty name and is not returned).
    fn value_names(&self, hive: RegistryHive, key: &str) -> Vec<String>;
    /// Reads every string value as `(name, value)`.
    fn string_values(&self, hive: RegistryHive, key: &str) -> Vec<(String, String)>;
    fn key_exists(&self, hive: RegistryHive, key: &str) -> bool;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileApplication {
    pub id: String,
    pub name: String,
    pub is_default: bool,
}

impl FileApplication {
    fn into_json(self) -> Value {
        json!({
            "id": self.id,
            "name": self.name,
            "isDefault": self.is_default,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum AssociationClass {
    ProgId(String),
    Application(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum OpenTarget {
    /// `ShellExecuteEx` with an explicit file class (ProgId or `Applications\<exe>`).
    ShellClass(String),
    /// Executable resolved through `App Paths`; receives the file as its only parameter.
    Executable(String),
}

const APPLICATIONS_PREFIX: &str = "Applications\\";
const PROGID_ID_PREFIX: &str = "progid:";
const APPLICATION_ID_PREFIX: &str = "openwith:";

fn strip_prefix_ignore_case<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    let head = text.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix)
        .then(|| &text[prefix.len()..])
}

fn progid_id(progid: &str) -> String {
    format!("{PROGID_ID_PREFIX}{progid}")
}

fn application_id(exe: &str) -> String {
    format!("{APPLICATION_ID_PREFIX}{exe}")
}

/// Accepts only plain ProgIds (no path separators, no control characters).
fn valid_prog_id(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 255 {
        return None;
    }
    let mut chars = trimmed.chars();
    let first = chars.next()?;
    if !first.is_ascii_alphanumeric() {
        return None;
    }
    let valid = trimmed
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-' | '+'));
    valid.then_some(trimmed)
}

/// Accepts only bare executable names (no directories, no path syntax).
fn valid_executable_name(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 255 || trimmed == "." || trimmed == ".." {
        return None;
    }
    let invalid = |ch: char| {
        ch.is_control() || matches!(ch, '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|')
    };
    (!trimmed.chars().any(invalid)).then_some(trimmed)
}

fn parse_association_class(raw: &str) -> Option<AssociationClass> {
    let raw = raw.trim();
    if let Some(exe) = strip_prefix_ignore_case(raw, APPLICATIONS_PREFIX) {
        return valid_executable_name(exe).map(|exe| AssociationClass::Application(exe.to_owned()));
    }
    valid_prog_id(raw).map(|progid| AssociationClass::ProgId(progid.to_owned()))
}

fn clean_display_name(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.starts_with('@') || trimmed.len() > 256 {
        return None;
    }
    if trimmed.chars().any(char::is_control) {
        return None;
    }
    Some(trimmed.to_owned())
}

fn progid_display_name<R: RegistryReader + ?Sized>(registry: &R, progid: &str) -> Option<String> {
    let application_key = format!("{progid}\\Application");
    registry
        .read_string(
            RegistryHive::Classes,
            &application_key,
            Some("ApplicationName"),
        )
        .and_then(|raw| clean_display_name(&raw))
        .or_else(|| {
            registry
                .read_string(RegistryHive::Classes, progid, None)
                .and_then(|raw| clean_display_name(&raw))
        })
}

fn application_display_name<R: RegistryReader + ?Sized>(registry: &R, exe: &str) -> String {
    let applications_key = format!("{APPLICATIONS_PREFIX}{exe}");
    let application_key = format!("{applications_key}\\Application");
    for name in [
        registry.read_string(
            RegistryHive::Classes,
            &applications_key,
            Some("FriendlyAppName"),
        ),
        registry.read_string(
            RegistryHive::Classes,
            &application_key,
            Some("ApplicationName"),
        ),
    ]
    .into_iter()
    .flatten()
    {
        if let Some(name) = clean_display_name(&name) {
            return name;
        }
    }
    std::path::Path::new(exe)
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .filter(|stem| !stem.is_empty())
        .unwrap_or_else(|| exe.to_owned())
}

/// `App Paths` program for an executable name (machine first, then user).
fn app_paths_program<R: RegistryReader + ?Sized>(registry: &R, exe: &str) -> Option<String> {
    let key = format!("Software\\Microsoft\\Windows\\CurrentVersion\\App Paths\\{exe}");
    let raw = registry
        .read_string(RegistryHive::LocalMachine, &key, None)
        .or_else(|| registry.read_string(RegistryHive::CurrentUser, &key, None))?;
    let trimmed = raw.trim().trim_matches('"').trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
        return None;
    }
    Some(trimmed.to_owned())
}

fn resolve_candidate<R: RegistryReader + ?Sized>(
    registry: &R,
    class: &AssociationClass,
    is_default: bool,
) -> Option<FileApplication> {
    match class {
        AssociationClass::ProgId(progid) => {
            if !registry.key_exists(RegistryHive::Classes, progid) {
                return None;
            }
            let name = progid_display_name(registry, progid).unwrap_or_else(|| progid.clone());
            Some(FileApplication {
                id: progid_id(progid),
                name,
                is_default,
            })
        }
        AssociationClass::Application(exe) => {
            let shell_key = format!("{APPLICATIONS_PREFIX}{exe}\\shell\\open\\command");
            if !registry.key_exists(RegistryHive::Classes, &shell_key)
                && app_paths_program(registry, exe).is_none()
            {
                return None;
            }
            Some(FileApplication {
                id: application_id(exe),
                name: application_display_name(registry, exe),
                is_default,
            })
        }
    }
}

fn push_candidate<R: RegistryReader + ?Sized>(
    registry: &R,
    class: &AssociationClass,
    is_default: bool,
    seen: &mut Vec<String>,
    candidates: &mut Vec<FileApplication>,
) {
    if candidates.len() >= MAX_FILE_APPLICATIONS {
        return;
    }
    let tentative_id = match class {
        AssociationClass::ProgId(progid) => progid_id(progid),
        AssociationClass::Application(exe) => application_id(exe),
    };
    let tentative_key = tentative_id.to_ascii_lowercase();
    if seen.iter().any(|id| id == &tentative_key) {
        return;
    }
    let Some(application) = resolve_candidate(registry, class, is_default) else {
        return;
    };
    seen.push(tentative_key);
    candidates.push(application);
}

/// Enumerates the applications registered for a lowercase `.ext` extension.
pub fn applications_for_extension<R: RegistryReader + ?Sized>(
    registry: &R,
    extension: Option<&str>,
) -> Vec<FileApplication> {
    let Some(extension) = extension else {
        return Vec::new();
    };
    let file_exts_key =
        format!("Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\FileExts\\{extension}");
    let user_choice_key = format!("{file_exts_key}\\UserChoice");
    let mut seen: Vec<String> = Vec::new();
    let mut candidates: Vec<FileApplication> = Vec::new();

    // Per-user default first, then the machine default ProgId.
    let default_class = registry
        .read_string(RegistryHive::CurrentUser, &user_choice_key, Some("ProgId"))
        .or_else(|| registry.read_string(RegistryHive::Classes, extension, None))
        .and_then(|raw| parse_association_class(&raw));
    if let Some(class) = &default_class {
        push_candidate(registry, class, true, &mut seen, &mut candidates);
    }

    // Explicit per-user and machine "open with" ProgIds.
    for (hive, key) in [
        (
            RegistryHive::CurrentUser,
            format!("{file_exts_key}\\OpenWithProgids"),
        ),
        (
            RegistryHive::Classes,
            format!("{extension}\\OpenWithProgids"),
        ),
    ] {
        for name in registry.value_names(hive, &key) {
            if let Some(class) = parse_association_class(&name) {
                push_candidate(registry, &class, false, &mut seen, &mut candidates);
            }
        }
    }

    // OpenWithList entries in MRU order; values are bare executable names.
    let open_with_list_key = format!("{file_exts_key}\\OpenWithList");
    let open_with_list = registry.string_values(RegistryHive::CurrentUser, &open_with_list_key);
    for exe in ordered_open_with_list(&open_with_list) {
        if let Some(exe) = valid_executable_name(&exe) {
            push_candidate(
                registry,
                &AssociationClass::Application(exe.to_owned()),
                false,
                &mut seen,
                &mut candidates,
            );
        }
    }
    let machine_open_with_list =
        registry.string_values(RegistryHive::Classes, &format!("{extension}\\OpenWithList"));
    for exe in ordered_open_with_list(&machine_open_with_list) {
        if let Some(exe) = valid_executable_name(&exe) {
            push_candidate(
                registry,
                &AssociationClass::Application(exe.to_owned()),
                false,
                &mut seen,
                &mut candidates,
            );
        }
    }

    candidates
}

/// Orders `OpenWithList` values by the `MRUList` string, then by their names.
fn ordered_open_with_list(values: &[(String, String)]) -> Vec<String> {
    let mut ordered = Vec::new();
    if let Some((_, mru_list)) = values
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("MRUList"))
    {
        for letter in mru_list.chars() {
            let name = letter.to_string();
            if let Some((_, value)) = values
                .iter()
                .find(|(candidate, _)| candidate.eq_ignore_ascii_case(&name))
            {
                ordered.push(value.clone());
            }
        }
    }
    for (name, value) in values {
        if name.eq_ignore_ascii_case("MRUList") {
            continue;
        }
        ordered.push(value.clone());
    }
    ordered
}

/// Validates an opaque application id against the file type's current association list and
/// derives the launch target. Any id that is not currently enumerated is rejected, so a
/// renderer cannot inject arbitrary ProgIds or executable paths.
fn open_target_for_id<R: RegistryReader + ?Sized>(
    registry: &R,
    extension: Option<&str>,
    application_id: &str,
) -> Option<OpenTarget> {
    let matched = applications_for_extension(registry, extension)
        .into_iter()
        .find(|application| application.id.eq_ignore_ascii_case(application_id))?;
    if let Some(progid) = strip_prefix_ignore_case(&matched.id, PROGID_ID_PREFIX) {
        return valid_prog_id(progid).map(|progid| OpenTarget::ShellClass(progid.to_owned()));
    }
    let exe = strip_prefix_ignore_case(&matched.id, APPLICATION_ID_PREFIX)?;
    let exe = valid_executable_name(exe)?;
    if registry.key_exists(
        RegistryHive::Classes,
        &format!("{APPLICATIONS_PREFIX}{exe}\\shell\\open\\command"),
    ) {
        return Some(OpenTarget::ShellClass(format!(
            "{APPLICATIONS_PREFIX}{exe}"
        )));
    }
    app_paths_program(registry, exe).map(OpenTarget::Executable)
}

fn validate_local_target(method: &str, target: &FileApplicationTarget) -> Result<(), String> {
    if target.is_remote {
        return Err(format!("{method} is not supported for remote file targets"));
    }
    Ok(())
}

/// `getFileApplications`: returns the file type's registered applications as
/// `{id, name, isDefault}` objects.
pub fn get_file_applications(target: &FileApplicationTarget) -> Result<Value, String> {
    validate_local_target("getFileApplications", target)?;
    if target.path_kind == FilePathKind::Directory {
        // Directories have no "open with" association list.
        return Ok(Value::Array(Vec::new()));
    }
    let extension = normalized_extension(&target.path);
    #[cfg(target_os = "windows")]
    {
        let registry = windows_registry::WindowsRegistry::new();
        Ok(Value::Array(
            applications_for_extension(&registry, extension.as_deref())
                .into_iter()
                .map(FileApplication::into_json)
                .collect(),
        ))
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = extension;
        Ok(Value::Array(Vec::new()))
    }
}

/// `openFileWithApplication`: opens `target.path` with one enumerated association.
///
/// Executable-like targets keep the same native confirmation as `openExternalFile`; cancelling
/// is reported as `{ success: true, cancelled: true }`. Structural problems (remote target,
/// directory, unknown association) are explicit errors; shell launch failures are returned as
/// `{ success: false, error }` so the caller can surface them.
pub async fn open_file_with_application(
    app: &tauri::AppHandle,
    application_id: &str,
    target: &FileApplicationTarget,
) -> Result<Value, String> {
    use tauri::Manager;

    validate_local_target("openFileWithApplication", target)?;
    if target.path_kind == FilePathKind::Directory {
        return Err("openFileWithApplication is not supported for directories".to_owned());
    }
    let application_id = application_id.trim();
    if application_id.is_empty() {
        return Err(
            "invalid arguments for openFileWithApplication: applicationId must not be empty"
                .to_owned(),
        );
    }
    let raw_path = target.path.trim();
    if raw_path.contains('\0') || raw_path.contains('"') {
        return Ok(json!({ "success": false, "error": "invalid path" }));
    }
    let input = std::path::Path::new(raw_path);
    if !input.is_absolute() {
        return Ok(json!({ "success": false, "error": "path must be absolute" }));
    }
    if !input.is_file() {
        return Ok(json!({
            "success": false,
            "error": "path does not exist or is not a file"
        }));
    }
    let resolved = crate::platform::open::resolve_target_path(input);
    if crate::platform::open::is_executable_file_path(input)
        || crate::platform::open::is_executable_file_path(&resolved)
    {
        let file_name = resolved
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| raw_path.to_owned());
        let locale = app
            .state::<crate::platform::PlatformManager>()
            .current_locale();
        let copy = crate::platform::open::executable_confirm_copy(&locale, &file_name);
        if !crate::platform::dialogs::confirm_executable_open(app, &copy).await? {
            return Ok(json!({ "success": true, "cancelled": true }));
        }
    }
    let extension = normalized_extension(&resolved.to_string_lossy());
    #[cfg(target_os = "windows")]
    {
        let registry = windows_registry::WindowsRegistry::new();
        let Some(open_target) = open_target_for_id(&registry, extension.as_deref(), application_id)
        else {
            return Err(format!(
                "unknown file application association: {application_id}"
            ));
        };
        let file = resolved.to_string_lossy().into_owned();
        let owner = app
            .get_webview_window("main")
            .and_then(|window| window.hwnd().ok())
            .map(|handle| handle.0 as isize)
            .unwrap_or(0);
        let launch = match &open_target {
            OpenTarget::ShellClass(class) => {
                windows_shell::shell_open_with_class(owner, &file, class)
            }
            OpenTarget::Executable(program) => {
                windows_shell::shell_open_with_program(owner, &file, program)
            }
        };
        match launch {
            Ok(()) => Ok(json!({ "success": true })),
            Err(error) => Ok(json!({ "success": false, "error": error })),
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (extension, application_id);
        Ok(json!({
            "success": false,
            "error": "openFileWithApplication is not supported on this platform"
        }))
    }
}

#[cfg(target_os = "windows")]
mod windows_registry {
    use std::ffi::c_void;
    use std::ptr;

    use super::{RegistryHive, RegistryReader};

    type Hkey = isize;

    const KEY_READ: u32 = 0x0002_0019;
    const HKEY_CLASSES_ROOT: Hkey = 0x8000_0000u32 as i32 as isize;
    const HKEY_CURRENT_USER: Hkey = 0x8000_0001u32 as i32 as isize;
    const HKEY_LOCAL_MACHINE: Hkey = 0x8000_0002u32 as i32 as isize;
    const ERROR_SUCCESS: i32 = 0;
    const ERROR_MORE_DATA: i32 = 234;
    const REG_SZ: u32 = 1;
    const REG_EXPAND_SZ: u32 = 2;
    const RRF_RT_REG_SZ: u32 = 0x0000_0002;
    const RRF_RT_REG_EXPAND_SZ: u32 = 0x0000_0004;
    const INITIAL_VALUE_BUFFER: usize = 2048;

    #[link(name = "advapi32")]
    extern "system" {
        fn RegGetValueW(
            hkey: Hkey,
            sub_key: *const u16,
            value: *const u16,
            flags: u32,
            value_type: *mut u32,
            data: *mut c_void,
            data_size: *mut u32,
        ) -> i32;
        fn RegOpenKeyExW(
            hkey: Hkey,
            sub_key: *const u16,
            options: u32,
            sam_desired: u32,
            result: *mut Hkey,
        ) -> i32;
        fn RegEnumValueW(
            hkey: Hkey,
            index: u32,
            value_name: *mut u16,
            value_name_length: *mut u32,
            reserved: *mut u32,
            value_type: *mut u32,
            data: *mut u8,
            data_length: *mut u32,
        ) -> i32;
        fn RegQueryValueExW(
            hkey: Hkey,
            value_name: *const u16,
            reserved: *mut u32,
            value_type: *mut u32,
            data: *mut u8,
            data_length: *mut u32,
        ) -> i32;
        fn RegCloseKey(hkey: Hkey) -> i32;
    }

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn hive_handle(hive: RegistryHive) -> Hkey {
        match hive {
            RegistryHive::CurrentUser => HKEY_CURRENT_USER,
            RegistryHive::LocalMachine => HKEY_LOCAL_MACHINE,
            RegistryHive::Classes => HKEY_CLASSES_ROOT,
        }
    }

    fn decode_wide_text(data: &[u8]) -> String {
        let units: Vec<u16> = data
            .as_chunks::<2>()
            .0
            .iter()
            .map(|chunk| u16::from_le_bytes(*chunk))
            .collect();
        let end = units
            .iter()
            .position(|&unit| unit == 0)
            .unwrap_or(units.len());
        String::from_utf16_lossy(&units[..end])
    }

    struct KeyHandle(Hkey);

    impl KeyHandle {
        fn raw(&self) -> Hkey {
            self.0
        }
    }

    impl Drop for KeyHandle {
        fn drop(&mut self) {
            // SAFETY: the handle came from RegOpenKeyExW and is closed exactly once.
            unsafe {
                RegCloseKey(self.0);
            }
        }
    }

    fn query_value(handle: Hkey, name: Option<&str>) -> Option<(u32, Vec<u8>)> {
        let wide_name = name.map(wide);
        let name_ptr = wide_name
            .as_ref()
            .map_or(ptr::null(), |value| value.as_ptr());
        let mut kind = 0_u32;
        let mut size = 0_u32;
        // SAFETY: reading a value description from a key opened by this module.
        let mut status = unsafe {
            RegQueryValueExW(
                handle,
                name_ptr,
                ptr::null_mut(),
                &mut kind,
                ptr::null_mut(),
                &mut size,
            )
        };
        if status != ERROR_SUCCESS {
            return None;
        }
        for _ in 0..3 {
            let mut data = vec![0_u8; size.max(2) as usize];
            let mut actual = data.len() as u32;
            // SAFETY: the buffer is sized from the value's reported byte length.
            status = unsafe {
                RegQueryValueExW(
                    handle,
                    name_ptr,
                    ptr::null_mut(),
                    &mut kind,
                    data.as_mut_ptr(),
                    &mut actual,
                )
            };
            if status == ERROR_SUCCESS {
                data.truncate(actual as usize);
                return Some((kind, data));
            }
            if status != ERROR_MORE_DATA {
                return None;
            }
            size = actual;
        }
        None
    }

    pub(super) struct WindowsRegistry;

    impl WindowsRegistry {
        pub(super) fn new() -> Self {
            Self
        }

        fn open(&self, hive: RegistryHive, key: &str) -> Option<KeyHandle> {
            let wide_key = wide(key);
            let mut handle: Hkey = 0;
            // SAFETY: opening a read-only registry key with a NUL-terminated subkey.
            let status = unsafe {
                RegOpenKeyExW(
                    hive_handle(hive),
                    wide_key.as_ptr(),
                    0,
                    KEY_READ,
                    &mut handle,
                )
            };
            (status == ERROR_SUCCESS && handle != 0).then_some(KeyHandle(handle))
        }
    }

    impl RegistryReader for WindowsRegistry {
        fn read_string(&self, hive: RegistryHive, key: &str, name: Option<&str>) -> Option<String> {
            let wide_key = wide(key);
            let wide_name = name.map(wide);
            let name_ptr = wide_name
                .as_ref()
                .map_or(ptr::null(), |value| value.as_ptr());
            let mut buffer = vec![0_u8; INITIAL_VALUE_BUFFER];
            let mut size = buffer.len() as u32;
            let mut kind = 0_u32;
            // SAFETY: RegGetValueW copies at most `size` bytes into `buffer`.
            let mut status = unsafe {
                RegGetValueW(
                    hive_handle(hive),
                    wide_key.as_ptr(),
                    name_ptr,
                    RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ,
                    &mut kind,
                    buffer.as_mut_ptr().cast(),
                    &mut size,
                )
            };
            if status == ERROR_MORE_DATA {
                buffer = vec![0_u8; size as usize];
                let mut retried_size = size;
                // SAFETY: the buffer now matches the required byte length.
                status = unsafe {
                    RegGetValueW(
                        hive_handle(hive),
                        wide_key.as_ptr(),
                        name_ptr,
                        RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ,
                        &mut kind,
                        buffer.as_mut_ptr().cast(),
                        &mut retried_size,
                    )
                };
                size = retried_size;
            }
            if status != ERROR_SUCCESS {
                return None;
            }
            buffer.truncate((size as usize).min(buffer.len()));
            Some(decode_wide_text(&buffer))
        }

        fn value_names(&self, hive: RegistryHive, key: &str) -> Vec<String> {
            let Some(handle) = self.open(hive, key) else {
                return Vec::new();
            };
            let mut names = Vec::new();
            let mut index = 0_u32;
            loop {
                let mut buffer = [0_u16; 512];
                let mut length = buffer.len() as u32;
                // SAFETY: enumerating value names on the opened key; no data is requested.
                let status = unsafe {
                    RegEnumValueW(
                        handle.raw(),
                        index,
                        buffer.as_mut_ptr(),
                        &mut length,
                        ptr::null_mut(),
                        ptr::null_mut(),
                        ptr::null_mut(),
                        ptr::null_mut(),
                    )
                };
                if status == ERROR_SUCCESS {
                    let name = String::from_utf16_lossy(&buffer[..length as usize]);
                    if !name.is_empty() {
                        names.push(name);
                    }
                    index += 1;
                    continue;
                }
                if status == ERROR_MORE_DATA {
                    let mut larger = vec![0_u16; length.max(512) as usize + 1];
                    let mut larger_length = larger.len() as u32;
                    // SAFETY: retrying with a buffer sized from the reported name length.
                    let retry = unsafe {
                        RegEnumValueW(
                            handle.raw(),
                            index,
                            larger.as_mut_ptr(),
                            &mut larger_length,
                            ptr::null_mut(),
                            ptr::null_mut(),
                            ptr::null_mut(),
                            ptr::null_mut(),
                        )
                    };
                    if retry == ERROR_SUCCESS {
                        let name = String::from_utf16_lossy(&larger[..larger_length as usize]);
                        if !name.is_empty() {
                            names.push(name);
                        }
                        index += 1;
                        continue;
                    }
                }
                break;
            }
            names
        }

        fn string_values(&self, hive: RegistryHive, key: &str) -> Vec<(String, String)> {
            let names = self.value_names(hive, key);
            let Some(handle) = self.open(hive, key) else {
                return Vec::new();
            };
            let mut values = Vec::new();
            for name in names {
                if let Some((kind, data)) = query_value(handle.raw(), Some(&name)) {
                    if kind == REG_SZ || kind == REG_EXPAND_SZ {
                        values.push((name, decode_wide_text(&data)));
                    }
                }
            }
            values
        }

        fn key_exists(&self, hive: RegistryHive, key: &str) -> bool {
            self.open(hive, key).is_some()
        }
    }
}

#[cfg(target_os = "windows")]
mod windows_shell {
    use std::ffi::c_void;
    use std::ptr;

    type Hinstance = isize;

    const SEE_MASK_NOASYNC: u32 = 0x0000_0100;
    const SEE_MASK_FLAG_NO_UI: u32 = 0x0000_0400;
    const SEE_MASK_CLASSNAME: u32 = 0x0001_0000;
    const SW_SHOWNORMAL: i32 = 1;

    #[repr(C)]
    struct ShellExecuteInfo {
        cb_size: u32,
        f_mask: u32,
        hwnd: isize,
        lp_verb: *const u16,
        lp_file: *const u16,
        lp_parameters: *const u16,
        lp_directory: *const u16,
        n_show: i32,
        h_inst_app: Hinstance,
        lp_id_list: *mut c_void,
        lp_class: *const u16,
        h_key_class: isize,
        dw_hot_key: u32,
        h_icon: isize,
        h_process: isize,
    }

    #[link(name = "shell32")]
    extern "system" {
        fn ShellExecuteExW(info: *mut ShellExecuteInfo) -> i32;
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GetLastError() -> u32;
    }

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn execute(mut info: ShellExecuteInfo) -> Result<(), String> {
        info.cb_size = std::mem::size_of::<ShellExecuteInfo>() as u32;
        // SAFETY: ShellExecuteExW reads the fully populated SHELLEXECUTEINFOW layout.
        let launched = unsafe { ShellExecuteExW(&mut info) };
        if launched != 0 {
            return Ok(());
        }
        // SAFETY: GetLastError is read immediately after the failed shell call.
        let code = unsafe { GetLastError() };
        if code == 0 {
            Err("failed to open the file: the shell refused the request".to_owned())
        } else {
            Err(format!("failed to open the file (Windows error {code})"))
        }
    }

    /// Opens `file` with an explicit shell file class (`ProgId` or `Applications\<exe>`).
    pub(super) fn shell_open_with_class(
        owner: isize,
        file: &str,
        class: &str,
    ) -> Result<(), String> {
        let verb = wide("open");
        let file = wide(file);
        let class = wide(class);
        execute(ShellExecuteInfo {
            cb_size: 0,
            f_mask: SEE_MASK_NOASYNC | SEE_MASK_FLAG_NO_UI | SEE_MASK_CLASSNAME,
            hwnd: owner,
            lp_verb: verb.as_ptr(),
            lp_file: file.as_ptr(),
            lp_parameters: ptr::null(),
            lp_directory: ptr::null(),
            n_show: SW_SHOWNORMAL,
            h_inst_app: 0,
            lp_id_list: ptr::null_mut(),
            lp_class: class.as_ptr(),
            h_key_class: 0,
            dw_hot_key: 0,
            h_icon: 0,
            h_process: 0,
        })
    }

    /// Launches an `App Paths` executable with the file as its only parameter.
    pub(super) fn shell_open_with_program(
        owner: isize,
        file: &str,
        program: &str,
    ) -> Result<(), String> {
        let program_path = std::path::Path::new(program);
        if !program_path.is_absolute() || !program_path.is_file() {
            return Err("the associated application executable is not available".to_owned());
        }
        if file.contains('"') {
            return Err("invalid path".to_owned());
        }
        let verb = wide("open");
        let program = wide(program);
        let parameters = wide(&format!("\"{file}\""));
        execute(ShellExecuteInfo {
            cb_size: 0,
            f_mask: SEE_MASK_NOASYNC | SEE_MASK_FLAG_NO_UI,
            hwnd: owner,
            lp_verb: verb.as_ptr(),
            lp_file: program.as_ptr(),
            lp_parameters: parameters.as_ptr(),
            lp_directory: ptr::null(),
            n_show: SW_SHOWNORMAL,
            h_inst_app: 0,
            lp_id_list: ptr::null_mut(),
            lp_class: ptr::null(),
            h_key_class: 0,
            dw_hot_key: 0,
            h_icon: 0,
            h_process: 0,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, HashSet};

    use serde_json::json;

    use super::*;

    #[derive(Default)]
    struct FakeRegistry {
        strings: HashMap<(RegistryHive, String, Option<String>), String>,
        names: HashMap<(RegistryHive, String), Vec<String>>,
        keys: HashSet<(RegistryHive, String)>,
    }

    fn key_id(hive: RegistryHive, key: &str) -> (RegistryHive, String) {
        (hive, key.to_ascii_lowercase())
    }

    impl FakeRegistry {
        fn set(mut self, hive: RegistryHive, key: &str, name: Option<&str>, value: &str) -> Self {
            self.strings.insert(
                (
                    hive,
                    key.to_ascii_lowercase(),
                    name.map(str::to_ascii_lowercase),
                ),
                value.to_owned(),
            );
            self.keys.insert(key_id(hive, key));
            self
        }

        fn names(mut self, hive: RegistryHive, key: &str, names: &[&str]) -> Self {
            self.names.insert(
                key_id(hive, key),
                names.iter().map(|name| (*name).to_owned()).collect(),
            );
            self.keys.insert(key_id(hive, key));
            self
        }

        fn key(mut self, hive: RegistryHive, key: &str) -> Self {
            self.keys.insert(key_id(hive, key));
            self
        }

        fn with_shell_command(self, exe: &str) -> Self {
            self.key(
                RegistryHive::Classes,
                &format!("Applications\\{exe}\\shell\\open\\command"),
            )
        }
    }

    impl RegistryReader for FakeRegistry {
        fn read_string(&self, hive: RegistryHive, key: &str, name: Option<&str>) -> Option<String> {
            self.strings
                .get(&(
                    hive,
                    key.to_ascii_lowercase(),
                    name.map(str::to_ascii_lowercase),
                ))
                .cloned()
        }

        fn value_names(&self, hive: RegistryHive, key: &str) -> Vec<String> {
            self.names
                .get(&key_id(hive, key))
                .cloned()
                .unwrap_or_default()
        }

        fn string_values(&self, hive: RegistryHive, key: &str) -> Vec<(String, String)> {
            self.value_names(hive, key)
                .into_iter()
                .filter_map(|name| {
                    self.read_string(hive, key, Some(&name))
                        .map(|value| (name, value))
                })
                .collect()
        }

        fn key_exists(&self, hive: RegistryHive, key: &str) -> bool {
            self.keys.contains(&key_id(hive, key))
        }
    }

    fn extension_file_exts_key() -> &'static str {
        "Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\FileExts\\.txt"
    }

    fn sample_registry() -> FakeRegistry {
        FakeRegistry::default()
            .set(
                RegistryHive::CurrentUser,
                &format!("{}\\UserChoice", extension_file_exts_key()),
                Some("ProgId"),
                "txtfile",
            )
            .key(RegistryHive::Classes, "txtfile")
            .set(RegistryHive::Classes, "txtfile", None, "Text Document")
            .names(
                RegistryHive::CurrentUser,
                &format!("{}\\OpenWithProgids", extension_file_exts_key()),
                &[
                    "Applications\\code.exe",
                    "ChromeHTML",
                    "Applications\\CODE.EXE",
                ],
            )
            .with_shell_command("code.exe")
            .set(
                RegistryHive::Classes,
                "Applications\\code.exe",
                Some("FriendlyAppName"),
                "Visual Studio Code",
            )
            .key(RegistryHive::Classes, "ChromeHTML")
            .set(
                RegistryHive::Classes,
                "ChromeHTML\\Application",
                Some("ApplicationName"),
                "Google Chrome",
            )
            .names(
                RegistryHive::CurrentUser,
                &format!("{}\\OpenWithList", extension_file_exts_key()),
                &["MRUList", "a", "b"],
            )
            .set(
                RegistryHive::CurrentUser,
                &format!("{}\\OpenWithList", extension_file_exts_key()),
                Some("MRUList"),
                "ba",
            )
            .set(
                RegistryHive::CurrentUser,
                &format!("{}\\OpenWithList", extension_file_exts_key()),
                Some("a"),
                "notepad.exe",
            )
            .set(
                RegistryHive::CurrentUser,
                &format!("{}\\OpenWithList", extension_file_exts_key()),
                Some("b"),
                "wordpad.exe",
            )
            .with_shell_command("notepad.exe")
            .with_shell_command("wordpad.exe")
            .set(
                RegistryHive::Classes,
                "Applications\\wordpad.exe",
                Some("FriendlyAppName"),
                "WordPad",
            )
    }

    #[test]
    fn enumeration_orders_default_then_registered_applications() {
        let registry = sample_registry();
        let applications = applications_for_extension(&registry, Some(".txt"));
        let ids: Vec<&str> = applications
            .iter()
            .map(|application| application.id.as_str())
            .collect();
        assert_eq!(
            ids,
            vec![
                "progid:txtfile",
                "openwith:code.exe",
                "progid:ChromeHTML",
                "openwith:wordpad.exe",
                "openwith:notepad.exe",
            ]
        );
        assert!(applications[0].is_default);
        assert_eq!(applications[0].name, "Text Document");
        assert_eq!(applications[1].name, "Visual Studio Code");
        assert_eq!(applications[2].name, "Google Chrome");
        assert_eq!(applications[3].name, "WordPad");
        // No FriendlyAppName: falls back to the executable stem.
        assert_eq!(applications[4].name, "notepad");
        assert!(applications[1..]
            .iter()
            .all(|application| !application.is_default));
    }

    #[test]
    fn user_choice_may_address_an_application_class_directly() {
        let registry = FakeRegistry::default()
            .set(
                RegistryHive::CurrentUser,
                "Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\FileExts\\.pdf\\UserChoice",
                Some("ProgId"),
                "Applications\\msedge.exe",
            )
            .with_shell_command("msedge.exe")
            .set(
                RegistryHive::Classes,
                "Applications\\msedge.exe",
                Some("FriendlyAppName"),
                "Microsoft Edge",
            );
        let applications = applications_for_extension(&registry, Some(".pdf"));
        assert_eq!(applications.len(), 1);
        assert_eq!(applications[0].id, "openwith:msedge.exe");
        assert_eq!(applications[0].name, "Microsoft Edge");
        assert!(applications[0].is_default);
    }

    #[test]
    fn unsafe_or_unregistered_registry_names_are_ignored() {
        let registry = FakeRegistry::default()
            .names(
                RegistryHive::CurrentUser,
                &format!("{}\\OpenWithProgids", extension_file_exts_key()),
                &[
                    "..\\evil",
                    "Applications\\..\\..\\evil.exe",
                    "bad progid",
                    "MissingProgId",
                    "Application\\\\server\\share\\x.exe",
                ],
            )
            .names(
                RegistryHive::CurrentUser,
                &format!("{}\\OpenWithList", extension_file_exts_key()),
                &["a", "b", "c"],
            )
            .set(
                RegistryHive::CurrentUser,
                &format!("{}\\OpenWithList", extension_file_exts_key()),
                Some("a"),
                "..\\evil.exe",
            )
            .set(
                RegistryHive::CurrentUser,
                &format!("{}\\OpenWithList", extension_file_exts_key()),
                Some("b"),
                "C:\\Windows\\notepad.exe",
            )
            .set(
                RegistryHive::CurrentUser,
                &format!("{}\\OpenWithList", extension_file_exts_key()),
                Some("c"),
                "notepad.exe",
            )
            .with_shell_command("notepad.exe");
        let applications = applications_for_extension(&registry, Some(".txt"));
        assert_eq!(applications.len(), 1);
        assert_eq!(applications[0].id, "openwith:notepad.exe");
        assert_eq!(applications[0].name, "notepad");
    }

    #[test]
    fn applications_without_shell_or_app_paths_are_skipped() {
        let registry = FakeRegistry::default()
            .key(RegistryHive::Classes, "GhostApp")
            .with_shell_command("real.exe")
            .set(
                RegistryHive::LocalMachine,
                "Software\\Microsoft\\Windows\\CurrentVersion\\App Paths\\apppath.exe",
                None,
                "\"C:\\Tools\\AppPath.exe\"",
            )
            .names(
                RegistryHive::CurrentUser,
                &format!("{}\\OpenWithProgids", extension_file_exts_key()),
                &[
                    "GhostApp",
                    "Applications\\missing.exe",
                    "Applications\\real.exe",
                    "Applications\\apppath.exe",
                ],
            );
        let applications = applications_for_extension(&registry, Some(".txt"));
        let ids: Vec<&str> = applications
            .iter()
            .map(|application| application.id.as_str())
            .collect();
        assert_eq!(
            ids,
            vec![
                "progid:GhostApp",
                "openwith:real.exe",
                "openwith:apppath.exe"
            ]
        );
    }

    #[test]
    fn open_targets_are_derived_only_from_enumerated_ids() {
        let registry = sample_registry();
        assert_eq!(
            open_target_for_id(&registry, Some(".txt"), "progid:txtfile"),
            Some(OpenTarget::ShellClass("txtfile".to_owned()))
        );
        assert_eq!(
            open_target_for_id(&registry, Some(".txt"), "PROGID:TxtFile"),
            Some(OpenTarget::ShellClass("txtfile".to_owned()))
        );
        assert_eq!(
            open_target_for_id(&registry, Some(".txt"), "openwith:code.exe"),
            Some(OpenTarget::ShellClass("Applications\\code.exe".to_owned()))
        );
        assert_eq!(
            open_target_for_id(&registry, Some(".txt"), "progid:evil"),
            None
        );
        assert_eq!(
            open_target_for_id(&registry, Some(".txt"), "openwith:..\\evil.exe"),
            None
        );
        assert_eq!(open_target_for_id(&registry, None, "progid:txtfile"), None);

        let app_paths_registry = FakeRegistry::default()
            .set(
                RegistryHive::LocalMachine,
                "Software\\Microsoft\\Windows\\CurrentVersion\\App Paths\\apppath.exe",
                None,
                "C:\\Tools\\AppPath.exe",
            )
            .names(
                RegistryHive::CurrentUser,
                &format!("{}\\OpenWithProgids", extension_file_exts_key()),
                &["Applications\\apppath.exe"],
            );
        assert_eq!(
            open_target_for_id(&app_paths_registry, Some(".txt"), "openwith:apppath.exe"),
            Some(OpenTarget::Executable("C:\\Tools\\AppPath.exe".to_owned()))
        );
    }

    #[test]
    fn extensions_normalize_for_windows_and_posix_paths() {
        assert_eq!(
            normalized_extension("C:\\dir\\A.TXT").as_deref(),
            Some(".txt")
        );
        assert_eq!(
            normalized_extension("/tmp/foo.tar.GZ").as_deref(),
            Some(".gz")
        );
        assert_eq!(
            normalized_extension("report.v2.pdf").as_deref(),
            Some(".pdf")
        );
        assert_eq!(normalized_extension("Makefile"), None);
        assert_eq!(normalized_extension("trailing."), None);
        assert_eq!(normalized_extension(".gitignore"), None);
        assert_eq!(normalized_extension("bad/weird\\name"), None);
    }

    #[test]
    fn target_parsing_validates_the_contract_shape() {
        assert_eq!(
            parse_file_application_target(
                "getFileApplications",
                &json!({ "path": " C:\\a\\b.txt ", "pathKind": "file" })
            )
            .unwrap(),
            FileApplicationTarget {
                path: "C:\\a\\b.txt".to_owned(),
                path_kind: FilePathKind::File,
                is_remote: false,
            }
        );
        let remote = parse_file_application_target(
            "getFileApplications",
            &json!({
                "path": "C:\\a\\b.txt",
                "pathKind": "file",
                "remoteTarget": { "kind": "ssh", "host": "example.com" },
                "workspaceIdentity": "ws-1"
            }),
        )
        .unwrap();
        assert!(remote.is_remote);

        for invalid in [
            json!(null),
            json!("path"),
            json!({ "pathKind": "file" }),
            json!({ "path": "", "pathKind": "file" }),
            json!({ "path": 5, "pathKind": "file" }),
            json!({ "path": "a", "pathKind": "folder" }),
            json!({ "path": "a" }),
            json!({ "path": "a", "pathKind": "file", "remoteTarget": "rdp" }),
            json!({ "path": "a", "pathKind": "file", "workspaceIdentity": 7 }),
        ] {
            assert!(
                parse_file_application_target("getFileApplications", &invalid).is_err(),
                "expected {invalid} to be rejected"
            );
        }
    }

    #[test]
    fn remote_targets_and_directories_are_rejected_for_enumeration() {
        let remote = FileApplicationTarget {
            path: "C:\\a\\b.txt".to_owned(),
            path_kind: FilePathKind::File,
            is_remote: true,
        };
        let error = get_file_applications(&remote).unwrap_err();
        assert_eq!(
            error,
            "getFileApplications is not supported for remote file targets"
        );

        let directory = FileApplicationTarget {
            path: "C:\\a".to_owned(),
            path_kind: FilePathKind::Directory,
            is_remote: false,
        };
        assert_eq!(get_file_applications(&directory).unwrap(), json!([]));
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_registry_ffi_reads_stable_machine_values() {
        let registry = windows_registry::WindowsRegistry::new();
        let version_key = "SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion";
        let build = registry
            .read_string(
                RegistryHive::LocalMachine,
                version_key,
                Some("CurrentBuildNumber"),
            )
            .expect("CurrentBuildNumber must be readable on Windows");
        assert!(
            !build.is_empty() && build.chars().all(|ch| ch.is_ascii_digit()),
            "unexpected build number: {build}"
        );
        assert!(
            registry
                .value_names(RegistryHive::LocalMachine, version_key)
                .iter()
                .any(|name| name.eq_ignore_ascii_case("CurrentBuildNumber")),
            "RegEnumValueW should enumerate CurrentBuildNumber"
        );
        assert!(registry.key_exists(RegistryHive::Classes, ".txt"));
        assert!(!registry.key_exists(
            RegistryHive::Classes,
            "WitCodeMissingProbeKey\\DefinitelyMissing"
        ));
    }
}
