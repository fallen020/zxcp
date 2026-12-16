// SPDX-License-Identifier: GPL-3.0-or-later

//! Embedded SQLite migrations and repository metadata storage.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    time::Duration,
};

use rusqlite::{
    Connection, OptionalExtension, Row, TransactionBehavior, functions::FunctionFlags, params,
};
use rusqlite_migration::{M, Migrations};

use crate::{
    browse::{BrowseExtension, unsupported_reason},
    error::{Error, Result},
    index::{common_language, validate_signing_key},
};

const MIGRATIONS_SLICE: &[M<'static>] = &[
    M::up(
        "CREATE TABLE repos (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            name TEXT NOT NULL,
            index_url TEXT NOT NULL UNIQUE,
            badge TEXT NOT NULL DEFAULT '',
            website TEXT NOT NULL DEFAULT '',
            signing_key TEXT NOT NULL
        );",
    ),
    M::up(
        "CREATE TABLE sources (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            repo_id INTEGER NOT NULL REFERENCES repos(id) ON DELETE CASCADE,
            package TEXT NOT NULL,
            source_id INTEGER NOT NULL,
            name TEXT NOT NULL,
            language TEXT NOT NULL,
            base_url TEXT NOT NULL,
            UNIQUE(repo_id, package, source_id)
        );",
    ),
    M::up(
        "CREATE TABLE index_extensions (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            repo_id INTEGER NOT NULL REFERENCES repos(id) ON DELETE CASCADE,
            package TEXT NOT NULL,
            name TEXT NOT NULL,
            version_code INTEGER NOT NULL,
            version_name TEXT NOT NULL,
            extension_lib TEXT NOT NULL,
            jar_url TEXT,
            UNIQUE(repo_id, package)
        );",
    ),
    M::up("CREATE TABLE installed_extensions (package TEXT PRIMARY KEY);"),
    M::up(
        "ALTER TABLE installed_extensions ADD COLUMN version_code INTEGER;
         ALTER TABLE installed_extensions ADD COLUMN version_name TEXT;
         ALTER TABLE installed_extensions ADD COLUMN jar_path TEXT;
         ALTER TABLE installed_extensions ADD COLUMN signer_fingerprint TEXT;",
    ),
    M::up(
        "CREATE TABLE queue (
             id INTEGER PRIMARY KEY AUTOINCREMENT,
             chapter_url TEXT NOT NULL,
             manga_url TEXT NOT NULL,
             source TEXT NOT NULL,
             state TEXT NOT NULL,
             attempts INTEGER NOT NULL DEFAULT 0
         );
         CREATE TABLE downloads (
             job_id INTEGER PRIMARY KEY REFERENCES queue(id) ON DELETE CASCADE,
             staging_path TEXT,
             total_pages INTEGER,
             downloaded_pages INTEGER,
             error TEXT
         );",
    ),
    M::up(
        "ALTER TABLE queue ADD COLUMN source_id TEXT;
         ALTER TABLE queue ADD COLUMN jar_path TEXT;",
    ),
    M::up("ALTER TABLE installed_extensions ADD COLUMN extension_lib TEXT;"),
    M::up(
        "DELETE FROM queue
         WHERE state IN ('queued', 'downloading', 'error')
           AND source_id IS NOT NULL AND jar_path IS NOT NULL
           AND id NOT IN (
               SELECT MIN(id) FROM queue
               WHERE state IN ('queued', 'downloading', 'error')
                 AND source_id IS NOT NULL AND jar_path IS NOT NULL
               GROUP BY chapter_url, source_id, jar_path
           );
         CREATE UNIQUE INDEX queue_unfinished_identity
             ON queue (chapter_url, source_id, jar_path)
             WHERE state IN ('queued', 'downloading', 'error')
               AND source_id IS NOT NULL AND jar_path IS NOT NULL;",
    ),
    M::up(
        "ALTER TABLE queue ADD COLUMN claim_token TEXT;
         ALTER TABLE queue ADD COLUMN claimed_at INTEGER;",
    ),
    M::up(
        "DELETE FROM queue
         WHERE state IN ('queued', 'downloading', 'error')
           AND source_id IS NULL AND jar_path IS NULL
           AND id NOT IN (
               SELECT MIN(id) FROM queue
               WHERE state IN ('queued', 'downloading', 'error')
                 AND source_id IS NULL AND jar_path IS NULL
               GROUP BY chapter_url, source
           );",
    ),
    M::up(
        "ALTER TABLE queue ADD COLUMN finished_at INTEGER;
         CREATE INDEX index_extensions_package ON index_extensions(package);
         CREATE INDEX queue_state_chapter
             ON queue (state, chapter_url, source_id, jar_path);",
    ),
    M::up("ALTER TABLE installed_extensions ADD COLUMN origin_index_url TEXT;"),
];
const MIGRATIONS: Migrations<'static> = Migrations::from_slice(MIGRATIONS_SLICE);
const LOWER_FUNCTION: &str = "zxcp_lower";
const JOB_SELECT: &str = "SELECT q.id, q.chapter_url, q.manga_url, q.source, q.state, q.attempts,
                         d.staging_path, d.total_pages, d.downloaded_pages, d.error,
                         q.source_id, q.jar_path
                  FROM queue q LEFT JOIN downloads d ON d.job_id = q.id";
const UNFINISHED_JOBS: &str = "WHERE q.state IN ('queued', 'downloading', 'error')";

/// A configured repository as stored on disk.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Repository {
    /// Human-readable repository name.
    pub name: String,
    /// The index URL this repository was added from.
    pub index_url: String,
    /// Short badge published with the repository.
    pub badge: String,
    /// Website published with the repository.
    pub website: String,
    /// Fingerprint pinned on first add.
    pub signing_key: String,
}

/// One source belonging to an extension in a repository.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SourceRecord {
    /// Package identifier of the extension providing the source.
    pub package: String,
    /// Source identifier as published in the index.
    pub source_id: i64,
    /// Human-readable source name.
    pub name: String,
    /// Language code for this source.
    pub language: String,
    /// Base URL used by the source.
    pub base_url: String,
}

/// One extension as published by an index and kept for browsing.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExtensionRecord {
    /// Stable package identifier.
    pub package: String,
    /// Human-readable extension name.
    pub name: String,
    /// Monotonic extension version code.
    pub version_code: i64,
    /// Display version string.
    pub version_name: String,
    /// Extension library version string.
    pub extension_lib: String,
    /// Published JAR artifact URL, when the index supplies one.
    pub jar_url: Option<String>,
}

/// Rows one replace transaction deleted for a repository.
///
/// Captured inside the apply transaction, so the rows are exactly the set
/// the transaction replaced, whatever landed between an earlier read and
/// the apply.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ReplacedRows {
    /// Extension rows deleted by the transaction, ordered by package.
    pub extensions: Vec<ExtensionRecord>,
    /// Source rows deleted by the transaction, ordered by package and
    /// source identifier.
    pub sources: Vec<SourceRecord>,
}

/// One extension from an index and the repository that published it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct IndexedExtension {
    /// The extension row as published by the index.
    pub extension: ExtensionRecord,
    /// The repository that published the extension.
    pub repository: Repository,
}

/// One installed extension as recorded on disk.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InstalledExtension {
    /// Stable package identifier.
    pub package: String,
    /// Extension version code at install time.
    pub version_code: i64,
    /// Display version at install time.
    pub version_name: String,
    /// Path of the stored JAR artifact.
    pub jar_path: String,
    /// Signer fingerprint accepted during installation.
    pub signer_fingerprint: String,
    /// Extension library version recorded at install time.
    pub extension_lib: String,
    /// Index URL of the repository this version was published from, when recorded.
    ///
    /// Rows written before the origin was recorded carry `None`.
    pub origin_index_url: Option<String>,
}

/// One Chapter requested for download, with its latest persisted state.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DownloadJob {
    /// Identifier assigned when the job was queued.
    pub id: i64,
    /// URL of the requested Chapter.
    pub chapter_url: String,
    /// URL of the Series that owns the Chapter.
    pub manga_url: String,
    /// Human-readable Source that serves the Chapter.
    pub source: String,
    /// Current queue state: `queued`, `downloading`, `downloaded`, or `error`.
    pub state: String,
    /// Number of download attempts started for this job.
    pub attempts: i64,
    /// Staging directory recorded for the current attempt.
    pub staging_path: Option<String>,
    /// Number of Pages the Source reported.
    pub total_pages: Option<i64>,
    /// Number of Pages written to staging.
    pub downloaded_pages: Option<i64>,
    /// Error text for a failed job.
    pub error: Option<String>,
    /// Stable Source identifier recorded when the job was queued.
    pub source_id: Option<String>,
    /// Extension artifact path recorded when the job was queued.
    pub jar_path: Option<String>,
}

/// An opened metadata database with migrations already applied.
pub struct Store {
    connection: Connection,
    path: PathBuf,
}

// A running download refreshes its claim well inside this window through
// refresh_job_claim; expiry frees only jobs whose owner stopped refreshing.
const CLAIM_LEASE_SECS: i64 = 1_800;

/// Downloaded rows kept, newest by finish time first, so a later run can
/// resume from the staging of a recently finished job
/// (`find_latest_job_staging`). Older downloaded rows are deleted when a
/// job finishes; queued, downloading, and error rows are never purged
/// here, so only the downloaded subset stays bounded.
const FINISHED_JOB_RETENTION: i64 = 1000;

fn warn_missing_jar(package: &str, jar_path: &str) {
    use std::sync::{Mutex, OnceLock};

    static WARNED: OnceLock<Mutex<std::collections::HashSet<String>>> = OnceLock::new();
    let warned = WARNED.get_or_init(|| Mutex::new(std::collections::HashSet::new()));
    let key = format!("{package}\0{jar_path}");
    let fresh = warned.lock().is_ok_and(|mut set| set.insert(key));
    if fresh {
        eprintln!(
            "warning: installed extension {package} cannot be found at {jar_path}; \
             the extension stays installed"
        );
    }
}

/// Points unfinished jobs whose recorded artifact has the same file name as `old_path`
/// at `new_path`. A job that would duplicate an existing unfinished job for the same
/// chapter and source is deleted instead of being left pointing at a removed artifact,
/// unless the job is claimed: a downloading or claim-holding job is never deleted here
/// and keeps its recorded path and claim.
fn rewrite_queue_locked(connection: &Connection, old_path: &str, new_path: &str) -> Result<()> {
    let Some(old_name) = Path::new(old_path).file_name() else {
        return Ok(());
    };
    let rows: Vec<(i64, String)> = {
        let mut statement = connection.prepare(
            "SELECT id, jar_path FROM queue
             WHERE state IN ('queued', 'downloading', 'error') AND jar_path IS NOT NULL",
        )?;
        statement
            .query_map([], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };
    for (id, path) in rows {
        if path == new_path || Path::new(&path).file_name() != Some(old_name) {
            continue;
        }
        let updated = connection.execute(
            "UPDATE OR IGNORE queue SET jar_path = ?2 WHERE id = ?1 AND jar_path = ?3",
            params![id, new_path, path],
        )?;
        if updated == 0 {
            // Either the identity now collides with a newer job (delete the stale
            // duplicate) or the row changed under us (leave it alone). A claimed
            // job is never deleted: the guard matches only rows still at the old
            // path with no live claim, so this delete cannot take a downloading
            // job a publication raced with.
            connection.execute(
                "DELETE FROM queue WHERE id = ?1 AND jar_path = ?2
                   AND state <> 'downloading' AND claim_token IS NULL",
                params![id, path],
            )?;
        }
    }
    Ok(())
}

fn damaged(path: &Path, detail: String) -> Error {
    Error::DamagedStore {
        path: path.display().to_string(),
        detail,
    }
}

fn open_error(path: &Path, error: rusqlite::Error) -> Error {
    if matches!(
        error,
        rusqlite::Error::SqliteFailure(ref failure, _)
            if failure.code == rusqlite::ffi::ErrorCode::DatabaseBusy
    ) {
        Error::StoreBusy {
            path: path.display().to_string(),
            detail: error.to_string(),
        }
    } else {
        damaged(path, error.to_string())
    }
}

pub(crate) fn canonical_or_self(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn unix_now_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)
        })
}

fn unix_now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            i64::try_from(elapsed.as_secs()).unwrap_or(i64::MAX)
        })
}

fn claim_token(job_id: i64) -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    format!("{}-{job_id}-{nanos}", std::process::id())
}

impl Store {
    /// Opens the database at `path` and applies any pending migrations.
    ///
    /// An existing empty file is refused instead of being treated as a fresh database: it
    /// means the store was truncated, and silently starting over would discard every
    /// repository, extension, and job. The file is left untouched so it can be restored
    /// from a backup. A brief wait covers a peer process that created the file and has
    /// not written yet.
    ///
    /// Opening also reconciles installed rows: a JAR found under this data directory's
    /// `extensions/` folder replaces a stale absolute path (and queued jobs are pointed
    /// at the same file), while a genuinely missing JAR keeps its row and prints one
    /// warning per package to stderr per process.
    ///
    /// Opening also replays leftover publish and removal markers under this
    /// data directory's `extensions/` folder, so a crash between an artifact
    /// rename and its commit is reconciled to the durably committed row
    /// before any stored path is used. Replay takes the write lock only
    /// when it is free right now; while a live publisher holds it, replay
    /// is skipped and that publisher owns its in-flight state. A replay
    /// failure warns once and leaves the marker for preparation-time recovery.
    ///
    /// # Errors
    ///
    /// Returns [`Error::DamagedStore`] naming `path` when an existing file is empty or
    /// cannot be read as a database, [`Error::StoreBusy`] naming `path` while another
    /// connection holds the store, [`Error::Database`] for other connection failures, or
    /// [`Error::Migration`] if the embedded schema cannot be applied. Calling this twice on
    /// the same path is safe.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let mut empty_waits = 0;
        while let Ok(metadata) = std::fs::metadata(path)
            && metadata.is_file()
            && metadata.len() == 0
        {
            if empty_waits >= 40 {
                return Err(damaged(path, "file is empty".to_owned()));
            }
            empty_waits += 1;
            std::thread::sleep(Duration::from_millis(25));
        }
        let mut connection = Connection::open(path).map_err(|error| open_error(path, error))?;
        connection
            .busy_timeout(Duration::from_secs(5))
            .map_err(|error| open_error(path, error))?;
        connection.create_scalar_function(
            LOWER_FUNCTION,
            1,
            FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
            |context| Ok(context.get::<String>(0)?.to_lowercase()),
        )?;
        connection.pragma_update(None, "foreign_keys", "ON")?;
        let integrity: String = connection
            .query_row("PRAGMA integrity_check", [], |row| row.get(0))
            .map_err(|error| open_error(path, error))?;
        if integrity != "ok" {
            return Err(damaged(path, integrity));
        }
        MIGRATIONS.to_latest(&mut connection)?;
        let mut store = Self {
            connection,
            path: path.to_path_buf(),
        };
        let data_dir = path.parent().unwrap_or_else(|| Path::new(""));
        if let Err(error) = crate::install::replay_leftover_markers(data_dir, &store) {
            eprintln!("warning: could not reconcile leftover extension markers: {error}");
        }
        store.reconcile_installed()?;
        Ok(store)
    }

    fn reconcile_installed(&mut self) -> Result<()> {
        let rows: Vec<(String, String)> = {
            let mut statement = self.connection.prepare(
                "SELECT package, jar_path FROM installed_extensions
                 WHERE jar_path IS NOT NULL AND jar_path <> ''",
            )?;
            statement
                .query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        let data_dir = self.path.parent().unwrap_or_else(|| Path::new(""));
        // (package, stored path, relocated path)
        let mut relocations: Vec<(String, String, String)> = Vec::new();
        for (package, jar_path) in &rows {
            let relocated = data_dir
                .join("extensions")
                .join(Path::new(jar_path).file_name().unwrap_or_default());
            if relocated.exists()
                && canonical_or_self(&relocated) != canonical_or_self(Path::new(jar_path))
            {
                relocations.push((
                    package.clone(),
                    jar_path.clone(),
                    canonical_or_self(&relocated).to_string_lossy().into_owned(),
                ));
            } else if !Path::new(jar_path).exists() {
                warn_missing_jar(package, jar_path);
            }
        }
        if relocations.is_empty() {
            return Ok(());
        }
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        for (package, old_path, new_path) in &relocations {
            // Guard on the path that was read: a row published meanwhile keeps its path.
            let updated = transaction.execute(
                "UPDATE installed_extensions SET jar_path = ?3
                 WHERE package = ?1 AND jar_path = ?2",
                params![package, old_path, new_path],
            )?;
            if updated == 1 {
                rewrite_queue_locked(&transaction, old_path, new_path)?;
            }
        }
        transaction.commit()?;
        Ok(())
    }

    /// Stores a repository and replaces its source rows, keeping stored extension rows.
    ///
    /// The fingerprint is pinned on first add. Re-adding the same index URL with a different
    /// fingerprint fails before any row is written. Use
    /// [`Store::add_repository_with_extensions`] to update the extension rows too.
    ///
    /// # Errors
    ///
    /// Returns [`Error::FingerprintChanged`] on a fingerprint change,
    /// [`Error::TrustConfirmationRequired`] or [`Error::InvalidIndex`] for an unusable fingerprint,
    /// or [`Error::Database`] on a failed transaction.
    pub fn add_repository(
        &mut self,
        repository: &Repository,
        sources: &[SourceRecord],
    ) -> Result<()> {
        self.store_repository(repository, sources, None, None)
            .map(|_| ())
    }

    /// Stores a repository with the extensions published by its index.
    ///
    /// Re-adding the same index URL replaces the stored source and extension rows. An empty
    /// extension slice clears the stored extension rows. The installation state recorded by
    /// [`Store::set_installed`] is kept.
    ///
    /// # Errors
    ///
    /// Returns [`Error::FingerprintChanged`] on a fingerprint change,
    /// [`Error::TrustConfirmationRequired`] or [`Error::InvalidIndex`] for an unusable fingerprint,
    /// or [`Error::Database`] on a failed transaction.
    pub fn add_repository_with_extensions(
        &mut self,
        repository: &Repository,
        sources: &[SourceRecord],
        extensions: &[ExtensionRecord],
    ) -> Result<()> {
        self.store_repository(repository, sources, Some(extensions), None)
            .map(|_| ())
    }

    fn store_repository(
        &mut self,
        repository: &Repository,
        sources: &[SourceRecord],
        extensions: Option<&[ExtensionRecord]>,
        expected_pin: Option<&str>,
    ) -> Result<ReplacedRows> {
        validate_signing_key(&repository.signing_key)?;
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let existing: Option<(i64, String)> = transaction
            .query_row(
                "SELECT id, signing_key FROM repos WHERE index_url = ?1",
                params![repository.index_url],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;

        let mut replaced = ReplacedRows::default();
        let repo_id = match existing {
            Some((id, pinned)) => {
                let matches = pinned == repository.signing_key
                    && expected_pin.is_none_or(|expected| pinned == expected);
                if !matches {
                    return Err(Error::FingerprintChanged {
                        pinned,
                        actual: repository.signing_key.clone(),
                    });
                }
                // Capture the rows this transaction is about to replace,
                // under the same lock that deletes them.
                replaced.extensions = indexed_extensions_for(&transaction, id)?;
                replaced.sources = sources_for(&transaction, id)?;
                transaction.execute(
                    "UPDATE repos SET name = ?2, badge = ?3, website = ?4 WHERE id = ?1",
                    params![id, repository.name, repository.badge, repository.website],
                )?;
                transaction.execute("DELETE FROM sources WHERE repo_id = ?1", params![id])?;
                id
            }
            None => {
                if expected_pin.is_some() {
                    return Err(Error::RepositoryNotFound {
                        url: repository.index_url.clone(),
                    });
                }
                transaction.execute(
                    "INSERT INTO repos (name, index_url, badge, website, signing_key)
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![
                        repository.name,
                        repository.index_url,
                        repository.badge,
                        repository.website,
                        repository.signing_key
                    ],
                )?;
                transaction.last_insert_rowid()
            }
        };

        write_index_rows(&transaction, repo_id, sources, extensions)?;
        transaction.commit()?;
        Ok(replaced)
    }

    /// Replaces a repository's rows only while it still exists under the expected pin,
    /// returning the rows the transaction replaced.
    ///
    /// The replaced rows are read inside the same `BEGIN IMMEDIATE`
    /// transaction that deletes them, so they are exactly the rows this
    /// replace removed, whatever landed between an earlier read and the
    /// apply. A caller that fetched an index before applying can diff
    /// against these rows after the call returns.
    ///
    /// # Errors
    ///
    /// Returns [`Error::RepositoryNotFound`] when no repository has the index URL,
    /// [`Error::FingerprintChanged`] when the stored pin no longer matches
    /// `expected_signing_key`, or [`Error::Database`] when a statement fails.
    pub fn replace_repository_if_current_capturing_replaced(
        &mut self,
        repository: &Repository,
        sources: &[SourceRecord],
        extensions: &[ExtensionRecord],
        expected_signing_key: &str,
    ) -> Result<ReplacedRows> {
        self.store_repository(
            repository,
            sources,
            Some(extensions),
            Some(expected_signing_key),
        )
    }

    /// Confirms a new signing fingerprint and replaces the repository's index rows together,
    /// returning the rows the transaction replaced.
    ///
    /// The pin and the source and extension rows change in one transaction, so a failed write
    /// leaves the old pin and the old index intact. The confirmation applies only while the
    /// stored pin still equals `expected_pin`, the pin seen when confirmation was requested.
    ///
    /// The replaced rows are captured inside the same `BEGIN IMMEDIATE`
    /// transaction that deletes them, after the guarded pin update, so they
    /// are exactly the rows this replace removed. See
    /// [`Store::replace_repository_if_current_capturing_replaced`].
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidIndex`] or [`Error::TrustConfirmationRequired`] for an unusable
    /// fingerprint, [`Error::FingerprintChanged`] when the pin moved since `expected_pin` was
    /// read, [`Error::RepositoryNotFound`] for an unknown index URL, or [`Error::Database`]
    /// when a statement fails.
    pub fn confirm_key_and_store_capturing_replaced(
        &mut self,
        repository: &Repository,
        sources: &[SourceRecord],
        extensions: &[ExtensionRecord],
        fingerprint: &str,
        expected_pin: &str,
    ) -> Result<ReplacedRows> {
        validate_signing_key(fingerprint)?;
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let updated = transaction.execute(
            "UPDATE repos SET name = ?2, badge = ?3, website = ?4, signing_key = ?5
             WHERE index_url = ?1 AND signing_key = ?6",
            params![
                repository.index_url,
                repository.name,
                repository.badge,
                repository.website,
                fingerprint,
                expected_pin
            ],
        )?;
        if updated == 0 {
            let current: Option<String> = transaction
                .query_row(
                    "SELECT signing_key FROM repos WHERE index_url = ?1",
                    params![repository.index_url],
                    |row| row.get(0),
                )
                .optional()?;
            return Err(match current {
                Some(actual) => Error::FingerprintChanged {
                    pinned: expected_pin.to_owned(),
                    actual,
                },
                None => Error::RepositoryNotFound {
                    url: repository.index_url.clone(),
                },
            });
        }
        let repo_id: i64 = transaction.query_row(
            "SELECT id FROM repos WHERE index_url = ?1",
            params![repository.index_url],
            |row| row.get(0),
        )?;
        // Capture the rows this transaction is about to replace, under the
        // same lock that deletes them.
        let replaced = ReplacedRows {
            extensions: indexed_extensions_for(&transaction, repo_id)?,
            sources: sources_for(&transaction, repo_id)?,
        };
        write_index_rows(&transaction, repo_id, sources, Some(extensions))?;
        transaction.commit()?;
        Ok(replaced)
    }

    /// Lists stored repositories ordered by name.
    pub fn list_repositories(&self) -> Result<Vec<Repository>> {
        let mut statement = self.connection.prepare(
            "SELECT name, index_url, badge, website, signing_key FROM repos ORDER BY name",
        )?;
        let rows = statement.query_map([], repository_from_row)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Error::from)
    }

    /// Finds the repository stored for an index URL.
    pub fn find_repository(&self, index_url: &str) -> Result<Option<Repository>> {
        self.connection
            .query_row(
                "SELECT name, index_url, badge, website, signing_key FROM repos
                 WHERE index_url = ?1",
                params![index_url],
                repository_from_row,
            )
            .optional()
            .map_err(Error::from)
    }

    /// Lists every repository stored under a name, ordered by index URL.
    pub fn repositories_by_name(&self, name: &str) -> Result<Vec<Repository>> {
        let mut statement = self.connection.prepare(
            "SELECT name, index_url, badge, website, signing_key FROM repos
             WHERE name = ?1 ORDER BY index_url",
        )?;
        let rows = statement.query_map(params![name], repository_from_row)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Error::from)
    }

    /// Lists the stored index extensions of one repository, ordered by package.
    pub fn list_indexed_by_repository(&self, index_url: &str) -> Result<Vec<ExtensionRecord>> {
        match repo_id_for(&self.connection, index_url)? {
            Some(repo_id) => indexed_extensions_for(&self.connection, repo_id),
            None => Ok(Vec::new()),
        }
    }

    /// Counts installed extensions that come from the repository with `index_url`.
    ///
    /// Rows with a recorded origin count for that repository. Rows written before
    /// an origin was recorded have no origin and count by whether the repository
    /// currently publishes their package.
    pub fn installed_count_for_index_url(&self, index_url: &str) -> Result<usize> {
        installed_count(&self.connection, index_url)
    }

    /// Removes one repository by its index URL. Its source and index rows are
    /// removed by foreign keys.
    ///
    /// # Errors
    ///
    /// Returns [`Error::RepositoryNotFound`] when no repository has that index
    /// URL, or [`Error::Database`] when a statement fails.
    pub fn remove_repository_by_index_url(&self, index_url: &str) -> Result<()> {
        self.transact(|connection| {
            let id: Option<i64> = connection
                .query_row(
                    "SELECT id FROM repos WHERE index_url = ?1",
                    params![index_url],
                    |row| row.get(0),
                )
                .optional()?;
            match id {
                Some(id) => {
                    connection.execute("DELETE FROM repos WHERE id = ?1", params![id])?;
                    Ok(())
                }
                None => Err(Error::RepositoryNotFound {
                    url: index_url.to_owned(),
                }),
            }
        })
    }

    /// Removes a repository only while it still matches the inspected registration.
    ///
    /// Equivalent to [`Self::remove_repository_if_unchanged_within_approved_count`]: no limit.
    ///
    /// # Errors
    ///
    /// See [`Self::remove_repository_if_unchanged_within_approved_count`].
    pub fn remove_repository_if_unchanged(&self, expected: &Repository) -> Result<usize> {
        self.remove_repository_if_unchanged_within_approved_count(expected, None)
    }

    /// Removes a repository only while it still matches the inspected registration
    /// and the installed count has not grown past an approved count.
    ///
    /// The delete runs inside one immediate transaction and is guarded by the
    /// inspected fields of `expected` (index URL, name, badge, website, and signing
    /// key), so a registration whose inspected fields changed after inspection is
    /// left in place, while one identical in those fields is removed. Its source
    /// and index rows are removed by foreign keys. The installed extension count
    /// is read inside the same transaction, before the row is removed, and
    /// returned so callers never report a count taken before a concurrent
    /// install committed. If `approved_count` is exceeded by that count, nothing
    /// is deleted and the count is returned for a renewed approval.
    ///
    /// # Errors
    ///
    /// Returns [`Error::RepositoryChanged`] when the stored registration differs from
    /// `expected`, [`Error::RepositoryNotFound`] when no repository has that index URL, or
    /// [`Error::Database`] when a statement fails.
    pub fn remove_repository_if_unchanged_within_approved_count(
        &self,
        expected: &Repository,
        approved_count: Option<usize>,
    ) -> Result<usize> {
        self.transact(|connection| {
            // Read before the delete: rows without a recorded origin count by
            // overlap with this repository's index, which the delete removes.
            let kept = installed_count(connection, &expected.index_url)?;
            let current: Option<(String, String, String, String)> = connection
                .query_row(
                    "SELECT name, badge, website, signing_key \
                     FROM repos WHERE index_url = ?1",
                    params![expected.index_url],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                )
                .optional()?;
            let expected_registration = (
                expected.name.clone(),
                expected.badge.clone(),
                expected.website.clone(),
                expected.signing_key.clone(),
            );
            match current {
                None => {
                    return Err(Error::RepositoryNotFound {
                        url: expected.index_url.clone(),
                    });
                }
                Some(registration) if registration != expected_registration => {
                    return Err(Error::RepositoryChanged {
                        url: expected.index_url.clone(),
                    });
                }
                Some(_) => {}
            }
            if approved_count.is_some_and(|approved| kept > approved) {
                return Ok(kept);
            }
            let deleted = connection.execute(
                "DELETE FROM repos WHERE index_url = ?1 AND name = ?2 AND badge = ?3
                   AND website = ?4 AND signing_key = ?5",
                params![
                    expected.index_url,
                    expected.name,
                    expected.badge,
                    expected.website,
                    expected.signing_key
                ],
            )?;
            if deleted == 1 {
                return Ok(kept);
            }
            let current: Option<String> = connection
                .query_row(
                    "SELECT name FROM repos WHERE index_url = ?1",
                    params![expected.index_url],
                    |row| row.get(0),
                )
                .optional()?;
            Err(match current {
                Some(_) => Error::RepositoryChanged {
                    url: expected.index_url.clone(),
                },
                None => Error::RepositoryNotFound {
                    url: expected.index_url.clone(),
                },
            })
        })
    }

    /// Removes a repository by name. Its source and index rows are removed by foreign keys.
    ///
    /// Installed extensions are stored separately and keep their rows and fingerprints.
    ///
    /// # Errors
    ///
    /// Returns [`Error::RepositoryNotFound`] when no repository has that name,
    /// [`Error::AmbiguousRepositoryName`] when several do, or [`Error::Database`] when a statement
    /// fails.
    pub fn remove_repository(&self, name: &str) -> Result<()> {
        self.transact(|connection| {
            let mut statement =
                connection.prepare("SELECT id FROM repos WHERE name = ?1 ORDER BY index_url")?;
            let ids = statement
                .query_map(params![name], |row| row.get::<_, i64>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            match ids.len() {
                0 => Err(Error::RepositoryNotFound {
                    url: name.to_owned(),
                }),
                1 => {
                    connection.execute("DELETE FROM repos WHERE id = ?1", params![ids[0]])?;
                    Ok(())
                }
                _ => Err(Error::AmbiguousRepositoryName {
                    name: name.to_owned(),
                }),
            }
        })
    }

    pub(crate) fn begin_immediate(&self) -> Result<()> {
        self.connection.execute_batch("BEGIN IMMEDIATE;")?;
        Ok(())
    }

    /// Begins an immediate transaction only when the store is free right now.
    ///
    /// Returns `false` when another connection holds the write lock, which means a live
    /// publisher owns any in-flight work. The busy timeout is restored before returning.
    pub(crate) fn begin_immediate_if_free(&self) -> Result<bool> {
        self.connection.busy_timeout(Duration::ZERO)?;
        let begun = self.connection.execute_batch("BEGIN IMMEDIATE;");
        let _ = self.connection.busy_timeout(Duration::from_secs(5));
        match begun {
            Ok(()) => Ok(true),
            Err(rusqlite::Error::SqliteFailure(error, _))
                if error.code == rusqlite::ffi::ErrorCode::DatabaseBusy =>
            {
                Ok(false)
            }
            Err(error) => Err(Error::from(error)),
        }
    }

    /// Whether a transaction is currently open. A failed `COMMIT` can end
    /// one and drop any savepoint, so callers can skip the savepoint rollback.
    pub(crate) fn in_transaction(&self) -> bool {
        !self.connection.is_autocommit()
    }

    pub(crate) fn finish_immediate(&self, commit: bool) -> Result<()> {
        if commit {
            self.connection.execute_batch("COMMIT;")?;
        } else {
            self.connection.execute_batch("ROLLBACK;")?;
        }
        Ok(())
    }

    /// Starts the publish savepoint inside the open immediate transaction.
    ///
    /// Rolling back to the savepoint undoes a failed publish's row writes
    /// without ending the transaction, so the write lock stays held while
    /// the filesystem rollback runs.
    pub(crate) fn begin_savepoint(&self) -> Result<()> {
        self.connection.execute_batch("SAVEPOINT publish;")?;
        Ok(())
    }

    /// Undoes row writes made since [`Store::begin_savepoint`] while keeping
    /// the surrounding transaction and its write lock open.
    pub(crate) fn rollback_to_savepoint(&self) -> Result<()> {
        self.connection.execute_batch("ROLLBACK TO publish;")?;
        Ok(())
    }

    /// Points unfinished jobs at a replacement artifact. Matching is by file name,
    /// so a job recorded before a data-directory move still follows its artifact.
    pub(crate) fn rewrite_queue_jar_path(&self, old_path: &str, new_path: &str) -> Result<()> {
        rewrite_queue_locked(&self.connection, old_path, new_path)
    }

    fn transact<T>(&self, work: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        self.connection.execute_batch("BEGIN IMMEDIATE;")?;
        match work(&self.connection) {
            Ok(value) => match self.connection.execute_batch("COMMIT;") {
                Ok(()) => Ok(value),
                Err(error) => {
                    let _ = self.connection.execute_batch("ROLLBACK;");
                    Err(Error::from(error))
                }
            },
            Err(error) => {
                let _ = self.connection.execute_batch("ROLLBACK;");
                Err(error)
            }
        }
    }

    /// Lists the sources stored for an index URL.
    pub fn list_sources(&self, index_url: &str) -> Result<Vec<SourceRecord>> {
        match repo_id_for(&self.connection, index_url)? {
            Some(repo_id) => sources_for(&self.connection, repo_id),
            None => Ok(Vec::new()),
        }
    }

    /// Records whether a package is installed, for use in browse results.
    pub fn set_installed(&self, package: &str, installed: bool) -> Result<()> {
        if installed {
            self.connection.execute(
                "INSERT OR IGNORE INTO installed_extensions (package) VALUES (?1)",
                params![package],
            )?;
        } else {
            self.connection.execute(
                "DELETE FROM installed_extensions WHERE package = ?1",
                params![package],
            )?;
        }
        Ok(())
    }

    /// Finds an indexed extension by its package identifier.
    ///
    /// # Errors
    ///
    /// Returns [`Error::AmbiguousPackage`] when several repositories publish the package and
    /// [`Error::Database`] when the query fails.
    pub fn find_extension(&self, package: &str) -> Result<Option<IndexedExtension>> {
        let mut statement = self.connection.prepare(
            "SELECT e.package, e.name, e.version_code, e.version_name, e.extension_lib,
                    e.jar_url, r.name, r.index_url, r.badge, r.website, r.signing_key
             FROM index_extensions e JOIN repos r ON r.id = e.repo_id
             WHERE e.package = ?1",
        )?;
        let rows = statement
            .query_map(params![package], |row| {
                Ok(IndexedExtension {
                    extension: ExtensionRecord {
                        package: row.get(0)?,
                        name: row.get(1)?,
                        version_code: row.get(2)?,
                        version_name: row.get(3)?,
                        extension_lib: row.get(4)?,
                        jar_url: row.get(5)?,
                    },
                    repository: Repository {
                        name: row.get(6)?,
                        index_url: row.get(7)?,
                        badge: row.get(8)?,
                        website: row.get(9)?,
                        signing_key: row.get(10)?,
                    },
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        match rows.len() {
            0 => Ok(None),
            1 => Ok(rows.into_iter().next()),
            _ => Err(Error::AmbiguousPackage {
                package: package.to_owned(),
                repositories: rows
                    .iter()
                    .map(|row| format!("{} ({})", row.repository.name, row.repository.index_url))
                    .collect::<Vec<_>>()
                    .join(", "),
            }),
        }
    }

    /// Finds the installed row for a package, including rows written by older versions.
    pub fn find_installed(&self, package: &str) -> Result<Option<InstalledExtension>> {
        self.connection
            .query_row(
                "SELECT package, version_code, version_name, jar_path, signer_fingerprint,
                        extension_lib, origin_index_url
                 FROM installed_extensions WHERE package = ?1",
                params![package],
                installed_from_row,
            )
            .optional()
            .map_err(Error::from)
    }

    /// Inserts or replaces the installed row for a package without changing repository trust.
    ///
    /// # Errors
    ///
    /// Returns [`Error::TrustConfirmationRequired`] or [`Error::InvalidIndex`] for an unusable
    /// fingerprint, or [`Error::Database`] when the statement fails.
    pub fn insert_installed(&self, installed: &InstalledExtension) -> Result<()> {
        validate_signing_key(&installed.signer_fingerprint)?;
        self.connection.execute(
            "INSERT OR REPLACE INTO installed_extensions
                (package, version_code, version_name, jar_path, signer_fingerprint, extension_lib,
                 origin_index_url)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                installed.package,
                installed.version_code,
                installed.version_name,
                installed.jar_path,
                installed.signer_fingerprint,
                installed.extension_lib,
                installed.origin_index_url
            ],
        )?;
        Ok(())
    }

    /// Removes the installed row for a package.
    pub fn remove_installed(&self, package: &str) -> Result<()> {
        self.connection.execute(
            "DELETE FROM installed_extensions WHERE package = ?1",
            params![package],
        )?;
        Ok(())
    }

    /// Confirms a signer fingerprint only when the repository still has the expected pin.
    ///
    /// # Errors
    ///
    /// Returns [`Error::TrustConfirmationRequired`] or [`Error::InvalidIndex`] for an unusable
    /// fingerprint, [`Error::FingerprintChanged`] when the pin changed since it was read,
    /// [`Error::RepositoryNotFound`] for an unknown repository, or [`Error::Database`] on a
    /// failed statement.
    pub fn confirm_signing_key_if_expected(
        &self,
        index_url: &str,
        expected: &str,
        fingerprint: &str,
    ) -> Result<()> {
        validate_signing_key(fingerprint)?;
        let updated = self.connection.execute(
            "UPDATE repos SET signing_key = ?3 WHERE index_url = ?1 AND signing_key = ?2",
            params![index_url, expected, fingerprint],
        )?;
        if updated == 0 {
            let current = self
                .connection
                .query_row(
                    "SELECT signing_key FROM repos WHERE index_url = ?1",
                    params![index_url],
                    |row| row.get::<_, String>(0),
                )
                .optional()?;
            match current {
                Some(current) => {
                    return Err(Error::FingerprintChanged {
                        pinned: expected.to_owned(),
                        actual: current,
                    });
                }
                None => {
                    return Err(Error::RepositoryNotFound {
                        url: index_url.to_owned(),
                    });
                }
            }
        }
        Ok(())
    }

    /// Lists every installed row, including rows written by older versions.
    pub fn list_installed(&self) -> Result<Vec<InstalledExtension>> {
        let mut statement = self.connection.prepare(
            "SELECT package, version_code, version_name, jar_path, signer_fingerprint, extension_lib,
                    origin_index_url
             FROM installed_extensions ORDER BY package",
        )?;
        let rows = statement.query_map([], installed_from_row)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Error::from)
    }

    /// Lists stored index extensions that match a query, with their sources and support state.
    ///
    /// A query matches part of the extension name or part of a source name, ignoring case with
    /// Unicode folding. `None` lists every extension. Rows are ordered by name and package.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Database`] when a query fails.
    pub fn list_browse_extensions(&self, query: Option<&str>) -> Result<Vec<BrowseExtension>> {
        let mut statement = self.connection.prepare(
            "SELECT e.package, e.name, e.version_code, e.version_name, e.extension_lib,
                    e.jar_url, r.name, r.index_url, r.badge,
                    EXISTS (SELECT 1 FROM installed_extensions i WHERE i.package = e.package)
             FROM index_extensions e JOIN repos r ON r.id = e.repo_id
             WHERE ?1 IS NULL
                OR instr(zxcp_lower(e.name), zxcp_lower(?1)) > 0
                OR EXISTS (
                    SELECT 1 FROM sources s
                    WHERE s.repo_id = e.repo_id AND s.package = e.package
                      AND instr(zxcp_lower(s.name), zxcp_lower(?1)) > 0
                )
             ORDER BY zxcp_lower(e.name), e.package",
        )?;
        let rows = statement.query_map(params![query], |row| {
            Ok((
                BrowseExtension {
                    repository: row.get(6)?,
                    package: row.get(0)?,
                    name: row.get(1)?,
                    version_code: row.get(2)?,
                    version_name: row.get(3)?,
                    language: String::new(),
                    badge: row.get(8)?,
                    sources: Vec::new(),
                    installed: row.get(9)?,
                    supported: false,
                    unsupported_reason: None,
                },
                row.get::<_, String>(4)?,
                row.get::<_, Option<String>>(5)?,
                row.get::<_, String>(7)?,
            ))
        })?;

        let mut extensions = Vec::new();
        let mut sources_by_repo: HashMap<String, HashMap<String, Vec<SourceRecord>>> =
            HashMap::new();
        for row in rows {
            let (mut extension, extension_lib, jar_url, index_url) = row?;
            let grouped = if let Some(grouped) = sources_by_repo.get(&index_url) {
                grouped
            } else {
                let grouped = group_sources_by_package(self.list_sources(&index_url)?);
                sources_by_repo.entry(index_url).or_insert(grouped)
            };
            extension.sources = grouped.get(&extension.package).cloned().unwrap_or_default();
            extension.language = common_language(
                extension
                    .sources
                    .iter()
                    .map(|source| source.language.as_str()),
            );
            extension.unsupported_reason = unsupported_reason(jar_url.as_deref(), &extension_lib);
            extension.supported = extension.unsupported_reason.is_none();
            extensions.push(extension);
        }
        Ok(extensions)
    }

    /// Queues one Chapter for download and returns its job identifier.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Database`] when the insert fails.
    pub fn insert_job(&self, chapter_url: &str, manga_url: &str, source: &str) -> Result<i64> {
        self.insert_job_with_source(chapter_url, manga_url, source, None, None)
    }

    /// Queues one Chapter together with the Source identity that serves it.
    ///
    /// An unfinished job for the same chapter, source identity, and artifact is reused instead
    /// of duplicated. A job recorded without stable source identity (both fields NULL) is
    /// instead reused by chapter and source name; a stable identity match takes precedence
    /// over a legacy name match. When a reused legacy job is queued with a stable identity,
    /// the row adopts that identity, so an explicit selection survives reuse instead of
    /// falling back to name matching. A claimed legacy job is excluded from adoption:
    /// its worker may still finish under the original source. Unclaimed legacy rows
    /// are still adopted. The lookup and the insert happen
    /// in one immediate transaction, and a unique index over unfinished identities is the
    /// database-level backstop.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Database`] when the insert fails.
    pub fn insert_job_with_source(
        &self,
        chapter_url: &str,
        manga_url: &str,
        source: &str,
        source_id: Option<&str>,
        jar_path: Option<&str>,
    ) -> Result<i64> {
        self.transact(|connection| {
            let existing: Option<(i64, bool)> = connection
                .query_row(
                    "SELECT id, source_id IS NULL AND jar_path IS NULL FROM queue
                     WHERE state IN ('queued', 'downloading', 'error')
                       AND chapter_url = ?1
                       AND ((source_id IS ?2 AND jar_path IS ?3
                             AND NOT (source_id IS NULL AND jar_path IS NULL))
                            OR (source_id IS NULL AND jar_path IS NULL AND source = ?4
                                AND (claim_token IS NULL OR (?2 IS NULL AND ?3 IS NULL))))
                     ORDER BY (source_id IS NULL AND jar_path IS NULL), id LIMIT 1",
                    params![chapter_url, source_id, jar_path, source],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            if let Some((id, legacy)) = existing {
                if legacy && let (Some(source_id), Some(jar_path)) = (source_id, jar_path) {
                    // A stable match would have won the ordering above, so
                    // stamping cannot collide with the unfinished-identity
                    // unique index.
                    connection.execute(
                        "UPDATE queue SET source_id = ?2, jar_path = ?3
                         WHERE id = ?1 AND source_id IS NULL AND jar_path IS NULL
                           AND claim_token IS NULL",
                        params![id, source_id, jar_path],
                    )?;
                }
                return Ok(id);
            }
            connection.execute(
                "INSERT INTO queue (chapter_url, manga_url, source, state, source_id, jar_path)
                 VALUES (?1, ?2, ?3, 'queued', ?4, ?5)",
                params![chapter_url, manga_url, source, source_id, jar_path],
            )?;
            Ok(connection.last_insert_rowid())
        })
    }

    /// Marks a queued job as downloading and records its staging directory.
    ///
    /// The claim applies only to a job that is queued, failed, or held under a stale claim
    /// (no claim timestamp, or older than the claim lease). It returns the claim token the
    /// caller must present to record the outcome. The state change and the staging record
    /// commit together or not at all.
    ///
    /// # Errors
    ///
    /// Returns [`Error::JobAlreadyClaimed`] when another run holds a fresh claim,
    /// [`Error::JobAlreadyFinished`] for a downloaded job, [`Error::JobNotFound`] for an
    /// unknown job, or [`Error::Database`] when a statement fails.
    pub fn mark_job_downloading(&self, job_id: i64, staging_path: &str) -> Result<String> {
        let token = claim_token(job_id);
        let now = unix_now_secs();
        self.transact(|connection| {
            let state: Option<String> = connection
                .query_row(
                    "SELECT state FROM queue WHERE id = ?1",
                    params![job_id],
                    |row| row.get(0),
                )
                .optional()?;
            let Some(state) = state else {
                return Err(Error::JobNotFound { id: job_id });
            };
            if state == "downloaded" {
                return Err(Error::JobAlreadyFinished { id: job_id });
            }
            let claimed = connection.execute(
                "UPDATE queue SET state = 'downloading', attempts = attempts + 1,
                    claim_token = ?2, claimed_at = ?3
                 WHERE id = ?1
                   AND (state IN ('queued', 'error')
                        OR (state = 'downloading'
                            AND (claimed_at IS NULL OR claimed_at <= ?3 - ?4)))",
                params![job_id, token, now, CLAIM_LEASE_SECS],
            )?;
            if claimed == 0 {
                return Err(Error::JobAlreadyClaimed { id: job_id });
            }
            connection.execute(
                "INSERT INTO downloads (job_id, staging_path) VALUES (?1, ?2)
                 ON CONFLICT(job_id) DO UPDATE SET staging_path = excluded.staging_path,
                     error = NULL",
                params![job_id, staging_path],
            )?;
            Ok(token.clone())
        })
    }

    /// Renews a running job claim so another run cannot take the job over.
    ///
    /// # Errors
    ///
    /// Returns [`Error::JobClaimLost`] when the claim is no longer held by `token`, or
    /// [`Error::Database`] when a statement fails.
    pub fn refresh_job_claim(&self, job_id: i64, token: &str) -> Result<()> {
        let updated = self.connection.execute(
            "UPDATE queue SET claimed_at = ?3
             WHERE id = ?1 AND claim_token IS ?2 AND state = 'downloading'",
            params![job_id, token, unix_now_secs()],
        )?;
        if updated == 0 {
            return Err(Error::JobClaimLost { id: job_id });
        }
        Ok(())
    }

    /// Records a successful download for a job claimed with `token`.
    ///
    /// # Errors
    ///
    /// Returns [`Error::JobClaimLost`] when the claim is no longer held by `token`,
    /// [`Error::JobNotFound`] for an unknown job, or [`Error::Database`] when a statement
    /// fails.
    pub fn finish_job_claimed(
        &self,
        job_id: i64,
        token: &str,
        staging_path: &str,
        total_pages: i64,
        downloaded_pages: i64,
    ) -> Result<()> {
        self.record_job_result(
            job_id,
            token,
            "downloaded",
            staging_path,
            total_pages,
            downloaded_pages,
            None,
        )
    }

    /// Records a failed download for a job claimed with `token`, keeping the page counts
    /// reached before the failure.
    ///
    /// # Errors
    ///
    /// Returns [`Error::JobClaimLost`] when the claim is no longer held by `token`,
    /// [`Error::JobNotFound`] for an unknown job, or [`Error::Database`] when a statement
    /// fails.
    pub fn fail_job_claimed(
        &self,
        job_id: i64,
        token: &str,
        staging_path: &str,
        total_pages: i64,
        downloaded_pages: i64,
        error: &str,
    ) -> Result<()> {
        self.record_job_result(
            job_id,
            token,
            "error",
            staging_path,
            total_pages,
            downloaded_pages,
            Some(error),
        )
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "one row update carries the job state, claim, and download counters together"
    )]
    fn record_job_result(
        &self,
        job_id: i64,
        claim_token: &str,
        state: &str,
        staging_path: &str,
        total_pages: i64,
        downloaded_pages: i64,
        error: Option<&str>,
    ) -> Result<()> {
        let result = self.transact(|connection| {
            // Keep finished_at strictly increasing: jobs finished within
            // the same millisecond must still order by actual finish
            // sequence, or the retention purge below can evict a
            // more recently finished job over an older one. Rows finished
            // before this ordering existed can still share a timestamp;
            // their relative order stays the purge's id order until they
            // purge out, since their true finish order was never stored.
            let finished_at = if state == "downloaded" {
                let latest: i64 = connection.query_row(
                    "SELECT COALESCE(MAX(finished_at), 0) FROM queue",
                    [],
                    |row| row.get(0),
                )?;
                Some(unix_now_millis().max(latest + 1))
            } else {
                None
            };
            let updated = connection.execute(
                "UPDATE queue SET state = ?2, claim_token = NULL, claimed_at = NULL,
                    finished_at = ?4
                 WHERE id = ?1 AND claim_token IS ?3",
                params![job_id, state, claim_token, finished_at],
            )?;
            if updated == 0 {
                let exists: Option<i64> = connection
                    .query_row(
                        "SELECT id FROM queue WHERE id = ?1",
                        params![job_id],
                        |row| row.get(0),
                    )
                    .optional()?;
                return Err(if exists.is_none() {
                    Error::JobNotFound { id: job_id }
                } else {
                    Error::JobClaimLost { id: job_id }
                });
            }
            connection.execute(
                "INSERT INTO downloads
                    (job_id, staging_path, total_pages, downloaded_pages, error)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(job_id) DO UPDATE SET
                     staging_path = excluded.staging_path,
                     total_pages = excluded.total_pages,
                     downloaded_pages = excluded.downloaded_pages,
                     error = excluded.error",
                params![job_id, staging_path, total_pages, downloaded_pages, error],
            )?;
            Ok(())
        });
        // Purge after the finish commits, best-effort: a purge failure
        // must never roll back a completed download record.
        if result.is_ok()
            && state == "downloaded"
            && let Err(error) = self.connection.execute(
                "DELETE FROM queue
                 WHERE state = 'downloaded'
                   AND id NOT IN (
                       SELECT id FROM queue
                       WHERE state = 'downloaded'
                       ORDER BY finished_at DESC, id DESC LIMIT ?1
                   )",
                params![FINISHED_JOB_RETENTION],
            )
        {
            eprintln!("warning: could not purge old finished jobs: {error}");
        }
        result
    }

    /// Reads one queued job with its persisted download details.
    pub fn find_job(&self, job_id: i64) -> Result<Option<DownloadJob>> {
        let query = format!("{JOB_SELECT} WHERE q.id = ?1");
        self.connection
            .query_row(&query, params![job_id], job_from_row)
            .optional()
            .map_err(Error::from)
    }

    /// Lists every job that has not reached a terminal state, in queue order.
    pub fn find_unfinished_jobs(&self) -> Result<Vec<DownloadJob>> {
        let query = format!("{JOB_SELECT} {UNFINISHED_JOBS} ORDER BY q.id");
        let mut statement = self.connection.prepare(&query)?;
        let rows = statement.query_map([], job_from_row)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Error::from)
    }

    /// Finds the unfinished job for one Chapter and Source identity.
    pub fn find_unfinished_job_for(
        &self,
        chapter_url: &str,
        source_id: &str,
        jar_path: &str,
    ) -> Result<Option<DownloadJob>> {
        let query = format!(
            "{JOB_SELECT} {UNFINISHED_JOBS} AND q.chapter_url = ?1 \
             AND q.source_id IS ?2 AND q.jar_path IS ?3"
        );
        self.connection
            .query_row(
                &query,
                params![chapter_url, source_id, jar_path],
                job_from_row,
            )
            .optional()
            .map_err(Error::from)
    }

    /// Returns the staging path of the most recent finished job for one Chapter and Source.
    pub fn find_latest_job_staging(
        &self,
        chapter_url: &str,
        source_id: Option<&str>,
        jar_path: Option<&str>,
    ) -> Result<Option<String>> {
        self.connection
            .query_row(
                "SELECT d.staging_path FROM queue q
                 JOIN downloads d ON d.job_id = q.id
                 WHERE q.chapter_url = ?1 AND q.state = 'downloaded'
                   AND q.source_id IS ?2 AND q.jar_path IS ?3
                 ORDER BY q.id DESC LIMIT 1",
                params![chapter_url, source_id, jar_path],
                |row| row.get::<_, Option<String>>(0),
            )
            .optional()
            .map_err(Error::from)
            .map(std::option::Option::flatten)
    }
}

fn group_sources_by_package(sources: Vec<SourceRecord>) -> HashMap<String, Vec<SourceRecord>> {
    let mut grouped: HashMap<String, Vec<SourceRecord>> = HashMap::new();
    for source in sources {
        match grouped.get_mut(&source.package) {
            Some(group) => group.push(source),
            None => {
                grouped.insert(source.package.clone(), vec![source]);
            }
        }
    }
    grouped
}

fn job_from_row(row: &Row<'_>) -> rusqlite::Result<DownloadJob> {
    Ok(DownloadJob {
        id: row.get(0)?,
        chapter_url: row.get(1)?,
        manga_url: row.get(2)?,
        source: row.get(3)?,
        state: row.get(4)?,
        attempts: row.get(5)?,
        staging_path: row.get(6)?,
        total_pages: row.get(7)?,
        downloaded_pages: row.get(8)?,
        error: row.get(9)?,
        source_id: row.get(10)?,
        jar_path: row.get(11)?,
    })
}

fn installed_from_row(row: &Row<'_>) -> rusqlite::Result<InstalledExtension> {
    Ok(InstalledExtension {
        package: row.get(0)?,
        version_code: row.get::<_, Option<i64>>(1)?.unwrap_or_default(),
        version_name: row.get::<_, Option<String>>(2)?.unwrap_or_default(),
        jar_path: row.get::<_, Option<String>>(3)?.unwrap_or_default(),
        signer_fingerprint: row.get::<_, Option<String>>(4)?.unwrap_or_default(),
        extension_lib: row.get::<_, Option<String>>(5)?.unwrap_or_default(),
        origin_index_url: row.get(6)?,
    })
}

fn installed_count(connection: &Connection, index_url: &str) -> Result<usize> {
    let count: i64 = connection.query_row(
        "SELECT COUNT(*) FROM installed_extensions i
         WHERE i.origin_index_url = ?1
            OR (i.origin_index_url IS NULL AND EXISTS (
                SELECT 1 FROM index_extensions e
                JOIN repos r ON r.id = e.repo_id
                WHERE e.package = i.package AND r.index_url = ?1))",
        params![index_url],
        |row| row.get(0),
    )?;
    Ok(usize::try_from(count).unwrap_or_default())
}

fn repo_id_for(connection: &Connection, index_url: &str) -> Result<Option<i64>> {
    Ok(connection
        .query_row(
            "SELECT id FROM repos WHERE index_url = ?1",
            params![index_url],
            |row| row.get(0),
        )
        .optional()?)
}

fn indexed_extensions_for(connection: &Connection, repo_id: i64) -> Result<Vec<ExtensionRecord>> {
    let mut statement = connection.prepare(
        "SELECT e.package, e.name, e.version_code, e.version_name, e.extension_lib, e.jar_url
         FROM index_extensions e
         WHERE e.repo_id = ?1 ORDER BY e.package",
    )?;
    let rows = statement.query_map(params![repo_id], |row| {
        Ok(ExtensionRecord {
            package: row.get(0)?,
            name: row.get(1)?,
            version_code: row.get(2)?,
            version_name: row.get(3)?,
            extension_lib: row.get(4)?,
            jar_url: row.get(5)?,
        })
    })?;
    rows.collect::<rusqlite::Result<Vec<_>>>()
        .map_err(Error::from)
}

fn sources_for(connection: &Connection, repo_id: i64) -> Result<Vec<SourceRecord>> {
    let mut statement = connection.prepare(
        "SELECT s.package, s.source_id, s.name, s.language, s.base_url
         FROM sources s
         WHERE s.repo_id = ?1
         ORDER BY s.package, s.source_id",
    )?;
    let rows = statement.query_map(params![repo_id], |row| {
        Ok(SourceRecord {
            package: row.get(0)?,
            source_id: row.get(1)?,
            name: row.get(2)?,
            language: row.get(3)?,
            base_url: row.get(4)?,
        })
    })?;
    rows.collect::<rusqlite::Result<Vec<_>>>()
        .map_err(Error::from)
}

fn write_index_rows(
    connection: &Connection,
    repo_id: i64,
    sources: &[SourceRecord],
    extensions: Option<&[ExtensionRecord]>,
) -> Result<()> {
    connection.execute("DELETE FROM sources WHERE repo_id = ?1", params![repo_id])?;
    for source in sources {
        connection.execute(
            "INSERT INTO sources (repo_id, package, source_id, name, language, base_url)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                repo_id,
                source.package,
                source.source_id,
                source.name,
                source.language,
                source.base_url
            ],
        )?;
    }
    if let Some(extensions) = extensions {
        connection.execute(
            "DELETE FROM index_extensions WHERE repo_id = ?1",
            params![repo_id],
        )?;
        for extension in extensions {
            connection.execute(
                "INSERT INTO index_extensions
                    (repo_id, package, name, version_code, version_name, extension_lib, jar_url)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    repo_id,
                    extension.package,
                    extension.name,
                    extension.version_code,
                    extension.version_name,
                    extension.extension_lib,
                    extension.jar_url
                ],
            )?;
        }
    }
    Ok(())
}

fn repository_from_row(row: &Row<'_>) -> rusqlite::Result<Repository> {
    Ok(Repository {
        name: row.get(0)?,
        index_url: row.get(1)?,
        badge: row.get(2)?,
        website: row.get(3)?,
        signing_key: row.get(4)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_one_field_explicit_identity_does_not_reuse_a_claimed_legacy_job() {
        let dir = tempfile::tempdir().expect("temporary directory");
        let store = Store::open(dir.path().join("zxcp.sqlite3")).expect("open database");

        let legacy = store
            .insert_job(
                "https://series.test/a/60",
                "https://series.test/a",
                "Shared Name",
            )
            .expect("queue legacy job");
        let token = store
            .mark_job_downloading(legacy, "/tmp/staging-a")
            .expect("claim legacy job");

        let by_source_id = store
            .insert_job_with_source(
                "https://series.test/a/60",
                "https://series.test/a",
                "Shared Name",
                Some("102"),
                None,
            )
            .expect("queue job with only a source id");
        assert_ne!(
            by_source_id, legacy,
            "a source-id-only explicit identity reused the claimed legacy job"
        );

        let by_jar_path = store
            .insert_job_with_source(
                "https://series.test/a/60",
                "https://series.test/a",
                "Shared Name",
                None,
                Some("/tmp/extension-2.jar"),
            )
            .expect("queue job with only a jar path");
        assert_ne!(
            by_jar_path, legacy,
            "a jar-path-only explicit identity reused the claimed legacy job"
        );

        let claimed = store
            .find_job(legacy)
            .expect("read claimed job")
            .expect("claimed job exists");
        assert_eq!(claimed.state, "downloading");
        assert!(
            claimed.source_id.is_none() && claimed.jar_path.is_none(),
            "claimed legacy job was relabeled: {claimed:?}"
        );

        let unclaimed = store
            .insert_job(
                "https://series.test/a/61",
                "https://series.test/a",
                "Shared Name",
            )
            .expect("queue unclaimed legacy job");
        let adopted = store
            .insert_job_with_source(
                "https://series.test/a/61",
                "https://series.test/a",
                "Shared Name",
                Some("102"),
                Some("/tmp/extension-2.jar"),
            )
            .expect("queue full explicit identity over an unclaimed legacy job");
        assert_eq!(adopted, unclaimed);
        let adopted_job = store
            .find_job(unclaimed)
            .expect("read adopted job")
            .expect("adopted job exists");
        assert_eq!(adopted_job.source_id.as_deref(), Some("102"));
        assert_eq!(
            adopted_job.jar_path.as_deref(),
            Some("/tmp/extension-2.jar")
        );

        store
            .finish_job_claimed(legacy, &token, "/tmp/staging-a", 1, 1)
            .expect("claimed worker still finishes its job");
    }

    #[test]
    fn removal_recounts_when_an_install_commits_during_lock_acquisition() {
        const FINGERPRINT: &str =
            "9add655a78e96c4ec7a53ef89dccb557cb5d767489fac5e785d671a5a75d4da2";
        const INDEX_URL: &str = "http://127.0.0.1:1/index.pb";
        let dir = tempfile::tempdir().expect("temporary directory");
        let database = dir.path().join("zxcp.sqlite3");
        let installed = |package: &str| InstalledExtension {
            package: package.to_owned(),
            version_code: 1,
            version_name: "1.6.1".to_owned(),
            jar_path: format!("/extensions/{package}.jar"),
            signer_fingerprint: FINGERPRINT.to_owned(),
            extension_lib: "1.6".to_owned(),
            origin_index_url: Some(INDEX_URL.to_owned()),
        };
        let inspected;
        {
            let mut store = Store::open(&database).expect("open database");
            store
                .add_repository(
                    &Repository {
                        name: "Comic Repository".to_owned(),
                        index_url: INDEX_URL.to_owned(),
                        badge: String::new(),
                        website: String::new(),
                        signing_key: FINGERPRINT.to_owned(),
                    },
                    &[],
                )
                .expect("store repository");
            store
                .insert_installed(&installed("dev.example.alpha"))
                .expect("record first installation");
            inspected = store
                .find_repository(INDEX_URL)
                .expect("find repository")
                .expect("repository exists");
        }

        let holder = Connection::open(&database).expect("open holder connection");
        holder
            .execute_batch("BEGIN IMMEDIATE;")
            .expect("hold write lock");
        let (blocked_tx, blocked_rx) = std::sync::mpsc::channel::<()>();
        let mut remover = Store::open(&database).expect("open remover database");
        remover
            .connection
            .busy_handler(Some(move |_| {
                let _ = blocked_tx.send(());
                true
            }))
            .expect("install busy handler");
        let remover_thread = std::thread::spawn(move || {
            remover.remove_repository_if_unchanged_within_approved_count(&inspected, Some(1))
        });
        blocked_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("remover reached delete-lock acquisition");

        holder
            .execute(
                "INSERT INTO installed_extensions \
                 (package, version_code, version_name, jar_path, signer_fingerprint, \
                  extension_lib, origin_index_url) \
                 VALUES (?1, 1, '1.6.1', ?2, ?3, '1.6', ?4)",
                params![
                    "dev.example.beta",
                    "/extensions/dev.example.beta.jar",
                    FINGERPRINT,
                    INDEX_URL
                ],
            )
            .expect("insert concurrent install");
        holder.execute_batch("COMMIT;").expect("release write lock");

        let kept = remover_thread
            .join()
            .expect("remover thread finishes")
            .expect("removal recounts inside the delete transaction");
        assert_eq!(kept, 2);
        let store = Store::open(&database).expect("reopen database");
        assert!(
            store
                .find_repository(INDEX_URL)
                .expect("find repository")
                .is_some(),
            "repository was removed despite growth past the approved count"
        );
        assert_eq!(
            store
                .installed_count_for_index_url(INDEX_URL)
                .expect("installed count"),
            2
        );
    }
}
