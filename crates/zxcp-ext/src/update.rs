// SPDX-License-Identifier: GPL-3.0-or-later

//! Version rules that decide whether a published extension may replace an installed one.

use crate::{
    error::{Error, Result},
    store::{ExtensionRecord, InstalledExtension},
};

/// Parses a numeric `major.minor` extension library version.
///
/// # Errors
///
/// Returns [`Error::InvalidLibraryVersion`] unless `version` has exactly two decimal components.
pub fn parse_library_version(version: &str) -> Result<(u32, u32)> {
    let mut parts = version.split('.');
    let (Some(major), Some(minor), None) = (parts.next(), parts.next(), parts.next()) else {
        return Err(invalid(version));
    };
    let (Ok(major), Ok(minor)) = (major.parse::<u32>(), minor.parse::<u32>()) else {
        return Err(invalid(version));
    };
    Ok((major, minor))
}

fn invalid(version: &str) -> Error {
    Error::InvalidLibraryVersion {
        version: version.to_owned(),
    }
}

/// Reports whether `candidate` may replace `installed`.
///
/// A higher version code is accepted without consulting the library version. At an equal code the
/// numeric library version decides; a lower or malformed library version is not an update. Display
/// version strings are never compared.
///
/// # Errors
///
/// Returns [`Error::InvalidLibraryVersion`] when an equal code requires a library comparison and
/// either library version is malformed.
pub fn can_update(installed: &InstalledExtension, candidate: &ExtensionRecord) -> Result<bool> {
    if candidate.version_code > installed.version_code {
        return Ok(true);
    }
    if candidate.version_code < installed.version_code {
        return Ok(false);
    }
    let current = parse_library_version(&installed.extension_lib)?;
    let published = parse_library_version(&candidate.extension_lib)?;
    Ok(published > current)
}
