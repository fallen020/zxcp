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

/// One page image within a chapter.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Page {
    /// Zero-based page index.
    pub index: i32,
    /// Source page URL.
    pub url: String,
    /// Resolved image URL, when the source supplies one.
    pub image_url: Option<String>,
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
}
