//! ARP (Add/Remove Programs) registry access for the Velopack MSI.
//!
//! Velopack's MSI registers itself under
//! `HKLM|HKCU\Software\Microsoft\Windows\CurrentVersion\Uninstall\MSI:WitCode`.
//! After `msiexec /i` succeeds, the installer rewrites:
//! - adds `WitCodeMsiProductCode` (REG_SZ, `{GUID}` parsed from UninstallString)
//! - `UninstallString`    = `"<dir>\uninstall.exe"`
//! - `QuietUninstallString` = `"<dir>\uninstall.exe" --silent`
//!
//! The uninstaller recursively removes this key from both hives after
//! `msiexec /x`, because in-app Velopack updates can leave a partial key.

use crate::guid::{find_product_code_in_command, normalize_product_code, resolve_product_code};
use crate::pathcheck::dirs_equal;
use crate::plan::InstalledSnapshot;
use crate::{
    Scope, APP_STUB_EXE_NAME, ARP_FULL_SUBKEY, MSI_PRODUCT_CODE_VALUE, PRODUCT_NAME,
    UNINSTALLER_EXE_NAME, UNINSTALL_REG_SUBKEY,
};
use std::io;
use std::path::Path;
use winreg::enums::{
    HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ, KEY_SET_VALUE, KEY_WOW64_32KEY,
    KEY_WOW64_64KEY,
};
use winreg::RegKey;

/// Fallback publisher matching the Velopack MSI `Manufacturer` property and
/// the default Add/Remove Programs publisher.
pub const DEFAULT_PUBLISHER: &str = "杭州空雨不流泪个人工作室 KYBLL .Inc";

/// Metadata of a standard MSI ARP entry under
/// `HKLM|HKCU\Software\Microsoft\Windows\CurrentVersion\Uninstall\{GUID}`.
///
/// Per-user MSI installs may not create the Velopack-shaped `MSI:WitCode` key,
/// but the standard Windows Installer ARP entry still exists. This struct is
/// fed to a pure selector so the installer can recover the ProductCode (and
/// Publisher) without depending on `MSI:WitCode`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MsiArpCandidate {
    /// Hive the standard entry was read from (HKLM => `Scope::All`, HKCU =>
    /// `Scope::Current`). It is informational: Windows Installer may place a
    /// per-user product in either hive when the caller is elevated.
    pub hive: Scope,
    /// Braced GUID matching the ARP subkey name.
    pub product_code: String,
    pub display_name: Option<String>,
    pub display_version: Option<String>,
    pub install_location: Option<String>,
    pub publisher: Option<String>,
    pub install_source: Option<String>,
}

/// The visible Add/Remove Programs values written when creating a missing
/// `MSI:WitCode` key from a recovered standard MSI entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VisibleArpValues {
    pub display_name: String,
    pub display_version: String,
    pub display_icon: String,
    pub publisher: String,
    pub install_location: String,
    pub no_modify: u32,
    pub no_repair: u32,
    pub msi_product_code: String,
    pub uninstall_string: String,
    pub quiet_uninstall_string: String,
}

/// Why the standard MSI ARP lookup did not produce a single ProductCode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MsiArpSelectionError {
    NotFound,
    Ambiguous(Vec<String>),
}

/// Values read from an `MSI:WitCode` ARP key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArpEntry {
    /// Hive the key was read from: HKLM => `Scope::All`, HKCU => `Scope::Current`.
    pub hive: Scope,
    pub display_name: Option<String>,
    pub display_version: Option<String>,
    pub display_icon: Option<String>,
    pub publisher: Option<String>,
    pub uninstall_string: Option<String>,
    pub quiet_uninstall_string: Option<String>,
    pub install_location: Option<String>,
    pub msi_product_code: Option<String>,
    pub no_modify: Option<u32>,
    pub no_repair: Option<u32>,
}

impl ArpEntry {
    /// Resolves the MSI ProductCode from the ARP values.
    pub fn product_code(&self) -> Option<String> {
        resolve_product_code(
            self.msi_product_code.as_deref(),
            self.uninstall_string.as_deref(),
            self.quiet_uninstall_string.as_deref(),
        )
    }

    /// Converts the entry into the pure planning snapshot.
    pub fn snapshot(&self) -> InstalledSnapshot {
        InstalledSnapshot {
            scope: Some(self.hive),
            version: self.display_version.clone(),
            install_dir: self.install_location.clone(),
            msi_product_code: self.msi_product_code.clone(),
            uninstall_string: self.uninstall_string.clone(),
            quiet_uninstall_string: self.quiet_uninstall_string.clone(),
        }
    }
}

/// Hive label used in error messages.
pub fn hive_label(scope: Scope) -> &'static str {
    match scope {
        Scope::All => "HKLM（所有用户）",
        Scope::Current => "HKCU（当前用户）",
    }
}

fn predef(scope: Scope) -> RegKey {
    match scope {
        Scope::All => RegKey::predef(HKEY_LOCAL_MACHINE),
        Scope::Current => RegKey::predef(HKEY_CURRENT_USER),
    }
}

fn get_string(key: &RegKey, name: &str) -> Option<String> {
    match key.get_value::<String, _>(name) {
        Ok(value) => {
            let trimmed = value.trim_end_matches('\0').trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        }
        Err(_) => None,
    }
}

/// Reads the ARP key for a specific hive. Returns `None` only when the key
/// itself does not exist.
pub fn read_arp(scope: Scope) -> Option<ArpEntry> {
    let root = predef(scope);
    let key = root.open_subkey(ARP_FULL_SUBKEY).ok()?;
    Some(ArpEntry {
        hive: scope,
        display_name: get_string(&key, "DisplayName"),
        display_version: get_string(&key, "DisplayVersion"),
        display_icon: get_string(&key, "DisplayIcon"),
        publisher: get_string(&key, "Publisher"),
        uninstall_string: get_string(&key, "UninstallString"),
        quiet_uninstall_string: get_string(&key, "QuietUninstallString"),
        install_location: get_string(&key, "InstallLocation"),
        msi_product_code: get_string(&key, MSI_PRODUCT_CODE_VALUE),
        no_modify: key.get_value::<u32, _>("NoModify").ok(),
        no_repair: key.get_value::<u32, _>("NoRepair").ok(),
    })
}

/// Reads installed information, preferring the machine-wide HKLM key over the
/// per-user HKCU key. This is also how the uninstaller chooses its scope.
pub fn read_installed_info() -> Option<ArpEntry> {
    read_arp(Scope::All).or_else(|| read_arp(Scope::Current))
}

/// All InstallLocation values found in HKLM and HKCU (used for "is this an
/// existing WitCode install directory" checks).
pub fn all_install_locations() -> Vec<String> {
    let mut locations = Vec::new();
    for scope in [Scope::All, Scope::Current] {
        if let Some(entry) = read_arp(scope) {
            if let Some(loc) = entry.install_location {
                if !loc.trim().is_empty() {
                    locations.push(loc);
                }
            }
        }
    }
    locations
}

/// True when the ARP key currently exists in the given hive.
pub fn arp_key_exists(scope: Scope) -> bool {
    predef(scope).open_subkey(ARP_FULL_SUBKEY).is_ok()
}

/// Pure helper for the strings written during ARP finalization.
///
/// Returns `(stored_product_code, uninstall_string, quiet_uninstall_string)`.
pub fn arp_command_strings(install_dir: &str, product_code: &str) -> (String, String, String) {
    let dir = install_dir.trim().trim_end_matches(['\\', '/']);
    let uninstaller = format!("{dir}\\{UNINSTALLER_EXE_NAME}");
    (
        product_code.to_string(),
        format!("\"{uninstaller}\""),
        format!("\"{uninstaller}\" --silent"),
    )
}

/// Parses a standard MSI ARP subkey name. Only braced `{GUID}` key names are
/// accepted; an unbraced GUID or arbitrary text returns `None`.
pub fn parse_msi_product_subkey(name: &str) -> Option<String> {
    let trimmed = name.trim();
    if !(trimmed.starts_with('{') && trimmed.ends_with('}')) {
        return None;
    }
    normalize_product_code(trimmed)
}

/// Compares a payload version with a standard MSI `DisplayVersion`.
///
/// MSI product versions are usually four-part (`1.0.0.0`) while the payload
/// version is three-part (`1.0.0`), so numeric versions are compared after
/// trimming trailing zero segments. Prerelease/non-numeric strings only match
/// literally.
pub fn msi_versions_match(payload_version: &str, display_version: &str) -> bool {
    let payload = payload_version.trim();
    let display = display_version.trim();
    if payload.eq_ignore_ascii_case(display) {
        return true;
    }
    fn numeric_parts(value: &str) -> Option<Vec<u32>> {
        if value.is_empty() {
            return None;
        }
        let mut parts = Vec::new();
        for segment in value.split('.') {
            if segment.is_empty() || !segment.chars().all(|c| c.is_ascii_digit()) {
                return None;
            }
            parts.push(segment.parse::<u32>().ok()?);
        }
        if parts.len() > 4 {
            return None;
        }
        while parts.len() > 1 && parts.last() == Some(&0) {
            parts.pop();
        }
        Some(parts)
    }
    match (numeric_parts(payload), numeric_parts(display)) {
        (Some(a), Some(b)) => a == b,
        _ => false,
    }
}

fn non_empty(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|s| !s.is_empty())
}

fn publisher_compatible(publisher: &str) -> bool {
    let trimmed = publisher.trim();
    if trimmed.is_empty() {
        return false;
    }
    if trimmed == DEFAULT_PUBLISHER {
        return true;
    }
    let lower = trimmed.to_ascii_lowercase();
    lower.contains("witcode") || lower.contains("kybll")
}

fn install_source_compatible(source: &str) -> bool {
    let trimmed = source.trim();
    if trimmed.is_empty() {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    lower.contains("witcode") || lower.contains("velopack")
}

fn metadata_compatible_without_location(candidate: &MsiArpCandidate) -> bool {
    non_empty(candidate.publisher.as_deref())
        .map(publisher_compatible)
        .unwrap_or(false)
        || non_empty(candidate.install_source.as_deref())
            .map(install_source_compatible)
            .unwrap_or(false)
}

fn merge_candidate(target: &mut MsiArpCandidate, other: &MsiArpCandidate) {
    if non_empty(target.display_name.as_deref()).is_none() {
        target.display_name = other.display_name.clone();
    }
    if non_empty(target.display_version.as_deref()).is_none() {
        target.display_version = other.display_version.clone();
    }
    if non_empty(target.install_location.as_deref()).is_none() {
        target.install_location = other.install_location.clone();
    }
    if non_empty(target.publisher.as_deref()).is_none() {
        target.publisher = other.publisher.clone();
    }
    if non_empty(target.install_source.as_deref()).is_none() {
        target.install_source = other.install_source.clone();
    }
}

/// Pure selection over standard MSI ARP entries.
///
/// A candidate matches when:
/// - its product code is a valid braced `{GUID}`;
/// - `DisplayName` is exactly `WitCode`;
/// - `DisplayVersion` matches the payload version (`1.0.0` vs `1.0.0.0`);
/// - its non-empty `InstallLocation` equals `target_dir`, or, when no
///   location is present, `Publisher` / `InstallSource` looks like WitCode.
///
/// Entries for the same ProductCode (e.g. mirrored 32/64-bit views or hives)
/// are merged. The result must be a single unique ProductCode; multiple
/// distinct matches are reported as `Ambiguous`.
pub fn select_unique_msi_candidate(
    candidates: &[MsiArpCandidate],
    expected_version: &str,
    target_dir: &str,
) -> Result<MsiArpCandidate, MsiArpSelectionError> {
    let mut matched: Vec<MsiArpCandidate> = Vec::new();
    for raw in candidates {
        let raw_code = raw.product_code.trim();
        if !(raw_code.starts_with('{') && raw_code.ends_with('}')) {
            continue;
        }
        let Some(product_code) = normalize_product_code(raw_code) else {
            continue;
        };
        if raw.display_name.as_deref().map(str::trim) != Some(PRODUCT_NAME) {
            continue;
        }
        let version_ok = raw
            .display_version
            .as_deref()
            .map(|v| msi_versions_match(expected_version, v))
            .unwrap_or(false);
        if !version_ok {
            continue;
        }
        let location = non_empty(raw.install_location.as_deref());
        let location_ok = match location {
            Some(loc) => dirs_equal(loc, target_dir),
            None => metadata_compatible_without_location(raw),
        };
        if !location_ok {
            continue;
        }

        let mut normalized = raw.clone();
        normalized.product_code = product_code;
        if let Some(existing) = matched
            .iter_mut()
            .find(|c| c.product_code == normalized.product_code)
        {
            merge_candidate(existing, &normalized);
        } else {
            matched.push(normalized);
        }
    }

    match matched.len() {
        0 => Err(MsiArpSelectionError::NotFound),
        1 => Ok(matched.remove(0)),
        _ => {
            let mut codes: Vec<String> = matched.into_iter().map(|c| c.product_code).collect();
            codes.sort();
            Err(MsiArpSelectionError::Ambiguous(codes))
        }
    }
}

fn is_not_found(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::NotFound || matches!(error.raw_os_error(), Some(2) | Some(3))
}

/// Scans standard MSI ARP entries below HKLM and HKCU in both 64-bit and
/// 32-bit registry views. Only `{GUID}` subkeys are read.
pub fn scan_msi_arp_candidates() -> Vec<MsiArpCandidate> {
    let mut candidates = Vec::new();
    for scope in [Scope::All, Scope::Current] {
        let root = predef(scope);
        for view in [KEY_WOW64_64KEY, KEY_WOW64_32KEY] {
            let flags = KEY_READ | view;
            let Ok(uninstall) = root.open_subkey_with_flags(UNINSTALL_REG_SUBKEY, flags) else {
                continue;
            };
            for key_name in uninstall.enum_keys().flatten() {
                let Some(product_code) = parse_msi_product_subkey(&key_name) else {
                    continue;
                };
                let Ok(key) = uninstall.open_subkey_with_flags(&key_name, flags) else {
                    continue;
                };
                candidates.push(MsiArpCandidate {
                    hive: scope,
                    product_code,
                    display_name: get_string(&key, "DisplayName"),
                    display_version: get_string(&key, "DisplayVersion"),
                    install_location: get_string(&key, "InstallLocation"),
                    publisher: get_string(&key, "Publisher"),
                    install_source: get_string(&key, "InstallSource"),
                });
            }
        }
    }
    candidates
}

/// Pure builder for the visible ARP values written to a newly created
/// `MSI:WitCode` key.
pub fn visible_arp_values(
    install_dir: &str,
    version: &str,
    product_code: &str,
    publisher: Option<&str>,
) -> VisibleArpValues {
    let trimmed_dir = install_dir.trim().trim_end_matches(['\\', '/']);
    let dir = if trimmed_dir.is_empty() {
        install_dir.trim()
    } else {
        trimmed_dir
    };
    let (msi_product_code, uninstall_string, quiet_uninstall_string) =
        arp_command_strings(dir, product_code);
    let publisher_value = non_empty(publisher)
        .unwrap_or(DEFAULT_PUBLISHER)
        .to_string();
    VisibleArpValues {
        display_name: PRODUCT_NAME.to_string(),
        display_version: version.trim().to_string(),
        display_icon: format!("{dir}\\{APP_STUB_EXE_NAME}"),
        publisher: publisher_value,
        install_location: format!("{dir}\\"),
        no_modify: 1,
        no_repair: 1,
        msi_product_code,
        uninstall_string,
        quiet_uninstall_string,
    }
}

fn write_string_value(key: &RegKey, name: &str, value: &str) -> Result<(), String> {
    key.set_value(name, &value.to_string())
        .map_err(|e| format!("写入 {name} 失败：{e}"))
}

fn write_dword_value(key: &RegKey, name: &str, value: u32) -> Result<(), String> {
    key.set_value(name, &value)
        .map_err(|e| format!("写入 {name} 失败：{e}"))
}

/// Writes all visible ARP values plus the three installer-specific values to
/// a freshly created `MSI:WitCode` key.
pub fn write_visible_arp_values(key: &RegKey, values: &VisibleArpValues) -> Result<(), String> {
    write_string_value(key, "DisplayName", &values.display_name)?;
    write_string_value(key, "DisplayVersion", &values.display_version)?;
    write_string_value(key, "DisplayIcon", &values.display_icon)?;
    write_string_value(key, "Publisher", &values.publisher)?;
    write_string_value(key, "InstallLocation", &values.install_location)?;
    write_dword_value(key, "NoModify", values.no_modify)?;
    write_dword_value(key, "NoRepair", values.no_repair)?;
    write_string_value(key, MSI_PRODUCT_CODE_VALUE, &values.msi_product_code)?;
    write_string_value(key, "UninstallString", &values.uninstall_string)?;
    write_string_value(key, "QuietUninstallString", &values.quiet_uninstall_string)?;
    Ok(())
}

fn rewrite_existing_arp(key: &RegKey, install_dir: &Path) -> Result<(), String> {
    let uninstall_string = get_string(key, "UninstallString");
    let quiet_string = get_string(key, "QuietUninstallString");
    let stored = get_string(key, MSI_PRODUCT_CODE_VALUE);
    let product_code = uninstall_string
        .as_deref()
        .and_then(find_product_code_in_command)
        .or_else(|| {
            quiet_string
                .as_deref()
                .and_then(find_product_code_in_command)
        })
        .or_else(|| stored.as_deref().and_then(normalize_product_code))
        .ok_or_else(|| "无法从 UninstallString 解析 MSI 产品代码。".to_string())?;

    let dir = install_dir.to_string_lossy();
    let (code_value, uninstall_value, quiet_value) = arp_command_strings(&dir, &product_code);
    write_string_value(key, MSI_PRODUCT_CODE_VALUE, &code_value)?;
    write_string_value(key, "UninstallString", &uninstall_value)?;
    write_string_value(key, "QuietUninstallString", &quiet_value)?;
    Ok(())
}

fn create_arp_from_standard_entry(
    scope: Scope,
    root: &RegKey,
    install_dir: &str,
    version: &str,
    candidate: &MsiArpCandidate,
) -> Result<(), String> {
    let values = visible_arp_values(
        install_dir,
        version,
        &candidate.product_code,
        candidate.publisher.as_deref(),
    );
    let (key, _) = root.create_subkey(ARP_FULL_SUBKEY).map_err(|e| {
        format!(
            "安装已完成，但无法创建 {} 的 WitCode 卸载注册信息（{}）：{e}",
            hive_label(scope),
            ARP_FULL_SUBKEY
        )
    })?;
    write_visible_arp_values(&key, &values).map_err(|e| {
        format!(
            "安装已完成，但无法写入 {} 的 WitCode 卸载注册信息：{e}",
            hive_label(scope)
        )
    })
}

/// Rewrites the ARP key after a successful MSI install.
///
/// When the Velopack-shaped `MSI:WitCode` key does not exist (observed with
/// per-user MSI installs on some Windows configurations), the standard MSI
/// ARP entry is scanned in both hives and registry views to recover the
/// ProductCode and Publisher, then `MSI:WitCode` is created in the install
/// scope's hive with the full visible ARP value set so Add/Remove Programs
/// and the bundled uninstaller work consistently.
pub fn finalize_arp(scope: Scope, install_dir: &Path, version: &str) -> Result<(), String> {
    let root = predef(scope);
    match root.open_subkey_with_flags(ARP_FULL_SUBKEY, KEY_READ | KEY_SET_VALUE) {
        Ok(key) => rewrite_existing_arp(&key, install_dir).map_err(|e| {
            format!(
                "安装已完成，但无法更新 {} 的 WitCode 卸载注册信息：{e}",
                hive_label(scope)
            )
        }),
        Err(open_error) if is_not_found(&open_error) => {
            let install_dir_str = install_dir.to_string_lossy();
            let candidates = scan_msi_arp_candidates();
            match select_unique_msi_candidate(&candidates, version, &install_dir_str) {
                Ok(candidate) => create_arp_from_standard_entry(
                    scope,
                    &root,
                    &install_dir_str,
                    version,
                    &candidate,
                ),
                Err(MsiArpSelectionError::NotFound) => Err(format!(
                    "安装已完成，但无法打开 {} 的 WitCode 卸载注册信息（{open_error}），且在 HKLM/HKCU 的标准卸载注册表中找不到与 WitCode {version} 匹配的唯一 MSI 产品。",
                    hive_label(scope)
                )),
                Err(MsiArpSelectionError::Ambiguous(codes)) => Err(format!(
                    "安装已完成，但无法打开 {} 的 WitCode 卸载注册信息（{open_error}），且在标准卸载注册表中发现多个匹配 WitCode {version} 的 MSI 产品（{}），无法确定应写入哪一个。",
                    hive_label(scope),
                    codes.join("、")
                )),
            }
        }
        Err(e) => Err(format!(
            "安装已完成，但无法打开 {} 的 WitCode 卸载注册信息：{e}",
            hive_label(scope)
        )),
    }
}

/// Recursively deletes `subkey` below `root` and then the key itself.
/// Returns `true` when the key existed and was removed.
///
/// `RegDeleteTreeW` (winreg's `delete_subkey_all`) removes values and child
/// keys but leaves the key itself, so a second `delete_subkey` call removes the
/// now-empty key.
fn delete_key_tree_and_self(root: &RegKey, subkey: &str) -> io::Result<bool> {
    match root.open_subkey(subkey) {
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    }
    match root.delete_subkey_all(subkey) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    }
    match root.delete_subkey(subkey) {
        Ok(()) => Ok(true),
        // On current Windows versions RegDeleteTreeW already removes the target
        // key itself when called with a parent root handle; only report false
        // when the key is somehow still present.
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(root.open_subkey(subkey).is_err()),
        Err(e) => Err(e),
    }
}

/// Recursively deletes `...\Uninstall\MSI:WitCode` if it exists. Returns
/// `true` when a key was present and removed. Only the exact `MSI:WitCode`
/// subkey is touched.
pub fn delete_arp_key_if_exists(scope: Scope) -> Result<bool, String> {
    let root = predef(scope);
    delete_key_tree_and_self(&root, ARP_FULL_SUBKEY)
        .map_err(|e| format!("无法清理 {} 的卸载注册表项：{e}", hive_label(scope)))
}

/// Deletes the ARP key from the scope-matching hive first, then from the other
/// hive if present. Any remaining key is treated as an error so the user can
/// retry instead of leaving a phantom entry in Settings.
pub fn cleanup_arp_keys(machine: bool) -> Result<(), String> {
    let preferred = if machine { Scope::All } else { Scope::Current };
    let other = if machine { Scope::Current } else { Scope::All };
    delete_arp_key_if_exists(preferred)?;
    delete_arp_key_if_exists(other)?;
    Ok(())
}

/// Pure helper: whether an installed location matches a candidate directory.
pub fn location_matches(location: &str, candidate: &str) -> bool {
    dirs_equal(location, candidate)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arp_strings_quote_uninstaller_and_trim_trailing_separator() {
        let (code, uninstall, quiet) = arp_command_strings(
            r"C:\Program Files\WitCode\",
            "{176DA09D-79F0-4241-BD7A-DDEEC69E59E9}",
        );
        assert_eq!(code, "{176DA09D-79F0-4241-BD7A-DDEEC69E59E9}");
        assert_eq!(uninstall, r#""C:\Program Files\WitCode\uninstall.exe""#);
        assert_eq!(
            quiet,
            r#""C:\Program Files\WitCode\uninstall.exe" --silent"#
        );
        let (_, u2, q2) = arp_command_strings(
            r"C:\Users\Alice\AppData\Local\WitCode",
            "{176DA09D-79F0-4241-BD7A-DDEEC69E59E9}",
        );
        assert_eq!(
            u2,
            r#""C:\Users\Alice\AppData\Local\WitCode\uninstall.exe""#
        );
        assert_eq!(
            q2,
            r#""C:\Users\Alice\AppData\Local\WitCode\uninstall.exe" --silent"#
        );
    }

    #[test]
    fn entry_snapshot_and_product_code_resolution() {
        let entry = ArpEntry {
            hive: Scope::Current,
            display_name: Some("WitCode".into()),
            display_version: Some("1.0.0".into()),
            display_icon: None,
            publisher: Some("WitCode".into()),
            uninstall_string: None,
            quiet_uninstall_string: None,
            install_location: Some(r"C:\Users\Alice\AppData\Local\WitCode\".into()),
            msi_product_code: Some("{aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee}".into()),
            no_modify: Some(1),
            no_repair: Some(1),
        };
        let snap = entry.snapshot();
        assert_eq!(snap.scope, Some(Scope::Current));
        assert_eq!(snap.version.as_deref(), Some("1.0.0"));
        assert_eq!(
            snap.product_code().as_deref(),
            Some("{AAAAAAAA-BBBB-CCCC-DDDD-EEEEEEEEEEEE}")
        );
        assert!(location_matches(
            entry.install_location.as_deref().unwrap(),
            r"c:\users\alice\appdata\local\witcode"
        ));
    }

    #[test]
    fn hive_labels_are_distinct() {
        assert!(hive_label(Scope::All).contains("HKLM"));
        assert!(hive_label(Scope::Current).contains("HKCU"));
    }

    #[test]
    fn delete_key_tree_and_self_removes_values_nested_keys_and_key() {
        let root = RegKey::predef(HKEY_CURRENT_USER);
        let scratch = format!(
            r"Software\WitCodeInstallerTest-{}-{}",
            std::process::id(),
            crate::fsutil::unique_suffix()
        );
        let (key, _) = root.create_subkey(&scratch).expect("create scratch key");
        key.set_value("DisplayVersion", &"1.0.0".to_string())
            .unwrap();
        let (nested, _) = key.create_subkey("Nested").unwrap();
        nested.set_value("Value", &"x".to_string()).unwrap();
        drop(nested);
        drop(key);

        assert!(root.open_subkey(&scratch).is_ok());
        assert!(delete_key_tree_and_self(&root, &scratch).unwrap());
        assert!(root.open_subkey(&scratch).is_err());
        // Second deletion is a no-op.
        assert!(!delete_key_tree_and_self(&root, &scratch).unwrap());
    }

    const CODE_A: &str = "{37971274-CE36-4239-9758-453782CDF85F}";
    const CODE_B: &str = "{AAAAAAAA-BBBB-CCCC-DDDD-EEEEEEEEEEEE}";

    fn candidate(
        hive: Scope,
        product_code: &str,
        version: &str,
        location: Option<&str>,
        publisher: Option<&str>,
        source: Option<&str>,
    ) -> MsiArpCandidate {
        MsiArpCandidate {
            hive,
            product_code: product_code.into(),
            display_name: Some(PRODUCT_NAME.into()),
            display_version: Some(version.into()),
            install_location: location.map(str::to_string),
            publisher: publisher.map(str::to_string),
            install_source: source.map(str::to_string),
        }
    }

    #[test]
    fn msi_version_matching_accepts_three_and_four_part_forms() {
        assert!(msi_versions_match("1.0.0", "1.0.0"));
        assert!(msi_versions_match("1.0.0", "1.0.0.0"));
        assert!(msi_versions_match("1.0.0.0", "1.0.0"));
        assert!(msi_versions_match("1.2.0", "1.2"));
        assert!(!msi_versions_match("1.0.0", "1.0.1"));
        assert!(!msi_versions_match("1.0.0", "1.0.0.1"));
        assert!(!msi_versions_match("1.0.0", "2.0.0.0"));
        assert!(!msi_versions_match("1.0.0", "1.0.0-beta"));
        assert!(msi_versions_match("1.0.0-beta", "1.0.0-beta"));
        assert!(!msi_versions_match("1.0.0-beta", "1.0.0"));
    }

    #[test]
    fn standard_arp_subkey_requires_braced_guid() {
        assert_eq!(
            parse_msi_product_subkey("{37971274-ce36-4239-9758-453782cdf85f}"),
            Some(CODE_A.to_string())
        );
        assert_eq!(parse_msi_product_subkey(CODE_A), Some(CODE_A.to_string()));
        assert_eq!(
            parse_msi_product_subkey("37971274-CE36-4239-9758-453782CDF85F"),
            None
        );
        assert_eq!(parse_msi_product_subkey("MSI:WitCode"), None);
        assert_eq!(parse_msi_product_subkey("Updated"), None);
        assert_eq!(parse_msi_product_subkey("{not-a-guid}"), None);
    }

    #[test]
    fn selection_filters_name_version_location_and_invalid_guids() {
        let target = r"D:\dev\WitCode\tmp\install\中文 测试";
        let candidates = vec![
            candidate(
                Scope::All,
                "not-a-guid",
                "1.0.0.0",
                Some(target),
                None,
                None,
            ),
            MsiArpCandidate {
                product_code: CODE_B.into(),
                display_name: Some("Other App".into()),
                display_version: Some("1.0.0".into()),
                install_location: Some(target.into()),
                hive: Scope::All,
                publisher: None,
                install_source: None,
            },
            candidate(Scope::All, CODE_B, "1.0.1.0", Some(target), None, None),
            candidate(
                Scope::All,
                CODE_B,
                "1.0.0.0",
                Some(r"D:\Somewhere Else\WitCode"),
                None,
                None,
            ),
            candidate(
                Scope::Current,
                CODE_A,
                "1.0.0.0",
                Some(&format!(r"{target}\")),
                None,
                None,
            ),
        ];
        let selected = select_unique_msi_candidate(&candidates, "1.0.0", target).unwrap();
        assert_eq!(selected.product_code, CODE_A);
        assert_eq!(selected.hive, Scope::Current);
    }

    #[test]
    fn selection_uses_publisher_or_install_source_when_location_missing() {
        let target = r"C:\Users\Admin\AppData\Local\WitCode";
        let by_publisher = vec![candidate(
            Scope::All,
            CODE_A,
            "1.0.0.0",
            None,
            Some(DEFAULT_PUBLISHER),
            None,
        )];
        assert_eq!(
            select_unique_msi_candidate(&by_publisher, "1.0.0", target)
                .unwrap()
                .product_code,
            CODE_A
        );

        let by_source = vec![candidate(
            Scope::Current,
            CODE_A,
            "1.0.0",
            Some("   "),
            Some("Some Other Publisher"),
            Some(r"C:\Users\Admin\AppData\Local\Temp\WitCode-Setup-1.0.0-1234.msi"),
        )];
        assert_eq!(
            select_unique_msi_candidate(&by_source, "1.0.0", target)
                .unwrap()
                .product_code,
            CODE_A
        );

        let incompatible = vec![
            candidate(
                Scope::All,
                CODE_A,
                "1.0.0.0",
                None,
                Some("Other Publisher"),
                Some(r"C:\Temp\other.msi"),
            ),
            candidate(Scope::All, CODE_B, "1.0.0.0", None, None, None),
        ];
        assert_eq!(
            select_unique_msi_candidate(&incompatible, "1.0.0", target),
            Err(MsiArpSelectionError::NotFound)
        );
    }

    #[test]
    fn selection_dedups_mirrored_entries_and_rejects_ambiguous_guids() {
        let target = r"C:\Program Files\WitCode";
        let mirrored = vec![
            candidate(Scope::All, CODE_A, "1.0.0.0", Some(target), None, None),
            candidate(Scope::All, CODE_A, "1.0.0.0", Some(target), None, None),
            candidate(Scope::Current, CODE_A, "1.0.0.0", Some(target), None, None),
        ];
        assert_eq!(
            select_unique_msi_candidate(&mirrored, "1.0.0", target)
                .unwrap()
                .product_code,
            CODE_A
        );

        let ambiguous = vec![
            candidate(Scope::All, CODE_B, "1.0.0.0", Some(target), None, None),
            candidate(Scope::Current, CODE_A, "1.0.0.0", Some(target), None, None),
        ];
        let mut expected = vec![CODE_A.to_string(), CODE_B.to_string()];
        expected.sort();
        assert_eq!(
            select_unique_msi_candidate(&ambiguous, "1.0.0", target),
            Err(MsiArpSelectionError::Ambiguous(expected))
        );
        assert_eq!(
            select_unique_msi_candidate(&[], "1.0.0", target),
            Err(MsiArpSelectionError::NotFound)
        );
    }

    #[test]
    fn visible_arp_values_match_contract() {
        let values = visible_arp_values(
            r"C:\Users\Admin\AppData\Local\WitCode\",
            "1.0.0",
            CODE_A,
            None,
        );
        assert_eq!(values.display_name, "WitCode");
        assert_eq!(values.display_version, "1.0.0");
        assert_eq!(
            values.display_icon,
            r"C:\Users\Admin\AppData\Local\WitCode\WitCode.exe"
        );
        assert_eq!(values.publisher, DEFAULT_PUBLISHER);
        assert_eq!(
            values.install_location,
            r"C:\Users\Admin\AppData\Local\WitCode\"
        );
        assert_eq!(values.no_modify, 1);
        assert_eq!(values.no_repair, 1);
        assert_eq!(values.msi_product_code, CODE_A);
        assert_eq!(
            values.uninstall_string,
            r#""C:\Users\Admin\AppData\Local\WitCode\uninstall.exe""#
        );
        assert_eq!(
            values.quiet_uninstall_string,
            r#""C:\Users\Admin\AppData\Local\WitCode\uninstall.exe" --silent"#
        );

        let custom = visible_arp_values(
            r"D:\Apps\中文 目录",
            "1.2.3",
            CODE_B,
            Some("Custom Publisher"),
        );
        assert_eq!(custom.publisher, "Custom Publisher");
        assert_eq!(custom.display_icon, r"D:\Apps\中文 目录\WitCode.exe");
        assert_eq!(custom.install_location, r"D:\Apps\中文 目录\");
    }
}
