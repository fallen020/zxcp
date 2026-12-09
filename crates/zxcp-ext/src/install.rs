// SPDX-License-Identifier: GPL-3.0-or-later

//! Artifact staging, signer selection, and atomic publication of installed extensions.

use std::{
    collections::HashSet,
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicUsize, Ordering},
};

use sha2::Digest as _;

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

fn recover(data_dir: &Path, store: &Store) -> Result<()> {
    let extensions_dir = data_dir.join("extensions");
    let staging_dir = extensions_dir.join("staging");
    if let Ok(entries) = fs::read_dir(&staging_dir) {
        for entry in entries.flatten() {
            if entry.file_type().is_ok_and(|kind| kind.is_file()) {
                let old_enough = entry
                    .metadata()
                    .ok()
                    .and_then(|metadata| metadata.modified().ok())
                    .and_then(|modified| modified.elapsed().ok())
                    .is_some_and(|age| age > std::time::Duration::from_secs(600));
                if old_enough {
                    let _ = fs::remove_file(entry.path());
                }
            }
        }
    }
    reconcile_publish_markers(&extensions_dir, store)?;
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
/// An intent marker recording the new row, the previous row and the backup path is written
/// before the artifact moves into place, and removed only after the row and trust pin commit.
/// A failed move restores the previous artifact from its backup, and a failed row write or
/// trust confirmation restores the previous row and artifact. A process stopped after the move
/// leaves the marker behind; the next `prepare` reconciles it against the stored row. Staging
/// bytes are discarded whenever publication fails. A later store open drops rows with a missing
/// artifact, and a later prepare removes artifacts without a row.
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

#[expect(
    clippy::too_many_lines,
    reason = "publication is one backup, marker, rename, insert and trust-pin sequence"
)]
fn publish(database: &Path, pending: &PendingInstall, fingerprint: &str) -> Result<InstallOutcome> {
    let store = Store::open(database)?;
    if let Some(existing) = store.find_installed(&pending.extension.package)?
        && existing.version_code == pending.extension.version_code
        && existing.extension_lib == pending.extension.extension_lib
    {
        discard(pending);
        return Ok(outcome(&existing, true));
    }
    let previous = store.find_installed(&pending.extension.package)?;
    let previous_backup = previous.as_ref().map(|row| {
        let backup = pending
            .final_path
            .with_extension(format!("jar.backup-{}", unique_id()));
        (row.clone(), backup)
    });
    let installed = InstalledExtension {
        package: pending.extension.package.clone(),
        version_code: pending.extension.version_code,
        version_name: pending.extension.version_name.clone(),
        jar_path: pending.final_path.to_string_lossy().into_owned(),
        signer_fingerprint: fingerprint.to_owned(),
        extension_lib: pending.extension.extension_lib.clone(),
    };
    let mut backup_path: Option<PathBuf> = None;
    if let Some((_, backup)) = &previous_backup
        && pending.final_path.exists()
    {
        fs::copy(&pending.final_path, backup).map_err(|error| io_error(&error))?;
        sync_file(backup)?;
        sync_parent_dir(backup)?;
        backup_path = Some(backup.clone());
    }
    let intent = PublishIntent {
        intended: installed.clone(),
        backup_path: backup_path.clone(),
        previous: previous.clone(),
        index_url: pending.repository.index_url.clone(),
        expected_pin: pending.repository.signing_key.clone(),
    };
    let marker_path = publish_marker_path(&pending.final_path);
    if let Err(error) = write_publish_marker(&marker_path, &intent) {
        if let Some((_, backup)) = &previous_backup {
            discard_path(backup);
        }
        discard_path(&marker_path);
        return Err(error);
    }
    if let Err(error) = publish_artifact(pending) {
        if let Some((_, backup)) = &previous_backup {
            restore_backup(backup, &pending.final_path)?;
        }
        remove_path(&marker_path)?;
        if let Some((_, backup)) = &previous_backup {
            discard_path(backup);
        }
        return Err(error);
    }
    let rollback_previous = previous_backup.as_ref().map(|(row, _)| row);
    let rollback_backup = previous_backup.as_ref().map(|(_, backup)| backup.as_path());
    if let Err(error) = store.insert_installed(&installed) {
        rollback_to_previous(
            &store,
            rollback_previous,
            rollback_backup,
            &pending.final_path,
            &pending.extension.package,
        )?;
        remove_path(&marker_path)?;
        if let Some((_, backup)) = &previous_backup {
            discard_path(backup);
        }
        return Err(error);
    }
    if pending.repository.signing_key != fingerprint {
        match store.confirm_signing_key_if_expected(
            &pending.repository.index_url,
            &pending.repository.signing_key,
            fingerprint,
        ) {
            Ok(()) => {}
            Err(error @ (Error::FingerprintChanged { .. } | Error::RepositoryNotFound { .. })) => {
                rollback_to_previous(
                    &store,
                    rollback_previous,
                    rollback_backup,
                    &pending.final_path,
                    &pending.extension.package,
                )?;
                remove_path(&marker_path)?;
                if let Some((_, backup)) = &previous_backup {
                    discard_path(backup);
                }
                return Err(error);
            }
            Err(error) => return Err(error),
        }
    }
    remove_path(&marker_path)?;
    if let Some((_, backup)) = &previous_backup {
        discard_path(backup);
    }
    Ok(outcome(&installed, false))
}

fn publish_artifact(pending: &PendingInstall) -> Result<()> {
    sync_file(&pending.staging_path)?;
    fs::rename(&pending.staging_path, &pending.final_path).map_err(|error| io_error(&error))?;
    sync_parent_dir(&pending.final_path)
}

fn rollback_to_previous(
    store: &Store,
    previous: Option<&InstalledExtension>,
    backup: Option<&Path>,
    intended_path: &Path,
    package: &str,
) -> Result<()> {
    if let Some(previous) = previous {
        if let Some(backup) = backup
            && backup.is_file()
        {
            store.insert_installed(previous)?;
            restore_backup(backup, intended_path)?;
        } else if Path::new(&previous.jar_path) == intended_path {
            store.remove_installed(package)?;
            remove_path(intended_path)?;
        } else {
            store.insert_installed(previous)?;
            remove_path(intended_path)?;
        }
    } else {
        store.remove_installed(package)?;
        remove_path(intended_path)?;
    }
    Ok(())
}

fn sync_file(path: &Path) -> Result<()> {
    fs::File::open(path)
        .and_then(|file| file.sync_all())
        .map_err(|error| io_error(&error))
}

fn sync_parent_dir(path: &Path) -> Result<()> {
    #[cfg(windows)]
    let _ = path;
    #[cfg(not(windows))]
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        fs::File::open(parent)
            .and_then(|dir| dir.sync_all())
            .map_err(|error| io_error(&error))?;
    }
    Ok(())
}

fn remove_path(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(io_error(&error)),
    }
}

struct PublishIntent {
    intended: InstalledExtension,
    backup_path: Option<PathBuf>,
    previous: Option<InstalledExtension>,
    index_url: String,
    expected_pin: String,
}

fn publish_marker_path(final_path: &Path) -> PathBuf {
    let mut name = final_path.as_os_str().to_owned();
    name.push(".publish");
    final_path.with_file_name(name)
}

fn write_publish_marker(marker_path: &Path, intent: &PublishIntent) -> Result<()> {
    let empty = InstalledExtension {
        package: String::new(),
        version_code: 0,
        version_name: String::new(),
        jar_path: String::new(),
        signer_fingerprint: String::new(),
        extension_lib: String::new(),
    };
    let previous = intent.previous.as_ref().unwrap_or(&empty);
    let backup_text = intent
        .backup_path
        .as_deref()
        .map_or_else(String::new, |path| path.to_string_lossy().into_owned());
    let values: Vec<&str> = vec![
        &intent.intended.package,
        &intent.intended.version_name,
        &intent.intended.jar_path,
        &intent.intended.signer_fingerprint,
        &intent.intended.extension_lib,
        &intent.index_url,
        &intent.expected_pin,
        &backup_text,
        &previous.package,
        &previous.version_name,
        &previous.jar_path,
        &previous.signer_fingerprint,
        &previous.extension_lib,
    ];
    if values.iter().any(|value| value.contains(['\n', '\r'])) {
        return Err(Error::InstallIo {
            detail: "publish marker value contains a newline".to_owned(),
        });
    }
    if let Some(parent) = marker_path.parent() {
        create_dir(parent)?;
    }
    let text = format!(
        "package={}\nversion_code={}\nversion_name={}\njar_path={}\nsigner_fingerprint={}\nextension_lib={}\nbackup_path={}\nprevious_present={}\nprevious_version_code={}\nprevious_version_name={}\nprevious_jar_path={}\nprevious_signer_fingerprint={}\nprevious_extension_lib={}\nrepository_index_url={}\nrepository_signing_key={}\n",
        intent.intended.package,
        intent.intended.version_code,
        intent.intended.version_name,
        intent.intended.jar_path,
        intent.intended.signer_fingerprint,
        intent.intended.extension_lib,
        backup_text,
        intent.previous.is_some(),
        previous.version_code,
        previous.version_name,
        previous.jar_path,
        previous.signer_fingerprint,
        previous.extension_lib,
        intent.index_url,
        intent.expected_pin,
    );
    fs::write(marker_path, text).map_err(|error| io_error(&error))?;
    sync_file(marker_path)?;
    sync_parent_dir(marker_path)
}

fn read_publish_marker(marker_path: &Path) -> Option<PublishIntent> {
    let text = fs::read_to_string(marker_path).ok()?;
    let fields: Vec<(&str, &str)> = text
        .lines()
        .filter_map(|line| line.split_once('='))
        .collect();
    let value = |key: &str| {
        fields
            .iter()
            .find(|(name, _)| *name == key)
            .map(|(_, value)| *value)
    };
    let intended = InstalledExtension {
        package: value("package")?.to_owned(),
        version_code: value("version_code")?.parse().ok()?,
        version_name: value("version_name")?.to_owned(),
        jar_path: value("jar_path")?.to_owned(),
        signer_fingerprint: value("signer_fingerprint")?.to_owned(),
        extension_lib: value("extension_lib")?.to_owned(),
    };
    let previous = if value("previous_present") == Some("true") {
        Some(InstalledExtension {
            package: intended.package.clone(),
            version_code: value("previous_version_code")?.parse().ok()?,
            version_name: value("previous_version_name")?.to_owned(),
            jar_path: value("previous_jar_path")?.to_owned(),
            signer_fingerprint: value("previous_signer_fingerprint")?.to_owned(),
            extension_lib: value("previous_extension_lib")?.to_owned(),
        })
    } else {
        None
    };
    Some(PublishIntent {
        backup_path: match value("backup_path") {
            Some("") | None => None,
            Some(path) => Some(PathBuf::from(path)),
        },
        previous,
        index_url: value("repository_index_url")?.to_owned(),
        expected_pin: value("repository_signing_key")?.to_owned(),
        intended,
    })
}

fn restore_backup(backup: &Path, target: &Path) -> Result<()> {
    if !backup.is_file() {
        return Ok(());
    }
    let temporary = target.with_extension(format!("jar.restore-{}", unique_id()));
    fs::copy(backup, &temporary).map_err(|error| io_error(&error))?;
    sync_file(&temporary)?;
    if let Err(error) = fs::rename(&temporary, target) {
        let _ = fs::remove_file(&temporary);
        return Err(io_error(&error));
    }
    sync_parent_dir(target)
}

fn reconcile_publish_markers(extensions_dir: &Path, store: &Store) -> Result<()> {
    let Ok(entries) = fs::read_dir(extensions_dir) else {
        return Ok(());
    };
    for entry in entries.flatten() {
        if !entry.file_name().to_string_lossy().ends_with(".publish") {
            continue;
        }
        let marker_path = entry.path();
        let Some(intent) = read_publish_marker(&marker_path) else {
            remove_path(&marker_path)?;
            continue;
        };
        reconcile_intent(store, &intent)?;
        remove_path(&marker_path)?;
        if let Some(backup) = &intent.backup_path {
            discard_path(backup);
        }
    }
    Ok(())
}

fn reconcile_intent(store: &Store, intent: &PublishIntent) -> Result<()> {
    let current = store.find_installed(&intent.intended.package)?;
    let intended_path = Path::new(&intent.intended.jar_path);
    if current.as_ref() == Some(&intent.intended) {
        if !confirm_intent_pin(store, intent)? {
            rollback_to_previous(
                store,
                intent.previous.as_ref(),
                intent.backup_path.as_deref(),
                intended_path,
                &intent.intended.package,
            )?;
        }
        return Ok(());
    }
    let backup_exists = intent
        .backup_path
        .as_ref()
        .is_some_and(|backup| backup.is_file());
    let already_rolled_back = !backup_exists
        && intent.previous.as_ref().is_some_and(|previous| {
            current.as_ref() == Some(previous) && previous.jar_path == intent.intended.jar_path
        });
    if !already_rolled_back {
        rollback_to_previous(
            store,
            intent.previous.as_ref(),
            intent.backup_path.as_deref(),
            intended_path,
            &intent.intended.package,
        )?;
    }
    Ok(())
}

fn confirm_intent_pin(store: &Store, intent: &PublishIntent) -> Result<bool> {
    if intent.expected_pin == intent.intended.signer_fingerprint {
        return Ok(true);
    }
    let Some(repository) = store.find_repository(&intent.index_url)? else {
        return Ok(false);
    };
    if repository.signing_key == intent.intended.signer_fingerprint {
        return Ok(true);
    }
    if repository.signing_key != intent.expected_pin {
        return Ok(false);
    }
    match store.confirm_signing_key_if_expected(
        &intent.index_url,
        &intent.expected_pin,
        &intent.intended.signer_fingerprint,
    ) {
        Ok(()) => Ok(true),
        Err(Error::FingerprintChanged { .. } | Error::RepositoryNotFound { .. }) => Ok(false),
        Err(error) => Err(error),
    }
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
    use std::fmt::Write as _;

    let mut name: String = package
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
        "extension".clone_into(&mut name);
    }
    let digest = sha2::Sha256::digest(package.as_bytes());
    let mut short = String::with_capacity(12);
    for byte in digest.iter().take(6) {
        let _ = write!(short, "{byte:02x}");
    }
    format!("{name}-{short}")
}

fn unique_id() -> String {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    format!(
        "{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const FINGERPRINT: &str = "9add655a78e96c4ec7a53ef89dccb557cb5d767489fac5e785d671a5a75d4da2";
    const OTHER_FINGERPRINT: &str =
        "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const CHANGED_FINGERPRINT: &str =
        "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    fn repository(signing_key: &str) -> Repository {
        Repository {
            name: "Comic Repository".to_owned(),
            index_url: "http://127.0.0.1:1/index.pb".to_owned(),
            badge: String::new(),
            website: String::new(),
            signing_key: signing_key.to_owned(),
        }
    }

    fn row(version_name: &str, signer: &str, jar_path: &Path) -> InstalledExtension {
        InstalledExtension {
            package: "dev.example.alpha".to_owned(),
            version_code: 106_001,
            version_name: version_name.to_owned(),
            jar_path: jar_path.to_string_lossy().into_owned(),
            signer_fingerprint: signer.to_owned(),
            extension_lib: "1.6".to_owned(),
        }
    }

    #[test]
    fn recovery_keeps_marker_and_backup_when_pin_confirmation_is_busy() {
        let dir = tempfile::tempdir().expect("temporary directory");
        let extensions = dir.path().join("extensions");
        fs::create_dir_all(&extensions).expect("create extensions directory");
        let database = dir.path().join("zxcp.sqlite3");
        let final_path = extensions.join("alpha.jar");
        fs::write(&final_path, b"new artifact").expect("write published artifact");
        let backup = extensions.join("alpha.jar.backup-1");
        fs::write(&backup, b"old artifact").expect("write backup artifact");
        let intended = row("1.6.2", OTHER_FINGERPRINT, &final_path);
        let previous = row("1.6.1", FINGERPRINT, &final_path);
        {
            let mut store = Store::open(&database).expect("open database");
            store
                .add_repository_with_extensions(&repository(FINGERPRINT), &[], &[])
                .expect("store repository");
            store
                .insert_installed(&intended)
                .expect("insert intended row");
        }
        let intent = PublishIntent {
            intended: intended.clone(),
            backup_path: Some(backup.clone()),
            previous: Some(previous),
            index_url: repository(FINGERPRINT).index_url,
            expected_pin: FINGERPRINT.to_owned(),
        };
        let marker = publish_marker_path(&final_path);
        write_publish_marker(&marker, &intent).expect("write publish marker");

        let lock = rusqlite::Connection::open(&database).expect("open locking connection");
        lock.execute_batch("BEGIN IMMEDIATE;")
            .expect("hold the write lock");
        let store = Store::open(&database).expect("open database");
        let result = reconcile_publish_markers(&extensions, &store);
        drop(store);
        lock.execute_batch("ROLLBACK;")
            .expect("release the write lock");

        assert!(result.is_err(), "busy pin confirmation must propagate");
        assert!(
            marker.exists(),
            "marker was discarded after a busy rollback"
        );
        assert!(
            backup.exists(),
            "backup was discarded after a busy rollback"
        );
        assert_eq!(
            fs::read(&final_path).expect("read published artifact"),
            b"new artifact",
            "rollback restored old bytes under the new row"
        );
        assert_eq!(
            Store::open(&database)
                .expect("reopen database")
                .find_installed("dev.example.alpha")
                .expect("find row"),
            Some(intended)
        );
    }

    #[test]
    fn recovery_fails_closed_when_the_backup_is_missing_for_a_same_path_update() {
        let dir = tempfile::tempdir().expect("temporary directory");
        let extensions = dir.path().join("extensions");
        fs::create_dir_all(&extensions).expect("create extensions directory");
        let database = dir.path().join("zxcp.sqlite3");
        let final_path = extensions.join("alpha.jar");
        fs::write(&final_path, b"new artifact").expect("write published artifact");
        let intended = row("1.6.2", OTHER_FINGERPRINT, &final_path);
        let previous = row("1.6.1", FINGERPRINT, &final_path);
        {
            let mut store = Store::open(&database).expect("open database");
            store
                .add_repository_with_extensions(&repository(CHANGED_FINGERPRINT), &[], &[])
                .expect("store repository");
            store
                .insert_installed(&intended)
                .expect("insert intended row");
        }
        let intent = PublishIntent {
            intended,
            backup_path: None,
            previous: Some(previous),
            index_url: repository(FINGERPRINT).index_url,
            expected_pin: FINGERPRINT.to_owned(),
        };
        let marker = publish_marker_path(&final_path);
        write_publish_marker(&marker, &intent).expect("write publish marker");
        let store = Store::open(&database).expect("open database");

        reconcile_publish_markers(&extensions, &store).expect("reconcile publish marker");

        assert!(
            store
                .find_installed("dev.example.alpha")
                .expect("find row")
                .is_none(),
            "row survived a rollback with no backup for the same path"
        );
        assert!(
            !final_path.exists(),
            "new bytes survived fail-closed rollback"
        );
    }

    #[test]
    fn a_newline_in_a_previous_marker_field_is_refused_before_publication() {
        let dir = tempfile::tempdir().expect("temporary directory");
        let extensions = dir.path().join("extensions/staging");
        fs::create_dir_all(&extensions).expect("create staging directory");
        let database = dir.path().join("zxcp.sqlite3");
        let final_path = dir.path().join("extensions/alpha.jar");
        fs::create_dir_all(final_path.parent().expect("extensions directory"))
            .expect("create extensions directory");
        fs::write(&final_path, b"old artifact").expect("write previous artifact");
        let previous = row("1.6\n1", FINGERPRINT, &final_path);
        {
            let mut store = Store::open(&database).expect("open database");
            store
                .add_repository_with_extensions(&repository(FINGERPRINT), &[], &[])
                .expect("store repository");
            store
                .insert_installed(&previous)
                .expect("insert previous row");
        }
        let staging_path = extensions.join("update.jar");
        fs::write(&staging_path, b"new artifact").expect("write staged artifact");
        let mut updated = ExtensionRecord {
            package: "dev.example.alpha".to_owned(),
            name: "Alpha Comics".to_owned(),
            version_code: 106_001,
            version_name: "1.6.2".to_owned(),
            extension_lib: "1.7".to_owned(),
            jar_url: None,
        };
        "1.7".clone_into(&mut updated.extension_lib);
        let pending = PendingInstall {
            extension: updated,
            repository: repository(FINGERPRINT),
            staging_path,
            final_path: final_path.clone(),
        };

        let error = finish(&database, pending, FINGERPRINT).expect_err("newline is refused");

        assert!(
            matches!(error, Error::InstallIo { .. }),
            "unexpected error: {error:?}"
        );
        assert_eq!(
            fs::read(&final_path).expect("read previous artifact"),
            b"old artifact",
            "publication proceeded with a corruptible marker"
        );
        assert!(
            !publish_marker_path(&final_path).exists(),
            "marker was written despite the invalid field"
        );
    }

    #[test]
    fn restoring_a_backup_keeps_the_backup_for_the_caller_to_discard() {
        let dir = tempfile::tempdir().expect("temporary directory");
        let backup = dir.path().join("alpha.jar.backup-1");
        let target = dir.path().join("alpha.jar");
        fs::write(&backup, b"old artifact").expect("write backup");
        fs::write(&target, b"new artifact").expect("write target");

        restore_backup(&backup, &target).expect("restore backup");

        assert_eq!(fs::read(&target).expect("read target"), b"old artifact");
        assert_eq!(
            fs::read(&backup).expect("backup kept"),
            b"old artifact",
            "restore consumed the backup before the marker was removed"
        );
    }

    #[test]
    fn a_completed_same_path_rollback_is_not_undone_by_the_next_recovery() {
        let dir = tempfile::tempdir().expect("temporary directory");
        let extensions = dir.path().join("extensions");
        fs::create_dir_all(&extensions).expect("create extensions directory");
        let database = dir.path().join("zxcp.sqlite3");
        let final_path = extensions.join("alpha.jar");
        fs::write(&final_path, b"old artifact").expect("write restored artifact");
        let intended = row("1.6.2", FINGERPRINT, &final_path);
        let previous = row("1.6.1", FINGERPRINT, &final_path);
        {
            let mut store = Store::open(&database).expect("open database");
            store
                .add_repository_with_extensions(&repository(FINGERPRINT), &[], &[])
                .expect("store repository");
            store
                .insert_installed(&previous)
                .expect("insert previous row");
        }
        let intent = PublishIntent {
            intended,
            backup_path: Some(extensions.join("alpha.jar.backup-gone")),
            previous: Some(previous.clone()),
            index_url: repository(FINGERPRINT).index_url,
            expected_pin: FINGERPRINT.to_owned(),
        };
        let marker = publish_marker_path(&final_path);
        write_publish_marker(&marker, &intent).expect("write publish marker");
        let store = Store::open(&database).expect("open database");

        reconcile_publish_markers(&extensions, &store).expect("reconcile publish marker");

        assert_eq!(
            store.find_installed("dev.example.alpha").expect("find row"),
            Some(previous),
            "completed rollback row was deleted by the next recovery"
        );
        assert_eq!(
            fs::read(&final_path).expect("read restored artifact"),
            b"old artifact",
            "completed rollback bytes were deleted by the next recovery"
        );
        assert!(!marker.exists(), "marker survived recovery");
    }

    fn seeded_previous(dir: &Path, final_path: &Path) -> (PathBuf, InstalledExtension) {
        let extensions = final_path.parent().expect("extensions directory");
        fs::create_dir_all(extensions).expect("create extensions directory");
        fs::write(final_path, b"old artifact").expect("write previous artifact");
        let database = dir.join("zxcp.sqlite3");
        let previous = row("1.6.1", FINGERPRINT, final_path);
        let mut store = Store::open(&database).expect("open database");
        store
            .add_repository_with_extensions(
                &repository(FINGERPRINT),
                &[],
                &[ExtensionRecord {
                    package: "dev.example.alpha".to_owned(),
                    name: "Alpha Comics".to_owned(),
                    version_code: 106_001,
                    version_name: "1.6.1".to_owned(),
                    extension_lib: "1.6".to_owned(),
                    jar_url: Some("http://127.0.0.1:1/extension.jar".to_owned()),
                }],
            )
            .expect("store repository");
        store
            .insert_installed(&previous)
            .expect("insert previous row");
        (database, previous)
    }

    fn manual_update(dir: &Path, final_path: &Path) -> PendingInstall {
        let staging_dir = dir.join("extensions/staging");
        fs::create_dir_all(&staging_dir).expect("create staging directory");
        let staging_path = staging_dir.join("manual-update.jar");
        fs::write(&staging_path, b"new artifact").expect("write staged update");
        PendingInstall {
            extension: ExtensionRecord {
                package: "dev.example.alpha".to_owned(),
                name: "Alpha Comics".to_owned(),
                version_code: 106_001,
                version_name: "1.6.2".to_owned(),
                extension_lib: "1.6".to_owned(),
                jar_url: None,
            },
            repository: repository(FINGERPRINT),
            staging_path,
            final_path: final_path.to_path_buf(),
        }
    }

    fn write_intent(
        final_path: &Path,
        intended: &InstalledExtension,
        backup: Option<&Path>,
        previous: &InstalledExtension,
        expected_pin: &str,
    ) -> PathBuf {
        let marker = publish_marker_path(final_path);
        let intent = PublishIntent {
            intended: intended.clone(),
            backup_path: backup.map(Path::to_path_buf),
            previous: Some(previous.clone()),
            index_url: repository(FINGERPRINT).index_url,
            expected_pin: expected_pin.to_owned(),
        };
        write_publish_marker(&marker, &intent).expect("write publish marker");
        marker
    }

    #[test]
    fn an_interrupted_update_restores_the_previous_artifact_on_the_next_prepare() {
        let dir = tempfile::tempdir().expect("temporary directory");
        let final_path = dir.path().join("extensions/alpha.jar");
        let (database, previous) = seeded_previous(dir.path(), &final_path);
        let pending = manual_update(dir.path(), &final_path);
        let backup = final_path.with_extension("jar.backup-4242");
        fs::copy(&final_path, &backup).expect("copy previous artifact to backup");
        let intended = row("1.6.2", FINGERPRINT, &final_path);
        let marker = write_intent(
            &final_path,
            &intended,
            Some(&backup),
            &previous,
            FINGERPRINT,
        );
        fs::rename(&pending.staging_path, &final_path).expect("publish new bytes");

        let restarted = prepare(dir.path(), &database, "dev.example.alpha").expect("restart");

        assert!(matches!(restarted, Preparation::AlreadyInstalled(row) if row == previous));
        assert_eq!(
            fs::read(&final_path).expect("read recovered bytes"),
            b"old artifact",
            "new bytes stayed published under the old row"
        );
        assert!(!marker.exists(), "publish marker survived recovery");
        assert!(!backup.exists(), "backup survived recovery");
        assert_eq!(
            Store::open(&database)
                .expect("reopen database")
                .find_installed("dev.example.alpha")
                .expect("find row"),
            Some(previous)
        );
    }

    #[test]
    fn an_interrupted_update_after_the_row_write_confirms_the_pin_on_recovery() {
        let dir = tempfile::tempdir().expect("temporary directory");
        let final_path = dir.path().join("extensions/alpha.jar");
        let (database, previous) = seeded_previous(dir.path(), &final_path);
        let pending = manual_update(dir.path(), &final_path);
        let backup = final_path.with_extension("jar.backup-4343");
        fs::copy(&final_path, &backup).expect("copy previous artifact to backup");
        let intended = row("1.6.2", OTHER_FINGERPRINT, &final_path);
        let marker = write_intent(
            &final_path,
            &intended,
            Some(&backup),
            &previous,
            FINGERPRINT,
        );
        fs::rename(&pending.staging_path, &final_path).expect("publish new bytes");
        Store::open(&database)
            .expect("reopen database")
            .insert_installed(&intended)
            .expect("insert intended row");

        let restarted = prepare(dir.path(), &database, "dev.example.alpha").expect("restart");

        assert!(matches!(restarted, Preparation::AlreadyInstalled(row) if row == intended));
        assert_eq!(
            fs::read(&final_path).expect("read published bytes"),
            b"new artifact"
        );
        assert!(!marker.exists(), "publish marker survived recovery");
        assert!(!backup.exists(), "backup survived recovery");
        assert_eq!(
            Store::open(&database)
                .expect("reopen database")
                .find_repository(&repository(FINGERPRINT).index_url)
                .expect("find repository")
                .expect("repository exists")
                .signing_key,
            OTHER_FINGERPRINT,
            "trust pin was not confirmed during recovery"
        );
    }

    #[test]
    fn recovery_reinserts_the_previous_row_when_the_store_open_dropped_it() {
        let dir = tempfile::tempdir().expect("temporary directory");
        let final_path = dir.path().join("extensions/alpha.jar");
        let (database, previous) = seeded_previous(dir.path(), &final_path);
        let pending = manual_update(dir.path(), &final_path);
        let backup = final_path.with_extension("jar.backup-5151");
        fs::copy(&final_path, &backup).expect("copy previous artifact to backup");
        let intended = row("1.6.2", FINGERPRINT, &final_path);
        let marker = write_intent(
            &final_path,
            &intended,
            Some(&backup),
            &previous,
            FINGERPRINT,
        );
        fs::remove_file(&final_path).expect("remove destination");

        let restarted = prepare(dir.path(), &database, "dev.example.alpha").expect("restart");

        assert!(matches!(restarted, Preparation::AlreadyInstalled(row) if row == previous));
        assert_eq!(
            fs::read(&final_path).expect("restored artifact exists"),
            b"old artifact",
            "backup bytes were not restored"
        );
        assert_eq!(
            Store::open(&database)
                .expect("reopen database")
                .find_installed("dev.example.alpha")
                .expect("find row"),
            Some(previous),
            "previous row was not reinserted"
        );
        assert!(!marker.exists(), "publish marker survived recovery");
        assert!(!backup.exists(), "backup survived recovery");
        discard(&pending);
    }

    #[test]
    fn a_literal_marker_from_the_previous_format_still_recovers() {
        let dir = tempfile::tempdir().expect("temporary directory");
        let final_path = dir.path().join("extensions/alpha.jar");
        let (database, previous) = seeded_previous(dir.path(), &final_path);
        let pending = manual_update(dir.path(), &final_path);
        let backup = final_path.with_extension("jar.backup-4242");
        fs::copy(&final_path, &backup).expect("copy previous artifact to backup");
        let marker = publish_marker_path(&final_path);
        fs::write(
            &marker,
            format!(
                "package=dev.example.alpha\nversion_code=106001\nversion_name=1.6.2\njar_path={}\nsigner_fingerprint={FINGERPRINT}\nextension_lib=1.6\nbackup_path={}\nprevious_present=true\nprevious_version_code=106001\nprevious_version_name=1.6.1\nprevious_jar_path={}\nprevious_signer_fingerprint={FINGERPRINT}\nprevious_extension_lib=1.6\nrepository_index_url=http://127.0.0.1:1/index.pb\nrepository_signing_key={FINGERPRINT}\n",
                final_path.display(),
                backup.display(),
                final_path.display(),
            ),
        )
        .expect("write literal publish marker");
        fs::rename(&pending.staging_path, &final_path).expect("publish new bytes");

        let restarted = prepare(dir.path(), &database, "dev.example.alpha").expect("restart");

        assert!(matches!(restarted, Preparation::AlreadyInstalled(row) if row == previous));
        assert_eq!(
            fs::read(&final_path).expect("read recovered bytes"),
            b"old artifact",
            "new bytes stayed published under the old row"
        );
        assert!(!marker.exists(), "publish marker survived recovery");
        assert!(!backup.exists(), "backup survived recovery");
    }

    #[test]
    fn sync_helpers_flush_files_and_report_missing_paths() {
        let dir = tempfile::tempdir().expect("temporary directory");
        let file = dir.path().join("marker.txt");
        fs::write(&file, b"intent").expect("write file");

        sync_file(&file).expect("sync existing file");
        sync_parent_dir(&file).expect("sync parent directory");
        assert!(sync_file(&dir.path().join("missing.txt")).is_err());
    }
}
