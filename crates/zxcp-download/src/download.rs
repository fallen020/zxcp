// SPDX-License-Identifier: GPL-3.0-or-later

//! One-chapter download: staging, Cover, CBZ publication and job state transitions.

use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
};

use crate::{
    ComicChapter, ComicSeries, StagedPage, chapter_file_name, comic_info_xml, sanitize_segment,
    sniff_image_extension, unique_path, write_cbz,
};

/// Resolved metadata and URLs needed to download one Chapter.
#[derive(Debug, Clone)]
pub struct ChapterRequest {
    /// Output directory chosen by the caller.
    pub output: PathBuf,
    /// Chapter URL used in error messages and job state.
    pub chapter_url: String,
    /// Human-readable Source name.
    pub source: String,
    /// Series title used for the output directory and metadata.
    pub series_title: String,
    /// Series author written to metadata.
    pub series_author: String,
    /// Series artist written to metadata.
    pub series_artist: String,
    /// Series description written to metadata.
    pub series_description: String,
    /// Series genres written to metadata.
    pub series_genre: String,
    /// Chapter number used for the file name and metadata.
    pub chapter_number: f32,
    /// Chapter name written to metadata.
    pub chapter_name: String,
    /// Scanlation group written to metadata.
    pub chapter_scanlator: String,
    /// Image URLs in page order.
    pub page_urls: Vec<String>,
    /// Preferred Cover URL, normally the Series thumbnail.
    pub cover_url: Option<String>,
    /// Cover URL used when the preferred one cannot be fetched.
    pub cover_fallback_url: Option<String>,
}

/// Paths and messages produced by a published Chapter.
#[derive(Debug, Clone)]
pub struct ChapterResult {
    /// Published CBZ path.
    pub path: PathBuf,
    /// Published Cover path.
    pub cover: PathBuf,
    /// Number of Pages placed in the CBZ.
    pub pages: usize,
    /// Warning raised after publication, such as a staging cleanup failure.
    pub warning: Option<String>,
}

/// A failed download and the staging directory kept for resume, when one was created.
#[derive(Debug, Clone)]
pub struct ChapterFailure {
    /// Reason the download failed.
    pub message: String,
    /// Staging directory kept on disk.
    pub staging: Option<PathBuf>,
}

/// Persists the state of one Download Job.
pub trait JobHandle {
    /// Records that the download started in `staging`.
    ///
    /// # Errors
    ///
    /// Returns a storage error when the state cannot be written.
    fn start(&self, staging: &Path) -> Result<(), String>;

    /// Records a completed download with its page counts.
    ///
    /// # Errors
    ///
    /// Returns a storage error when the state cannot be written.
    fn finish(&self, staging: &Path, total: usize, downloaded: usize) -> Result<(), String>;

    /// Records a failed download with the page counts reached so far.
    ///
    /// # Errors
    ///
    /// Returns a storage error when the state cannot be written.
    fn fail(
        &self,
        staging: Option<&Path>,
        total: usize,
        downloaded: usize,
        error: &str,
    ) -> Result<(), String>;
}

struct Paths {
    series_dir: PathBuf,
    staging: PathBuf,
    destination: PathBuf,
}

struct StagedFile {
    url: String,
    number: usize,
    extension: &'static str,
    file_name: String,
}

fn prepare_paths(request: &ChapterRequest, padding_width: usize) -> Result<Paths, String> {
    let source = sanitize_segment(&request.source).map_err(|error| error.to_string())?;
    let series = sanitize_segment(&request.series_title).map_err(|error| error.to_string())?;
    let series_dir = request.output.join(source).join(series);
    fs::create_dir_all(&series_dir).map_err(|error| error.to_string())?;
    let file_name = chapter_file_name(request.chapter_number, padding_width)
        .map_err(|error| error.to_string())?;
    let destination = unique_path(&series_dir.join(file_name));
    let staging = unique_path(&series_dir.join(".staging"));
    fs::create_dir_all(&staging).map_err(|error| error.to_string())?;
    Ok(Paths {
        series_dir,
        staging,
        destination,
    })
}

fn stage_pages(
    request: &ChapterRequest,
    staging: &Path,
    fetch: &dyn Fn(&str) -> Result<Vec<u8>, String>,
    downloaded: &mut usize,
) -> Result<Vec<StagedFile>, String> {
    let mut staged = Vec::new();
    for (index, url) in request.page_urls.iter().enumerate() {
        let bytes = fetch(url)?;
        let extension = sniff_image_extension(&bytes);
        let number = index + 1;
        let file_name = format!("{number:03}.{extension}");
        let mut file =
            fs::File::create(staging.join(&file_name)).map_err(|error| error.to_string())?;
        file.write_all(&bytes).map_err(|error| error.to_string())?;
        staged.push(StagedFile {
            url: url.clone(),
            number,
            extension,
            file_name,
        });
        *downloaded += 1;
    }
    Ok(staged)
}

fn select_cover(
    request: &ChapterRequest,
    staged: &[StagedFile],
    staging: &Path,
    fetch: &dyn Fn(&str) -> Result<Vec<u8>, String>,
) -> Result<(Vec<u8>, &'static str), String> {
    if let Some(url) = request.cover_url.as_deref()
        && !url.trim().is_empty()
        && let Ok(bytes) = fetch(url)
    {
        let extension = sniff_image_extension(&bytes);
        return Ok((bytes, extension));
    }
    if let Some(url) = request.cover_fallback_url.as_deref() {
        if let Some(page) = staged.iter().find(|page| page.url == url)
            && let Ok(bytes) = fs::read(staging.join(&page.file_name))
        {
            return Ok((bytes, page.extension));
        }
        if let Ok(bytes) = fetch(url) {
            let extension = sniff_image_extension(&bytes);
            return Ok((bytes, extension));
        }
    }
    Err(format!(
        "no usable cover for {}: {}",
        request.chapter_url,
        request
            .cover_url
            .as_deref()
            .filter(|url| !url.is_empty())
            .unwrap_or("no URL supplied")
    ))
}

fn write_metadata(request: &ChapterRequest, staging: &Path) -> Result<(), String> {
    let info = comic_info_xml(
        &ComicSeries {
            title: &request.series_title,
            author: &request.series_author,
            artist: &request.series_artist,
            description: &request.series_description,
            genre: &request.series_genre,
        },
        &ComicChapter {
            number: request.chapter_number,
            name: &request.chapter_name,
            scanlator: &request.chapter_scanlator,
        },
    );
    fs::write(staging.join("ComicInfo.xml"), info.as_bytes()).map_err(|error| error.to_string())
}

fn fail(
    job: &dyn JobHandle,
    staging: Option<&Path>,
    total: usize,
    downloaded: usize,
    message: &str,
) -> ChapterFailure {
    let _ = job.fail(staging, total, downloaded, message);
    ChapterFailure {
        message: message.to_owned(),
        staging: staging.map(Path::to_path_buf),
    }
}

/// Stages one Chapter, assembles its CBZ, publishes it and updates the Download Job.
///
/// The image fetcher is injected so the work stays synchronous and testable. A failed page or
/// Cover keeps the staging directory for resume; a published CBZ is reported even when its
/// staging cleanup fails.
///
/// # Errors
///
/// Returns [`ChapterFailure`] when any staging, Cover, archive, or publication step fails. The
/// job is marked as failed before returning.
pub fn download_chapter(
    request: ChapterRequest,
    padding_width: usize,
    fetch: &dyn Fn(&str) -> Result<Vec<u8>, String>,
    job: &dyn JobHandle,
) -> Result<ChapterResult, ChapterFailure> {
    let total = request.page_urls.len();
    let paths = match prepare_paths(&request, padding_width) {
        Ok(paths) => paths,
        Err(message) => return Err(fail(job, None, total, 0, &message)),
    };
    if let Err(message) = job.start(&paths.staging) {
        return Err(fail(job, Some(&paths.staging), total, 0, &message));
    }

    let mut downloaded = 0usize;
    let staged = match stage_pages(&request, &paths.staging, fetch, &mut downloaded) {
        Ok(pages) => pages,
        Err(message) => return Err(fail(job, Some(&paths.staging), total, downloaded, &message)),
    };
    let (cover_bytes, cover_extension) =
        match select_cover(&request, &staged, &paths.staging, fetch) {
            Ok(cover) => cover,
            Err(message) => {
                return Err(fail(job, Some(&paths.staging), total, downloaded, &message));
            }
        };
    if let Err(message) = write_metadata(&request, &paths.staging) {
        return Err(fail(job, Some(&paths.staging), total, downloaded, &message));
    }

    let entries: Vec<_> = staged
        .iter()
        .map(|page| StagedPage {
            number: page.number,
            extension: page.extension,
        })
        .collect();
    let assembled = paths.staging.join("archive.cbz");
    if let Err(error) = write_cbz(&paths.staging, &entries, &assembled) {
        return Err(fail(
            job,
            Some(&paths.staging),
            total,
            downloaded,
            &error.to_string(),
        ));
    }
    if let Err(error) = fs::rename(&assembled, &paths.destination) {
        return Err(fail(
            job,
            Some(&paths.staging),
            total,
            downloaded,
            &error.to_string(),
        ));
    }
    let cover = unique_path(&paths.series_dir.join(format!("cover.{cover_extension}")));
    if let Err(error) = fs::write(&cover, &cover_bytes) {
        return Err(fail(
            job,
            Some(&paths.staging),
            total,
            downloaded,
            &error.to_string(),
        ));
    }
    let warning = fs::remove_dir_all(&paths.staging)
        .err()
        .map(|error| format!("cannot remove staging directory: {error}"));
    if let Err(message) = job.finish(&paths.staging, total, downloaded) {
        return Err(fail(job, Some(&paths.staging), total, downloaded, &message));
    }
    Ok(ChapterResult {
        path: paths.destination,
        cover,
        pages: downloaded,
        warning,
    })
}

#[cfg(test)]
mod tests {
    use std::{
        collections::HashMap,
        sync::{
            Arc, Mutex,
            atomic::{AtomicUsize, Ordering},
        },
    };

    use super::{ChapterFailure, ChapterRequest, JobHandle, download_chapter};

    const PNG: &[u8] = b"\x89PNG\r\n\x1a\nbytes";

    #[derive(Default)]
    struct RecordingJob {
        states: Mutex<Vec<String>>,
        attempts: AtomicUsize,
    }

    impl JobHandle for RecordingJob {
        fn start(&self, staging: &std::path::Path) -> Result<(), String> {
            self.attempts.fetch_add(1, Ordering::Relaxed);
            self.states
                .lock()
                .expect("recording is usable")
                .push(format!("downloading:{}", staging.display()));
            Ok(())
        }

        fn finish(
            &self,
            _staging: &std::path::Path,
            _total: usize,
            _downloaded: usize,
        ) -> Result<(), String> {
            self.states
                .lock()
                .expect("recording is usable")
                .push("downloaded".to_owned());
            Ok(())
        }

        fn fail(
            &self,
            staging: Option<&std::path::Path>,
            _total: usize,
            _downloaded: usize,
            error: &str,
        ) -> Result<(), String> {
            let detail =
                staging.map_or_else(|| "none".to_owned(), |path| path.display().to_string());
            self.states
                .lock()
                .expect("recording is usable")
                .push(format!("error:{detail}:{error}"));
            Ok(())
        }
    }

    struct Images {
        bodies: HashMap<String, Vec<u8>>,
        calls: Arc<Mutex<Vec<String>>>,
    }

    impl Images {
        fn fetch(&self, url: &str) -> Result<Vec<u8>, String> {
            self.calls
                .lock()
                .expect("recording is usable")
                .push(url.to_owned());
            self.bodies
                .get(url)
                .cloned()
                .ok_or_else(|| format!("HTTP 404: {url}"))
        }
    }

    fn request(root: &std::path::Path) -> ChapterRequest {
        ChapterRequest {
            chapter_url: "https://series.test/a/12.5".to_owned(),
            source: "Alpha Source".to_owned(),
            series_title: "Alpha Series".to_owned(),
            series_author: "Author".to_owned(),
            series_artist: "Artist".to_owned(),
            series_description: "Description".to_owned(),
            series_genre: "Action".to_owned(),
            chapter_number: 12.5,
            chapter_name: "Chapter 12.5".to_owned(),
            chapter_scanlator: "Scanlator".to_owned(),
            page_urls: vec!["https://series.test/one.bin".to_owned()],
            cover_url: Some("https://series.test/cover.jpg".to_owned()),
            cover_fallback_url: None,
            output: root.to_path_buf(),
        }
    }

    fn images(cover: Option<&str>) -> Images {
        let mut bodies = HashMap::new();
        bodies.insert("https://series.test/one.bin".to_owned(), PNG.to_vec());
        if let Some(url) = cover {
            bodies.insert(url.to_owned(), PNG.to_vec());
        }
        Images {
            bodies,
            calls: Arc::new(Mutex::new(Vec::new())),
        }
    }

    #[test]
    fn a_successful_download_publishes_the_cbz_and_cover_and_cleans_up() {
        let root = tempfile::tempdir().expect("temporary directory");
        let mut chapter = request(root.path());
        chapter.cover_url = Some("https://series.test/cover.jpg".to_owned());
        let images = images(chapter.cover_url.as_deref());
        let job = RecordingJob::default();

        let result = download_chapter(chapter, 3, &|url| images.fetch(url), &job)
            .expect("download succeeds");

        let series_dir = root.path().join("Alpha Source").join("Alpha Series");
        assert_eq!(result.path, series_dir.join("Chapter 012.5.cbz"));
        assert_eq!(result.cover, series_dir.join("cover.png"));
        assert!(result.path.is_file());
        assert!(result.cover.is_file());
        assert!(!series_dir.join(".staging").exists());
        assert_eq!(job.attempts.load(Ordering::Relaxed), 1);
        let states = job.states.lock().expect("recording is usable");
        assert_eq!(states.last().map(String::as_str), Some("downloaded"));
    }

    #[test]
    fn a_failed_cover_fetch_falls_back_to_the_fetched_page() {
        let root = tempfile::tempdir().expect("temporary directory");
        let mut chapter = request(root.path());
        chapter.cover_url = Some("https://series.test/missing.jpg".to_owned());
        chapter.cover_fallback_url = Some(chapter.page_urls[0].clone());
        let images = images(None);
        let calls = Arc::clone(&images.calls);

        let result = download_chapter(
            chapter,
            3,
            &|url| images.fetch(url),
            &RecordingJob::default(),
        )
        .expect("fallback cover succeeds");

        assert!(result.cover.is_file());
        assert_eq!(calls.lock().expect("recording is usable").len(), 2);
    }

    #[test]
    fn a_path_setup_failure_records_an_error_without_a_staging_directory() {
        let root = tempfile::tempdir().expect("temporary directory");
        let mut chapter = request(root.path());
        chapter.source = "CON".to_owned();
        let images = images(None);
        let job = RecordingJob::default();

        let failure: ChapterFailure = download_chapter(chapter, 3, &|url| images.fetch(url), &job)
            .expect_err("path is refused");

        assert!(failure.staging.is_none());
        let states = job.states.lock().expect("recording is usable");
        assert!(states[0].starts_with("error:none:"), "{states:?}");
    }

    #[test]
    fn a_non_default_padding_width_is_used_for_the_archive_name() {
        let root = tempfile::tempdir().expect("temporary directory");
        let chapter = request(root.path());
        let images = images(chapter.cover_url.as_deref());

        let result = download_chapter(
            chapter,
            5,
            &|url| images.fetch(url),
            &RecordingJob::default(),
        )
        .expect("download succeeds");

        assert_eq!(
            result.path.file_name().and_then(|name| name.to_str()),
            Some("Chapter 00012.5.cbz")
        );
    }

    #[test]
    fn a_missing_image_keeps_the_staging_directory_and_marks_the_job_failed() {
        let root = tempfile::tempdir().expect("temporary directory");
        let chapter = request(root.path());
        let images = Images {
            bodies: HashMap::new(),
            calls: Arc::new(Mutex::new(Vec::new())),
        };
        let job = RecordingJob::default();

        let failure = download_chapter(chapter, 3, &|url| images.fetch(url), &job)
            .expect_err("missing image fails the chapter");

        let staging = failure.staging.expect("staging is kept");
        assert!(staging.is_dir());
        let states = job.states.lock().expect("recording is usable");
        assert!(
            states
                .last()
                .is_some_and(|state| state.starts_with("error:")),
            "{states:?}"
        );
    }
}
