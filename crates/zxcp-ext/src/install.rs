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
/// for the same package and version is returned as [`Preparation::AlreadyInstalled`] while its
/// JAR is present; when the JAR file is missing the artifact is downloaded again.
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
        && Path::new(&existing.jar_path).is_file()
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
    let result = reconcile_markers_locked(&publish_markers(&extensions_dir), store).and_then(
        |mut discards| {
            reconcile_removal_markers_locked(&removal_markers(&extensions_dir), store).and_then(
                |removal_discards| {
                    discards.extend(removal_discards);
                    sweep_old_backups(&extensions_dir, &discards);
                    sweep_orphans(&extensions_dir, store).map(|()| discards)
                },
            )
        },
    );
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

/// Replays leftover markers so a crash between rename and commit is reconciled before use.
/// Skipped while a live publisher holds the lock and owns its in-flight state.
pub(crate) fn replay_leftover_markers(data_dir: &Path, store: &Store) -> Result<()> {
    if !store.begin_immediate_if_free()? {
        return Ok(());
    }
    let extensions_dir = data_dir.join("extensions");
    let result = reconcile_markers_locked(&publish_markers(&extensions_dir), store).and_then(
        |mut discards| {
            reconcile_removal_markers_locked(&removal_markers(&extensions_dir), store).map(
                |removal_discards| {
                    discards.extend(removal_discards);
                    discards
                },
            )
        },
    );
    // Roll back on failure so no transaction leaks into the next operation.
    match result {
        Ok(discards) => match store.finish_immediate(true) {
            Ok(()) => discard_intents(&discards),
            Err(error) => {
                let _ = store.finish_immediate(false);
                Err(error)
            }
        },
        Err(error) => {
            let _ = store.finish_immediate(false);
            Err(error)
        }
    }
}

fn sweep_old_backups(extensions_dir: &Path, discards: &[(PathBuf, Option<PathBuf>)]) {
    // Backups of reconciled markers are discarded only after the transaction
    // commits, so the sweep must leave them for that discard.
    let keep: HashSet<PathBuf> = discards
        .iter()
        .filter_map(|(_, backup)| backup.as_ref())
        .map(|backup| canonical_or_self(backup))
        .collect();
    if let Ok(entries) = fs::read_dir(extensions_dir) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !name.contains(".jar.backup-") || keep.contains(&canonical_or_self(&entry.path())) {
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
/// Publication is recoverable after process death: an intent marker and a
/// backup of the previous artifact make the move, the row write, and the
/// trust pin one reconcilable sequence, and failed publication discards
/// staging bytes. On success unfinished queued jobs are pointed at the
/// new artifact, and the previous version's artifact is removed on a
/// best-effort basis. A differing fingerprint confirms the new pin only
/// after the caller obtained explicit confirmation for the signer change.
///
/// # Errors
///
/// Returns [`Error::InstallIo`] when the move fails, [`Error::Database`] when a statement fails,
/// [`Error::RepositoryNotFound`] or [`Error::FingerprintChanged`] when the repository is gone or
/// its pin changed since preparation, or an error from [`Store::insert_installed`] for an
/// unusable fingerprint.
pub fn finish(
    database: &Path,
    pending: PendingInstall,
    fingerprint: &str,
) -> Result<InstallOutcome> {
    finish_publishing(database, pending, fingerprint, None)
}

/// Like [`finish`], but refuses when the currently published record differs
/// from `expected`, the record the update staged over. The comparison happens
/// inside the publication lock, before any marker, artifact or row write, so
/// an update cannot overwrite a version committed after staging. An exact
/// version-code and library match still publishes as a no-op while its JAR is present.
/// An update never changes the repository pin: a differing fingerprint is
/// refused under the publication lock, before any write.
///
/// # Errors
///
/// Returns the same errors as [`finish`], plus [`Error::InstallIo`] when the
/// published record no longer matches `expected`.
pub fn finish_with_expected(
    database: &Path,
    pending: PendingInstall,
    fingerprint: &str,
    expected: &InstalledExtension,
) -> Result<InstallOutcome> {
    finish_publishing(database, pending, fingerprint, Some(expected))
}

fn finish_publishing(
    database: &Path,
    pending: PendingInstall,
    fingerprint: &str,
    expected: Option<&InstalledExtension>,
) -> Result<InstallOutcome> {
    let result = publish(
        database,
        &pending,
        fingerprint,
        expected,
        &|| {},
        &|| {},
        &|| {},
    );
    if result.is_err() {
        discard(&pending);
    }
    result
}

fn publish(
    database: &Path,
    pending: &PendingInstall,
    fingerprint: &str,
    expected: Option<&InstalledExtension>,
    before_rollback: &dyn Fn(),
    before_recheck: &dyn Fn(),
    before_previous_cleanup: &dyn Fn(),
) -> Result<InstallOutcome> {
    let store = Store::open(database)?;
    store.begin_immediate()?;
    if let Err(error) = store.begin_savepoint() {
        store.finish_immediate(false)?;
        return Err(error);
    }
    before_recheck();
    match publish_locked(&store, pending, fingerprint, expected) {
        Ok(locked) => {
            store.finish_immediate(true)?;
            if locked.already_installed {
                discard(pending);
                return Ok(locked.outcome);
            }
            // The row is committed; cleanup failures here must not report a failed
            // install. A leftover marker is reconciled by the next recovery. A
            // missed previous-file removal leaves at most one unreferenced
            // file per package behind (a same-version canonical name is not
            // swept while the version matches); no row points at it.
            before_previous_cleanup();
            let _ = remove_path(&locked.marker_path);
            if let Some((_, backup)) = &locked.previous_backup {
                discard_path(backup);
            }
            if let Some((previous, _)) = &locked.previous_backup {
                delete_previous_artifact(database, previous, &locked.outcome.jar_path);
            }
            Ok(locked.outcome)
        }
        Err(failure) => {
            if failure.leave_intent {
                store.finish_immediate(false)?;
                return Err(failure.error);
            }
            // The write lock stays held until the filesystem rollback is
            // done: rolling back to the savepoint undoes the failed
            // publish's row writes, the rollback below restores the
            // previous row and artifact inside the same transaction, and
            // only then does the commit release the lock. If the rollback
            // fails, the whole transaction rolls back instead and the
            // marker and backup stay in place for recovery.
            before_rollback();
            match rollback_failed_publish(&store, &failure, pending) {
                Ok(()) => store.finish_immediate(true)?,
                Err(error) => {
                    store.finish_immediate(false)?;
                    return Err(error);
                }
            }
            Err(failure.error)
        }
    }
}

/// Deletes the previous artifact of a committed publish, best-effort, under
/// the write lock so a racing reinstall keeps its JAR; misses go to the sweep.
fn delete_previous_artifact(database: &Path, previous: &InstalledExtension, outcome_path: &str) {
    if same_path(&previous.jar_path, Path::new(outcome_path)) {
        return;
    }
    let Ok(store) = Store::open(database) else {
        return;
    };
    let Ok(()) = store.begin_immediate() else {
        return;
    };
    // Failed read: leave the artifact for the sweep, never unlink on doubt.
    if let Ok(rows) = store.list_installed() {
        let referenced = rows.iter().any(|row| {
            same_path(&row.jar_path, Path::new(&previous.jar_path))
                || same_path(&previous.jar_path, Path::new(&row.jar_path))
        });
        if !referenced {
            let _ = remove_path(Path::new(&previous.jar_path));
        }
    }
    if store.finish_immediate(true).is_err() {
        let _ = store.finish_immediate(false);
    }
}

/// Restores the pre-publish row and artifact after a failed publish.
///
/// Runs inside the publish transaction: rolling back to the savepoint
/// undoes the failed publish's row writes, then the previous row and
/// artifact are restored with bare statements, so no nested transaction
/// or lock acquisition happens on this path.
fn rollback_failed_publish(
    store: &Store,
    failure: &PublishFailure,
    pending: &PendingInstall,
) -> Result<()> {
    store.rollback_to_savepoint()?;
    let rollback_previous = failure.previous_backup.as_ref().map(|(row, _)| row);
    let rollback_backup = failure
        .previous_backup
        .as_ref()
        .map(|(_, backup)| backup.as_path());
    if failure.phase == PublishPhase::Row {
        rollback_to_previous(
            store,
            rollback_previous,
            rollback_backup,
            &failure.artifact_path,
            &pending.extension.package,
        )?;
    } else if failure.phase == PublishPhase::Artifact && failure.artifact_published {
        // Only undo the destination if the rename changed it.
        match &failure.previous_backup {
            Some((_, backup)) if backup.is_file() => {
                restore_backup(backup, &failure.artifact_path)?;
            }
            _ => remove_artifact_file(&failure.artifact_path)?,
        }
    }
    remove_path(&failure.marker_path)?;
    if let Some((_, backup)) = &failure.previous_backup {
        discard_path(backup);
    }
    Ok(())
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
    artifact_path: PathBuf,
    /// Whether the staged artifact was renamed onto `artifact_path`;
    /// rollback must not touch a destination a failed rename never changed.
    artifact_published: bool,
}

#[expect(
    clippy::too_many_lines,
    reason = "publication is one backup, marker, rename, insert and trust-pin sequence"
)]
fn publish_locked(
    store: &Store,
    pending: &PendingInstall,
    fingerprint: &str,
    expected: Option<&InstalledExtension>,
) -> std::result::Result<LockedPublish, Box<PublishFailure>> {
    let marker_path = publish_marker_path(&pending.final_path);
    let fail = |error,
                phase,
                previous_backup: Option<(InstalledExtension, PathBuf)>,
                artifact_path: PathBuf,
                artifact_published: bool| {
        Box::new(PublishFailure {
            error,
            phase,
            leave_intent: false,
            previous_backup,
            marker_path: marker_path.clone(),
            artifact_path,
            artifact_published,
        })
    };
    let current_repository = store
        .find_repository(&pending.repository.index_url)
        .map_err(|error| {
            fail(
                error,
                PublishPhase::Marker,
                None,
                pending.final_path.clone(),
                false,
            )
        })?;
    let current_repository = match current_repository {
        None => {
            return Err(fail(
                Error::RepositoryNotFound {
                    url: pending.repository.index_url.clone(),
                },
                PublishPhase::Marker,
                None,
                pending.final_path.clone(),
                false,
            ));
        }
        Some(repository) if repository.signing_key != pending.repository.signing_key => {
            return Err(fail(
                Error::FingerprintChanged {
                    pinned: pending.repository.signing_key.clone(),
                    actual: repository.signing_key,
                },
                PublishPhase::Marker,
                None,
                pending.final_path.clone(),
                false,
            ));
        }
        Some(repository) => repository,
    };
    let existing = store
        .find_installed(&pending.extension.package)
        .map_err(|error| {
            fail(
                error,
                PublishPhase::Marker,
                None,
                pending.final_path.clone(),
                false,
            )
        })?;
    if let Some(existing) = &existing
        && existing.version_code == pending.extension.version_code
        && existing.extension_lib == pending.extension.extension_lib
        && Path::new(&existing.jar_path).is_file()
    {
        return Ok(LockedPublish {
            outcome: outcome(existing, true),
            already_installed: true,
            previous_backup: None,
            marker_path,
        });
    }
    if let Some(expected) = expected
        && existing.as_ref() != Some(expected)
    {
        return Err(fail(
            Error::InstallIo {
                detail: format!(
                    "installed extension {} changed during the update; retry the update",
                    pending.extension.package
                ),
            },
            PublishPhase::Marker,
            None,
            pending.final_path.clone(),
            false,
        ));
    }
    // An update must not rewrite the shared repository pin: refuse a signer
    // differing from the pin under this lock, before any write.
    if expected.is_some() && fingerprint != current_repository.signing_key {
        return Err(fail(
            Error::FingerprintChanged {
                pinned: current_repository.signing_key.clone(),
                actual: fingerprint.to_owned(),
            },
            PublishPhase::Marker,
            None,
            pending.final_path.clone(),
            false,
        ));
    }
    let previous = existing;
    // Same-path replacement: publish to a fresh generation path so the
    // committed file is never overwritten before the row commits.
    let generation_path = previous.as_ref().and_then(|row| {
        same_path(&row.jar_path, &pending.final_path).then(|| generation_path(&pending.final_path))
    });
    let effective_path = generation_path
        .clone()
        .unwrap_or_else(|| pending.final_path.clone());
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
        jar_path: effective_path.to_string_lossy().into_owned(),
        signer_fingerprint: fingerprint.to_owned(),
        extension_lib: pending.extension.extension_lib.clone(),
        origin_index_url: Some(current_repository.index_url.clone()),
    };
    let mut backup_path: Option<PathBuf> = None;
    if let Some((_, backup)) = &previous_backup
        && generation_path.is_none()
        && pending.final_path.exists()
    {
        let copied = fs::copy(&pending.final_path, backup)
            .map_err(|error| io_error(&error))
            .and_then(|_| sync_file(backup).map_err(|error| io_error(&error)))
            .and_then(|()| sync_parent_dir(backup).map_err(|error| io_error(&error)));
        if let Err(error) = copied {
            return Err(fail(
                error,
                PublishPhase::Marker,
                previous_backup,
                effective_path.clone(),
                false,
            ));
        }
        backup_path = Some(backup.clone());
    }
    let intent = PublishIntent {
        intended: installed.clone(),
        backup_path: backup_path.clone(),
        previous: previous.clone(),
        index_url: pending.repository.index_url.clone(),
        expected_pin: pending.repository.signing_key.clone(),
        pin_change_approved: expected.is_none() && fingerprint != current_repository.signing_key,
    };
    if let Err(error) = write_publish_marker(&marker_path, &intent) {
        return Err(fail(
            error,
            PublishPhase::Marker,
            previous_backup,
            effective_path.clone(),
            false,
        ));
    }
    if let Err(failure) = publish_artifact(&pending.staging_path, &effective_path) {
        return Err(fail(
            failure.error,
            PublishPhase::Artifact,
            previous_backup,
            effective_path.clone(),
            failure.renamed,
        ));
    }
    if let Err(error) = store.insert_installed(&installed) {
        return Err(fail(
            error,
            PublishPhase::Row,
            previous_backup,
            effective_path.clone(),
            true,
        ));
    }
    if let Some(previous) = &previous
        && !same_path(&previous.jar_path, &effective_path)
        && let Err(error) = store.rewrite_queue_jar_path(&previous.jar_path, &installed.jar_path)
    {
        return Err(fail(
            error,
            PublishPhase::Row,
            previous_backup,
            effective_path.clone(),
            true,
        ));
    }
    if pending.repository.signing_key != fingerprint {
        match store.confirm_signing_key_if_expected(
            &pending.repository.index_url,
            &pending.repository.signing_key,
            fingerprint,
        ) {
            Ok(()) => {}
            Err(error @ (Error::FingerprintChanged { .. } | Error::RepositoryNotFound { .. })) => {
                return Err(fail(
                    error,
                    PublishPhase::Row,
                    previous_backup,
                    effective_path.clone(),
                    true,
                ));
            }
            Err(error) => {
                return Err(Box::new(PublishFailure {
                    error,
                    phase: PublishPhase::Row,
                    leave_intent: true,
                    previous_backup,
                    marker_path,
                    artifact_path: effective_path,
                    artifact_published: true,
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

/// A failed [`publish_artifact`]; `renamed` is set only when the rename moved
/// the staged bytes onto the target.
struct ArtifactFailure {
    error: Error,
    renamed: bool,
}

fn publish_artifact(
    staging_path: &Path,
    target: &Path,
) -> std::result::Result<(), ArtifactFailure> {
    sync_file(staging_path).map_err(|error| ArtifactFailure {
        error: io_error(&error),
        renamed: false,
    })?;
    fs::rename(staging_path, target).map_err(|error| ArtifactFailure {
        error: io_error(&error),
        renamed: false,
    })?;
    sync_parent_dir(target).map_err(|error| ArtifactFailure {
        error: io_error(&error),
        renamed: true,
    })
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
            if !is_blocking_entry(intended_path) {
                restore_backup(backup, intended_path)?;
            }
        } else if same_path(&previous.jar_path, intended_path) {
            store.remove_installed(package)?;
            remove_artifact_file(intended_path)?;
        } else {
            store.insert_installed(previous)?;
            remove_artifact_file(intended_path)?;
        }
    } else {
        store.remove_installed(package)?;
        remove_artifact_file(intended_path)?;
    }
    Ok(())
}

/// Whether `path` is a non-file entry a rename could never have published over.
/// Recovery leaves it in place rather than failing every later store open.
fn is_blocking_entry(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|metadata| !metadata.is_file())
}

/// Unlinks only a regular file, so rollback never removes a directory left at the destination.
fn remove_artifact_file(path: &Path) -> Result<()> {
    match fs::metadata(path) {
        Ok(metadata) if metadata.is_file() => remove_path(path),
        Ok(_) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(io_error(&error)),
    }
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
    pin_change_approved: bool,
}

fn publish_marker_path(final_path: &Path) -> PathBuf {
    marker_path_next_to(final_path, ".publish")
}

/// Builds a fresh generation path next to `final_path` for a same-path
/// replacement, so the previously committed artifact is never overwritten
/// before the replacement commits.
fn generation_path(final_path: &Path) -> PathBuf {
    let mut name = final_path
        .file_stem()
        .map_or_else(std::ffi::OsString::new, |stem| stem.to_owned());
    name.push("-");
    name.push(unique_id());
    name.push(".jar");
    final_path.with_file_name(name)
}

/// Builds the marker path next to `path` from its file name alone, so a
/// relative jar path is not repeated under its own parent directory.
fn marker_path_next_to(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path
        .file_name()
        .map_or_else(std::ffi::OsString::new, |name| name.to_owned());
    name.push(suffix);
    path.with_file_name(name)
}

fn write_publish_marker(marker_path: &Path, intent: &PublishIntent) -> Result<()> {
    let empty = InstalledExtension {
        package: String::new(),
        version_code: 0,
        version_name: String::new(),
        jar_path: String::new(),
        signer_fingerprint: String::new(),
        extension_lib: String::new(),
        origin_index_url: None,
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
        intent.intended.origin_index_url.as_deref().unwrap_or(""),
        previous.origin_index_url.as_deref().unwrap_or(""),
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
        "package={}\nversion_code={}\nversion_name={}\njar_path={}\nsigner_fingerprint={}\nextension_lib={}\norigin_index_url={}\nbackup_path={}\nprevious_present={}\nprevious_version_code={}\nprevious_version_name={}\nprevious_jar_path={}\nprevious_signer_fingerprint={}\nprevious_extension_lib={}\nprevious_origin_index_url={}\nrepository_index_url={}\nrepository_signing_key={}\npin_change_approved={}\n",
        intent.intended.package,
        intent.intended.version_code,
        intent.intended.version_name,
        intent.intended.jar_path,
        intent.intended.signer_fingerprint,
        intent.intended.extension_lib,
        intent.intended.origin_index_url.as_deref().unwrap_or(""),
        backup_text,
        intent.previous.is_some(),
        previous.version_code,
        previous.version_name,
        previous.jar_path,
        previous.signer_fingerprint,
        previous.extension_lib,
        previous.origin_index_url.as_deref().unwrap_or(""),
        intent.index_url,
        intent.expected_pin,
        intent.pin_change_approved,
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
        origin_index_url: match value("origin_index_url") {
            Some("") | None => None,
            Some(origin) => Some(origin.to_owned()),
        },
    };
    let previous = if value("previous_present") == Some("true") {
        Some(InstalledExtension {
            package: intended.package.clone(),
            version_code: value("previous_version_code")?.parse().ok()?,
            version_name: value("previous_version_name")?.to_owned(),
            jar_path: value("previous_jar_path")?.to_owned(),
            signer_fingerprint: value("previous_signer_fingerprint")?.to_owned(),
            extension_lib: value("previous_extension_lib")?.to_owned(),
            origin_index_url: match value("previous_origin_index_url") {
                Some("") | None => None,
                Some(origin) => Some(origin.to_owned()),
            },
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
        // No approval record on an older marker: never confirm a pin from it.
        pin_change_approved: value("pin_change_approved") == Some("true"),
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
        // The intended row is durable, so publication committed before the
        // marker could be discarded; a surviving marker never rolls it back.
        let _ = confirm_intent_pin(store, intent)?;
        return Ok(());
    }
    // A marker owns only the transition it recorded: the intended row, or the
    // previous row it would roll back to. Any other current row means a newer
    // installation superseded this marker, so discard it without touching state.
    if current.as_ref() != intent.previous.as_ref() {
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
    let Some(repository) = store.find_repository(&intent.index_url)? else {
        return Ok(false);
    };
    if intent.expected_pin == intent.intended.signer_fingerprint {
        return Ok(repository.signing_key == intent.expected_pin);
    }
    if repository.signing_key == intent.intended.signer_fingerprint {
        return Ok(true);
    }
    if repository.signing_key != intent.expected_pin {
        return Ok(false);
    }
    // Only a recorded approved pin change may complete here; the committed
    // row is kept either way and never rolled back by this result.
    if !intent.pin_change_approved {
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

/// Removes the installed extension matching `expected`, its artifacts, and its row.
///
/// The installed row is re-read and must still match `expected` in version
/// code and JAR path, so a replacement that committed since `expected` was
/// captured is refused instead of deleted. The recheck, the rename of every
/// artifact aside to a unique backup name, and the row deletion run under
/// one immediate transaction, the publication lock, so a replacement cannot
/// commit between the check and the delete. Artifacts are unlinked only
/// after that transaction commits; a failure before or during the commit
/// renames them back, so a failed database write never leaves the row
/// pointing at a missing artifact. A leftover removal marker is reconciled
/// by the next recovery.
///
/// # Errors
///
/// Returns [`Error::NotFound`] when no row remains, [`Error::InstallIo`]
/// when the installed extension changed, artifact collection fails, or a
/// rename fails, and [`Error::Database`] for a failed query.
pub fn remove(
    data_dir: &Path,
    database: &Path,
    expected: &InstalledExtension,
) -> Result<InstalledExtension> {
    remove_inner(data_dir, database, expected, &|| {})
}

fn remove_inner(
    data_dir: &Path,
    database: &Path,
    expected: &InstalledExtension,
    before_artifacts: &dyn Fn(),
) -> Result<InstalledExtension> {
    let store = Store::open(database)?;
    store.begin_immediate()?;
    if let Err(error) = store.begin_savepoint() {
        store.finish_immediate(false)?;
        return Err(error);
    }
    match remove_locked(&store, data_dir, expected, before_artifacts) {
        Ok(locked) => match store.finish_immediate(true) {
            Ok(()) => {
                // The row delete is committed; cleanup failures here must not
                // report a failed removal. A leftover marker is reconciled by
                // the next recovery, and a leftover backup is swept by age.
                if let Some(marker) = &locked.marker_path {
                    let _ = remove_path(marker);
                }
                for backup in &locked.backups {
                    discard_path(backup);
                }
                Ok(locked.removed)
            }
            Err(commit_error) => {
                // The commit failed, so the row delete is not durable.
                // Restore the renamed artifacts inside the transaction, as
                // a failed removal does, then roll back instead of retrying
                // the commit that just failed: the delete is already undone
                // at the savepoint, so rolling back keeps the installed
                // row. If the restore fails, the rollback leaves the marker
                // and backups in place for the next recovery. The rollback
                // is best-effort: its failure must not mask the commit or
                // restore error, and the store drop rolls back on close.
                let failure = RemovalFailure {
                    error: commit_error,
                    marker_path: locked.marker_path,
                    pairs: locked.pairs,
                };
                let _ = restore_failed_removal(&store, &failure);
                let _ = store.finish_immediate(false);
                Err(failure.error)
            }
        },
        Err(failure) => {
            // The write lock stays held until the filesystem rollback is
            // done: rolling back to the savepoint undoes the failed row
            // delete, the renames are put back inside the same transaction,
            // and only then does the commit release the lock. If the
            // rollback fails, the whole transaction rolls back instead and
            // the marker and backups stay in place for recovery.
            match restore_failed_removal(&store, &failure) {
                Ok(()) => store.finish_immediate(true)?,
                Err(error) => {
                    store.finish_immediate(false)?;
                    return Err(error);
                }
            }
            Err(failure.error)
        }
    }
}

struct LockedRemoval {
    removed: InstalledExtension,
    marker_path: Option<PathBuf>,
    backups: Vec<PathBuf>,
    pairs: Vec<(PathBuf, PathBuf)>,
}

struct RemovalFailure {
    error: Error,
    marker_path: Option<PathBuf>,
    pairs: Vec<(PathBuf, PathBuf)>,
}

/// Renames artifacts back to their original paths after a failed removal.
///
/// Runs inside the removal transaction: rolling back to the savepoint undoes
/// the failed row delete, then each renamed backup is moved back, so no
/// nested transaction or lock acquisition happens on this path.
fn restore_failed_removal(store: &Store, failure: &RemovalFailure) -> Result<()> {
    // A failed COMMIT may have ended the transaction and dropped the
    // savepoint; skip its rollback and only restore the renames.
    if store.in_transaction() {
        store.rollback_to_savepoint()?;
    }
    // The current artifact is pairs[0]: restore it first, so a failing stale
    // restore cannot leave the surviving row pointing at a missing JAR.
    for (original, backup) in &failure.pairs {
        rename_backup_back(backup, original)?;
    }
    if let Some(marker) = &failure.marker_path {
        remove_path(marker)?;
    }
    for (_, backup) in &failure.pairs {
        discard_path(backup);
    }
    Ok(())
}

/// Moves a renamed-aside artifact back, unless the original path is present
/// again (the rename never happened, or a replacement superseded it).
fn rename_backup_back(backup: &Path, original: &Path) -> Result<()> {
    if backup.exists() && !original.exists() {
        fs::rename(backup, original).map_err(|error| io_error(&error))?;
        sync_parent_dir(original).map_err(|error| io_error(&error))?;
    }
    Ok(())
}

/// Rechecks, renames artifacts aside, and deletes the row inside the
/// caller's immediate transaction. Uses bare statements only, so no nested
/// transaction or lock acquisition happens on this path.
fn remove_locked(
    store: &Store,
    data_dir: &Path,
    expected: &InstalledExtension,
    before_artifacts: &dyn Fn(),
) -> std::result::Result<LockedRemoval, Box<RemovalFailure>> {
    let fail = |error: Error,
                marker_path: Option<PathBuf>,
                pairs: Vec<(PathBuf, PathBuf)>|
     -> Box<RemovalFailure> {
        Box::new(RemovalFailure {
            error,
            marker_path,
            pairs,
        })
    };
    let current = store
        .find_installed(&expected.package)
        .map_err(|error| fail(error, None, Vec::new()))?
        .ok_or_else(|| {
            fail(
                Error::NotFound {
                    package: expected.package.clone(),
                },
                None,
                Vec::new(),
            )
        })?;
    if current.version_code != expected.version_code || current.jar_path != expected.jar_path {
        return Err(fail(
            Error::InstallIo {
                detail: "installed extension changed during confirmation".to_owned(),
            },
            None,
            Vec::new(),
        ));
    }
    before_artifacts();
    let targets = collect_package_artifacts(data_dir, &current)
        .map_err(|error| fail(error, None, Vec::new()))?;
    if targets.is_empty() {
        store
            .remove_installed(&current.package)
            .map_err(|error| fail(error, None, Vec::new()))?;
        return Ok(LockedRemoval {
            removed: current,
            marker_path: None,
            backups: Vec::new(),
            pairs: Vec::new(),
        });
    }
    let pairs: Vec<(PathBuf, PathBuf)> = targets
        .iter()
        .map(|target| {
            (
                target.clone(),
                target.with_extension(format!("jar.backup-{}", unique_id())),
            )
        })
        .collect();
    let marker_path = removal_marker_path(&pairs[0].0);
    let intent = RemovalIntent {
        expected: current.clone(),
        pairs: pairs.clone(),
    };
    write_removal_marker(&marker_path, &intent)
        .map_err(|error| fail(error, Some(marker_path.clone()), pairs.clone()))?;
    // Stale artifacts move aside first and the current artifact (pairs[0])
    // last, so a failing stale rename leaves the file the row points at
    // untouched.
    for index in (0..pairs.len()).rev() {
        let renamed = {
            let (original, backup) = &pairs[index];
            fs::rename(original, backup)
                .map_err(|error| io_error(&error))
                .and_then(|()| sync_parent_dir(backup).map_err(|error| io_error(&error)))
        };
        if let Err(error) = renamed {
            return Err(fail(error, Some(marker_path), pairs));
        }
    }
    store
        .remove_installed(&current.package)
        .map_err(|error| fail(error, Some(marker_path.clone()), pairs.clone()))?;
    Ok(LockedRemoval {
        removed: current,
        backups: pairs.iter().map(|(_, backup)| backup.clone()).collect(),
        marker_path: Some(marker_path),
        pairs,
    })
}

struct RemovalIntent {
    expected: InstalledExtension,
    pairs: Vec<(PathBuf, PathBuf)>,
}

fn removal_marker_path(artifact: &Path) -> PathBuf {
    marker_path_next_to(artifact, ".remove")
}

fn write_removal_marker(marker_path: &Path, intent: &RemovalIntent) -> Result<()> {
    let pair_text: Vec<(String, String)> = intent
        .pairs
        .iter()
        .map(|(original, backup)| {
            (
                original.to_string_lossy().into_owned(),
                backup.to_string_lossy().into_owned(),
            )
        })
        .collect();
    let mut values: Vec<&str> = vec![
        &intent.expected.package,
        &intent.expected.version_name,
        &intent.expected.jar_path,
        &intent.expected.signer_fingerprint,
        &intent.expected.extension_lib,
        intent.expected.origin_index_url.as_deref().unwrap_or(""),
    ];
    for (original, backup) in &pair_text {
        values.push(original);
        values.push(backup);
    }
    if values.iter().any(|value| value.contains(['\n', '\r'])) {
        return Err(Error::InstallIo {
            detail: "removal marker value contains a newline".to_owned(),
        });
    }
    let mut lines = format!(
        "package={}\nversion_code={}\nversion_name={}\njar_path={}\nsigner_fingerprint={}\nextension_lib={}\norigin_index_url={}\nartifact_count={}\n",
        intent.expected.package,
        intent.expected.version_code,
        intent.expected.version_name,
        intent.expected.jar_path,
        intent.expected.signer_fingerprint,
        intent.expected.extension_lib,
        intent.expected.origin_index_url.as_deref().unwrap_or(""),
        intent.pairs.len(),
    );
    for (index, (original, backup)) in pair_text.iter().enumerate() {
        lines.push_str(&format!(
            "artifact_{index}_original={original}\nartifact_{index}_backup={backup}\n"
        ));
    }
    if let Some(parent) = marker_path.parent() {
        create_dir(parent)?;
    }
    fs::write(marker_path, lines).map_err(|error| io_error(&error))?;
    sync_file(marker_path).map_err(|error| io_error(&error))?;
    sync_parent_dir(marker_path).map_err(|error| io_error(&error))
}

fn read_removal_marker(marker_path: &Path) -> Option<RemovalIntent> {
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
    let count: usize = value("artifact_count")?.parse().ok()?;
    let mut pairs = Vec::with_capacity(count);
    for index in 0..count {
        let original = value(&format!("artifact_{index}_original"))?;
        let backup = value(&format!("artifact_{index}_backup"))?;
        pairs.push((PathBuf::from(original), PathBuf::from(backup)));
    }
    Some(RemovalIntent {
        expected: InstalledExtension {
            package: value("package")?.to_owned(),
            version_code: value("version_code")?.parse().ok()?,
            version_name: value("version_name")?.to_owned(),
            jar_path: value("jar_path")?.to_owned(),
            signer_fingerprint: value("signer_fingerprint")?.to_owned(),
            extension_lib: value("extension_lib")?.to_owned(),
            origin_index_url: match value("origin_index_url") {
                Some("") | None => None,
                Some(origin) => Some(origin.to_owned()),
            },
        },
        pairs,
    })
}

fn removal_markers(extensions_dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(extensions_dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .is_some_and(|name| name.to_string_lossy().ends_with(".remove"))
        })
        .collect()
}

/// Reconciles each removal marker and returns the marker and backup files to
/// discard after the surrounding transaction commits. Discarding inside the
/// transaction would destroy the evidence recovery needs if the commit
/// itself fails.
fn reconcile_removal_markers_locked(
    markers: &[PathBuf],
    store: &Store,
) -> Result<Vec<(PathBuf, Option<PathBuf>)>> {
    let mut discards = Vec::new();
    for marker_path in markers {
        let Some(intent) = read_removal_marker(marker_path) else {
            discards.push((marker_path.clone(), None));
            continue;
        };
        reconcile_removal_intent(store, &intent)?;
        discards.push((marker_path.clone(), None));
        for (_, backup) in &intent.pairs {
            discards.push((marker_path.clone(), Some(backup.clone())));
        }
    }
    Ok(discards)
}

fn reconcile_removal_intent(store: &Store, intent: &RemovalIntent) -> Result<()> {
    let current = store.find_installed(&intent.expected.package)?;
    if current.as_ref() != Some(&intent.expected) {
        // The row is gone (the removal committed) or a different row now
        // owns the package (a newer installation superseded this marker):
        // either way the backups are finished by the discard step, and no
        // artifact is restored over a replacement.
        return Ok(());
    }
    // The removal never committed, so the row still claims these artifacts:
    // put every renamed backup back at its original path, the current
    // artifact (pairs[0]) first, so a failing stale restore cannot leave
    // the row pointing at a missing JAR.
    for (original, backup) in &intent.pairs {
        rename_backup_back(backup, original)?;
    }
    Ok(())
}

/// Collects every stored artifact of one package under the data directory.
///
/// The current artifact named by `installed` and every
/// `{artifact}-{version}.jar` file of the same package, resolved inside the
/// data directory. Inspection failures propagate instead of being ignored,
/// and any target that is not a regular file is refused, so callers can
/// validate the whole set before mutating anything. An artifact that is
/// already gone (`NotFound`) is simply not collected.
fn collect_package_artifacts(
    data_dir: &Path,
    installed: &InstalledExtension,
) -> Result<Vec<PathBuf>> {
    let root = fs::canonicalize(data_dir).map_err(|error| io_error(&error))?;
    let mut targets: Vec<PathBuf> = Vec::new();
    if !installed.jar_path.is_empty() {
        let candidate = Path::new(&installed.jar_path);
        let candidate = if candidate.is_absolute() {
            candidate.to_path_buf()
        } else {
            root.join(candidate)
        };
        match fs::canonicalize(&candidate) {
            Ok(resolved) => {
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
                require_regular_file(&resolved, installed)?;
                targets.push(resolved);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(io_error(&error)),
        }
    }
    let prefix = format!("{}-", artifact_name(&installed.package));
    let extensions_dir = root.join("extensions");
    match fs::read_dir(&extensions_dir) {
        Ok(entries) => {
            for entry in entries {
                let entry = entry.map_err(|error| io_error(&error))?;
                let name = entry.file_name().to_string_lossy().into_owned();
                if !name.starts_with(&prefix) || !name.ends_with(".jar") {
                    continue;
                }
                match fs::canonicalize(entry.path()) {
                    Ok(resolved) if resolved.starts_with(&root) => {
                        if !targets.contains(&resolved) {
                            require_regular_file(&resolved, installed)?;
                            targets.push(resolved);
                        }
                    }
                    // An entry resolving outside the data directory is not
                    // this package's stored artifact to touch.
                    Ok(_) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => return Err(io_error(&error)),
                }
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(io_error(&error)),
    }
    Ok(targets)
}

fn require_regular_file(path: &Path, installed: &InstalledExtension) -> Result<()> {
    let metadata = fs::metadata(path).map_err(|error| io_error(&error))?;
    if !metadata.is_file() {
        return Err(Error::InstallIo {
            detail: format!(
                "artifact {} for {} is not a regular file",
                path.display(),
                installed.package
            ),
        });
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
            origin_index_url: None,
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
        let alias = dir.path().join("alias");
        std::os::unix::fs::symlink(dir.path(), &alias).expect("create alias");
        assert!(
            alias.starts_with(dir.path()),
            "symlink fixture escapes the temp directory"
        );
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
            pin_change_approved: false,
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
            pin_change_approved: false,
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
        // The committed artifact is missing and no backup can restore it.
        let dir = tempfile::tempdir().expect("temporary directory");
        let extensions = dir.path().join("extensions");
        fs::create_dir_all(&extensions).expect("create extensions directory");
        let database = dir.path().join("zxcp.sqlite3");
        let final_path = extensions.join("alpha.jar");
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
            intended,
            backup_path: None,
            previous: Some(previous),
            index_url: repository(FINGERPRINT).index_url,
            expected_pin: FINGERPRINT.to_owned(),
            pin_change_approved: false,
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
        assert!(!marker.exists(), "publish marker survived recovery");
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
    fn an_artifact_phase_rollback_without_a_backup_removes_the_new_jar() {
        let dir = tempfile::tempdir().expect("temporary directory");
        let extensions = dir.path().join("extensions");
        fs::create_dir_all(&extensions).expect("create extensions directory");
        let final_path = extensions.join("alpha-106001.jar");
        // The artifact was already renamed into place when the sync failed.
        fs::write(&final_path, b"new artifact").expect("write renamed artifact");
        let pending = manual_update(dir.path(), &final_path);
        let failure = PublishFailure {
            error: Error::InstallIo {
                detail: "sync failed".to_owned(),
            },
            phase: PublishPhase::Artifact,
            leave_intent: false,
            previous_backup: None,
            marker_path: publish_marker_path(&final_path),
            artifact_path: final_path.clone(),
            artifact_published: true,
        };
        let database = dir.path().join("zxcp.sqlite3");
        let store = Store::open(&database).expect("open database");
        store.begin_immediate().expect("begin publish transaction");
        store.begin_savepoint().expect("begin publish savepoint");
        store
            .insert_installed(&row("1.6.1", FINGERPRINT, &final_path))
            .expect("insert new row inside the savepoint");

        rollback_failed_publish(&store, &failure, &pending).expect("roll back the publish");
        store.finish_immediate(true).expect("commit the rollback");

        assert!(
            !final_path.exists(),
            "the new JAR must not stay published after a failed fresh install"
        );
        assert!(
            store
                .find_installed("dev.example.alpha")
                .expect("read installed row")
                .is_none(),
            "the new row must be absent after the rollback"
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
            pin_change_approved: false,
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

    #[test]
    fn a_stale_marker_does_not_roll_back_a_newer_committed_installation() {
        let dir = tempfile::tempdir().expect("temporary directory");
        let extensions = dir.path().join("extensions");
        fs::create_dir_all(&extensions).expect("create extensions directory");
        let database = dir.path().join("zxcp.sqlite3");
        let final_path = extensions.join("alpha.jar");
        fs::write(&final_path, b"v3 artifact").expect("write current artifact");
        let mut previous = row("1.6.1", FINGERPRINT, &final_path);
        previous.version_code = 106_000;
        let mut intended = row("1.6.2", FINGERPRINT, &final_path);
        intended.version_code = 106_001;
        let mut current = row("1.6.3", FINGERPRINT, &final_path);
        current.version_code = 106_002;
        {
            let mut store = Store::open(&database).expect("open database");
            store
                .add_repository_with_extensions(&repository(FINGERPRINT), &[], &[])
                .expect("store repository");
            store
                .insert_installed(&current)
                .expect("insert current row");
        }
        let backup = extensions.join("alpha.jar.backup-3333");
        fs::write(&backup, b"v1 artifact").expect("write stale backup artifact");
        let marker = write_intent(
            &final_path,
            &intended,
            Some(&backup),
            &previous,
            FINGERPRINT,
        );
        let store = Store::open(&database).expect("open database");

        recover(dir.path(), &store).expect("reconcile publish marker");

        assert_eq!(
            store.find_installed("dev.example.alpha").expect("find row"),
            Some(current),
            "stale v2 marker rolled the v3 installation back to v1"
        );
        assert_eq!(
            fs::read(&final_path).expect("read current artifact"),
            b"v3 artifact",
            "stale v2 marker overwrote the v3 artifact with v1 bytes"
        );
        assert!(!marker.exists(), "stale marker survived recovery");
        assert!(!backup.exists(), "stale marker backup survived recovery");
    }

    #[test]
    fn marker_paths_stay_next_to_absolute_jars() {
        let jar = Path::new("/data/extensions/alpha.jar");

        assert_eq!(
            publish_marker_path(jar),
            Path::new("/data/extensions/alpha.jar.publish")
        );
        assert_eq!(
            removal_marker_path(jar),
            Path::new("/data/extensions/alpha.jar.remove")
        );
        assert_eq!(
            publish_marker_path(Path::new("alpha.jar")),
            Path::new("alpha.jar.publish")
        );
    }

    #[test]
    fn a_relative_publish_marker_lands_next_to_the_jar_and_reconciles() {
        // A tempdir under the test's working directory makes the data
        // directory relative without changing the process directory.
        let dir = tempfile::tempdir_in(".").expect("temporary directory");
        let data_dir = PathBuf::from(
            dir.path()
                .file_name()
                .expect("temporary directory name")
                .to_owned(),
        );
        let extensions = data_dir.join("extensions");
        fs::create_dir_all(&extensions).expect("create extensions directory");
        let final_path = extensions.join("alpha.jar");
        fs::write(&final_path, b"new artifact").expect("write published artifact");
        let backup = extensions.join("alpha.jar.backup-4242");
        fs::write(&backup, b"old artifact").expect("write backup artifact");
        let previous = row("1.6.1", FINGERPRINT, &final_path);
        let intended = row("1.6.2", FINGERPRINT, &final_path);
        let database = dir.path().join("zxcp.sqlite3");
        {
            let mut store = Store::open(&database).expect("open database");
            store
                .add_repository_with_extensions(&repository(FINGERPRINT), &[], &[])
                .expect("store repository");
            store
                .insert_installed(&previous)
                .expect("insert previous row");
        }
        let marker = publish_marker_path(&final_path);
        let intent = PublishIntent {
            intended,
            backup_path: Some(backup.clone()),
            previous: Some(previous.clone()),
            index_url: repository(FINGERPRINT).index_url,
            expected_pin: FINGERPRINT.to_owned(),
            pin_change_approved: false,
        };
        write_publish_marker(&marker, &intent).expect("write publish marker");

        assert_eq!(marker, extensions.join("alpha.jar.publish"));
        assert!(
            extensions.join("alpha.jar.publish").is_file(),
            "marker is not next to the relative JAR"
        );
        let doubled = extensions.join(format!("{}.publish", final_path.display()));
        assert!(!doubled.exists(), "marker landed under the doubled path");
        assert_eq!(
            removal_marker_path(&final_path),
            extensions.join("alpha.jar.remove")
        );

        let store = Store::open(&database).expect("open database");
        recover(&data_dir, &store).expect("reconcile publish marker");

        assert_eq!(
            store.find_installed("dev.example.alpha").expect("find row"),
            Some(previous)
        );
        assert_eq!(
            fs::read(&final_path).expect("read recovered artifact"),
            b"old artifact",
            "recovery did not roll back from the marker next to the JAR"
        );
        assert!(!marker.exists(), "publish marker survived recovery");
        assert!(!backup.exists(), "publish backup survived recovery");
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
            pin_change_approved: false,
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
    fn a_listing_open_after_a_same_path_crash_sees_the_previous_bytes() {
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

        // A listing command opens the store directly; no prepare runs first.
        let store = Store::open(&database).expect("open database for listing");
        let listed = store
            .find_installed("dev.example.alpha")
            .expect("find row")
            .expect("row survives");

        assert_eq!(listed, previous);
        assert_eq!(
            fs::read(&listed.jar_path).expect("read listed artifact"),
            b"old artifact",
            "listing saw the uncommitted generation at the old row path"
        );
        assert!(!marker.exists(), "publish marker survived the listing open");
    }

    #[test]
    fn a_same_path_replacement_publishes_to_a_generation_path() {
        let dir = tempfile::tempdir().expect("temporary directory");
        let final_path = dir.path().join("extensions/alpha.jar");
        let (database, previous) = seeded_previous(dir.path(), &final_path);
        let mut pending = manual_update(dir.path(), &final_path);
        pending.extension.version_code = 106_002;
        pending.extension.version_name = "1.6.2".to_owned();

        let outcome = finish(&database, pending, FINGERPRINT).expect("publish replacement");

        assert_ne!(
            outcome.jar_path,
            final_path.to_string_lossy().into_owned(),
            "replacement was recorded at the previously committed path"
        );
        assert_eq!(
            fs::read(&outcome.jar_path).expect("read published artifact"),
            b"new artifact"
        );
        let stored = Store::open(&database)
            .expect("reopen database")
            .find_installed("dev.example.alpha")
            .expect("find row")
            .expect("row exists");
        assert_eq!(stored.jar_path, outcome.jar_path);
        assert_eq!(stored.version_code, 106_002);
        assert_ne!(stored, previous);
        assert!(
            !final_path.exists(),
            "previous artifact survived the committed replacement"
        );
        assert!(
            !publish_marker_path(&final_path).exists(),
            "publish marker survived the committed replacement"
        );
    }

    #[test]
    fn a_stale_repair_cleanup_does_not_delete_a_reinstalled_jar() {
        // The stale cleanup must not unlink a JAR reinstalled in between.
        let dir = tempfile::tempdir().expect("temporary directory");
        let final_path = dir.path().join("extensions/alpha.jar");
        let (database, _previous) = seeded_previous(dir.path(), &final_path);
        let pending = manual_update(dir.path(), &final_path);
        fs::remove_file(&final_path).expect("delete canonical JAR before repair");

        let hook_database = database.clone();
        let hook_final = final_path.clone();
        let reinstalled = row("1.6.2", FINGERPRINT, &final_path);
        let hook_reinstalled = reinstalled.clone();
        let hook = move || {
            let store = Store::open(&hook_database).expect("open database in cleanup hook");
            store
                .remove_installed(&hook_reinstalled.package)
                .expect("remove generation row");
            fs::write(&hook_final, b"reinstalled artifact").expect("write reinstalled JAR");
            store
                .insert_installed(&hook_reinstalled)
                .expect("record reinstalled row");
        };

        let outcome = publish(
            &database,
            &pending,
            FINGERPRINT,
            None,
            &|| {},
            &|| {},
            &hook,
        )
        .expect("publish repair");

        assert_ne!(
            outcome.jar_path,
            final_path.to_string_lossy().into_owned(),
            "repair did not publish to a generation path"
        );
        assert_eq!(
            fs::read(&outcome.jar_path).expect("read generation artifact"),
            b"new artifact",
            "repair generation artifact missing after publish"
        );
        assert_eq!(
            fs::read(&final_path).expect("read reinstalled artifact"),
            b"reinstalled artifact",
            "stale repair cleanup deleted the reinstalled JAR"
        );
        let store = Store::open(&database).expect("reopen database");
        assert_eq!(
            store.find_installed("dev.example.alpha").expect("find row"),
            Some(reinstalled),
            "stale repair cleanup removed the reinstall's row reference"
        );
    }

    #[test]
    fn previous_artifact_survives_when_the_installed_read_fails() {
        let dir = tempfile::tempdir().expect("temporary directory");
        let extensions = dir.path().join("extensions");
        fs::create_dir_all(&extensions).expect("create extensions directory");
        let previous_path = extensions.join("alpha-1.jar");
        fs::write(&previous_path, b"old artifact").expect("write previous artifact");
        let database = dir.path().join("zxcp.sqlite3");
        let previous = row("1.6.1", FINGERPRINT, &previous_path);
        {
            let store = Store::open(&database).expect("open database");
            store
                .insert_installed(&previous)
                .expect("insert previous row");
        }
        // Break only the listing; reconcile needs only package and jar_path.
        let raw = rusqlite::Connection::open(&database).expect("open raw database");
        raw.execute(
            "ALTER TABLE installed_extensions DROP COLUMN signer_fingerprint",
            [],
        )
        .expect("break the installed listing");
        drop(raw);

        delete_previous_artifact(&database, &previous, "/tmp/alpha-2.jar");

        assert!(
            previous_path.exists(),
            "previous artifact was deleted after a failed installed read"
        );
    }

    #[test]
    fn opening_the_store_after_a_generation_crash_discards_the_uncommitted_generation() {
        let dir = tempfile::tempdir().expect("temporary directory");
        let final_path = dir.path().join("extensions/alpha.jar");
        let (database, previous) = seeded_previous(dir.path(), &final_path);
        let generation_path = dir.path().join("extensions/alpha-generation.jar");
        fs::write(&generation_path, b"new artifact").expect("write uncommitted generation");
        let mut intended = row("1.6.2", FINGERPRINT, &generation_path);
        intended.version_code = 106_002;
        let marker = write_intent(&final_path, &intended, None, &previous, FINGERPRINT);

        let store = Store::open(&database).expect("open database for listing");
        let listed = store
            .find_installed("dev.example.alpha")
            .expect("find row")
            .expect("row survives");

        assert_eq!(listed, previous);
        assert_eq!(
            fs::read(&listed.jar_path).expect("read listed artifact"),
            b"old artifact",
            "listing saw bytes other than the previously committed generation"
        );
        assert!(
            !generation_path.exists(),
            "uncommitted generation survived the listing open"
        );
        assert!(!marker.exists(), "publish marker survived the listing open");
    }

    #[cfg(unix)]
    #[test]
    fn recovery_reconciles_a_pending_marker_before_sweeping_its_aged_backup() {
        let dir = tempfile::tempdir().expect("temporary directory");
        let final_path = dir.path().join("extensions/alpha.jar");
        let (database, previous) = seeded_previous(dir.path(), &final_path);
        let pending = manual_update(dir.path(), &final_path);
        let backup = final_path.with_extension("jar.backup-6464");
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
        let orphan = dir.path().join("extensions/orphan.jar.backup-777");
        fs::write(&orphan, b"orphaned artifact").expect("write orphaned aged backup");
        for aged_path in [&backup, &orphan] {
            let aged = std::process::Command::new("touch")
                .arg("-t")
                .arg("202001010000.00")
                .arg(aged_path)
                .status()
                .expect("run touch");
            assert!(aged.success(), "touch failed to age the backup");
        }

        let restarted = prepare(dir.path(), &database, "dev.example.alpha").expect("restart");

        assert!(matches!(restarted, Preparation::AlreadyInstalled(row) if row == previous));
        assert_eq!(
            fs::read(&final_path).expect("read recovered bytes"),
            b"old artifact",
            "aged backup was swept before the pending marker reconciled"
        );
        assert!(!marker.exists(), "publish marker survived recovery");
        assert!(!backup.exists(), "backup survived recovery");
        assert!(
            !orphan.exists(),
            "aged backup with no marker survived recovery"
        );
        assert_eq!(
            Store::open(&database)
                .expect("reopen database")
                .find_installed("dev.example.alpha")
                .expect("find row"),
            Some(previous)
        );
    }

    #[test]
    fn an_interrupted_approved_install_after_the_row_write_confirms_the_pin_on_recovery() {
        let dir = tempfile::tempdir().expect("temporary directory");
        let final_path = dir.path().join("extensions/alpha.jar");
        let (database, previous) = seeded_previous(dir.path(), &final_path);
        let pending = manual_update(dir.path(), &final_path);
        let backup = final_path.with_extension("jar.backup-4343");
        fs::copy(&final_path, &backup).expect("copy previous artifact to backup");
        let intended = row("1.6.2", OTHER_FINGERPRINT, &final_path);
        // Record the intended row before the marker exists: opening the
        // store replays publish markers, so a later open must already see
        // the durable intended row, as after a real commit; the marker records approval.
        Store::open(&database)
            .expect("reopen database")
            .insert_installed(&intended)
            .expect("insert intended row");
        let intent = PublishIntent {
            intended: intended.clone(),
            backup_path: Some(backup.clone()),
            previous: Some(previous),
            index_url: repository(FINGERPRINT).index_url,
            expected_pin: FINGERPRINT.to_owned(),
            pin_change_approved: true,
        };
        let marker = publish_marker_path(&final_path);
        write_publish_marker(&marker, &intent).expect("write publish marker");
        fs::rename(&pending.staging_path, &final_path).expect("publish new bytes");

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
    fn recovery_does_not_confirm_the_pin_for_an_unapproved_marker() {
        let dir = tempfile::tempdir().expect("temporary directory");
        let final_path = dir.path().join("extensions/alpha.jar");
        let (database, previous) = seeded_previous(dir.path(), &final_path);
        let pending = manual_update(dir.path(), &final_path);
        let backup = final_path.with_extension("jar.backup-4343");
        fs::copy(&final_path, &backup).expect("copy previous artifact to backup");
        let intended = row("1.6.2", OTHER_FINGERPRINT, &final_path);
        // Record the intended row before the marker exists: opening the store
        // replays markers; this marker carries no approval record.
        Store::open(&database)
            .expect("reopen database")
            .insert_installed(&intended)
            .expect("insert intended row");
        let marker = write_intent(
            &final_path,
            &intended,
            Some(&backup),
            &previous,
            FINGERPRINT,
        );
        fs::rename(&pending.staging_path, &final_path).expect("publish new bytes");

        let restarted = prepare(dir.path(), &database, "dev.example.alpha").expect("restart");

        assert!(matches!(restarted, Preparation::AlreadyInstalled(row) if row == intended));
        assert_eq!(
            fs::read(&final_path).expect("read published bytes"),
            b"new artifact",
            "committed bytes were rolled back by recovery"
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
            FINGERPRINT,
            "an unapproved marker confirmed the pin during recovery"
        );
    }

    // Seeds a pinned publish intent whose artifact bytes are already published.
    // A committed seed also durably records the intended row, as the publish
    // transaction does; a pending seed leaves the previous row current.
    fn seeded_pinned_intent(
        committed: bool,
    ) -> (
        tempfile::TempDir,
        PathBuf,
        PathBuf,
        PathBuf,
        PathBuf,
        InstalledExtension,
        InstalledExtension,
    ) {
        let dir = tempfile::tempdir().expect("temporary directory");
        let final_path = dir.path().join("extensions/alpha.jar");
        let (database, previous) = seeded_previous(dir.path(), &final_path);
        let pending = manual_update(dir.path(), &final_path);
        let backup = final_path.with_extension("jar.backup-6161");
        fs::copy(&final_path, &backup).expect("copy previous artifact to backup");
        let intended = row("1.6.2", FINGERPRINT, &final_path);
        // Before the marker: Store::open replays publish markers.
        if committed {
            Store::open(&database)
                .expect("reopen database")
                .insert_installed(&intended)
                .expect("insert intended row");
        }
        let marker = write_intent(
            &final_path,
            &intended,
            Some(&backup),
            &previous,
            FINGERPRINT,
        );
        fs::rename(&pending.staging_path, &final_path).expect("publish new bytes");
        (
            dir, database, final_path, marker, backup, previous, intended,
        )
    }

    #[test]
    fn recovery_rolls_back_a_pending_pinned_intent_after_the_repository_is_repinned() {
        let (dir, database, final_path, marker, backup, previous, _intended) =
            seeded_pinned_intent(false);
        let index_url = repository(FINGERPRINT).index_url;
        // Raw connection: opening the store would replay the marker first.
        let rotation = rusqlite::Connection::open(&database).expect("open rotation connection");
        rotation
            .execute(
                "UPDATE repos SET signing_key = ?1 WHERE index_url = ?2 AND signing_key = ?3",
                rusqlite::params![CHANGED_FINGERPRINT, index_url, FINGERPRINT],
            )
            .expect("re-pin repository");
        drop(rotation);
        assert!(marker.exists(), "publish marker did not survive the re-pin");

        let store = Store::open(&database).expect("open database");
        recover(dir.path(), &store).expect("reconcile publish marker");

        assert_eq!(
            store.find_installed("dev.example.alpha").expect("find row"),
            Some(previous),
            "re-pinned intent was kept instead of the previous row"
        );
        assert_eq!(
            fs::read(&final_path).expect("read recovered bytes"),
            b"old artifact",
            "new bytes stayed published after a re-pin"
        );
        assert!(!marker.exists(), "publish marker survived recovery");
        assert!(!backup.exists(), "backup survived recovery");
    }

    #[test]
    fn recovery_rolls_back_a_pending_pinned_intent_after_the_repository_is_removed() {
        let (dir, database, final_path, marker, backup, previous, _intended) =
            seeded_pinned_intent(false);
        let index_url = repository(FINGERPRINT).index_url;
        let rotation = rusqlite::Connection::open(&database).expect("open rotation connection");
        rotation
            .execute_batch("PRAGMA foreign_keys = ON;")
            .expect("enable foreign keys");
        rotation
            .execute(
                "DELETE FROM repos WHERE index_url = ?1",
                rusqlite::params![index_url],
            )
            .expect("remove repository");
        drop(rotation);
        assert!(
            marker.exists(),
            "publish marker did not survive the removal"
        );

        let store = Store::open(&database).expect("open database");
        recover(dir.path(), &store).expect("reconcile publish marker");

        assert_eq!(
            store.find_installed("dev.example.alpha").expect("find row"),
            Some(previous),
            "intent from a removed repository was kept instead of the previous row"
        );
        assert_eq!(
            fs::read(&final_path).expect("read recovered bytes"),
            b"old artifact",
            "new bytes stayed published after removal"
        );
        assert!(!marker.exists(), "publish marker survived recovery");
        assert!(!backup.exists(), "backup survived recovery");
    }

    #[test]
    fn recovery_keeps_a_committed_pinned_intent_when_the_pin_is_unchanged() {
        let (dir, database, final_path, marker, backup, _previous, intended) =
            seeded_pinned_intent(true);

        let store = Store::open(&database).expect("open database");
        recover(dir.path(), &store).expect("reconcile publish marker");

        assert_eq!(
            store.find_installed("dev.example.alpha").expect("find row"),
            Some(intended)
        );
        assert_eq!(
            fs::read(&final_path).expect("read published bytes"),
            b"new artifact"
        );
        assert!(!marker.exists(), "publish marker survived recovery");
        assert!(!backup.exists(), "backup survived recovery");
    }

    #[test]
    fn recovery_keeps_a_committed_install_after_the_repository_is_repinned() {
        let (dir, database, final_path, marker, backup, _previous, intended) =
            seeded_pinned_intent(true);
        let index_url = repository(FINGERPRINT).index_url;
        // Rotate on a raw connection: opening the store would replay the
        // surviving marker before the rotation.
        let rotation = rusqlite::Connection::open(&database).expect("open rotation connection");
        rotation
            .execute(
                "UPDATE repos SET signing_key = ?1 WHERE index_url = ?2 AND signing_key = ?3",
                rusqlite::params![CHANGED_FINGERPRINT, index_url, FINGERPRINT],
            )
            .expect("re-pin repository");
        drop(rotation);
        assert!(marker.exists(), "publish marker did not survive the re-pin");

        let store = Store::open(&database).expect("open database");
        recover(dir.path(), &store).expect("reconcile publish marker");

        assert_eq!(
            store.find_installed("dev.example.alpha").expect("find row"),
            Some(intended.clone()),
            "committed install was rolled back after a re-pin"
        );
        assert_eq!(
            fs::read(&final_path).expect("read published bytes"),
            b"new artifact",
            "committed bytes were replaced after a re-pin"
        );
        assert!(!marker.exists(), "publish marker survived recovery");
        assert!(!backup.exists(), "backup survived recovery");

        recover(dir.path(), &store).expect("repeat recovery");
        assert_eq!(
            store.find_installed("dev.example.alpha").expect("find row"),
            Some(intended),
            "repeated recovery removed the committed install"
        );
        assert_eq!(
            fs::read(&final_path).expect("read published bytes"),
            b"new artifact",
            "repeated recovery replaced the committed bytes"
        );
    }

    #[test]
    fn recovery_keeps_a_committed_install_after_the_repository_is_removed() {
        let (dir, database, final_path, marker, backup, _previous, intended) =
            seeded_pinned_intent(true);
        let index_url = repository(FINGERPRINT).index_url;
        let rotation = rusqlite::Connection::open(&database).expect("open rotation connection");
        rotation
            .execute_batch("PRAGMA foreign_keys = ON;")
            .expect("enable foreign keys");
        rotation
            .execute(
                "DELETE FROM repos WHERE index_url = ?1",
                rusqlite::params![index_url],
            )
            .expect("remove repository");
        drop(rotation);
        assert!(
            marker.exists(),
            "publish marker did not survive the removal"
        );

        let store = Store::open(&database).expect("open database");
        recover(dir.path(), &store).expect("reconcile publish marker");

        assert_eq!(
            store.find_installed("dev.example.alpha").expect("find row"),
            Some(intended.clone()),
            "committed install was rolled back after repository removal"
        );
        assert_eq!(
            fs::read(&final_path).expect("read published bytes"),
            b"new artifact",
            "committed bytes were replaced after repository removal"
        );
        assert!(!marker.exists(), "publish marker survived recovery");
        assert!(!backup.exists(), "backup survived recovery");

        recover(dir.path(), &store).expect("repeat recovery");
        assert_eq!(
            store.find_installed("dev.example.alpha").expect("find row"),
            Some(intended),
            "repeated recovery removed the committed install"
        );
        assert_eq!(
            fs::read(&final_path).expect("read published bytes"),
            b"new artifact",
            "repeated recovery replaced the committed bytes"
        );
    }

    #[test]
    fn recovery_keeps_a_committed_fresh_install_after_the_repository_is_repinned() {
        let dir = tempfile::tempdir().expect("temporary directory");
        let extensions = dir.path().join("extensions");
        fs::create_dir_all(&extensions).expect("create extensions directory");
        let database = dir.path().join("zxcp.sqlite3");
        let final_path = extensions.join("alpha.jar");
        fs::write(&final_path, b"new artifact").expect("write published artifact");
        let intended = row("1.6.2", FINGERPRINT, &final_path);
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
            backup_path: None,
            previous: None,
            index_url: repository(FINGERPRINT).index_url,
            expected_pin: FINGERPRINT.to_owned(),
            pin_change_approved: false,
        };
        let marker = publish_marker_path(&final_path);
        write_publish_marker(&marker, &intent).expect("write publish marker");
        let index_url = repository(FINGERPRINT).index_url;
        let rotation = rusqlite::Connection::open(&database).expect("open rotation connection");
        rotation
            .execute(
                "UPDATE repos SET signing_key = ?1 WHERE index_url = ?2 AND signing_key = ?3",
                rusqlite::params![CHANGED_FINGERPRINT, index_url, FINGERPRINT],
            )
            .expect("re-pin repository");
        drop(rotation);
        assert!(marker.exists(), "publish marker did not survive the re-pin");

        let store = Store::open(&database).expect("open database");
        recover(dir.path(), &store).expect("reconcile publish marker");

        assert_eq!(
            store.find_installed("dev.example.alpha").expect("find row"),
            Some(intended),
            "committed fresh install was rolled back after a re-pin"
        );
        assert_eq!(
            fs::read(&final_path).expect("read published bytes"),
            b"new artifact",
            "committed fresh bytes were removed after a re-pin"
        );
        assert!(!marker.exists(), "publish marker survived recovery");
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
    fn an_update_keeps_a_claimed_job_whose_rewrite_would_collide() {
        let dir = tempfile::tempdir().expect("temporary directory");
        let extensions = dir.path().join("extensions");
        fs::create_dir_all(&extensions).expect("create extensions directory");
        let previous_path = extensions.join("alpha-1.jar");
        fs::write(&previous_path, b"old artifact").expect("write previous artifact");
        let new_path = extensions.join("alpha-2.jar");
        let database = dir.path().join("zxcp.sqlite3");
        let mut previous = row("1.6.1", FINGERPRINT, &previous_path);
        previous.version_code = 106_000;
        let (claimed_id, queued_id) = {
            let mut store = Store::open(&database).expect("open database");
            store
                .add_repository_with_extensions(&repository(FINGERPRINT), &[], &[])
                .expect("store repository");
            store
                .insert_installed(&previous)
                .expect("insert previous row");
            let claimed_id = store
                .insert_job_with_source(
                    "https://series.test/a/1",
                    "https://series.test/a",
                    "Alpha Source",
                    Some("101"),
                    Some(&previous_path.to_string_lossy()),
                )
                .expect("queue claimed job");
            store
                .insert_job_with_source(
                    "https://series.test/a/1",
                    "https://series.test/a",
                    "Alpha Source",
                    Some("101"),
                    Some(&new_path.to_string_lossy()),
                )
                .expect("queue the job occupying the new identity");
            let queued_id = store
                .insert_job_with_source(
                    "https://series.test/a/2",
                    "https://series.test/a",
                    "Alpha Source",
                    Some("101"),
                    Some(&previous_path.to_string_lossy()),
                )
                .expect("queue unclaimed job");
            (claimed_id, queued_id)
        };
        let token = {
            let store = Store::open(&database).expect("open database");
            store
                .mark_job_downloading(claimed_id, "/tmp/staging-claimed")
                .expect("claim job")
        };
        let pending = manual_update(dir.path(), &new_path);

        finish(&database, pending, FINGERPRINT).expect("publish update");

        let store = Store::open(&database).expect("reopen database");
        let claimed = store
            .find_job(claimed_id)
            .expect("read claimed job")
            .expect("claimed job survives publication");
        assert_eq!(claimed.state, "downloading");
        assert_eq!(
            claimed.jar_path.as_deref(),
            Some(previous_path.to_string_lossy().as_ref())
        );
        store
            .refresh_job_claim(claimed_id, &token)
            .expect("claim stays intact for its owner");
        store
            .finish_job_claimed(claimed_id, &token, "/tmp/staging-claimed", 1, 1)
            .expect("owner finishes the claimed job");
        let queued = store
            .find_job(queued_id)
            .expect("read queued job")
            .expect("queued job survives publication");
        assert_eq!(
            queued.jar_path.as_deref(),
            Some(new_path.to_string_lossy().as_ref()),
            "queued job without a collision still points at the new artifact"
        );
    }

    #[test]
    fn an_update_rewrites_live_jobs_and_deletes_only_unclaimed_duplicates() {
        let dir = tempfile::tempdir().expect("temporary directory");
        let extensions = dir.path().join("extensions");
        fs::create_dir_all(&extensions).expect("create extensions directory");
        let previous_path = extensions.join("alpha-1.jar");
        fs::write(&previous_path, b"old artifact").expect("write previous artifact");
        let new_path = extensions.join("alpha-2.jar");
        let database = dir.path().join("zxcp.sqlite3");
        let mut previous = row("1.6.1", FINGERPRINT, &previous_path);
        previous.version_code = 106_000;
        let (
            queued_duplicate,
            queued_survivor,
            downloading_job,
            downloading_token,
            error_job,
            error_duplicate,
            error_survivor,
        ) = {
            let mut store = Store::open(&database).expect("open database");
            store
                .add_repository_with_extensions(&repository(FINGERPRINT), &[], &[])
                .expect("store repository");
            store
                .insert_installed(&previous)
                .expect("insert previous row");
            let queue = |store: &Store, chapter: &str, jar_path: &Path| {
                store.insert_job_with_source(
                    chapter,
                    "https://series.test/a",
                    "Alpha Source",
                    Some("101"),
                    Some(&jar_path.to_string_lossy()),
                )
            };
            let queued_duplicate = queue(&store, "https://series.test/a/1", &previous_path)
                .expect("queue duplicate job");
            let queued_survivor = queue(&store, "https://series.test/a/1", &new_path)
                .expect("queue job occupying the new identity");
            let downloading_job = queue(&store, "https://series.test/a/2", &previous_path)
                .expect("queue downloading job");
            let error_job =
                queue(&store, "https://series.test/a/3", &previous_path).expect("queue error job");
            let error_duplicate = queue(&store, "https://series.test/a/4", &previous_path)
                .expect("queue duplicate error job");
            let error_survivor =
                queue(&store, "https://series.test/a/4", &new_path).expect("queue error survivor");
            let downloading_token = store
                .mark_job_downloading(downloading_job, "/tmp/staging-downloading")
                .expect("claim downloading job");
            let error_token = store
                .mark_job_downloading(error_job, "/tmp/staging-error")
                .expect("claim error job");
            store
                .fail_job_claimed(error_job, &error_token, "/tmp/staging-error", 0, 0, "boom")
                .expect("fail error job");
            let duplicate_token = store
                .mark_job_downloading(error_duplicate, "/tmp/staging-error-duplicate")
                .expect("claim duplicate error job");
            store
                .fail_job_claimed(
                    error_duplicate,
                    &duplicate_token,
                    "/tmp/staging-error-duplicate",
                    0,
                    0,
                    "boom",
                )
                .expect("fail duplicate error job");
            (
                queued_duplicate,
                queued_survivor,
                downloading_job,
                downloading_token,
                error_job,
                error_duplicate,
                error_survivor,
            )
        };
        let pending = manual_update(dir.path(), &new_path);

        finish(&database, pending, FINGERPRINT).expect("publish update");

        assert!(
            !previous_path.exists(),
            "previous jar was not removed by the update"
        );
        let store = Store::open(&database).expect("reopen database");
        assert!(
            store
                .find_job(queued_duplicate)
                .expect("read queued duplicate")
                .is_none(),
            "queued duplicate on the new identity was kept"
        );
        let survivor = store
            .find_job(queued_survivor)
            .expect("read queued survivor")
            .expect("queued survivor survives publication");
        assert_eq!(survivor.state, "queued");
        assert_eq!(
            survivor.jar_path.as_deref(),
            Some(new_path.to_string_lossy().as_ref())
        );
        store
            .mark_job_downloading(queued_survivor, "/tmp/staging-queued-survivor")
            .expect("surviving queued job stays runnable");
        let downloading = store
            .find_job(downloading_job)
            .expect("read downloading job")
            .expect("downloading job survives publication");
        assert_eq!(downloading.state, "downloading");
        assert_eq!(
            downloading.jar_path.as_deref(),
            Some(new_path.to_string_lossy().as_ref()),
            "downloading job without a collision points at the new artifact"
        );
        store
            .refresh_job_claim(downloading_job, &downloading_token)
            .expect("downloading claim stays intact for its owner");
        store
            .finish_job_claimed(
                downloading_job,
                &downloading_token,
                "/tmp/staging-downloading",
                1,
                1,
            )
            .expect("owner finishes the downloading job after publication");
        let error = store
            .find_job(error_job)
            .expect("read error job")
            .expect("error job survives publication");
        assert_eq!(error.state, "error");
        assert_eq!(
            error.jar_path.as_deref(),
            Some(new_path.to_string_lossy().as_ref()),
            "error job without a collision points at the new artifact"
        );
        store
            .mark_job_downloading(error_job, "/tmp/staging-error-retry")
            .expect("rewritten error job stays reclaimable");
        assert!(
            store
                .find_job(error_duplicate)
                .expect("read duplicate error job")
                .is_none(),
            "error duplicate on the new identity was kept"
        );
        let survivor = store
            .find_job(error_survivor)
            .expect("read error survivor")
            .expect("error survivor survives publication");
        assert_eq!(survivor.state, "queued");
        assert_eq!(
            survivor.jar_path.as_deref(),
            Some(new_path.to_string_lossy().as_ref())
        );
        store
            .mark_job_downloading(error_survivor, "/tmp/staging-error-survivor")
            .expect("surviving job for the error duplicate stays runnable");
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
        let database = dir.path().join("zxcp.sqlite3");
        Store::open(&database)
            .expect("open database")
            .insert_installed(&installed)
            .expect("store installed row");

        remove(dir.path(), &database, &installed).expect("remove artifacts");

        assert!(!current.exists(), "current artifact survived removal");
        assert!(!stale.exists(), "stale version survived removal");
        assert!(unrelated.exists(), "unrelated artifact was removed");
    }

    #[test]
    fn a_failed_publish_holds_the_lock_until_its_rollback_finishes() {
        let dir = tempfile::tempdir().expect("temporary directory");
        let final_path = dir.path().join("extensions/alpha.jar");
        let (database, previous) = seeded_previous(dir.path(), &final_path);
        let staging_dir = dir.path().join("extensions/staging");
        fs::create_dir_all(&staging_dir).expect("create staging directory");
        let pending_for = |version_code: i64, version_name: &str, bytes: &[u8]| {
            let staging_path = staging_dir.join(format!("update-{version_code}.jar"));
            fs::write(&staging_path, bytes).expect("write staged artifact");
            PendingInstall {
                extension: ExtensionRecord {
                    package: "dev.example.alpha".to_owned(),
                    name: "Alpha Comics".to_owned(),
                    version_code,
                    version_name: version_name.to_owned(),
                    extension_lib: "1.6".to_owned(),
                    jar_url: None,
                },
                repository: repository(FINGERPRINT),
                staging_path,
                final_path: final_path.clone(),
            }
        };
        let pending_v2 = pending_for(106_002, "1.6.2", b"v2 artifact");
        let pending_v3 = pending_for(106_003, "1.6.3", b"v3 artifact");

        // The probe runs inside the failing publisher, at the point where its
        // rollback is about to start. It hands control to this thread, which
        // tries to commit a v3 publish in that window, then releases it.
        let (at_rollback, at_rollback_rx) = std::sync::mpsc::channel::<()>();
        let (resume, resume_rx) = std::sync::mpsc::channel::<()>();
        let probe = move || {
            let _ = at_rollback.send(());
            let _ = resume_rx.recv();
        };
        let publisher_database = database.clone();
        let publisher = std::thread::spawn(move || {
            publish(
                &publisher_database,
                &pending_v2,
                "",
                None,
                &probe,
                &|| {},
                &|| {},
            )
        });

        at_rollback_rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("publisher reached its rollback");
        let racing = rusqlite::Connection::open(&database).expect("open racing connection");
        racing
            .busy_timeout(std::time::Duration::ZERO)
            .expect("set racing busy timeout");
        let committed_in_window = racing.execute_batch("BEGIN IMMEDIATE;").is_ok();
        if committed_in_window {
            fs::write(&final_path, b"v3 artifact").expect("write racing artifact");
            racing
                .execute(
                    "INSERT OR REPLACE INTO installed_extensions
                        (package, version_code, version_name, jar_path, signer_fingerprint, extension_lib)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    rusqlite::params![
                        previous.package,
                        106_003_i64,
                        "1.6.3",
                        final_path.to_string_lossy().into_owned(),
                        FINGERPRINT,
                        "1.6",
                    ],
                )
                .expect("commit racing row");
            racing
                .execute_batch("COMMIT;")
                .expect("finish racing publish");
        }
        resume.send(()).expect("release the publisher rollback");

        let publish_result = publisher.join().expect("publisher thread finishes");
        assert!(publish_result.is_err(), "v2 publish unexpectedly succeeded");
        let store = Store::open(&database).expect("reopen database");
        assert_eq!(
            store.find_installed("dev.example.alpha").expect("find row"),
            Some(previous.clone()),
            "rollback did not restore the previous row"
        );
        assert_eq!(
            fs::read(&final_path).expect("read restored artifact"),
            b"old artifact",
            "rollback did not restore the previous artifact"
        );
        assert!(
            !committed_in_window,
            "a v3 publish committed while the v2 rollback was pending: \
             the write lock was released before filesystem rollback"
        );

        let outcome =
            finish(&database, pending_v3, FINGERPRINT).expect("publish v3 after the rollback");
        let mut expected_v3 = row("1.6.3", FINGERPRINT, Path::new(&outcome.jar_path));
        expected_v3.version_code = 106_003;
        expected_v3.origin_index_url = Some("http://127.0.0.1:1/index.pb".to_owned());
        assert_eq!(
            store.find_installed("dev.example.alpha").expect("find row"),
            Some(expected_v3),
            "v3 publish after the rollback was not recorded"
        );
        assert_eq!(
            fs::read(&outcome.jar_path).expect("read v3 artifact"),
            b"v3 artifact",
            "v3 publish after the rollback did not keep its artifact"
        );
    }

    #[test]
    fn the_expected_version_recheck_runs_under_the_publish_lock() {
        let dir = tempfile::tempdir().expect("temporary directory");
        let name = artifact_name("dev.example.alpha");
        let extensions = dir.path().join("extensions");
        let v1_path = extensions.join(format!("{name}-106001.jar"));
        let (database, previous) = seeded_previous(dir.path(), &v1_path);
        let v2_path = extensions.join(format!("{name}-106002.jar"));
        let v3_path = extensions.join(format!("{name}-106003.jar"));
        let staging_dir = extensions.join("staging");
        fs::create_dir_all(&staging_dir).expect("create staging directory");
        let pending_for =
            |version_code: i64, version_name: &str, bytes: &[u8], final_path: &Path| {
                let staging_path = staging_dir.join(format!("update-{version_code}.jar"));
                fs::write(&staging_path, bytes).expect("write staged artifact");
                PendingInstall {
                    extension: ExtensionRecord {
                        package: "dev.example.alpha".to_owned(),
                        name: "Alpha Comics".to_owned(),
                        version_code,
                        version_name: version_name.to_owned(),
                        extension_lib: "1.6".to_owned(),
                        jar_url: None,
                    },
                    repository: repository(FINGERPRINT),
                    staging_path,
                    final_path: final_path.to_path_buf(),
                }
            };
        let pending_v2 = pending_for(106_002, "1.6.2", b"v2 artifact", &v2_path);
        let pending_v3 = pending_for(106_003, "1.6.3", b"v3 artifact", &v3_path);

        // The probe runs inside the publisher, after the write lock and
        // savepoint are held and before the expected-version recheck. It
        // hands control to this thread, which tries to commit a v3 publish
        // in that window, then releases it.
        let (at_recheck, at_recheck_rx) = std::sync::mpsc::channel::<()>();
        let (resume, resume_rx) = std::sync::mpsc::channel::<()>();
        let probe = move || {
            let _ = at_recheck.send(());
            let _ = resume_rx.recv();
        };
        let publisher_database = database.clone();
        let publisher_expected = previous.clone();
        let publisher = std::thread::spawn(move || {
            publish(
                &publisher_database,
                &pending_v2,
                FINGERPRINT,
                Some(&publisher_expected),
                &|| {},
                &probe,
                &|| {},
            )
        });

        at_recheck_rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("publisher reached its recheck");
        let racing = rusqlite::Connection::open(&database).expect("open racing connection");
        racing
            .busy_timeout(std::time::Duration::ZERO)
            .expect("set racing busy timeout");
        let committed_in_window = racing.execute_batch("BEGIN IMMEDIATE;").is_ok();
        if committed_in_window {
            fs::write(&v3_path, b"v3 artifact").expect("write racing artifact");
            racing
                .execute(
                    "INSERT OR REPLACE INTO installed_extensions
                        (package, version_code, version_name, jar_path, signer_fingerprint, extension_lib)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    rusqlite::params![
                        previous.package,
                        106_003_i64,
                        "1.6.3",
                        v3_path.to_string_lossy().into_owned(),
                        FINGERPRINT,
                        "1.6",
                    ],
                )
                .expect("commit racing row");
            racing
                .execute_batch("COMMIT;")
                .expect("finish racing publish");
        }
        resume.send(()).expect("release the publisher");

        let outcome = publisher
            .join()
            .expect("publisher thread finishes")
            .expect("publish over the unchanged v1 row succeeds");
        assert_eq!(outcome.version_code, 106_002);
        assert!(
            !committed_in_window,
            "a v3 publish committed while the v2 recheck was pending: \
             the recheck ran without the publish lock"
        );
        let store = Store::open(&database).expect("reopen database");
        let mut expected_v2 = row("1.6.2", FINGERPRINT, &v2_path);
        expected_v2.version_code = 106_002;
        expected_v2.origin_index_url = Some("http://127.0.0.1:1/index.pb".to_owned());
        assert_eq!(
            store.find_installed("dev.example.alpha").expect("find row"),
            Some(expected_v2)
        );
        assert_eq!(
            fs::read(&v2_path).expect("read v2 artifact"),
            b"v2 artifact"
        );
        assert!(!v1_path.exists(), "previous artifact survived the publish");

        finish(&database, pending_v3, FINGERPRINT).expect("publish v3 after the recheck");
        let mut expected_v3 = row("1.6.3", FINGERPRINT, &v3_path);
        expected_v3.version_code = 106_003;
        expected_v3.origin_index_url = Some("http://127.0.0.1:1/index.pb".to_owned());
        assert_eq!(
            store.find_installed("dev.example.alpha").expect("find row"),
            Some(expected_v3)
        );
        assert_eq!(
            fs::read(&v3_path).expect("read v3 artifact"),
            b"v3 artifact"
        );
    }

    #[test]
    fn removal_holds_the_lock_so_a_racing_publish_cannot_commit() {
        let dir = tempfile::tempdir().expect("temporary directory");
        let name = artifact_name("dev.example.alpha");
        let extensions = dir.path().join("extensions");
        let v1_path = extensions.join(format!("{name}-106001.jar"));
        let (database, previous) = seeded_previous(dir.path(), &v1_path);
        let v2_path = extensions.join(format!("{name}-106002.jar"));

        // The probe runs inside the remover, after its identity recheck and
        // before artifact deletion. It hands control to this thread, which
        // tries to commit a v2 publish in that window, then releases it.
        let (at_artifacts, at_artifacts_rx) = std::sync::mpsc::channel::<()>();
        let (resume, resume_rx) = std::sync::mpsc::channel::<()>();
        let probe = move || {
            let _ = at_artifacts.send(());
            let _ = resume_rx.recv();
        };
        let remover_database = database.clone();
        let remover_dir = dir.path().to_path_buf();
        let remover_expected = previous.clone();
        let remover = std::thread::spawn(move || {
            remove_inner(&remover_dir, &remover_database, &remover_expected, &probe)
        });

        at_artifacts_rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("remover reached artifact deletion");
        let racing = rusqlite::Connection::open(&database).expect("open racing connection");
        racing
            .busy_timeout(std::time::Duration::ZERO)
            .expect("set racing busy timeout");
        let committed_in_window = racing.execute_batch("BEGIN IMMEDIATE;").is_ok();
        if committed_in_window {
            fs::write(&v2_path, b"v2 artifact").expect("write racing artifact");
            racing
                .execute(
                    "INSERT OR REPLACE INTO installed_extensions
                        (package, version_code, version_name, jar_path, signer_fingerprint, extension_lib)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    rusqlite::params![
                        previous.package,
                        106_002_i64,
                        "1.6.2",
                        v2_path.to_string_lossy().into_owned(),
                        FINGERPRINT,
                        "1.6",
                    ],
                )
                .expect("commit racing row");
            racing
                .execute_batch("COMMIT;")
                .expect("finish racing publish");
        }
        resume.send(()).expect("release the remover");

        let removed = remover
            .join()
            .expect("remover thread finishes")
            .expect("removal of the checked version succeeds");
        assert_eq!(removed, previous, "removal returned the wrong row");
        assert!(!v1_path.exists(), "checked artifact survived removal");
        assert!(
            !committed_in_window,
            "a v2 publish committed while removal was pending: \
             removal held no publication lock across check and deletion"
        );

        // The racing publish now runs for real, after the removal, and survives.
        let staging_dir = extensions.join("staging");
        fs::create_dir_all(&staging_dir).expect("create staging directory");
        let staging_path = staging_dir.join("update-106002.jar");
        fs::write(&staging_path, b"v2 artifact").expect("write staged artifact");
        let pending_v2 = PendingInstall {
            extension: ExtensionRecord {
                package: "dev.example.alpha".to_owned(),
                name: "Alpha Comics".to_owned(),
                version_code: 106_002,
                version_name: "1.6.2".to_owned(),
                extension_lib: "1.6".to_owned(),
                jar_url: None,
            },
            repository: repository(FINGERPRINT),
            staging_path,
            final_path: v2_path.clone(),
        };
        finish(&database, pending_v2, FINGERPRINT).expect("publish v2 after the removal");
        let store = Store::open(&database).expect("reopen database");
        let mut expected_v2 = row("1.6.2", FINGERPRINT, &v2_path);
        expected_v2.version_code = 106_002;
        expected_v2.origin_index_url = Some("http://127.0.0.1:1/index.pb".to_owned());
        assert_eq!(
            store.find_installed("dev.example.alpha").expect("find row"),
            Some(expected_v2),
            "v2 publish after the removal was not recorded"
        );
        assert_eq!(
            fs::read(&v2_path).expect("read v2 artifact"),
            b"v2 artifact",
            "v2 publish after the removal did not keep its artifact"
        );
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
        let database = dir.path().join("zxcp.sqlite3");
        Store::open(&database)
            .expect("open database")
            .insert_installed(&installed)
            .expect("store installed row");

        let result = remove(dir.path(), &database, &installed);

        assert!(result.is_err(), "deletion unexpectedly succeeded");
        assert!(current.exists(), "artifact vanished despite the failure");
        assert!(
            Store::open(&database)
                .expect("reopen database")
                .find_installed(&installed.package)
                .expect("find row")
                .is_some(),
            "installed row vanished despite the failure"
        );
    }

    #[test]
    fn a_failed_row_delete_restores_the_renamed_artifacts() {
        let dir = tempfile::tempdir().expect("temporary directory");
        let name = artifact_name("dev.example.alpha");
        let extensions = dir.path().join("extensions");
        let v1_path = extensions.join(format!("{name}-106001.jar"));
        let (database, previous) = seeded_previous(dir.path(), &v1_path);
        let connection = rusqlite::Connection::open(&database).expect("open database");
        connection
            .execute_batch(
                "CREATE TRIGGER fail_remove_delete BEFORE DELETE ON installed_extensions \
                 BEGIN SELECT RAISE(ABORT, 'delete blocked'); END;",
            )
            .expect("install delete trigger");

        let result = remove_inner(dir.path(), &database, &previous, &|| {});

        assert!(result.is_err(), "removal unexpectedly succeeded");
        let store = Store::open(&database).expect("reopen database");
        assert_eq!(
            store.find_installed("dev.example.alpha").expect("find row"),
            Some(previous),
            "failed removal did not keep the installed row"
        );
        assert_eq!(
            fs::read(&v1_path).expect("read restored artifact"),
            b"old artifact",
            "failed row delete left the row pointing at a missing artifact"
        );
        let leftovers: Vec<_> = fs::read_dir(&extensions)
            .expect("read extensions")
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.ends_with(".remove"))
            .collect();
        assert!(
            leftovers.is_empty(),
            "removal marker survived: {leftovers:?}"
        );
    }

    #[test]
    fn a_removal_commit_failure_restores_the_renamed_artifacts() {
        let dir = tempfile::tempdir().expect("temporary directory");
        let name = artifact_name("dev.example.alpha");
        let extensions = dir.path().join("extensions");
        let v1_path = extensions.join(format!("{name}-106001.jar"));
        let (database, previous) = seeded_previous(dir.path(), &v1_path);
        let stale_path = extensions.join(format!("{name}-106000.jar"));
        fs::write(&stale_path, b"stale artifact").expect("write stale artifact");

        // A reader holding a snapshot blocks the remover's COMMIT past its
        // busy timeout, so the removal transaction cannot commit.
        let (snapshot_tx, snapshot_rx) = std::sync::mpsc::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let reader_database = database.clone();
        let reader = std::thread::spawn(move || {
            let connection =
                rusqlite::Connection::open(&reader_database).expect("open reader database");
            connection
                .execute_batch("BEGIN;")
                .expect("begin reader snapshot");
            let count: i64 = connection
                .query_row("SELECT COUNT(*) FROM installed_extensions", [], |row| {
                    row.get(0)
                })
                .expect("read in reader snapshot");
            assert_eq!(count, 1, "reader snapshot saw the wrong row count");
            snapshot_tx.send(()).expect("signal reader snapshot");
            let _ = release_rx.recv();
            let _ = connection.execute_batch("ROLLBACK;");
        });
        snapshot_rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("reader acquired its snapshot");

        let result = remove_inner(dir.path(), &database, &previous, &|| {});

        release_tx.send(()).expect("release reader snapshot");
        reader.join().expect("reader thread finishes");

        assert!(
            matches!(
                &result,
                Err(Error::Database(rusqlite::Error::SqliteFailure(failure, _)))
                    if failure.code == rusqlite::ffi::ErrorCode::DatabaseBusy
            ),
            "removal did not fail with a busy commit while a reader held a snapshot: {result:?}"
        );
        assert_eq!(
            fs::read(&v1_path).expect("read restored current artifact"),
            b"old artifact",
            "commit failure left the row pointing at a missing current artifact"
        );
        assert_eq!(
            fs::read(&stale_path).expect("read restored stale artifact"),
            b"stale artifact",
            "commit failure did not restore the renamed stale artifact"
        );
        let store = Store::open(&database).expect("reopen database");
        assert_eq!(
            store.find_installed("dev.example.alpha").expect("find row"),
            Some(previous.clone()),
            "failed removal did not keep the installed row"
        );
        drop(store);
        let leftovers: Vec<_> = fs::read_dir(&extensions)
            .expect("read extensions")
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.ends_with(".remove") || name.contains(".jar.backup-"))
            .collect();
        assert!(
            leftovers.is_empty(),
            "marker or renamed backup survived the failed removal: {leftovers:?}"
        );

        // The restored installation can be removed by a retry.
        let removed = remove(dir.path(), &database, &previous).expect("retry the removal");
        assert_eq!(removed, previous, "retry returned the wrong row");
        assert!(!v1_path.exists(), "current artifact survived the retry");
        assert!(!stale_path.exists(), "stale artifact survived the retry");
        assert!(
            Store::open(&database)
                .expect("reopen database")
                .find_installed("dev.example.alpha")
                .expect("find row")
                .is_none(),
            "retry did not remove the installed row"
        );
    }

    #[test]
    fn opening_the_store_restores_artifacts_after_a_crash_before_the_removal_commits() {
        // Store open must replay the removal marker, not wait for preparation.
        let dir = tempfile::tempdir().expect("temporary directory");
        let (database, v1_path, backup) = crash_mid_removal(&dir, false);
        let marker = removal_marker_path(&v1_path);

        let store = Store::open(&database).expect("reopen database");

        assert_eq!(
            fs::read(&v1_path).expect("read restored artifact"),
            b"old artifact",
            "store open did not restore the renamed artifact"
        );
        assert!(!backup.exists(), "renamed backup survived the open");
        assert!(!marker.exists(), "removal marker survived the open");
        assert!(
            store
                .find_installed("dev.example.alpha")
                .expect("find row")
                .is_some(),
            "open dropped the installed row"
        );
    }

    #[test]
    fn restoring_after_an_ended_transaction_skips_the_savepoint_rollback() {
        // No savepoint survives an ended transaction; still restore the renames.
        let dir = tempfile::tempdir().expect("temporary directory");
        let name = artifact_name("dev.example.alpha");
        let extensions = dir.path().join("extensions");
        let v1_path = extensions.join(format!("{name}-106001.jar"));
        let (database, previous) = seeded_previous(dir.path(), &v1_path);
        let store = Store::open(&database).expect("open database");
        store.begin_immediate().expect("begin removal transaction");
        store.begin_savepoint().expect("begin removal savepoint");
        let backup = v1_path.with_extension("jar.backup-42");
        fs::rename(&v1_path, &backup).expect("rename artifact aside");
        let marker = removal_marker_path(&v1_path);
        write_removal_marker(
            &marker,
            &RemovalIntent {
                expected: previous.clone(),
                pairs: vec![(v1_path.clone(), backup.clone())],
            },
        )
        .expect("write removal marker");
        store.finish_immediate(false).expect("end transaction");
        let failure = RemovalFailure {
            error: Error::InstallIo {
                detail: "commit failed".to_owned(),
            },
            marker_path: Some(marker.clone()),
            pairs: vec![(v1_path.clone(), backup.clone())],
        };

        restore_failed_removal(&store, &failure)
            .expect("restore artifacts after the transaction ended");

        assert_eq!(
            fs::read(&v1_path).expect("read restored artifact"),
            b"old artifact",
            "ended-transaction restore left the row pointing at a missing artifact"
        );
        assert!(!marker.exists(), "removal marker survived the restore");
    }

    fn crash_mid_removal(
        dir: &tempfile::TempDir,
        row_committed: bool,
    ) -> (PathBuf, PathBuf, PathBuf) {
        let name = artifact_name("dev.example.alpha");
        let extensions = dir.path().join("extensions");
        let v1_path = extensions.join(format!("{name}-106001.jar"));
        let (database, previous) = seeded_previous(dir.path(), &v1_path);
        let backup = v1_path.with_extension("jar.backup-42");
        fs::rename(&v1_path, &backup).expect("rename artifact aside");
        let marker = removal_marker_path(&v1_path);
        write_removal_marker(
            &marker,
            &RemovalIntent {
                expected: previous.clone(),
                pairs: vec![(v1_path.clone(), backup.clone())],
            },
        )
        .expect("write removal marker");
        if row_committed {
            let store = Store::open(&database).expect("open database");
            store
                .remove_installed(&previous.package)
                .expect("commit the row delete");
        }
        (database, v1_path, backup)
    }

    #[test]
    fn recovery_restores_artifacts_after_a_crash_before_the_removal_commits() {
        let dir = tempfile::tempdir().expect("temporary directory");
        let (database, v1_path, backup) = crash_mid_removal(&dir, false);
        let marker = removal_marker_path(&v1_path);
        let store = Store::open(&database).expect("reopen database");

        recover(dir.path(), &store).expect("run recovery");

        assert_eq!(
            fs::read(&v1_path).expect("read restored artifact"),
            b"old artifact",
            "recovery did not restore the renamed artifact"
        );
        assert!(!backup.exists(), "renamed backup survived recovery");
        assert!(!marker.exists(), "removal marker survived recovery");
        assert!(
            store
                .find_installed("dev.example.alpha")
                .expect("find row")
                .is_some(),
            "recovery dropped the installed row"
        );
    }

    #[test]
    fn recovery_finishes_the_unlink_after_a_crash_once_the_removal_committed() {
        let dir = tempfile::tempdir().expect("temporary directory");
        let (database, v1_path, backup) = crash_mid_removal(&dir, true);
        let marker = removal_marker_path(&v1_path);
        let store = Store::open(&database).expect("reopen database");

        recover(dir.path(), &store).expect("run recovery");

        assert!(
            !backup.exists(),
            "committed removal backup was not unlinked"
        );
        assert!(!marker.exists(), "removal marker survived recovery");
        assert!(
            !v1_path.exists(),
            "committed removal artifact was resurrected"
        );
        assert!(
            store
                .find_installed("dev.example.alpha")
                .expect("find row")
                .is_none(),
            "recovery resurrected the removed row"
        );
    }

    #[test]
    fn recovery_restores_the_current_artifact_before_a_failing_stale_one() {
        let dir = tempfile::tempdir().expect("temporary directory");
        let name = artifact_name("dev.example.alpha");
        let extensions = dir.path().join("extensions");
        let v1_path = extensions.join(format!("{name}-106001.jar"));
        let (database, previous) = seeded_previous(dir.path(), &v1_path);
        let backup = v1_path.with_extension("jar.backup-42");
        fs::rename(&v1_path, &backup).expect("rename artifact aside");
        // The stale pair's backup is a real file, but its original sits under
        // a directory that does not exist, so renaming it back always fails;
        // the current artifact must still come back first.
        let stale_path = extensions
            .join("missing")
            .join(format!("{name}-106000.jar"));
        let stale_backup = extensions.join(format!("{name}-106000.jar.backup-42"));
        fs::write(&stale_backup, b"stale artifact").expect("write stale backup");
        let marker = removal_marker_path(&v1_path);
        write_removal_marker(
            &marker,
            &RemovalIntent {
                expected: previous.clone(),
                pairs: vec![
                    (v1_path.clone(), backup.clone()),
                    (stale_path, stale_backup.clone()),
                ],
            },
        )
        .expect("write removal marker");
        let store = Store::open(&database).expect("reopen database");

        let result = recover(dir.path(), &store);

        assert!(result.is_err(), "recovery unexpectedly succeeded");
        assert_eq!(
            fs::read(&v1_path).expect("read restored artifact"),
            b"old artifact",
            "stale restore failure left the row pointing at a missing artifact"
        );
        assert!(!backup.exists(), "renamed backup survived recovery");
        assert!(marker.exists(), "removal marker was dropped before a retry");
        assert!(
            stale_backup.exists(),
            "failed recovery discarded the stale backup"
        );
        assert_eq!(
            store.find_installed("dev.example.alpha").expect("find row"),
            Some(previous),
            "recovery dropped the installed row"
        );
    }

    #[test]
    fn artifact_inspection_failure_propagates_without_touching_files() {
        let dir = tempfile::tempdir().expect("temporary directory");
        // A regular file where the extensions directory belongs makes both the
        // exact-path canonicalization and the directory scan fail.
        let extensions = dir.path().join("extensions");
        fs::write(&extensions, b"not a directory").expect("write extensions file");
        let installed = row("1.6.2", FINGERPRINT, &extensions.join("alpha.jar"));
        let database = dir.path().join("zxcp.sqlite3");
        Store::open(&database)
            .expect("open database")
            .insert_installed(&installed)
            .expect("store installed row");

        let result = remove(dir.path(), &database, &installed);

        assert!(result.is_err(), "inspection failure was silently ignored");
        assert_eq!(
            fs::read(&extensions).expect("read extensions file"),
            b"not a directory",
            "inspection failure mutated state"
        );
    }
}
