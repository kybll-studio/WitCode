//! Velopack 自动更新接入（后台检查 + 后台下载，不打断用户）。
//!
//! 1.0.0 起安装包统一由 Velopack 构建（Setup.exe 同时承担安装与更新）。
//! 应用启动时在独立后台线程中检查更新：有新版本则静默下载，不弹窗、不强制重启；
//! 下载完成的包会在下次启动时由 `VelopackApp::run()` 的 `auto_apply` 自动应用并重启。
//!
//! 该模块只负责后台检查/下载。所有网络调用都发生在后台线程中，绝不阻塞 setup 或主线程。
//! 更新源不携带任何访问令牌；私有仓库源失败时会静默尝试下一个候选。

use velopack::sources::{AutoSource, GiteaSource, GithubSource, UpdateSource};
use velopack::{UpdateCheck, UpdateManager};

/// 可选覆盖更新源（本地 feed 目录或 HTTP(S) URL），用于测试/自建镜像。
pub const UPDATE_SOURCE_ENV: &str = "WITCODE_UPDATE_SOURCE";

/// 设为 `1` 或 `true` 时完全跳过启动更新检查（隔离冒烟测试用）。
pub const DISABLE_UPDATE_CHECK_ENV: &str = "WITCODE_DISABLE_UPDATE_CHECK";

/// 默认更新源 1：GitHub Releases（公开仓库，不携带 token）。
pub const GITHUB_UPDATE_REPO: &str = "https://github.com/kybll-studio/WitCode";

/// 默认更新源 2：Gitea Releases（不携带 token；私有仓库会返回错误，随后静默尝试下一个源）。
pub const GITEA_UPDATE_REPO: &str = "https://git.kybll.cn/ZMCNET/WitCode";

/// 启动后台更新检查线程（仅 release 构建生效；debug 构建为空操作）。
///
/// 失败时只打印到 stderr，绝不 panic、不阻塞调用方。整个进程只应在 setup 中调用一次。
pub fn spawn_background_update_check() {
    // `cfg!` 是编译期常量：debug 构建中这里直接返回，不访问网络也不干扰开发调试；
    // 保留对下方函数的引用，避免 debug 构建出现 dead_code 告警。
    if cfg!(not(debug_assertions)) {
        spawn_update_check_thread();
    }
}

fn spawn_update_check_thread() {
    match std::thread::Builder::new()
        .name("witcode-update".to_owned())
        .spawn(run_update_check)
    {
        Ok(_worker) => {
            // 线程分离运行；它只做检查/下载，结束后自然退出。
        }
        Err(error) => {
            eprintln!("witcode: update check thread could not start: {error}");
        }
    }
}

/// 解析禁用开关值：`1` / `true`（忽略大小写与首尾空白）表示跳过更新检查。
fn parse_disable_check_flag(value: Option<&str>) -> bool {
    value.map(str::trim).is_some_and(|trimmed| {
        trimmed.eq_ignore_ascii_case("1") || trimmed.eq_ignore_ascii_case("true")
    })
}

fn update_check_disabled_from_env() -> bool {
    parse_disable_check_flag(std::env::var(DISABLE_UPDATE_CHECK_ENV).ok().as_deref())
}

fn update_source_override_from_env() -> Option<String> {
    std::env::var(UPDATE_SOURCE_ENV)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

/// 一个更新源候选。测试中只构造/比较数据，不发起网络请求。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateSourceCandidate {
    /// `WITCODE_UPDATE_SOURCE` 指定的本地路径或 URL，交给 `AutoSource` 自动识别。
    Auto(String),
    /// GitHub Releases 仓库。
    Github {
        repo_url: &'static str,
        prerelease: bool,
    },
    /// Gitea Releases 仓库。
    Gitea {
        repo_url: &'static str,
        prerelease: bool,
    },
}

impl UpdateSourceCandidate {
    /// 日志标签。自定义源的原始值可能包含凭据，这里不回显它。
    fn label(&self) -> String {
        match self {
            Self::Auto(_) => format!("custom source ({UPDATE_SOURCE_ENV})"),
            Self::Github { repo_url, .. } | Self::Gitea { repo_url, .. } => (*repo_url).to_owned(),
        }
    }

    /// 构造真正的 Velopack 更新源（绝不传入私有令牌）。
    fn build(&self) -> Box<dyn UpdateSource> {
        match self {
            Self::Auto(input) => Box::new(AutoSource::new(input)),
            Self::Github {
                repo_url,
                prerelease,
            } => Box::new(GithubSource::new(repo_url, None, *prerelease)),
            Self::Gitea {
                repo_url,
                prerelease,
            } => Box::new(GiteaSource::new(repo_url, None, *prerelease)),
        }
    }
}

/// 默认候选源顺序：先 GitHub，再 Gitea。
pub fn default_update_source_candidates() -> Vec<UpdateSourceCandidate> {
    vec![
        UpdateSourceCandidate::Github {
            repo_url: GITHUB_UPDATE_REPO,
            prerelease: false,
        },
        UpdateSourceCandidate::Gitea {
            repo_url: GITEA_UPDATE_REPO,
            prerelease: false,
        },
    ]
}

/// 根据 `WITCODE_UPDATE_SOURCE` 覆盖值构造候选源列表。
///
/// 覆盖值非空时只使用该 `AutoSource`（本地目录 → `FileSource`；URL 按域名自动识别
/// GitHub/GitLab/Gitea，其它 http(s) 用 `HttpSource`）；否则返回默认候选顺序。
pub fn update_source_candidates(override_source: Option<&str>) -> Vec<UpdateSourceCandidate> {
    match override_source
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        Some(input) => vec![UpdateSourceCandidate::Auto(input.to_owned())],
        None => default_update_source_candidates(),
    }
}

/// 单次「检查 + 下载」的结构化结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateCheckOutcome {
    /// 当前不是 Velopack 安装环境（开发目录/绿色目录直接运行），应停止尝试后续源。
    NotInstalled { detail: String },
    /// 远端 feed 为空。
    RemoteEmpty,
    /// 已是最新版本。
    UpToDate,
    /// 更新已下载，等待下次启动自动应用。
    Downloaded { version: String },
    /// 检查或下载失败；调用方可尝试下一个源。
    Failed { detail: String },
}

/// 对给定更新源执行一次「检查 + 静默下载」。阻塞网络调用，只能在后台线程/测试中调用。
///
/// 不调用 `apply_updates_and_restart*` / `apply_updates_and_exit` /
/// `wait_exit_then_apply_updates`：不打断用户，下载完成后的应用交给下次启动时
/// `VelopackApp::run()` 的自动应用逻辑。
pub fn run_update_check_with_source(source: Box<dyn UpdateSource>) -> UpdateCheckOutcome {
    let manager = match UpdateManager::new_boxed(source, None, None) {
        Ok(manager) => manager,
        Err(error) => {
            return UpdateCheckOutcome::NotInstalled {
                detail: error.to_string(),
            };
        }
    };

    match manager.check_for_updates() {
        Ok(UpdateCheck::UpdateAvailable(info)) => {
            let version = info.TargetFullRelease.Version.clone();
            eprintln!("witcode: update {version} available");
            match manager.download_updates(&info, None) {
                Ok(()) => {
                    eprintln!(
                        "witcode: update {version} downloaded; it will be applied on next launch"
                    );
                    UpdateCheckOutcome::Downloaded { version }
                }
                Err(error) => UpdateCheckOutcome::Failed {
                    detail: error.to_string(),
                },
            }
        }
        Ok(UpdateCheck::NoUpdateAvailable) => UpdateCheckOutcome::UpToDate,
        Ok(UpdateCheck::RemoteIsEmpty) => UpdateCheckOutcome::RemoteEmpty,
        Err(error) => UpdateCheckOutcome::Failed {
            detail: error.to_string(),
        },
    }
}

/// 后台线程入口：读取环境开关/覆盖，按候选顺序依次尝试更新源。
pub fn run_update_check() {
    if update_check_disabled_from_env() {
        eprintln!("witcode: update check skipped ({DISABLE_UPDATE_CHECK_ENV} is set)");
        return;
    }
    let candidates = update_source_candidates(update_source_override_from_env().as_deref());
    for candidate in candidates {
        let label = candidate.label();
        match run_update_check_with_source(candidate.build()) {
            UpdateCheckOutcome::NotInstalled { detail } => {
                eprintln!("witcode: update check skipped: not a Velopack installation ({detail})");
                return;
            }
            UpdateCheckOutcome::RemoteEmpty => {
                eprintln!(
                    "witcode: update check: remote release feed is empty ({label}); no update"
                );
                return;
            }
            UpdateCheckOutcome::UpToDate => {
                eprintln!("witcode: update check: already up to date ({label})");
                return;
            }
            UpdateCheckOutcome::Downloaded { .. } => {
                // 成功日志已在下载完成时打印；下次启动自动应用，不打断用户。
                return;
            }
            UpdateCheckOutcome::Failed { detail } => {
                eprintln!("witcode: update check failed via {label}: {detail}; trying next source");
            }
        }
    }
    eprintln!("witcode: update check finished without an available source");
}

#[cfg(test)]
mod tests {
    use super::*;
    use velopack::sources::FileSource;

    fn restore_env(key: &str, value: Option<std::ffi::OsString>) {
        match value {
            Some(value) => std::env::set_var(key, value),
            None => std::env::remove_var(key),
        }
    }

    #[test]
    fn disable_check_flag_parses_truthy_values_only() {
        assert!(parse_disable_check_flag(Some("1")));
        assert!(parse_disable_check_flag(Some("true")));
        assert!(parse_disable_check_flag(Some(" True ")));
        assert!(!parse_disable_check_flag(Some("0")));
        assert!(!parse_disable_check_flag(Some("false")));
        assert!(!parse_disable_check_flag(Some("")));
        assert!(!parse_disable_check_flag(None));
    }

    #[test]
    fn default_update_source_candidates_keep_expected_order_and_urls() {
        let candidates = update_source_candidates(None);
        assert_eq!(candidates, default_update_source_candidates());
        assert_eq!(candidates.len(), 2);
        assert_eq!(
            candidates[0],
            UpdateSourceCandidate::Github {
                repo_url: "https://github.com/kybll-studio/WitCode",
                prerelease: false,
            }
        );
        assert_eq!(
            candidates[1],
            UpdateSourceCandidate::Gitea {
                repo_url: "https://git.kybll.cn/ZMCNET/WitCode",
                prerelease: false,
            }
        );
        assert_eq!(
            candidates[0].label(),
            "https://github.com/kybll-studio/WitCode"
        );
        assert_eq!(candidates[1].label(), "https://git.kybll.cn/ZMCNET/WitCode");
        // 默认源不得内嵌任何凭据/令牌。
        for candidate in &candidates {
            assert!(
                !candidate.label().contains('@'),
                "default update source must not embed credentials"
            );
        }
    }

    #[test]
    fn update_source_env_override_replaces_default_candidates() {
        let candidates = update_source_candidates(Some("  C:\\feeds\\witcode-updates  "));
        assert_eq!(
            candidates,
            vec![UpdateSourceCandidate::Auto(
                "C:\\feeds\\witcode-updates".to_owned()
            )]
        );
        // 自定义源的日志标签不回显原始值（可能含凭据）。
        assert_eq!(
            candidates[0].label(),
            "custom source (WITCODE_UPDATE_SOURCE)"
        );
        assert_eq!(
            update_source_candidates(Some("   ")),
            default_update_source_candidates()
        );
        assert_eq!(
            update_source_candidates(Some("")),
            default_update_source_candidates()
        );
    }

    #[test]
    fn update_env_helpers_read_process_environment() {
        // 该测试独占两个更新开关环境变量，并在结束时（包括 panic）恢复原值。
        struct RestoreEnv {
            source: Option<std::ffi::OsString>,
            disable: Option<std::ffi::OsString>,
        }
        impl Drop for RestoreEnv {
            fn drop(&mut self) {
                restore_env(UPDATE_SOURCE_ENV, self.source.take());
                restore_env(DISABLE_UPDATE_CHECK_ENV, self.disable.take());
            }
        }
        let _restore = RestoreEnv {
            source: std::env::var_os(UPDATE_SOURCE_ENV),
            disable: std::env::var_os(DISABLE_UPDATE_CHECK_ENV),
        };

        std::env::remove_var(UPDATE_SOURCE_ENV);
        std::env::remove_var(DISABLE_UPDATE_CHECK_ENV);
        assert_eq!(update_source_override_from_env(), None);
        assert!(!update_check_disabled_from_env());
        assert_eq!(
            update_source_candidates(update_source_override_from_env().as_deref()),
            default_update_source_candidates()
        );

        std::env::set_var(UPDATE_SOURCE_ENV, "  https://updates.example.com/witcode  ");
        std::env::set_var(DISABLE_UPDATE_CHECK_ENV, "true");
        assert_eq!(
            update_source_override_from_env().as_deref(),
            Some("https://updates.example.com/witcode")
        );
        assert!(update_check_disabled_from_env());
        assert_eq!(
            update_source_candidates(update_source_override_from_env().as_deref()),
            vec![UpdateSourceCandidate::Auto(
                "https://updates.example.com/witcode".to_owned()
            )]
        );

        std::env::set_var(DISABLE_UPDATE_CHECK_ENV, "1");
        assert!(update_check_disabled_from_env());
        std::env::set_var(DISABLE_UPDATE_CHECK_ENV, "0");
        assert!(!update_check_disabled_from_env());
    }

    #[test]
    fn run_update_check_outside_velopack_install_reports_not_installed() {
        let temp = std::env::temp_dir().join(format!(
            "witcode-update-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&temp).expect("temp feed dir");
        let source: Box<dyn UpdateSource> = Box::new(FileSource::new(&temp));
        let outcome = run_update_check_with_source(source);
        let _ = std::fs::remove_dir_all(&temp);
        assert!(
            matches!(outcome, UpdateCheckOutcome::NotInstalled { .. }),
            "test binary is not a Velopack install and must report NotInstalled, got {outcome:?}"
        );
    }
}
