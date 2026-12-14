// SPDX-License-Identifier: GPL-3.0-or-later

//! Download queue setup, chapter resolution, page fetching, and CBZ summary output.

use std::{
    collections::HashMap,
    io::Write,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use serde_json::{Value, json};
use tokio::{
    sync::{Semaphore, mpsc},
    task::JoinSet,
};
use zxcp_bridge::{
    BridgeClient, BridgeError, Chapter, HttpFetcher, Page, SeriesUpdate, SourceInfo,
    SpawnTransport, headers_for_cross_origin,
};
use zxcp_core::library_version_supported;
use zxcp_download::{
    ChapterFailure, ChapterRequest, ChapterResult, FinishError, JobHandle, PAGE_CONCURRENCY, Retry,
    download_chapter, page_permits,
};
use zxcp_ext::{
    Store,
    store::{DownloadJob, InstalledExtension},
};

use crate::{
    bridge::{
        SelectedSource, close_arc_client, connect_client, drain_notifications, select_sources,
        source_candidate_label, sources_for_installed_all, write_notification,
    },
    config::DATABASE_FILE,
    output::{Failure, escape_terminal},
};

const NOTIFICATION_QUEUE: usize = 64;
const MAX_ACTIVE_SOURCES: usize = 3;
// The store claim lease is 1800 seconds; refresh well inside it.
const CLAIM_HEARTBEAT: Duration = Duration::from_secs(300);

/// Handle that writes job state from a blocking worker.
struct StoredJob {
    store: Arc<Mutex<Store>>,
    id: i64,
    token: Mutex<Option<String>>,
    heartbeat: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl StoredJob {
    fn stop_heartbeat(&self) {
        if let Ok(mut slot) = self.heartbeat.lock()
            && let Some(handle) = slot.take()
        {
            handle.abort();
        }
    }
}

impl Drop for StoredJob {
    fn drop(&mut self) {
        // A dropped run must stop renewing its claim, or takeover stays blocked.
        self.stop_heartbeat();
    }
}

fn blocking_result<T>(
    result: Result<Result<T, String>, tokio::task::JoinError>,
) -> Result<T, String> {
    match result {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(message)) => Err(message),
        Err(error) => Err(error.to_string()),
    }
}

impl JobHandle for StoredJob {
    fn start(
        &self,
        staging: &Path,
    ) -> impl std::future::Future<Output = Result<(), String>> + Send {
        let store = Arc::clone(&self.store);
        let heartbeat_store = Arc::clone(&self.store);
        let id = self.id;
        let staging = staging.to_string_lossy().into_owned();
        async move {
            let claimed = blocking_result(
                tokio::task::spawn_blocking(move || {
                    let store = store.lock().map_err(|error| error.to_string())?;
                    store
                        .mark_job_downloading(id, &staging)
                        .map_err(|error| error.to_string())
                })
                .await,
            )?;
            let mut held = self.token.lock().map_err(|error| error.to_string())?;
            *held = Some(claimed.clone());
            drop(held);
            // Renew the claim while the download runs so it cannot expire under a
            // live owner and be taken over mid-download.
            let heartbeat = tokio::spawn(async move {
                let mut tick = tokio::time::interval(CLAIM_HEARTBEAT);
                tick.tick().await;
                loop {
                    tick.tick().await;
                    let refreshed = {
                        let store = Arc::clone(&heartbeat_store);
                        let token = claimed.clone();
                        tokio::task::spawn_blocking(move || {
                            let store = store.lock().map_err(|error| error.to_string())?;
                            store
                                .refresh_job_claim(id, &token)
                                .map_err(|error| error.to_string())
                        })
                        .await
                    };
                    if !matches!(refreshed, Ok(Ok(()))) {
                        break;
                    }
                }
            });
            let mut slot = self.heartbeat.lock().map_err(|error| error.to_string())?;
            *slot = Some(heartbeat);
            Ok(())
        }
    }

    fn finish(
        &self,
        staging: &Path,
        total: usize,
        downloaded: usize,
    ) -> impl std::future::Future<Output = Result<(), FinishError>> + Send {
        let store = Arc::clone(&self.store);
        let id = self.id;
        let staging = staging.to_string_lossy().into_owned();
        async move {
            self.stop_heartbeat();
            let token = self
                .token
                .lock()
                .map_err(|error| FinishError::Other(error.to_string()))?
                .clone()
                .ok_or_else(|| {
                    FinishError::ClaimLost(format!(
                        "job {id} was not started by this run; retry the download"
                    ))
                })?;
            match tokio::task::spawn_blocking(move || {
                let store = store
                    .lock()
                    .map_err(|error| FinishError::Other(error.to_string()))?;
                store
                    .finish_job_claimed(
                        id,
                        &token,
                        &staging,
                        i64::try_from(total).unwrap_or(i64::MAX),
                        i64::try_from(downloaded).unwrap_or(i64::MAX),
                    )
                    .map_err(|error| match error {
                        zxcp_ext::Error::JobClaimLost { .. }
                        | zxcp_ext::Error::JobNotFound { .. } => {
                            FinishError::ClaimLost(error.to_string())
                        }
                        error => FinishError::Other(error.to_string()),
                    })
            })
            .await
            {
                Ok(result) => result,
                Err(error) => Err(FinishError::Other(error.to_string())),
            }
        }
    }

    fn fail(
        &self,
        staging: Option<&Path>,
        total: usize,
        downloaded: usize,
        error: &str,
    ) -> impl std::future::Future<Output = Result<(), String>> + Send {
        let store = Arc::clone(&self.store);
        let id = self.id;
        let staging = staging.map_or_else(String::new, |path| path.to_string_lossy().into_owned());
        let message = error.to_owned();
        async move {
            self.stop_heartbeat();
            let held = self
                .token
                .lock()
                .map_err(|error| error.to_string())?
                .clone();
            // Prep failures happen before download_chapter claims the job, so
            // claim here first. A live claim by another run stays untouched
            // (nothing to record); any other outcome records the failure.
            let token = match held {
                Some(token) => token,
                None => {
                    let claim_store = Arc::clone(&store);
                    let claim_staging = staging.clone();
                    let claimed = blocking_result(
                        tokio::task::spawn_blocking(move || {
                            let store = claim_store.lock().map_err(|error| error.to_string())?;
                            match store.mark_job_downloading(id, &claim_staging) {
                                Ok(token) => Ok(Some(token)),
                                Err(zxcp_ext::Error::JobAlreadyClaimed { .. }) => Ok(None),
                                Err(error) => Err(error.to_string()),
                            }
                        })
                        .await,
                    )?;
                    match claimed {
                        Some(token) => token,
                        None => return Ok(()),
                    }
                }
            };
            blocking_result(
                tokio::task::spawn_blocking(move || {
                    let store = store.lock().map_err(|error| error.to_string())?;
                    store
                        .fail_job_claimed(
                            id,
                            &token,
                            &staging,
                            i64::try_from(total).unwrap_or(i64::MAX),
                            i64::try_from(downloaded).unwrap_or(i64::MAX),
                            &message,
                        )
                        .map_err(|error| error.to_string())
                })
                .await,
            )
        }
    }
}

fn prepare_download(
    database: &Path,
    selector: Option<&str>,
) -> Result<(Vec<InstalledExtension>, Vec<String>), String> {
    let store = Store::open(database).map_err(|error| error.to_string())?;
    let mut installed = store.list_installed().map_err(|error| error.to_string())?;
    // A colon prefix naming an installed package lists sources only for that
    // package; any other prefix stays part of a whole source name.
    let named_package = selector
        .and_then(|value| value.split_once(':'))
        .map(|(package, _)| package.to_owned())
        .filter(|package| installed.iter().any(|row| &row.package == package));
    if let Some(package) = &named_package {
        installed.retain(|row| row.package == *package);
    }
    let declared = installed
        .iter()
        .filter(|row| !row.extension_lib.is_empty())
        .map(|row| row.extension_lib.clone())
        .collect();
    Ok((installed, declared))
}

fn enqueue_job(
    database: &Path,
    chapter_url: &str,
    manga_url: &str,
    candidate: &SourceCandidate,
) -> Result<i64, String> {
    let store = Store::open(database).map_err(|error| error.to_string())?;
    if let Some(job) = store
        .find_unfinished_job_for(chapter_url, &candidate.source.id, &candidate.jar_path)
        .map_err(|error| error.to_string())?
    {
        return Ok(job.id);
    }
    store
        .insert_job_with_source(
            chapter_url,
            manga_url,
            &candidate.source.name,
            Some(&candidate.source.id),
            Some(&candidate.jar_path),
        )
        .map_err(|error| error.to_string())
}

fn page_image_url(page: &Page) -> &str {
    page.image_url
        .as_deref()
        .filter(|url| !url.is_empty())
        .unwrap_or(&page.url)
}

fn choose_cover_fallback_headers(
    page: &Page,
    fallback: Vec<(String, String)>,
) -> Vec<(String, String)> {
    let pairs = page.header_pairs();
    if pairs.is_empty() { fallback } else { pairs }
}

async fn select_cover_fallback(
    client: &BridgeClient,
    jar: &Path,
    source_id: &str,
    update: &SeriesUpdate,
    chapter: &Chapter,
    pages: &[Page],
    headers: &[(String, String)],
) -> Result<(Option<String>, Option<String>, Vec<(String, String)>), PrepFailure> {
    let cover_url =
        (!update.manga.thumbnail_url.trim().is_empty()).then(|| update.manga.thumbnail_url.clone());
    let mut cover_fallback_headers = headers.to_vec();
    let cover_fallback_url = if cover_url.is_some() {
        if let Some(page) = pages.first() {
            cover_fallback_headers = choose_cover_fallback_headers(page, headers.to_vec());
        }
        pages.first().map(|page| page_image_url(page).to_owned())
    } else {
        match update.chapters.first() {
            Some(first) if first.url == chapter.url => {
                if let Some(page) = pages.first() {
                    cover_fallback_headers = choose_cover_fallback_headers(page, headers.to_vec());
                }
                pages.first().map(|page| page_image_url(page).to_owned())
            }
            Some(first) => {
                let first_list = client
                    .get_page_list_with_headers(jar, source_id, &first.url)
                    .await
                    .map_err(PrepFailure::Bridge)?;
                cover_fallback_headers = first_list.pages.first().map_or_else(
                    || first_list.header_pairs(),
                    |page| choose_cover_fallback_headers(page, first_list.header_pairs()),
                );
                first_list
                    .pages
                    .first()
                    .map(|page| page_image_url(page).to_owned())
            }
            None => None,
        }
    };
    Ok((cover_url, cover_fallback_url, cover_fallback_headers))
}

fn series_url_candidate(chapter_url: &str) -> String {
    chapter_url
        .rsplit_once('/')
        .filter(|(prefix, _)| !prefix.is_empty())
        .map_or_else(|| chapter_url.to_owned(), |(prefix, _)| prefix.to_owned())
}

/// Returns every parent prefix of a chapter URL, longest first.
///
/// Sources nest chapter URLs at different depths, such as one segment below
/// the series URL or below a chapter segment. Resolution tries the nearest
/// parents first and stops at the first series containing the chapter.
fn parent_prefixes(url: &str) -> Vec<String> {
    let mut prefixes = Vec::new();
    let mut rest = url;
    while let Some(index) = rest.rfind('/') {
        rest = &rest[..index];
        if rest.is_empty() || rest.ends_with(":/") {
            break;
        }
        prefixes.push(rest.to_owned());
    }
    prefixes
}

/// Parses a comma-separated list of positive whole-second page retry delays.
///
/// # Errors
///
/// Returns a description when the list is empty, malformed, or contains zero.
pub fn parse_retry_delays(input: &str) -> Result<Vec<Duration>, String> {
    let delays: Vec<Duration> = input
        .split(',')
        .map(|part| {
            let seconds: u64 = part
                .trim()
                .parse()
                .map_err(|_| format!("invalid retry delay: {part}"))?;
            if seconds == 0 {
                return Err("retry delays must be positive".to_owned());
            }
            Ok(Duration::from_secs(seconds))
        })
        .collect::<Result<_, String>>()?;
    if delays.is_empty() {
        return Err("at least one retry delay is required".to_owned());
    }
    Ok(delays)
}

#[derive(Clone)]
struct SourceCandidate {
    package: String,
    jar_path: String,
    source: SourceInfo,
}

struct ResolvedChapter {
    update: SeriesUpdate,
    chapter: Chapter,
    pages: Vec<Page>,
    headers: Vec<(String, String)>,
    cover_url: Option<String>,
    cover_fallback_url: Option<String>,
    cover_headers: Vec<(String, String)>,
    cover_fallback_headers: Vec<(String, String)>,
}

enum PrepFailure {
    Message(String),
    Bridge(BridgeError),
}

struct ChapterOutcome {
    job_id: i64,
    chapter_url: String,
    source: String,
    series: String,
    chapter_number: f32,
    result: Result<ChapterResult, ChapterFailure>,
}

#[derive(Clone)]
struct DownloadContext {
    client: Arc<BridgeClient>,
    fetcher: Arc<HttpFetcher>,
    database: PathBuf,
    output: PathBuf,
    padding_width: usize,
    source_permits: Arc<Semaphore>,
    page_permits: Arc<Semaphore>,
    retry: Retry,
}

async fn source_catalog(
    client: Arc<BridgeClient>,
    installed: &[InstalledExtension],
) -> Result<(Vec<SourceCandidate>, Vec<String>), String> {
    let mut candidates = Vec::new();
    let mut warnings = Vec::new();
    let listings = sources_for_installed_all(client, installed).await;
    for (record, listing) in installed.iter().zip(listings) {
        match listing {
            Ok(sources) => {
                for source in sources {
                    candidates.push(SourceCandidate {
                        package: record.package.clone(),
                        jar_path: record.jar_path.clone(),
                        source,
                    });
                }
            }
            Err(error) if error.is_bridge_failure() => {
                return Err(format!(
                    "cannot list sources for {}: {error}",
                    record.package
                ));
            }
            Err(error) => warnings.push(format!(
                "cannot list sources for {}: {error}",
                record.package
            )),
        }
    }
    Ok((candidates, warnings))
}

async fn resolve_chapter(
    client: &BridgeClient,
    jar: &Path,
    source_id: &str,
    chapter_url: &str,
    manga_url: &str,
) -> Result<ResolvedChapter, PrepFailure> {
    let derived = series_url_candidate(chapter_url);
    let mut detail_urls = Vec::new();
    for candidate in [manga_url.to_owned(), derived, chapter_url.to_owned()] {
        if !candidate.trim().is_empty() && !detail_urls.contains(&candidate) {
            detail_urls.push(candidate);
        }
    }
    for candidate in parent_prefixes(chapter_url) {
        if !candidate.trim().is_empty() && !detail_urls.contains(&candidate) {
            detail_urls.push(candidate);
        }
    }
    let mut resolved: Option<(SeriesUpdate, usize)> = None;
    let mut last_error: Option<BridgeError> = None;
    for detail_url in detail_urls {
        match client.get_manga_update(jar, source_id, &detail_url).await {
            Ok(update) => {
                if let Some(position) = update
                    .chapters
                    .iter()
                    .position(|chapter| chapter.url == chapter_url)
                {
                    resolved = Some((update, position));
                    break;
                }
            }
            Err(error) => last_error = Some(error),
        }
    }
    let Some((update, position)) = resolved else {
        return Err(match last_error {
            Some(error) => PrepFailure::Bridge(error),
            None => {
                PrepFailure::Message(format!("no chapter with URL {chapter_url} in this series"))
            }
        });
    };
    let chapter = update.chapters[position].clone();
    let page_list = client
        .get_page_list_with_headers(jar, source_id, &chapter.url)
        .await
        .map_err(PrepFailure::Bridge)?;
    let headers = page_list.header_pairs();
    let pages = page_list.pages;
    if pages.is_empty() {
        return Err(PrepFailure::Message(format!(
            "chapter has no pages: {chapter_url}"
        )));
    }
    let (cover_url, cover_fallback_url, cover_fallback_headers) =
        select_cover_fallback(client, jar, source_id, &update, &chapter, &pages, &headers).await?;
    // Page-list headers were authorized for the chapter origin; a thumbnail
    // on another origin receives only the cross-origin allowlist.
    let cover_headers = match &cover_url {
        Some(url) => headers_for_cross_origin(url, &chapter.url, &headers),
        None => headers.clone(),
    };
    if cover_url.is_none() && cover_fallback_url.is_none() {
        return Err(PrepFailure::Message(format!(
            "no cover is available for {chapter_url}"
        )));
    }
    Ok(ResolvedChapter {
        update,
        chapter,
        pages,
        headers,
        cover_url,
        cover_fallback_url,
        cover_headers,
        cover_fallback_headers,
    })
}

fn failure_outcome(
    job: &DownloadJob,
    series: String,
    chapter_number: f32,
    failure: ChapterFailure,
) -> ChapterOutcome {
    ChapterOutcome {
        job_id: job.id,
        chapter_url: job.chapter_url.clone(),
        source: job.source.clone(),
        series,
        chapter_number,
        result: Err(failure),
    }
}

async fn record_failure(handle: &StoredJob, staging: Option<&Path>, message: &str) -> String {
    match handle.fail(staging, 0, 0, message).await {
        Ok(()) => message.to_owned(),
        Err(error) => {
            format!(
                "{message}; failed to record the failure for job {}: {error}",
                handle.id
            )
        }
    }
}

async fn resume_directory(path: Option<&str>) -> Option<PathBuf> {
    let raw = path.filter(|value| !value.trim().is_empty())?;
    let candidate = PathBuf::from(raw);
    let name = candidate.file_name()?.to_str()?;
    if !name.starts_with(".staging") {
        return None;
    }
    let check = candidate.clone();
    match tokio::task::spawn_blocking(move || check.is_dir()).await {
        Ok(true) => Some(candidate),
        _ => None,
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "resume lookup, chapter resolution, and page download form one source group"
)]
async fn run_source_group(
    jobs: Vec<DownloadJob>,
    candidate: SourceCandidate,
    context: DownloadContext,
) -> (Vec<ChapterOutcome>, Option<BridgeError>) {
    let Ok(_slot) = Arc::clone(&context.source_permits).acquire_owned().await else {
        let failure = ChapterFailure {
            message: "downloads stopped: the source download limit closed while waiting".to_owned(),
            staging: None,
            failed_pages: Vec::new(),
        };
        return (
            jobs.iter()
                .map(|job| failure_outcome(job, String::new(), 0.0, failure.clone()))
                .collect(),
            None,
        );
    };
    let store = match tokio::task::spawn_blocking({
        let database = context.database.clone();
        move || Store::open(database)
    })
    .await
    {
        Ok(Ok(store)) => Arc::new(Mutex::new(store)),
        Ok(Err(error)) => {
            let failure = ChapterFailure {
                message: error.to_string(),
                staging: None,
                failed_pages: Vec::new(),
            };
            return (
                jobs.iter()
                    .map(|job| failure_outcome(job, String::new(), 0.0, failure.clone()))
                    .collect(),
                None,
            );
        }
        Err(error) => {
            let failure = ChapterFailure {
                message: error.to_string(),
                staging: None,
                failed_pages: Vec::new(),
            };
            return (
                jobs.iter()
                    .map(|job| failure_outcome(job, String::new(), 0.0, failure.clone()))
                    .collect(),
                None,
            );
        }
    };
    let mut outcomes = Vec::new();
    for job in jobs {
        let handle = StoredJob {
            store: Arc::clone(&store),
            id: job.id,
            token: Mutex::new(None),
            heartbeat: Mutex::new(None),
        };
        // A job still marked downloading may belong to a live run or to one whose
        // claim lease has expired. Offer its staging directory as the resume
        // candidate either way: the download layer writes nothing into it until
        // this run's claim succeeds, so a live owner's staging stays untouched,
        // while a takeover can recover the predecessor's published archive or
        // resume its staged pages instead of starting over.
        let mut resume = resume_directory(job.staging_path.as_deref()).await;
        if resume.is_none() {
            let chapter_url = job.chapter_url.clone();
            let source_id = job.source_id.clone();
            let jar_path = job.jar_path.clone();
            let prior = tokio::task::spawn_blocking({
                let database = context.database.clone();
                move || {
                    let store = Store::open(database).map_err(|error| error.to_string())?;
                    store
                        .find_latest_job_staging(
                            &chapter_url,
                            source_id.as_deref(),
                            jar_path.as_deref(),
                        )
                        .map_err(|error| error.to_string())
                }
            })
            .await;
            if let Ok(Ok(path)) = prior {
                resume = resume_directory(path.as_deref()).await;
            }
        }
        let resolved = match resolve_chapter(
            &context.client,
            Path::new(&candidate.jar_path),
            &candidate.source.id,
            &job.chapter_url,
            &job.manga_url,
        )
        .await
        {
            Ok(resolved) => resolved,
            Err(PrepFailure::Bridge(error)) if error.is_bridge_failure() => {
                // Record this job too: the row must not sit in its pre-claim
                // state with no record of why the run stopped here. A live
                // claim by another run makes this a no-op by design.
                let _ = record_failure(&handle, resume.as_deref(), &error.to_string()).await;
                return (outcomes, Some(error));
            }
            Err(PrepFailure::Bridge(error)) => {
                let message = error.to_string();
                let message = record_failure(&handle, resume.as_deref(), &message).await;
                outcomes.push(failure_outcome(
                    &job,
                    job.manga_url.clone(),
                    0.0,
                    ChapterFailure {
                        message,
                        staging: resume,
                        failed_pages: Vec::new(),
                    },
                ));
                continue;
            }
            Err(PrepFailure::Message(message)) => {
                let message = record_failure(&handle, resume.as_deref(), &message).await;
                outcomes.push(failure_outcome(
                    &job,
                    job.manga_url.clone(),
                    0.0,
                    ChapterFailure {
                        message,
                        staging: resume,
                        failed_pages: Vec::new(),
                    },
                ));
                continue;
            }
        };
        let request = ChapterRequest {
            output: context.output.clone(),
            chapter_url: job.chapter_url.clone(),
            source: job.source.clone(),
            series_title: resolved.update.manga.title.clone(),
            series_author: resolved.update.manga.author.clone(),
            series_artist: resolved.update.manga.artist.clone(),
            series_description: resolved.update.manga.description.clone(),
            series_genre: resolved.update.manga.genre.clone(),
            chapter_number: resolved.chapter.chapter_number,
            chapter_name: resolved.chapter.name.clone(),
            chapter_scanlator: resolved.chapter.scanlator.clone(),
            page_urls: resolved
                .pages
                .iter()
                .map(|page| page_image_url(page).to_owned())
                .collect(),
            page_headers: resolved
                .pages
                .iter()
                .map(|page| {
                    let pairs = page.header_pairs();
                    if pairs.is_empty() {
                        resolved.headers.clone()
                    } else {
                        pairs
                    }
                })
                .collect(),
            cover_url: resolved.cover_url,
            cover_fallback_url: resolved.cover_fallback_url,
            cover_headers: resolved.cover_headers,
            cover_fallback_headers: resolved.cover_fallback_headers,
            resume_staging: resume,
        };
        let page_fetcher = Arc::clone(&context.fetcher);
        let fetch = move |url: String, headers: Vec<(String, String)>| {
            let fetcher = Arc::clone(&page_fetcher);
            async move {
                match tokio::task::spawn_blocking(move || {
                    fetcher
                        .fetch_with_headers(&url, &headers)
                        .map_err(|error| error.to_string())
                })
                .await
                {
                    Ok(Ok(bytes)) => Ok(bytes),
                    Ok(Err(message)) => Err(message),
                    Err(error) => Err(error.to_string()),
                }
            }
        };
        let result = download_chapter(
            request,
            context.padding_width,
            fetch,
            &handle,
            context.retry.clone(),
            Arc::clone(&context.page_permits),
        )
        .await;
        outcomes.push(ChapterOutcome {
            job_id: job.id,
            chapter_url: job.chapter_url.clone(),
            source: job.source.clone(),
            series: resolved.update.manga.title.clone(),
            chapter_number: resolved.chapter.chapter_number,
            result,
        });
    }
    (outcomes, None)
}

fn chapter_json(outcome: &ChapterOutcome, result: &ChapterResult) -> Value {
    json!({
        "source": outcome.source,
        "series": outcome.series,
        "chapter": outcome.chapter_number,
        "chapterUrl": outcome.chapter_url,
        "path": result.path,
        "cover": result.cover,
        "pages": result.pages,
        "job": outcome.job_id,
    })
}

fn download_human_lines(outcomes: &[ChapterOutcome]) -> Vec<String> {
    let mut human = Vec::new();
    for outcome in outcomes.iter().filter(|outcome| outcome.result.is_ok()) {
        if let Ok(result) = &outcome.result {
            if let Some(warning) = &result.warning {
                human.push(format!("warning: {}", escape_terminal(warning)));
            }
            human.push(format!(
                "CHAPTER={} PATH={} COVER={} PAGES={}",
                outcome.chapter_number,
                escape_terminal(&result.path.display().to_string()),
                escape_terminal(&result.cover.display().to_string()),
                result.pages
            ));
        }
    }
    for outcome in outcomes.iter().filter(|outcome| outcome.result.is_err()) {
        if let Err(failure) = &outcome.result {
            human.push(format!(
                "FAILED={} MESSAGE={}",
                escape_terminal(&outcome.chapter_url),
                escape_terminal(&failure.message)
            ));
        }
    }
    human
}

fn download_outcome_lists(outcomes: &[ChapterOutcome]) -> (Vec<Value>, Vec<Value>) {
    let mut succeeded = Vec::new();
    let mut failed = Vec::new();
    for outcome in outcomes {
        match &outcome.result {
            Ok(result) => succeeded.push(chapter_json(outcome, result)),
            Err(failure) => {
                let mut item = chapter_json(
                    outcome,
                    &ChapterResult {
                        path: PathBuf::new(),
                        cover: PathBuf::new(),
                        pages: 0,
                        warning: None,
                    },
                );
                item["message"] = json!(failure.message);
                if let Some(staging) = &failure.staging {
                    item["staging"] = json!(staging);
                }
                item["failedPages"] = json!(failure.failed_pages);
                failed.push(item);
            }
        }
    }
    (succeeded, failed)
}

fn emit_download_summary(
    outcomes: &[ChapterOutcome],
    json: bool,
    stdout: &mut (dyn Write + Send),
    stderr: &mut (dyn Write + Send),
) -> i32 {
    let succeeded: Vec<_> = outcomes
        .iter()
        .filter(|outcome| outcome.result.is_ok())
        .collect();
    let failed: Vec<_> = outcomes
        .iter()
        .filter(|outcome| outcome.result.is_err())
        .collect();
    let failure = if failed.is_empty() {
        None
    } else if succeeded.is_empty() {
        Some(Failure::Error)
    } else {
        Some(Failure::PartialDownload)
    };
    let code = failure.map_or(0, Failure::exit_code);
    let mut human = download_human_lines(outcomes);
    if human.is_empty() {
        human.push("no chapters to download".to_owned());
    }
    let data = if json {
        if failed.is_empty() {
            if succeeded.len() == 1 {
                let outcome = succeeded[0];
                if let Ok(result) = &outcome.result {
                    let mut object = chapter_json(outcome, result);
                    object["ok"] = json!(true);
                    object["command"] = json!("download");
                    object
                } else {
                    json!({ "ok": true, "command": "download", "chapters": [] })
                }
            } else {
                let chapters: Vec<_> = succeeded
                    .iter()
                    .filter_map(|outcome| {
                        outcome
                            .result
                            .as_ref()
                            .ok()
                            .map(|result| chapter_json(outcome, result))
                    })
                    .collect();
                json!({ "ok": true, "command": "download", "chapters": chapters })
            }
        } else {
            let (successes, failures) = download_outcome_lists(outcomes);
            let Some((first, first_failure)) = failed.iter().find_map(|outcome| {
                outcome
                    .result
                    .as_ref()
                    .err()
                    .map(|failure| (outcome, failure))
            }) else {
                return Failure::Error.report(
                    stdout,
                    stderr,
                    "download failure was not recorded",
                    json,
                );
            };
            let mut details = json!({
                "job": first.job_id,
                "chapterUrl": first.chapter_url,
                "failed": failures,
                "succeeded": successes,
            });
            if let Some(staging) = &first_failure.staging {
                details["staging"] = json!(staging);
            }
            if !first_failure.failed_pages.is_empty() {
                details["failedPages"] = json!(first_failure.failed_pages);
            }
            let message = if failure == Some(Failure::PartialDownload) {
                "some chapters failed".to_owned()
            } else {
                first_failure.message.clone()
            };
            json!({
                "ok": false,
                "code": failure.map_or("error", Failure::code),
                "message": message,
                "details": details,
            })
        }
    } else {
        Value::Null
    };
    let written = if json {
        let _ = writeln!(stderr, "{}", human.join("\n"));
        writeln!(stdout, "{data}")
    } else {
        writeln!(stdout, "{}", human.join("\n"))
    };
    match written {
        Ok(()) => code,
        Err(error) => Failure::Error.report_write_failure(stderr, &error.to_string(), json),
    }
}

/// Arguments supplied to the download queue.
pub(crate) struct DownloadOptions<'a> {
    /// Chapter URL requested by the caller, when one was supplied.
    pub(crate) url: Option<&'a str>,
    /// Source id or name that limits resolution.
    pub(crate) selector: Option<&'a str>,
    /// Output directory chosen by the caller.
    pub(crate) output: &'a Path,
    /// Minimum digit count of the integer part of the Chapter number.
    pub(crate) padding_width: usize,
    /// Comma-separated page retry delays in seconds.
    pub(crate) retry_delays: &'a str,
    /// Directory that holds metadata.
    pub(crate) data_dir: &'a Path,
    /// Factory used to start the bridge.
    pub(crate) factory: SpawnTransport,
    /// Whether stdout carries exactly one JSON object.
    pub(crate) json: bool,
    /// Whether to suppress NDJSON progress notices.
    pub(crate) no_progress: bool,
}

#[expect(
    clippy::too_many_lines,
    reason = "queue setup, source grouping, and concurrent chapter runs form one download"
)]
pub(crate) async fn run_download(
    options: DownloadOptions<'_>,
    stdout: &mut (dyn Write + Send),
    stderr: &mut (dyn Write + Send),
) -> i32 {
    let DownloadOptions {
        url,
        selector,
        output,
        padding_width,
        retry_delays,
        data_dir,
        factory,
        json,
        no_progress,
    } = options;
    if url.is_some_and(|value| value.trim().is_empty()) {
        return Failure::Usage.report(stdout, stderr, "chapter URL must not be empty", json);
    }
    if selector.is_some_and(|value| value.trim().is_empty()) {
        return Failure::Usage.report(stdout, stderr, "--source must not be empty", json);
    }
    if padding_width == 0 {
        return Failure::Usage.report(stdout, stderr, "padding width must be positive", json);
    }
    let delays = match parse_retry_delays(retry_delays) {
        Ok(delays) => delays,
        Err(message) => return Failure::Usage.report(stdout, stderr, &message, json),
    };
    let database = data_dir.join(DATABASE_FILE);
    let prepared = tokio::task::spawn_blocking({
        let database = database.clone();
        let selector = selector.map(str::to_owned);
        move || prepare_download(&database, selector.as_deref())
    })
    .await;
    let (installed, declared) = match prepared {
        Ok(Ok(rows)) => rows,
        Ok(Err(message)) => return Failure::Error.report(stdout, stderr, &message, json),
        Err(error) => return Failure::Error.report(stdout, stderr, &error.to_string(), json),
    };

    let (sink, mut receiver) = mpsc::channel(NOTIFICATION_QUEUE);
    let client = match connect_client(
        factory,
        declared
            .iter()
            .find(|v| library_version_supported(v))
            .map(String::as_str),
        Some(sink),
    )
    .await
    {
        Ok(client) => Arc::new(client),
        Err(error) => {
            drain_notifications(&mut receiver, stderr, no_progress);
            return Failure::BridgeUnavailable.report(stdout, stderr, &error.to_string(), json);
        }
    };
    let mut closed = false;
    let catalog_result = {
        let catalog_task = source_catalog(Arc::clone(&client), &installed);
        tokio::pin!(catalog_task);
        loop {
            tokio::select! {
                notice = receiver.recv(), if !closed => match notice {
                    Some(notice) => write_notification(&notice, stderr, no_progress),
                    None => closed = true,
                },
                result = &mut catalog_task => break result,
            }
        }
    };
    let (catalog, warnings) = match catalog_result {
        Ok(catalog) => catalog,
        Err(error) => {
            drain_notifications(&mut receiver, stderr, no_progress);
            return Failure::BridgeUnavailable.report(stdout, stderr, &error.to_string(), json);
        }
    };
    for warning in warnings {
        let _ = writeln!(stderr, "warning: {warning}");
        let _ = stderr.flush();
    }

    // A selector on a queued run limits which jobs run. It uses the same
    // selection and the same no-match outcome as the URL form.
    let queued_selection: Option<Vec<SelectedSource>> = match (url, selector) {
        (None, Some(value)) => {
            let selected = select_sources(
                catalog
                    .iter()
                    .map(|candidate| SelectedSource {
                        package: candidate.package.clone(),
                        jar_path: candidate.jar_path.clone(),
                        source: candidate.source.clone(),
                    })
                    .collect(),
                Some(value),
            );
            if selected.is_empty() {
                drain_notifications(&mut receiver, stderr, no_progress);
                return Failure::Usage.report(
                    stdout,
                    stderr,
                    &format!(
                        "no source matches {value}; pass --source PACKAGE:SOURCE_ID to name one package"
                    ),
                    json,
                );
            }
            Some(selected)
        }
        _ => None,
    };

    let mut target_job_id: Option<i64> = None;
    if let Some(url) = url {
        let selected = select_sources(
            catalog
                .iter()
                .map(|candidate| SelectedSource {
                    package: candidate.package.clone(),
                    jar_path: candidate.jar_path.clone(),
                    source: candidate.source.clone(),
                })
                .collect(),
            selector,
        );
        let matches: Vec<SourceCandidate> = selected
            .iter()
            .filter_map(|wanted| {
                catalog.iter().find(|candidate| {
                    candidate.package == wanted.package
                        && candidate.jar_path == wanted.jar_path
                        && candidate.source.id == wanted.source.id
                })
            })
            .cloned()
            .collect();
        if matches.len() > 1 {
            let candidates: Vec<_> = selected.iter().map(source_candidate_label).collect();
            drain_notifications(&mut receiver, stderr, no_progress);
            return Failure::Error.report(
                stdout,
                stderr,
                &format!(
                    "source is ambiguous; pass --source with one of: {}",
                    candidates.join(", ")
                ),
                json,
            );
        }
        let Some(candidate) = matches.into_iter().next() else {
            let (message, failure) = match selector {
                Some(value) => (
                    format!(
                        "no source matches {value}; pass --source PACKAGE:SOURCE_ID to name one package"
                    ),
                    Failure::Usage,
                ),
                None => (
                    "no source is available; install an extension first".to_owned(),
                    Failure::Error,
                ),
            };
            drain_notifications(&mut receiver, stderr, no_progress);
            return failure.report(stdout, stderr, &message, json);
        };
        let manga_url = series_url_candidate(url);
        let enqueued = tokio::task::spawn_blocking({
            let database = database.clone();
            let chapter_url = url.to_owned();
            let candidate = candidate.clone();
            move || enqueue_job(&database, &chapter_url, &manga_url, &candidate)
        })
        .await;
        match enqueued {
            Ok(Ok(id)) => {
                target_job_id = Some(id);
            }
            Ok(Err(message)) => {
                drain_notifications(&mut receiver, stderr, no_progress);
                return Failure::Error.report(stdout, stderr, &message, json);
            }
            Err(error) => {
                drain_notifications(&mut receiver, stderr, no_progress);
                return Failure::Error.report(stdout, stderr, &error.to_string(), json);
            }
        }
    }

    let queued = tokio::task::spawn_blocking({
        let database = database.clone();
        move || {
            let store = Store::open(database).map_err(|error| error.to_string())?;
            store
                .find_unfinished_jobs()
                .map_err(|error| error.to_string())
        }
    })
    .await;
    let jobs = match queued {
        Ok(Ok(jobs)) => jobs,
        Ok(Err(message)) => return Failure::Error.report(stdout, stderr, &message, json),
        Err(error) => return Failure::Error.report(stdout, stderr, &error.to_string(), json),
    };
    let jobs = if let Some(id) = target_job_id {
        jobs.into_iter().filter(|job| job.id == id).collect()
    } else {
        jobs
    };
    let jobs = if let Some(selected) = &queued_selection {
        jobs.into_iter()
            .filter(|job| {
                let candidate = if let (Some(id), Some(jar)) = (&job.source_id, &job.jar_path) {
                    catalog
                        .iter()
                        .find(|candidate| candidate.source.id == *id && candidate.jar_path == *jar)
                } else {
                    let by_name: Vec<_> = catalog
                        .iter()
                        .filter(|candidate| candidate.source.name == job.source)
                        .collect();
                    if by_name.len() == 1 {
                        Some(by_name[0])
                    } else {
                        None
                    }
                };
                candidate.is_some_and(|candidate| {
                    selected.iter().any(|wanted| {
                        wanted.package == candidate.package
                            && wanted.jar_path == candidate.jar_path
                            && wanted.source.id == candidate.source.id
                    })
                })
            })
            .collect()
    } else {
        jobs
    };
    let mut groups: HashMap<(String, String), (SourceCandidate, Vec<DownloadJob>)> = HashMap::new();
    let mut outcomes = Vec::new();
    for job in jobs {
        let candidate = if let (Some(id), Some(jar)) = (&job.source_id, &job.jar_path) {
            catalog
                .iter()
                .find(|candidate| candidate.source.id == *id && candidate.jar_path == *jar)
        } else {
            let matches: Vec<_> = catalog
                .iter()
                .filter(|candidate| candidate.source.name == job.source)
                .collect();
            if matches.len() == 1 {
                Some(matches[0])
            } else {
                None
            }
        };
        if let Some(candidate) = candidate {
            let key = (
                job.source_id
                    .clone()
                    .unwrap_or_else(|| candidate.source.id.clone()),
                job.jar_path
                    .clone()
                    .unwrap_or_else(|| candidate.jar_path.clone()),
            );
            let group = groups
                .entry(key)
                .or_insert_with(|| (candidate.clone(), Vec::new()));
            group.1.push(job);
        } else {
            let message = format!("no source is available for {}", job.source);
            let failure = ChapterFailure {
                message: message.clone(),
                staging: job.staging_path.as_ref().map(PathBuf::from),
                failed_pages: Vec::new(),
            };
            let record = tokio::task::spawn_blocking({
                let database = database.clone();
                let id = job.id;
                let staging = job.staging_path.clone().unwrap_or_default();
                move || {
                    let store = Store::open(database).map_err(|error| error.to_string())?;
                    // Claim before recording: a job this run does not hold stays
                    // untouched for the run that owns it.
                    match store.mark_job_downloading(id, &staging) {
                        Ok(token) => store
                            .fail_job_claimed(id, &token, &staging, 0, 0, &message)
                            .map_err(|error| error.to_string()),
                        Err(zxcp_ext::Error::JobAlreadyClaimed { .. }) => Ok(()),
                        Err(error) => Err(error.to_string()),
                    }
                }
            })
            .await;
            if let Ok(Err(message)) = record {
                let _ = writeln!(stderr, "warning: {message}");
            }
            outcomes.push(failure_outcome(&job, job.manga_url.clone(), 0.0, failure));
        }
    }

    let context = DownloadContext {
        client,
        fetcher: Arc::new(HttpFetcher),
        database,
        output: output.to_path_buf(),
        padding_width,
        source_permits: Arc::new(Semaphore::new(MAX_ACTIVE_SOURCES.max(1))),
        page_permits: page_permits(PAGE_CONCURRENCY),
        retry: Retry::new(delays),
    };
    let mut tasks = JoinSet::new();
    for (_name, (candidate, jobs)) in groups {
        tasks.spawn(run_source_group(jobs, candidate, context.clone()));
    }
    let mut fatal: Option<BridgeError> = None;
    while !tasks.is_empty() {
        tokio::select! {
            notice = receiver.recv(), if !closed => match notice {
                Some(notice) => write_notification(&notice, stderr, no_progress),
                None => closed = true,
            },
            result = tasks.join_next(), if !tasks.is_empty() => match result {
                Some(Ok((mut rows, group_fatal))) => {
                    outcomes.append(&mut rows);
                    if fatal.is_none() {
                        fatal = group_fatal;
                    }
                }
                Some(Err(error)) => fatal = Some(BridgeError::Protocol(error.to_string())),
                None => {}
            },
        }
    }
    drain_notifications(&mut receiver, stderr, no_progress);
    // Explicit close on both tail exits. Earlier returns in this command
    // rely on the drain-loop backstop in wait_for_reaps.
    let client = Arc::clone(&context.client);
    drop(context);
    if let Some(error) = fatal {
        if outcomes.is_empty() {
            let code = Failure::BridgeUnavailable.report(stdout, stderr, &error.to_string(), json);
            close_arc_client(client).await;
            return code;
        }
        // The fatal error sets the exit code; chapters finished before it
        // are reported beside it instead of being discarded.
        let human = download_human_lines(&outcomes);
        if json {
            let _ = writeln!(stderr, "{}", human.join("\n"));
        } else {
            let _ = writeln!(stdout, "{}", human.join("\n"));
        }
        let (succeeded, failed) = download_outcome_lists(&outcomes);
        let details = json!({ "succeeded": succeeded, "failed": failed });
        let code = Failure::BridgeUnavailable.report_with_details(
            stdout,
            stderr,
            &error.to_string(),
            json,
            &details,
        );
        close_arc_client(client).await;
        return code;
    }
    let code = emit_download_summary(&outcomes, json, stdout, stderr);
    close_arc_client(client).await;
    code
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn settle() {
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
    }

    fn claim_timestamp(connection: &rusqlite::Connection, id: i64) -> i64 {
        connection
            .query_row("SELECT claimed_at FROM queue WHERE id = ?1", [id], |row| {
                row.get(0)
            })
            .expect("read claim timestamp")
    }

    fn backdate_claim(connection: &rusqlite::Connection, id: i64) {
        connection
            .execute(
                "UPDATE queue SET claimed_at = claimed_at - 100000 WHERE id = ?1",
                [id],
            )
            .expect("backdate claim");
    }

    /// Polls until a heartbeat refresh lands. A zero sleep parks the runtime
    /// so its timer driver and the blocking refresh can run.
    async fn await_fresh_claim(connection: &rusqlite::Connection, id: i64, stale: i64) -> i64 {
        for _ in 0..10_000 {
            let claimed_at = claim_timestamp(connection, id);
            if claimed_at > stale {
                return claimed_at;
            }
            tokio::time::sleep(Duration::ZERO).await;
        }
        claim_timestamp(connection, id)
    }

    #[tokio::test]
    async fn dropping_a_stored_job_stops_its_claim_heartbeat() {
        tokio::time::pause();
        let dir = tempfile::TempDir::new().expect("data directory");
        let database = dir.path().join("zxcp.db");
        let store = Arc::new(Mutex::new(Store::open(&database).expect("open database")));
        let id = store
            .lock()
            .expect("store lock")
            .insert_job(
                "https://series.test/a/1",
                "https://series.test/a",
                "Alpha Source",
            )
            .expect("insert job");
        let handle = StoredJob {
            store: Arc::clone(&store),
            id,
            token: Mutex::new(None),
            heartbeat: Mutex::new(None),
        };
        handle
            .start(Path::new("/tmp/staging-heartbeat"))
            .await
            .expect("claim job");
        settle().await;

        let connection = rusqlite::Connection::open(&database).expect("open raw connection");
        connection
            .busy_timeout(Duration::from_secs(5))
            .expect("busy timeout");

        backdate_claim(&connection, id);
        let stale = claim_timestamp(&connection, id);
        tokio::time::advance(CLAIM_HEARTBEAT).await;
        let refreshed = await_fresh_claim(&connection, id, stale).await;
        assert!(refreshed > stale, "live heartbeat should renew the claim");
        let refused = store
            .lock()
            .expect("store lock")
            .mark_job_downloading(id, "/tmp/staging-thief");
        assert!(
            matches!(refused, Err(zxcp_ext::Error::JobAlreadyClaimed { .. })),
            "live renewed claim blocks takeover"
        );

        drop(handle);
        backdate_claim(&connection, id);
        let stale = claim_timestamp(&connection, id);
        tokio::time::advance(CLAIM_HEARTBEAT).await;
        for _ in 0..10_000 {
            if claim_timestamp(&connection, id) > stale {
                break;
            }
            tokio::time::sleep(Duration::ZERO).await;
        }
        store
            .lock()
            .expect("store lock")
            .mark_job_downloading(id, "/tmp/staging-thief")
            .expect("dropped job claim can be taken over");
    }

    #[test]
    fn prefixes_cover_chapters_nested_below_a_chapter_segment() {
        assert_eq!(
            parent_prefixes("/series/example/chapter/47"),
            ["/series/example/chapter", "/series/example", "/series"]
        );
    }

    #[test]
    fn prefixes_cover_absolute_chapter_urls_without_the_scheme() {
        assert_eq!(
            parent_prefixes("https://series.test/a/chapter/1"),
            [
                "https://series.test/a/chapter",
                "https://series.test/a",
                "https://series.test"
            ]
        );
        assert_eq!(parent_prefixes("https://series.test"), Vec::<String>::new());
    }

    #[test]
    fn prefixes_stop_at_the_first_segment_of_a_flat_chapter_url() {
        assert_eq!(parent_prefixes("/chapter/uuid"), ["/chapter"]);
    }

    #[test]
    fn prefixes_keep_the_full_url_before_a_trailing_slash() {
        assert_eq!(
            parent_prefixes("https://series.test/a/chapter/1/"),
            [
                "https://series.test/a/chapter/1",
                "https://series.test/a/chapter",
                "https://series.test/a",
                "https://series.test"
            ]
        );
    }

    #[test]
    fn prefixes_from_a_query_string_include_a_truncated_candidate_before_valid_parents() {
        assert_eq!(
            parent_prefixes("https://site/chapter/1?next=/series/2"),
            [
                "https://site/chapter/1?next=/series",
                "https://site/chapter/1?next=",
                "https://site/chapter",
                "https://site"
            ]
        );
    }

    #[test]
    fn prefixes_ignore_a_fragment_suffix() {
        assert_eq!(
            parent_prefixes("https://series.test/chapter/1#comments"),
            ["https://series.test/chapter", "https://series.test"]
        );
    }

    #[test]
    fn prefixes_keep_percent_encoded_segments_intact() {
        assert_eq!(
            parent_prefixes("https://series.test/series%20name/chapter/1"),
            [
                "https://series.test/series%20name/chapter",
                "https://series.test/series%20name",
                "https://series.test"
            ]
        );
    }
}
