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

fn allocate_staging(series_dir: &Path) -> Result<PathBuf, String> {
    for suffix in 0u32..=10_000 {
        let name = if suffix == 0 {
            ".staging".to_owned()
        } else {
            format!(".staging-{suffix}")
        };
        let path = series_dir.join(name);
        match fs::create_dir(&path) {
            Ok(()) => return Ok(path),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.to_string()),
        }
    }
    Err("could not allocate a staging directory".to_owned())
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
        None => allocate_staging(&series_dir)?,
    };
    let staging = fs::canonicalize(&staging).unwrap_or(staging);
    if !staging.is_dir() {
        return Err(format!(
            "staging directory is missing: {}",
            staging.display()
        ));
    }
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

fn pages_manifest(staging: &Path) -> PathBuf {
    staging.join(".pages")
}

fn read_pages_manifest(staging: &Path) -> Option<Vec<String>> {
    let text = fs::read_to_string(pages_manifest(staging)).ok()?;
    Some(text.lines().map(str::to_owned).collect())
}

fn write_pages_manifest(staging: &Path, urls: &[String]) -> Result<(), String> {
    let mut text = urls.join("\n");
    if !urls.is_empty() {
        text.push('\n');
    }
    fs::write(pages_manifest(staging), text).map_err(|error| error.to_string())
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
        if name == ".pages" {
            continue;
        }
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

struct PublishedArchive {
    destination: PathBuf,
    cover: PathBuf,
    total: usize,
    pages: usize,
    page_urls: Vec<String>,
}

fn sync_file(path: &Path) -> Result<(), String> {
    fs::File::open(path)
        .and_then(|file| file.sync_all())
        .map_err(|error| error.to_string())
}

fn sync_parent_dir(path: &Path) -> Result<(), String> {
    #[cfg(windows)]
    let _ = path;
    #[cfg(not(windows))]
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        fs::File::open(parent)
            .and_then(|dir| dir.sync_all())
            .map_err(|error| error.to_string())?;
    }
    Ok(())
}

fn write_published_marker(
    staging: &Path,
    destination: &Path,
    cover: &Path,
    total: usize,
    pages: usize,
    page_urls: &[String],
) -> Result<(), String> {
    use std::fmt::Write as _;

    let destination_text = destination.to_string_lossy();
    let cover_text = cover.to_string_lossy();
    if destination_text.contains(['\n', '\r'])
        || cover_text.contains(['\n', '\r'])
        || page_urls.iter().any(|url| url.contains(['\n', '\r']))
    {
        return Err("published archive path contains a newline".to_owned());
    }
    let mut text = format!(
        "destination={destination_text}\ncover={cover_text}\ntotal={total}\npages={pages}\n"
    );
    for url in page_urls {
        let _ = writeln!(text, "page={url}");
    }
    let marker = staging.join(".published");
    fs::write(&marker, text).map_err(|error| error.to_string())?;
    sync_file(&marker)?;
    sync_parent_dir(&marker)
}

fn read_published_archive(staging: &Path) -> Option<PublishedArchive> {
    let text = fs::read_to_string(staging.join(".published")).ok()?;
    let fields: Vec<(&str, &str)> = text
        .lines()
        .filter_map(|line| line.split_once('='))
        .collect();
    let value = |key: &str| {
        fields
            .iter()
            .find(|(name, _)| *name == key)
            .map(|(_, value)| *value)
    };
    let pages = value("pages")?.parse().ok()?;
    Some(PublishedArchive {
        destination: PathBuf::from(value("destination")?),
        cover: PathBuf::from(value("cover")?),
        total: value("total")
            .and_then(|total| total.parse().ok())
            .unwrap_or(pages),
        pages,
        page_urls: fields
            .iter()
            .filter(|(name, _)| *name == "page")
            .map(|(_, value)| (*value).to_owned())
            .collect(),
    })
}

fn published_matches(staging: &Path, marker: &PublishedArchive, current_urls: &[String]) -> bool {
    if marker.total != current_urls.len() {
        return false;
    }
    if !marker.page_urls.is_empty() {
        return marker.page_urls == current_urls;
    }
    read_pages_manifest(staging).is_some_and(|manifest| manifest == current_urls)
}

fn recover_or_discard_published(
    staging: &Path,
    current_urls: &[String],
) -> Option<PublishedArchive> {
    let marker = read_published_archive(staging)?;
    if marker.destination.is_file() {
        if published_matches(staging, &marker, current_urls) {
            return Some(marker);
        }
        let _ = fs::remove_dir_all(staging);
        let _ = fs::create_dir_all(staging);
    } else {
        let _ = fs::remove_file(staging.join(".published"));
    }
    None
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

#[expect(
    clippy::too_many_lines,
    reason = "linear resume, manifest and fetch sequence; per-page work is already delegated to stage_one"
)]
async fn stage_pages<F, Fut>(
    request: &ChapterRequest,
    staging: &Path,
    fetch: &Arc<F>,
    retry: &Retry,
    permits: &Arc<Semaphore>,
) -> Result<(Vec<StagedFile>, Vec<String>), (String, usize)>
where
    F: Fn(String, Vec<(String, String)>) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<Vec<u8>, String>> + Send + 'static,
{
    let total = request.page_urls.len();
    let manifest = spawn_blocking({
        let staging = staging.to_path_buf();
        move || read_pages_manifest(&staging)
    })
    .await
    .unwrap_or(None);
    let missing_manifest = manifest.is_none();
    let manifest_matches = match manifest.as_ref() {
        Some(urls) => urls == &request.page_urls,
        None => true,
    };
    let existing = if manifest_matches {
        spawn_blocking({
            let staging = staging.to_path_buf();
            move || existing_pages(&staging, total)
        })
        .await
        .unwrap_or_default()
    } else {
        let _ = spawn_blocking({
            let staging = staging.to_path_buf();
            move || {
                if let Ok(entries) = fs::read_dir(&staging) {
                    for entry in entries.flatten() {
                        let name = entry.file_name();
                        let name = name.to_string_lossy();
                        if name == ".pages" || name == "ComicInfo.xml" || name == "archive.cbz" {
                            continue;
                        }
                        let _ = fs::remove_file(entry.path());
                    }
                }
                let _ = fs::remove_file(pages_manifest(&staging));
            }
        })
        .await;
        HashMap::new()
    };
    let mut staged: Vec<StagedFile> = existing
        .iter()
        .map(|(number, extension)| StagedFile {
            url: request.page_urls[number - 1].clone(),
            number: *number,
            extension,
            file_name: format!("{number:03}.{extension}"),
        })
        .collect();
    if !manifest_matches || missing_manifest {
        let written = spawn_blocking({
            let staging = staging.to_path_buf();
            let urls = request.page_urls.clone();
            move || write_pages_manifest(&staging, &urls)
        })
        .await;
        match written {
            Ok(Ok(())) => {}
            Ok(Err(message)) => return Err((message, staged.len())),
            Err(error) => return Err((error.to_string(), staged.len())),
        }
    }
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
    Ok((staged, failed_urls))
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
    let published = spawn_blocking({
        let staging = paths.staging.clone();
        let page_urls = request.page_urls.clone();
        move || recover_or_discard_published(&staging, &page_urls)
    })
    .await
    .unwrap_or(None);
    if let Some(published) = published {
        let mut warning: Option<String> = None;
        if let Err(message) = job
            .finish(&paths.staging, published.total, published.pages)
            .await
        {
            warning = Some(format!("cannot record completed download job: {message}"));
        }
        if warning.is_none() {
            warning = flatten(
                spawn_blocking({
                    let staging = paths.staging.clone();
                    move || fs::remove_dir_all(staging)
                })
                .await,
            )
            .err()
            .map(|error| format!("cannot remove staging directory: {error}"));
        }
        return Ok(ChapterResult {
            path: published.destination,
            cover: published.cover,
            pages: published.pages,
            warning,
        });
    }

    let fetch = Arc::new(fetch);
    let (staged, failed_pages) =
        match stage_pages(&request, &paths.staging, &fetch, &retry, &page_permits).await {
            Ok(staged) => staged,
            Err((message, staged_count)) => {
                return Err(fail_chapter(
                    job,
                    Some(&paths.staging),
                    total,
                    staged_count,
                    &message,
                    Vec::new(),
                )
                .await);
            }
        };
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
            let staging = paths.staging.clone();
            let cover = cover.clone();
            let page_urls = request.page_urls.clone();
            move || {
                let destination = if destination.exists() {
                    unique_path(&destination)
                } else {
                    destination
                };
                write_published_marker(
                    &staging,
                    &destination,
                    &cover,
                    total,
                    downloaded,
                    &page_urls,
                )?;
                fs::rename(&assembled, &destination).map_err(|error| error.to_string())?;
                Ok::<_, String>(destination)
            }
        })
        .await,
    );
    let destination = match published {
        Ok(destination) => destination,
        Err(message) => {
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
    };
    let mut warning: Option<String> = None;
    if let Err(message) = job.finish(&paths.staging, total, downloaded).await {
        warning = Some(format!("cannot record completed download job: {message}"));
    }
    if warning.is_none() {
        warning = flatten(
            spawn_blocking({
                let staging = paths.staging.clone();
                move || fs::remove_dir_all(staging)
            })
            .await,
        )
        .err()
        .map(|error| format!("cannot remove staging directory: {error}"));
    }
    Ok(ChapterResult {
        path: destination,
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
            calls.iter().find(|(called, _)| called == url).map_or_else(
                || panic!("no fetch recorded for {url}"),
                |(_, headers)| headers.clone(),
            )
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

    #[test]
    fn sync_helpers_flush_files_and_report_missing_paths() {
        let root = tempfile::tempdir().expect("temporary directory");
        let file = root.path().join(".published");
        fs::write(&file, b"intent").expect("write marker");

        super::sync_file(&file).expect("sync existing file");
        super::sync_parent_dir(&file).expect("sync parent directory");
        assert!(super::sync_file(&root.path().join("missing")).is_err());
    }
}
