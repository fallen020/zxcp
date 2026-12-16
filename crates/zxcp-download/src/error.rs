// SPDX-License-Identifier: GPL-3.0-or-later

//! Errors raised while assembling a CBZ.

use std::path::PathBuf;

use thiserror::Error;

/// A failure while computing output names or assembling an archive.
#[derive(Debug, Error)]
pub enum Error {
    /// A path segment is empty after removing invalid characters.
    #[error("path segment is empty after sanitizing")]
    EmptySegment,

    /// A path segment is reserved on Windows.
    #[error("reserved path segment: {0}")]
    ReservedSegment(String),

    /// A Chapter number has no usable digits.
    #[error("invalid chapter number: {0}")]
    InvalidChapterNumber(f32),

    /// A staged page could not be read.
    #[error("cannot read staged page {path}: {detail}")]
    StagedPage {
        /// Path of the staged page.
        path: PathBuf,
        /// Reason the read failed.
        detail: String,
    },

    /// A chapter has no pages.
    #[error("chapter has no pages for {0}")]
    EmptyChapter(String),

    /// The staging directory has no ComicInfo.xml.
    #[error("staging directory has no ComicInfo.xml")]
    MissingComicInfo,

    /// The archive could not be written.
    #[error("cannot write CBZ: {0}")]
    Archive(#[from] zip::result::ZipError),
}
