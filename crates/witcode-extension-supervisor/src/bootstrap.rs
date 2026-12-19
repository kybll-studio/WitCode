//! Materializes the embedded Node bootstrap script (`js/bootstrap.mjs`) to a
//! runtime file so Node can execute it as an ESM module.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// The embedded Node extension host bootstrap / plugin SDK.
pub const BOOTSTRAP_SCRIPT: &str = include_str!("../js/bootstrap.mjs");

static BOOTSTRAP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// A materialized bootstrap file; removed on drop.
#[derive(Debug)]
pub struct BootstrapFile {
    path: PathBuf,
}

impl BootstrapFile {
    /// Writes the embedded bootstrap script into `runtime_dir` with a unique
    /// file name.
    pub fn materialize(runtime_dir: &Path) -> io::Result<Self> {
        fs::create_dir_all(runtime_dir)?;
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let counter = BOOTSTRAP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let file_name = format!(
            "witcode-extension-host-{}-{timestamp}-{counter}.mjs",
            std::process::id()
        );
        let path = runtime_dir.join(file_name);
        // `create_new` prevents overwriting a pre-existing file in a shared
        // temp directory.
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)?;
        io::Write::write_all(&mut file, BOOTSTRAP_SCRIPT.as_bytes())?;
        file.sync_all()?;
        Ok(Self { path })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for BootstrapFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn materializes_and_removes_bootstrap_file() {
        let dir = std::env::temp_dir().join(format!(
            "witcode-supervisor-bootstrap-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        let path = {
            let file = BootstrapFile::materialize(&dir).expect("materialize");
            let path = file.path().to_path_buf();
            assert!(path.is_file());
            assert_eq!(fs::read_to_string(&path).expect("read"), BOOTSTRAP_SCRIPT);
            path
        };
        assert!(!path.exists(), "bootstrap file must be removed on drop");
        let _ = fs::remove_dir_all(&dir);
    }
}
