// SPDX-License-Identifier: GPL-3.0-or-later

//! One-chapter download: staging, Cover, CBZ publication and job state transitions.

use std::{
    collections::HashMap,
    fs,
    future::Future,
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, SystemTime},
};

#[cfg(unix)]
use std::os::unix::fs::MetadataExt;

use tokio::{
    sync::Semaphore,
    task::{JoinSet, spawn_blocking},
    time::sleep,
};

use zxcp_core::{sync_file, sync_parent_dir};

use crate::{
    ComicChapter, ComicSeries, StagedPage, chapter_file_name, comic_info_xml,
    image::recognized_image_extension, path::publish_no_replace, sanitize_segment, write_cbz,
};

/// Maximum number of Pages whose image bytes are requested at the same time.
pub const PAGE_CONCURRENCY: usize = 5;

/// Creates the shared page-permit budget. A zero capacity is clamped to one
/// so dispatch always makes progress instead of waiting on permits that can
/// never be granted.
#[must_use]
pub fn page_permits(capacity: usize) -> Arc<Semaphore> {
    Arc::new(Semaphore::new(capacity.max(1)))
}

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
    fn delays(&self) -> &[Duration] {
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

/// Failure to record a completed download job.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum FinishError {
    /// This run no longer holds the job claim, so recording was refused on
    /// the claim token. The caller refuses the chapter: files this attempt
    /// published and still owns are removed, files a successor adopted are
    /// retained, and a recovered archive is retained for a retry.
    #[error("{0}")]
    ClaimLost(String),
    /// Recording failed for another reason. Published files and the staging
    /// marker are kept, so a rerun can recover the published archive.
    #[error("{0}")]
    Other(String),
}

impl From<String> for FinishError {
    fn from(message: String) -> Self {
        FinishError::Other(message)
    }
}

/// Persists the state of one Download Job.
pub trait JobHandle {
    /// Records that the download started in `staging`.
    fn start(&self, staging: &Path) -> impl Future<Output = Result<(), String>> + Send;

    /// Records a completed download with its page counts.
    fn finish(
        &self,
        staging: &Path,
        total: usize,
        downloaded: usize,
    ) -> impl Future<Output = Result<(), FinishError>> + Send;

    /// Confirms this run still holds the job claim, without recording a
    /// result. The download verifies the claim before publishing its
    /// files, so an attempt that already lost its claim never occupies
    /// the preferred output names.
    fn verify_claim(
        &self,
        _staging: &Path,
    ) -> impl std::future::Future<Output = Result<(), FinishError>> + Send;

    /// Records a failed download with the page counts reached so far.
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
    /// Chapter staging container recorded in the job row. Never written to
    /// directly once a claim is held; pages and metadata go to `attempt`.
    staging: PathBuf,
    /// This claim attempt's own writable directory inside `staging`,
    /// allocated after `job.start` succeeds so a superseded zombie worker
    /// and its successor never share writable staging.
    attempt: PathBuf,
    /// Identity of `attempt` recorded when it was bound, so completion
    /// cleanup can tell this run's directory from a successor directory
    /// later allocated at the same path.
    attempt_identity: Option<DirIdentity>,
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

/// Parses an attempt directory name: `.staging-attempt` is 0 and
/// `.staging-attempt-<n>` is n. Anything else is not an attempt directory.
fn attempt_suffix(name: &str) -> Option<u64> {
    let rest = name.strip_prefix(".staging-attempt")?;
    if rest.is_empty() {
        return Some(0);
    }
    rest.strip_prefix('-')?.parse().ok()
}

/// Lists attempt subdirectories of a chapter staging container, newest
/// (highest suffix) first.
fn attempt_dirs(chapter: &Path) -> Vec<PathBuf> {
    let mut dirs: Vec<(u64, PathBuf)> = Vec::new();
    if let Ok(entries) = fs::read_dir(chapter) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let Some(suffix) = attempt_suffix(&name) else {
                continue;
            };
            let path = entry.path();
            let is_dir = path
                .symlink_metadata()
                .is_ok_and(|meta| meta.is_dir() && !meta.file_type().is_symlink());
            if is_dir {
                dirs.push((suffix, path));
            }
        }
    }
    dirs.sort_by(|left, right| right.cmp(left));
    dirs.into_iter().map(|(_, path)| path).collect()
}

/// Allocates a fresh attempt directory above the highest existing
/// attempt suffix; `create_dir` makes allocation atomic.
fn allocate_attempt(chapter: &Path) -> Result<PathBuf, String> {
    let highest = attempt_dirs(chapter)
        .iter()
        .filter_map(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .and_then(attempt_suffix)
        })
        .max();
    let first = match highest {
        None => 0,
        Some(suffix) => suffix
            .checked_add(1)
            .ok_or_else(|| "could not allocate an attempt staging directory".to_owned())?,
    };
    for suffix in first..=first.saturating_add(10_000) {
        let name = if suffix == 0 {
            ".staging-attempt".to_owned()
        } else {
            format!(".staging-attempt-{suffix}")
        };
        let path = chapter.join(name);
        match fs::create_dir(&path) {
            Ok(()) => return Ok(path),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.to_string()),
        }
    }
    Err("could not allocate an attempt staging directory".to_owned())
}

fn has_non_owner_entry(dir: &Path) -> bool {
    fs::read_dir(dir)
        .is_ok_and(|entries| entries.flatten().any(|entry| entry.file_name() != ".owner"))
}

/// Moves entries from `from` into `to` (same filesystem, so renames are
/// cheap), manifest first. Strict for entries that still exist after a
/// failed rename, mirroring the stale-page discard in `stage_pages`: a
/// predecessor entry must never be silently left behind while new page URLs
/// are recorded. An entry that vanished under a racing zombie is ignored.
fn move_entries(from: &Path, to: &Path, flat_chapter: bool) -> Result<(), String> {
    let entries =
        fs::read_dir(from).map_err(|error| format!("cannot list staging directory: {error}"))?;
    let mut items: Vec<(std::ffi::OsString, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        if flat_chapter && (name == ".owner" || attempt_suffix(&name.to_string_lossy()).is_some()) {
            continue;
        }
        items.push((name, entry.path()));
    }
    items.sort_by(|left, right| {
        (left.0 != ".pages")
            .cmp(&(right.0 != ".pages"))
            .then(left.0.cmp(&right.0))
    });
    for (name, path) in items {
        match fs::rename(&path, to.join(&name)) {
            Ok(()) => {}
            Err(_error) if path.symlink_metadata().is_err() => {}
            Err(error) => {
                return Err(format!(
                    "cannot adopt staged entry {}: {error}",
                    path.display()
                ));
            }
        }
    }
    Ok(())
}

enum BoundAttempt {
    /// A predecessor's published archive verified; the caller finishes the
    /// claim against it and cleans up its attempt, not the whole container
    /// recursively.
    Recovered(PublishedArchive),
    /// The attempt directory this claim now writes into.
    Ready(PathBuf),
}

/// Binds this claim attempt to its own writable staging directory.
///
/// Runs only after `job.start` has won the claim, so nothing here touches a
/// live owner's staging. First the published-archive recovery scan runs
/// against each predecessor attempt directory (or, when none exist yet, the
/// legacy flat chapter directory itself): a verified marker recovers with
/// zero fetches. Otherwise a fresh attempt directory is allocated and the
/// chosen predecessor's pages are adopted into it by rename, after which
/// `stage_pages` applies the usual strict manifest rules there. A zombie
/// still writing to its own attempt path finds that path renamed away or
/// emptied, so its writes fail instead of interleaving with the successor's.
fn bind_attempt(
    request: &ChapterRequest,
    chapter: &Path,
    series_dir: &Path,
) -> Result<BoundAttempt, String> {
    let attempts = attempt_dirs(chapter);
    let had_attempts = !attempts.is_empty();
    let candidates: Vec<PathBuf> = if had_attempts {
        attempts.clone()
    } else {
        vec![chapter.to_path_buf()]
    };
    for candidate in &candidates {
        if let Some(marker) =
            recover_or_discard_published(candidate, &request.page_urls, series_dir)?
        {
            return Ok(BoundAttempt::Recovered(marker));
        }
    }
    let predecessor = attempts
        .iter()
        .find(|path| path.join(".pages").exists())
        .or_else(|| attempts.iter().find(|path| has_non_owner_entry(path)));
    // The previous run completion cleanup removes the container only when
    // it is empty, so a borrowed container can vanish between the prepare
    // check and this allocation; recreate it once instead of failing.
    let attempt = match allocate_attempt(chapter) {
        Ok(attempt) => attempt,
        Err(_) if !chapter.is_dir() => {
            fs::create_dir_all(chapter).map_err(|error| error.to_string())?;
            allocate_attempt(chapter)?
        }
        Err(error) => return Err(error),
    };
    match predecessor {
        Some(path) => {
            let renamed = fs::remove_dir(&attempt).is_ok() && fs::rename(path, &attempt).is_ok();
            if !renamed {
                if !attempt.is_dir() {
                    fs::create_dir(&attempt).map_err(|error| error.to_string())?;
                }
                move_entries(path, &attempt, false)?;
                let _ = fs::remove_dir(path);
            }
        }
        None if !had_attempts => move_entries(chapter, &attempt, true)?,
        None => {}
    }
    // Recovery on a legacy flat directory may have recreated the chapter
    // container without its owner file; restore the chapter binding the
    // next run's owner check relies on. The attempt gets its owner file
    // here too, so a bound attempt is never an empty directory.
    write_staging_owner(&attempt, request)?;
    write_staging_owner(chapter, request)?;
    Ok(BoundAttempt::Ready(attempt))
}

/// Whether `dir` accepts a new subdirectory. A takeover keeps an inherited
/// staging directory only when this holds; a read-only inherited directory
/// (for example an output that moved to a read-only filesystem between
/// attempts) falls back to fresh staging under the requested output instead
/// of failing attempt allocation.
fn staging_accepts_entries(dir: &Path) -> bool {
    static PROBE_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    for _ in 0..16 {
        let sequence = PROBE_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let probe = dir.join(format!(
            ".staging-write-probe-{}-{sequence}",
            std::process::id()
        ));
        match fs::create_dir(&probe) {
            Ok(()) => {
                let _ = fs::remove_dir(&probe);
                return true;
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(_) => return false,
        }
    }
    false
}

fn staging_owner_text(request: &ChapterRequest) -> String {
    let number = if request.chapter_number == 0.0 {
        "0".to_owned()
    } else {
        request.chapter_number.to_string()
    };
    format!(
        "{}\n{}\n{}\n{number}\n",
        request.chapter_url, request.source, request.series_title
    )
}

fn write_staging_owner(staging: &Path, request: &ChapterRequest) -> Result<(), String> {
    let text = staging_owner_text(request);
    let target = staging.join(".owner");
    if fs::read_to_string(&target).is_ok_and(|existing| existing == text) {
        return Ok(());
    }
    // Write through a temporary sibling so a crash cannot leave a truncated
    // owner file that orphans the staged pages.
    let temporary = staging.join(format!(".owner.part-{}", std::process::id()));
    fs::write(&temporary, &text).map_err(|error| error.to_string())?;
    if let Err(error) = fs::rename(&temporary, &target) {
        let _ = fs::remove_file(&temporary);
        return Err(error.to_string());
    }
    Ok(())
}

fn prepare_paths(request: &ChapterRequest, padding_width: usize) -> Result<Paths, String> {
    let source = sanitize_segment(&request.source).map_err(|error| error.to_string())?;
    let series = sanitize_segment(&request.series_title).map_err(|error| error.to_string())?;
    let series_dir = request.output.join(source).join(series);
    fs::create_dir_all(&series_dir).map_err(|error| error.to_string())?;
    // Canonicalize so marker paths stay absolute across working directory changes.
    let series_dir = fs::canonicalize(&series_dir).unwrap_or(series_dir);
    let file_name = chapter_file_name(request.chapter_number, padding_width)
        .map_err(|error| error.to_string())?;
    let destination = series_dir.join(file_name);
    let expected_owner = staging_owner_text(request);
    let staging = match request
        .resume_staging
        .as_deref()
        .filter(|path| path.is_dir())
    {
        Some(path) => {
            let candidate = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
            // An attempt directory supplied directly is normalized back to
            // its chapter container, which stays the recorded staging path;
            // the attempt binding itself is redone after the claim.
            let (candidate, owned) = if candidate
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| attempt_suffix(name).is_some())
            {
                let parent = candidate
                    .parent()
                    .map_or_else(|| candidate.clone(), Path::to_path_buf);
                let owned = fs::read_to_string(parent.join(".owner"))
                    .is_ok_and(|text| text == expected_owner)
                    || fs::read_to_string(candidate.join(".owner"))
                        .is_ok_and(|text| text == expected_owner);
                (parent, owned)
            } else {
                let owned = fs::read_to_string(candidate.join(".owner"))
                    .is_ok_and(|text| text == expected_owner);
                (candidate, owned)
            };
            if owned && staging_accepts_entries(&candidate) {
                candidate
            } else {
                // Not this chapter's staging (missing owner file, an owner
                // file naming another chapter, or a directory that no longer
                // accepts entries): never reuse or delete it; allocate a
                // fresh directory under the requested output instead.
                let fresh = allocate_staging(&series_dir)?;
                write_staging_owner(&fresh, request)?;
                fresh
            }
        }
        None => {
            let fresh = allocate_staging(&series_dir)?;
            write_staging_owner(&fresh, request)?;
            fresh
        }
    };
    let staging = fs::canonicalize(&staging).unwrap_or(staging);
    if !staging.is_dir() {
        return Err(format!(
            "staging directory is missing: {}",
            staging.display()
        ));
    }
    let attempt = staging.clone();
    Ok(Paths {
        series_dir,
        staging,
        attempt,
        attempt_identity: None,
        destination,
    })
}

fn recognized_extension_of_file(path: &Path) -> Option<&'static str> {
    let mut bytes = [0u8; 32];
    let read = fs::File::open(path).map_or(0, |mut file| file.read(&mut bytes).unwrap_or(0));
    recognized_image_extension(&bytes[..read])
}

fn remove_entry_path(path: &Path) {
    match path.symlink_metadata() {
        Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {
            let _ = fs::remove_dir_all(path);
        }
        Ok(_) => {
            let _ = fs::remove_file(path);
        }
        Err(_) => {}
    }
}

/// Removes one stale staging entry, surfacing failures instead of ignoring
/// them: a survivor must never sit under freshly recorded page URLs.
fn remove_entry_path_strict(path: &Path) -> Result<(), String> {
    let failure = |error: std::io::Error| {
        format!(
            "cannot remove stale staged entry {}: {error}",
            path.display()
        )
    };
    match path.symlink_metadata() {
        Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {
            fs::remove_dir_all(path).map_err(failure)
        }
        Ok(_) => fs::remove_file(path).map_err(failure),
        Err(error) => Err(failure(error)),
    }
}

/// Removes a completed run's own staging after `finish` records the job.
///
/// Non-flat: deletes `own` recursively. Flat (`own` is the container):
/// deletes non-attempt container entries except `.owner`. The container
/// and its `.owner` are removed only when nothing else remains in it, so
/// a rerun attempt inside the container always survives this cleanup.
fn remove_completed_staging(
    staging: &Path,
    own: &Path,
    own_identity: Option<&DirIdentity>,
) -> Result<(), String> {
    // `own` may have been discarded and its path reallocated to a rerun
    // attempt since it was bound; the identity re-check keeps this cleanup
    // from deleting the successor directory at the same path.
    let still_owned = match (own_identity, dir_identity(own)) {
        (Some(recorded), Some(current)) => recorded == &current,
        (Some(_), None) => false,
        (None, _) => true,
    };
    if still_owned {
        if own == staging {
            let entries = match fs::read_dir(staging) {
                Ok(entries) => entries,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
                Err(error) => {
                    return Err(format!(
                        "cannot list staging directory {}: {error}",
                        staging.display()
                    ));
                }
            };
            for entry in entries {
                let entry = entry.map_err(|error| error.to_string())?;
                let name = entry.file_name().to_string_lossy().into_owned();
                if name == ".owner" || attempt_suffix(&name).is_some() {
                    continue;
                }
                let path = entry.path();
                // An entry a racing binder renamed away is already gone
                // from this container's point of view; only entries still
                // present are this cleanup's to remove strictly.
                match path.symlink_metadata() {
                    Ok(_) => remove_entry_path_strict(&path)?,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error.to_string()),
                }
            }
        } else {
            match fs::remove_dir_all(own) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound && !own.exists() => {}
                Err(error) => return Err(error.to_string()),
            }
        }
    }
    // Reclaim the container only when a fresh scan shows nothing but the
    // owner file: removing the shared `.owner` while a rerun attempt
    // remains would orphan that attempt's staged pages.
    let entries = match fs::read_dir(staging) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(format!(
                "cannot list staging directory {}: {error}",
                staging.display()
            ));
        }
    };
    for entry in entries {
        let entry = entry.map_err(|error| error.to_string())?;
        if entry.file_name().to_string_lossy() != ".owner" {
            return Ok(());
        }
    }
    match fs::remove_file(staging.join(".owner")) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.to_string()),
    }
    match fs::remove_dir(staging) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => {
            // A rerun may have populated the container between the scan
            // and this removal; that is the expected shared-container
            // outcome, not a cleanup failure. An empty container that
            // still cannot be removed is a real failure and surfaces.
            let occupied = fs::read_dir(staging).is_ok_and(|mut entries| entries.next().is_some());
            if occupied {
                Ok(())
            } else {
                Err(error.to_string())
            }
        }
    }
}

/// Discards every non-metadata staging entry. The old manifest is left in
/// place, so a failure here leaves the staging directory in the same
/// mismatched (or manifest-less) state a retry discards again.
fn discard_stale_pages(staging: &Path) -> Result<(), String> {
    let entries =
        fs::read_dir(staging).map_err(|error| format!("cannot list staging directory: {error}"))?;
    for entry in entries {
        let entry = entry.map_err(|error| error.to_string())?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if matches!(
            name.as_ref(),
            ".pages" | ".owner" | "ComicInfo.xml" | "archive.cbz"
        ) {
            continue;
        }
        remove_entry_path_strict(&entry.path())?;
    }
    Ok(())
}

const STAGING_META_FILES: [&str; 5] = [
    ".pages",
    ".owner",
    ".published",
    "ComicInfo.xml",
    "archive.cbz",
];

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

fn parse_page_name(name: &str) -> Option<(usize, &str)> {
    let (stem, extension) = name.rsplit_once('.')?;
    if extension.is_empty()
        || !extension.bytes().all(|byte| byte.is_ascii_alphabetic())
        || extension.bytes().any(|byte| byte.is_ascii_uppercase())
    {
        return None;
    }
    let number: usize = stem.parse().ok()?;
    if stem != format!("{number:03}") {
        return None;
    }
    Some((number, extension))
}

/// Validates staged pages in an owned staging directory.
///
/// A page counts only when it is a regular (non-link) file with a canonical
/// `NNN.<ext>` name, a non-zero size, and bytes whose recognized image
/// extension matches the name. Entries with canonical page names that fail
/// validation, and leftover `.part` files, are removed so the page is
/// refetched instead of trusted. Non-canonical names are ignored: not
/// trusted, but also left in place.
fn existing_pages(staging: &Path, total: usize) -> HashMap<usize, &'static str> {
    let Ok(entries) = fs::read_dir(staging) else {
        return HashMap::new();
    };
    let mut valid: HashMap<usize, Vec<&'static str>> = HashMap::new();
    let mut parsed_paths: HashMap<usize, Vec<PathBuf>> = HashMap::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if STAGING_META_FILES.contains(&name.as_str())
            || name.starts_with("cover.")
            || name.starts_with(".published")
        {
            continue;
        }
        if Path::new(&name)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("part"))
        {
            remove_entry_path(&path);
            continue;
        }
        let Some((number, extension)) = parse_page_name(&name) else {
            continue;
        };
        if number == 0 || number > total {
            continue;
        }
        parsed_paths.entry(number).or_default().push(path.clone());
        let metadata = path.symlink_metadata().ok();
        let regular = metadata
            .as_ref()
            .is_some_and(|meta| meta.is_file() && !meta.file_type().is_symlink());
        let non_empty = metadata.is_some_and(|meta| meta.len() > 0);
        if regular
            && non_empty
            && let Some(detected) = recognized_extension_of_file(&path)
            && detected == extension
        {
            valid.entry(number).or_default().push(detected);
        }
    }
    let mut found = HashMap::new();
    for (number, paths) in &parsed_paths {
        let valid_here = valid.get(number).map_or(0, Vec::len);
        if valid_here == 1 && paths.len() == 1 {
            if let Some(extension) = valid.get(number).and_then(|list| list.first()) {
                found.insert(*number, *extension);
            }
        } else {
            for path in paths {
                remove_entry_path(path);
            }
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
    /// Directory holding the marker; passed to completion cleanup as `own`.
    staging: PathBuf,
    /// Identity of `staging` when the marker was read; see `DirIdentity`.
    staging_identity: Option<DirIdentity>,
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
    sync_file(&marker).map_err(|error| error.to_string())?;
    sync_parent_dir(&marker).map_err(|error| error.to_string())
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
        staging: staging.to_path_buf(),
        staging_identity: dir_identity(staging),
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

fn regular_non_empty(path: &Path) -> bool {
    path.symlink_metadata()
        .is_ok_and(|meta| meta.is_file() && !meta.file_type().is_symlink() && meta.len() > 0)
}

/// Verifies a published archive against the staged pages it came from.
///
/// Every entry is read to the end (the zip reader checks its CRC), page
/// bytes must equal the staged page bytes, and ComicInfo must be present and
/// non-empty. The cover must be a regular non-empty file.
fn verify_published_archive(
    destination: &Path,
    cover: &Path,
    staging: &Path,
    total: usize,
) -> bool {
    if !regular_non_empty(destination) || !regular_non_empty(cover) {
        return false;
    }
    let Ok(file) = fs::File::open(destination) else {
        return false;
    };
    let Ok(mut archive) = zip::ZipArchive::new(file) else {
        return false;
    };
    if archive.len() != total + 1 {
        return false;
    }
    let mut seen: Vec<usize> = Vec::new();
    let mut has_info = false;
    for index in 0..archive.len() {
        let Ok(mut entry) = archive.by_index(index) else {
            return false;
        };
        if entry.size() == 0 {
            return false;
        }
        let Ok(name) = entry.name().map(|name| name.into_owned()) else {
            return false;
        };
        let mut bytes = Vec::new();
        if entry.read_to_end(&mut bytes).is_err() || bytes.is_empty() {
            return false;
        }
        if name == "ComicInfo.xml" {
            has_info = true;
            continue;
        }
        let Some((number, _)) = parse_page_name(&name) else {
            return false;
        };
        if number == 0 || number > total || seen.contains(&number) {
            return false;
        }
        seen.push(number);
        let Ok(staged) = fs::read(staging.join(&name)) else {
            return false;
        };
        if staged != bytes {
            return false;
        }
    }
    has_info && seen.len() == total
}

/// Whether a marker destination sits directly in `expected_series_dir`.
///
/// Both sides are canonicalized (falling back to the recorded path when a
/// side no longer resolves), as `prepare_paths` canonicalizes the requested
/// series directory: a marker recorded through a symlinked spelling of the
/// same directory must still match, and a stale marker recorded for another
/// output directory must not. Only the parent is compared, so archives
/// claimed under a `-2`, `-3`, ... name by `publish_no_replace` match too.
fn destination_in_series_dir(destination: &Path, expected_series_dir: &Path) -> bool {
    let destination = fs::canonicalize(destination).unwrap_or_else(|_| destination.to_path_buf());
    let expected =
        fs::canonicalize(expected_series_dir).unwrap_or_else(|_| expected_series_dir.to_path_buf());
    destination.parent() == Some(expected.as_path())
}

/// Identity of one published file, recorded by its publisher so
/// refused-finish cleanup can tell its own files from a successor's.
#[derive(Debug, PartialEq, Eq)]
struct FileIdentity {
    len: u64,
    created: Option<SystemTime>,
    modified: Option<SystemTime>,
    #[cfg(unix)]
    device: u64,
    #[cfg(unix)]
    inode: u64,
}

fn file_identity(path: &Path) -> Option<FileIdentity> {
    let metadata = fs::metadata(path).ok()?;
    Some(FileIdentity {
        len: metadata.len(),
        created: metadata.created().ok(),
        modified: metadata.modified().ok(),
        #[cfg(unix)]
        device: metadata.dev(),
        #[cfg(unix)]
        inode: metadata.ino(),
    })
}

/// Identity of one directory, recorded when an attempt is bound; only
/// the fields below are compared.
#[derive(Debug, Clone, PartialEq, Eq)]
struct DirIdentity {
    #[cfg(unix)]
    device: u64,
    #[cfg(unix)]
    inode: u64,
    #[cfg(not(unix))]
    created: Option<SystemTime>,
}

fn dir_identity(path: &Path) -> Option<DirIdentity> {
    let metadata = fs::metadata(path).ok()?;
    Some(DirIdentity {
        #[cfg(unix)]
        device: metadata.dev(),
        #[cfg(unix)]
        inode: metadata.ino(),
        #[cfg(not(unix))]
        created: metadata.created().ok(),
    })
}

/// Removes `path` only while it is still the exact file `identity` was
/// recorded for. A successor that adopted the file replaced it with its
/// own copy (see `transfer_adopted_ownership`), so the identity no longer
/// matches and the adopted file is left for the successor's job.
///
/// Returns `Ok(true)` when the file was removed, `Ok(false)` when it was
/// not still owned, and `Err` when removing a still-owned file failed.
fn remove_if_still_owned(path: &Path, identity: &Option<FileIdentity>) -> Result<bool, String> {
    let still_owned = match (identity, file_identity(path)) {
        (Some(recorded), Some(current)) => recorded == &current,
        _ => false,
    };
    if still_owned {
        fs::remove_file(path)
            .map(|()| true)
            .map_err(|error| format!("cannot remove {}: {error}", path.display()))
    } else {
        Ok(false)
    }
}

fn adoption_temp(path: &Path) -> Result<PathBuf, String> {
    let parent = path
        .parent()
        .ok_or_else(|| format!("published file has no parent directory: {}", path.display()))?;
    let file_name = path
        .file_name()
        .map_or_else(String::new, |name| name.to_string_lossy().into_owned());
    if file_name.is_empty() {
        return Err(format!("published file has no name: {}", path.display()));
    }
    Ok(parent.join(format!(".{file_name}.adopting-{}", std::process::id())))
}

/// Removes adoption temporaries left for this same file by a crashed
/// earlier adoption, so a retry heals instead of leaking them. Scoped to
/// this file's name only; other files' temporaries are left alone.
fn sweep_stale_adoption_temps(path: &Path) {
    let Some(parent) = path.parent() else {
        return;
    };
    let Some(file_name) = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
    else {
        return;
    };
    let prefix = format!(".{file_name}.adopting-");
    let Ok(entries) = fs::read_dir(parent) else {
        return;
    };
    for entry in entries.flatten() {
        if !entry.file_name().to_string_lossy().starts_with(&prefix) {
            continue;
        }
        let stale = entry.path();
        let removable = stale
            .symlink_metadata()
            .is_ok_and(|metadata| !metadata.is_dir() || metadata.file_type().is_symlink());
        if removable {
            let _ = fs::remove_file(&stale);
        }
    }
}

/// Copies one verified file to a synced sibling adoption temporary. A
/// failed copy removes the temporary and leaves the original untouched,
/// so the caller can prepare both copies before renaming either over
/// its original.
fn copy_to_adoption_temp(path: &Path) -> Result<PathBuf, String> {
    let temporary = adoption_temp(path)?;
    sweep_stale_adoption_temps(path);
    let copied = fs::copy(path, &temporary)
        .map_err(|error| format!("cannot adopt {}: {error}", path.display()))
        .and_then(|_| {
            sync_file(&temporary)
                .map_err(|error| format!("cannot adopt {}: {error}", path.display()))
        });
    match copied {
        Ok(()) => Ok(temporary),
        Err(message) => {
            let _ = fs::remove_file(&temporary);
            Err(message)
        }
    }
}

/// Replaces the verified archive and Cover with this attempt's copies. The
/// predecessor recorded the originals' identities when it published, so
/// its refused-finish cleanup will not match these paths.
fn transfer_adopted_ownership(marker: &PublishedArchive) -> Result<(), String> {
    // Both copies are prepared before either rename, so a failure while
    // copying leaves both originals (and the marker) untouched and a
    // rerun can adopt again cleanly.
    let destination_temp = copy_to_adoption_temp(&marker.destination)?;
    let cover_temp = match copy_to_adoption_temp(&marker.cover) {
        Ok(temporary) => temporary,
        Err(message) => {
            let _ = fs::remove_file(&destination_temp);
            return Err(message);
        }
    };
    if let Err(error) = fs::rename(&destination_temp, &marker.destination) {
        let _ = fs::remove_file(&destination_temp);
        let _ = fs::remove_file(&cover_temp);
        return Err(format!(
            "cannot adopt {}: {error}",
            marker.destination.display()
        ));
    }
    if let Err(error) = fs::rename(&cover_temp, &marker.cover) {
        let _ = fs::remove_file(&cover_temp);
        return Err(format!("cannot adopt {}: {error}", marker.cover.display()));
    }
    sync_parent_dir(&marker.destination)
        .map_err(|error| format!("cannot adopt {}: {error}", marker.destination.display()))?;
    sync_parent_dir(&marker.cover)
        .map_err(|error| format!("cannot adopt {}: {error}", marker.cover.display()))
}

fn recover_or_discard_published(
    staging: &Path,
    current_urls: &[String],
    expected_series_dir: &Path,
) -> Result<Option<PublishedArchive>, String> {
    let Some(marker) = read_published_archive(staging) else {
        return Ok(None);
    };
    // Markers written before series directories were canonicalized can hold
    // relative destination or cover paths; resolving either against a
    // changed working directory would recover the wrong file. Discard the
    // marker and rebuild from staging instead.
    if !marker.destination.is_absolute() || !marker.cover.is_absolute() {
        let _ = fs::remove_file(staging.join(".published"));
        return Ok(None);
    }
    // A marker left by an attempt for another output directory names an
    // archive outside the requested series directory. Recovering it would
    // finish this job against the wrong output, so discard only the marker
    // and let the download rebuild into the requested directory.
    if !destination_in_series_dir(&marker.destination, expected_series_dir) {
        let _ = fs::remove_file(staging.join(".published"));
        return Ok(None);
    }
    if marker.destination.is_file() {
        if published_matches(staging, &marker, current_urls) {
            if verify_published_archive(&marker.destination, &marker.cover, staging, marker.total) {
                // A failure here keeps the marker and staging, so a rerun can adopt again.
                transfer_adopted_ownership(&marker)?;
                return Ok(Some(marker));
            }
            // The archive does not verify (truncated, wrong entry set, or a
            // missing cover): keep staging and the destination untouched,
            // drop the marker, and rebuild.
            let _ = fs::remove_file(staging.join(".published"));
            return Ok(None);
        }
        let _ = fs::remove_dir_all(staging);
        // A discarded attempt candidate stays gone: the next allocation
        // reuses the freed name, and recreating it empty would leave a
        // leftover directory that no cleanup can safely reclaim (a
        // concurrent cleanup cannot tell it from a just-allocated
        // attempt). A flat container candidate is recreated in place,
        // because later binding writes into the container itself.
        let is_attempt_candidate = staging
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| attempt_suffix(name).is_some());
        if !is_attempt_candidate {
            let _ = fs::create_dir_all(staging);
        }
    } else {
        let _ = fs::remove_file(staging.join(".published"));
    }
    Ok(None)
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
    let delays = retry.delays().to_vec();
    let mut attempts = 0usize;
    // One attempt is the whole page stage: fetch, validate, and write. Any
    // failure retries under the same backoff schedule. The permit gates one
    // attempt only, so a backing-off page never blocks ready siblings.
    loop {
        let Ok(_permit) = Arc::clone(&permits).acquire_owned().await else {
            return failure(
                "page download stopped: the page download limit closed while waiting".to_owned(),
            );
        };
        let failure_message: String = match fetch(url.clone(), headers.clone()).await {
            Ok(bytes) if bytes.is_empty() => format!("empty page body: {url}"),
            Ok(bytes) => match recognized_image_extension(&bytes) {
                None => format!("page body is not a recognized image: {url}"),
                Some(extension) => {
                    let written = spawn_blocking({
                        let staging = staging.clone();
                        move || write_page(&staging, number, extension, &bytes)
                    })
                    .await;
                    match written {
                        Ok(Ok(())) => {
                            return PageOutcome {
                                url: url.clone(),
                                staged: Ok(StagedFile {
                                    url: url.clone(),
                                    number,
                                    extension,
                                    file_name: format!("{number:03}.{extension}"),
                                }),
                            };
                        }
                        Ok(Err(error)) => error,
                        Err(error) => error.to_string(),
                    }
                }
            },
            Err(error) => error,
        };
        if attempts < delays.len() {
            drop(_permit);
            sleep(delays[attempts]).await;
            attempts += 1;
        } else {
            return failure(failure_message);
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
    // Recovery may have recreated the staging directory after a page-list
    // change; restore the owner binding before anything trusts its contents.
    let owner_written = spawn_blocking({
        let staging = staging.to_path_buf();
        let request = request.clone();
        move || write_staging_owner(&staging, &request)
    })
    .await;
    match owner_written {
        Ok(Ok(())) => {}
        Ok(Err(message)) => return Err((message, 0)),
        Err(error) => return Err((error.to_string(), 0)),
    }
    let manifest = spawn_blocking({
        let staging = staging.to_path_buf();
        move || read_pages_manifest(&staging)
    })
    .await
    .unwrap_or(None);
    // No manifest means nothing proves the staged pages belong to this page
    // list, so they are discarded below exactly like a mismatched manifest.
    // A freshly allocated staging directory has no pages to discard.
    let manifest_matches = matches!(manifest.as_ref(), Some(urls) if urls == &request.page_urls);
    let existing = if manifest_matches {
        spawn_blocking({
            let staging = staging.to_path_buf();
            move || existing_pages(&staging, total)
        })
        .await
        .unwrap_or_default()
    } else {
        // New URLs are recorded only after every stale entry is gone; a
        // removal failure aborts here and leaves the old manifest in place.
        let discarded = spawn_blocking({
            let staging = staging.to_path_buf();
            move || discard_stale_pages(&staging)
        })
        .await;
        match discarded {
            Ok(Ok(())) => {}
            Ok(Err(message)) => return Err((message, 0)),
            Err(error) => return Err((error.to_string(), 0)),
        }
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
    if !manifest_matches {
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
        && let Some(extension) = recognized_image_extension(&bytes)
    {
        return Ok((bytes, extension));
    }
    if let Some(url) = request.cover_fallback_url.as_deref() {
        if let Some(page) = staged.iter().find(|page| page.url == url) {
            let path = staging.join(&page.file_name);
            if let Ok(Ok(bytes)) = spawn_blocking(move || fs::read(path)).await
                && let Some(extension) = recognized_image_extension(&bytes)
            {
                return Ok((bytes, extension));
            }
        }
        if let Ok(bytes) = fetch(url.to_owned(), request.cover_fallback_headers.clone()).await
            && let Some(extension) = recognized_image_extension(&bytes)
        {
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
    let recorded = job.fail(staging, total, downloaded, message).await;
    let message = match recorded {
        Ok(()) => message.to_owned(),
        Err(error) => match staging {
            Some(path) => format!(
                "{message}; failed to record the job failure for staging {}: {error}",
                path.display()
            ),
            None => format!("{message}; failed to record the job failure: {error}"),
        },
    };
    ChapterFailure {
        message,
        staging: staging.map(Path::to_path_buf),
        failed_pages,
    }
}

/// Stages one Chapter, assembles its CBZ, publishes it and updates the Download Job.
///
/// Pages are fetched concurrently under a fixed limit. Each Page attempt (fetch, validate, and
/// write) is retried on its own backoff schedule; a Page that still fails does not stop the
/// remaining Pages from staging, and the chapter then fails without publishing. The archive is
/// published only when every expected Page is present and validated. A staging directory supplied
/// through [`ChapterRequest::resume_staging`] is
/// reused only when its owner file names this chapter and the directory accepts
/// new entries; otherwise fresh staging under the requested output is used.
/// Already staged Pages that validate are skipped and anything else is refetched.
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
    if total == 0 {
        let message = format!("chapter has no pages: {}", request.chapter_url);
        return Err(fail_chapter(job, None, 0, 0, &message, Vec::new()).await);
    }
    if page_permits.is_closed() {
        let message =
            "page download stopped: the page download limit closed while waiting".to_owned();
        return Err(fail_chapter(job, None, 0, 0, &message, Vec::new()).await);
    }
    let prepared = spawn_blocking({
        let request = request.clone();
        move || prepare_paths(&request, padding_width)
    })
    .await;
    let mut paths = match prepared {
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
    // The claim is held from here on, so this attempt may bind its own
    // writable directory inside the chapter container and adopt a
    // predecessor's pages or verified published archive from there.
    let bound = spawn_blocking({
        let request = request.clone();
        let staging = paths.staging.clone();
        let series_dir = paths.series_dir.clone();
        move || bind_attempt(&request, &staging, &series_dir)
    })
    .await;
    let published = match bound {
        Ok(Ok(BoundAttempt::Recovered(marker))) => Some(marker),
        Ok(Ok(BoundAttempt::Ready(attempt))) => {
            paths.attempt_identity = dir_identity(&attempt);
            paths.attempt = attempt;
            None
        }
        Ok(Err(message)) => {
            return Err(
                fail_chapter(job, Some(&paths.staging), total, 0, &message, Vec::new()).await,
            );
        }
        Err(error) => {
            return Err(fail_chapter(
                job,
                Some(&paths.staging),
                total,
                0,
                &error.to_string(),
                Vec::new(),
            )
            .await);
        }
    };
    if let Some(published) = published {
        let mut warning: Option<String> = None;
        match job
            .finish(&paths.staging, published.total, published.pages)
            .await
        {
            Ok(()) => {}
            Err(FinishError::ClaimLost(message)) => {
                // The published files were not removed: staging and the
                // marker stay for a retry.
                let retained = match (published.destination.exists(), published.cover.exists()) {
                    (true, true) => format!(
                        "; published archive and cover are retained at {} and {}",
                        published.destination.display(),
                        published.cover.display()
                    ),
                    (true, false) => format!(
                        "; published archive is retained at {}",
                        published.destination.display()
                    ),
                    (false, true) => format!(
                        "; published cover is retained at {}",
                        published.cover.display()
                    ),
                    (false, false) => String::new(),
                };
                let message = format!("cannot record completed download job: {message}{retained}");
                return Err(fail_chapter(
                    job,
                    Some(&paths.staging),
                    published.total,
                    published.pages,
                    &message,
                    Vec::new(),
                )
                .await);
            }
            Err(FinishError::Other(message)) => {
                warning = Some(format!("cannot record completed download job: {message}"));
            }
        }
        if warning.is_none() {
            warning = flatten(
                spawn_blocking({
                    let staging = paths.staging.clone();
                    let own = published.staging.clone();
                    let identity = published.staging_identity.clone();
                    move || remove_completed_staging(&staging, &own, identity.as_ref())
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
        match stage_pages(&request, &paths.attempt, &fetch, &retry, &page_permits).await {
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
        match select_cover(&request, &staged, &paths.attempt, &fetch).await {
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
            let staging = paths.attempt.clone();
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
    let assembled = paths.attempt.join("archive.cbz");
    let archive = flatten(
        spawn_blocking({
            let staging = paths.attempt.clone();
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
    let cover_temp = paths.attempt.join(format!("cover.{cover_extension}"));
    // Write through a sibling and rename, so a retained staged cover that
    // publishing hard-linked to the published cover is never rewritten in
    // place: the rename swaps in a new inode and leaves the old one intact.
    let cover_part = paths.attempt.join(format!("cover.{cover_extension}.part"));
    let cover_written = flatten(
        spawn_blocking({
            let cover_temp = cover_temp.clone();
            move || {
                fs::write(&cover_part, &cover_bytes)?;
                fs::rename(&cover_part, &cover_temp)
            }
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
    // A claim lost between this check and finish is still refused (and
    // cleaned up) by the token check inside finish.
    match job.verify_claim(&paths.staging).await {
        Ok(()) | Err(FinishError::Other(_)) => {}
        Err(FinishError::ClaimLost(message)) => {
            let message = format!("cannot verify download job claim before publishing: {message}");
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
    }
    let cover_desired = paths.series_dir.join(format!("cover.{cover_extension}"));
    // Identities are captured inside the publishing closures, before the
    // published marker exists: a successor can only adopt (and replace)
    // these files after the marker appears, so an identity recorded here
    // always names this attempt's own files.
    let (cover, cover_identity) = match flatten(
        spawn_blocking({
            let cover_temp = cover_temp.clone();
            move || {
                publish_no_replace(&cover_temp, &cover_desired)
                    .map(|cover| (file_identity(&cover), cover))
            }
        })
        .await,
    ) {
        Ok((cover_identity, cover)) => (cover, cover_identity),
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
    let published = flatten(
        spawn_blocking({
            let assembled = assembled.clone();
            let destination = paths.destination.clone();
            let staging = paths.attempt.clone();
            let cover = cover.clone();
            let page_urls = request.page_urls.clone();
            move || {
                let destination = publish_no_replace(&assembled, &destination)?;
                let identity = file_identity(&destination);
                if let Err(message) = write_published_marker(
                    &staging,
                    &destination,
                    &cover,
                    total,
                    downloaded,
                    &page_urls,
                ) {
                    return Err(match remove_if_still_owned(&destination, &identity) {
                        Ok(true) => message,
                        Ok(false) if destination.exists() => {
                            format!("{message}; archive retained at {}", destination.display())
                        }
                        Ok(false) => message,
                        Err(error) => format!("{message}; {error}"),
                    });
                }
                Ok::<_, String>((destination, identity))
            }
        })
        .await,
    );
    let (destination, destination_identity) = match published {
        Ok((destination, identity)) => (destination, identity),
        Err(message) => {
            let remove_cover = cover.clone();
            let retained_cover = remove_cover.clone();
            let removal = flatten(
                spawn_blocking(move || remove_if_still_owned(&remove_cover, &cover_identity)).await,
            );
            let message = match removal {
                Ok(true) => message,
                Ok(false) if retained_cover.exists() => {
                    format!("{message}; cover retained at {}", retained_cover.display())
                }
                Ok(false) => message,
                Err(error) => format!("{message}; {error}"),
            };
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
    match job.finish(&paths.staging, total, downloaded).await {
        Ok(()) => {}
        Err(FinishError::ClaimLost(message)) => {
            // The claim token check refused this attempt after it already
            // published. Remove exactly the cover and archive files this
            // attempt claimed through publish_no_replace and still owns: a
            // successor or a pre-existing file holds a different path, and
            // an adopting successor holds these same paths as its own
            // copies, so neither is touched. Removed paths are not named
            // in the failure; a file that could not be removed, or one a
            // successor now owns, is named as retained instead.
            let remove_destination = destination.clone();
            let remove_cover = cover.clone();
            let notes = match spawn_blocking(move || {
                let mut notes = Vec::new();
                for (label, path, identity) in [
                    ("cover", remove_cover, &cover_identity),
                    ("archive", remove_destination, &destination_identity),
                ] {
                    match remove_if_still_owned(&path, identity) {
                        Ok(true) => {}
                        Ok(false) if path.exists() => {
                            notes.push(format!("{label} retained at {}", path.display()));
                        }
                        Ok(false) => {}
                        Err(error) => notes.push(error),
                    }
                }
                notes
            })
            .await
            {
                Ok(notes) => notes,
                Err(error) => vec![error.to_string()],
            };
            let mut message = format!("cannot record completed download job: {message}");
            if !notes.is_empty() {
                message.push_str("; ");
                message.push_str(&notes.join("; "));
            }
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
        Err(FinishError::Other(message)) => {
            warning = Some(format!("cannot record completed download job: {message}"));
        }
    }
    if warning.is_none() {
        warning = flatten(
            spawn_blocking({
                let staging = paths.staging.clone();
                let own = paths.attempt.clone();
                let identity = paths.attempt_identity.clone();
                move || remove_completed_staging(&staging, &own, identity.as_ref())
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
        ) -> impl std::future::Future<Output = Result<(), super::FinishError>> + Send {
            std::future::ready(Ok(()))
        }

        fn verify_claim(
            &self,
            _staging: &Path,
        ) -> impl std::future::Future<Output = Result<(), super::FinishError>> + Send {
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

    fn adopted_marker(root: &Path) -> super::PublishedArchive {
        super::PublishedArchive {
            destination: root.join("Chapter 001.cbz"),
            cover: root.join("cover.png"),
            total: 1,
            pages: 1,
            page_urls: Vec::new(),
            staging: root.to_path_buf(),
            staging_identity: None,
        }
    }

    fn adoption_temp_names(root: &Path) -> Vec<String> {
        fs::read_dir(root)
            .expect("read root")
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.contains(".adopting-"))
            .collect()
    }

    #[test]
    fn an_adoption_copy_failure_leaves_both_originals_untouched() {
        let root = tempfile::tempdir().expect("temporary directory");
        let destination = root.path().join("Chapter 001.cbz");
        fs::write(&destination, b"archive bytes").expect("write archive");
        // The Cover path is a directory, so preparing its copy fails after
        // the archive copy is already ready.
        fs::create_dir(root.path().join("cover.png")).expect("create cover directory");
        let before = super::file_identity(&destination);

        let result = super::transfer_adopted_ownership(&adopted_marker(root.path()));

        assert!(result.is_err(), "second adoption copy must fail");
        assert_eq!(
            fs::read(&destination).expect("read archive"),
            b"archive bytes",
            "failed adoption replaced the archive original"
        );
        assert_eq!(super::file_identity(&destination), before);
        assert!(
            adoption_temp_names(root.path()).is_empty(),
            "failed adoption left temporaries behind"
        );
    }

    #[test]
    fn adoption_replaces_both_files_and_sweeps_only_their_stale_temps() {
        let root = tempfile::tempdir().expect("temporary directory");
        let destination = root.path().join("Chapter 001.cbz");
        let cover = root.path().join("cover.png");
        fs::write(&destination, b"archive bytes").expect("write archive");
        fs::write(&cover, b"cover bytes").expect("write cover");
        let stale = root.path().join(".Chapter 001.cbz.adopting-999999");
        fs::write(&stale, b"stale copy").expect("write stale temporary");
        let unrelated = root.path().join(".other.cbz.adopting-999999");
        fs::write(&unrelated, b"unrelated").expect("write unrelated temporary");

        super::transfer_adopted_ownership(&adopted_marker(root.path())).expect("adoption succeeds");

        assert_eq!(
            fs::read(&destination).expect("read archive"),
            b"archive bytes"
        );
        assert_eq!(fs::read(&cover).expect("read cover"), b"cover bytes");
        assert!(
            !stale.exists(),
            "stale adoption temporary for this file was not swept"
        );
        assert!(
            unrelated.is_file(),
            "adoption swept a temporary belonging to another file"
        );
        assert!(
            adoption_temp_names(root.path()) == [".other.cbz.adopting-999999"],
            "adoption left its own temporaries behind"
        );
    }

    #[test]
    fn removing_a_still_owned_path_surfaces_a_removal_failure() {
        let root = tempfile::tempdir().expect("temporary directory");
        // A directory where the owned file belongs cannot be removed as a
        // file, whatever the caller's privileges.
        let path = root.path().join("Chapter 001.cbz");
        fs::create_dir(&path).expect("create directory at the owned path");
        let identity = super::file_identity(&path);

        let error = super::remove_if_still_owned(&path, &identity)
            .expect_err("removing a directory as a file must fail");

        assert!(error.contains("cannot remove"), "unexpected error: {error}");
        assert!(path.is_dir(), "failed removal tore the directory down");
    }
}
