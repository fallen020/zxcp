// SPDX-License-Identifier: GPL-3.0-or-later

//! Configuration and data-directory resolution.

use std::{
    fs,
    path::{Path, PathBuf},
};

use serde::Deserialize;

pub(crate) const DATABASE_FILE: &str = "zxcp.sqlite3";

/// Number of config-file reads in this process; counted only in tests so a
/// test can prove one command invocation reads the config exactly once.
#[cfg(test)]
pub(crate) static CONFIG_READS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// Returns the default data directory for this platform.
#[must_use]
pub(crate) fn default_data_dir() -> PathBuf {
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
#[serde(deny_unknown_fields)]
struct ConfigFile {
    data_dir: Option<PathBuf>,
}

/// Resolves the data directory from the explicit flag, the config file, then the default.
///
/// An explicit config file is always read and validated, even when an explicit
/// data directory is present. The explicit directory then wins for the data
/// directory only. Relative paths resolve against the current working
/// directory.
///
/// # Errors
///
/// Returns a usage message when the requested config file cannot be read or
/// parsed, names an unknown key, or sets an empty data directory, and when
/// the explicit data directory is empty.
pub(crate) fn resolve_data_dir(
    explicit: Option<&Path>,
    config: Option<&Path>,
) -> Result<PathBuf, String> {
    let from_config = match config {
        Some(path) => {
            #[cfg(test)]
            CONFIG_READS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let contents = fs::read_to_string(path)
                .map_err(|error| format!("cannot read config {}: {error}", path.display()))?;
            let parsed: ConfigFile = serde_json::from_str(&contents)
                .map_err(|error| format!("invalid config {}: {error}", path.display()))?;
            if parsed
                .data_dir
                .as_ref()
                .is_some_and(|directory| directory.to_string_lossy().trim().is_empty())
            {
                return Err(format!(
                    "invalid config {}: data_dir must not be empty",
                    path.display()
                ));
            }
            parsed.data_dir
        }
        None => None,
    };
    if let Some(directory) = explicit {
        if directory.to_string_lossy().trim().is_empty() {
            return Err("data directory must not be empty".to_owned());
        }
        return Ok(directory.to_path_buf());
    }
    Ok(from_config.unwrap_or_else(default_data_dir))
}
