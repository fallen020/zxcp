// SPDX-License-Identifier: GPL-3.0-or-later

//! Errors raised while fetching, decoding, storing, or trusting a repository index.

use thiserror::Error;

/// A failure in repository handling.
#[derive(Debug, Error)]
pub enum Error {
    /// The index could not be fetched from its URL.
    #[error("cannot fetch {url}: {detail}")]
    Fetch {
        /// The URL that was requested.
        url: String,
        /// The transport error text.
        detail: String,
    },

    /// The server answered with a failure status.
    #[error("cannot fetch {url}: HTTP {status}")]
    HttpStatus {
        /// The URL that was requested.
        url: String,
        /// The HTTP status code.
        status: u16,
    },

    /// The bytes were neither a gzip stream nor a protobuf index.
    #[error("index is not a valid gzip protobuf stream: {detail}")]
    InvalidIndex {
        /// Why decoding failed.
        detail: String,
    },

    /// The extension list bytes could not be decoded.
    #[error("extension list is not a valid gzip protobuf stream: {detail}")]
    InvalidExtensionList {
        /// Why decoding failed.
        detail: String,
    },

    /// A gzip stream ended before it was complete.
    #[error("gzip stream is truncated or corrupt: {detail}")]
    InvalidGzip {
        /// Why decompression failed.
        detail: String,
    },

    /// The decoded index had no name, so it is not a usable repository.
    #[error("index has no repository name")]
    MissingName,

    /// The index sets both the inline extension list and its URL; the format allows only one.
    #[error("index sets both an inline extension list and an extension list URL")]
    BothExtensionSources,

    /// The index now reports a different fingerprint than the stored one.
    #[error("fingerprint changed from {pinned} to {actual}; confirmation required")]
    FingerprintChanged {
        /// The fingerprint captured on first add.
        pinned: String,
        /// The fingerprint reported by the later fetch.
        actual: String,
    },

    /// A signing identity needs confirmation before use.
    #[error("fingerprint confirmation required: {detail}")]
    TrustConfirmationRequired {
        /// Why confirmation is required.
        detail: String,
        /// The signer digest awaiting confirmation, when one is known.
        candidate: Option<String>,
    },

    /// Several repositories publish the same package, so its trust root is ambiguous.
    #[error("package {package} is published by multiple repositories: {repositories}")]
    AmbiguousPackage {
        /// The package that was requested.
        package: String,
        /// Repository names and index URLs joined for display.
        repositories: String,
    },

    /// No stored index lists the requested package.
    #[error("extension not found: {package}")]
    NotFound {
        /// The package that was requested.
        package: String,
    },

    /// No stored repository matches the requested index URL.
    #[error("repository not found: {url}")]
    RepositoryNotFound {
        /// The index URL that was requested.
        url: String,
    },

    /// The registration at an index URL changed after it was inspected for removal.
    #[error("repository at {url} changed since it was inspected; nothing was removed")]
    RepositoryChanged {
        /// The index URL whose registration changed.
        url: String,
    },

    /// Several repositories share the name used to select one for removal.
    #[error("multiple repositories are named {name}")]
    AmbiguousRepositoryName {
        /// The name that matched more than one repository.
        name: String,
    },

    /// The index publishes no JAR artifact for the extension.
    #[error("no JAR published, unsupported in v1")]
    NoJarPublished,

    /// The indexed Extension Library Version cannot be loaded by this build.
    #[error("extension library version {version} is not supported")]
    UnsupportedLibraryVersion {
        /// The version declared by the index.
        version: String,
    },

    /// An extension library version is not a numeric `major.minor` pair.
    #[error("invalid extension library version: {version}")]
    InvalidLibraryVersion {
        /// The value that could not be parsed.
        version: String,
    },

    /// The JAR artifact could not be downloaded.
    #[error("cannot download {url}: {detail}")]
    Download {
        /// The artifact URL that was requested.
        url: String,
        /// The transport error text.
        detail: String,
    },

    /// The artifact has no verified signer.
    #[error("JAR has no verified signer")]
    UnsignedJar,

    /// An artifact could not be staged or published on disk.
    #[error("cannot stage or publish JAR: {detail}")]
    InstallIo {
        /// Why the filesystem operation failed.
        detail: String,
    },

    /// The store file exists but is empty, truncated, or not a readable database.
    #[error("store file is damaged: {path}: {detail}")]
    DamagedStore {
        /// Path of the store file that could not be opened.
        path: String,
        /// Why the file was refused.
        detail: String,
    },

    /// Another connection is using the store, so it cannot be opened right now.
    #[error("store is busy: {path}: {detail}; wait or retry later")]
    StoreBusy {
        /// Path of the store file that could not be opened.
        path: String,
        /// Why the file was refused.
        detail: String,
    },

    /// A queued job is already claimed by another run.
    #[error("job {id} is already being processed by another run; wait or retry later")]
    JobAlreadyClaimed {
        /// Identifier of the claimed job.
        id: i64,
    },

    /// No queued job has the requested identifier.
    #[error("job {id} does not exist")]
    JobNotFound {
        /// Identifier that was requested.
        id: i64,
    },

    /// A job already reached a finished state and cannot be claimed again.
    #[error("job {id} is already finished and cannot be claimed again")]
    JobAlreadyFinished {
        /// Identifier of the finished job.
        id: i64,
    },

    /// A job result was not recorded because the caller no longer holds its claim.
    #[error("job {id} result was not recorded because this run no longer holds the claim on it")]
    JobClaimLost {
        /// Identifier of the job whose claim was lost.
        id: i64,
    },

    /// A SQLite operation failed.
    #[error("database error: {0}")]
    Database(#[from] rusqlite::Error),

    /// An embedded migration failed.
    #[error("database migration error: {0}")]
    Migration(#[from] rusqlite_migration::Error),
}

/// Converts a filesystem failure into an installation error.
pub(crate) fn io_error(error: &std::io::Error) -> Error {
    Error::InstallIo {
        detail: error.to_string(),
    }
}

/// The result type used by this crate.
pub type Result<T> = std::result::Result<T, Error>;
