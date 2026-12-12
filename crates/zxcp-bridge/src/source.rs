// SPDX-License-Identifier: GPL-3.0-or-later

//! Values exchanged with the JVM host for sources, series, chapters, and pages.

use serde::{Deserialize, Serialize};

/// A filter value supplied for one source search.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchFilter {
    /// Name of the filter published by the source.
    pub name: String,
    /// Value to apply, carried as text on the wire.
    pub value: String,
    /// Sort direction for a sort filter; omitted on the wire when not supplied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ascending: Option<bool>,
}

/// One sort choice published by a source filter.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SortSelection {
    /// Index of the chosen sort value.
    pub index: i32,
    /// Whether the chosen order runs ascending.
    pub ascending: bool,
}

/// One filter definition published by a source, with its current default state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum FilterDefinition {
    /// Structural heading with no value.
    Header {
        /// Heading text.
        name: String,
    },
    /// Structural separator with no value.
    Separator {
        /// Separator text, empty by default.
        name: String,
    },
    /// Free-text filter.
    Text {
        /// Filter name.
        name: String,
        /// Current text value.
        value: String,
    },
    /// Filter choosing one value from a list.
    Select {
        /// Filter name.
        name: String,
        /// Values the user can choose.
        values: Vec<String>,
        /// Index of the current value.
        value: i32,
    },
    /// Boolean filter.
    CheckBox {
        /// Filter name.
        name: String,
        /// Current value.
        value: bool,
    },
    /// Three-state filter value.
    TriState {
        /// Filter name.
        name: String,
        /// Current state code.
        value: i32,
    },
    /// Filter choosing a sort order and direction.
    Sort {
        /// Filter name.
        name: String,
        /// Sort values the user can choose.
        values: Vec<String>,
        /// Current choice and direction.
        value: SortSelection,
    },
    /// Group of related filters under one heading.
    Group {
        /// Group name.
        name: String,
        /// Nested filter definitions.
        filters: Vec<FilterDefinition>,
    },
    /// A filter kind this host does not render or apply.
    Unsupported {
        /// Filter name.
        name: String,
    },
}

/// One preference definition recorded from a source preference screen.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PreferenceInfo {
    /// Preference kind, such as `switch`, `editText`, or `list`.
    pub kind: String,
    /// Stored preference key, when the preference has one.
    #[serde(default)]
    pub key: Option<String>,
    /// Title shown for the preference.
    #[serde(default)]
    pub title: Option<String>,
    /// Summary shown under the title.
    #[serde(default)]
    pub summary: Option<String>,
    /// Whether the preference can be changed.
    #[serde(default)]
    pub enabled: bool,
    /// Whether the preference is shown.
    #[serde(default)]
    pub visible: bool,
    /// Default value recorded for the preference.
    #[serde(default)]
    pub default_value: Option<serde_json::Value>,
    /// Current state of a two-state preference.
    #[serde(default)]
    pub checked: Option<bool>,
    /// Summary shown while a two-state preference is on.
    #[serde(default)]
    pub summary_on: Option<String>,
    /// Summary shown while a two-state preference is off.
    #[serde(default)]
    pub summary_off: Option<String>,
    /// Current text of a text preference.
    #[serde(default)]
    pub text: Option<String>,
    /// Current value of a list preference.
    #[serde(default)]
    pub value: Option<serde_json::Value>,
    /// Currently stored values of a multi-select preference.
    #[serde(default)]
    pub values: Option<Vec<String>>,
    /// Labels of a list preference.
    #[serde(default)]
    pub entries: Option<Vec<String>>,
    /// Stored values of a list preference.
    #[serde(default)]
    pub entry_values: Option<Vec<String>>,
}

/// A recorded preference screen of one source.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PreferenceScreenInfo {
    /// Whether the source defines a preference screen.
    pub configured: bool,
    /// Recorded preference definitions in display order.
    pub preferences: Vec<PreferenceInfo>,
}

/// One source published by an Extension.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SourceInfo {
    /// Stable source identifier.
    pub id: String,
    /// Human-readable source name.
    pub name: String,
    /// Language code reported by the source.
    pub language: String,
}

/// A series returned by a source.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Series {
    /// Series URL used for details and downloads.
    pub url: String,
    /// Series title.
    pub title: String,
    /// Cover image URL.
    pub thumbnail_url: String,
    /// Artist credited by the source.
    pub artist: String,
    /// Author credited by the source.
    pub author: String,
    /// Numeric publication status.
    pub status: i32,
    /// Series description.
    pub description: String,
    /// Comma-separated genre names.
    pub genre: String,
}

/// One chapter of a series.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Chapter {
    /// Chapter URL.
    pub url: String,
    /// Chapter name.
    pub name: String,
    /// Chapter number, including a decimal part.
    pub chapter_number: f32,
    /// Scanlation group credited by the source.
    pub scanlator: String,
    /// Upload time in epoch milliseconds.
    pub date_upload: i64,
}

/// One page of catalogue results.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MangasPage {
    /// Series on this page.
    pub mangas: Vec<Series>,
    /// Whether another page follows.
    pub has_next_page: bool,
}

/// Combined series details and chapters.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SeriesUpdate {
    /// The updated series.
    pub manga: Series,
    /// Chapters returned with the series.
    pub chapters: Vec<Chapter>,
}

/// Header names never forwarded to image hosts.
const DENIED_HEADERS: [&str; 5] = [
    "host",
    "content-length",
    "cookie",
    "connection",
    "transfer-encoding",
];

/// Flattens a header map into ordered pairs, dropping hop-by-hop and sensitive names.
fn flatten_headers(
    headers: &std::collections::BTreeMap<String, Vec<String>>,
) -> Vec<(String, String)> {
    headers
        .iter()
        .filter(|(name, _)| !DENIED_HEADERS.contains(&name.to_ascii_lowercase().as_str()))
        .flat_map(|(name, values)| {
            values
                .iter()
                .map(move |value| (name.clone(), value.clone()))
        })
        .collect()
}

/// One page image within a chapter.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Page {
    /// Zero-based page index.
    pub index: i32,
    /// Source page URL.
    pub url: String,
    /// Resolved image URL, when the source supplies one.
    pub image_url: Option<String>,
    /// Headers the source requires for this page image.
    #[serde(default)]
    pub headers: std::collections::BTreeMap<String, Vec<String>>,
}

impl Page {
    /// Flattens this page headers into ordered pairs, minus denied names.
    #[must_use]
    pub fn header_pairs(&self) -> Vec<(String, String)> {
        flatten_headers(&self.headers)
    }
}

/// Pages of one chapter with the request headers the source requires.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PageList {
    /// Page images in chapter order.
    pub pages: Vec<Page>,
    /// Header name with its values, as supplied by the source.
    #[serde(default)]
    pub headers: std::collections::BTreeMap<String, Vec<String>>,
}

impl PageList {
    /// Flattens the header map into ordered name and value pairs, minus denied names.
    #[must_use]
    pub fn header_pairs(&self) -> Vec<(String, String)> {
        flatten_headers(&self.headers)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn series_uses_the_source_field_names() {
        let series: Series = serde_json::from_str(
            r#"{"url":"u","title":"t","thumbnailUrl":"c","artist":"a","author":"z",
                "status":1,"description":"d","genre":"Action, Drama"}"#,
        )
        .expect("deserialize source series");

        assert_eq!(series.thumbnail_url, "c");
        assert_eq!(series.genre, "Action, Drama");
    }

    #[test]
    fn chapter_uses_the_source_field_names() {
        let chapter: Chapter = serde_json::from_str(
            r#"{"url":"u","name":"n","chapterNumber":12.5,"scanlator":"s","dateUpload":123}"#,
        )
        .expect("deserialize source chapter");

        assert_eq!(chapter.chapter_number, 12.5);
        assert_eq!(chapter.date_upload, 123);
    }

    #[test]
    fn page_without_headers_deserializes_with_empty_headers() {
        let page: Page =
            serde_json::from_str(r#"{"index":0,"url":"https://img.test/0.webp","imageUrl":null}"#)
                .expect("deserialize page");

        assert!(page.headers.is_empty());
        assert_eq!(page.header_pairs(), Vec::<(String, String)>::new());
    }

    #[test]
    fn header_pairs_drop_hop_by_hop_and_sensitive_names() {
        let list: PageList = serde_json::from_str(
            r#"{"pages":[],"headers":{
                "Host":["img.test"],
                "Content-Length":["42"],
                "Cookie":["session=secret"],
                "Connection":["keep-alive"],
                "Transfer-Encoding":["chunked"],
                "Referer":["https://site.test/"],
                "User-Agent":["test-agent"]
            }}"#,
        )
        .expect("deserialize page list");

        assert_eq!(
            list.header_pairs(),
            vec![
                ("Referer".to_owned(), "https://site.test/".to_owned()),
                ("User-Agent".to_owned(), "test-agent".to_owned()),
            ]
        );
    }

    #[test]
    fn page_list_without_headers_deserializes_with_empty_headers() {
        let list: PageList =
            serde_json::from_str(r#"{"pages":[]}"#).expect("deserialize pages-only page list");

        assert_eq!(list.pages.len(), 0);
        assert_eq!(list.header_pairs(), Vec::<(String, String)>::new());
    }
}
