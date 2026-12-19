//! Remote sync directory write-access preflight (upstream `remoteSyncWriteAccess.ts`).

use std::path::{Path, PathBuf};

use serde::Serialize;
use uuid::Uuid;

use crate::util::path_to_string;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteSyncWriteAccessResult {
    pub ok: bool,
    pub path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Writes and removes a marker file in `directory_path`.
pub fn check_remote_sync_directory_write_access(
    directory_path: &Path,
) -> RemoteSyncWriteAccessResult {
    let marker_path = directory_path.join(format!(
        ".witcode-sync-preflight-{}-{}",
        std::process::id(),
        Uuid::new_v4()
    ));
    let path_string = path_to_string(directory_path);
    let result = (|| -> std::io::Result<()> {
        std::fs::create_dir_all(directory_path)?;
        use std::io::Write as _;
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        let mut file = options.open(&marker_path)?;
        file.write_all(b"ok")?;
        file.flush()?;
        drop(file);
        match std::fs::remove_file(&marker_path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        Ok(())
    })();
    match result {
        Ok(()) => RemoteSyncWriteAccessResult {
            ok: true,
            path: path_string,
            error: None,
        },
        Err(error) => {
            let _ = std::fs::remove_file(&marker_path);
            RemoteSyncWriteAccessResult {
                ok: false,
                path: path_string,
                error: Some(error.to_string()),
            }
        }
    }
}

/// Checks each directory in order; returns the first failure.
pub fn check_remote_sync_directories_write_access(
    directory_paths: &[PathBuf],
) -> RemoteSyncWriteAccessResult {
    for directory_path in directory_paths {
        let result = check_remote_sync_directory_write_access(directory_path);
        if !result.ok {
            return result;
        }
    }
    RemoteSyncWriteAccessResult {
        ok: true,
        path: directory_paths
            .iter()
            .map(|path| path_to_string(path))
            .collect::<Vec<_>>()
            .join(", "),
        error: None,
    }
}
