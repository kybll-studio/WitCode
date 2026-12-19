//! Installation scope shared by the installer and uninstaller.

/// Installation scope.
///
/// `All` maps to HKLM and requires elevation; `Current` maps to HKCU and can be
/// performed without UAC.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Scope {
    /// Install for every user on the machine (HKLM / Program Files).
    All,
    /// Install only for the current user (HKCU / LocalAppData).
    Current,
}

impl Scope {
    /// Parses the CLI spelling (`all` or `current`, case-insensitive).
    pub fn from_cli(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "all" => Some(Self::All),
            "current" => Some(Self::Current),
            _ => None,
        }
    }

    /// Canonical CLI spelling.
    pub fn as_cli(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Current => "current",
        }
    }

    /// Human readable label for logs and status output.
    pub fn label(self) -> &'static str {
        match self {
            Self::All => "所有用户",
            Self::Current => "当前用户",
        }
    }

    /// Default installation directory for this scope.
    ///
    /// `program_files` is `%ProgramFiles%`; `local_app_data` is
    /// `%LOCALAPPDATA%`. Velopack's `VELOPACK_INSTALLDIR` is the final install
    /// root itself, so we append `WitCode` here.
    pub fn default_dir(self, program_files: &str, local_app_data: &str) -> String {
        let base = match self {
            Self::All => program_files,
            Self::Current => local_app_data,
        };
        let base = base.trim().trim_end_matches(['\\', '/']);
        if base.is_empty() {
            String::new()
        } else {
            format!("{base}\\WitCode")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scope_cli_round_trip() {
        assert_eq!(Scope::from_cli("all"), Some(Scope::All));
        assert_eq!(Scope::from_cli(" CURRENT "), Some(Scope::Current));
        assert_eq!(Scope::from_cli("machine"), None);
        assert_eq!(Scope::All.as_cli(), "all");
        assert_eq!(Scope::Current.as_cli(), "current");
    }

    #[test]
    fn default_dirs_append_product_name_once() {
        assert_eq!(
            Scope::All.default_dir(r"C:\Program Files\", r"C:\Users\a\AppData\Local"),
            r"C:\Program Files\WitCode"
        );
        assert_eq!(
            Scope::Current.default_dir(r"C:\Program Files", r"C:\Users\a\AppData\Local\\"),
            r"C:\Users\a\AppData\Local\WitCode"
        );
    }
}
