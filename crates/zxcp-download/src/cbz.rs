// SPDX-License-Identifier: GPL-3.0-or-later

//! CBZ assembly from staged Page files and ComicInfo.xml.

use std::{fs::File, io::copy, path::Path};

use zip::{CompressionMethod, ZipWriter, write::SimpleFileOptions};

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
/// read from `staging/ComicInfo.xml` and stored as the final entry. The destination is created
/// only after every source file has been read.
///
/// # Errors
///
/// Returns [`Error::StagedPage`] for an unreadable page, [`Error::MissingComicInfo`] when the
/// metadata file is absent, and [`Error::Archive`] when the zip writer fails.
pub fn write_cbz(staging: &Path, pages: &[StagedPage], destination: &Path) -> Result<(), Error> {
    let info_path = staging.join("ComicInfo.xml");
    if !info_path.is_file() {
        return Err(Error::MissingComicInfo);
    }
    let file = File::create(destination)
        .map_err(|error| Error::Archive(zip::result::ZipError::Io(error)))?;
    let mut writer = ZipWriter::new(file);
    let options = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
    for (position, page) in pages.iter().enumerate() {
        let source = staging.join(format!("{:03}.{}", page.number, page.extension));
        let mut input = File::open(&source).map_err(|error| Error::StagedPage {
            path: source,
            detail: error.to_string(),
        })?;
        writer.start_file(format!("{:03}.{}", position + 1, page.extension), options)?;
        copy(&mut input, &mut writer)
            .map_err(|error| Error::Archive(zip::result::ZipError::Io(error)))?;
    }
    let mut info = File::open(&info_path).map_err(|error| Error::StagedPage {
        path: info_path,
        detail: error.to_string(),
    })?;
    writer.start_file("ComicInfo.xml", options)?;
    copy(&mut info, &mut writer)
        .map_err(|error| Error::Archive(zip::result::ZipError::Io(error)))?;
    writer.finish()?;
    Ok(())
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
