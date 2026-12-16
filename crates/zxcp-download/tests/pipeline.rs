// SPDX-License-Identifier: GPL-3.0-or-later

//! Public pipeline behavior: bounded concurrency, retry backoff, isolation and staging resume.

use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use tokio::{
    sync::{Semaphore, mpsc, oneshot},
    time::Instant,
};
use zip::ZipArchive;
use zxcp_download::{
    ChapterFailure, ChapterRequest, FinishError, JobHandle, PAGE_CONCURRENCY, Retry,
    download_chapter, page_permits,
};

const PNG: &[u8] = b"\x89PNG\r\n\x1a\nbytes";

#[derive(Default)]
struct RecordingJob {
    states: Mutex<Vec<String>>,
    attempts: AtomicUsize,
}

impl JobHandle for RecordingJob {
    fn start(
        &self,
        staging: &Path,
    ) -> impl std::future::Future<Output = Result<(), String>> + Send {
        let staging = staging.to_path_buf();
        async move {
            self.attempts.fetch_add(1, Ordering::Relaxed);
            self.states
                .lock()
                .expect("recording is usable")
                .push(format!("downloading:{}", staging.display()));
            Ok(())
        }
    }

    fn finish(
        &self,
        _staging: &Path,
        _total: usize,
        _downloaded: usize,
    ) -> impl std::future::Future<Output = Result<(), FinishError>> + Send {
        self.states
            .lock()
            .expect("recording is usable")
            .push("downloaded".to_owned());
        std::future::ready(Ok(()))
    }

    fn verify_claim(
        &self,
        _staging: &Path,
    ) -> impl std::future::Future<Output = Result<(), FinishError>> + Send {
        std::future::ready(Ok(()))
    }

    fn fail(
        &self,
        staging: Option<&Path>,
        _total: usize,
        _downloaded: usize,
        error: &str,
    ) -> impl std::future::Future<Output = Result<(), String>> + Send {
        let staging = staging.map(Path::to_path_buf);
        async move {
            self.states
                .lock()
                .expect("recording is usable")
                .push(format!(
                    "error:{}:{error}",
                    staging.map_or_else(|| "none".to_owned(), |path| path.display().to_string())
                ));
            Ok(())
        }
    }
}

struct FailingFinishJob;

impl JobHandle for FailingFinishJob {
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
    ) -> impl std::future::Future<Output = Result<(), FinishError>> + Send {
        std::future::ready(Err(FinishError::Other("database is locked".to_owned())))
    }

    fn verify_claim(
        &self,
        _staging: &Path,
    ) -> impl std::future::Future<Output = Result<(), FinishError>> + Send {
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

/// A job whose finish blocks until released, then refuses as a stale claim.
struct GatedClaimLostJob {
    entered: mpsc::UnboundedSender<()>,
    release: Arc<Mutex<Option<oneshot::Receiver<()>>>>,
}

impl JobHandle for GatedClaimLostJob {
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
    ) -> impl std::future::Future<Output = Result<(), FinishError>> + Send {
        let entered = self.entered.clone();
        let release = Arc::clone(&self.release);
        async move {
            let _ = entered.send(());
            let receiver = release.lock().expect("release is usable").take();
            if let Some(receiver) = receiver {
                let _ = receiver.await;
            }
            Err(FinishError::ClaimLost(
                "job 1 result was not recorded because this run no longer holds the claim on it"
                    .to_owned(),
            ))
        }
    }

    fn verify_claim(
        &self,
        _staging: &Path,
    ) -> impl std::future::Future<Output = Result<(), FinishError>> + Send {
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

/// A job whose finish blocks until released, then returns Ok.
struct GatedFinishJob {
    entered: mpsc::UnboundedSender<()>,
    release: Arc<Mutex<Option<oneshot::Receiver<()>>>>,
}

impl JobHandle for GatedFinishJob {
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
    ) -> impl std::future::Future<Output = Result<(), FinishError>> + Send {
        let entered = self.entered.clone();
        let release = Arc::clone(&self.release);
        async move {
            let _ = entered.send(());
            let receiver = release.lock().expect("release is usable").take();
            if let Some(receiver) = receiver {
                let _ = receiver.await;
            }
            Ok(())
        }
    }

    fn verify_claim(
        &self,
        _staging: &Path,
    ) -> impl std::future::Future<Output = Result<(), FinishError>> + Send {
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

/// A job whose claim is already lost before anything is published.
struct ClaimLostBeforePublishJob;

impl JobHandle for ClaimLostBeforePublishJob {
    fn start(
        &self,
        _staging: &Path,
    ) -> impl std::future::Future<Output = Result<(), String>> + Send {
        std::future::ready(Ok(()))
    }

    fn verify_claim(
        &self,
        _staging: &Path,
    ) -> impl std::future::Future<Output = Result<(), FinishError>> + Send {
        std::future::ready(Err(FinishError::ClaimLost(
            "job 1 result was not recorded because this run no longer holds the claim on it"
                .to_owned(),
        )))
    }

    fn finish(
        &self,
        _staging: &Path,
        _total: usize,
        _downloaded: usize,
    ) -> impl std::future::Future<Output = Result<(), FinishError>> + Send {
        std::future::poll_fn(|_| {
            panic!("finish must not run when claim verification fails before publishing")
        })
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

/// A recording job whose claim is lost at verification or at finish.
struct RecordingClaimLostJob {
    fail_calls: Arc<AtomicUsize>,
    lose_at_finish: bool,
}

impl JobHandle for RecordingClaimLostJob {
    fn start(
        &self,
        _staging: &Path,
    ) -> impl std::future::Future<Output = Result<(), String>> + Send {
        std::future::ready(Ok(()))
    }

    fn verify_claim(
        &self,
        _staging: &Path,
    ) -> impl std::future::Future<Output = Result<(), FinishError>> + Send {
        if self.lose_at_finish {
            std::future::ready(Ok(()))
        } else {
            std::future::ready(Err(FinishError::ClaimLost(
                "job 1 result was not recorded because this run no longer holds the claim on it"
                    .to_owned(),
            )))
        }
    }

    fn finish(
        &self,
        _staging: &Path,
        _total: usize,
        _downloaded: usize,
    ) -> impl std::future::Future<Output = Result<(), FinishError>> + Send {
        assert!(
            self.lose_at_finish,
            "finish must not run when claim verification fails"
        );
        std::future::ready(Err(FinishError::ClaimLost(
            "job 1 result was not recorded because this run no longer holds the claim on it"
                .to_owned(),
        )))
    }

    fn fail(
        &self,
        _staging: Option<&Path>,
        _total: usize,
        _downloaded: usize,
        _error: &str,
    ) -> impl std::future::Future<Output = Result<(), String>> + Send {
        self.fail_calls.fetch_add(1, Ordering::SeqCst);
        std::future::ready(Ok(()))
    }
}

/// A job whose claim check hits a transient store error before publishing.
struct OtherVerifyJob;

impl JobHandle for OtherVerifyJob {
    fn start(
        &self,
        _staging: &Path,
    ) -> impl std::future::Future<Output = Result<(), String>> + Send {
        std::future::ready(Ok(()))
    }

    fn verify_claim(
        &self,
        _staging: &Path,
    ) -> impl std::future::Future<Output = Result<(), FinishError>> + Send {
        std::future::ready(Err(FinishError::Other("database is locked".to_owned())))
    }

    fn finish(
        &self,
        _staging: &Path,
        _total: usize,
        _downloaded: usize,
    ) -> impl std::future::Future<Output = Result<(), FinishError>> + Send {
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

struct PanicFinishJob;

impl JobHandle for PanicFinishJob {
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
    ) -> impl std::future::Future<Output = Result<(), FinishError>> + Send {
        std::future::poll_fn(|_| panic!("simulated crash between rename and finish"))
    }

    fn verify_claim(
        &self,
        _staging: &Path,
    ) -> impl std::future::Future<Output = Result<(), FinishError>> + Send {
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

/// Attempt subdirectories inside a chapter staging directory, sorted by name.
fn attempt_dirs(staging: &Path) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = fs::read_dir(staging)
        .expect("read staging directory")
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.is_dir()
                && path
                    .file_name()
                    .is_some_and(|name| name.to_string_lossy().starts_with(".staging-attempt"))
        })
        .collect();
    dirs.sort();
    dirs
}

/// The single attempt directory kept inside a chapter staging directory.
fn the_attempt_dir(staging: &Path) -> PathBuf {
    attempt_dirs(staging)
        .into_iter()
        .next()
        .expect("attempt staging is kept")
}

fn cbz_page_bytes(archive_path: &Path, entry: &str) -> Vec<u8> {
    let file = fs::File::open(archive_path).expect("open CBZ");
    let mut archive = ZipArchive::new(file).expect("read CBZ");
    let mut page = archive.by_name(entry).expect("page entry");
    let mut bytes = Vec::new();
    page.read_to_end(&mut bytes).expect("read page entry");
    bytes
}

fn find_staging(series: &Path) -> PathBuf {
    fs::read_dir(series)
        .expect("read series directory")
        .flatten()
        .map(|entry| entry.path())
        .find(|path| {
            path.is_dir()
                && path
                    .file_name()
                    .is_some_and(|name| name.to_string_lossy().starts_with(".staging"))
        })
        .expect("staging directory kept")
}

#[expect(
    clippy::case_sensitive_file_extension_comparisons,
    reason = "product archives always use lowercase .cbz; accepting .CBZ would mask a naming regression"
)]
fn archive_names(series: &Path) -> Vec<String> {
    fs::read_dir(series)
        .expect("read series directory")
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.ends_with(".cbz"))
        .collect()
}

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

fn series_dir(root: &Path) -> PathBuf {
    // Production canonicalizes the series directory, so expected paths
    // must canonicalize the output prefix when the temp directory is
    // reached through a symlink.
    let base = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    base.join("Alpha Source").join("Alpha Series")
}

fn seed_owner(staging: &Path) {
    fs::write(
        staging.join(".owner"),
        "https://series.test/a/12.5\nAlpha Source\nAlpha Series\n12.5\n",
    )
    .expect("seed staging owner");
}

fn seed_manifest(staging: &Path, page_urls: &[String]) {
    let mut text = page_urls.join("\n");
    if !page_urls.is_empty() {
        text.push('\n');
    }
    fs::write(staging.join(".pages"), text).expect("seed staging manifest");
}

async fn settle() {
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
}

fn page_slots() -> Arc<Semaphore> {
    Arc::new(Semaphore::new(PAGE_CONCURRENCY))
}

#[tokio::test(start_paused = true)]
async fn a_failed_page_is_retried_at_two_four_and_eight_seconds() {
    let root = tempfile::tempdir().expect("temporary directory");
    let chapter = request(root.path());
    let page_url = chapter.page_urls[0].clone();
    let (attempts, mut received) = mpsc::unbounded_channel::<Instant>();
    let fetch = move |_url: String, _headers: Vec<(String, String)>| {
        let attempts = attempts.clone();
        async move {
            let _ = attempts.send(Instant::now());
            Err::<Vec<u8>, String>("transient failure".to_owned())
        }
    };
    let job = RecordingJob::default();
    let task = tokio::spawn(async move {
        download_chapter(chapter, 3, fetch, &job, Retry::default(), page_slots()).await
    });

    let first = received.recv().await.expect("first attempt");
    settle().await;
    tokio::time::advance(Duration::from_secs(1)).await;
    settle().await;
    assert!(
        received.try_recv().is_err(),
        "retry before the backoff elapsed"
    );

    tokio::time::advance(Duration::from_secs(1)).await;
    let second = received.recv().await.expect("second attempt");
    settle().await;
    tokio::time::advance(Duration::from_secs(4)).await;
    let third = received.recv().await.expect("third attempt");
    settle().await;
    tokio::time::advance(Duration::from_secs(8)).await;
    let fourth = received.recv().await.expect("fourth attempt");

    let failure = task.await.expect("task").expect_err("all attempts fail");
    assert_eq!(second.duration_since(first), Duration::from_secs(2));
    assert_eq!(third.duration_since(first), Duration::from_secs(6));
    assert_eq!(fourth.duration_since(first), Duration::from_secs(14));
    assert_eq!(failure.failed_pages, [page_url]);
}

#[tokio::test]
async fn at_most_five_pages_are_fetched_at_once() {
    let root = tempfile::tempdir().expect("temporary directory");
    let mut chapter = request(root.path());
    chapter.page_urls = (1..=8)
        .map(|number| format!("https://series.test/page{number}.bin"))
        .collect();
    chapter.cover_url = None;
    chapter.cover_fallback_url = Some(chapter.page_urls[0].clone());
    let active = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let (requests, mut received) = mpsc::unbounded_channel::<(String, oneshot::Sender<()>)>();
    let shared_active = Arc::clone(&active);
    let shared_peak = Arc::clone(&peak);
    let fetch = move |url: String, _headers: Vec<(String, String)>| {
        let requests = requests.clone();
        let active = Arc::clone(&shared_active);
        let peak = Arc::clone(&shared_peak);
        async move {
            let current = active.fetch_add(1, Ordering::SeqCst) + 1;
            peak.fetch_max(current, Ordering::SeqCst);
            let (release, wait) = oneshot::channel();
            let _ = requests.send((url, release));
            let _ = wait.await;
            active.fetch_sub(1, Ordering::SeqCst);
            Ok::<Vec<u8>, String>(PNG.to_vec())
        }
    };
    let job = RecordingJob::default();
    let task = tokio::spawn(async move {
        download_chapter(chapter, 3, fetch, &job, Retry::none(), page_slots()).await
    });

    let mut held = Vec::new();
    for _ in 0..5 {
        let (_url, release) = tokio::time::timeout(Duration::from_secs(10), received.recv())
            .await
            .expect("page request arrives within 10s")
            .expect("page request");
        held.push(release);
    }
    tokio::task::yield_now().await;
    assert_eq!(active.load(Ordering::SeqCst), 5);
    assert!(
        received.try_recv().is_err(),
        "sixth page started without a slot"
    );

    for _ in 0..3 {
        drop(held.pop().expect("held slot"));
        let (_url, release) = tokio::time::timeout(Duration::from_secs(10), received.recv())
            .await
            .expect("page request arrives within 10s")
            .expect("page request");
        held.push(release);
    }
    drop(held);
    let result = task.await.expect("task").expect("download succeeds");

    assert_eq!(peak.load(Ordering::SeqCst), 5);
    assert_eq!(result.pages, 8);
}

#[tokio::test(start_paused = true)]
async fn a_retry_backoff_does_not_hold_the_page_permit() {
    let root = tempfile::tempdir().expect("temporary directory");
    let mut chapter = request(root.path());
    let first_page = "https://series.test/retrying.bin".to_owned();
    let second_page = "https://series.test/ready.bin".to_owned();
    chapter.page_urls = vec![first_page.clone(), second_page.clone()];
    let (starts_tx, mut starts_rx) = mpsc::unbounded_channel::<String>();
    let first_attempts = Arc::new(AtomicUsize::new(0));
    let fetch_first_attempts = Arc::clone(&first_attempts);
    let fetch_first_page = first_page.clone();
    let fetch = move |url: String, _headers: Vec<(String, String)>| {
        let starts_tx = starts_tx.clone();
        let first_attempts = Arc::clone(&fetch_first_attempts);
        let first_page = fetch_first_page.clone();
        async move {
            let label = if url == first_page {
                let attempt = first_attempts.fetch_add(1, Ordering::SeqCst) + 1;
                format!("{url}#{attempt}")
            } else {
                url.clone()
            };
            let _ = starts_tx.send(label);
            if url == first_page && first_attempts.load(Ordering::SeqCst) == 1 {
                Err("transient failure".to_owned())
            } else {
                Ok::<Vec<u8>, String>(PNG.to_vec())
            }
        }
    };
    let job = RecordingJob::default();
    let permits = Arc::new(Semaphore::new(1));
    let task = tokio::spawn(async move {
        download_chapter(
            chapter,
            3,
            fetch,
            &job,
            Retry::new([Duration::from_secs(2)]),
            permits,
        )
        .await
    });

    let first = starts_rx.recv().await.expect("first page attempt");
    assert_eq!(first, format!("{first_page}#1"));
    settle().await;
    assert_eq!(
        starts_rx
            .try_recv()
            .expect("second page fetches during backoff"),
        second_page,
        "a ready page must fetch while the first page backs off"
    );

    tokio::time::advance(Duration::from_secs(2)).await;
    settle().await;
    let retried = starts_rx.recv().await.expect("retried page attempt");
    assert_eq!(retried, format!("{first_page}#2"));

    let result = task
        .await
        .expect("task")
        .expect("download succeeds after retry");
    assert_eq!(result.pages, 2);
}

#[test]
fn a_zero_page_permit_budget_is_clamped_to_one() {
    assert_eq!(page_permits(0).available_permits(), 1);
    assert_eq!(page_permits(3).available_permits(), 3);
}

#[tokio::test]
async fn a_closed_page_permit_budget_fails_instead_of_hanging() {
    let root = tempfile::tempdir().expect("temporary directory");
    let chapter = request(root.path());
    let permits = Arc::new(Semaphore::new(1));
    permits.close();
    let fetch = |_url: String, _headers: Vec<(String, String)>| async {
        Ok::<Vec<u8>, String>(PNG.to_vec())
    };

    let failure = tokio::time::timeout(
        Duration::from_secs(5),
        download_chapter(
            chapter,
            3,
            fetch,
            &RecordingJob::default(),
            Retry::none(),
            permits,
        ),
    )
    .await
    .expect("dispatch does not hang on a closed budget")
    .expect_err("a closed budget fails the chapter");

    assert!(
        failure.message.contains("page download limit closed"),
        "unexpected message: {}",
        failure.message
    );
    assert!(!series_dir(root.path()).join("Chapter 012.5.cbz").exists());
}

#[tokio::test]
async fn a_failed_page_is_isolated_and_blocks_publication() {
    let root = tempfile::tempdir().expect("temporary directory");
    let mut chapter = request(root.path());
    let good = "https://series.test/good.bin".to_owned();
    let bad = "https://series.test/bad.bin".to_owned();
    chapter.page_urls = vec![good, bad.clone()];
    let failing_url = bad.clone();
    let fetch = move |url: String, _headers: Vec<(String, String)>| {
        let failing_url = failing_url.clone();
        async move {
            if url == failing_url {
                Err("HTTP 404".to_owned())
            } else {
                Ok(PNG.to_vec())
            }
        }
    };
    let job = RecordingJob::default();

    let failure: ChapterFailure =
        download_chapter(chapter, 3, fetch, &job, Retry::none(), page_slots())
            .await
            .expect_err("one missing page fails the chapter");

    assert_eq!(failure.failed_pages, [bad]);
    let staging = failure.staging.expect("staging is kept");
    assert!(staging.is_dir());
    assert!(the_attempt_dir(&staging).join("001.png").is_file());
    assert!(!series_dir(root.path()).join("Chapter 012.5.cbz").exists());
    assert_eq!(
        job.states.lock().expect("recording is usable").len(),
        2,
        "start and fail are recorded"
    );
}

#[tokio::test]
async fn page_headers_reach_the_fetcher() {
    let root = tempfile::tempdir().expect("temporary directory");
    let mut chapter = request(root.path());
    let page_url = "https://series.test/guarded.bin".to_owned();
    chapter.page_urls = vec![page_url.clone()];
    let referer = (
        "Referer".to_owned(),
        "https://series.test/chapter".to_owned(),
    );
    let custom = ("X-Request-Token".to_owned(), "token".to_owned());
    chapter.page_headers = vec![vec![referer.clone(), custom.clone()]];
    chapter.cover_url = None;
    chapter.cover_fallback_url = Some(page_url.clone());
    let guarded = page_url.clone();
    let seen = Arc::new(Mutex::new(Vec::<(String, Vec<(String, String)>)>::new()));
    let recorded = Arc::clone(&seen);
    let expected_referer = referer.clone();
    let expected_custom = custom.clone();
    let fetch = move |url: String, headers: Vec<(String, String)>| {
        let guarded = guarded.clone();
        let referer = expected_referer.clone();
        let custom = expected_custom.clone();
        let recorded = Arc::clone(&recorded);
        async move {
            recorded
                .lock()
                .expect("recording is usable")
                .push((url.clone(), headers.clone()));
            if url == guarded && (!headers.contains(&referer) || !headers.contains(&custom)) {
                return Err(format!("missing required headers: {headers:?}"));
            }
            Ok::<Vec<u8>, String>(PNG.to_vec())
        }
    };

    let result = download_chapter(
        chapter,
        3,
        fetch,
        &RecordingJob::default(),
        Retry::none(),
        page_slots(),
    )
    .await;

    let seen = seen.lock().expect("recording is usable");
    let page_call = seen
        .iter()
        .find(|(url, _)| url == &page_url)
        .unwrap_or_else(|| panic!("page was not fetched: {seen:?}"));
    assert!(
        page_call.1.contains(&referer),
        "missing Referer: {:?}",
        page_call.1
    );
    assert!(
        page_call.1.contains(&custom),
        "missing custom header: {:?}",
        page_call.1
    );
    drop(seen);
    let result = result.expect("download succeeds");
    assert_eq!(result.pages, 1);
}

#[tokio::test]
async fn fallback_cover_uses_fallback_headers_when_thumbnail_fails() {
    let root = tempfile::tempdir().expect("temporary directory");
    let mut chapter = request(root.path());
    let fallback_url = "https://series.test/fallback.jpg".to_owned();
    chapter.cover_url = Some("https://series.test/cover.jpg".to_owned());
    chapter.cover_fallback_url = Some(fallback_url.clone());
    let thumbnail_headers = vec![(
        "Referer".to_owned(),
        "https://series.test/series".to_owned(),
    )];
    chapter.cover_headers = thumbnail_headers.clone();
    let fallback_headers = vec![("X-Token".to_owned(), "token".to_owned())];
    chapter.cover_fallback_headers = fallback_headers.clone();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&calls);
    let fetch = move |url: String, headers: Vec<(String, String)>| {
        let recorded = Arc::clone(&recorded);
        async move {
            recorded
                .lock()
                .expect("recording is usable")
                .push((url.clone(), headers));
            if url == "https://series.test/cover.jpg" {
                Err("thumbnail unavailable".to_owned())
            } else {
                Ok::<Vec<u8>, String>(PNG.to_vec())
            }
        }
    };

    let result = download_chapter(
        chapter,
        3,
        fetch,
        &RecordingJob::default(),
        Retry::none(),
        page_slots(),
    )
    .await
    .expect("download succeeds");

    assert_eq!(result.pages, 1);
    let calls = calls.lock().expect("recording is usable");
    let thumbnail_call = calls
        .iter()
        .find(|(url, _)| url == "https://series.test/cover.jpg")
        .unwrap_or_else(|| panic!("thumbnail was not fetched: {calls:?}"));
    assert_eq!(thumbnail_call.1, thumbnail_headers);
    let fallback_call = calls
        .iter()
        .find(|(url, _)| url == "https://series.test/fallback.jpg")
        .unwrap_or_else(|| panic!("fallback cover was not fetched: {calls:?}"));
    assert_eq!(fallback_call.1, fallback_headers);
}

#[tokio::test]
async fn a_finish_failure_after_publication_warns_and_leaves_one_archive() {
    let root = tempfile::tempdir().expect("temporary directory");
    let chapter = request(root.path());
    let fetch = |_url: String, _headers: Vec<(String, String)>| async {
        Ok::<Vec<u8>, String>(PNG.to_vec())
    };

    let result = download_chapter(
        chapter,
        3,
        fetch,
        &FailingFinishJob,
        Retry::none(),
        page_slots(),
    )
    .await
    .expect("a finish failure after publication is a warning");

    assert!(
        result
            .warning
            .as_deref()
            .is_some_and(|warning| warning.contains("database is locked")),
        "unexpected warning: {:?}",
        result.warning
    );
    assert!(result.path.is_file());
    let archives = archive_names(&series_dir(root.path()));
    assert_eq!(archives.len(), 1, "archives: {archives:?}");
    assert!(
        !archives[0].contains("(2)"),
        "duplicate archive published: {archives:?}"
    );
}

#[tokio::test]
async fn a_stale_worker_finish_refusal_removes_only_its_published_files() {
    let root = tempfile::tempdir().expect("temporary directory");
    let series = series_dir(root.path());

    let mut zombie_png = PNG.to_vec();
    zombie_png.extend_from_slice(b"zombie page bytes");
    let mut successor_png = PNG.to_vec();
    successor_png.extend_from_slice(b"successor page bytes");

    let (finish_entered_tx, mut finish_entered_rx) = mpsc::unbounded_channel::<()>();
    let (finish_release_tx, finish_release_rx) = oneshot::channel::<()>();
    let zombie_job = GatedClaimLostJob {
        entered: finish_entered_tx,
        release: Arc::new(Mutex::new(Some(finish_release_rx))),
    };
    let zombie_fetch = {
        let bytes = zombie_png.clone();
        move |_url: String, _headers: Vec<(String, String)>| {
            let bytes = bytes.clone();
            async move { Ok::<Vec<u8>, String>(bytes) }
        }
    };
    let zombie_chapter = request(root.path());
    let zombie_task = tokio::spawn(async move {
        download_chapter(
            zombie_chapter,
            3,
            zombie_fetch,
            &zombie_job,
            Retry::none(),
            page_slots(),
        )
        .await
    });
    finish_entered_rx
        .recv()
        .await
        .expect("zombie reached its finish after publishing");

    // The zombie has published its cover and archive and is suspended in
    // finish, where its claim token check will refuse.
    let zombie_destination = series.join("Chapter 012.5.cbz");
    let zombie_cover = series.join("cover.png");
    assert!(
        zombie_destination.is_file(),
        "zombie archive was not published"
    );
    assert!(zombie_cover.is_file(), "zombie cover was not published");
    let staging = find_staging(&series);

    // The successor wins the job and publishes its own archive and cover
    // under the next free names, finishing validly.
    let mut successor_chapter = request(root.path());
    successor_chapter.page_urls = vec!["https://series.test/successor.bin".to_owned()];
    successor_chapter.resume_staging = Some(staging.clone());
    let successor_fetch = {
        let bytes = successor_png.clone();
        move |_url: String, _headers: Vec<(String, String)>| {
            let bytes = bytes.clone();
            async move { Ok::<Vec<u8>, String>(bytes) }
        }
    };
    let successor = download_chapter(
        successor_chapter,
        3,
        successor_fetch,
        &RecordingJob::default(),
        Retry::none(),
        page_slots(),
    )
    .await
    .expect("successor finishes validly");
    assert_eq!(successor.warning, None, "valid finish gained a warning");
    assert_eq!(
        successor.path.file_name().and_then(|name| name.to_str()),
        Some("Chapter 012.5-2.cbz")
    );

    finish_release_tx
        .send(())
        .expect("release the zombie finish");
    let zombie = zombie_task
        .await
        .expect("zombie task")
        .expect_err("claim loss after publishing is a failure");
    assert!(
        zombie.message.contains("no longer holds the claim"),
        "unexpected zombie failure: {}",
        zombie.message
    );
    assert!(
        !zombie
            .message
            .contains(&zombie_destination.display().to_string()),
        "failure names the archive path its cleanup deleted: {}",
        zombie.message
    );
    assert!(
        !zombie.message.contains(&zombie_cover.display().to_string()),
        "failure names the cover path its cleanup deleted: {}",
        zombie.message
    );

    assert!(
        !zombie_destination.exists(),
        "archive published by the stale worker was left behind"
    );
    assert!(
        !zombie_cover.exists(),
        "cover published by the stale worker was left behind"
    );
    assert_eq!(
        cbz_page_bytes(&successor.path, "001.png"),
        successor_png,
        "successor archive was removed or corrupted by the stale cleanup"
    );
    assert!(successor.cover.is_file(), "successor cover was removed");
    assert_eq!(archive_names(&series), ["Chapter 012.5-2.cbz"]);
}

#[tokio::test]
async fn a_predecessor_finish_refusal_keeps_the_files_its_successor_adopted() {
    let root = tempfile::tempdir().expect("temporary directory");
    let series = series_dir(root.path());

    let (finish_entered_tx, mut finish_entered_rx) = mpsc::unbounded_channel::<()>();
    let (finish_release_tx, finish_release_rx) = oneshot::channel::<()>();
    let predecessor_job = GatedClaimLostJob {
        entered: finish_entered_tx,
        release: Arc::new(Mutex::new(Some(finish_release_rx))),
    };
    let predecessor_fetch = |_url: String, _headers: Vec<(String, String)>| async {
        Ok::<Vec<u8>, String>(PNG.to_vec())
    };
    let predecessor_chapter = request(root.path());
    let predecessor_task = tokio::spawn(async move {
        download_chapter(
            predecessor_chapter,
            3,
            predecessor_fetch,
            &predecessor_job,
            Retry::none(),
            page_slots(),
        )
        .await
    });
    finish_entered_rx
        .recv()
        .await
        .expect("predecessor reached its finish after publishing");

    // The predecessor has published its cover and archive and is suspended
    // in finish, where its claim token check will refuse. A successor with
    // the same Page URLs then adopts exactly those files through marker
    // recovery and records the job downloaded.
    let adopted_destination = series.join("Chapter 012.5.cbz");
    let adopted_cover = series.join("cover.png");
    assert!(
        adopted_destination.is_file(),
        "predecessor archive was not published"
    );
    assert!(
        adopted_cover.is_file(),
        "predecessor cover was not published"
    );
    let staging = find_staging(&series);

    let mut successor_chapter = request(root.path());
    successor_chapter.resume_staging = Some(staging.clone());
    let calls = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&calls);
    let successor_fetch = move |url: String, _headers: Vec<(String, String)>| {
        let recorded = Arc::clone(&recorded);
        async move {
            recorded.lock().expect("recording is usable").push(url);
            Ok::<Vec<u8>, String>(PNG.to_vec())
        }
    };
    let successor_job = RecordingJob::default();
    let successor = download_chapter(
        successor_chapter,
        3,
        successor_fetch,
        &successor_job,
        Retry::none(),
        page_slots(),
    )
    .await
    .expect("successor adopts the published archive");
    assert_eq!(successor.warning, None, "adopting finish gained a warning");
    assert_eq!(successor.path, adopted_destination);
    assert_eq!(successor.cover, adopted_cover);
    assert!(
        calls.lock().expect("recording is usable").is_empty(),
        "successor refetched instead of adopting the published archive"
    );
    assert!(
        successor_job
            .states
            .lock()
            .expect("recording is usable")
            .iter()
            .any(|state| state == "downloaded"),
        "successor did not record the job downloaded"
    );

    finish_release_tx
        .send(())
        .expect("release the predecessor finish");
    let predecessor = predecessor_task
        .await
        .expect("predecessor task")
        .expect_err("claim loss after publishing is a failure");
    assert!(
        predecessor.message.contains("no longer holds the claim"),
        "unexpected predecessor failure: {}",
        predecessor.message
    );
    assert!(
        predecessor
            .message
            .contains(&adopted_destination.display().to_string()),
        "predecessor failure does not describe the retained archive: {}",
        predecessor.message
    );
    assert!(
        predecessor
            .message
            .contains(&adopted_cover.display().to_string()),
        "predecessor failure does not describe the retained cover: {}",
        predecessor.message
    );

    assert!(
        adopted_cover.is_file(),
        "successor-adopted cover was deleted by the predecessor"
    );
    assert_eq!(
        cbz_page_bytes(&adopted_destination, "001.png"),
        PNG,
        "successor-adopted archive was deleted or corrupted by the predecessor"
    );
    assert_eq!(archive_names(&series), ["Chapter 012.5.cbz"]);
}

#[tokio::test]
async fn completion_cleanup_cannot_delete_a_rerun_active_staging() {
    let root = tempfile::tempdir().expect("temporary directory");
    let series = series_dir(root.path());

    let (finish_entered_tx, mut finish_entered_rx) = mpsc::unbounded_channel::<()>();
    let (finish_release_tx, finish_release_rx) = oneshot::channel::<()>();
    let first_job = GatedFinishJob {
        entered: finish_entered_tx,
        release: Arc::new(Mutex::new(Some(finish_release_rx))),
    };
    let first_fetch = |_url: String, _headers: Vec<(String, String)>| async {
        Ok::<Vec<u8>, String>(PNG.to_vec())
    };
    let first_chapter = request(root.path());
    let first_task = tokio::spawn(async move {
        download_chapter(
            first_chapter,
            3,
            first_fetch,
            &first_job,
            Retry::none(),
            page_slots(),
        )
        .await
    });
    finish_entered_rx
        .recv()
        .await
        .expect("first run reached its finish after publishing");

    // The first run has published and recorded nothing yet: its completion
    // cleanup is still pending behind the gated finish. A rerun borrowing
    // the previous run's staging binds its own attempt there and is blocked
    // fetching its page when the first run cleanup finally runs.
    let staging = find_staging(&series);
    let mut rerun_chapter = request(root.path());
    rerun_chapter.page_urls = vec!["https://series.test/two.bin".to_owned()];
    rerun_chapter.resume_staging = Some(staging.clone());
    let (fetch_entered_tx, mut fetch_entered_rx) = mpsc::unbounded_channel::<()>();
    let (fetch_release_tx, fetch_release_rx) = oneshot::channel::<()>();
    let fetch_release = Arc::new(Mutex::new(Some(fetch_release_rx)));
    let rerun_fetch = move |_url: String, _headers: Vec<(String, String)>| {
        let entered = fetch_entered_tx.clone();
        let release = Arc::clone(&fetch_release);
        async move {
            let _ = entered.send(());
            let receiver = release.lock().expect("release is usable").take();
            if let Some(receiver) = receiver {
                let _ = receiver.await;
            }
            Ok::<Vec<u8>, String>(PNG.to_vec())
        }
    };
    let rerun_task = tokio::spawn(async move {
        download_chapter(
            rerun_chapter,
            3,
            rerun_fetch,
            &RecordingJob::default(),
            Retry::none(),
            page_slots(),
        )
        .await
    });
    fetch_entered_rx
        .recv()
        .await
        .expect("rerun reached its page fetch inside the borrowed staging");

    finish_release_tx
        .send(())
        .expect("release the first finish");
    let first = first_task
        .await
        .expect("first task")
        .expect("first run completes after its cleanup");
    assert!(first.path.is_file(), "first archive was not published");

    fetch_release_tx.send(()).expect("release the rerun fetch");
    let rerun = rerun_task
        .await
        .expect("rerun task")
        .expect("rerun completes after the previous run cleanup");
    assert_eq!(cbz_page_bytes(&rerun.path, "001.png"), PNG);
    assert!(
        rerun.path.is_file(),
        "rerun archive left by the previous run cleanup is missing"
    );
    assert!(
        first.path.is_file(),
        "first archive was removed by the rerun cleanup"
    );
    assert!(!staging.exists(), "staging survived both cleanups");
}

#[tokio::test]
async fn recovered_cleanup_cannot_delete_a_rerun_active_staging() {
    let root = tempfile::tempdir().expect("temporary directory");
    let series = series_dir(root.path());
    let fetch = |_url: String, _headers: Vec<(String, String)>| async {
        Ok::<Vec<u8>, String>(PNG.to_vec())
    };
    let first = download_chapter(
        request(root.path()),
        3,
        fetch,
        &FailingFinishJob,
        Retry::none(),
        page_slots(),
    )
    .await
    .expect("finish failure after publication is a warning");
    assert!(first.warning.is_some());
    let staging = find_staging(&series);

    // The second run recovers the published archive and is gated inside
    // its finish, so its recovered-site completion cleanup is pending.
    let (finish_entered_tx, mut finish_entered_rx) = mpsc::unbounded_channel::<()>();
    let (finish_release_tx, finish_release_rx) = oneshot::channel::<()>();
    let recovering_job = GatedFinishJob {
        entered: finish_entered_tx,
        release: Arc::new(Mutex::new(Some(finish_release_rx))),
    };
    let mut recovering_chapter = request(root.path());
    recovering_chapter.resume_staging = Some(staging.clone());
    let recovering_fetch = |_url: String, _headers: Vec<(String, String)>| async {
        Ok::<Vec<u8>, String>(PNG.to_vec())
    };
    let recovering_task = tokio::spawn(async move {
        download_chapter(
            recovering_chapter,
            3,
            recovering_fetch,
            &recovering_job,
            Retry::none(),
            page_slots(),
        )
        .await
    });
    finish_entered_rx
        .recv()
        .await
        .expect("recovering run reached its finish");

    // A third run with a changed page list discards the recovered marker,
    // binds its own attempt in the borrowed container, and blocks in its
    // page fetch while the recovering run cleanup is still pending.
    let mut rerun_chapter = request(root.path());
    rerun_chapter.page_urls = vec!["https://series.test/two.bin".to_owned()];
    rerun_chapter.resume_staging = Some(staging.clone());
    let (fetch_entered_tx, mut fetch_entered_rx) = mpsc::unbounded_channel::<()>();
    let (fetch_release_tx, fetch_release_rx) = oneshot::channel::<()>();
    let fetch_release = Arc::new(Mutex::new(Some(fetch_release_rx)));
    let rerun_fetch = move |_url: String, _headers: Vec<(String, String)>| {
        let entered = fetch_entered_tx.clone();
        let release = Arc::clone(&fetch_release);
        async move {
            let _ = entered.send(());
            let receiver = release.lock().expect("release is usable").take();
            if let Some(receiver) = receiver {
                let _ = receiver.await;
            }
            Ok::<Vec<u8>, String>(PNG.to_vec())
        }
    };
    let rerun_task = tokio::spawn(async move {
        download_chapter(
            rerun_chapter,
            3,
            rerun_fetch,
            &RecordingJob::default(),
            Retry::none(),
            page_slots(),
        )
        .await
    });
    fetch_entered_rx
        .recv()
        .await
        .expect("rerun reached its page fetch inside the borrowed staging");

    finish_release_tx
        .send(())
        .expect("release the recovering finish");
    let recovered = recovering_task
        .await
        .expect("recovering task")
        .expect("recovering run completes after its cleanup");
    assert_eq!(recovered.path, first.path);
    assert!(recovered.path.is_file(), "recovered archive is missing");

    fetch_release_tx.send(()).expect("release the rerun fetch");
    let rerun = rerun_task
        .await
        .expect("rerun task")
        .expect("rerun completes after the recovered cleanup");
    assert_eq!(cbz_page_bytes(&rerun.path, "001.png"), PNG);
    assert!(
        rerun.path.is_file(),
        "rerun archive left by the recovered cleanup is missing"
    );
    assert!(
        first.path.is_file(),
        "published archive was removed by a later cleanup"
    );
    assert!(!staging.exists(), "staging survived both cleanups");
}

#[tokio::test]
async fn a_recovered_archive_whose_finish_loses_the_claim_is_a_failure_naming_the_retained_files() {
    let root = tempfile::tempdir().expect("temporary directory");
    let series = series_dir(root.path());
    let fetch = |_url: String, _headers: Vec<(String, String)>| async {
        Ok::<Vec<u8>, String>(PNG.to_vec())
    };
    let first = download_chapter(
        request(root.path()),
        3,
        fetch,
        &FailingFinishJob,
        Retry::none(),
        page_slots(),
    )
    .await
    .expect("finish failure after publication is a warning");
    assert!(first.warning.is_some());
    let destination = series.join("Chapter 012.5.cbz");
    let cover = series.join("cover.png");
    assert!(destination.is_file(), "first archive was not published");
    assert!(cover.is_file(), "first cover was not published");
    let staging = find_staging(&series);

    // The rerun recovers the published archive, then loses its claim at
    // finish. The published files are retained for a later retry, so the
    // failure must describe them instead of reporting success.
    let (finish_entered_tx, mut finish_entered_rx) = mpsc::unbounded_channel::<()>();
    let (finish_release_tx, finish_release_rx) = oneshot::channel::<()>();
    let recovering_job = GatedClaimLostJob {
        entered: finish_entered_tx,
        release: Arc::new(Mutex::new(Some(finish_release_rx))),
    };
    let mut chapter = request(root.path());
    chapter.resume_staging = Some(staging.clone());
    let calls = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&calls);
    let recovering_fetch = move |url: String, _headers: Vec<(String, String)>| {
        let recorded = Arc::clone(&recorded);
        async move {
            recorded.lock().expect("recording is usable").push(url);
            Ok::<Vec<u8>, String>(PNG.to_vec())
        }
    };
    let recovering_task = tokio::spawn(async move {
        download_chapter(
            chapter,
            3,
            recovering_fetch,
            &recovering_job,
            Retry::none(),
            page_slots(),
        )
        .await
    });
    finish_entered_rx
        .recv()
        .await
        .expect("recovering run reached its finish");
    assert!(
        calls.lock().expect("recording is usable").is_empty(),
        "recovering run refetched instead of adopting the published archive"
    );

    finish_release_tx
        .send(())
        .expect("release the recovering finish");
    let failure = recovering_task
        .await
        .expect("recovering task")
        .expect_err("claim loss on a recovered archive is a failure");
    assert!(
        failure.message.contains("no longer holds the claim"),
        "unexpected recovering failure: {}",
        failure.message
    );
    assert!(
        failure.message.contains(&destination.display().to_string()),
        "failure does not describe the retained archive: {}",
        failure.message
    );
    assert!(
        failure.message.contains(&cover.display().to_string()),
        "failure does not describe the retained cover: {}",
        failure.message
    );
    assert!(
        destination.is_file(),
        "retained archive was removed by the claim-loss failure"
    );
    assert!(
        cover.is_file(),
        "retained cover was removed by the claim-loss failure"
    );
    assert!(
        staging.is_dir(),
        "staging was removed instead of being kept for a retry"
    );
}

#[tokio::test]
async fn a_claim_lost_before_publishing_never_occupies_the_output_names() {
    let root = tempfile::tempdir().expect("temporary directory");
    let series = series_dir(root.path());
    let fetch = |_url: String, _headers: Vec<(String, String)>| async {
        Ok::<Vec<u8>, String>(PNG.to_vec())
    };

    let failure = download_chapter(
        request(root.path()),
        3,
        fetch,
        &ClaimLostBeforePublishJob,
        Retry::none(),
        page_slots(),
    )
    .await
    .expect_err("claim loss before publishing is a failure");

    assert!(
        failure.message.contains("no longer holds the claim"),
        "unexpected failure: {}",
        failure.message
    );
    assert_eq!(
        archive_names(&series),
        Vec::<String>::new(),
        "claim-lost attempt occupied an archive name"
    );
    assert!(
        !series.join("cover.png").exists(),
        "claim-lost attempt occupied the cover name"
    );
}

#[tokio::test]
async fn a_transient_verify_failure_proceeds_to_publish_and_finish() {
    let root = tempfile::tempdir().expect("temporary directory");
    let series = series_dir(root.path());
    let fetch = |_url: String, _headers: Vec<(String, String)>| async {
        Ok::<Vec<u8>, String>(PNG.to_vec())
    };

    let result = download_chapter(
        request(root.path()),
        3,
        fetch,
        &OtherVerifyJob,
        Retry::none(),
        page_slots(),
    )
    .await
    .expect("transient verify failure does not fail the chapter");

    assert_eq!(result.warning, None, "transient verify failure warned");
    assert_eq!(archive_names(&series).len(), 1, "archive was not published");
    assert!(result.cover.is_file(), "published cover is missing");
}

#[tokio::test]
async fn a_retry_restores_a_displaced_owner_and_reuses_its_staged_pages() {
    let root = tempfile::tempdir().expect("temporary directory");
    let series = series_dir(root.path());
    let staging = series.join(".staging");
    fs::create_dir_all(&staging).expect("create staging directory");
    let mut sentinel = PNG.to_vec();
    sentinel.extend_from_slice(b"staged before the reclaim crash");
    fs::write(staging.join("001.png"), &sentinel).expect("write staged page");
    seed_manifest(&staging, &["https://series.test/one.bin".to_owned()]);
    seed_owner(&staging);
    // Crash left the owner displaced under its temp name, with no `.owner`.
    fs::rename(
        staging.join(".owner"),
        staging.join(".owner.reclaiming-4242-0"),
    )
    .expect("displace the owner as a crashed reclaim left it");

    let page_calls = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&page_calls);
    let fetch = move |url: String, _headers: Vec<(String, String)>| {
        let counted = Arc::clone(&counted);
        async move {
            if url.contains("one.bin") {
                counted.fetch_add(1, Ordering::SeqCst);
                Ok::<Vec<u8>, String>(PNG.to_vec())
            } else {
                Ok::<Vec<u8>, String>(PNG.to_vec())
            }
        }
    };
    let mut chapter = request(root.path());
    chapter.resume_staging = Some(staging.clone());

    let result = download_chapter(
        chapter,
        3,
        fetch,
        &RecordingJob::default(),
        Retry::none(),
        page_slots(),
    )
    .await
    .expect("retry succeeds by reusing the displaced owner's container");

    assert_eq!(
        page_calls.load(Ordering::SeqCst),
        0,
        "staged page was refetched instead of reusing the restored container"
    );
    assert_eq!(cbz_page_bytes(&result.path, "001.png"), sentinel);
    assert!(!staging.exists(), "reused staging was not cleaned up");
}

#[tokio::test]
async fn a_claim_loss_never_records_a_job_failure() {
    for lose_at_finish in [false, true] {
        let root = tempfile::tempdir().expect("temporary directory");
        let fail_calls = Arc::new(AtomicUsize::new(0));
        let job = RecordingClaimLostJob {
            fail_calls: Arc::clone(&fail_calls),
            lose_at_finish,
        };
        let fetch = |_url: String, _headers: Vec<(String, String)>| async {
            Ok::<Vec<u8>, String>(PNG.to_vec())
        };

        let failure = download_chapter(
            request(root.path()),
            3,
            fetch,
            &job,
            Retry::none(),
            page_slots(),
        )
        .await
        .expect_err("claim loss is a failure");

        assert!(
            failure.message.contains("no longer holds the claim"),
            "unexpected failure (lose_at_finish={lose_at_finish}): {}",
            failure.message
        );
        assert_eq!(
            fail_calls.load(Ordering::SeqCst),
            0,
            "job.fail was called on a claim-lost path (lose_at_finish={lose_at_finish})"
        );
    }

    // The recovered-archive path takes the same claim-lost failure.
    let root = tempfile::tempdir().expect("temporary directory");
    let series = series_dir(root.path());
    let fetch = |_url: String, _headers: Vec<(String, String)>| async {
        Ok::<Vec<u8>, String>(PNG.to_vec())
    };
    let first = download_chapter(
        request(root.path()),
        3,
        fetch,
        &FailingFinishJob,
        Retry::none(),
        page_slots(),
    )
    .await
    .expect("finish failure after publication is a warning");
    assert!(first.warning.is_some());
    let staging = find_staging(&series);
    let fail_calls = Arc::new(AtomicUsize::new(0));
    let job = RecordingClaimLostJob {
        fail_calls: Arc::clone(&fail_calls),
        lose_at_finish: true,
    };
    let mut chapter = request(root.path());
    chapter.resume_staging = Some(staging);
    let recovery_fetches = Arc::new(AtomicUsize::new(0));
    let recovery_fetches_in_fetch = Arc::clone(&recovery_fetches);
    let fetch = move |_url: String, _headers: Vec<(String, String)>| {
        let recovery_fetches = Arc::clone(&recovery_fetches_in_fetch);
        async move {
            recovery_fetches.fetch_add(1, Ordering::SeqCst);
            Err::<Vec<u8>, String>("recovery must not fetch".to_owned())
        }
    };

    let failure = download_chapter(chapter, 3, fetch, &job, Retry::none(), page_slots())
        .await
        .expect_err("claim loss on a recovered archive is a failure");

    assert!(
        failure.message.contains("no longer holds the claim"),
        "unexpected recovered failure: {}",
        failure.message
    );
    assert_eq!(
        fail_calls.load(Ordering::SeqCst),
        0,
        "job.fail was called on the recovered claim-lost path"
    );
    assert_eq!(
        recovery_fetches.load(Ordering::SeqCst),
        0,
        "the recovered archive was refetched instead of adopted"
    );
    assert!(first.path.is_file(), "retained archive was removed");
    assert!(
        series.join("cover.png").is_file(),
        "retained cover was removed by the claim-loss failure"
    );
}

#[tokio::test]
async fn a_marker_write_failure_removes_only_the_attempts_own_published_files() {
    let root = tempfile::tempdir().expect("temporary directory");
    let series = series_dir(root.path());
    let fetch = |_url: String, _headers: Vec<(String, String)>| async {
        Ok::<Vec<u8>, String>(PNG.to_vec())
    };
    let first = download_chapter(
        request(root.path()),
        3,
        fetch,
        &FailingFinishJob,
        Retry::none(),
        page_slots(),
    )
    .await
    .expect("finish failure after publication is a warning");
    assert!(first.warning.is_some());
    let staging = find_staging(&series);
    let attempt = the_attempt_dir(&staging);
    // A directory where the marker file belongs makes the next attempt's
    // marker write fail after it has published its own archive and Cover.
    let marker_path = attempt.join(".published");
    fs::remove_file(&marker_path).expect("remove first marker file");
    fs::create_dir(&marker_path).expect("seed marker path as a directory");

    let mut chapter = request(root.path());
    chapter.resume_staging = Some(staging);
    let fetch = |_url: String, _headers: Vec<(String, String)>| async {
        Ok::<Vec<u8>, String>(PNG.to_vec())
    };
    let failure = download_chapter(
        chapter,
        3,
        fetch,
        &RecordingJob::default(),
        Retry::none(),
        page_slots(),
    )
    .await
    .expect_err("marker write failure fails the chapter");
    assert!(!failure.message.is_empty());

    assert_eq!(archive_names(&series), ["Chapter 012.5.cbz"]);
    assert!(
        series.join("cover.png").is_file(),
        "first run cover was removed by the failed attempt"
    );
    assert!(
        !series.join("cover-2.png").exists(),
        "failed attempt cover was left behind"
    );
}

#[tokio::test]
async fn a_crash_between_rename_and_finish_recovers_the_published_archive() {
    let root = tempfile::tempdir().expect("temporary directory");
    let chapter = request(root.path());
    let fetch = |_url: String, _headers: Vec<(String, String)>| async {
        Ok::<Vec<u8>, String>(PNG.to_vec())
    };
    let job = PanicFinishJob;
    let crashed = tokio::spawn(async move {
        download_chapter(chapter, 3, fetch, &job, Retry::none(), page_slots()).await
    })
    .await;
    assert!(crashed.is_err(), "finish crash ends the download task");

    let destination = series_dir(root.path()).join("Chapter 012.5.cbz");
    assert!(
        destination.is_file(),
        "archive was not published before finish ran"
    );
    let staging = find_staging(&series_dir(root.path()));

    let mut chapter = request(root.path());
    chapter.resume_staging = Some(staging.clone());
    let calls = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&calls);
    let fetch = move |url: String, _headers: Vec<(String, String)>| {
        let recorded = Arc::clone(&recorded);
        async move {
            recorded.lock().expect("recording is usable").push(url);
            Ok::<Vec<u8>, String>(PNG.to_vec())
        }
    };
    let result = download_chapter(
        chapter,
        3,
        fetch,
        &RecordingJob::default(),
        Retry::none(),
        page_slots(),
    )
    .await
    .expect("rerun recovers the published archive");

    assert_eq!(result.path, destination);
    assert!(
        calls.lock().expect("recording is usable").is_empty(),
        "rerun refetched instead of recognising the published archive"
    );
    assert!(!staging.exists(), "recovered staging was not cleaned up");
    assert_eq!(archive_names(&series_dir(root.path())).len(), 1);
}

#[tokio::test]
async fn a_finish_failure_followed_by_a_rerun_publishes_one_archive() {
    let root = tempfile::tempdir().expect("temporary directory");
    let chapter = request(root.path());
    let fetch = |_url: String, _headers: Vec<(String, String)>| async {
        Ok::<Vec<u8>, String>(PNG.to_vec())
    };
    let first = download_chapter(
        chapter,
        3,
        fetch,
        &FailingFinishJob,
        Retry::none(),
        page_slots(),
    )
    .await
    .expect("finish failure after publication is a warning");
    assert!(first.warning.is_some());
    let staging = find_staging(&series_dir(root.path()));

    let mut chapter = request(root.path());
    chapter.resume_staging = Some(staging.clone());
    let calls = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&calls);
    let fetch = move |url: String, _headers: Vec<(String, String)>| {
        let recorded = Arc::clone(&recorded);
        async move {
            recorded.lock().expect("recording is usable").push(url);
            Ok::<Vec<u8>, String>(PNG.to_vec())
        }
    };
    let job = RecordingJob::default();
    let second = download_chapter(chapter, 3, fetch, &job, Retry::none(), page_slots())
        .await
        .expect("rerun finishes the recorded job");

    assert_eq!(second.path, first.path);
    assert!(
        calls.lock().expect("recording is usable").is_empty(),
        "rerun redownloaded pages for a published archive"
    );
    assert_eq!(
        archive_names(&series_dir(root.path())),
        [first
            .path
            .file_name()
            .expect("archive name")
            .to_string_lossy()]
    );
    assert!(!staging.exists(), "staging survived the recovered rerun");
    assert!(
        job.states
            .lock()
            .expect("recording is usable")
            .iter()
            .any(|state| state == "downloaded"),
        "rerun did not finish the job"
    );
}

#[tokio::test]
async fn a_stale_published_marker_for_another_output_directory_is_not_recovered() {
    let old_root = tempfile::tempdir().expect("temporary directory");
    let new_root = tempfile::tempdir().expect("temporary directory");
    let fetch = |_url: String, _headers: Vec<(String, String)>| async {
        Ok::<Vec<u8>, String>(PNG.to_vec())
    };
    let first = download_chapter(
        request(old_root.path()),
        3,
        fetch,
        &FailingFinishJob,
        Retry::none(),
        page_slots(),
    )
    .await
    .expect("finish failure after publication is a warning");
    assert!(first.warning.is_some());
    let old_series = series_dir(old_root.path());
    let staging = find_staging(&old_series);

    let mut chapter = request(new_root.path());
    chapter.resume_staging = Some(staging.clone());
    let page_url = chapter.page_urls[0].clone();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&calls);
    let fetch = move |url: String, _headers: Vec<(String, String)>| {
        let recorded = Arc::clone(&recorded);
        async move {
            recorded.lock().expect("recording is usable").push(url);
            Ok::<Vec<u8>, String>(PNG.to_vec())
        }
    };
    let job = RecordingJob::default();
    let second = download_chapter(chapter, 3, fetch, &job, Retry::none(), page_slots())
        .await
        .expect("rerun publishes into the requested output directory");

    let new_series = series_dir(new_root.path());
    assert_eq!(second.path, new_series.join("Chapter 012.5.cbz"));
    assert_eq!(cbz_page_bytes(&second.path, "001.png"), PNG);
    assert_eq!(archive_names(&new_series), ["Chapter 012.5.cbz"]);
    assert!(
        first.path.is_file(),
        "the archive in the old output directory was moved or removed"
    );
    assert_eq!(
        archive_names(&old_series),
        ["Chapter 012.5.cbz"],
        "rerun recovered or republished into the old output directory"
    );
    assert!(
        !calls
            .lock()
            .expect("recording is usable")
            .contains(&page_url),
        "staged page was refetched after the marker was discarded"
    );
    assert!(!staging.exists(), "staging survived the rerun");
    assert!(
        job.states
            .lock()
            .expect("recording is usable")
            .iter()
            .any(|state| state == "downloaded"),
        "rerun did not finish the job"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn a_published_marker_through_a_symlinked_series_directory_still_recovers() {
    let root = tempfile::tempdir().expect("temporary directory");
    let fetch = |_url: String, _headers: Vec<(String, String)>| async {
        Ok::<Vec<u8>, String>(PNG.to_vec())
    };
    let first = download_chapter(
        request(root.path()),
        3,
        fetch,
        &FailingFinishJob,
        Retry::none(),
        page_slots(),
    )
    .await
    .expect("finish failure after publication is a warning");
    assert!(first.warning.is_some());
    let series = series_dir(root.path());
    let staging = find_staging(&series);
    let attempt = the_attempt_dir(&staging);

    let alias_parent = root.path().join("series-alias");
    std::os::unix::fs::symlink(&series, &alias_parent).expect("symlink the series directory");
    let aliased_destination =
        alias_parent.join(first.path.file_name().expect("published archive name"));
    let marker_path = attempt.join(".published");
    let marker = fs::read_to_string(&marker_path).expect("read published marker");
    let destination_text = first.path.to_string_lossy();
    let aliased_text = aliased_destination.to_string_lossy();
    let rewritten = marker.replace(&*destination_text, aliased_text.as_ref());
    assert_ne!(rewritten, marker, "marker destination was not rewritten");
    fs::write(&marker_path, rewritten).expect("rewrite published marker");

    let mut chapter = request(root.path());
    chapter.resume_staging = Some(staging.clone());
    let calls = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&calls);
    let fetch = move |url: String, _headers: Vec<(String, String)>| {
        let recorded = Arc::clone(&recorded);
        async move {
            recorded.lock().expect("recording is usable").push(url);
            Ok::<Vec<u8>, String>(PNG.to_vec())
        }
    };
    let result = download_chapter(
        chapter,
        3,
        fetch,
        &RecordingJob::default(),
        Retry::none(),
        page_slots(),
    )
    .await
    .expect("rerun recovers the published archive");

    assert_eq!(result.path, aliased_destination);
    assert!(
        calls.lock().expect("recording is usable").is_empty(),
        "rerun refetched instead of recognising the published archive"
    );
    assert_eq!(archive_names(&series).len(), 1);
    assert!(!staging.exists(), "recovered staging was not cleaned up");
}

#[tokio::test]
async fn a_rerun_with_an_added_page_does_not_recover_the_stale_archive() {
    let root = tempfile::tempdir().expect("temporary directory");
    let chapter = request(root.path());
    let fetch = |_url: String, _headers: Vec<(String, String)>| async {
        Ok::<Vec<u8>, String>(PNG.to_vec())
    };
    let first = download_chapter(
        chapter,
        3,
        fetch,
        &FailingFinishJob,
        Retry::none(),
        page_slots(),
    )
    .await
    .expect("finish failure after publication is a warning");
    let staging = find_staging(&series_dir(root.path()));

    let mut chapter = request(root.path());
    chapter.page_urls = vec![
        "https://series.test/one.bin".to_owned(),
        "https://series.test/two.bin".to_owned(),
        "https://series.test/three.bin".to_owned(),
    ];
    chapter.resume_staging = Some(staging.clone());
    let calls = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&calls);
    let fetch = move |url: String, _headers: Vec<(String, String)>| {
        let recorded = Arc::clone(&recorded);
        async move {
            recorded.lock().expect("recording is usable").push(url);
            Ok::<Vec<u8>, String>(PNG.to_vec())
        }
    };
    let second = download_chapter(
        chapter.clone(),
        3,
        fetch,
        &RecordingJob::default(),
        Retry::none(),
        page_slots(),
    )
    .await
    .expect("rerun with a changed page list downloads normally");

    assert_eq!(second.pages, 3, "stale archive was recovered as complete");
    let calls = calls.lock().expect("recording is usable");
    let page_calls = calls
        .iter()
        .filter(|url| chapter.page_urls.contains(url))
        .count();
    assert_eq!(page_calls, 3, "fetches: {calls:?}");
    for url in &chapter.page_urls {
        assert!(calls.contains(url), "missing fetch for {url}: {calls:?}");
    }
    drop(calls);
    assert_eq!(
        second.path.file_name().and_then(|name| name.to_str()),
        Some("Chapter 012.5-2.cbz"),
        "stale archive was silently overwritten or reused"
    );
    assert!(first.path.is_file(), "previous archive was overwritten");
    assert_eq!(archive_names(&series_dir(root.path())).len(), 2);
    assert!(!staging.exists(), "staging survived the redownload");
}

#[tokio::test]
async fn a_zombie_and_its_successor_write_to_distinct_attempt_staging() {
    let root = tempfile::tempdir().expect("temporary directory");
    let series = series_dir(root.path());
    let staging = series.join(".staging");
    fs::create_dir_all(&staging).expect("create staging directory");
    seed_owner(&staging);

    let mut zombie_png = PNG.to_vec();
    zombie_png.extend_from_slice(b"zombie page bytes");
    let mut successor_png = PNG.to_vec();
    successor_png.extend_from_slice(b"successor page bytes");

    let mut zombie_chapter = request(root.path());
    zombie_chapter.resume_staging = Some(staging.clone());
    let page_url = zombie_chapter.page_urls[0].clone();

    let (zombie_page_seen_tx, mut zombie_page_seen_rx) = mpsc::unbounded_channel::<()>();
    let (zombie_page_release_tx, zombie_page_release_rx) = oneshot::channel::<()>();
    let zombie_page_release_rx = Arc::new(Mutex::new(Some(zombie_page_release_rx)));
    let zombie_fetch = {
        let page_release = Arc::clone(&zombie_page_release_rx);
        let page_url = page_url.clone();
        let bytes = zombie_png.clone();
        move |url: String, _headers: Vec<(String, String)>| {
            let page_seen = zombie_page_seen_tx.clone();
            let page_release = Arc::clone(&page_release);
            let page_url = page_url.clone();
            let bytes = bytes.clone();
            async move {
                if url == page_url {
                    let _ = page_seen.send(());
                    let release = page_release.lock().expect("release usable").take();
                    if let Some(release) = release {
                        let _ = release.await;
                    }
                }
                Ok::<Vec<u8>, String>(bytes)
            }
        }
    };
    let zombie_job = RecordingJob::default();
    let zombie_task = tokio::spawn(async move {
        download_chapter(
            zombie_chapter,
            3,
            zombie_fetch,
            &zombie_job,
            Retry::none(),
            page_slots(),
        )
        .await
    });
    zombie_page_seen_rx
        .recv()
        .await
        .expect("zombie reached its page fetch");
    // The zombie is suspended mid-fetch, holding only its own attempt
    // directory inside the shared chapter container snapshot.
    let zombie_attempts = attempt_dirs(&staging);
    assert_eq!(
        zombie_attempts.len(),
        1,
        "zombie has no attempt staging of its own: {zombie_attempts:?}"
    );
    let zombie_attempt = zombie_attempts[0].clone();

    let mut successor_chapter = request(root.path());
    successor_chapter.resume_staging = Some(staging.clone());
    let cover_url = successor_chapter.cover_url.clone().expect("cover URL");
    let (successor_cover_seen_tx, mut successor_cover_seen_rx) = mpsc::unbounded_channel::<()>();
    let (successor_cover_release_tx, successor_cover_release_rx) = oneshot::channel::<()>();
    let successor_cover_release_rx = Arc::new(Mutex::new(Some(successor_cover_release_rx)));
    let successor_fetch = {
        let cover_release = Arc::clone(&successor_cover_release_rx);
        let cover_url = cover_url.clone();
        let bytes = successor_png.clone();
        move |url: String, _headers: Vec<(String, String)>| {
            let cover_seen = successor_cover_seen_tx.clone();
            let cover_release = Arc::clone(&cover_release);
            let cover_url = cover_url.clone();
            let bytes = bytes.clone();
            async move {
                if url == cover_url {
                    let _ = cover_seen.send(());
                    let release = cover_release.lock().expect("release usable").take();
                    if let Some(release) = release {
                        let _ = release.await;
                    }
                    Ok::<Vec<u8>, String>(PNG.to_vec())
                } else {
                    Ok::<Vec<u8>, String>(bytes)
                }
            }
        }
    };
    let successor_job = RecordingJob::default();
    let successor_task = tokio::spawn(async move {
        download_chapter(
            successor_chapter,
            3,
            successor_fetch,
            &successor_job,
            Retry::none(),
            page_slots(),
        )
        .await
    });
    successor_cover_seen_rx
        .recv()
        .await
        .expect("successor reached its cover fetch");

    // Both attempts started from the same pre-claim snapshot candidate, but
    // the successor binds its own writable directory after its claim: the
    // zombie's attempt path is renamed away and the successor's page sits in
    // a different directory the zombie cannot write into.
    let attempts = attempt_dirs(&staging);
    assert_eq!(
        attempts.len(),
        1,
        "attempt directories after successor bind: {attempts:?}"
    );
    assert_ne!(
        attempts[0], zombie_attempt,
        "successor writes into the zombie's attempt directory"
    );
    assert!(
        !zombie_attempt.exists(),
        "zombie attempt path was not renamed away: {zombie_attempt:?}"
    );
    assert_eq!(
        fs::read(attempts[0].join("001.png")).expect("read successor staged page"),
        successor_png,
        "successor page is not isolated in its own attempt staging"
    );

    // Releasing the zombie now fails its page write instead of interleaving
    // zombie bytes into the successor's staging.
    zombie_page_release_tx
        .send(())
        .expect("release zombie page fetch");
    let zombie_failure = zombie_task
        .await
        .expect("zombie task")
        .expect_err("zombie page write must not reach the successor staging");
    assert_eq!(zombie_failure.failed_pages, [page_url]);

    successor_cover_release_tx
        .send(())
        .expect("release successor cover fetch");
    let successor_result = successor_task
        .await
        .expect("successor task")
        .expect("successor publishes from its own staging");

    assert_eq!(
        cbz_page_bytes(&successor_result.path, "001.png"),
        successor_png,
        "successor archive was corrupted by the zombie's page writes"
    );
    assert_eq!(
        archive_names(&series),
        ["Chapter 012.5.cbz"],
        "zombie interleaved a second archive: {:?}",
        archive_names(&series)
    );
}

#[tokio::test]
async fn two_takeovers_never_recycle_a_suspended_workers_attempt_path() {
    let root = tempfile::tempdir().expect("temporary directory");
    let series = series_dir(root.path());
    let staging = series.join(".staging");
    fs::create_dir_all(&staging).expect("create staging directory");
    seed_owner(&staging);

    let mut zombie_png = PNG.to_vec();
    zombie_png.extend_from_slice(b"zombie page bytes");
    let mut adopted_png = PNG.to_vec();
    adopted_png.extend_from_slice(b"adopted page bytes");
    let mut third_png = PNG.to_vec();
    third_png.extend_from_slice(b"third generation page bytes");

    // First generation: suspended mid-fetch, holding its own attempt path
    // by name while it waits.
    let mut first_chapter = request(root.path());
    first_chapter.resume_staging = Some(staging.clone());
    let page_url = first_chapter.page_urls[0].clone();
    let cover_url = first_chapter.cover_url.clone().expect("cover URL");

    let (first_page_seen_tx, mut first_page_seen_rx) = mpsc::unbounded_channel::<()>();
    let (first_page_release_tx, first_page_release_rx) = oneshot::channel::<()>();
    let first_page_release_rx = Arc::new(Mutex::new(Some(first_page_release_rx)));
    let first_fetch = {
        let page_release = Arc::clone(&first_page_release_rx);
        let page_url = page_url.clone();
        let bytes = zombie_png.clone();
        move |url: String, _headers: Vec<(String, String)>| {
            let page_seen = first_page_seen_tx.clone();
            let page_release = Arc::clone(&page_release);
            let page_url = page_url.clone();
            let bytes = bytes.clone();
            async move {
                if url == page_url {
                    let _ = page_seen.send(());
                    let release = page_release.lock().expect("release usable").take();
                    if let Some(release) = release {
                        let _ = release.await;
                    }
                }
                Ok::<Vec<u8>, String>(bytes)
            }
        }
    };
    let first_job = RecordingJob::default();
    let first_task = tokio::spawn(async move {
        download_chapter(
            first_chapter,
            3,
            first_fetch,
            &first_job,
            Retry::none(),
            page_slots(),
        )
        .await
    });
    first_page_seen_rx
        .recv()
        .await
        .expect("first generation reached its page fetch");
    let first_attempts = attempt_dirs(&staging);
    assert_eq!(
        first_attempts.len(),
        1,
        "first generation has no attempt staging of its own: {first_attempts:?}"
    );
    let first_attempt = first_attempts[0].clone();

    // Second generation: takes over, stages its page in a renamed attempt
    // directory, then fails at the cover step with staging kept.
    let mut second_chapter = request(root.path());
    second_chapter.resume_staging = Some(staging.clone());
    let second_fetch = {
        let cover_url = cover_url.clone();
        let bytes = adopted_png.clone();
        move |url: String, _headers: Vec<(String, String)>| {
            let cover_url = cover_url.clone();
            let bytes = bytes.clone();
            async move {
                if url == cover_url {
                    Err::<Vec<u8>, String>("cover unavailable".to_owned())
                } else {
                    Ok(bytes)
                }
            }
        }
    };
    let second_failure = download_chapter(
        second_chapter,
        3,
        second_fetch,
        &RecordingJob::default(),
        Retry::none(),
        page_slots(),
    )
    .await
    .expect_err("second generation fails at the cover step");
    assert!(
        second_failure.message.contains("no usable cover"),
        "unexpected second generation failure: {}",
        second_failure.message
    );
    let second_attempts = attempt_dirs(&staging);
    assert_eq!(
        second_attempts.len(),
        1,
        "attempt directories after the second generation: {second_attempts:?}"
    );
    let second_attempt = second_attempts[0].clone();
    assert_ne!(
        second_attempt, first_attempt,
        "second generation writes into the first generation's attempt directory"
    );
    assert!(
        !first_attempt.exists(),
        "first attempt path was not renamed away: {first_attempt:?}"
    );
    assert_eq!(
        fs::read(second_attempt.join("001.png")).expect("read second generation staged page"),
        adopted_png,
        "second generation page is not in its own attempt staging"
    );

    // Third generation: takes over from the kept staging and suspends at
    // its cover fetch, after adopting the second generation's page.
    let mut third_chapter = request(root.path());
    third_chapter.resume_staging = Some(staging.clone());
    let (third_cover_seen_tx, mut third_cover_seen_rx) = mpsc::unbounded_channel::<()>();
    let (third_cover_release_tx, third_cover_release_rx) = oneshot::channel::<()>();
    let third_cover_release_rx = Arc::new(Mutex::new(Some(third_cover_release_rx)));
    let third_fetch = {
        let cover_release = Arc::clone(&third_cover_release_rx);
        let cover_url = cover_url.clone();
        let bytes = third_png.clone();
        move |url: String, _headers: Vec<(String, String)>| {
            let cover_seen = third_cover_seen_tx.clone();
            let cover_release = Arc::clone(&cover_release);
            let cover_url = cover_url.clone();
            let bytes = bytes.clone();
            async move {
                if url == cover_url {
                    let _ = cover_seen.send(());
                    let release = cover_release.lock().expect("release usable").take();
                    if let Some(release) = release {
                        let _ = release.await;
                    }
                    Ok::<Vec<u8>, String>(PNG.to_vec())
                } else {
                    Ok::<Vec<u8>, String>(bytes)
                }
            }
        }
    };
    let third_task = tokio::spawn(async move {
        download_chapter(
            third_chapter,
            3,
            third_fetch,
            &RecordingJob::default(),
            Retry::none(),
            page_slots(),
        )
        .await
    });
    third_cover_seen_rx
        .recv()
        .await
        .expect("third generation reached its cover fetch");

    let third_attempts = attempt_dirs(&staging);
    assert_eq!(
        third_attempts.len(),
        1,
        "attempt directories after the third generation binds: {third_attempts:?}"
    );
    let third_attempt = third_attempts[0].clone();
    assert_ne!(
        third_attempt, first_attempt,
        "third generation reuses the first generation's attempt path"
    );
    assert_ne!(
        third_attempt, second_attempt,
        "third generation reuses the second generation's attempt path"
    );
    assert!(
        !first_attempt.exists(),
        "first attempt path was given back to the third generation: {first_attempt:?}"
    );
    assert_eq!(
        fs::read(third_attempt.join("001.png")).expect("read third generation staged page"),
        adopted_png,
        "third generation did not adopt the second generation's page"
    );

    // Resuming the first generation must fail its page write instead of
    // landing zombie bytes under the third generation's staging directory.
    first_page_release_tx
        .send(())
        .expect("release first generation page fetch");
    let first_failure = first_task
        .await
        .expect("first generation task")
        .expect_err("suspended first generation must not write into successor staging");
    assert_eq!(first_failure.failed_pages, [page_url]);
    assert_eq!(
        fs::read(third_attempt.join("001.png"))
            .expect("read third generation staged page after first generation resumes"),
        adopted_png,
        "suspended first generation overwrote the third generation's page"
    );

    third_cover_release_tx
        .send(())
        .expect("release third generation cover fetch");
    let third_result = third_task
        .await
        .expect("third generation task")
        .expect("third generation publishes from its own staging");
    assert_eq!(
        cbz_page_bytes(&third_result.path, "001.png"),
        adopted_png,
        "third generation archive contains the suspended first generation's page"
    );
    assert_eq!(
        archive_names(&series),
        ["Chapter 012.5.cbz"],
        "suspended first generation published a second archive: {:?}",
        archive_names(&series)
    );
    assert!(
        !first_attempt.exists(),
        "first attempt path exists under the third generation: {first_attempt:?}"
    );
}

#[tokio::test]
async fn a_retry_adopts_a_published_archive_with_a_maximum_length_file_name() {
    let root = tempfile::tempdir().expect("temporary directory");
    let series = series_dir(root.path());
    let fetch = |_url: String, _headers: Vec<(String, String)>| async {
        Ok::<Vec<u8>, String>(PNG.to_vec())
    };
    let mut first_chapter = request(root.path());
    first_chapter.chapter_number = 1.0;
    let first = download_chapter(
        first_chapter,
        243,
        fetch,
        &FailingFinishJob,
        Retry::none(),
        page_slots(),
    )
    .await
    .expect("finish failure after publication is a warning");
    assert!(first.warning.is_some());
    let destination_name = first
        .path
        .file_name()
        .expect("published archive name")
        .to_string_lossy()
        .into_owned();
    assert_eq!(
        destination_name.len(),
        255,
        "published archive name is not at the filesystem limit: {destination_name:?}"
    );
    assert!(first.path.is_file(), "first archive was not published");
    let staging = find_staging(&series);

    // Adoption copies to a sibling temp, so its name must fit the filename
    // limit even when the archive name is already at it.
    let mut retry_chapter = request(root.path());
    retry_chapter.chapter_number = 1.0;
    retry_chapter.resume_staging = Some(staging);
    let calls = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&calls);
    let retry_fetch = move |url: String, _headers: Vec<(String, String)>| {
        let recorded = Arc::clone(&recorded);
        async move {
            recorded.lock().expect("recording is usable").push(url);
            Ok::<Vec<u8>, String>(PNG.to_vec())
        }
    };
    let retry = download_chapter(
        retry_chapter,
        243,
        retry_fetch,
        &RecordingJob::default(),
        Retry::none(),
        page_slots(),
    )
    .await
    .expect("retry adopts the published archive");
    assert_eq!(retry.warning, None, "adopting finish gained a warning");
    assert_eq!(retry.path, first.path);
    assert!(
        calls.lock().expect("recording is usable").is_empty(),
        "retry refetched instead of adopting the published archive"
    );
    assert_eq!(
        cbz_page_bytes(&retry.path, "001.png"),
        PNG,
        "adopted archive does not hold the published page"
    );
    let leftovers: Vec<String> = fs::read_dir(&series)
        .expect("read series directory")
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.contains(".adopting-"))
        .collect();
    assert!(
        leftovers.is_empty(),
        "adoption left temporary files behind: {leftovers:?}"
    );
}

#[tokio::test]
async fn a_discarded_attempt_does_not_recycle_a_suspended_workers_attempt_path() {
    let root = tempfile::tempdir().expect("temporary directory");
    let series = series_dir(root.path());
    let staging = series.join(".staging");
    fs::create_dir_all(&staging).expect("create staging directory");
    seed_owner(&staging);

    let mut zombie_png = PNG.to_vec();
    zombie_png.extend_from_slice(b"zombie page bytes");
    let mut second_png = PNG.to_vec();
    second_png.extend_from_slice(b"second generation page bytes");
    let mut third_png = PNG.to_vec();
    third_png.extend_from_slice(b"third generation page bytes");

    // First generation suspends mid-fetch, holding its attempt path by name.
    let mut first_chapter = request(root.path());
    first_chapter.resume_staging = Some(staging.clone());
    let page_url = first_chapter.page_urls[0].clone();
    let cover_url = first_chapter.cover_url.clone().expect("cover URL");
    let (first_page_seen_tx, mut first_page_seen_rx) = mpsc::unbounded_channel::<()>();
    let (first_page_release_tx, first_page_release_rx) = oneshot::channel::<()>();
    let first_page_release_rx = Arc::new(Mutex::new(Some(first_page_release_rx)));
    let first_fetch = {
        let page_release = Arc::clone(&first_page_release_rx);
        let page_url = page_url.clone();
        let bytes = zombie_png.clone();
        move |url: String, _headers: Vec<(String, String)>| {
            let page_seen = first_page_seen_tx.clone();
            let page_release = Arc::clone(&page_release);
            let page_url = page_url.clone();
            let bytes = bytes.clone();
            async move {
                if url == page_url {
                    let _ = page_seen.send(());
                    let release = page_release.lock().expect("release usable").take();
                    if let Some(release) = release {
                        let _ = release.await;
                    }
                }
                Ok::<Vec<u8>, String>(bytes)
            }
        }
    };
    let first_task = tokio::spawn(async move {
        download_chapter(
            first_chapter,
            3,
            first_fetch,
            &RecordingJob::default(),
            Retry::none(),
            page_slots(),
        )
        .await
    });
    first_page_seen_rx
        .recv()
        .await
        .expect("first generation reached its page fetch");
    let first_attempt = the_attempt_dir(&staging);

    // Second generation publishes, then finish fails, leaving staging for retry.
    let mut second_chapter = request(root.path());
    second_chapter.resume_staging = Some(staging.clone());
    let second_fetch = {
        let cover_url = cover_url.clone();
        let bytes = second_png.clone();
        move |url: String, _headers: Vec<(String, String)>| {
            let cover_url = cover_url.clone();
            let bytes = bytes.clone();
            async move {
                if url == cover_url {
                    Ok::<Vec<u8>, String>(PNG.to_vec())
                } else {
                    Ok(bytes)
                }
            }
        }
    };
    let second = download_chapter(
        second_chapter,
        3,
        second_fetch,
        &FailingFinishJob,
        Retry::none(),
        page_slots(),
    )
    .await
    .expect("second generation publishes before its finish fails");
    assert!(
        second.warning.is_some(),
        "second finish failure is a warning"
    );
    let second_attempt = the_attempt_dir(&staging);
    assert_ne!(
        second_attempt, first_attempt,
        "second generation writes into the first generation's attempt directory"
    );
    assert!(
        second_attempt.join(".published").is_file(),
        "second generation left no published marker in its attempt"
    );

    // Third generation discards the second attempt wholesale; its freed name
    // must not be the suspended first path, or that write lands in third staging.
    let mut third_chapter = request(root.path());
    third_chapter.page_urls = vec!["https://series.test/other.bin".to_owned()];
    third_chapter.resume_staging = Some(staging.clone());
    let (third_cover_seen_tx, mut third_cover_seen_rx) = mpsc::unbounded_channel::<()>();
    let (third_cover_release_tx, third_cover_release_rx) = oneshot::channel::<()>();
    let third_cover_release_rx = Arc::new(Mutex::new(Some(third_cover_release_rx)));
    let third_fetch = {
        let cover_release = Arc::clone(&third_cover_release_rx);
        let cover_url = cover_url.clone();
        let bytes = third_png.clone();
        move |url: String, _headers: Vec<(String, String)>| {
            let cover_seen = third_cover_seen_tx.clone();
            let cover_release = Arc::clone(&cover_release);
            let cover_url = cover_url.clone();
            let bytes = bytes.clone();
            async move {
                if url == cover_url {
                    let _ = cover_seen.send(());
                    let release = cover_release.lock().expect("release usable").take();
                    if let Some(release) = release {
                        let _ = release.await;
                    }
                    Ok::<Vec<u8>, String>(PNG.to_vec())
                } else {
                    Ok::<Vec<u8>, String>(bytes)
                }
            }
        }
    };
    let third_task = tokio::spawn(async move {
        download_chapter(
            third_chapter,
            3,
            third_fetch,
            &RecordingJob::default(),
            Retry::none(),
            page_slots(),
        )
        .await
    });
    third_cover_seen_rx
        .recv()
        .await
        .expect("third generation reached its cover fetch");

    let third_attempt = the_attempt_dir(&staging);
    assert_ne!(
        third_attempt, first_attempt,
        "third generation reuses the first generation's attempt path freed by discarding the second attempt"
    );
    assert_eq!(
        fs::read(third_attempt.join("001.png")).expect("read third generation staged page"),
        third_png,
        "third generation page is not in its own attempt staging"
    );

    // Resumed first generation must fail instead of writing into third staging.
    first_page_release_tx
        .send(())
        .expect("release first generation page fetch");
    let first_failure = first_task
        .await
        .expect("first generation task")
        .expect_err("suspended first generation must not write into successor staging");
    assert_eq!(first_failure.failed_pages, [page_url]);
    assert_eq!(
        fs::read(third_attempt.join("001.png"))
            .expect("read third generation staged page after first generation resumes"),
        third_png,
        "suspended first generation overwrote the third generation's page"
    );

    third_cover_release_tx
        .send(())
        .expect("release third generation cover fetch");
    let third = third_task
        .await
        .expect("third generation task")
        .expect("third generation publishes from its own staging");
    assert_eq!(
        cbz_page_bytes(&third.path, "001.png"),
        third_png,
        "third generation archive contains the suspended first generation's page"
    );
    assert!(
        !first_attempt.exists(),
        "first attempt path exists under the third generation: {first_attempt:?}"
    );
}

#[tokio::test]
async fn a_resume_skips_staged_pages_and_publishes_without_refetching() {
    let root = tempfile::tempdir().expect("temporary directory");
    let mut chapter = request(root.path());
    let series = series_dir(root.path());
    let staging = series.join(".staging");
    fs::create_dir_all(&staging).expect("create staging directory");
    fs::write(staging.join("001.png"), PNG).expect("write staged page");
    seed_owner(&staging);
    seed_manifest(&staging, &chapter.page_urls);
    fs::write(staging.join("ComicInfo.xml"), b"stale metadata").expect("write stale metadata");
    chapter.resume_staging = Some(staging.clone());
    let calls = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&calls);
    let fetch = move |url: String, _headers: Vec<(String, String)>| {
        let recorded = Arc::clone(&recorded);
        async move {
            recorded
                .lock()
                .expect("recording is usable")
                .push(url.clone());
            Ok::<Vec<u8>, String>(PNG.to_vec())
        }
    };

    let result = download_chapter(
        chapter,
        3,
        fetch,
        &RecordingJob::default(),
        Retry::none(),
        page_slots(),
    )
    .await
    .expect("resume publishes the chapter");

    assert_eq!(result.pages, 1);
    assert_eq!(
        calls.lock().expect("recording is usable").as_slice(),
        ["https://series.test/cover.jpg"]
    );
    assert!(result.path.is_file());
    assert!(!staging.exists());
}

#[cfg(unix)]
#[tokio::test]
async fn a_failed_cover_rebuild_does_not_change_the_published_cover() {
    use std::os::unix::fs::PermissionsExt;

    let root = tempfile::tempdir().expect("temporary directory");
    let mut chapter = request(root.path());
    let series = series_dir(root.path());
    let staging = series.join(".staging");
    fs::create_dir_all(&staging).expect("create staging directory");
    fs::write(staging.join("001.png"), PNG).expect("write staged page");
    seed_owner(&staging);
    seed_manifest(&staging, &chapter.page_urls);
    let mut published_cover_bytes = PNG.to_vec();
    published_cover_bytes.extend_from_slice(b"published cover");
    let mut rebuilt_cover_bytes = PNG.to_vec();
    rebuilt_cover_bytes.extend_from_slice(b"rebuilt cover");
    let published_cover = series.join("cover.png");
    fs::write(&published_cover, &published_cover_bytes).expect("write published cover");
    // Publishing hard-links the staged cover to the published file, so a
    // rebuild from retained staging shares one inode with that file.
    fs::hard_link(&published_cover, staging.join("cover.png")).expect("link staged cover");
    chapter.resume_staging = Some(staging.clone());
    let cover_url = chapter.cover_url.clone().expect("cover URL");

    let rebuilt = rebuilt_cover_bytes.clone();
    let cover_url_for_fetch = cover_url.clone();
    let fetch = move |url: String, _headers: Vec<(String, String)>| {
        let rebuilt = rebuilt.clone();
        let cover_url = cover_url_for_fetch.clone();
        async move {
            if url == cover_url {
                Ok(rebuilt)
            } else {
                Ok::<Vec<u8>, String>(PNG.to_vec())
            }
        }
    };
    // Claiming a name for the rebuilt cover needs write access to the series
    // directory; staging itself stays writable, so the rebuild fails only
    // after the staged cover has been written.
    fs::set_permissions(&series, fs::Permissions::from_mode(0o555))
        .expect("make the series directory read-only");
    // Prove the fixture can induce the failure before relying on it. A
    // privileged process (euid 0 / CAP_DAC_OVERRIDE) bypasses mode bits, so
    // an accepted probe means this runner cannot induce a read-only series
    // directory and there is nothing to test; restore and skip rather
    // than fail.
    if fs::write(series.join(".probe-induction"), b"probe").is_ok() {
        let _ = fs::remove_file(series.join(".probe-induction"));
        let _ = fs::set_permissions(&series, fs::Permissions::from_mode(0o755));
        return;
    }
    let result = download_chapter(
        chapter.clone(),
        3,
        fetch,
        &RecordingJob::default(),
        Retry::none(),
        page_slots(),
    )
    .await;
    let _ = fs::set_permissions(&series, fs::Permissions::from_mode(0o755));
    let failure = result.expect_err("a read-only series directory fails the rebuilt cover publish");
    assert_eq!(
        failure.staging.as_deref(),
        Some(staging.as_path()),
        "staging was not retained: {failure:?}"
    );
    assert_eq!(
        fs::read(&published_cover).expect("read published cover"),
        published_cover_bytes,
        "published bytes changed"
    );

    let rebuilt = rebuilt_cover_bytes.clone();
    let cover_url_for_fetch = cover_url.clone();
    let fetch = move |url: String, _headers: Vec<(String, String)>| {
        let rebuilt = rebuilt.clone();
        let cover_url = cover_url_for_fetch.clone();
        async move {
            if url == cover_url {
                Ok(rebuilt)
            } else {
                Ok::<Vec<u8>, String>(PNG.to_vec())
            }
        }
    };
    let result = download_chapter(
        chapter,
        3,
        fetch,
        &RecordingJob::default(),
        Retry::none(),
        page_slots(),
    )
    .await
    .expect("the rebuilt cover publishes once the series directory is writable");

    assert_ne!(result.cover, published_cover);
    assert_eq!(
        fs::read(&result.cover).expect("read rebuilt cover"),
        rebuilt_cover_bytes,
        "rebuilt cover was not published correctly"
    );
    assert_eq!(
        fs::read(&published_cover).expect("read published cover"),
        published_cover_bytes,
        "published bytes changed"
    );
    assert!(!staging.exists(), "staging survived the successful rebuild");
}

#[tokio::test]
async fn a_manifest_write_failure_fails_before_downloading_more_pages() {
    let root = tempfile::tempdir().expect("temporary directory");
    let mut chapter = request(root.path());
    chapter.page_urls = vec![
        "https://series.test/one.bin".to_owned(),
        "https://series.test/two.bin".to_owned(),
    ];
    chapter.cover_url = None;
    let series = series_dir(root.path());
    let staging = series.join(".staging");
    fs::create_dir_all(&staging).expect("create staging directory");
    fs::write(staging.join("001.png"), PNG).expect("write staged page");
    seed_owner(&staging);
    fs::create_dir(staging.join(".pages")).expect("block the manifest path");
    chapter.resume_staging = Some(staging.clone());
    let calls = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&calls);
    let fetch = move |url: String, _headers: Vec<(String, String)>| {
        let recorded = Arc::clone(&recorded);
        async move {
            recorded.lock().expect("recording is usable").push(url);
            Ok::<Vec<u8>, String>(PNG.to_vec())
        }
    };

    let failure = download_chapter(
        chapter,
        3,
        fetch,
        &RecordingJob::default(),
        Retry::none(),
        page_slots(),
    )
    .await
    .expect_err("a manifest write failure fails the chapter");

    assert!(
        calls.lock().expect("recording is usable").is_empty(),
        "pages were downloaded after the manifest write failed"
    );
    assert!(failure.staging.is_some_and(|path| path.is_dir()));
    assert!(!series.join("Chapter 012.5.cbz").exists());
}

#[cfg(unix)]
#[tokio::test]
async fn resume_fails_when_a_stale_page_cannot_be_removed_and_keeps_the_old_manifest() {
    use std::os::unix::fs::PermissionsExt;

    let root = tempfile::tempdir().expect("temporary directory");
    let mut chapter = request(root.path());
    chapter.page_urls = vec!["https://series.test/new.bin".to_owned()];
    let series = series_dir(root.path());
    let staging = series.join(".staging");
    fs::create_dir_all(&staging).expect("create staging directory");
    seed_owner(&staging);
    let old_manifest = "https://series.test/old.bin\n";
    // Seed inside a predecessor attempt directory: binding renames the
    // whole predecessor into the fresh attempt, so the failure lands in
    // the stale-page discard during staging, not in an adoption rename
    // of the stale entry itself.
    let predecessor = staging.join(".staging-attempt");
    fs::create_dir(&predecessor).expect("create predecessor attempt directory");
    fs::write(predecessor.join(".pages"), old_manifest).expect("write stale manifest");
    // The stale page is a read-only directory holding a file: removing it
    // fails, while the attempt directory itself stays writable, so only the
    // discard step (never the manifest write) is forced to fail.
    let stale_page = predecessor.join("001.png");
    fs::create_dir(&stale_page).expect("create stale page directory");
    fs::write(stale_page.join("inner"), b"stale").expect("write stale page contents");
    fs::set_permissions(&stale_page, fs::Permissions::from_mode(0o555))
        .expect("make the stale page unremovable");
    // Prove the fixture can induce the failure before relying on it. A
    // privileged process (euid 0 / CAP_DAC_OVERRIDE) bypasses mode bits, so
    // an accepted probe means this runner cannot make the stale page
    // unremovable and there is nothing to test; restore and skip rather
    // than fail.
    if fs::write(stale_page.join(".probe-induction"), b"probe").is_ok() {
        let _ = fs::remove_file(stale_page.join(".probe-induction"));
        let _ = fs::set_permissions(&stale_page, fs::Permissions::from_mode(0o755));
        return;
    }
    chapter.resume_staging = Some(staging.clone());
    let calls = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&calls);
    let fetch = move |url: String, _headers: Vec<(String, String)>| {
        let recorded = Arc::clone(&recorded);
        async move {
            recorded.lock().expect("recording is usable").push(url);
            Ok::<Vec<u8>, String>(PNG.to_vec())
        }
    };

    let result = download_chapter(
        chapter,
        3,
        fetch,
        &RecordingJob::default(),
        Retry::none(),
        page_slots(),
    )
    .await;

    // Binding renamed the predecessor into the fresh attempt, so the
    // stale page now sits under the attempt directory; restore its
    // permissions there (and at the seeded path if it never moved)
    // before asserting, so a failure cannot strand a read-only tree.
    let attempt = the_attempt_dir(&staging);
    let _ = fs::set_permissions(attempt.join("001.png"), fs::Permissions::from_mode(0o755));
    let _ = fs::set_permissions(&stale_page, fs::Permissions::from_mode(0o755));
    let failure = result.expect_err("resume fails when a stale page cannot be removed");
    assert!(
        failure.message.contains("cannot remove stale staged entry")
            && failure.message.contains("001.png"),
        "failure did not come from stale-page removal: {}",
        failure.message
    );
    assert!(
        calls.lock().expect("recording is usable").is_empty(),
        "pages were downloaded over a surviving stale page"
    );
    assert_eq!(
        fs::read_to_string(attempt.join(".pages")).expect("read manifest after failed resume"),
        old_manifest,
        "new URLs were recorded over a surviving stale page"
    );
    assert!(
        attempt.join("001.png").exists(),
        "stale page vanished despite the failure"
    );
    assert!(!series.join("Chapter 012.5.cbz").exists());
}

#[tokio::test]
async fn resume_without_a_manifest_discards_stale_pages_instead_of_trusting_them() {
    let root = tempfile::tempdir().expect("temporary directory");
    let mut chapter = request(root.path());
    let page_url = chapter.page_urls[0].clone();
    let series = series_dir(root.path());
    let staging = series.join(".staging");
    fs::create_dir_all(&staging).expect("create staging directory");
    seed_owner(&staging);
    // A valid-looking page with no manifest naming it: it must not be
    // trusted by ordinal, because nothing proves it belongs to this list.
    let stale_jpeg: &[u8] = b"\xff\xd8\xffstale page bytes";
    fs::write(staging.join("001.jpg"), stale_jpeg).expect("write stale page");
    chapter.resume_staging = Some(staging.clone());
    let (calls, fetch) = recording_png_fetch();

    let result = download_chapter(
        chapter,
        3,
        fetch,
        &RecordingJob::default(),
        Retry::none(),
        page_slots(),
    )
    .await
    .expect("resume discards the untrusted page and refetches");

    assert_eq!(result.pages, 1);
    assert!(
        calls
            .lock()
            .expect("recording is usable")
            .contains(&page_url),
        "page without a manifest was trusted instead of refetched"
    );
    let file = fs::File::open(&result.path).expect("open CBZ");
    let mut archive = ZipArchive::new(file).expect("read CBZ");
    assert!(
        archive.by_name("001.jpg").is_err(),
        "stale page reached the archive"
    );
    let mut page = archive.by_name("001.png").expect("first page");
    let mut bytes = Vec::new();
    page.read_to_end(&mut bytes).expect("read first page");
    assert_eq!(bytes, PNG);
}

#[tokio::test]
async fn a_resume_with_changed_urls_never_mixes_stale_pages_into_the_archive() {
    // Attempt A staged two pages. Attempt B needs three different pages.
    // Whether A's manifest is missing, truncated, unreadable, or simply
    // names A's list, nothing proves the staged pages belong to B, so the
    // archive must hold only pages fetched for B, never A pages by ordinal.
    let page_urls_b = vec![
        "https://series.test/b-one.bin".to_owned(),
        "https://series.test/b-two.bin".to_owned(),
        "https://series.test/b-three.bin".to_owned(),
    ];
    let mut stale_one = PNG.to_vec();
    stale_one.extend_from_slice(b"attempt-a-page-one");
    let mut stale_two = PNG.to_vec();
    stale_two.extend_from_slice(b"attempt-a-page-two");
    let manifest_a = "https://series.test/a-one.bin\nhttps://series.test/a-two.bin\n";
    let variants: [(&str, Option<Vec<u8>>); 4] = [
        ("missing manifest", None),
        (
            "truncated manifest",
            Some(b"https://series.test/a-one.bin\n".to_vec()),
        ),
        ("unreadable manifest", Some(b"\xff\xfe truncated".to_vec())),
        ("changed manifest", Some(manifest_a.as_bytes().to_vec())),
    ];
    for (label, manifest) in variants {
        let root = tempfile::tempdir().expect("temporary directory");
        let mut chapter = request(root.path());
        chapter.page_urls.clone_from(&page_urls_b);
        let series = series_dir(root.path());
        let staging = series.join(".staging");
        fs::create_dir_all(&staging).expect("create staging directory");
        seed_owner(&staging);
        if let Some(manifest) = manifest {
            fs::write(staging.join(".pages"), manifest).expect("seed staging manifest");
        }
        fs::write(staging.join("001.png"), &stale_one).expect("write first stale page");
        fs::write(staging.join("002.png"), &stale_two).expect("write second stale page");
        chapter.resume_staging = Some(staging.clone());
        let calls = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&calls);
        let fetch = move |url: String, _headers: Vec<(String, String)>| {
            let recorded = Arc::clone(&recorded);
            async move {
                recorded
                    .lock()
                    .expect("recording is usable")
                    .push(url.clone());
                let mut bytes = PNG.to_vec();
                bytes.extend_from_slice(url.as_bytes());
                Ok::<Vec<u8>, String>(bytes)
            }
        };

        let result = download_chapter(
            chapter,
            3,
            fetch,
            &RecordingJob::default(),
            Retry::none(),
            page_slots(),
        )
        .await
        .unwrap_or_else(|failure| {
            panic!("{label}: resume rebuilds every page: {}", failure.message)
        });

        assert_eq!(result.pages, 3, "{label}: wrong page count");
        let mut page_calls: Vec<String> = calls
            .lock()
            .expect("recording is usable")
            .iter()
            .filter(|url| page_urls_b.contains(url))
            .cloned()
            .collect();
        page_calls.sort();
        let mut expected_calls = page_urls_b.clone();
        expected_calls.sort();
        assert_eq!(
            page_calls, expected_calls,
            "{label}: not every B page fetched"
        );
        let file = fs::File::open(&result.path).expect("open CBZ");
        let mut archive = ZipArchive::new(file).expect("read CBZ");
        let mut entries: Vec<(String, Vec<u8>)> = Vec::new();
        for index in 0..archive.len() {
            let mut entry = archive.by_index(index).expect("read archive entry");
            let name = entry.name().expect("archive entry name").into_owned();
            if name == "ComicInfo.xml" {
                continue;
            }
            let mut bytes = Vec::new();
            entry.read_to_end(&mut bytes).expect("read archive page");
            entries.push((name, bytes));
        }
        entries.sort();
        let names: Vec<&str> = entries.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(
            names,
            ["001.png", "002.png", "003.png"],
            "{label}: archive holds the wrong pages"
        );
        for ((name, bytes), url) in entries.iter().zip(&page_urls_b) {
            let mut expected = PNG.to_vec();
            expected.extend_from_slice(url.as_bytes());
            assert_eq!(
                bytes, &expected,
                "{label}: {name} is not the fetched page for {url}"
            );
        }
        assert!(!staging.exists(), "{label}: staging survived the rebuild");
    }
}

#[tokio::test]
async fn a_short_page_list_is_rejected_before_publication() {
    let root = tempfile::tempdir().expect("temporary directory");
    let mut chapter = request(root.path());
    let good = "https://series.test/good.bin".to_owned();
    let bad = "https://series.test/bad.bin".to_owned();
    chapter.page_urls = vec![good, bad.clone()];
    chapter.cover_url = None;
    chapter.cover_fallback_url = Some("https://series.test/good.bin".to_owned());
    let failing_url = bad.clone();
    let fetch = move |url: String, _headers: Vec<(String, String)>| {
        let failing_url = failing_url.clone();
        async move {
            if url == failing_url {
                Err("missing".to_owned())
            } else {
                Ok::<Vec<u8>, String>(PNG.to_vec())
            }
        }
    };
    let job = RecordingJob::default();

    let failure = download_chapter(chapter, 3, fetch, &job, Retry::none(), page_slots())
        .await
        .expect_err("the page count gate fails the chapter");

    assert_eq!(
        failure.message,
        format!("chapter page count incomplete: expected 2, staged 1; failed pages: {bad}")
    );
    assert_eq!(failure.failed_pages, [bad]);
    assert!(!series_dir(root.path()).join("Chapter 012.5.cbz").exists());
}

#[tokio::test]
async fn a_truncated_partial_page_is_refetched_before_publication() {
    let root = tempfile::tempdir().expect("temporary directory");
    let mut chapter = request(root.path());
    let first = "https://series.test/first.bin".to_owned();
    let second = "https://series.test/second.bin".to_owned();
    chapter.page_urls = vec![first.clone(), second.clone()];
    chapter.cover_url = None;
    chapter.cover_fallback_url = Some(second.clone());
    let series = series_dir(root.path());
    let staging = series.join(".staging");
    fs::create_dir_all(&staging).expect("create staging directory");
    fs::write(staging.join("001.part"), &PNG[..8]).expect("write truncated partial page");
    fs::write(staging.join("002.png"), PNG).expect("write complete page");
    seed_owner(&staging);
    seed_manifest(&staging, &chapter.page_urls);
    chapter.resume_staging = Some(staging.clone());

    let calls = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&calls);
    let fetch = move |url: String, _headers: Vec<(String, String)>| {
        let recorded = Arc::clone(&recorded);
        async move {
            recorded.lock().expect("recording is usable").push(url);
            Ok::<Vec<u8>, String>(PNG.to_vec())
        }
    };
    let result = download_chapter(
        chapter,
        3,
        fetch,
        &RecordingJob::default(),
        Retry::none(),
        page_slots(),
    )
    .await
    .expect("download publishes after refetching the partial page");

    assert_eq!(result.pages, 2);
    assert_eq!(
        calls.lock().expect("recording is usable").as_slice(),
        [first]
    );
    let file = fs::File::open(&result.path).expect("open CBZ");
    let mut archive = ZipArchive::new(file).expect("read CBZ");
    {
        let mut page = archive.by_name("001.png").expect("first page");
        let mut bytes = Vec::new();
        page.read_to_end(&mut bytes).expect("read first page");
        assert_eq!(bytes, PNG);
    }
    {
        let mut page = archive.by_name("002.png").expect("second page");
        let mut bytes = Vec::new();
        page.read_to_end(&mut bytes).expect("read second page");
        assert_eq!(bytes, PNG);
    }
}

struct FailingFailJob;

impl JobHandle for FailingFailJob {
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
    ) -> impl std::future::Future<Output = Result<(), FinishError>> + Send {
        std::future::ready(Ok(()))
    }

    fn verify_claim(
        &self,
        _staging: &Path,
    ) -> impl std::future::Future<Output = Result<(), FinishError>> + Send {
        std::future::ready(Ok(()))
    }

    fn fail(
        &self,
        _staging: Option<&Path>,
        _total: usize,
        _downloaded: usize,
        _error: &str,
    ) -> impl std::future::Future<Output = Result<(), String>> + Send {
        std::future::ready(Err("database is locked".to_owned()))
    }
}

async fn kept_staging_after_a_page_failure(root: &Path) -> (ChapterRequest, PathBuf) {
    let mut chapter = request(root);
    let first = "https://series.test/first.bin".to_owned();
    let second = "https://series.test/second.bin".to_owned();
    chapter.page_urls = vec![first, second.clone()];
    let failing = second;
    let fetch = move |url: String, _headers: Vec<(String, String)>| {
        let failing = failing.clone();
        async move {
            if url == failing {
                Err("page unavailable".to_owned())
            } else {
                Ok::<Vec<u8>, String>(PNG.to_vec())
            }
        }
    };
    let failure = download_chapter(
        chapter.clone(),
        3,
        fetch,
        &RecordingJob::default(),
        Retry::none(),
        page_slots(),
    )
    .await
    .expect_err("second page failure keeps staging");
    let staging = failure.staging.expect("staging is kept");
    (chapter, the_attempt_dir(&staging))
}

#[expect(
    clippy::type_complexity,
    reason = "test helper returns the recording and the fetcher it feeds"
)]
fn recording_png_fetch() -> (
    Arc<Mutex<Vec<String>>>,
    impl Fn(String, Vec<(String, String)>) -> std::future::Ready<Result<Vec<u8>, String>>,
) {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&calls);
    let fetch = move |url: String, _headers: Vec<(String, String)>| {
        recorded.lock().expect("recording is usable").push(url);
        std::future::ready(Ok::<Vec<u8>, String>(PNG.to_vec()))
    };
    (calls, fetch)
}

#[tokio::test]
async fn a_zero_byte_page_body_fails_the_chapter() {
    let root = tempfile::tempdir().expect("temporary directory");
    let chapter = request(root.path());
    let fetch =
        |_url: String, _headers: Vec<(String, String)>| async { Ok::<Vec<u8>, String>(Vec::new()) };

    let failure = download_chapter(
        chapter,
        3,
        fetch,
        &RecordingJob::default(),
        Retry::none(),
        page_slots(),
    )
    .await
    .expect_err("an empty page body fails");

    assert!(
        !series_dir(root.path()).join("Chapter 012.5.cbz").exists(),
        "empty page published: {failure:?}"
    );
    assert_eq!(failure.failed_pages, ["https://series.test/one.bin"]);
}

#[tokio::test]
async fn an_unrecognized_page_body_fails_the_chapter() {
    let root = tempfile::tempdir().expect("temporary directory");
    let chapter = request(root.path());
    let fetch = |_url: String, _headers: Vec<(String, String)>| async {
        Ok::<Vec<u8>, String>(b"this is not an image at all".to_vec())
    };

    let failure = download_chapter(
        chapter,
        3,
        fetch,
        &RecordingJob::default(),
        Retry::none(),
        page_slots(),
    )
    .await
    .expect_err("an unrecognized page body fails");

    assert!(
        !series_dir(root.path()).join("Chapter 012.5.cbz").exists(),
        "unrecognized page published: {failure:?}"
    );
}

#[tokio::test]
async fn a_zero_byte_cover_with_no_usable_fallback_fails_the_chapter() {
    let root = tempfile::tempdir().expect("temporary directory");
    let mut chapter = request(root.path());
    chapter.cover_fallback_url = Some("https://series.test/fallback.jpg".to_owned());
    let fetch = |url: String, _headers: Vec<(String, String)>| async move {
        if url.contains("one.bin") {
            Ok::<Vec<u8>, String>(PNG.to_vec())
        } else {
            Ok::<Vec<u8>, String>(Vec::new())
        }
    };

    let failure = download_chapter(
        chapter,
        3,
        fetch,
        &RecordingJob::default(),
        Retry::none(),
        page_slots(),
    )
    .await
    .expect_err("an empty cover fails");

    assert!(
        !series_dir(root.path()).join("Chapter 012.5.cbz").exists(),
        "empty cover published: {failure:?}"
    );
}

#[tokio::test]
async fn download_chapter_rejects_an_empty_page_list() {
    let root = tempfile::tempdir().expect("temporary directory");
    let mut chapter = request(root.path());
    chapter.page_urls = Vec::new();
    let fetch = |_url: String, _headers: Vec<(String, String)>| async {
        Ok::<Vec<u8>, String>(PNG.to_vec())
    };

    let failure = download_chapter(
        chapter,
        3,
        fetch,
        &RecordingJob::default(),
        Retry::none(),
        page_slots(),
    )
    .await
    .expect_err("a zero page chapter fails");

    assert!(failure.message.contains("no pages"), "{}", failure.message);
    assert!(!series_dir(root.path()).join("Chapter 012.5.cbz").exists());
}

#[tokio::test]
async fn a_write_failure_retries_the_whole_page_attempt() {
    let root = tempfile::tempdir().expect("temporary directory");
    let (mut chapter, staging) = kept_staging_after_a_page_failure(root.path()).await;
    // Force the write stage to fail once: block the missing page's partial
    // file with a directory inside its first fetch, and clear the block
    // for the retry. Creating a file over a directory fails whatever the
    // process privileges, where read-only permissions would not.
    chapter.resume_staging = Some(staging.clone());
    let second_url = chapter.page_urls[1].clone();
    let page_calls = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&page_calls);
    // The resumed attempt binds a fresh attempt directory inside the chapter
    // container after its claim, so block the partial path in every attempt
    // directory there.
    let container = staging
        .parent()
        .expect("attempt staging has a chapter container")
        .to_path_buf();
    let failing_url = second_url.clone();
    let fetch = move |url: String, _headers: Vec<(String, String)>| {
        let seen = Arc::clone(&seen);
        let container = container.clone();
        let failing_url = failing_url.clone();
        async move {
            if url == failing_url {
                let attempt = seen.fetch_add(1, Ordering::SeqCst);
                for dir in attempt_dirs(&container) {
                    let partial = dir.join("002.part");
                    if attempt == 0 {
                        let _ = fs::create_dir(&partial);
                    } else {
                        let _ = fs::remove_dir(&partial);
                    }
                }
            }
            Ok::<Vec<u8>, String>(PNG.to_vec())
        }
    };

    let result = download_chapter(
        chapter,
        3,
        fetch,
        &RecordingJob::default(),
        Retry::new([Duration::from_millis(1)]),
        page_slots(),
    )
    .await
    .expect("the write retry publishes");

    assert_eq!(result.pages, 2);
    assert_eq!(page_calls.load(Ordering::SeqCst), 2, "page was not retried");
}

// Mode bits exist only on Unix; the fallback logic itself is
// platform-independent.
#[cfg(unix)]
#[tokio::test]
async fn takeover_falls_back_when_the_inherited_staging_is_not_writable() {
    use std::os::unix::fs::PermissionsExt;

    let root = tempfile::tempdir().expect("temporary directory");
    let (mut chapter, staging) = kept_staging_after_a_page_failure(root.path()).await;
    let container = staging
        .parent()
        .expect("attempt staging has a chapter container")
        .to_path_buf();
    // The inherited container becomes read-only, as when the output moved
    // to a read-only filesystem between attempts.
    fs::set_permissions(&container, fs::Permissions::from_mode(0o555))
        .expect("make the inherited staging read-only");
    // Prove the fixture can induce the failure before relying on it. A
    // privileged process (euid 0 / CAP_DAC_OVERRIDE) bypasses mode bits, so
    // an accepted probe means this runner cannot induce read-only staging
    // and there is nothing to test; restore and skip rather than fail.
    if fs::create_dir(container.join(".probe-induction")).is_ok() {
        let _ = fs::remove_dir(container.join(".probe-induction"));
        let _ = fs::set_permissions(&container, fs::Permissions::from_mode(0o755));
        return;
    }
    let fresh_root = tempfile::tempdir().expect("temporary directory");
    chapter.output = fresh_root.path().to_path_buf();
    chapter.resume_staging = Some(staging);
    let (calls, fetch) = recording_png_fetch();
    let job = RecordingJob::default();

    let result = download_chapter(chapter, 3, fetch, &job, Retry::none(), page_slots()).await;
    let _ = fs::set_permissions(&container, fs::Permissions::from_mode(0o755));
    let result = result.expect("takeover publishes from fresh staging");

    assert_eq!(result.pages, 2);
    assert_eq!(
        result.path,
        series_dir(fresh_root.path()).join("Chapter 012.5.cbz")
    );
    assert!(result.path.is_file());
    let calls = calls.lock().expect("recording is usable");
    assert!(
        calls.contains(&"https://series.test/first.bin".to_owned()),
        "first page was not refetched into fresh staging: {calls:?}"
    );
    let states = job.states.lock().expect("recording is usable");
    let fresh_staging = series_dir(fresh_root.path()).join(".staging");
    assert!(
        states
            .iter()
            .any(|state| state == &format!("downloading:{}", fresh_staging.display())),
        "the claim was not recorded against fresh staging: {states:?}"
    );
}

#[tokio::test]
async fn resume_refetches_an_empty_staged_page() {
    let root = tempfile::tempdir().expect("temporary directory");
    let (mut chapter, staging) = kept_staging_after_a_page_failure(root.path()).await;
    fs::write(staging.join("001.png"), b"").expect("empty the staged page");
    let first_url = chapter.page_urls[0].clone();
    chapter.resume_staging = Some(staging);
    let (calls, fetch) = recording_png_fetch();

    let result = download_chapter(
        chapter,
        3,
        fetch,
        &RecordingJob::default(),
        Retry::none(),
        page_slots(),
    )
    .await
    .expect("resume republishes with a refetched page");

    assert_eq!(result.pages, 2);
    assert!(
        calls
            .lock()
            .expect("recording is usable")
            .contains(&first_url),
        "empty staged page was trusted"
    );
    let file = fs::File::open(&result.path).expect("open CBZ");
    let mut archive = ZipArchive::new(file).expect("read CBZ");
    let mut page = archive.by_name("001.png").expect("first page");
    let mut bytes = Vec::new();
    page.read_to_end(&mut bytes).expect("read first page");
    assert_eq!(bytes, PNG);
}

#[tokio::test]
async fn resume_refetches_a_misnamed_staged_page() {
    let root = tempfile::tempdir().expect("temporary directory");
    let (mut chapter, staging) = kept_staging_after_a_page_failure(root.path()).await;
    fs::rename(staging.join("001.png"), staging.join("001.jpg")).expect("misname the staged page");
    let first_url = chapter.page_urls[0].clone();
    chapter.resume_staging = Some(staging);
    let (calls, fetch) = recording_png_fetch();

    let result = download_chapter(
        chapter,
        3,
        fetch,
        &RecordingJob::default(),
        Retry::none(),
        page_slots(),
    )
    .await
    .expect("resume refetches the misnamed page");

    assert_eq!(result.pages, 2);
    assert!(
        calls
            .lock()
            .expect("recording is usable")
            .contains(&first_url),
        "misnamed staged page was trusted"
    );
}

#[tokio::test]
async fn resume_refetches_a_page_path_blocked_by_a_directory() {
    let root = tempfile::tempdir().expect("temporary directory");
    let (mut chapter, staging) = kept_staging_after_a_page_failure(root.path()).await;
    fs::remove_file(staging.join("001.png")).expect("remove staged page");
    fs::create_dir(staging.join("001.png")).expect("block the page path with a directory");
    let first_url = chapter.page_urls[0].clone();
    chapter.resume_staging = Some(staging);
    let (calls, fetch) = recording_png_fetch();

    let result = download_chapter(
        chapter,
        3,
        fetch,
        &RecordingJob::default(),
        Retry::none(),
        page_slots(),
    )
    .await
    .expect("resume refetches past the directory");

    assert_eq!(result.pages, 2);
    assert!(
        calls
            .lock()
            .expect("recording is usable")
            .contains(&first_url),
        "directory staged page was trusted"
    );
}

#[tokio::test]
async fn a_staging_directory_without_an_owner_is_not_reused() {
    let root = tempfile::tempdir().expect("temporary directory");
    let mut chapter = request(root.path());
    let series = series_dir(root.path());
    let foreign = series.join(".staging-foreign");
    fs::create_dir_all(&foreign).expect("create foreign staging");
    fs::write(foreign.join("001.png"), PNG).expect("seed a foreign page");
    chapter.resume_staging = Some(foreign.clone());
    let (calls, fetch) = recording_png_fetch();

    let result = download_chapter(
        chapter,
        3,
        fetch,
        &RecordingJob::default(),
        Retry::none(),
        page_slots(),
    )
    .await
    .expect("download publishes from fresh staging");

    assert_eq!(result.pages, 1);
    assert!(
        calls
            .lock()
            .expect("recording is usable")
            .contains(&"https://series.test/one.bin".to_owned()),
        "another chapter's staged page was reused"
    );
    assert!(
        foreign.join("001.png").is_file(),
        "the other staging directory was removed"
    );
}

#[tokio::test]
async fn a_staging_directory_owned_by_another_chapter_is_not_reused() {
    let root = tempfile::tempdir().expect("temporary directory");
    let mut chapter = request(root.path());
    let series = series_dir(root.path());
    let foreign = series.join(".staging-foreign");
    fs::create_dir_all(&foreign).expect("create foreign staging");
    fs::write(foreign.join("001.png"), PNG).expect("seed a foreign page");
    fs::write(
        foreign.join(".owner"),
        "https://series.test/other\nOther Source\n",
    )
    .expect("seed a foreign owner");
    chapter.resume_staging = Some(foreign.clone());
    let (calls, fetch) = recording_png_fetch();

    let result = download_chapter(
        chapter,
        3,
        fetch,
        &RecordingJob::default(),
        Retry::none(),
        page_slots(),
    )
    .await
    .expect("download publishes from fresh staging");

    assert_eq!(result.pages, 1);
    assert!(
        calls
            .lock()
            .expect("recording is usable")
            .contains(&"https://series.test/one.bin".to_owned()),
        "another chapter's staged page was reused"
    );
    assert!(
        foreign.join("001.png").is_file(),
        "the other staging directory was removed"
    );
}

#[tokio::test]
async fn a_truncated_published_archive_is_rebuilt_and_the_old_file_kept() {
    let root = tempfile::tempdir().expect("temporary directory");
    let chapter = request(root.path());
    let fetch = |_url: String, _headers: Vec<(String, String)>| async {
        Ok::<Vec<u8>, String>(PNG.to_vec())
    };
    let crashed = tokio::spawn(async move {
        download_chapter(
            chapter,
            3,
            fetch,
            &PanicFinishJob,
            Retry::none(),
            page_slots(),
        )
        .await
    })
    .await;
    assert!(crashed.is_err(), "finish crash ends the download task");
    let destination = series_dir(root.path()).join("Chapter 012.5.cbz");
    fs::write(&destination, b"").expect("truncate the published archive");
    let staging = find_staging(&series_dir(root.path()));

    let mut chapter = request(root.path());
    chapter.resume_staging = Some(staging.clone());
    let (_calls, fetch) = recording_png_fetch();
    let result = download_chapter(
        chapter,
        3,
        fetch,
        &RecordingJob::default(),
        Retry::none(),
        page_slots(),
    )
    .await
    .expect("rerun rebuilds the truncated archive");

    assert_ne!(result.path, destination, "truncated archive was trusted");
    assert_eq!(fs::read(&destination).expect("read kept archive"), b"");
    assert_eq!(archive_names(&series_dir(root.path())).len(), 2);
    assert!(!staging.exists(), "staging survived the rebuild");
}

#[tokio::test]
async fn a_page_list_change_clears_a_directory_blocking_the_page_path() {
    let root = tempfile::tempdir().expect("temporary directory");
    let (mut chapter, staging) = kept_staging_after_a_page_failure(root.path()).await;
    fs::remove_file(staging.join("001.png")).expect("remove staged page");
    fs::create_dir(staging.join("001.png")).expect("block the page path with a directory");
    let first_url = chapter.page_urls[0].clone();
    chapter.page_urls.truncate(1);
    chapter.resume_staging = Some(staging);
    let (calls, fetch) = recording_png_fetch();

    let result = download_chapter(
        chapter,
        3,
        fetch,
        &RecordingJob::default(),
        Retry::none(),
        page_slots(),
    )
    .await
    .expect("the blocking directory is cleared in this run");

    assert_eq!(result.pages, 1);
    assert!(
        calls
            .lock()
            .expect("recording is usable")
            .contains(&first_url),
        "page behind the directory was not fetched"
    );
}

#[tokio::test]
async fn a_corrupted_published_page_is_rebuilt_not_recovered() {
    let root = tempfile::tempdir().expect("temporary directory");
    let chapter = request(root.path());
    let fetch = |_url: String, _headers: Vec<(String, String)>| async {
        Ok::<Vec<u8>, String>(PNG.to_vec())
    };
    let crashed = tokio::spawn(async move {
        download_chapter(
            chapter,
            3,
            fetch,
            &PanicFinishJob,
            Retry::none(),
            page_slots(),
        )
        .await
    })
    .await;
    assert!(crashed.is_err(), "finish crash ends the download task");
    let destination = series_dir(root.path()).join("Chapter 012.5.cbz");
    let mut bytes = fs::read(&destination).expect("read published archive");
    let offset = bytes
        .windows(8)
        .position(|window| window == b"\x89PNG\r\n\x1a\n")
        .expect("stored page bytes inside the archive");
    bytes[offset + 10] ^= 0xff;
    fs::write(&destination, &bytes).expect("corrupt one stored page byte");
    let staging = find_staging(&series_dir(root.path()));

    let mut chapter = request(root.path());
    chapter.resume_staging = Some(staging.clone());
    let (_calls, fetch) = recording_png_fetch();
    let result = download_chapter(
        chapter,
        3,
        fetch,
        &RecordingJob::default(),
        Retry::none(),
        page_slots(),
    )
    .await
    .expect("rerun rebuilds the corrupted archive");

    assert_ne!(result.path, destination, "corrupted archive was trusted");
    assert_eq!(
        fs::read(&destination).expect("read kept archive"),
        bytes,
        "corrupted archive was modified"
    );
    assert_eq!(archive_names(&series_dir(root.path())).len(), 2);
    assert!(!staging.exists(), "staging survived the rebuild");
}

#[tokio::test]
async fn a_failure_to_record_the_failure_is_surfaced_in_the_message() {
    let root = tempfile::tempdir().expect("temporary directory");
    let chapter = request(root.path());
    let fetch = |_url: String, _headers: Vec<(String, String)>| async {
        Err::<Vec<u8>, String>("page unavailable".to_owned())
    };

    let failure = download_chapter(
        chapter,
        3,
        fetch,
        &FailingFailJob,
        Retry::none(),
        page_slots(),
    )
    .await
    .expect_err("the page failure is reported");

    assert!(
        failure.message.contains("database is locked"),
        "recording failure was swallowed: {}",
        failure.message
    );
}

#[tokio::test]
async fn a_long_series_title_downloads_under_a_capped_segment() {
    let root = tempfile::tempdir().expect("temporary directory");
    let mut chapter = request(root.path());
    chapter.series_title = "漢".repeat(200);
    let (_calls, fetch) = recording_png_fetch();

    let result = download_chapter(
        chapter,
        3,
        fetch,
        &RecordingJob::default(),
        Retry::none(),
        page_slots(),
    )
    .await
    .expect("long title downloads");

    let segment = result
        .path
        .parent()
        .and_then(|path| path.file_name())
        .expect("series segment")
        .to_string_lossy()
        .into_owned();
    assert!(
        segment.len() <= 255,
        "segment too long: {} bytes",
        segment.len()
    );
}

#[tokio::test]
async fn a_non_finite_chapter_number_creates_no_archive() {
    let root = tempfile::tempdir().expect("temporary directory");
    let mut chapter = request(root.path());
    chapter.chapter_number = f32::NAN;
    let (_calls, fetch) = recording_png_fetch();

    let failure = download_chapter(
        chapter,
        3,
        fetch,
        &RecordingJob::default(),
        Retry::none(),
        page_slots(),
    )
    .await
    .expect_err("a NaN chapter number fails");

    assert!(
        failure.message.contains("invalid chapter number"),
        "{}",
        failure.message
    );
    assert!(archive_names(&series_dir(root.path())).is_empty());
}

#[tokio::test]
async fn publishing_never_replaces_an_existing_archive() {
    let root = tempfile::tempdir().expect("temporary directory");
    let series = series_dir(root.path());
    fs::create_dir_all(&series).expect("create series directory");
    let existing = series.join("Chapter 012.5.cbz");
    fs::write(&existing, b"previous archive").expect("seed an existing archive");
    let chapter = request(root.path());
    let (_calls, fetch) = recording_png_fetch();

    let result = download_chapter(
        chapter,
        3,
        fetch,
        &RecordingJob::default(),
        Retry::none(),
        page_slots(),
    )
    .await
    .expect("download publishes beside the existing archive");

    assert_ne!(result.path, existing);
    assert_eq!(
        fs::read(&existing).expect("read existing archive"),
        b"previous archive"
    );
}

#[tokio::test]
async fn concurrent_downloads_of_one_chapter_take_distinct_names() {
    let root = tempfile::tempdir().expect("temporary directory");
    let first = request(root.path());
    let second = request(root.path());
    let fetch = |_url: String, _headers: Vec<(String, String)>| async {
        Ok::<Vec<u8>, String>(PNG.to_vec())
    };
    let job = Arc::new(RecordingJob::default());
    let job_one = Arc::clone(&job);
    let one = tokio::spawn(async move {
        download_chapter(
            first,
            3,
            fetch,
            &*job_one,
            Retry::none(),
            Arc::new(Semaphore::new(PAGE_CONCURRENCY)),
        )
        .await
    });
    let fetch = |_url: String, _headers: Vec<(String, String)>| async {
        Ok::<Vec<u8>, String>(PNG.to_vec())
    };
    let job_two = Arc::clone(&job);
    let two = tokio::spawn(async move {
        download_chapter(
            second,
            3,
            fetch,
            &*job_two,
            Retry::none(),
            Arc::new(Semaphore::new(PAGE_CONCURRENCY)),
        )
        .await
    });
    let first_result = one.await.expect("first task").expect("first download");
    let second_result = two.await.expect("second task").expect("second download");

    assert_ne!(first_result.path, second_result.path);
    assert_ne!(first_result.cover, second_result.cover);
    assert!(first_result.path.is_file());
    assert!(second_result.path.is_file());
}
