// SPDX-License-Identifier: GPL-3.0-or-later

//! Embedded SQLite migrations and repository metadata storage.

use std::{collections::HashMap, path::Path};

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
}

impl Store {
    /// Opens the database at `path` and applies any pending migrations.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Database`] if the file cannot be opened or [`Error::Migration`] if the
    /// embedded schema cannot be applied. Calling this twice on the same path is safe.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let mut connection = Connection::open(path)?;
        connection.create_scalar_function(
            LOWER_FUNCTION,
            1,
            FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
            |context| Ok(context.get::<String>(0)?.to_lowercase()),
        )?;
        connection.pragma_update(None, "foreign_keys", "ON")?;
        MIGRATIONS.to_latest(&mut connection)?;
        let mut store = Self { connection };
        store.reconcile_installed()?;
        Ok(store)
    }

    fn reconcile_installed(&mut self) -> Result<()> {
        let stale: Vec<String> = {
            let mut statement = self.connection.prepare(
                "SELECT package, jar_path FROM installed_extensions
                 WHERE jar_path IS NOT NULL AND jar_path <> ''",
            )?;
            let rows = statement
                .query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            rows.into_iter()
                .filter(|(_, path)| !Path::new(path).exists())
                .map(|(package, _)| package)
                .collect()
        };
        if stale.is_empty() {
            return Ok(());
        }
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        for package in &stale {
            transaction.execute(
                "DELETE FROM installed_extensions WHERE package = ?1",
                params![package],
            )?;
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
        self.store_repository(repository, sources, None)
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
        self.store_repository(repository, sources, Some(extensions))
    }

    fn store_repository(
        &mut self,
        repository: &Repository,
        sources: &[SourceRecord],
        extensions: Option<&[ExtensionRecord]>,
    ) -> Result<()> {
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

        let repo_id = match existing {
            Some((id, pinned)) if pinned == repository.signing_key => {
                transaction.execute(
                    "UPDATE repos SET name = ?2, badge = ?3, website = ?4 WHERE id = ?1",
                    params![id, repository.name, repository.badge, repository.website],
                )?;
                transaction.execute("DELETE FROM sources WHERE repo_id = ?1", params![id])?;
                id
            }
            Some((_, pinned)) => {
                return Err(Error::FingerprintChanged {
                    pinned,
                    actual: repository.signing_key.clone(),
                });
            }
            None => {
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
        Ok(())
    }

    /// Confirms a new signing fingerprint and replaces the repository's index rows together.
    ///
    /// The pin and the source and extension rows change in one transaction, so a failed write
    /// leaves the old pin and the old index intact.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidIndex`] or [`Error::TrustConfirmationRequired`] for an unusable
    /// fingerprint, [`Error::RepositoryNotFound`] for an unknown index URL, or [`Error::Database`]
    /// when a statement fails.
    pub fn confirm_key_and_store(
        &mut self,
        repository: &Repository,
        sources: &[SourceRecord],
        extensions: &[ExtensionRecord],
        fingerprint: &str,
    ) -> Result<()> {
        validate_signing_key(fingerprint)?;
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let existing: Option<i64> = transaction
            .query_row(
                "SELECT id FROM repos WHERE index_url = ?1",
                params![repository.index_url],
                |row| row.get(0),
            )
            .optional()?;
        let repo_id = match existing {
            Some(id) => {
                transaction.execute(
                    "UPDATE repos SET name = ?2, badge = ?3, website = ?4, signing_key = ?5
                     WHERE id = ?1",
                    params![
                        id,
                        repository.name,
                        repository.badge,
                        repository.website,
                        fingerprint
                    ],
                )?;
                id
            }
            None => {
                return Err(Error::RepositoryNotFound {
                    url: repository.index_url.clone(),
                });
            }
        };
        write_index_rows(&transaction, repo_id, sources, Some(extensions))?;
        transaction.commit()?;
        Ok(())
    }

    /// Lists stored repositories ordered by name.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Database`] when the query fails.
    pub fn list_repositories(&self) -> Result<Vec<Repository>> {
        let mut statement = self.connection.prepare(
            "SELECT name, index_url, badge, website, signing_key FROM repos ORDER BY name",
        )?;
        let rows = statement.query_map([], repository_from_row)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Error::from)
    }

    /// Finds the repository stored for an index URL.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Database`] when the query fails.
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
    ///
    /// # Errors
    ///
    /// Returns [`Error::Database`] when the query fails.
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
    ///
    /// # Errors
    ///
    /// Returns [`Error::Database`] when the query fails.
    pub fn list_indexed_by_repository(&self, index_url: &str) -> Result<Vec<ExtensionRecord>> {
        let mut statement = self.connection.prepare(
            "SELECT e.package, e.name, e.version_code, e.version_name, e.extension_lib, e.jar_url
             FROM index_extensions e JOIN repos r ON r.id = e.repo_id
             WHERE r.index_url = ?1 ORDER BY e.package",
        )?;
        let rows = statement.query_map(params![index_url], |row| {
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

    /// Counts installed extensions that come from the repository with `name`.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Database`] when the query fails.
    pub fn installed_count_for_repository(&self, name: &str) -> Result<usize> {
        let count: i64 = self.connection.query_row(
            "SELECT COUNT(*) FROM installed_extensions i
             JOIN index_extensions e ON e.package = i.package
             JOIN repos r ON r.id = e.repo_id
             WHERE r.name = ?1",
            params![name],
            |row| row.get(0),
        )?;
        Ok(usize::try_from(count).unwrap_or_default())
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
        let matches = self.repositories_by_name(name)?;
        if matches.is_empty() {
            return Err(Error::RepositoryNotFound {
                url: name.to_owned(),
            });
        }
        if matches.len() > 1 {
            return Err(Error::AmbiguousRepositoryName {
                name: name.to_owned(),
            });
        }
        self.connection
            .execute("DELETE FROM repos WHERE name = ?1", params![name])?;
        Ok(())
    }

    /// Lists the sources stored for an index URL.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Database`] when the query fails.
    pub fn list_sources(&self, index_url: &str) -> Result<Vec<SourceRecord>> {
        let mut statement = self.connection.prepare(
            "SELECT s.package, s.source_id, s.name, s.language, s.base_url
             FROM sources s JOIN repos r ON r.id = s.repo_id
             WHERE r.index_url = ?1
             ORDER BY s.package, s.source_id",
        )?;
        let rows = statement.query_map(params![index_url], |row| {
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

    /// Records whether a package is installed, for use in browse results.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Database`] when the statement fails.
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
    ///
    /// # Errors
    ///
    /// Returns [`Error::Database`] when the query fails.
    pub fn find_installed(&self, package: &str) -> Result<Option<InstalledExtension>> {
        self.connection
            .query_row(
                "SELECT package, version_code, version_name, jar_path, signer_fingerprint,
                        extension_lib
                 FROM installed_extensions WHERE package = ?1",
                params![package],
                installed_from_row,
            )
            .optional()
            .map_err(Error::from)
    }

    /// Records an installation and confirms the signer fingerprint for its repository.
    ///
    /// Replacing an earlier version of the same package keeps one installed row. The repository
    /// fingerprint is updated so an accepted identity stays trusted on later operations.
    ///
    /// # Errors
    ///
    /// Returns [`Error::TrustConfirmationRequired`] or [`Error::InvalidIndex`] for an unusable
    /// fingerprint, [`Error::RepositoryNotFound`] for an unknown repository, or [`Error::Database`]
    /// on a failed statement.
    pub fn record_install(
        &mut self,
        installed: &InstalledExtension,
        index_url: &str,
    ) -> Result<()> {
        self.insert_installed(installed)?;
        self.confirm_signing_key(index_url, &installed.signer_fingerprint)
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
                (package, version_code, version_name, jar_path, signer_fingerprint, extension_lib)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                installed.package,
                installed.version_code,
                installed.version_name,
                installed.jar_path,
                installed.signer_fingerprint,
                installed.extension_lib
            ],
        )?;
        Ok(())
    }

    /// Removes the installed row for a package.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Database`] when the statement fails.
    pub fn remove_installed(&self, package: &str) -> Result<()> {
        self.connection.execute(
            "DELETE FROM installed_extensions WHERE package = ?1",
            params![package],
        )?;
        Ok(())
    }

    /// Confirms a signer fingerprint for the repository at `index_url`.
    ///
    /// # Errors
    ///
    /// Returns [`Error::TrustConfirmationRequired`] or [`Error::InvalidIndex`] for an unusable
    /// fingerprint, [`Error::RepositoryNotFound`] for an unknown repository, or [`Error::Database`]
    /// on a failed statement.
    pub fn confirm_signing_key(&self, index_url: &str, fingerprint: &str) -> Result<()> {
        validate_signing_key(fingerprint)?;
        let updated = self.connection.execute(
            "UPDATE repos SET signing_key = ?2 WHERE index_url = ?1",
            params![index_url, fingerprint],
        )?;
        if updated == 0 {
            return Err(Error::RepositoryNotFound {
                url: index_url.to_owned(),
            });
        }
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
    ///
    /// # Errors
    ///
    /// Returns [`Error::Database`] when the query fails.
    pub fn list_installed(&self) -> Result<Vec<InstalledExtension>> {
        let mut statement = self.connection.prepare(
            "SELECT package, version_code, version_name, jar_path, signer_fingerprint, extension_lib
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
        let mut sources_by_repo: HashMap<String, Vec<SourceRecord>> = HashMap::new();
        for row in rows {
            let (mut extension, extension_lib, jar_url, index_url) = row?;
            let sources = if let Some(sources) = sources_by_repo.get(&index_url) {
                sources
            } else {
                let sources = self.list_sources(&index_url)?;
                sources_by_repo.entry(index_url).or_insert(sources)
            };
            extension.sources = sources
                .iter()
                .filter(|source| source.package == extension.package)
                .cloned()
                .collect();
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
        self.connection.execute(
            "INSERT INTO queue (chapter_url, manga_url, source, state, source_id, jar_path)
             VALUES (?1, ?2, ?3, 'queued', ?4, ?5)",
            params![chapter_url, manga_url, source, source_id, jar_path],
        )?;
        Ok(self.connection.last_insert_rowid())
    }

    /// Marks a queued job as downloading and records its staging directory.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Database`] when a statement fails.
    pub fn mark_job_downloading(&self, job_id: i64, staging_path: &str) -> Result<()> {
        self.connection.execute(
            "UPDATE queue SET state = 'downloading', attempts = attempts + 1 WHERE id = ?1",
            params![job_id],
        )?;
        self.connection.execute(
            "INSERT INTO downloads (job_id, staging_path) VALUES (?1, ?2)
             ON CONFLICT(job_id) DO UPDATE SET staging_path = excluded.staging_path,
                 error = NULL",
            params![job_id, staging_path],
        )?;
        Ok(())
    }

    /// Records a successful download with its final page counts.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Database`] when a statement fails.
    pub fn finish_job(
        &self,
        job_id: i64,
        staging_path: &str,
        total_pages: i64,
        downloaded_pages: i64,
    ) -> Result<()> {
        self.record_job_result(
            job_id,
            "downloaded",
            staging_path,
            total_pages,
            downloaded_pages,
            None,
        )
    }

    /// Records a failed download with the page counts reached before the failure.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Database`] when a statement fails.
    pub fn fail_job(
        &self,
        job_id: i64,
        staging_path: &str,
        total_pages: i64,
        downloaded_pages: i64,
        error: &str,
    ) -> Result<()> {
        self.record_job_result(
            job_id,
            "error",
            staging_path,
            total_pages,
            downloaded_pages,
            Some(error),
        )
    }

    fn record_job_result(
        &self,
        job_id: i64,
        state: &str,
        staging_path: &str,
        total_pages: i64,
        downloaded_pages: i64,
        error: Option<&str>,
    ) -> Result<()> {
        self.connection.execute(
            "UPDATE queue SET state = ?2 WHERE id = ?1",
            params![job_id, state],
        )?;
        self.connection.execute(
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
    }

    /// Reads one queued job with its persisted download details.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Database`] when the query fails.
    pub fn find_job(&self, job_id: i64) -> Result<Option<DownloadJob>> {
        let query = format!("{JOB_SELECT} WHERE q.id = ?1");
        self.connection
            .query_row(&query, params![job_id], job_from_row)
            .optional()
            .map_err(Error::from)
    }

    /// Lists every job that has not reached a terminal state, in queue order.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Database`] when the query fails.
    pub fn find_unfinished_jobs(&self) -> Result<Vec<DownloadJob>> {
        let query = format!("{JOB_SELECT} {UNFINISHED_JOBS} ORDER BY q.id");
        let mut statement = self.connection.prepare(&query)?;
        let rows = statement.query_map([], job_from_row)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Error::from)
    }

    /// Finds the unfinished job for one Chapter URL and Source name.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Database`] when the query fails.
    pub fn find_unfinished_job(
        &self,
        chapter_url: &str,
        source: &str,
    ) -> Result<Option<DownloadJob>> {
        let query =
            format!("{JOB_SELECT} {UNFINISHED_JOBS} AND q.chapter_url = ?1 AND q.source = ?2");
        self.connection
            .query_row(&query, params![chapter_url, source], job_from_row)
            .optional()
            .map_err(Error::from)
    }

    /// Finds the unfinished job for one Chapter and Source identity.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Database`] when the query fails.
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
    ///
    /// # Errors
    ///
    /// Returns [`Error::Database`] when the query fails.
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
    })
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
