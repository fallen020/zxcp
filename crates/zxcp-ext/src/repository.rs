// SPDX-License-Identifier: GPL-3.0-or-later

//! Index URL resolution, remote index loading, and repository metadata assembly.

use std::{fs::File, io::Write, path::Path, sync::LazyLock, time::Duration};

use ureq::Agent;

use crate::{
    error::{Error, Result, io_error},
    index::{
        Extension, Index, MAX_INDEX_BYTES, decode_extension_list, decode_index, extension_language,
        read_capped,
    },
    store::{ExtensionRecord, Repository, SourceRecord},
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
    /// Extension library version string.
    pub extension_lib: String,
    /// Monotonic extension version code.
    pub version_code: i64,
    /// Display version string.
    pub version_name: String,
    /// Published JAR artifact URL, when the index supplies one.
    pub jar_url: Option<String>,
    /// Single shared source language, or `all` when sources differ.
    pub language: String,
    /// Sources provided by this extension.
    pub sources: Vec<SourceRecord>,
}

impl From<&ExtensionSummary> for ExtensionRecord {
    fn from(summary: &ExtensionSummary) -> Self {
        Self {
            package: summary.package.clone(),
            name: summary.name.clone(),
            version_code: summary.version_code,
            version_name: summary.version_name.clone(),
            extension_lib: summary.extension_lib.clone(),
            jar_url: summary.jar_url.clone(),
        }
    }
}

/// Converts the extensions of a decoded index into summaries used by storage.
#[must_use]
pub fn extension_summaries(index: &Index) -> Vec<ExtensionSummary> {
    let extensions = index
        .extension_list
        .as_ref()
        .map_or(&[][..], |list| list.extensions.as_slice());
    extension_summaries_of(extensions)
}

fn extension_summaries_of(extensions: &[Extension]) -> Vec<ExtensionSummary> {
    extensions.iter().map(extension_summary).collect()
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
    #[must_use]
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
    let file = Path::new(path);
    let leading_dot_pb = file
        .file_name()
        .is_some_and(|name| name.to_str() == Some(".pb"));
    let resolved = if leading_dot_pb || file.extension().is_some_and(|extension| extension == "pb")
    {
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
    let index = load_index(index_url)?;
    if let Some(pinned) = pinned_fingerprint
        && index.signing_key != pinned
    {
        return Err(Error::FingerprintChanged {
            pinned: pinned.to_owned(),
            actual: index.signing_key.clone(),
        });
    }
    finish_loading_repository(index_url, index)
}

/// Fetches and decodes only the index document for a repository.
///
/// Splitting the load lets callers check a pinned fingerprint before the
/// separately published extension list is fetched.
///
/// # Errors
///
/// Returns the same errors as [`load_repository`] for the first fetch.
pub fn load_index(index_url: &str) -> Result<Index> {
    decode_index(&fetch_bytes(index_url)?)
}

/// Builds a loaded repository from a fetched index, fetching the separately
/// published extension list when the index names one.
///
/// # Errors
///
/// Returns [`Error::Fetch`] or [`Error::HttpStatus`] when the extension list
/// cannot be fetched, or [`Error::InvalidExtensionList`] when it cannot be
/// decoded.
pub fn finish_loading_repository(index_url: &str, index: Index) -> Result<LoadedRepository> {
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
        extensions: extension_summaries_of(&extensions),
    })
}

fn extension_summary(extension: &Extension) -> ExtensionSummary {
    ExtensionSummary {
        package: extension.package_name.clone(),
        name: extension.name.clone(),
        extension_lib: extension.extension_lib.clone(),
        version_code: extension.version_code,
        version_name: extension.version_name.clone(),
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

/// Downloads a JAR artifact into `destination`, reading at most `max` bytes.
///
/// The same connect, read, and global timeouts as index fetches apply. The destination is created
/// only after the complete response has been read within the limit.
///
/// # Errors
///
/// Returns [`Error::Download`] for a failed fetch and [`Error::InstallIo`] when the file cannot
/// be written.
pub(crate) fn download_jar(url: &str, destination: &Path, max: u64) -> Result<()> {
    let mut response = AGENT
        .get(url)
        .call()
        .map_err(|error| download_error(url, error.to_string()))?;
    let bytes = read_capped(response.body_mut().as_reader(), max)
        .map_err(|error| download_error(url, error.to_string()))?;
    let mut file = File::create(destination).map_err(|error| io_error(&error))?;
    file.write_all(&bytes).map_err(|error| io_error(&error))?;
    file.sync_all().map_err(|error| io_error(&error))
}

fn download_error(url: &str, detail: String) -> Error {
    Error::Download {
        url: url.to_owned(),
        detail,
    }
}

fn fetch_error(url: &str, detail: String) -> Error {
    Error::Fetch {
        url: url.to_owned(),
        detail,
    }
}

#[cfg(test)]
mod tests {
    use super::resolve_index_url;

    #[test]
    fn a_pb_path_with_a_query_is_kept_unchanged() {
        assert_eq!(
            resolve_index_url("https://example.test/repo/index.pb?ref=main").expect("resolve"),
            "https://example.test/repo/index.pb?ref=main"
        );
    }

    #[test]
    fn a_pb_path_with_a_fragment_is_kept_unchanged() {
        assert_eq!(
            resolve_index_url("https://example.test/repo/index.pb#latest").expect("resolve"),
            "https://example.test/repo/index.pb#latest"
        );
    }

    #[test]
    fn a_path_without_a_pb_extension_gets_the_index_file() {
        assert_eq!(
            resolve_index_url("https://example.test/repo/#latest").expect("resolve"),
            "https://example.test/repo/index.pb#latest"
        );
    }
}
