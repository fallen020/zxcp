// SPDX-License-Identifier: GPL-3.0-or-later

//! Download queue, scheduler, Page pipeline, CBZ, and Cover.

#![deny(missing_docs)]

mod cbz;
mod comic_info;
mod download;
mod error;
mod image;
mod path;

pub use cbz::{StagedPage, write_cbz};
pub use comic_info::{ComicChapter, ComicSeries, comic_info_xml};
pub use download::{
    ChapterFailure, ChapterRequest, ChapterResult, JobHandle, PAGE_CONCURRENCY, RETRY_DELAYS,
    Retry, download_chapter,
};
pub use error::Error;
pub use image::sniff_image_extension;
pub use path::{chapter_file_name, sanitize_segment, unique_path};
