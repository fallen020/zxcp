// SPDX-License-Identifier: GPL-3.0-or-later

//! Configuration and data-directory resolution.

use std::{
    fs,
    path::{Path, PathBuf},
};

use serde::Deserialize;

pub(crate) const DATABASE_FILE: &str = "zxcp.sqlite3";

/// Returns the default data directory for this platform.
#[must_use]
pub fn default_data_dir() -> PathBuf {
    directories::ProjectDirs::from("", "", "zxcp").map_or_else(
        || std::env::temp_dir().join("zxcp"),
        |directories| directories.data_dir().to_path_buf(),
    )
}

pub(crate) fn prepare_data_dir(directory: &Path) -> std::io::Result<PathBuf> {
    fs::create_dir_all(directory)?;
    fs::canonicalize(directory)
}

#[derive(Deserialize)]
struct ConfigFile {
    data_dir: Option<PathBuf>,
}

/// Resolves the data directory from the explicit flag, the config file, then the default.
///
/// # Errors
///
/// Returns a usage message when the requested config file cannot be read or parsed.
pub(crate) fn resolve_data_dir(
    explicit: Option<&Path>,
    config: Option<&Path>,
) -> Result<PathBuf, String> {
    if let Some(directory) = explicit {
        return Ok(directory.to_path_buf());
    }
    let Some(path) = config else {
        return Ok(default_data_dir());
    };
    let contents = fs::read_to_string(path)
        .map_err(|error| format!("cannot read config {}: {error}", path.display()))?;
    let parsed: ConfigFile = serde_json::from_str(&contents)
        .map_err(|error| format!("invalid config {}: {error}", path.display()))?;
    Ok(parsed.data_dir.unwrap_or_else(default_data_dir))
}
