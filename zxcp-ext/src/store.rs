// SPDX-License-Identifier: GPL-3.0-or-later

//! Embedded SQLite migrations and repository metadata storage.

use std::path::Path;

use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params};
use rusqlite_migration::{M, Migrations};

use crate::{
    error::{Error, Result},
    index::validate_signing_key,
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
];
const MIGRATIONS: Migrations<'static> = Migrations::from_slice(MIGRATIONS_SLICE);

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
        connection.pragma_update(None, "foreign_keys", "ON")?;
        MIGRATIONS.to_latest(&mut connection)?;
        Ok(Self { connection })
    }

    /// Stores a repository and replaces its source rows.
    ///
    /// The fingerprint is pinned on first add. Re-adding the same index URL with a different
    /// fingerprint fails before any row is written.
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

        for source in sources {
            transaction.execute(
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
