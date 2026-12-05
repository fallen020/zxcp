// SPDX-License-Identifier: GPL-3.0-or-later

//! Artifact staging, signer selection, and atomic publication of installed extensions.

use std::{
    collections::HashSet,
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicUsize, Ordering},
};

use zxcp_core::library_version_supported;

use crate::{
    error::{Error, Result, io_error},
    index::NO_SIGNING_KEY,
    repository::download_jar,
    store::{ExtensionRecord, InstalledExtension, Repository, Store},
};

/// Maximum bytes accepted from a downloaded JAR artifact.
pub const MAX_JAR_BYTES: u64 = 64 * 1024 * 1024;

/// An artifact downloaded to a private staging path and ready for signer verification.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PendingInstall {
    /// The indexed extension being installed.
    pub extension: ExtensionRecord,
    /// The repository that published the extension.
    pub repository: Repository,
    /// Path holding the downloaded bytes until verification succeeds.
    pub staging_path: PathBuf,
    /// Path the artifact takes once verification succeeds.
    pub final_path: PathBuf,
}

/// The result of preparing an install request.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Preparation {
    /// The artifact is staged and ready for verification.
    Install(PendingInstall),
    /// This package and version are already installed.
    AlreadyInstalled(InstalledExtension),
}

/// The result of a successful installation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InstallOutcome {
    /// Stable package identifier.
    pub package: String,
    /// Extension version code that was installed.
    pub version_code: i64,
    /// Display version that was installed.
    pub version_name: String,
    /// Path of the published JAR artifact.
    pub jar_path: String,
    /// Signer fingerprint accepted for this installation.
    pub signer_fingerprint: String,
    /// Whether the request was a no-op.
    pub already_installed: bool,
}

/// Downloads an indexed extension to a private staging path.
///
/// No installed row and no published artifact exist until [`finish`] succeeds. A repeat request
/// for the same package and version is returned as [`Preparation::AlreadyInstalled`].
///
/// # Errors
///
/// Returns [`Error::NotFound`] for an unknown package, [`Error::UnsupportedLibraryVersion`]
/// for an unusable declared version, [`Error::NoJarPublished`] when the index publishes no
/// artifact, [`Error::Download`] for a failed fetch, [`Error::InstallIo`] for a filesystem
/// failure, and [`Error::Database`] for a failed query.
pub fn prepare(data_dir: &Path, database: &Path, package: &str) -> Result<Preparation> {
    let store = Store::open(database)?;
    recover(data_dir, &store)?;
    let Some(indexed) = store.find_extension(package)? else {
        return Err(Error::NotFound {
            package: package.to_owned(),
        });
    };
    if !library_version_supported(&indexed.extension.extension_lib) {
        return Err(Error::UnsupportedLibraryVersion {
            version: indexed.extension.extension_lib.clone(),
        });
    }
    let jar_url = indexed
        .extension
        .jar_url
        .as_deref()
        .filter(|url| !url.is_empty())
        .ok_or(Error::NoJarPublished)?;
    if let Some(existing) = store.find_installed(package)?
        && existing.version_code == indexed.extension.version_code
        && existing.extension_lib == indexed.extension.extension_lib
    {
        return Ok(Preparation::AlreadyInstalled(existing));
    }

    let extensions_dir = data_dir.join("extensions");
    create_dir(&extensions_dir)?;
    let staging_dir = extensions_dir.join("staging");
    create_dir(&staging_dir)?;
    let name = artifact_name(package);
    let version = indexed.extension.version_code;
    let staging_path = staging_dir.join(format!("{name}-{version}-{}.jar", unique_id()));
    let final_path = extensions_dir.join(format!("{name}-{version}.jar"));
    if let Err(error) = download_jar(jar_url, &staging_path, MAX_JAR_BYTES) {
        discard_path(&staging_path);
        return Err(error);
    }
    Ok(Preparation::Install(PendingInstall {
        extension: indexed.extension,
        repository: indexed.repository,
        staging_path,
        final_path,
    }))
}

// A restart can leave a staged artifact behind or a published artifact without a row. The row
// side is reconciled when the store opens; here the file side is brought back in line.
fn recover(data_dir: &Path, store: &Store) -> Result<()> {
    let extensions_dir = data_dir.join("extensions");
    let staging_dir = extensions_dir.join("staging");
    if let Ok(entries) = fs::read_dir(&staging_dir) {
        for entry in entries.flatten() {
            if entry.file_type().is_ok_and(|kind| kind.is_file()) {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
    let installed = store.list_installed()?;
    let referenced: HashSet<String> = installed.iter().map(|row| row.jar_path.clone()).collect();
    let packages: Vec<String> = installed
        .iter()
        .map(|row| artifact_name(&row.package))
        .collect();
    if let Ok(entries) = fs::read_dir(&extensions_dir) {
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let is_jar = entry.path().extension().and_then(|ext| ext.to_str()) == Some("jar");
            if !kind.is_file() || !is_jar {
                continue;
            }
            let path = entry.path().to_string_lossy().into_owned();
            let name = entry.file_name().to_string_lossy().into_owned();
            let belongs = referenced.contains(&path)
                || packages
                    .iter()
                    .any(|package| name.starts_with(&format!("{package}-")));
            if !belongs {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
    Ok(())
}

/// Chooses the signer fingerprint that may be trusted for an installation.
///
/// An artifact with no signer, a malformed digest, or a digest that differs from the pinned
/// fingerprint is rejected. A repository without a pin needs explicit confirmation.
///
/// # Errors
///
/// Returns [`Error::UnsignedJar`], [`Error::InvalidIndex`], [`Error::TrustConfirmationRequired`],
/// or [`Error::FingerprintChanged`] when no signer is trusted.
pub fn select_signer(pinned: &str, digests: &[String]) -> Result<String> {
    let Some(first) = digests.first() else {
        return Err(Error::UnsignedJar);
    };
    for digest in digests {
        let valid = digest.len() == 64
            && digest
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte));
        if !valid {
            return Err(Error::InvalidIndex {
                detail: "signer digest must be 64 lowercase hex characters".to_owned(),
            });
        }
    }
    if pinned == NO_SIGNING_KEY {
        return Err(Error::TrustConfirmationRequired {
            detail: "repository has no pinned signing fingerprint".to_owned(),
            candidate: Some(first.clone()),
        });
    }
    if digests.iter().any(|digest| digest == pinned) {
        return Ok(pinned.to_owned());
    }
    Err(Error::FingerprintChanged {
        pinned: pinned.to_owned(),
        actual: first.clone(),
    })
}

/// Publishes a verified artifact and records its metadata.
///
/// The row is written before the artifact moves into place. A failed move removes the row, and a
/// failed trust confirmation removes both the row and the published artifact. Staging bytes are
/// discarded whenever publication fails. A later store open drops rows with a missing artifact,
/// and a later prepare removes artifacts without a row.
///
/// # Errors
///
/// Returns [`Error::InstallIo`] when the move fails, [`Error::Database`] when a statement fails,
/// or an error from [`Store::insert_installed`] for an unusable fingerprint.
#[expect(
    clippy::needless_pass_by_value,
    reason = "the public entry point keeps its ownership signature stable for callers"
)]
pub fn finish(
    database: &Path,
    pending: PendingInstall,
    fingerprint: &str,
) -> Result<InstallOutcome> {
    let result = publish(database, &pending, fingerprint);
    if result.is_err() {
        discard(&pending);
    }
    result
}

fn publish(database: &Path, pending: &PendingInstall, fingerprint: &str) -> Result<InstallOutcome> {
    let store = Store::open(database)?;
    if let Some(existing) = store.find_installed(&pending.extension.package)?
        && existing.version_code == pending.extension.version_code
        && existing.extension_lib == pending.extension.extension_lib
    {
        discard(pending);
        return Ok(outcome(&existing, true));
    }
    let installed = InstalledExtension {
        package: pending.extension.package.clone(),
        version_code: pending.extension.version_code,
        version_name: pending.extension.version_name.clone(),
        jar_path: pending.final_path.to_string_lossy().into_owned(),
        signer_fingerprint: fingerprint.to_owned(),
        extension_lib: pending.extension.extension_lib.clone(),
    };
    store.insert_installed(&installed)?;
    if let Err(error) = publish_artifact(pending) {
        let _ = store.remove_installed(&installed.package);
        return Err(error);
    }
    if let Err(error) = store.confirm_signing_key(&pending.repository.index_url, fingerprint) {
        let _ = store.remove_installed(&installed.package);
        discard_path(&pending.final_path);
        return Err(error);
    }
    Ok(outcome(&installed, false))
}

fn publish_artifact(pending: &PendingInstall) -> Result<()> {
    if pending.final_path.exists() {
        fs::remove_file(&pending.final_path).map_err(|error| io_error(&error))?;
    }
    fs::rename(&pending.staging_path, &pending.final_path).map_err(|error| io_error(&error))
}

/// Removes the staging file of a pending install.
pub fn discard(pending: &PendingInstall) {
    discard_path(&pending.staging_path);
}

/// Builds a command result from a stored installed row.
#[must_use]
pub fn outcome(installed: &InstalledExtension, already_installed: bool) -> InstallOutcome {
    InstallOutcome {
        package: installed.package.clone(),
        version_code: installed.version_code,
        version_name: installed.version_name.clone(),
        jar_path: installed.jar_path.clone(),
        signer_fingerprint: installed.signer_fingerprint.clone(),
        already_installed,
    }
}

fn create_dir(path: &Path) -> Result<()> {
    fs::create_dir_all(path).map_err(|error| io_error(&error))
}

fn discard_path(path: &Path) {
    if path.exists() {
        let _ = fs::remove_file(path);
    }
}

fn artifact_name(package: &str) -> String {
    let name: String = package
        .chars()
        .take(80)
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.') {
                character
            } else {
                '_'
            }
        })
        .collect();
    if name.is_empty() {
        "extension".to_owned()
    } else {
        name
    }
}

fn unique_id() -> String {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    format!(
        "{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}
