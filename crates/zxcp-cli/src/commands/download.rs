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
    SpawnTransport, headers_for_cross_origin, origin_of,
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
    fn held_token(&self) -> Result<String, FinishError> {
        self.token
            .lock()
            .map_err(|error| FinishError::Other(error.to_string()))?
            .clone()
            .ok_or_else(|| {
                FinishError::ClaimLost(format!(
                    "job {} was not started by this run; retry the download",
                    self.id
                ))
            })
    }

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

fn claimed_finish_error(error: zxcp_ext::Error) -> FinishError {
    match error {
        zxcp_ext::Error::JobClaimLost { .. } | zxcp_ext::Error::JobNotFound { .. } => {
            FinishError::ClaimLost(error.to_string())
        }
        error => FinishError::Other(error.to_string()),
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
            let token = self.held_token()?;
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
                    .map_err(claimed_finish_error)
            })
            .await
            {
                Ok(result) => result,
                Err(error) => Err(FinishError::Other(error.to_string())),
            }
        }
    }

    fn verify_claim(
        &self,
        _staging: &Path,
    ) -> impl std::future::Future<Output = Result<(), FinishError>> + Send {
        let store = Arc::clone(&self.store);
        let id = self.id;
        async move {
            let token = self.held_token()?;
            match tokio::task::spawn_blocking(move || {
                let store = store
                    .lock()
                    .map_err(|error| FinishError::Other(error.to_string()))?;
                store
                    .refresh_job_claim(id, &token)
                    .map_err(claimed_finish_error)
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
    queued_run: bool,
) -> Result<(Vec<InstalledExtension>, Vec<String>), String> {
    let store = Store::open(database).map_err(|error| error.to_string())?;
    let mut installed = store.list_installed().map_err(|error| error.to_string())?;
    // A colon prefix naming an installed package lists sources only for that
    // package; any other prefix stays part of a whole source name.
    let named_package = selector
        .and_then(|value| value.split_once(':'))
        .map(|(package, _)| package.to_owned())
        .filter(|package| installed.iter().any(|row| &row.package == package));
    // A queued job without a complete recorded identity resolves by source
    // name, so it must be resolved against every installed package before a
    // package qualifier narrows the run. Filtering first could make a name
    // shared by two packages look unique to the retained package. Jobs with
    // a complete identity resolve exactly, so a run with no incomplete job
    // keeps the narrower listing. A direct run records its selected identity on
    // the job it enqueues, so it also keeps the narrower listing.
    let resolve_legacy_globally = queued_run
        && named_package.is_some()
        && store
            .find_unfinished_jobs()
            .map_err(|error| error.to_string())?
            .iter()
            .any(|job| job.source_id.is_none() || job.jar_path.is_none());
    if let Some(package) = &named_package
        && !resolve_legacy_globally
    {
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

fn effective_reference(chapter_url: &str, fallbacks: &[&str]) -> String {
    if origin_of(chapter_url).is_some() {
        return chapter_url.to_owned();
    }
    fallbacks
        .iter()
        .find(|url| origin_of(url).is_some())
        .map_or_else(|| chapter_url.to_owned(), |url| (*url).to_owned())
}

/// Headers for a page fetch, filtered against the chapter origin so
/// credential headers do not cross to another origin.
fn page_fetch_headers(
    page: &Page,
    reference_url: &str,
    source_wide: &[(String, String)],
) -> Vec<(String, String)> {
    merged_fetch_headers(
        page_image_url(page),
        reference_url,
        &page.header_pairs(),
        source_wide,
    )
}

fn merged_fetch_headers(
    target: &str,
    reference_url: &str,
    explicit: &[(String, String)],
    inherited: &[(String, String)],
) -> Vec<(String, String)> {
    let explicit = headers_for_cross_origin(target, reference_url, explicit);
    let mut merged: Vec<(String, String)> =
        headers_for_cross_origin(target, reference_url, inherited)
            .into_iter()
            .filter(|(name, _)| {
                !explicit
                    .iter()
                    .any(|(explicit_name, _)| explicit_name.eq_ignore_ascii_case(name))
            })
            .collect();
    merged.extend(explicit);
    merged
}

/// Headers for a cover fallback from `page`, filtered against the
/// supplying chapter's origin so credentials stay on that origin.
fn choose_cover_fallback_headers(
    page: &Page,
    fallback: Vec<(String, String)>,
    reference_url: &str,
) -> Vec<(String, String)> {
    merged_fetch_headers(
        page_image_url(page),
        reference_url,
        &page.header_pairs(),
        &fallback,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "one cover-selection pass over the resolved chapter"
)]
async fn select_cover_fallback(
    client: &BridgeClient,
    jar: &Path,
    source_id: &str,
    update: &SeriesUpdate,
    chapter: &Chapter,
    pages: &[Page],
    headers: &[(String, String)],
    reference_url: &str,
) -> Result<(Option<String>, Option<String>, Vec<(String, String)>), PrepFailure> {
    let cover_url =
        (!update.manga.thumbnail_url.trim().is_empty()).then(|| update.manga.thumbnail_url.clone());
    let mut cover_fallback_headers = headers.to_vec();
    let cover_fallback_url = if cover_url.is_some() {
        if let Some(page) = pages.first() {
            let reference = effective_reference(&chapter.url, &[reference_url]);
            cover_fallback_headers =
                choose_cover_fallback_headers(page, headers.to_vec(), &reference);
        }
        pages.first().map(|page| page_image_url(page).to_owned())
    } else {
        match update.chapters.first() {
            Some(first) if first.url == chapter.url => {
                if let Some(page) = pages.first() {
                    let reference = effective_reference(&chapter.url, &[reference_url]);
                    cover_fallback_headers =
                        choose_cover_fallback_headers(page, headers.to_vec(), &reference);
                }
                pages.first().map(|page| page_image_url(page).to_owned())
            }
            Some(first) => {
                let first_list = client
                    .get_page_list_with_headers(jar, source_id, &first.url)
                    .await
                    .map_err(PrepFailure::Bridge)?;
                let reference =
                    effective_reference(&first.url, &[update.manga.url.as_str(), reference_url]);
                cover_fallback_headers = first_list.pages.first().map_or_else(
                    || first_list.header_pairs(),
                    |page| {
                        choose_cover_fallback_headers(page, first_list.header_pairs(), &reference)
                    },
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

fn resolve_candidate<'a>(
    job: &DownloadJob,
    catalog: &'a [SourceCandidate],
    catalog_incomplete: bool,
) -> Option<&'a SourceCandidate> {
    // Recorded identity resolves alone, surviving renames when unique.
    // Shared-JAR matches also need the recorded name to leave one candidate.
    if let (Some(id), Some(jar)) = (&job.source_id, &job.jar_path) {
        return catalog
            .iter()
            .find(|candidate| candidate.source.id == *id && candidate.jar_path == *jar);
    }
    if job.source_id.is_some() || job.jar_path.is_some() {
        if catalog_incomplete && job.jar_path.is_none() {
            return None;
        }
        let field_matches: Vec<_> = catalog
            .iter()
            .filter(|candidate| {
                job.source_id
                    .as_ref()
                    .is_none_or(|id| candidate.source.id == *id)
                    && job
                        .jar_path
                        .as_ref()
                        .is_none_or(|jar| candidate.jar_path == *jar)
            })
            .collect();
        if field_matches.len() == 1 {
            return Some(field_matches[0]);
        }
        if field_matches.is_empty() {
            return None;
        }
        let name_matches: Vec<_> = field_matches
            .into_iter()
            .filter(|candidate| candidate.source.name == job.source)
            .collect();
        return if name_matches.len() == 1 {
            Some(name_matches[0])
        } else {
            None
        };
    }
    if catalog_incomplete {
        return None;
    }
    let matches: Vec<_> = catalog
        .iter()
        .filter(|candidate| candidate.source.name == job.source)
        .collect();
    if matches.len() == 1 {
        Some(matches[0])
    } else {
        None
    }
}

struct ResolvedChapter {
    update: SeriesUpdate,
    chapter: Chapter,
    reference_url: String,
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
    let reference_url = effective_reference(&chapter.url, &[update.manga.url.as_str(), manga_url]);
    let (cover_url, cover_fallback_url, cover_fallback_headers) = select_cover_fallback(
        client,
        jar,
        source_id,
        &update,
        &chapter,
        &pages,
        &headers,
        &reference_url,
    )
    .await?;
    // Page-list headers were authorized for the chapter origin; a thumbnail
    // on another origin receives only the cross-origin allowlist.
    let cover_headers = match &cover_url {
        Some(url) => headers_for_cross_origin(url, &reference_url, &headers),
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
        reference_url,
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
                .map(|page| page_fetch_headers(page, &resolved.reference_url, &resolved.headers))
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
    let mut value = json!({
        "source": outcome.source,
        "series": outcome.series,
        "chapter": outcome.chapter_number,
        "chapterUrl": outcome.chapter_url,
        "path": result.path,
        "cover": result.cover,
        "pages": result.pages,
        "job": outcome.job_id,
    });
    if let Some(warning) = &result.warning {
        value["warning"] = json!(warning);
    }
    value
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
        let queued_run = url.is_none();
        move || prepare_download(&database, selector.as_deref(), queued_run)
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
    // A listing warning leaves the catalog incomplete, so a source name
    // cannot be proven unique against it.
    let catalog_incomplete = !warnings.is_empty();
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
        if matches.len() > 1 || (catalog_incomplete && matches.len() == 1) {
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
                let candidate = resolve_candidate(job, &catalog, catalog_incomplete);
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
        let candidate = resolve_candidate(&job, &catalog, catalog_incomplete);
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

    #[tokio::test]
    async fn a_stored_job_verifies_its_claim_until_the_claim_is_lost() {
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

        let unstarted = handle.verify_claim(Path::new("staging")).await;
        assert!(
            matches!(unstarted, Err(FinishError::ClaimLost(_))),
            "unstarted job verified its claim: {unstarted:?}"
        );

        handle.start(Path::new("staging")).await.expect("claim job");
        let held = handle.verify_claim(Path::new("staging")).await;
        assert!(
            matches!(held, Ok(())),
            "held claim did not verify: {held:?}"
        );

        // Recording a result elsewhere clears the claim token, as a
        // successor finishing the job would.
        let token = handle
            .token
            .lock()
            .expect("token lock")
            .clone()
            .expect("claim token held");
        store
            .lock()
            .expect("store lock")
            .finish_job_claimed(id, &token, "staging", 0, 0)
            .expect("finish the job elsewhere");

        let lost = handle.verify_claim(Path::new("staging")).await;
        assert!(
            matches!(lost, Err(FinishError::ClaimLost(_))),
            "lost claim still verified: {lost:?}"
        );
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

    fn outcome_with(result: Result<ChapterResult, ChapterFailure>) -> ChapterOutcome {
        ChapterOutcome {
            job_id: 7,
            chapter_url: "https://series.test/a/1".to_owned(),
            source: "Alpha Source".to_owned(),
            series: "Alpha Series".to_owned(),
            chapter_number: 1.0,
            result,
        }
    }

    #[test]
    fn chapter_json_includes_the_warning_when_present() {
        let outcome = outcome_with(Ok(ChapterResult {
            path: PathBuf::from("chapter.cbz"),
            cover: PathBuf::from("cover.png"),
            pages: 1,
            warning: Some("cannot record completed download job: database is locked".to_owned()),
        }));
        let Ok(result) = &outcome.result else {
            panic!("outcome is a success");
        };

        let value = chapter_json(&outcome, result);

        assert_eq!(
            value["warning"],
            json!("cannot record completed download job: database is locked")
        );
    }

    #[test]
    fn a_claim_loss_failure_is_emitted_as_failed_in_human_and_json() {
        let outcome = outcome_with(Err(ChapterFailure {
            message: "cannot record completed download job: job 7 result was not recorded \
                      because this run no longer holds the claim on it"
                .to_owned(),
            staging: Some(PathBuf::from("staging-7")),
            failed_pages: Vec::new(),
        }));
        let outcomes = vec![outcome];

        let human = download_human_lines(&outcomes);
        assert_eq!(human.len(), 1, "human lines: {human:?}");
        assert!(human[0].starts_with("FAILED="), "human lines: {human:?}");
        assert!(
            human[0].contains("no longer holds the claim"),
            "human lines: {human:?}"
        );

        let mut stdout: Vec<u8> = Vec::new();
        let mut stderr: Vec<u8> = Vec::new();
        let code = emit_download_summary(&outcomes, true, &mut stdout, &mut stderr);
        assert_ne!(code, 0, "claim-loss failure must exit nonzero");

        let data: Value = serde_json::from_slice(&stdout).expect("stdout is one JSON object");
        assert_eq!(data["ok"], json!(false));
        let failed = &data["details"]["failed"][0];
        assert!(
            failed["message"]
                .as_str()
                .is_some_and(|message| message.contains("no longer holds the claim")),
            "failed entry: {failed}"
        );
        assert_eq!(
            failed["path"],
            json!(""),
            "failed entry names a published path: {failed}"
        );
        assert_eq!(data["details"]["succeeded"], json!([]));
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

    fn header_page(url: &str, image_url: Option<&str>, headers: &[(&str, &str)]) -> Page {
        let mut map = std::collections::BTreeMap::new();
        for (name, value) in headers {
            map.entry((*name).to_owned())
                .or_insert_with(Vec::new)
                .push((*value).to_owned());
        }
        Page {
            url: url.to_owned(),
            image_url: image_url.map(str::to_owned),
            headers: map,
            ..Default::default()
        }
    }

    fn source_wide_headers() -> Vec<(String, String)> {
        vec![
            ("Authorization".to_owned(), "Bearer secret".to_owned()),
            ("X-Api-Key".to_owned(), "key-secret".to_owned()),
            ("User-Agent".to_owned(), "reader/1".to_owned()),
            ("Accept".to_owned(), "image/webp".to_owned()),
            ("Accept-Language".to_owned(), "en".to_owned()),
            (
                "Referer".to_owned(),
                "https://site.test/chapter?token=abc".to_owned(),
            ),
        ]
    }

    #[test]
    fn source_wide_fallback_headers_are_filtered_cross_origin_for_page_fetch() {
        // Page URL is same-origin; the resolved image URL is the fetch target.
        let page = header_page(
            "https://site.test/0.webp",
            Some("https://cdn.test/0.webp"),
            &[],
        );

        let headers =
            page_fetch_headers(&page, "https://site.test/chapter/1", &source_wide_headers());

        assert_eq!(
            headers,
            vec![
                ("User-Agent".to_owned(), "reader/1".to_owned()),
                ("Accept".to_owned(), "image/webp".to_owned()),
                ("Accept-Language".to_owned(), "en".to_owned()),
                ("Referer".to_owned(), "https://site.test:443".to_owned()),
            ]
        );
    }

    #[test]
    fn source_wide_fallback_headers_are_kept_same_origin_for_page_fetch() {
        let page = header_page("https://site.test/0.webp", None, &[]);
        let source_wide = source_wide_headers();

        let headers = page_fetch_headers(&page, "https://site.test/chapter/1", &source_wide);

        assert_eq!(headers, source_wide);
    }

    #[test]
    fn per_page_headers_are_filtered_cross_origin_for_page_fetch() {
        let page = header_page(
            "https://cdn.test/0.webp",
            None,
            &[
                ("Authorization", "Bearer page-secret"),
                ("X-Page-Id", "0"),
                ("User-Agent", "reader/1"),
                ("Accept", "image/webp"),
                ("Referer", "https://site.test/chapter?token=abc"),
            ],
        );

        let headers =
            page_fetch_headers(&page, "https://site.test/chapter/1", &source_wide_headers());

        assert_eq!(
            headers,
            vec![
                ("Accept-Language".to_owned(), "en".to_owned()),
                ("Accept".to_owned(), "image/webp".to_owned()),
                ("Referer".to_owned(), "https://site.test:443".to_owned()),
                ("User-Agent".to_owned(), "reader/1".to_owned()),
            ]
        );
    }

    #[test]
    fn per_page_headers_are_kept_same_origin_for_page_fetch() {
        let page = header_page(
            "https://site.test/0.webp",
            None,
            &[("Authorization", "Bearer page-secret"), ("X-Page-Id", "0")],
        );

        let headers =
            page_fetch_headers(&page, "https://site.test/chapter/1", &source_wide_headers());

        assert_eq!(
            headers,
            vec![
                ("X-Api-Key".to_owned(), "key-secret".to_owned()),
                ("User-Agent".to_owned(), "reader/1".to_owned()),
                ("Accept".to_owned(), "image/webp".to_owned()),
                ("Accept-Language".to_owned(), "en".to_owned()),
                (
                    "Referer".to_owned(),
                    "https://site.test/chapter?token=abc".to_owned()
                ),
                ("Authorization".to_owned(), "Bearer page-secret".to_owned()),
                ("X-Page-Id".to_owned(), "0".to_owned()),
            ]
        );
    }

    #[test]
    fn a_page_delta_and_a_source_wide_credential_both_reach_a_same_origin_image() {
        let page = header_page(
            "https://site.test/0.webp",
            None,
            &[
                ("X-Page-Id", "0"),
                ("Referer", "https://site.test/chapter/1"),
            ],
        );
        let source_wide = vec![
            ("Authorization".to_owned(), "Bearer secret".to_owned()),
            ("User-Agent".to_owned(), "reader/1".to_owned()),
        ];

        let headers = page_fetch_headers(&page, "https://site.test/chapter/1", &source_wide);

        assert_eq!(
            headers,
            vec![
                ("Authorization".to_owned(), "Bearer secret".to_owned()),
                ("User-Agent".to_owned(), "reader/1".to_owned()),
                (
                    "Referer".to_owned(),
                    "https://site.test/chapter/1".to_owned()
                ),
                ("X-Page-Id".to_owned(), "0".to_owned()),
            ]
        );
    }

    #[test]
    fn page_explicit_header_wins_over_source_wide_by_case_insensitive_name() {
        let page = header_page(
            "https://site.test/0.webp",
            None,
            &[("authorization", "Bearer page-secret")],
        );
        let source_wide = vec![("Authorization".to_owned(), "Bearer secret".to_owned())];

        let headers = page_fetch_headers(&page, "https://site.test/chapter/1", &source_wide);

        assert_eq!(
            headers,
            vec![("authorization".to_owned(), "Bearer page-secret".to_owned())]
        );
    }

    #[test]
    fn cross_origin_merge_keeps_only_the_allowlist_from_both_sets() {
        let page = header_page(
            "https://cdn.test/0.webp",
            None,
            &[
                ("Authorization", "Bearer page-secret"),
                ("X-Page-Id", "0"),
                ("User-Agent", "page-reader"),
            ],
        );
        let source_wide = vec![
            ("Authorization".to_owned(), "Bearer secret".to_owned()),
            ("Accept".to_owned(), "image/webp".to_owned()),
        ];

        let headers = page_fetch_headers(&page, "https://site.test/chapter/1", &source_wide);

        assert_eq!(
            headers,
            vec![
                ("Accept".to_owned(), "image/webp".to_owned()),
                ("User-Agent".to_owned(), "page-reader".to_owned()),
            ]
        );
    }

    #[test]
    fn cover_fallback_merges_a_page_delta_with_fallback_credentials_same_origin() {
        let page = header_page("https://first.test/first.webp", None, &[("X-Page-Id", "0")]);
        let fallback = vec![("Authorization".to_owned(), "Bearer secret".to_owned())];

        let headers =
            choose_cover_fallback_headers(&page, fallback, "https://first.test/chapter/1");

        assert_eq!(
            headers,
            vec![
                ("Authorization".to_owned(), "Bearer secret".to_owned()),
                ("X-Page-Id".to_owned(), "0".to_owned()),
            ]
        );
    }

    #[test]
    fn cover_fallback_source_wide_headers_are_filtered_against_supplying_chapter() {
        // The fallback image (image_url) sits on the resolved chapter origin
        // but not on the supplying chapter origin, so filtering must use the
        // supplying origin and the image_url target.
        let page = header_page(
            "https://first.test/first.webp",
            Some("https://site.test/first.webp"),
            &[],
        );
        let fallback = vec![
            ("Authorization".to_owned(), "Bearer secret".to_owned()),
            ("X-Api-Key".to_owned(), "key-secret".to_owned()),
            ("User-Agent".to_owned(), "reader/1".to_owned()),
            (
                "Referer".to_owned(),
                "https://first.test/chapter?token=abc".to_owned(),
            ),
        ];

        let headers =
            choose_cover_fallback_headers(&page, fallback, "https://first.test/chapter/1");

        assert_eq!(
            headers,
            vec![
                ("User-Agent".to_owned(), "reader/1".to_owned()),
                ("Referer".to_owned(), "https://first.test:443".to_owned()),
            ]
        );
    }

    #[test]
    fn cover_fallback_per_page_headers_are_filtered_cross_origin() {
        let own_page = header_page(
            "https://cdn.test/first.webp",
            None,
            &[
                ("Authorization", "Bearer page-secret"),
                ("X-Page-Id", "0"),
                ("User-Agent", "reader/1"),
            ],
        );

        let headers = choose_cover_fallback_headers(
            &own_page,
            vec![("Authorization".to_owned(), "Bearer other".to_owned())],
            "https://first.test/chapter/1",
        );

        assert_eq!(
            headers,
            vec![("User-Agent".to_owned(), "reader/1".to_owned())]
        );
    }

    #[test]
    fn cover_fallback_per_page_headers_are_kept_same_origin() {
        let own_page = header_page(
            "https://first.test/first.webp",
            None,
            &[("Authorization", "Bearer page-secret")],
        );

        let headers = choose_cover_fallback_headers(
            &own_page,
            vec![("Authorization".to_owned(), "Bearer other".to_owned())],
            "https://first.test/chapter/1",
        );

        assert_eq!(
            headers,
            vec![("Authorization".to_owned(), "Bearer page-secret".to_owned())]
        );
    }

    #[test]
    fn cookie_only_page_headers_fall_through_to_filtered_fallback() {
        // The bridge denylist drops Cookie before the CLI sees the page, so a
        // Cookie-only page has no per-page headers and takes the filtered
        // source-wide fallback cross-origin.
        let page = header_page(
            "https://cdn.test/0.webp",
            None,
            &[("Cookie", "session=secret")],
        );

        let headers =
            page_fetch_headers(&page, "https://site.test/chapter/1", &source_wide_headers());

        assert_eq!(
            headers,
            vec![
                ("User-Agent".to_owned(), "reader/1".to_owned()),
                ("Accept".to_owned(), "image/webp".to_owned()),
                ("Accept-Language".to_owned(), "en".to_owned()),
                ("Referer".to_owned(), "https://site.test:443".to_owned()),
            ]
        );
    }

    fn candidate(id: &str, name: &str, jar_path: &str) -> SourceCandidate {
        SourceCandidate {
            package: format!("dev.example.{id}"),
            jar_path: jar_path.to_owned(),
            source: SourceInfo {
                id: id.to_owned(),
                name: name.to_owned(),
                language: "en".to_owned(),
            },
        }
    }

    fn job(source: &str, source_id: Option<&str>, jar_path: Option<&str>) -> DownloadJob {
        DownloadJob {
            id: 7,
            chapter_url: "https://series.test/a/1".to_owned(),
            manga_url: "https://series.test/a".to_owned(),
            source: source.to_owned(),
            state: "queued".to_owned(),
            attempts: 0,
            staging_path: None,
            total_pages: None,
            downloaded_pages: None,
            error: None,
            source_id: source_id.map(str::to_owned),
            jar_path: jar_path.map(str::to_owned),
        }
    }

    #[test]
    fn a_recorded_id_absent_from_the_catalog_does_not_fall_back_to_a_unique_name() {
        let catalog = vec![candidate("123", "Alpha Source", "/alpha.jar")];
        let job = job("Alpha Source", Some("999"), None);

        assert!(
            resolve_candidate(&job, &catalog, false).is_none(),
            "a same-name source with a different id must not receive the job"
        );
    }

    #[test]
    fn a_recorded_jar_absent_from_the_catalog_does_not_fall_back_to_a_unique_name() {
        let catalog = vec![candidate("123", "Alpha Source", "/other.jar")];
        let job = job("Alpha Source", None, Some("/recorded.jar"));

        assert!(
            resolve_candidate(&job, &catalog, false).is_none(),
            "a same-name source from a different jar must not receive the job"
        );
    }

    #[test]
    fn a_recorded_id_match_survives_a_source_rename() {
        let catalog = vec![candidate("123", "Renamed Source", "/alpha.jar")];
        let job = job("Alpha Source", Some("123"), Some("/alpha.jar"));

        let resolved = resolve_candidate(&job, &catalog, false)
            .expect("matching recorded id and jar resolve despite the rename");
        assert_eq!(resolved.source.id, "123");
        assert_eq!(resolved.source.name, "Renamed Source");
        assert_eq!(resolved.jar_path, "/alpha.jar");
    }

    #[test]
    fn a_recorded_id_resolves_to_its_candidate_past_a_same_name_source() {
        let catalog = vec![
            candidate("101", "Same Source", "/first.jar"),
            candidate("201", "Same Source", "/second.jar"),
        ];
        let job = job("Same Source", Some("201"), None);

        let resolved = resolve_candidate(&job, &catalog, false).expect("recorded id resolves");
        assert_eq!(resolved.source.id, "201");
        assert_eq!(resolved.jar_path, "/second.jar");
    }

    #[test]
    fn an_id_only_job_does_not_resolve_against_an_incomplete_catalog() {
        let catalog = vec![candidate("201", "Same Source", "/surviving.jar")];
        let job = job("Same Source", Some("201"), None);

        assert!(
            resolve_candidate(&job, &catalog, true).is_none(),
            "the surviving match may belong to a different JAR than the failed listing"
        );
        assert!(
            resolve_candidate(&job, &catalog, false).is_some(),
            "an id-only job still resolves against a complete catalog"
        );
    }

    #[test]
    fn a_jar_only_job_still_resolves_against_an_incomplete_catalog() {
        let catalog = vec![candidate("101", "Same Source", "/recorded.jar")];
        let job = job("Same Source", None, Some("/recorded.jar"));

        let resolved = resolve_candidate(&job, &catalog, true)
            .expect("the recorded JAR pins the candidate even when another listing failed");
        assert_eq!(resolved.source.id, "101");
    }

    #[test]
    fn effective_reference_uses_the_series_origin_for_a_relative_chapter() {
        assert_eq!(
            effective_reference("/chapter/1", &["https://site.test/a"]),
            "https://site.test/a"
        );
        assert_eq!(
            effective_reference("https://site.test/chapter/1", &["https://other.test/a"]),
            "https://site.test/chapter/1",
            "an absolute chapter URL stands on its own origin"
        );
        assert_eq!(
            effective_reference("/chapter/1", &["/series"]),
            "/chapter/1",
            "without any absolute fallback the relative chapter URL is kept"
        );
    }

    #[test]
    fn a_relative_chapter_keeps_page_credentials_on_the_series_origin() {
        let page = header_page(
            "https://site.test/0.webp",
            None,
            &[("Authorization", "Bearer page-secret")],
        );
        let reference = effective_reference("/chapter/1", &["https://site.test/a"]);

        let headers = page_fetch_headers(&page, &reference, &source_wide_headers());

        assert_eq!(
            headers,
            vec![
                ("X-Api-Key".to_owned(), "key-secret".to_owned()),
                ("User-Agent".to_owned(), "reader/1".to_owned()),
                ("Accept".to_owned(), "image/webp".to_owned()),
                ("Accept-Language".to_owned(), "en".to_owned()),
                (
                    "Referer".to_owned(),
                    "https://site.test/chapter?token=abc".to_owned()
                ),
                ("Authorization".to_owned(), "Bearer page-secret".to_owned()),
            ]
        );
    }

    #[test]
    fn a_relative_chapter_strips_page_credentials_off_the_series_origin() {
        let page = header_page(
            "https://cdn.test/0.webp",
            None,
            &[
                ("Authorization", "Bearer page-secret"),
                ("User-Agent", "reader/1"),
            ],
        );
        let reference = effective_reference("/chapter/1", &["https://site.test/a"]);

        let headers = page_fetch_headers(&page, &reference, &source_wide_headers());

        assert_eq!(
            headers,
            vec![
                ("Accept".to_owned(), "image/webp".to_owned()),
                ("Accept-Language".to_owned(), "en".to_owned()),
                ("Referer".to_owned(), "https://site.test:443".to_owned()),
                ("User-Agent".to_owned(), "reader/1".to_owned()),
            ],
            "cross-origin page credentials must still be stripped"
        );
    }

    #[test]
    fn a_recorded_jar_resolves_to_its_candidate_past_a_same_name_source() {
        let catalog = vec![
            candidate("101", "Same Source", "/first.jar"),
            candidate("201", "Same Source", "/second.jar"),
        ];
        let job = job("Same Source", None, Some("/first.jar"));

        let resolved = resolve_candidate(&job, &catalog, false).expect("recorded jar resolves");
        assert_eq!(resolved.source.id, "101");
        assert_eq!(resolved.jar_path, "/first.jar");
    }

    #[test]
    fn a_job_with_neither_identity_field_keeps_the_unique_name_fallback() {
        let catalog = vec![candidate("123", "Alpha Source", "/alpha.jar")];
        let job = job("Alpha Source", None, None);

        let resolved =
            resolve_candidate(&job, &catalog, false).expect("unique name resolves in full catalog");
        assert_eq!(resolved.source.id, "123");
        assert!(
            resolve_candidate(&job, &catalog, true).is_none(),
            "a name cannot be proven unique against an incomplete catalog"
        );
    }

    #[test]
    fn a_job_with_neither_identity_field_does_not_resolve_an_ambiguous_name() {
        let catalog = vec![
            candidate("101", "Same Source", "/first.jar"),
            candidate("201", "Same Source", "/second.jar"),
        ];
        let job = job("Same Source", None, None);

        assert!(resolve_candidate(&job, &catalog, false).is_none());
    }

    #[test]
    fn a_single_recorded_field_matching_one_candidate_survives_a_source_rename() {
        let catalog = vec![candidate("123", "Renamed Source", "/alpha.jar")];

        let id_only = job("Alpha Source", Some("123"), None);
        let resolved = resolve_candidate(&id_only, &catalog, false)
            .expect("unique recorded id resolves despite the rename");
        assert_eq!(resolved.source.id, "123");
        assert_eq!(resolved.source.name, "Renamed Source");

        let jar_only = job("Alpha Source", None, Some("/alpha.jar"));
        let resolved = resolve_candidate(&jar_only, &catalog, false)
            .expect("unique recorded jar resolves despite the rename");
        assert_eq!(resolved.source.id, "123");
        assert_eq!(resolved.jar_path, "/alpha.jar");
    }

    #[test]
    fn a_jar_only_job_resolves_only_when_the_name_disambiguates_shared_jar_sources() {
        let catalog = vec![
            candidate("101", "First Source", "/shared.jar"),
            candidate("201", "Second Source", "/shared.jar"),
        ];

        let named_second = job("Second Source", None, Some("/shared.jar"));
        let resolved = resolve_candidate(&named_second, &catalog, false)
            .expect("recorded name selects the second source in the jar");
        assert_eq!(resolved.source.id, "201");

        let renamed = job("Renamed Source", None, Some("/shared.jar"));
        assert!(
            resolve_candidate(&renamed, &catalog, false).is_none(),
            "several jar matches with no matching name must not resolve"
        );

        let same_name_catalog = vec![
            candidate("101", "Same Source", "/shared.jar"),
            candidate("201", "Same Source", "/shared.jar"),
        ];
        let ambiguous = job("Same Source", None, Some("/shared.jar"));
        assert!(
            resolve_candidate(&ambiguous, &same_name_catalog, false).is_none(),
            "a name matching several jar candidates must not resolve"
        );
    }
}
