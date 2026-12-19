//! Pure install/upgrade planning.
//!
//! Verified Velopack MSI behavior drives the decision matrix:
//! - newer candidate + same scope + same directory -> direct `/i` (MajorUpgrade)
//! - same version, scope/dir change, cross-scope upgrade, or unknown versions
//!   -> uninstall existing ProductCode first, clean residuals, then `/i`
//! - older candidate -> reject with an explicit downgrade message

use crate::guid::{find_product_code_in_command, normalize_product_code, resolve_product_code};
use crate::pathcheck::dirs_equal;
use crate::version::compare_versions;
use crate::Scope;
use std::cmp::Ordering;

/// Snapshot of an installed WitCode ARP entry.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct InstalledSnapshot {
    /// Hive the ARP entry was read from (HKLM => All, HKCU => Current).
    pub scope: Option<Scope>,
    pub version: Option<String>,
    pub install_dir: Option<String>,
    pub msi_product_code: Option<String>,
    pub uninstall_string: Option<String>,
    pub quiet_uninstall_string: Option<String>,
}

impl InstalledSnapshot {
    /// Resolves the installed MSI ProductCode: `WitCodeMsiProductCode` first,
    /// then parsed from `UninstallString` / `QuietUninstallString`.
    pub fn product_code(&self) -> Option<String> {
        resolve_product_code(
            self.msi_product_code.as_deref(),
            self.uninstall_string.as_deref(),
            self.quiet_uninstall_string.as_deref(),
        )
    }
}

/// What the installer should do for a candidate version/location.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallDecision {
    /// Nothing installed yet; run the MSI directly.
    FreshInstall,
    /// Newer version in the same scope and directory; MSI handles MajorUpgrade.
    UpgradeInPlace,
    /// Uninstall the existing product with `msiexec /x <code>` (if known),
    /// clean residuals, then install. `product_code` is `None` if it could not
    /// be determined from the ARP entry (the worker reports an error).
    PreUninstall {
        product_code: Option<String>,
        old_version: Option<String>,
        old_scope: Option<Scope>,
        old_install_dir: Option<String>,
    },
    /// Candidate is older than installed; refuse.
    RejectDowngrade { installed_version: String },
}

/// Computes the install decision. `target_dir` should be the canonical target.
pub fn decide_install(
    candidate_version: &str,
    target_scope: Scope,
    target_dir: &str,
    installed: Option<&InstalledSnapshot>,
) -> InstallDecision {
    let Some(inst) = installed else {
        return InstallDecision::FreshInstall;
    };

    if let Some(installed_version) = inst.version.as_deref() {
        match compare_versions(candidate_version, installed_version) {
            Some(Ordering::Less) => {
                return InstallDecision::RejectDowngrade {
                    installed_version: installed_version.trim().to_string(),
                };
            }
            Some(Ordering::Greater) => {
                let same_scope = inst.scope == Some(target_scope);
                let same_dir = inst
                    .install_dir
                    .as_deref()
                    .map(|d| dirs_equal(d, target_dir))
                    .unwrap_or(false);
                if same_scope && same_dir {
                    return InstallDecision::UpgradeInPlace;
                }
            }
            // Equal version -> reinstall; unparsable -> be conservative.
            _ => {}
        }
    }

    InstallDecision::PreUninstall {
        product_code: inst.product_code(),
        old_version: inst.version.clone(),
        old_scope: inst.scope,
        old_install_dir: inst.install_dir.clone(),
    }
}

/// Exact reject message shown to the user.
pub fn downgrade_message(installed_version: &str) -> String {
    format!("已安装更高版本 {installed_version}，无法降级安装。请先卸载现有版本。")
}

/// Parses an installed product code from the individual ARP strings without
/// constructing a snapshot (used by registry finalization).
pub fn parse_uninstall_product_code(
    msi_code: Option<&str>,
    uninstall: Option<&str>,
    quiet: Option<&str>,
) -> Option<String> {
    msi_code
        .and_then(normalize_product_code)
        .or_else(|| uninstall.and_then(find_product_code_in_command))
        .or_else(|| quiet.and_then(find_product_code_in_command))
}

#[cfg(test)]
mod tests {
    use super::*;

    const CODE: &str = "{176DA09D-79F0-4241-BD7A-DDEEC69E59E9}";
    const CODE2: &str = "{AAAAAAAA-BBBB-CCCC-DDDD-EEEEEEEEEEEE}";

    fn installed(scope: Scope, version: &str, dir: &str) -> InstalledSnapshot {
        InstalledSnapshot {
            scope: Some(scope),
            version: Some(version.into()),
            install_dir: Some(dir.into()),
            msi_product_code: Some(CODE.into()),
            uninstall_string: Some(r#""C:\Program Files\WitCode\uninstall.exe""#.to_string()),
            quiet_uninstall_string: Some(
                r#""C:\Program Files\WitCode\uninstall.exe" --silent"#.to_string(),
            ),
        }
    }

    #[test]
    fn fresh_install_when_nothing_installed() {
        assert_eq!(
            decide_install("1.0.0", Scope::All, r"C:\Program Files\WitCode", None),
            InstallDecision::FreshInstall
        );
    }

    #[test]
    fn newer_same_scope_and_dir_upgrades_in_place() {
        let inst = installed(Scope::All, "1.0.0", r"C:\Program Files\WitCode\");
        assert_eq!(
            decide_install(
                "1.1.0",
                Scope::All,
                r"C:\Program Files\WitCode",
                Some(&inst)
            ),
            InstallDecision::UpgradeInPlace
        );
        // Case differences and trailing slash are ignored.
        assert_eq!(
            decide_install(
                "1.1.0",
                Scope::All,
                r"c:\program files\witcode",
                Some(&inst)
            ),
            InstallDecision::UpgradeInPlace
        );
        // Missing install location cannot prove same directory.
        let mut no_dir = inst.clone();
        no_dir.install_dir = None;
        assert!(matches!(
            decide_install(
                "1.1.0",
                Scope::All,
                r"C:\Program Files\WitCode",
                Some(&no_dir)
            ),
            InstallDecision::PreUninstall { .. }
        ));
    }

    #[test]
    fn same_version_reinstall_pre_uninstalls() {
        let inst = installed(Scope::All, "1.0.0", r"C:\Program Files\WitCode");
        assert_eq!(
            decide_install(
                "1.0.0",
                Scope::All,
                r"C:\Program Files\WitCode",
                Some(&inst)
            ),
            InstallDecision::PreUninstall {
                product_code: Some(CODE.into()),
                old_version: Some("1.0.0".into()),
                old_scope: Some(Scope::All),
                old_install_dir: Some(r"C:\Program Files\WitCode".into()),
            }
        );
    }

    #[test]
    fn directory_change_pre_uninstalls() {
        let inst = installed(Scope::All, "1.0.0", r"C:\Program Files\WitCode");
        let decision = decide_install("1.1.0", Scope::All, r"D:\Apps\WitCode", Some(&inst));
        assert!(matches!(
            decision,
            InstallDecision::PreUninstall {
                product_code: Some(_),
                ..
            }
        ));
    }

    #[test]
    fn scope_change_pre_uninstalls() {
        let inst = installed(
            Scope::Current,
            "1.0.0",
            r"C:\Users\Alice\AppData\Local\WitCode",
        );
        let decision = decide_install(
            "1.1.0",
            Scope::All,
            r"C:\Users\Alice\AppData\Local\WitCode",
            Some(&inst),
        );
        assert!(matches!(
            decision,
            InstallDecision::PreUninstall {
                product_code: Some(_),
                ..
            }
        ));
    }

    #[test]
    fn older_candidate_is_rejected() {
        let inst = installed(Scope::All, "2.0.0", r"C:\Program Files\WitCode");
        assert_eq!(
            decide_install(
                "1.9.9",
                Scope::All,
                r"C:\Program Files\WitCode",
                Some(&inst)
            ),
            InstallDecision::RejectDowngrade {
                installed_version: "2.0.0".into()
            }
        );
        // Also rejected regardless of scope/dir difference.
        assert!(matches!(
            decide_install("1.9.9", Scope::Current, r"D:\Other", Some(&inst)),
            InstallDecision::RejectDowngrade { .. }
        ));
        assert_eq!(
            downgrade_message("2.0.0"),
            "已安装更高版本 2.0.0，无法降级安装。请先卸载现有版本。"
        );
    }

    #[test]
    fn unknown_installed_version_pre_uninstalls() {
        let mut inst = installed(Scope::All, "1.0.0", r"C:\Program Files\WitCode");
        inst.version = None;
        assert!(matches!(
            decide_install(
                "1.1.0",
                Scope::All,
                r"C:\Program Files\WitCode",
                Some(&inst)
            ),
            InstallDecision::PreUninstall { .. }
        ));
        inst.version = Some("garbage".into());
        assert!(matches!(
            decide_install(
                "1.1.0",
                Scope::All,
                r"C:\Program Files\WitCode",
                Some(&inst)
            ),
            InstallDecision::PreUninstall { .. }
        ));
    }

    #[test]
    fn product_code_resolution_order() {
        let inst = InstalledSnapshot {
            scope: Some(Scope::All),
            version: Some("1.0.0".into()),
            install_dir: Some(r"C:\Program Files\WitCode".into()),
            msi_product_code: None,
            uninstall_string: Some(format!("msiexec.exe /x {CODE2}")),
            quiet_uninstall_string: Some(format!("msiexec.exe /x {CODE} /qn")),
        };
        assert_eq!(inst.product_code(), Some(CODE2.into()));

        let no_msi = InstalledSnapshot {
            msi_product_code: None,
            uninstall_string: Some(r#""C:\Program Files\WitCode\uninstall.exe""#.into()),
            quiet_uninstall_string: Some(format!("msiexec.exe /x {CODE} /qn")),
            ..Default::default()
        };
        assert_eq!(no_msi.product_code(), Some(CODE.into()));

        let stored_wins = InstalledSnapshot {
            msi_product_code: Some(CODE.into()),
            uninstall_string: Some(format!("msiexec.exe /x {CODE2}")),
            ..Default::default()
        };
        assert_eq!(stored_wins.product_code(), Some(CODE.into()));

        let none = InstalledSnapshot::default();
        assert_eq!(none.product_code(), None);
    }

    #[test]
    fn parse_helper_is_consistent() {
        assert_eq!(
            parse_uninstall_product_code(None, Some(&format!("msiexec.exe /x {CODE} /qn")), None),
            Some(CODE.into())
        );
        assert_eq!(parse_uninstall_product_code(None, None, None), None);
    }
}
