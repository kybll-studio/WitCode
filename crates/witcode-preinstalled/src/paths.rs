use std::path::{Component, Path, PathBuf};

use crate::contract::{is_valid_tool_id, PreinstalledToolsRelease};
use crate::error::PreinstalledError;

/// Validates and returns an absolute data root path without parent traversal components.
pub fn validate_data_root(data_root: &Path) -> Result<PathBuf, PreinstalledError> {
    if !data_root.is_absolute() {
        return Err(PreinstalledError::invalid_input(
            "data root must be an absolute path",
        ));
    }
    if data_root
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        return Err(PreinstalledError::invalid_input(
            "data root must not contain '..'",
        ));
    }
    Ok(data_root.to_path_buf())
}

/// Mirrors resolvePreinstalledToolsPaths from the shared contract.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreinstalledToolsPaths {
    pub root_dir: PathBuf,
    pub bin_dir: PathBuf,
    pub tools_dir: PathBuf,
}

impl PreinstalledToolsPaths {
    pub fn resolve(
        data_root: &Path,
        release: PreinstalledToolsRelease,
    ) -> Result<Self, PreinstalledError> {
        let root = validate_data_root(data_root)?;
        let root_dir = root.join("preinstalled-tools").join(release.as_str());
        Ok(Self {
            bin_dir: root_dir.join("bin"),
            tools_dir: root_dir.join("tools"),
            root_dir,
        })
    }

    pub fn tool(&self, tool_id: &str) -> Result<ToolPaths, PreinstalledError> {
        if !is_valid_tool_id(tool_id) {
            return Err(PreinstalledError::invalid_input("invalid tool id"));
        }
        Ok(self.tool_paths_for_valid_id(tool_id))
    }

    /// Only call with an already validated tool id (recovery scanning).
    pub(crate) fn tool_paths_for_valid_id(&self, tool_id: &str) -> ToolPaths {
        let root_dir = self.tools_dir.join(tool_id);
        ToolPaths {
            record_path: root_dir.join("installation.json"),
            versions_dir: root_dir.join("versions"),
            staging_dir: root_dir.join("staging"),
            bin_dir: self.bin_dir.clone(),
            root_dir,
        }
    }
}

/// Mirrors resolvePreinstalledToolPaths from the shared contract.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolPaths {
    pub root_dir: PathBuf,
    pub bin_dir: PathBuf,
    pub record_path: PathBuf,
    pub versions_dir: PathBuf,
    pub staging_dir: PathBuf,
}

impl ToolPaths {
    pub fn version_dir(&self, resource_id: &str) -> PathBuf {
        self.versions_dir.join(resource_id)
    }
}
