// SPDX-License-Identifier: GPL-3.0-or-later

//! V2 repository index types and byte decoders.
//!
//! The wire schema uses field numbers 1 through 5 for repository metadata, 101 and 102 for the
//! inline extension list and its URL, and 501 for a published JAR artifact URL. Field numbers are
//! part of the format, so the Rust field names are decoupled from them by the `prost` attributes.

use std::{
    borrow::Cow,
    io::{self, Read},
};

use flate2::read::GzDecoder;
use prost::Message;

use crate::error::{Error, Result};

const GZIP_MAGIC: [u8; 2] = [0x1f, 0x8b];
const UNKNOWN_LANGUAGE: &str = "all";

/// Maximum bytes accepted from a fetched index or extension list, before or after decompression.
pub const MAX_INDEX_BYTES: u64 = 8 * 1024 * 1024;

/// Fingerprint value used by an index that publishes no key.
pub const NO_SIGNING_KEY: &str = "NO_SIGNING_KEY";

/// Repository metadata and either an inline extension list or the URL of one.
#[derive(Clone, PartialEq, prost::Message)]
pub struct Index {
    /// Human-readable repository name.
    #[prost(string, tag = "1")]
    pub name: String,
    /// Short badge shown with the repository name.
    #[prost(string, tag = "2")]
    pub badge_label: String,
    /// Fingerprint pinned by this index.
    #[prost(string, tag = "3")]
    pub signing_key: String,
    /// Contact details published with the index.
    #[prost(message, optional, tag = "4")]
    pub contact: Option<Contact>,
    /// Inline extension list, carried on field 101.
    #[prost(message, optional, tag = "101")]
    pub extension_list: Option<ExtensionList>,
    /// URL of a separately published extension list, carried on field 102.
    #[prost(string, optional, tag = "102")]
    pub extension_list_url: Option<String>,
    /// Repository icon URL, carried on field 5 by the index generator.
    #[prost(string, optional, tag = "5")]
    pub icon_url: Option<String>,
}

/// Contact details embedded in an index.
#[derive(Clone, PartialEq, prost::Message)]
pub struct Contact {
    /// Repository website.
    #[prost(string, tag = "1")]
    pub website: String,
    /// Optional chat invitation.
    #[prost(string, optional, tag = "2")]
    pub discord: Option<String>,
}

/// A collection of extensions, used both inline and in the second fetched file.
#[derive(Clone, PartialEq, prost::Message)]
pub struct ExtensionList {
    /// The extensions published by the repository.
    #[prost(message, repeated, tag = "1")]
    pub extensions: Vec<Extension>,
}

/// One published extension.
#[derive(Clone, PartialEq, prost::Message)]
pub struct Extension {
    /// Human-readable extension name.
    #[prost(string, tag = "1")]
    pub name: String,
    /// Stable package identifier.
    #[prost(string, tag = "2")]
    pub package_name: String,
    /// Artifact URLs for the extension.
    #[prost(message, optional, tag = "3")]
    pub resources: Option<Resources>,
    /// Extension library version string.
    #[prost(string, tag = "4")]
    pub extension_lib: String,
    /// Monotonic extension version code.
    #[prost(int64, tag = "5")]
    pub version_code: i64,
    /// Display version string.
    #[prost(string, tag = "6")]
    pub version_name: String,
    /// Content warning code from the index schema.
    #[prost(int32, tag = "7")]
    pub content_warning: i32,
    /// Sources provided by the extension.
    #[prost(message, repeated, tag = "8")]
    pub sources: Vec<Source>,
}

/// Artifact URLs for an extension.
#[derive(Clone, PartialEq, prost::Message)]
pub struct Resources {
    /// Legacy packaged artifact URL.
    #[prost(string, tag = "1")]
    pub apk_url: String,
    /// Icon URL.
    #[prost(string, tag = "2")]
    pub icon_url: String,
    /// Published JAR artifact URL on field 501.
    #[prost(string, optional, tag = "501")]
    pub jar_url: Option<String>,
}

/// One source provided by an extension.
#[derive(Clone, PartialEq, prost::Message)]
pub struct Source {
    /// Source identifier, stored as a 64-bit integer.
    #[prost(int64, tag = "1")]
    pub id: i64,
    /// Human-readable source name.
    #[prost(string, tag = "2")]
    pub name: String,
    /// Language code for this source.
    #[prost(string, tag = "3")]
    pub language: String,
    /// Base URL used by the source.
    #[prost(string, tag = "4")]
    pub home_url: String,
    /// Alternate URLs for the source.
    #[prost(string, repeated, tag = "5")]
    pub mirror_urls: Vec<String>,
    /// Optional message published with the source.
    #[prost(string, optional, tag = "7")]
    pub message: Option<String>,
}

/// Returns the single language shared by every source, or `all` when they differ.
#[must_use]
pub fn extension_language(extension: &Extension) -> String {
    common_language(
        extension
            .sources
            .iter()
            .map(|source| source.language.as_str()),
    )
}

pub(crate) fn common_language<'a>(languages: impl IntoIterator<Item = &'a str>) -> String {
    let mut languages = languages.into_iter();
    let Some(first) = languages.next() else {
        return UNKNOWN_LANGUAGE.to_owned();
    };
    if languages.all(|language| language == first) {
        first.to_owned()
    } else {
        UNKNOWN_LANGUAGE.to_owned()
    }
}

/// Decodes an index from gzip-compressed or raw protobuf bytes.
///
/// # Errors
///
/// Returns [`Error::InvalidGzip`] for a broken gzip stream, [`Error::InvalidIndex`] when the bytes
/// do not decode as an index or the fingerprint is malformed, [`Error::MissingName`] when the name
/// is empty, [`Error::TrustConfirmationRequired`] for an unconfirmed fingerprint, and
/// [`Error::BothExtensionSources`] when both extension source fields are set.
pub fn decode_index(bytes: &[u8]) -> Result<Index> {
    let payload = payload(
        bytes,
        |detail| Error::InvalidGzip { detail },
        |detail| Error::InvalidIndex { detail },
    )?;
    let index = Index::decode(payload.as_ref()).map_err(|error| Error::InvalidIndex {
        detail: error.to_string(),
    })?;
    if index.name.is_empty() {
        return Err(Error::MissingName);
    }
    validate_signing_key(&index.signing_key)?;
    if index.extension_list.is_some() && index.extension_list_url.is_some() {
        return Err(Error::BothExtensionSources);
    }
    Ok(index)
}

/// Checks that a fingerprint is a 64-character lowercase hex value.
///
/// The `NO_SIGNING_KEY` sentinel needs explicit confirmation before it can be trusted.
///
/// # Errors
///
/// Returns [`Error::TrustConfirmationRequired`] for the sentinel or [`Error::InvalidIndex`] for
/// any other fingerprint that is not 64 lowercase hex characters.
pub fn validate_signing_key(key: &str) -> Result<()> {
    if key == NO_SIGNING_KEY {
        return Err(Error::TrustConfirmationRequired {
            detail: "no signing fingerprint was published".to_owned(),
            candidate: None,
        });
    }
    let is_lower_hex = key.len() == 64
        && key
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte));
    if !is_lower_hex {
        return Err(Error::InvalidIndex {
            detail: "signing fingerprint must be 64 lowercase hex characters".to_owned(),
        });
    }
    Ok(())
}

/// Decodes an extension list from gzip-compressed or raw protobuf bytes.
///
/// # Errors
///
/// Returns [`Error::InvalidGzip`] or [`Error::InvalidExtensionList`] when the bytes cannot be
/// read as a gzip protobuf extension list.
pub fn decode_extension_list(bytes: &[u8]) -> Result<ExtensionList> {
    let payload = payload(
        bytes,
        |detail| Error::InvalidGzip { detail },
        |detail| Error::InvalidExtensionList { detail },
    )?;
    ExtensionList::decode(payload.as_ref()).map_err(|error| Error::InvalidExtensionList {
        detail: error.to_string(),
    })
}

fn payload<G, S>(bytes: &[u8], gzip_error: G, size_error: S) -> Result<Cow<'_, [u8]>>
where
    G: FnOnce(String) -> Error,
    S: FnOnce(String) -> Error,
{
    if bytes.len() as u64 > MAX_INDEX_BYTES {
        return Err(size_error("input exceeds maximum size".to_owned()));
    }
    if !bytes.starts_with(&GZIP_MAGIC) {
        return Ok(Cow::Borrowed(bytes));
    }
    let output = read_capped(GzDecoder::new(bytes), MAX_INDEX_BYTES)
        .map_err(|error| gzip_error(error.to_string()))?;
    Ok(Cow::Owned(output))
}

/// Reads at most `max` bytes and fails if the reader has more data waiting.
pub(crate) fn read_capped<R: Read>(reader: R, max: u64) -> io::Result<Vec<u8>> {
    let mut limited = reader.take(max);
    let mut output = Vec::new();
    limited.read_to_end(&mut output)?;
    if limited.limit() == 0 {
        let mut extra = [0u8; 1];
        if limited.into_inner().read(&mut extra)? != 0 {
            return Err(io::Error::other("response exceeds maximum size"));
        }
    }
    Ok(output)
}
