// SPDX-License-Identifier: GPL-3.0-or-later

//! Artifact staging, signer selection, and atomic publication of installed extensions.

use std::{
    collections::HashSet,
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicUsize, Ordering},
};

use sha2::Digest as _;

use zxcp_core::{library_version_supported, sync_file, sync_parent_dir};

use crate::{
    error::{Error, Result, io_error},
    index::NO_SIGNING_KEY,
    repository::download_jar,
    store::{ExtensionRecord, InstalledExtension, Repository, Store, canonical_or_self},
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
    prepare_inner(data_dir, database, package, None)
}

/// Like [`prepare`], but refuses when the currently published record differs from
/// `expected`, the record an earlier validation approved. The comparison happens before
/// anything is downloaded, so a changed index cannot slip an unvalidated version in.
///
/// # Errors
///
/// Returns the same errors as [`prepare`], plus [`Error::InstallIo`] when the published
/// record no longer matches `expected`.
pub fn prepare_with_expected(
    data_dir: &Path,
    database: &Path,
    package: &str,
    expected: &ExtensionRecord,
) -> Result<Preparation> {
    prepare_inner(data_dir, database, package, Some(expected))
}

fn prepare_inner(
    data_dir: &Path,
    database: &Path,
    package: &str,
    expected: Option<&ExtensionRecord>,
) -> Result<Preparation> {
    let store = Store::open(database)?;
    recover(data_dir, &store)?;
    let Some(indexed) = store.find_extension(package)? else {
        return Err(Error::NotFound {
            package: package.to_owned(),
        });
    };
    if let Some(expected) = expected
        && expected != &indexed.extension
    {
        return Err(Error::InstallIo {
            detail: format!(
                "published extension {package} changed during the update; retry the update"
            ),
        });
    }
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
    // Markers, the orphan sweep, and stale-backup cleanup run under the same lock
    // probe as publishing: while a publisher holds the lock, all are skipped, so a
    // second process can never delete an artifact whose row has not committed yet.
    if !store.begin_immediate_if_free()? {
        return Ok(());
    }
    sweep_old_backups(&extensions_dir);
    let result = reconcile_markers_locked(&publish_markers(&extensions_dir), store)
        .and_then(|discards| sweep_orphans(&extensions_dir, store).map(|()| discards));
    match result {
        Ok(discards) => {
            store.finish_immediate(true)?;
            discard_intents(&discards)
        }
        Err(error) => {
            store.finish_immediate(false)?;
            Err(error)
        }
    }
}

fn sweep_old_backups(extensions_dir: &Path) {
    if let Ok(entries) = fs::read_dir(extensions_dir) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !name.contains(".jar.backup-") {
                continue;
            }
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

fn discard_intents(discards: &[(PathBuf, Option<PathBuf>)]) -> Result<()> {
    for (marker, backup) in discards {
        remove_path(marker)?;
        if let Some(backup) = backup {
            discard_path(backup);
        }
    }
    Ok(())
}

fn sweep_orphans(extensions_dir: &Path, store: &Store) -> Result<()> {
    let installed = store.list_installed()?;
    // Path identity is the file itself: a row that reaches the same JAR through a
    // symlinked directory, or through a stale absolute path from before a move, still
    // references that JAR. Compare canonical paths and file names, not raw strings.
    // File-name comparison is case-sensitive; names written here are case-consistent,
    // so only a cross-machine restore with different casing can miss.
    let referenced_paths: HashSet<PathBuf> = installed
        .iter()
        .filter(|row| !row.jar_path.is_empty())
        .map(|row| canonical_or_self(Path::new(&row.jar_path)))
        .collect();
    let referenced_names: HashSet<String> = installed
        .iter()
        .filter(|row| !row.jar_path.is_empty())
        .filter_map(|row| Path::new(&row.jar_path).file_name())
        .map(|name| name.to_string_lossy().into_owned())
        .collect();
    let packages: Vec<(String, i64)> = installed
        .iter()
        .map(|row| (artifact_name(&row.package), row.version_code))
        .collect();
    if let Ok(entries) = fs::read_dir(extensions_dir) {
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let is_jar = entry.path().extension().and_then(|ext| ext.to_str()) == Some("jar");
            if !kind.is_file() || !is_jar {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            let belongs = referenced_paths.contains(&canonical_or_self(&entry.path()))
                || referenced_names.contains(&name)
                || packages.iter().any(|(package, version_code)| {
                    name.starts_with(&format!("{package}-"))
                        && jar_version(&name) == Some(*version_code)
                });
            if !belongs {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
    Ok(())
}

fn jar_version(file_name: &str) -> Option<i64> {
    file_name
        .strip_suffix(".jar")?
        .rsplit_once('-')
        .and_then(|(_, version)| version.parse().ok())
}

fn same_path(left: &str, right: &Path) -> bool {
    canonical_or_self(Path::new(left)) == canonical_or_self(right)
        || Path::new(left).file_name().is_some_and(|name| {
            right
                .file_name()
                .is_some_and(|other| name == other && !Path::new(left).exists())
        })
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
/// The store write lock is held from the marker write until the commit, so recovery in another
/// process can only take over a marker whose publisher is gone. A failed move restores the
/// previous artifact from its backup, and a failed row write or trust confirmation restores
/// the previous row and artifact. A process stopped after the move leaves the marker behind;
/// the next `prepare` reconciles it against the stored row. Staging bytes are discarded
/// whenever publication fails. On success the previous version's artifact is removed and
/// unfinished queued jobs are pointed at the new artifact. A later prepare removes artifacts
/// that no installed row references.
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
    store.begin_immediate()?;
    match publish_locked(&store, pending, fingerprint) {
        Ok(locked) => {
            store.finish_immediate(true)?;
            if locked.already_installed {
                discard(pending);
                return Ok(locked.outcome);
            }
            // The row is committed; cleanup failures here must not report a failed
            // install. A leftover marker is reconciled by the next recovery, and a
            // leftover stale artifact is swept by the next prepare.
            let _ = remove_path(&locked.marker_path);
            if let Some((_, backup)) = &locked.previous_backup {
                discard_path(backup);
            }
            if let Some((previous, _)) = &locked.previous_backup
                && !same_path(&previous.jar_path, &pending.final_path)
            {
                let _ = remove_path(Path::new(&previous.jar_path));
            }
            Ok(locked.outcome)
        }
        Err(failure) => {
            // If the rollback itself fails, leave the marker and backup in place
            // for recovery instead of cleaning up around a still-open transaction.
            store.finish_immediate(false)?;
            if failure.leave_intent {
                return Err(failure.error);
            }
            let rollback_previous = failure.previous_backup.as_ref().map(|(row, _)| row);
            let rollback_backup = failure
                .previous_backup
                .as_ref()
                .map(|(_, backup)| backup.as_path());
            if failure.phase == PublishPhase::Row {
                rollback_to_previous(
                    &store,
                    rollback_previous,
                    rollback_backup,
                    &pending.final_path,
                    &pending.extension.package,
                )?;
            } else if failure.phase == PublishPhase::Artifact
                && let Some((_, backup)) = &failure.previous_backup
            {
                restore_backup(backup, &pending.final_path)?;
            }
            remove_path(&failure.marker_path)?;
            if let Some((_, backup)) = &failure.previous_backup {
                discard_path(backup);
            }
            Err(failure.error)
        }
    }
}

struct LockedPublish {
    outcome: InstallOutcome,
    already_installed: bool,
    previous_backup: Option<(InstalledExtension, PathBuf)>,
    marker_path: PathBuf,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum PublishPhase {
    Marker,
    Artifact,
    Row,
}

struct PublishFailure {
    error: Error,
    phase: PublishPhase,
    leave_intent: bool,
    previous_backup: Option<(InstalledExtension, PathBuf)>,
    marker_path: PathBuf,
}

#[expect(
    clippy::too_many_lines,
    reason = "publication is one backup, marker, rename, insert and trust-pin sequence"
)]
fn publish_locked(
    store: &Store,
    pending: &PendingInstall,
    fingerprint: &str,
) -> std::result::Result<LockedPublish, Box<PublishFailure>> {
    let marker_path = publish_marker_path(&pending.final_path);
    let fail = |error, phase, previous_backup: Option<(InstalledExtension, PathBuf)>| {
        Box::new(PublishFailure {
            error,
            phase,
            leave_intent: false,
            previous_backup,
            marker_path: marker_path.clone(),
        })
    };
    let existing = store
        .find_installed(&pending.extension.package)
        .map_err(|error| fail(error, PublishPhase::Marker, None))?;
    if let Some(existing) = &existing
        && existing.version_code == pending.extension.version_code
        && existing.extension_lib == pending.extension.extension_lib
    {
        return Ok(LockedPublish {
            outcome: outcome(existing, true),
            already_installed: true,
            previous_backup: None,
            marker_path,
        });
    }
    let previous = existing;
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
        let copied = fs::copy(&pending.final_path, backup)
            .map_err(|error| io_error(&error))
            .and_then(|_| sync_file(backup).map_err(|error| io_error(&error)))
            .and_then(|()| sync_parent_dir(backup).map_err(|error| io_error(&error)));
        if let Err(error) = copied {
            return Err(fail(error, PublishPhase::Marker, previous_backup));
        }
        backup_path = Some(backup.clone());
    }
    let intent = PublishIntent {
        intended: installed.clone(),
        backup_path: backup_path.clone(),
        previous: previous.clone(),
        index_url: pending.repository.index_url.clone(),
        expected_pin: pending.repository.signing_key.clone(),
    };
    if let Err(error) = write_publish_marker(&marker_path, &intent) {
        return Err(fail(error, PublishPhase::Marker, previous_backup));
    }
    if let Err(error) = publish_artifact(pending) {
        return Err(fail(error, PublishPhase::Artifact, previous_backup));
    }
    if let Err(error) = store.insert_installed(&installed) {
        return Err(fail(error, PublishPhase::Row, previous_backup));
    }
    if let Some(previous) = &previous
        && !same_path(&previous.jar_path, &pending.final_path)
        && let Err(error) = store.rewrite_queue_jar_path(&previous.jar_path, &installed.jar_path)
    {
        return Err(fail(error, PublishPhase::Row, previous_backup));
    }
    if pending.repository.signing_key != fingerprint {
        match store.confirm_signing_key_if_expected(
            &pending.repository.index_url,
            &pending.repository.signing_key,
            fingerprint,
        ) {
            Ok(()) => {}
            Err(error @ (Error::FingerprintChanged { .. } | Error::RepositoryNotFound { .. })) => {
                return Err(fail(error, PublishPhase::Row, previous_backup));
            }
            Err(error) => {
                return Err(Box::new(PublishFailure {
                    error,
                    phase: PublishPhase::Row,
                    leave_intent: true,
                    previous_backup,
                    marker_path,
                }));
            }
        }
    }
    Ok(LockedPublish {
        outcome: outcome(&installed, false),
        already_installed: false,
        previous_backup,
        marker_path,
    })
}

fn publish_artifact(pending: &PendingInstall) -> Result<()> {
    sync_file(&pending.staging_path).map_err(|error| io_error(&error))?;
    fs::rename(&pending.staging_path, &pending.final_path).map_err(|error| io_error(&error))?;
    sync_parent_dir(&pending.final_path).map_err(|error| io_error(&error))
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
        } else if same_path(&previous.jar_path, intended_path) {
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
    sync_file(marker_path).map_err(|error| io_error(&error))?;
    sync_parent_dir(marker_path).map_err(|error| io_error(&error))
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
    sync_file(&temporary).map_err(|error| io_error(&error))?;
    if let Err(error) = fs::rename(&temporary, target) {
        let _ = fs::remove_file(&temporary);
        return Err(io_error(&error));
    }
    sync_parent_dir(target).map_err(|error| io_error(&error))
}

fn publish_markers(extensions_dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(extensions_dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .is_some_and(|name| name.to_string_lossy().ends_with(".publish"))
        })
        .collect()
}

/// Reconciles each marker and returns the marker and backup files to discard after
/// the surrounding transaction commits. Discarding inside the transaction would
/// destroy the evidence recovery needs if the commit itself fails.
fn reconcile_markers_locked(
    markers: &[PathBuf],
    store: &Store,
) -> Result<Vec<(PathBuf, Option<PathBuf>)>> {
    let mut discards = Vec::new();
    for marker_path in markers {
        let Some(intent) = read_publish_marker(marker_path) else {
            discards.push((marker_path.clone(), None));
            continue;
        };
        reconcile_intent(store, &intent)?;
        discards.push((marker_path.clone(), intent.backup_path.clone()));
    }
    Ok(discards)
}

fn reconcile_intent(store: &Store, intent: &PublishIntent) -> Result<()> {
    let current = store.find_installed(&intent.intended.package)?;
    let intended_path = Path::new(&intent.intended.jar_path);
    if current.as_ref() == Some(&intent.intended) {
        // The row must never claim a version whose bytes are not on disk.
        if !intended_path.exists() {
            rollback_to_previous(
                store,
                intent.previous.as_ref(),
                intent.backup_path.as_deref(),
                intended_path,
                &intent.intended.package,
            )?;
            return Ok(());
        }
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

/// Deletes every stored artifact of one package under the data directory.
///
/// The current artifact named by `installed` and every `{artifact}-{version}.jar` file of
/// the same package are removed. Paths must resolve inside the data directory. A failed
/// deletion returns an error before any other state changes, so the caller can keep the
/// installed row and retry the removal.
///
/// # Errors
///
/// Returns [`Error::InstallIo`] when the data directory cannot be resolved, an artifact
/// resolves outside it, or a deletion fails for a reason other than the file already
/// being gone.
pub fn remove_package_artifacts(data_dir: &Path, installed: &InstalledExtension) -> Result<()> {
    let root = fs::canonicalize(data_dir).map_err(|error| io_error(&error))?;
    let mut targets: Vec<PathBuf> = Vec::new();
    if !installed.jar_path.is_empty() {
        let candidate = Path::new(&installed.jar_path);
        let candidate = if candidate.is_absolute() {
            candidate.to_path_buf()
        } else {
            root.join(candidate)
        };
        if let Ok(resolved) = fs::canonicalize(&candidate) {
            if !resolved.starts_with(&root) {
                return Err(Error::InstallIo {
                    detail: format!(
                        "JAR {} for {} is outside the data directory {}",
                        resolved.display(),
                        installed.package,
                        root.display()
                    ),
                });
            }
            targets.push(resolved);
        }
    }
    let prefix = format!("{}-", artifact_name(&installed.package));
    let extensions_dir = root.join("extensions");
    if let Ok(entries) = fs::read_dir(&extensions_dir) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !name.starts_with(&prefix) || !name.ends_with(".jar") {
                continue;
            }
            if let Ok(resolved) = fs::canonicalize(entry.path())
                && resolved.starts_with(&root)
                && !targets.contains(&resolved)
            {
                targets.push(resolved);
            }
        }
    }
    for target in targets {
        match fs::remove_file(&target) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(io_error(&error)),
        }
    }
    Ok(())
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

    #[cfg(unix)]
    #[test]
    fn recovery_keeps_a_jar_reached_through_a_symlinked_path() {
        let dir = tempfile::tempdir().expect("temporary directory");
        let extensions = dir.path().join("extensions");
        fs::create_dir_all(&extensions).expect("create extensions directory");
        let jar = extensions.join("old.jar");
        fs::write(&jar, b"old artifact").expect("write previous artifact");
        let alias = dir.path().with_file_name(format!(
            "{}-alias",
            dir.path()
                .file_name()
                .expect("temp dir name")
                .to_string_lossy()
        ));
        std::os::unix::fs::symlink(dir.path(), &alias).expect("create alias");
        let aliased_jar = alias.join("extensions/old.jar");
        let database = dir.path().join("zxcp.sqlite3");
        {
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
                .insert_installed(&row("1.6.1", FINGERPRINT, &aliased_jar))
                .expect("insert row through alias");
        }
        let store = Store::open(&database).expect("reopen database");

        recover(dir.path(), &store).expect("run recovery");

        assert!(jar.exists(), "recovery deleted the aliased jar");
        assert_eq!(
            store
                .find_installed("dev.example.alpha")
                .expect("find row")
                .expect("row survives")
                .version_name,
            "1.6.1"
        );
        let _ = fs::remove_file(&alias);
    }

    #[test]
    fn recovery_skips_the_orphan_sweep_while_a_publisher_holds_the_lock() {
        let dir = tempfile::tempdir().expect("temporary directory");
        let extensions = dir.path().join("extensions");
        fs::create_dir_all(&extensions).expect("create extensions directory");
        let database = dir.path().join("zxcp.sqlite3");
        let previous_path = extensions.join("dev-example-alpha-aaaa-1.jar");
        fs::write(&previous_path, b"old artifact").expect("write previous artifact");
        let mut previous = row("1.6.1", FINGERPRINT, &previous_path);
        previous.version_code = 106_000;
        {
            let mut store = Store::open(&database).expect("open database");
            store
                .add_repository_with_extensions(&repository(FINGERPRINT), &[], &[])
                .expect("store repository");
            store
                .insert_installed(&previous)
                .expect("insert previous row");
        }
        // A live publisher's uncommitted artifact: new version file, no row yet,
        // marker present, write lock held by the raw connection below.
        let new_path = extensions.join("dev-example-alpha-aaaa-2.jar");
        fs::write(&new_path, b"new artifact").expect("write in-flight artifact");
        let backup = extensions.join("dev-example-alpha-aaaa-2.jar.backup-1");
        fs::write(&backup, b"old artifact").expect("write backup artifact");
        let mut intended = row("1.6.2", FINGERPRINT, &new_path);
        intended.version_code = 106_001;
        let intent = PublishIntent {
            intended,
            backup_path: Some(backup.clone()),
            previous: Some(previous),
            index_url: repository(FINGERPRINT).index_url,
            expected_pin: FINGERPRINT.to_owned(),
        };
        let marker = publish_marker_path(&new_path);
        write_publish_marker(&marker, &intent).expect("write publish marker");

        let lock = rusqlite::Connection::open(&database).expect("open locking connection");
        lock.execute_batch("BEGIN IMMEDIATE;")
            .expect("hold the write lock");
        let store = Store::open(&database).expect("open database");
        let result = recover(dir.path(), &store);
        drop(store);
        lock.execute_batch("ROLLBACK;")
            .expect("release the write lock");

        result.expect("recovery skips while busy");
        assert_eq!(
            fs::read(&new_path).expect("read in-flight artifact"),
            b"new artifact",
            "recovery touched the in-flight bytes"
        );
        assert!(marker.exists(), "marker was discarded while busy");
        assert!(backup.exists(), "backup was discarded while busy");
    }

    #[cfg(unix)]
    #[test]
    fn recovery_keeps_an_aged_backup_while_a_publisher_holds_the_lock() {
        let dir = tempfile::tempdir().expect("temporary directory");
        let final_path = dir.path().join("extensions/alpha.jar");
        let (database, _previous) = seeded_previous(dir.path(), &final_path);
        let backup = final_path.with_extension("jar.backup-999");
        fs::write(&backup, b"old artifact").expect("write aged backup");
        let aged = std::process::Command::new("touch")
            .arg("-t")
            .arg("202001010000.00")
            .arg(&backup)
            .status()
            .expect("run touch");
        assert!(aged.success(), "touch failed to age the backup");

        let lock = rusqlite::Connection::open(&database).expect("open locking connection");
        lock.execute_batch("BEGIN IMMEDIATE;")
            .expect("hold the write lock");
        let result = prepare(dir.path(), &database, "dev.example.alpha");
        lock.execute_batch("ROLLBACK;")
            .expect("release the write lock");

        assert!(
            matches!(result, Ok(Preparation::AlreadyInstalled(_))),
            "prepare did not take the already-installed path: {result:?}"
        );
        assert!(
            backup.exists(),
            "aged backup was deleted while a publisher held the lock"
        );
    }

    #[test]
    fn recovery_skips_a_marker_while_the_store_is_busy() {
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
        let result = recover(extensions.parent().expect("extensions parent"), &store);
        drop(store);
        lock.execute_batch("ROLLBACK;")
            .expect("release the write lock");

        assert!(
            result.is_ok(),
            "busy store must skip recovery instead of taking over a live publisher: {result:?}"
        );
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

        recover(extensions.parent().expect("extensions parent"), &store)
            .expect("reconcile publish marker");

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

        recover(extensions.parent().expect("extensions parent"), &store)
            .expect("reconcile publish marker");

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
    fn a_successful_update_replaces_the_previous_jar_and_moves_queued_jobs() {
        let dir = tempfile::tempdir().expect("temporary directory");
        let extensions = dir.path().join("extensions");
        fs::create_dir_all(&extensions).expect("create extensions directory");
        let previous_path = extensions.join("alpha-1.jar");
        fs::write(&previous_path, b"old artifact").expect("write previous artifact");
        let database = dir.path().join("zxcp.sqlite3");
        let mut previous = row("1.6.1", FINGERPRINT, &previous_path);
        previous.version_code = 106_000;
        let job_id = {
            let mut store = Store::open(&database).expect("open database");
            store
                .add_repository_with_extensions(&repository(FINGERPRINT), &[], &[])
                .expect("store repository");
            store
                .insert_installed(&previous)
                .expect("insert previous row");
            store
                .insert_job_with_source(
                    "https://series.test/a/1",
                    "https://series.test/a",
                    "Alpha Source",
                    Some("101"),
                    Some(&previous_path.to_string_lossy()),
                )
                .expect("queue job")
        };
        let new_path = extensions.join("alpha-2.jar");
        let pending = manual_update(dir.path(), &new_path);

        finish(&database, pending, FINGERPRINT).expect("publish update");

        assert!(!previous_path.exists(), "previous jar survived the update");
        assert_eq!(
            fs::read(&new_path).expect("read new artifact"),
            b"new artifact"
        );
        let store = Store::open(&database).expect("reopen database");
        let job = store
            .find_job(job_id)
            .expect("read job")
            .expect("job exists");
        assert_eq!(
            job.jar_path.as_deref(),
            Some(new_path.to_string_lossy().as_ref()),
            "queued job still points at the replaced artifact"
        );
    }

    #[test]
    fn an_update_after_a_data_directory_move_still_moves_queued_jobs() {
        let dir = tempfile::tempdir().expect("temporary directory");
        let data_a = dir.path().join("a");
        let data_b = dir.path().join("b");
        let previous_path_a = data_a.join("extensions/alpha-1.jar");
        fs::create_dir_all(previous_path_a.parent().expect("extensions directory"))
            .expect("create extensions directory");
        fs::write(&previous_path_a, b"old artifact").expect("write previous artifact");
        let database_a = data_a.join("zxcp.sqlite3");
        let mut previous = row("1.6.1", FINGERPRINT, &previous_path_a);
        previous.version_code = 106_000;
        let job_id = {
            let mut store = Store::open(&database_a).expect("open database");
            store
                .add_repository_with_extensions(&repository(FINGERPRINT), &[], &[])
                .expect("store repository");
            store
                .insert_installed(&previous)
                .expect("insert previous row");
            store
                .insert_job_with_source(
                    "https://series.test/a/1",
                    "https://series.test/a",
                    "Alpha Source",
                    Some("101"),
                    Some(&previous_path_a.to_string_lossy()),
                )
                .expect("queue job")
        };
        fs::rename(&data_a, &data_b).expect("move data directory");
        let database_b = data_b.join("zxcp.sqlite3");
        let new_path = data_b.join("extensions/alpha-2.jar");
        let pending = manual_update(&data_b, &new_path);

        finish(&database_b, pending, FINGERPRINT).expect("publish update after move");

        let store = Store::open(&database_b).expect("reopen database");
        let job = store
            .find_job(job_id)
            .expect("read job")
            .expect("job exists");
        assert_eq!(
            job.jar_path.as_deref(),
            Some(new_path.to_string_lossy().as_ref()),
            "queued job was stranded on the pre-move path"
        );
        assert!(
            !data_b.join("extensions/alpha-1.jar").exists(),
            "previous jar survived the update"
        );
    }

    #[test]
    fn a_queue_rewrite_collision_deletes_the_stale_duplicate_job() {
        let dir = tempfile::tempdir().expect("temporary directory");
        let extensions = dir.path().join("extensions");
        fs::create_dir_all(&extensions).expect("create extensions directory");
        let previous_path = extensions.join("alpha-1.jar");
        fs::write(&previous_path, b"old artifact").expect("write previous artifact");
        let database = dir.path().join("zxcp.sqlite3");
        let mut previous = row("1.6.1", FINGERPRINT, &previous_path);
        previous.version_code = 106_000;
        let new_path = extensions.join("alpha-2.jar");
        let (stale_id, current_id) = {
            let mut store = Store::open(&database).expect("open database");
            store
                .add_repository_with_extensions(&repository(FINGERPRINT), &[], &[])
                .expect("store repository");
            store
                .insert_installed(&previous)
                .expect("insert previous row");
            let stale = store
                .insert_job_with_source(
                    "https://series.test/a/1",
                    "https://series.test/a",
                    "Alpha Source",
                    Some("101"),
                    Some(&previous_path.to_string_lossy()),
                )
                .expect("queue stale job");
            let current = store
                .insert_job_with_source(
                    "https://series.test/a/1",
                    "https://series.test/a",
                    "Alpha Source",
                    Some("101"),
                    Some(&new_path.to_string_lossy()),
                )
                .expect("queue current job");
            (stale, current)
        };
        let pending = manual_update(dir.path(), &new_path);

        finish(&database, pending, FINGERPRINT).expect("publish update");

        let store = Store::open(&database).expect("reopen database");
        assert!(
            store.find_job(stale_id).expect("read stale job").is_none(),
            "stale duplicate job survived the rewrite"
        );
        let job = store
            .find_job(current_id)
            .expect("read current job")
            .expect("current job exists");
        assert_eq!(
            job.jar_path.as_deref(),
            Some(new_path.to_string_lossy().as_ref())
        );
    }

    #[test]
    fn all_version_artifacts_are_deleted_with_the_current_artifact() {
        let dir = tempfile::tempdir().expect("temporary directory");
        let extensions = dir.path().join("extensions");
        fs::create_dir_all(&extensions).expect("create extensions directory");
        let prefix = artifact_name("dev.example.alpha");
        let current = extensions.join(format!("{prefix}-2.jar"));
        let stale = extensions.join(format!("{prefix}-1.jar"));
        let unrelated = extensions.join("other.jar");
        for path in [&current, &stale, &unrelated] {
            fs::write(path, b"artifact").expect("write artifact");
        }
        let installed = row("1.6.2", FINGERPRINT, &current);

        remove_package_artifacts(dir.path(), &installed).expect("remove artifacts");

        assert!(!current.exists(), "current artifact survived removal");
        assert!(!stale.exists(), "stale version survived removal");
        assert!(unrelated.exists(), "unrelated artifact was removed");
    }

    #[test]
    fn artifact_deletion_failure_returns_an_error() {
        let dir = tempfile::tempdir().expect("temporary directory");
        let extensions = dir.path().join("extensions");
        fs::create_dir_all(&extensions).expect("create extensions directory");
        // A directory where the artifact file belongs cannot be unlinked as a file,
        // for any user including root.
        let current = extensions.join("alpha.jar");
        fs::create_dir_all(&current).expect("create artifact directory");
        let installed = row("1.6.2", FINGERPRINT, &current);

        let result = remove_package_artifacts(dir.path(), &installed);

        assert!(result.is_err(), "deletion unexpectedly succeeded");
        assert!(current.exists(), "artifact vanished despite the failure");
    }
}
