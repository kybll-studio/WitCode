//! Microphone system permission bridge (`platform.microphone`).
//!
//! Windows exposes desktop-app microphone consent through the registry
//! (`CapabilityAccessManager\ConsentStore\microphone`). `ensureAccess` reads the user/machine
//! global switch and the non-packaged (desktop apps) switch and only reports `granted` when both
//! allow desktop-app access; an explicit `Deny` anywhere reports `denied`; missing/unreadable
//! values report `unsupported` so `getUserMedia` decides (never an unchecked `granted`).
//!
//! `resetAccess` is a macOS-only TCC operation and honestly returns `failed` elsewhere (and on
//! macOS in this Tauri shell, which does not implement the TCC reset). `openSettings` opens the
//! fixed Windows settings URI through the existing `opener` dependency and reports false when
//! launching fails; on non-Windows targets this shell has no settings-page opener implemented yet
//! and also returns false (the contract only exposes a boolean).

pub const MICROPHONE_SETTINGS_PRIVACY_URI: &str = "ms-settings:privacy-microphone";
pub const MICROPHONE_SETTINGS_SOUND_URI: &str = "ms-settings:sound";

/// Bound untrusted values echoed into error strings (logs/diagnostics/UI toasts).
const MAX_ERROR_ECHO_CHARS: usize = 64;

fn bounded_echo(raw: &str) -> String {
    let mut echoed: String = raw
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .take(MAX_ERROR_ECHO_CHARS)
        .collect();
    if raw.chars().count() > MAX_ERROR_ECHO_CHARS {
        echoed.push_str("...");
    }
    echoed
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MicrophoneSettingsTarget {
    Privacy,
    Sound,
}

impl MicrophoneSettingsTarget {
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw {
            "privacy" => Ok(Self::Privacy),
            "sound" => Ok(Self::Sound),
            other => Err(format!(
                "invalid arguments for microphoneOpenSettings: unsupported target '{}'",
                bounded_echo(other)
            )),
        }
    }

    pub fn uri(self) -> &'static str {
        match self {
            Self::Privacy => MICROPHONE_SETTINGS_PRIVACY_URI,
            Self::Sound => MICROPHONE_SETTINGS_SOUND_URI,
        }
    }
}

/// Raw registry values consulted to classify Windows microphone consent.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MicrophoneConsentSnapshot {
    pub user_global: Option<String>,
    pub machine_global: Option<String>,
    pub user_desktop_apps: Option<String>,
    pub machine_desktop_apps: Option<String>,
}

fn is_deny(value: &Option<String>) -> bool {
    value
        .as_deref()
        .is_some_and(|text| text.trim().eq_ignore_ascii_case("deny"))
}

fn is_allow(value: &Option<String>) -> bool {
    value
        .as_deref()
        .is_some_and(|text| text.trim().eq_ignore_ascii_case("allow"))
}

/// Classifies the registry snapshot into the contract `MicrophoneAccessResult`.
///
/// - any explicit `Deny` (global or desktop-apps switch) → `denied`
/// - explicit `Allow` on the user global switch **and** on a desktop-apps switch (and no deny)
///   → `granted`
/// - otherwise (values missing/unrecognized) → `unsupported` (never an unchecked `granted`)
pub fn interpret_consent(snapshot: &MicrophoneConsentSnapshot) -> &'static str {
    if is_deny(&snapshot.user_global)
        || is_deny(&snapshot.machine_global)
        || is_deny(&snapshot.user_desktop_apps)
        || is_deny(&snapshot.machine_desktop_apps)
    {
        return "denied";
    }
    let global_allows = is_allow(&snapshot.user_global) && !is_deny(&snapshot.machine_global);
    let desktop_allows =
        is_allow(&snapshot.user_desktop_apps) || is_allow(&snapshot.machine_desktop_apps);
    if global_allows && desktop_allows {
        "granted"
    } else {
        "unsupported"
    }
}

#[cfg(target_os = "windows")]
mod windows_consent {
    use windows::Win32::Foundation::ERROR_SUCCESS;
    use windows::Win32::System::Registry::{
        RegCloseKey, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE,
        KEY_READ, REG_EXPAND_SZ, REG_SZ, REG_VALUE_TYPE,
    };
    use windows_core::PCWSTR;

    use super::MicrophoneConsentSnapshot;

    const HKCU_CONSENT_SUBKEY: &str = r"Software\Microsoft\Windows\CurrentVersion\CapabilityAccessManager\ConsentStore\microphone";
    const HKCU_NON_PACKAGED_SUBKEY: &str = r"Software\Microsoft\Windows\CurrentVersion\CapabilityAccessManager\ConsentStore\microphone\NonPackaged";
    const HKLM_CONSENT_SUBKEY: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\CapabilityAccessManager\ConsentStore\microphone";
    const HKLM_NON_PACKAGED_SUBKEY: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\CapabilityAccessManager\ConsentStore\microphone\NonPackaged";

    fn wide(value: &str) -> Vec<u16> {
        value.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn query_value(root: HKEY, subkey: &str, value_name: &str) -> Option<String> {
        let subkey_wide = wide(subkey);
        let mut key = HKEY::default();
        let status = unsafe {
            RegOpenKeyExW(
                root,
                PCWSTR::from_raw(subkey_wide.as_ptr()),
                None,
                KEY_READ,
                &mut key,
            )
        };
        if status != ERROR_SUCCESS {
            return None;
        }
        let name_wide = wide(value_name);
        let mut value_type = REG_VALUE_TYPE::default();
        let mut size: u32 = 0;
        let status = unsafe {
            RegQueryValueExW(
                key,
                PCWSTR::from_raw(name_wide.as_ptr()),
                None,
                Some(&mut value_type),
                None,
                Some(&mut size),
            )
        };
        if status != ERROR_SUCCESS
            || (value_type != REG_SZ && value_type != REG_EXPAND_SZ)
            || size == 0
        {
            unsafe {
                let _ = RegCloseKey(key);
            }
            return None;
        }
        let mut buffer = vec![0u8; size as usize];
        let mut written = size;
        let status = unsafe {
            RegQueryValueExW(
                key,
                PCWSTR::from_raw(name_wide.as_ptr()),
                None,
                Some(&mut value_type),
                Some(buffer.as_mut_ptr()),
                Some(&mut written),
            )
        };
        unsafe {
            let _ = RegCloseKey(key);
        }
        if status != ERROR_SUCCESS {
            return None;
        }
        let usable = (written as usize).min(buffer.len()) / 2 * 2;
        let units: Vec<u16> = buffer[..usable]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| u16::from_le_bytes(*pair))
            .collect();
        let end = units
            .iter()
            .position(|&unit| unit == 0)
            .unwrap_or(units.len());
        String::from_utf16(&units[..end]).ok()
    }

    pub(super) fn read_snapshot() -> MicrophoneConsentSnapshot {
        MicrophoneConsentSnapshot {
            user_global: query_value(HKEY_CURRENT_USER, HKCU_CONSENT_SUBKEY, "Value"),
            machine_global: query_value(HKEY_LOCAL_MACHINE, HKLM_CONSENT_SUBKEY, "Value"),
            user_desktop_apps: query_value(HKEY_CURRENT_USER, HKCU_NON_PACKAGED_SUBKEY, "Value"),
            machine_desktop_apps: query_value(
                HKEY_LOCAL_MACHINE,
                HKLM_NON_PACKAGED_SUBKEY,
                "Value",
            ),
        }
    }
}

/// Reads Windows consent state and classifies it; other targets have no implemented permission
/// probe here and report `unsupported`.
pub fn ensure_microphone_access() -> &'static str {
    #[cfg(target_os = "windows")]
    {
        let snapshot = windows_consent::read_snapshot();
        interpret_consent(&snapshot)
    }
    #[cfg(not(target_os = "windows"))]
    {
        "unsupported"
    }
}

/// `resetAccess`: macOS-only contract operation. This shell does not implement TCC reset, so it
/// honestly reports `failed` (the UI then guides the user to system settings).
pub fn reset_microphone_access() -> &'static str {
    "failed"
}

/// Opens the Windows privacy/sound settings page via the existing `opener` dependency. Returns
/// `false` when launching fails and on non-Windows targets, where this build does not implement a
/// settings-page opener; callers must treat `false` as "settings were not opened".
pub fn open_microphone_settings(target: MicrophoneSettingsTarget) -> bool {
    #[cfg(target_os = "windows")]
    {
        opener::open(target.uri()).is_ok()
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = target;
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_targets_map_to_windows_uris() {
        assert_eq!(
            MicrophoneSettingsTarget::parse("privacy").unwrap(),
            MicrophoneSettingsTarget::Privacy
        );
        assert_eq!(
            MicrophoneSettingsTarget::parse("sound").unwrap(),
            MicrophoneSettingsTarget::Sound
        );
        assert!(MicrophoneSettingsTarget::parse("other").is_err());
        assert_eq!(
            MicrophoneSettingsTarget::Privacy.uri(),
            "ms-settings:privacy-microphone"
        );
        assert_eq!(MicrophoneSettingsTarget::Sound.uri(), "ms-settings:sound");
    }

    #[test]
    fn invalid_target_errors_are_bounded_and_sanitized() {
        let long = format!("bad\n\t{}", "x".repeat(500));
        let error = MicrophoneSettingsTarget::parse(&long).unwrap_err();
        assert!(error.starts_with(
            "invalid arguments for microphoneOpenSettings: unsupported target 'bad  "
        ));
        assert!(error.len() < 300, "error was not bounded: {}", error.len());
        assert!(!error.chars().any(char::is_control));
    }

    #[cfg(not(target_os = "windows"))]
    #[test]
    fn open_settings_reports_false_on_non_windows_targets() {
        assert!(!open_microphone_settings(MicrophoneSettingsTarget::Privacy));
        assert!(!open_microphone_settings(MicrophoneSettingsTarget::Sound));
    }

    #[test]
    fn consent_interpretation_never_assumes_granted() {
        assert_eq!(
            interpret_consent(&MicrophoneConsentSnapshot::default()),
            "unsupported"
        );
        // Global allow alone is not enough: desktop-app access is a separate switch.
        assert_eq!(
            interpret_consent(&MicrophoneConsentSnapshot {
                user_global: Some("Allow".to_owned()),
                ..Default::default()
            }),
            "unsupported"
        );
        assert_eq!(
            interpret_consent(&MicrophoneConsentSnapshot {
                user_global: Some("Allow".to_owned()),
                machine_global: Some("Allow".to_owned()),
                user_desktop_apps: Some(" allow ".to_owned()),
                ..Default::default()
            }),
            "granted"
        );
        assert_eq!(
            interpret_consent(&MicrophoneConsentSnapshot {
                user_global: Some("Allow".to_owned()),
                user_desktop_apps: Some("Deny".to_owned()),
                ..Default::default()
            }),
            "denied"
        );
        assert_eq!(
            interpret_consent(&MicrophoneConsentSnapshot {
                user_global: Some("Allow".to_owned()),
                machine_global: Some("Deny".to_owned()),
                user_desktop_apps: Some("Allow".to_owned()),
                ..Default::default()
            }),
            "denied"
        );
        assert_eq!(
            interpret_consent(&MicrophoneConsentSnapshot {
                machine_global: Some("Allow".to_owned()),
                machine_desktop_apps: Some("Allow".to_owned()),
                ..Default::default()
            }),
            "unsupported"
        );
    }

    #[test]
    fn reset_is_failed_and_probe_returns_contract_value() {
        assert_eq!(reset_microphone_access(), "failed");
        let access = ensure_microphone_access();
        assert!(
            matches!(access, "granted" | "denied" | "unsupported"),
            "unexpected access result: {access}"
        );
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_registry_snapshot_reads_without_panicking() {
        let snapshot = windows_consent::read_snapshot();
        let access = interpret_consent(&snapshot);
        assert!(matches!(access, "granted" | "denied" | "unsupported"));
    }
}
