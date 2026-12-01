// SPDX-License-Identifier: GPL-3.0-or-later

//! Index URL resolution, remote index loading, and repository metadata assembly.

use std::{sync::LazyLock, time::Duration};

use ureq::Agent;

use crate::{
    error::{Error, Result},
    index::{
        Extension, MAX_INDEX_BYTES, decode_extension_list, decode_index, extension_language,
        read_capped,
    },
    store::{Repository, SourceRecord},
};

const INDEX_FILE: &str = "index.pb";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const READ_TIMEOUT: Duration = Duration::from_secs(5);
const GLOBAL_TIMEOUT: Duration = Duration::from_secs(30);

static AGENT: LazyLock<Agent> = LazyLock::new(|| {
    let config = Agent::config_builder()
        .timeout_connect(Some(CONNECT_TIMEOUT))
        .timeout_per_read(Some(READ_TIMEOUT))
        .timeout_global(Some(GLOBAL_TIMEOUT))
        .build();
    Agent::new_with_config(config)
});

/// An extension as published in an index, after deriving its language.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExtensionSummary {
    /// Stable package identifier.
    pub package: String,
    /// Human-readable extension name.
    pub name: String,
    /// Published JAR artifact URL, when the index supplies one.
    pub jar_url: Option<String>,
    /// Single shared source language, or `all` when sources differ.
    pub language: String,
    /// Sources provided by this extension.
    pub sources: Vec<SourceRecord>,
}

/// A fetched index together with the repository metadata it declares.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LoadedRepository {
    /// Repository metadata to store.
    pub repository: Repository,
    /// Extensions published by the index.
    pub extensions: Vec<ExtensionSummary>,
}

impl LoadedRepository {
    /// Flattens all extension sources into storage rows.
    pub fn sources(&self) -> Vec<SourceRecord> {
        self.extensions
            .iter()
            .flat_map(|extension| extension.sources.iter().cloned())
            .collect()
    }
}

/// Resolves a published base URL to its index URL.
///
/// Inputs already ending in `.pb` are used unchanged. Other inputs get `/index.pb` appended to the
/// path only; a query string or fragment is preserved after the resolved path.
///
/// # Errors
///
/// Returns [`Error::Fetch`] when the input has no path.
pub fn resolve_index_url(input: &str) -> Result<String> {
    let trimmed = input.trim();
    let split_at = trimmed.find(['?', '#']).unwrap_or(trimmed.len());
    let (path, suffix) = trimmed.split_at(split_at);
    let path = path.trim_end_matches('/');
    if path.is_empty() {
        return Err(Error::Fetch {
            url: input.to_owned(),
            detail: "empty repository URL".to_owned(),
        });
    }
    let resolved = if path.ends_with(".pb") {
        path.to_owned()
    } else {
        format!("{path}/{INDEX_FILE}")
    };
    Ok(format!("{resolved}{suffix}"))
}

/// Fetches and decodes an index, including a second fetch when field 102 is used.
///
/// Nothing is stored here. The caller decides whether to persist the returned data.
///
/// When `pinned_fingerprint` is present it is compared immediately after decoding, before any
/// second fetch, so a fingerprint change is reported even if the extension list is unreachable.
///
/// # Errors
///
/// Returns [`Error::Fetch`] or [`Error::HttpStatus`] for transport failures,
/// [`Error::InvalidIndex`] for a malformed index, [`Error::InvalidExtensionList`] when the
/// separately published list cannot be decoded, [`Error::BothExtensionSources`] when the index
/// sets both extension source fields, and [`Error::FingerprintChanged`] on a changed fingerprint.
pub fn load_repository(
    index_url: &str,
    pinned_fingerprint: Option<&str>,
) -> Result<LoadedRepository> {
    let index = decode_index(&fetch_bytes(index_url)?)?;
    if let Some(pinned) = pinned_fingerprint
        && index.signing_key != pinned
    {
        return Err(Error::FingerprintChanged {
            pinned: pinned.to_owned(),
            actual: index.signing_key.clone(),
        });
    }
    let extensions = if let Some(list_url) = index.extension_list_url {
        decode_extension_list(&fetch_bytes(&list_url)?)?.extensions
    } else if let Some(list) = index.extension_list {
        list.extensions
    } else {
        Vec::new()
    };

    let repository = Repository {
        name: index.name,
        index_url: index_url.to_owned(),
        badge: index.badge_label,
        website: index
            .contact
            .as_ref()
            .map_or_else(String::new, |contact| contact.website.clone()),
        signing_key: index.signing_key,
    };

    Ok(LoadedRepository {
        repository,
        extensions: extensions.iter().map(extension_summary).collect(),
    })
}

fn extension_summary(extension: &Extension) -> ExtensionSummary {
    ExtensionSummary {
        package: extension.package_name.clone(),
        name: extension.name.clone(),
        jar_url: extension
            .resources
            .as_ref()
            .and_then(|resources| resources.jar_url.clone()),
        language: extension_language(extension),
        sources: extension
            .sources
            .iter()
            .map(|source| SourceRecord {
                package: extension.package_name.clone(),
                source_id: source.id,
                name: source.name.clone(),
                language: source.language.clone(),
                base_url: source.home_url.clone(),
            })
            .collect(),
    }
}

fn fetch_bytes(url: &str) -> Result<Vec<u8>> {
    let mut response = AGENT
        .get(url)
        .call()
        .map_err(|error| fetch_error(url, error.to_string()))?;
    let status = response.status().as_u16();
    if status >= 400 {
        return Err(Error::HttpStatus {
            url: url.to_owned(),
            status,
        });
    }
    let bytes = read_capped(response.body_mut().as_reader(), MAX_INDEX_BYTES)
        .map_err(|error| fetch_error(url, error.to_string()))?;
    Ok(bytes)
}

fn fetch_error(url: &str, detail: String) -> Error {
    Error::Fetch {
        url: url.to_owned(),
        detail,
    }
}
