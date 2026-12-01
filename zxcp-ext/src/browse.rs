// SPDX-License-Identifier: GPL-3.0-or-later

//! Browse results assembled from stored index extensions.

use zxcp_core::SUPPORTED_EXTENSION_LIB_VERSIONS;

use crate::store::SourceRecord;

/// One extension as shown by a browse command.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BrowseExtension {
    /// Repository that published this extension.
    pub repository: String,
    /// Stable package identifier.
    pub package: String,
    /// Human-readable extension name.
    pub name: String,
    /// Monotonic extension version code.
    pub version_code: i64,
    /// Display version string.
    pub version_name: String,
    /// Single shared source language, or `all` when sources differ.
    pub language: String,
    /// Badge published with the repository.
    pub badge: String,
    /// Sources provided by this extension.
    pub sources: Vec<SourceRecord>,
    /// Whether the extension is installed.
    pub installed: bool,
    /// Whether this build can use the extension.
    pub supported: bool,
    /// Why the extension cannot be used, when it is unsupported.
    pub unsupported_reason: Option<String>,
}

/// Returns the reason an extension cannot be used, or `None` when it is supported.
pub(crate) fn unsupported_reason(jar_url: Option<&str>, extension_lib: &str) -> Option<String> {
    let mut reasons = Vec::new();
    if jar_url.is_none_or(str::is_empty) {
        reasons.push("no JAR published, unsupported in v1".to_owned());
    }
    if !library_version_supported(extension_lib) {
        let supported: Vec<_> = SUPPORTED_EXTENSION_LIB_VERSIONS
            .iter()
            .map(|minor| format!("1.{minor}"))
            .collect();
        reasons.push(format!(
            "extension library version {extension_lib} is not supported (supported: {})",
            supported.join(", ")
        ));
    }
    if reasons.is_empty() {
        None
    } else {
        Some(reasons.join("; "))
    }
}

fn library_version_supported(extension_lib: &str) -> bool {
    let mut parts = extension_lib.split('.');
    let (Some(major), Some(minor), None) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    let (Ok(major), Ok(minor)) = (major.parse::<u32>(), minor.parse::<u32>()) else {
        return false;
    };
    major == 1 && SUPPORTED_EXTENSION_LIB_VERSIONS.contains(&minor)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_a_supported_library_version_with_a_jar() {
        assert_eq!(
            unsupported_reason(Some("https://a.test/x.jar"), "1.6"),
            None
        );
    }

    #[test]
    fn flags_a_version_outside_the_supported_set() {
        let reason = unsupported_reason(Some("https://a.test/x.jar"), "2.0")
            .expect("an unsupported version has a reason");

        assert!(reason.contains("2.0"), "{reason}");
        assert!(reason.contains("supported:"), "{reason}");
    }

    #[test]
    fn rejects_a_malformed_library_version() {
        assert!(unsupported_reason(Some("https://a.test/x.jar"), "1").is_some());
    }
}
