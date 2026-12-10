// SPDX-License-Identifier: GPL-3.0-or-later

//! Repository index fetching, parsing, metadata storage, and fingerprint trust.

#![deny(missing_docs)]

pub mod browse;
pub mod error;
pub mod index;
pub mod install;
pub mod repository;
pub mod store;
pub mod update;

pub use browse::BrowseExtension;
pub use error::{Error, Result};
pub use repository::{
    ExtensionSummary, LoadedRepository, extension_summaries, finish_loading_repository, load_index,
    load_repository, resolve_index_url,
};
pub use store::{ExtensionRecord, Repository, SourceRecord, Store};
pub use update::{can_update, parse_library_version};
