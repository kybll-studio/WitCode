use std::collections::HashMap;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use tokio::process::Command;

use crate::contract::{PreinstalledToolEnv, PreinstalledToolManifest};
use crate::download::CancellationToken;
use crate::error::{IoStage, PreinstalledError};

fn is_batch_target(target: &str) -> bool {
    let lowered = target.to_ascii_lowercase();
    lowered.ends_with(".cmd") || lowered.ends_with(".bat")
}

/// Windows `CREATE_NO_WINDOW` process creation flag.
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Returns the process creation flags for manifest runtime-check children.
///
/// Runtime checks execute console-subsystem tools (`node.exe`, `cmd.exe`, ...);
/// the desktop host is a GUI-subsystem executable, so without `CREATE_NO_WINDOW`
/// every check spawn would allocate a visible console window. Non-Windows
/// targets have no equivalent flag.
fn runtime_check_creation_flags() -> u32 {
    #[cfg(windows)]
    {
        CREATE_NO_WINDOW
    }
    #[cfg(not(windows))]
    {
        0
    }
}

/// Applies the runtime-check creation flags to a pending spawn command.
fn apply_runtime_check_creation_flags(command: &mut Command) {
    let flags = runtime_check_creation_flags();
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // CREATE_NO_WINDOW: hide console windows for preinstalled tool checks.
        command.as_std_mut().creation_flags(flags);
    }
    #[cfg(not(windows))]
    {
        let _ = (command, flags);
    }
}

fn apply_entry_env(command: &mut Command, env: &[PreinstalledToolEnv]) {
    let mut overrides: HashMap<String, Option<String>> = HashMap::new();
    for item in env {
        match item {
            PreinstalledToolEnv::Set { name, value } => {
                overrides.insert(name.clone(), Some(value.clone()));
            }
            PreinstalledToolEnv::Unset { name } => {
                overrides.insert(name.clone(), None);
            }
            PreinstalledToolEnv::Default { name, value } => {
                let present = match overrides.get(name) {
                    Some(previous) => previous.is_some(),
                    None => std::env::var_os(name).is_some(),
                };
                if !present {
                    overrides.insert(name.clone(), Some(value.clone()));
                }
            }
        }
    }
    for (name, value) in overrides {
        match value {
            Some(value) => {
                command.env(name, value);
            }
            None => {
                command.env_remove(name);
            }
        }
    }
}

/// Executes the manifest runtime checks against the published version directory.
///
/// Each check runs the referenced entry target (with entry args followed by check args) inside a
/// process whose combined stdout/stderr must contain expectedOutput before timeoutMs elapses.
pub async fn run_runtime_checks(
    root_dir: &Path,
    manifest: &PreinstalledToolManifest,
    cancel: &CancellationToken,
) -> Result<(), PreinstalledError> {
    for check in &manifest.runtime_checks {
        if cancel.is_cancelled() {
            return Err(PreinstalledError::interrupted());
        }
        let entry = manifest
            .entries
            .iter()
            .find(|entry| entry.name == check.entry)
            .ok_or_else(|| {
                PreinstalledError::invalid_manifest("runtime check references unknown entry")
            })?;
        let target = root_dir.join(&entry.target);
        let mut command = if cfg!(windows) && is_batch_target(&entry.target) {
            let mut batch = Command::new("cmd");
            batch.arg("/C").arg(&target);
            batch
        } else {
            Command::new(&target)
        };
        command
            .args(&entry.args)
            .args(&check.args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        apply_entry_env(&mut command, &entry.env);
        apply_runtime_check_creation_flags(&mut command);

        if cancel.is_cancelled() {
            return Err(PreinstalledError::interrupted());
        }
        let child = command
            .spawn()
            .map_err(|error| PreinstalledError::from_io(IoStage::Runtime, &error))?;
        let timeout = Duration::from_millis(check.timeout_ms);
        let output = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(PreinstalledError::interrupted()),
            result = tokio::time::timeout(timeout, child.wait_with_output()) => result,
        };
        let output = match output {
            Ok(Ok(output)) => output,
            Ok(Err(error)) => return Err(PreinstalledError::from_io(IoStage::Runtime, &error)),
            Err(_) => return Err(PreinstalledError::runtime("runtime check timed out")),
        };
        let mut combined = String::from_utf8_lossy(&output.stdout).into_owned();
        combined.push('\n');
        combined.push_str(&String::from_utf8_lossy(&output.stderr));
        if !combined.contains(&check.expected_output) {
            return Err(PreinstalledError::runtime(format!(
                "runtime check '{}' output mismatch",
                check.entry
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runtime_check_creation_flags_hide_console_window_on_windows() {
        #[cfg(windows)]
        assert_eq!(runtime_check_creation_flags(), 0x0800_0000);
        #[cfg(not(windows))]
        assert_eq!(runtime_check_creation_flags(), 0);
    }
}
