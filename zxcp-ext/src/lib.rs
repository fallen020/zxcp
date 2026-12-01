// SPDX-License-Identifier: GPL-3.0-or-later

//! Repository index fetching, parsing, metadata storage, and fingerprint trust.

#![deny(missing_docs)]

pub mod error;
pub mod index;
pub mod repository;
pub mod store;

pub use error::{Error, Result};
pub use repository::{ExtensionSummary, LoadedRepository, load_repository, resolve_index_url};
pub use store::{Repository, SourceRecord, Store};
