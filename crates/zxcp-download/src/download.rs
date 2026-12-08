// SPDX-License-Identifier: GPL-3.0-or-later

//! One-chapter download: staging, Cover, CBZ publication and job state transitions.

use std::{
    collections::HashMap,
    fs,
    future::Future,
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use tokio::{
    sync::Semaphore,
    task::{JoinSet, spawn_blocking},
    time::sleep,
};

use crate::{
    ComicChapter, ComicSeries, StagedPage, chapter_file_name, comic_info_xml, sanitize_segment,
    sniff_image_extension, unique_path, write_cbz,
};

/// Maximum number of Pages whose image bytes are requested at the same time.
pub const PAGE_CONCURRENCY: usize = 5;

/// Backoff delays applied after the first, second and third failed Page attempt.
pub const RETRY_DELAYS: [Duration; 3] = [
    Duration::from_secs(2),
    Duration::from_secs(4),
    Duration::from_secs(8),
];

/// Backoff schedule for one Page. An empty schedule means one attempt and no retries.
#[derive(Clone, Debug)]
pub struct Retry {
    delays: Vec<Duration>,
}

impl Default for Retry {
    fn default() -> Self {
        Self {
            delays: RETRY_DELAYS.to_vec(),
        }
    }
}

impl Retry {
    /// Uses the supplied delays between attempts, in order.
    pub fn new(delays: impl IntoIterator<Item = Duration>) -> Self {
        Self {
            delays: delays.into_iter().collect(),
        }
    }

    /// Returns a schedule with a single attempt and no waiting.
    #[must_use]
    pub fn none() -> Self {
        Self { delays: Vec::new() }
    }

    /// Returns the configured delays.
    #[must_use]
    pub fn delays(&self) -> &[Duration] {
        &self.delays
    }
}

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
    /// Request headers per Page image, aligned with `page_urls`.
    pub page_headers: Vec<Vec<(String, String)>>,
    /// Preferred Cover URL, normally the Series thumbnail.
    pub cover_url: Option<String>,
    /// Cover URL used when the preferred one cannot be fetched.
    pub cover_fallback_url: Option<String>,
    /// Request headers for the preferred Cover URL.
    pub cover_headers: Vec<(String, String)>,
    /// Request headers for the fallback Cover URL.
    pub cover_fallback_headers: Vec<(String, String)>,
    /// Staging directory kept by an earlier attempt, reused when it still exists.
    pub resume_staging: Option<PathBuf>,
}

/// Paths and messages produced by a published Chapter.
#[derive(Debug, Clone)]
pub struct ChapterResult {
    /// Published CBZ path.
    pub path: PathBuf,
    /// Published Cover path.
    pub cover: PathBuf,
    /// Number of Pages placed in the CBZ, including Pages skipped on resume.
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
    /// Image URLs that could not be staged after every retry.
    pub failed_pages: Vec<String>,
}

/// Persists the state of one Download Job.
pub trait JobHandle {
    /// Records that the download started in `staging`.
    ///
    /// # Errors
    ///
    /// Returns a storage error when the state cannot be written.
    fn start(&self, staging: &Path) -> impl Future<Output = Result<(), String>> + Send;

    /// Records a completed download with its page counts.
    ///
    /// # Errors
    ///
    /// Returns a storage error when the state cannot be written.
    fn finish(
        &self,
        staging: &Path,
        total: usize,
        downloaded: usize,
    ) -> impl Future<Output = Result<(), String>> + Send;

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
    ) -> impl Future<Output = Result<(), String>> + Send;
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

struct PageOutcome {
    url: String,
    staged: Result<StagedFile, String>,
}

fn prepare_paths(request: &ChapterRequest, padding_width: usize) -> Result<Paths, String> {
    let source = sanitize_segment(&request.source).map_err(|error| error.to_string())?;
    let series = sanitize_segment(&request.series_title).map_err(|error| error.to_string())?;
    let series_dir = request.output.join(source).join(series);
    fs::create_dir_all(&series_dir).map_err(|error| error.to_string())?;
    let file_name = chapter_file_name(request.chapter_number, padding_width)
        .map_err(|error| error.to_string())?;
    let destination = unique_path(&series_dir.join(file_name));
    let staging = match request
        .resume_staging
        .as_deref()
        .filter(|path| path.is_dir())
    {
        Some(path) => path.to_path_buf(),
        None => unique_path(&series_dir.join(".staging")),
    };
    fs::create_dir_all(&staging).map_err(|error| error.to_string())?;
    Ok(Paths {
        series_dir,
        staging,
        destination,
    })
}

fn extension_of_file(path: &Path) -> &'static str {
    let mut bytes = [0u8; 16];
    let read = fs::File::open(path).map_or(0, |mut file| file.read(&mut bytes).unwrap_or(0));
    sniff_image_extension(&bytes[..read])
}

fn existing_pages(staging: &Path, total: usize) -> HashMap<usize, &'static str> {
    let mut found = HashMap::new();
    let Ok(entries) = fs::read_dir(staging) else {
        return found;
    };
    for entry in entries.flatten() {
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if Path::new(&name)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("part"))
        {
            continue;
        }
        let number =
            (1..=total).find(|number| name.starts_with(&format!("{number:03}.")) && name.len() > 4);
        if let Some(number) = number {
            found
                .entry(number)
                .or_insert_with(|| extension_of_file(&entry.path()));
        }
    }
    found
}

fn write_page(staging: &Path, number: usize, extension: &str, bytes: &[u8]) -> Result<(), String> {
    let partial = staging.join(format!("{number:03}.part"));
    let complete = staging.join(format!("{number:03}.{extension}"));
    let mut file = fs::File::create(&partial).map_err(|error| error.to_string())?;
    file.write_all(bytes).map_err(|error| error.to_string())?;
    file.flush().map_err(|error| error.to_string())?;
    drop(file);
    fs::rename(&partial, &complete).map_err(|error| error.to_string())
}

async fn stage_one<F, Fut>(
    number: usize,
    url: String,
    headers: Vec<(String, String)>,
    staging: PathBuf,
    fetch: Arc<F>,
    retry: Retry,
    permits: Arc<Semaphore>,
) -> PageOutcome
where
    F: Fn(String, Vec<(String, String)>) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<Vec<u8>, String>> + Send + 'static,
{
    let failure = |message: String| PageOutcome {
        url: url.clone(),
        staged: Err(message),
    };
    let Ok(_permit) = Arc::clone(&permits).acquire_owned().await else {
        return failure("page semaphore closed".to_owned());
    };
    let delays = retry.delays().to_vec();
    let mut attempts = 0usize;
    loop {
        match fetch(url.clone(), headers.clone()).await {
            Ok(bytes) => {
                let extension = sniff_image_extension(&bytes);
                let written = spawn_blocking({
                    let staging = staging.clone();
                    move || write_page(&staging, number, extension, &bytes)
                })
                .await;
                return match written {
                    Ok(Ok(())) => PageOutcome {
                        url: url.clone(),
                        staged: Ok(StagedFile {
                            url: url.clone(),
                            number,
                            extension,
                            file_name: format!("{number:03}.{extension}"),
                        }),
                    },
                    Ok(Err(error)) => failure(error),
                    Err(error) => failure(error.to_string()),
                };
            }
            Err(error) => {
                if attempts < delays.len() {
                    sleep(delays[attempts]).await;
                    attempts += 1;
                } else {
                    return failure(error);
                }
            }
        }
    }
}

async fn stage_pages<F, Fut>(
    request: &ChapterRequest,
    staging: &Path,
    fetch: &Arc<F>,
    retry: &Retry,
    permits: &Arc<Semaphore>,
) -> (Vec<StagedFile>, Vec<String>)
where
    F: Fn(String, Vec<(String, String)>) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<Vec<u8>, String>> + Send + 'static,
{
    let total = request.page_urls.len();
    let existing = spawn_blocking({
        let staging = staging.to_path_buf();
        move || existing_pages(&staging, total)
    })
    .await
    .unwrap_or_default();
    let mut staged: Vec<StagedFile> = existing
        .iter()
        .map(|(number, extension)| StagedFile {
            url: request.page_urls[number - 1].clone(),
            number: *number,
            extension,
            file_name: format!("{number:03}.{extension}"),
        })
        .collect();
    let mut tasks = JoinSet::new();
    for (index, url) in request.page_urls.iter().enumerate() {
        let number = index + 1;
        if existing.contains_key(&number) {
            continue;
        }
        let page_fetch = Arc::clone(fetch);
        let page_retry = retry.clone();
        let page_permits = Arc::clone(permits);
        let page_staging = staging.to_path_buf();
        let page_url = url.clone();
        let page_headers = request.page_headers.get(index).cloned().unwrap_or_default();
        tasks.spawn(async move {
            let outcome = stage_one(
                number,
                page_url,
                page_headers,
                page_staging,
                page_fetch,
                page_retry,
                page_permits,
            )
            .await;
            (number, outcome)
        });
    }
    let mut failed = Vec::new();
    while let Some(outcome) = tasks.join_next().await {
        match outcome {
            Ok((
                _number,
                PageOutcome {
                    staged: Ok(page), ..
                },
            )) => staged.push(page),
            Ok((
                number,
                PageOutcome {
                    url,
                    staged: Err(message),
                    ..
                },
            )) => failed.push((number, url, message)),
            Err(error) => failed.push((0, String::new(), error.to_string())),
        }
    }
    staged.sort_by_key(|page| page.number);
    failed.sort_by_key(|(number, _, _)| *number);
    let failed_urls = failed.into_iter().map(|(_, url, _)| url).collect();
    (staged, failed_urls)
}

async fn select_cover<F, Fut>(
    request: &ChapterRequest,
    staged: &[StagedFile],
    staging: &Path,
    fetch: &Arc<F>,
) -> Result<(Vec<u8>, &'static str), String>
where
    F: Fn(String, Vec<(String, String)>) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<Vec<u8>, String>> + Send + 'static,
{
    if let Some(url) = request.cover_url.as_deref()
        && !url.trim().is_empty()
        && let Ok(bytes) = fetch(url.to_owned(), request.cover_headers.clone()).await
    {
        let extension = sniff_image_extension(&bytes);
        return Ok((bytes, extension));
    }
    if let Some(url) = request.cover_fallback_url.as_deref() {
        if let Some(page) = staged.iter().find(|page| page.url == url) {
            let path = staging.join(&page.file_name);
            if let Ok(Ok(bytes)) = spawn_blocking(move || fs::read(path)).await {
                return Ok((bytes, page.extension));
            }
        }
        if let Ok(bytes) = fetch(url.to_owned(), request.cover_fallback_headers.clone()).await {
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

fn flatten<T, E: std::fmt::Display>(
    result: Result<Result<T, E>, tokio::task::JoinError>,
) -> Result<T, String> {
    match result {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(error)) => Err(error.to_string()),
        Err(error) => Err(error.to_string()),
    }
}

async fn fail_chapter<J>(
    job: &J,
    staging: Option<&Path>,
    total: usize,
    downloaded: usize,
    message: &str,
    failed_pages: Vec<String>,
) -> ChapterFailure
where
    J: JobHandle + Send + Sync,
{
    let _ = job.fail(staging, total, downloaded, message).await;
    ChapterFailure {
        message: message.to_owned(),
        staging: staging.map(Path::to_path_buf),
        failed_pages,
    }
}

/// Stages one Chapter, assembles its CBZ, publishes it and updates the Download Job.
///
/// Pages are fetched concurrently under a fixed limit. Each Page is retried on its own backoff
/// schedule; a Page that still fails is isolated while the remaining Pages are staged. The archive
/// is published only when every expected Page is present. An existing staging directory supplied
/// through [`ChapterRequest::resume_staging`] is reused, with already staged Pages skipped.
///
/// # Errors
///
/// Returns [`ChapterFailure`] when staging, Cover, archive, or publication fails. The job is
/// marked as failed before returning and the staging directory is kept for a later resume.
#[expect(
    clippy::too_many_lines,
    reason = "staging, page downloads, cover, and archive publication form one chapter download"
)]
pub async fn download_chapter<F, Fut, J>(
    request: ChapterRequest,
    padding_width: usize,
    fetch: F,
    job: &J,
    retry: Retry,
    page_permits: Arc<Semaphore>,
) -> Result<ChapterResult, ChapterFailure>
where
    F: Fn(String, Vec<(String, String)>) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<Vec<u8>, String>> + Send + 'static,
    J: JobHandle + Send + Sync,
{
    let total = request.page_urls.len();
    let prepared = spawn_blocking({
        let request = request.clone();
        move || prepare_paths(&request, padding_width)
    })
    .await;
    let paths = match prepared {
        Ok(Ok(paths)) => paths,
        Ok(Err(message)) => {
            return Err(fail_chapter(job, None, total, 0, &message, Vec::new()).await);
        }
        Err(error) => {
            return Err(fail_chapter(job, None, total, 0, &error.to_string(), Vec::new()).await);
        }
    };
    if let Err(message) = job.start(&paths.staging).await {
        return Err(fail_chapter(job, Some(&paths.staging), total, 0, &message, Vec::new()).await);
    }

    let fetch = Arc::new(fetch);
    let (staged, failed_pages) =
        stage_pages(&request, &paths.staging, &fetch, &retry, &page_permits).await;
    let downloaded = staged.len();
    if downloaded != total {
        let message = format!(
            "chapter page count incomplete: expected {total}, staged {downloaded}; failed pages: {}",
            failed_pages.join(", ")
        );
        return Err(fail_chapter(
            job,
            Some(&paths.staging),
            total,
            downloaded,
            &message,
            failed_pages,
        )
        .await);
    }

    let (cover_bytes, cover_extension) =
        match select_cover(&request, &staged, &paths.staging, &fetch).await {
            Ok(cover) => cover,
            Err(message) => {
                return Err(fail_chapter(
                    job,
                    Some(&paths.staging),
                    total,
                    downloaded,
                    &message,
                    Vec::new(),
                )
                .await);
            }
        };
    let metadata = flatten(
        spawn_blocking({
            let request = request.clone();
            let staging = paths.staging.clone();
            move || write_metadata(&request, &staging)
        })
        .await,
    );
    if let Err(message) = metadata {
        return Err(fail_chapter(
            job,
            Some(&paths.staging),
            total,
            downloaded,
            &message,
            Vec::new(),
        )
        .await);
    }

    let entries: Vec<_> = staged
        .iter()
        .map(|page| StagedPage {
            number: page.number,
            extension: page.extension,
        })
        .collect();
    let assembled = paths.staging.join("archive.cbz");
    let archive = flatten(
        spawn_blocking({
            let staging = paths.staging.clone();
            let assembled = assembled.clone();
            move || write_cbz(&staging, &entries, &assembled)
        })
        .await,
    );
    if let Err(message) = archive {
        return Err(fail_chapter(
            job,
            Some(&paths.staging),
            total,
            downloaded,
            &message,
            Vec::new(),
        )
        .await);
    }
    let cover = unique_path(&paths.series_dir.join(format!("cover.{cover_extension}")));
    let cover_written = flatten(
        spawn_blocking({
            let cover = cover.clone();
            move || fs::write(cover, &cover_bytes)
        })
        .await,
    );
    if let Err(message) = cover_written {
        return Err(fail_chapter(
            job,
            Some(&paths.staging),
            total,
            downloaded,
            &message,
            Vec::new(),
        )
        .await);
    }
    let published = flatten(
        spawn_blocking({
            let assembled = assembled.clone();
            let destination = paths.destination.clone();
            move || fs::rename(&assembled, &destination)
        })
        .await,
    );
    if let Err(message) = published {
        let remove_cover = cover.clone();
        let _ = spawn_blocking(move || fs::remove_file(remove_cover)).await;
        return Err(fail_chapter(
            job,
            Some(&paths.staging),
            total,
            downloaded,
            &message,
            Vec::new(),
        )
        .await);
    }
    let warning = flatten(
        spawn_blocking({
            let staging = paths.staging.clone();
            move || fs::remove_dir_all(staging)
        })
        .await,
    )
    .err()
    .map(|error| format!("cannot remove staging directory: {error}"));
    if let Err(message) = job.finish(&paths.staging, total, downloaded).await {
        return Err(fail_chapter(
            job,
            Some(&paths.staging),
            total,
            downloaded,
            &message,
            Vec::new(),
        )
        .await);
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
        fs,
        path::Path,
        sync::{Arc, Mutex},
    };

    use tokio::sync::Semaphore;

    use super::{ChapterRequest, PAGE_CONCURRENCY, Retry, download_chapter};

    fn request(root: &Path) -> ChapterRequest {
        ChapterRequest {
            output: root.to_path_buf(),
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
            page_headers: Vec::new(),
            cover_url: Some("https://series.test/cover.jpg".to_owned()),
            cover_fallback_url: None,
            cover_headers: Vec::new(),
            cover_fallback_headers: Vec::new(),
            resume_staging: None,
        }
    }

    struct Recorder;

    impl super::JobHandle for Recorder {
        fn start(
            &self,
            _staging: &Path,
        ) -> impl std::future::Future<Output = Result<(), String>> + Send {
            std::future::ready(Ok(()))
        }

        fn finish(
            &self,
            _staging: &Path,
            _total: usize,
            _downloaded: usize,
        ) -> impl std::future::Future<Output = Result<(), String>> + Send {
            std::future::ready(Ok(()))
        }

        fn fail(
            &self,
            _staging: Option<&Path>,
            _total: usize,
            _downloaded: usize,
            _error: &str,
        ) -> impl std::future::Future<Output = Result<(), String>> + Send {
            std::future::ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn a_non_default_padding_width_is_used_for_the_archive_name() {
        let root = tempfile::tempdir().expect("temporary directory");
        let chapter = request(root.path());
        let fetch = |_url: String, _headers: Vec<(String, String)>| async {
            Ok::<Vec<u8>, String>(b"\x89PNG\r\n\x1a\n".to_vec())
        };

        let result = download_chapter(
            chapter,
            5,
            fetch,
            &Recorder,
            Retry::none(),
            Arc::new(Semaphore::new(PAGE_CONCURRENCY)),
        )
        .await
        .expect("download succeeds");

        assert_eq!(
            result.path.file_name().and_then(|name| name.to_str()),
            Some("Chapter 00012.5.cbz")
        );
    }

    #[tokio::test]
    async fn cover_fetches_use_cover_headers_not_page_headers() {
        let root = tempfile::tempdir().expect("temporary directory");
        let mut chapter = request(root.path());
        let page_url = chapter.page_urls[0].clone();
        let cover_url = chapter.cover_url.clone().expect("thumbnail URL");
        let fallback_url = "https://series.test/fallback.jpg".to_owned();
        chapter.cover_fallback_url = Some(fallback_url.clone());
        let page_headers = vec![("Referer".to_owned(), "https://series.test/page".to_owned())];
        let cover_headers = vec![(
            "Referer".to_owned(),
            "https://series.test/series".to_owned(),
        )];
        let fallback_headers = vec![(
            "Referer".to_owned(),
            "https://series.test/chapter".to_owned(),
        )];
        chapter.page_headers = vec![page_headers.clone()];
        chapter.cover_headers = cover_headers.clone();
        chapter.cover_fallback_headers = fallback_headers.clone();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&calls);
        let fetch = move |url: String, headers: Vec<(String, String)>| {
            let recorded = Arc::clone(&recorded);
            let cover_url = cover_url.clone();
            async move {
                recorded
                    .lock()
                    .expect("recording is usable")
                    .push((url.clone(), headers));
                if url == cover_url {
                    Err("thumbnail unavailable".to_owned())
                } else {
                    Ok(b"\x89PNG\r\n\x1a\n".to_vec())
                }
            }
        };

        download_chapter(
            chapter,
            3,
            fetch,
            &Recorder,
            Retry::none(),
            Arc::new(Semaphore::new(PAGE_CONCURRENCY)),
        )
        .await
        .expect("download succeeds with the fallback cover");

        let calls = calls.lock().expect("recording is usable");
        let headers_for = |url: &str| {
            calls
                .iter()
                .find(|(called, _)| called == url)
                .map(|(_, headers)| headers.clone())
                .unwrap_or_else(|| panic!("no fetch recorded for {url}"))
        };
        assert_eq!(headers_for(&page_url), page_headers);
        assert_eq!(headers_for("https://series.test/cover.jpg"), cover_headers);
        assert_eq!(headers_for(&fallback_url), fallback_headers);
    }

    #[tokio::test]
    async fn an_invalid_segment_is_refused_without_a_staging_directory() {
        let root = tempfile::tempdir().expect("temporary directory");
        let mut chapter = request(root.path());
        chapter.source = "CON".to_owned();
        let fetch = |_url: String, _headers: Vec<(String, String)>| async {
            Ok::<Vec<u8>, String>(Vec::new())
        };

        let failure = download_chapter(
            chapter,
            3,
            fetch,
            &Recorder,
            Retry::none(),
            Arc::new(Semaphore::new(PAGE_CONCURRENCY)),
        )
        .await
        .expect_err("path is refused");

        assert!(failure.staging.is_none());
        assert!(
            !fs::read_dir(root.path())
                .expect("read root")
                .any(|entry| entry.is_ok_and(|entry| entry.file_name() == "CON"))
        );
    }
}
