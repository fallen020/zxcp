// SPDX-License-Identifier: GPL-3.0-or-later

//! CBZ assembly from staged Page files and ComicInfo.xml.

use std::{
    fs::{self, File},
    io::copy,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use zip::{CompressionMethod, ZipWriter, write::SimpleFileOptions};
use zxcp_core::{sync_file, sync_parent_dir};

use crate::Error;

/// One staged page identified by its sequence number and detected image extension.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StagedPage {
    /// One-based sequence number used for the file name.
    pub number: usize,
    /// Extension detected from the image bytes.
    pub extension: &'static str,
}

/// Writes a CBZ at `destination` from the staged pages and `ComicInfo.xml`.
///
/// Pages are copied in order under names `001.<ext>`, `002.<ext>`, and so on. The metadata file is
/// read from `staging/ComicInfo.xml` and stored as the final entry. The archive is written to a
/// temporary sibling and renamed over `destination` only when every source was read, so a failed
/// write leaves any previous destination intact on Unix. On Windows the rename fallback removes
/// the destination first, so a failed second rename can lose the previous file, and a directory
/// sync failure after the rename reports an error although the destination was replaced.
///
/// # Errors
///
/// Returns [`Error::EmptyChapter`] for an empty page list, [`Error::StagedPage`] for an unreadable
/// page, [`Error::MissingComicInfo`] when the metadata file is absent, and [`Error::Archive`] when
/// the zip writer fails.
pub fn write_cbz(staging: &Path, pages: &[StagedPage], destination: &Path) -> Result<(), Error> {
    if pages.is_empty() {
        return Err(Error::EmptyChapter(destination.display().to_string()));
    }
    let info_path = staging.join("ComicInfo.xml");
    if !info_path.is_file() {
        return Err(Error::MissingComicInfo);
    }
    let temporary = temporary_sibling(destination);
    let written = write_archive(staging, pages, &info_path, &temporary);
    let outcome = match written {
        Ok(()) => publish_temporary(&temporary, destination),
        Err(error) => Err(error),
    };
    if outcome.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    outcome
}

fn write_archive(
    staging: &Path,
    pages: &[StagedPage],
    info_path: &Path,
    temporary: &Path,
) -> Result<(), Error> {
    let file = File::create(temporary)
        .map_err(|error| Error::Archive(zip::result::ZipError::Io(error)))?;
    let mut writer = ZipWriter::new(file);
    let options = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
    for (position, page) in pages.iter().enumerate() {
        let source = staging.join(format!("{:03}.{}", page.number, page.extension));
        let mut input = File::open(&source).map_err(|error| Error::StagedPage {
            path: source.clone(),
            detail: error.to_string(),
        })?;
        if input.metadata().is_ok_and(|meta| meta.len() == 0) {
            return Err(Error::StagedPage {
                path: source,
                detail: "staged page is empty".to_owned(),
            });
        }
        writer.start_file(format!("{:03}.{}", position + 1, page.extension), options)?;
        copy(&mut input, &mut writer)
            .map_err(|error| Error::Archive(zip::result::ZipError::Io(error)))?;
    }
    let mut info = File::open(info_path).map_err(|error| Error::StagedPage {
        path: info_path.to_path_buf(),
        detail: error.to_string(),
    })?;
    writer.start_file("ComicInfo.xml", options)?;
    copy(&mut info, &mut writer)
        .map_err(|error| Error::Archive(zip::result::ZipError::Io(error)))?;
    writer.finish()?;
    sync_file(temporary).map_err(|error| Error::Archive(zip::result::ZipError::Io(error)))
}

fn publish_temporary(temporary: &Path, destination: &Path) -> Result<(), Error> {
    match fs::rename(temporary, destination) {
        Ok(()) => {}
        Err(_error) if cfg!(windows) => {
            let _ = fs::remove_file(destination);
            fs::rename(temporary, destination)
                .map_err(|error| Error::Archive(zip::result::ZipError::Io(error)))?;
        }
        Err(error) => {
            return Err(Error::Archive(zip::result::ZipError::Io(error)));
        }
    }
    sync_parent_dir(destination).map_err(|error| Error::Archive(zip::result::ZipError::Io(error)))
}

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn temporary_sibling(destination: &Path) -> PathBuf {
    let count = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let temporary_name = format!(".part-{}-{count}", std::process::id());
    destination.with_file_name(temporary_name)
}

#[cfg(test)]
mod tests {
    use std::{fs, io::Read};

    use zip::ZipArchive;

    use super::{StagedPage, write_cbz};

    fn staging_with_pages() -> tempfile::TempDir {
        let root = tempfile::tempdir().expect("temporary directory");
        fs::write(root.path().join("001.png"), b"first page").expect("first page");
        fs::write(root.path().join("002.jpg"), b"second page").expect("second page");
        fs::write(
            root.path().join("ComicInfo.xml"),
            b"<?xml version=\"1.0\"?><ComicInfo />",
        )
        .expect("comic info");
        root
    }

    #[test]
    fn write_cbz_stores_sequentially_numbered_pages_and_metadata() {
        let staging = staging_with_pages();
        let destination = staging.path().join("Chapter 012.cbz");
        let pages = [
            StagedPage {
                number: 1,
                extension: "png",
            },
            StagedPage {
                number: 2,
                extension: "jpg",
            },
        ];

        write_cbz(staging.path(), &pages, &destination).expect("write CBZ");

        let file = fs::File::open(&destination).expect("open CBZ");
        let mut archive = ZipArchive::new(file).expect("read CBZ");
        assert_eq!(archive.len(), 3);
        let names: Vec<_> = (0..archive.len())
            .map(|index| {
                archive
                    .by_index(index)
                    .expect("entry")
                    .name()
                    .expect("entry name")
                    .into_owned()
            })
            .collect();
        assert_eq!(names, ["001.png", "002.jpg", "ComicInfo.xml"]);
        let mut info = archive.by_name("ComicInfo.xml").expect("ComicInfo entry");
        let mut text = String::new();
        info.read_to_string(&mut text).expect("read metadata");
        assert!(text.contains("<ComicInfo />"), "{text}");
    }

    #[test]
    fn write_cbz_preserves_the_destination_when_a_page_is_missing() {
        let staging = staging_with_pages();
        fs::remove_file(staging.path().join("002.jpg")).expect("remove second page");
        let destination = staging.path().join("Chapter 012.cbz");
        fs::write(&destination, b"previous archive").expect("seed destination");
        let pages = [
            StagedPage {
                number: 1,
                extension: "png",
            },
            StagedPage {
                number: 2,
                extension: "jpg",
            },
        ];

        assert!(write_cbz(staging.path(), &pages, &destination).is_err());
        assert_eq!(
            fs::read(&destination).expect("read destination"),
            b"previous archive"
        );
    }

    #[test]
    fn write_cbz_rejects_an_empty_page_list_without_touching_the_destination() {
        let staging = staging_with_pages();
        let destination = staging.path().join("Chapter 012.cbz");

        assert!(write_cbz(staging.path(), &[], &destination).is_err());
        assert!(!destination.exists());
    }

    #[test]
    fn write_cbz_succeeds_for_a_max_length_destination_basename() {
        let staging = staging_with_pages();
        let name = format!("{}.cbz", "a".repeat(251));
        assert_eq!(name.len(), 255);
        let destination = staging.path().join(&name);
        let pages = [
            StagedPage {
                number: 1,
                extension: "png",
            },
            StagedPage {
                number: 2,
                extension: "jpg",
            },
        ];

        write_cbz(staging.path(), &pages, &destination).expect("write CBZ");

        let file = fs::File::open(&destination).expect("open CBZ");
        let archive = ZipArchive::new(file).expect("read CBZ");
        assert_eq!(archive.len(), 3);
    }

    #[test]
    fn write_cbz_reports_a_missing_metadata_file() {
        let root = tempfile::tempdir().expect("temporary directory");
        fs::write(root.path().join("001.jpg"), b"page").expect("page");
        let destination = root.path().join("Chapter 001.cbz");
        let pages = [StagedPage {
            number: 1,
            extension: "jpg",
        }];

        assert!(write_cbz(root.path(), &pages, &destination).is_err());
        assert!(!destination.exists());
    }
}
