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
    ChapterFailure, ChapterRequest, JobHandle, PAGE_CONCURRENCY, Retry, download_chapter,
    page_permits,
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
    ) -> impl std::future::Future<Output = Result<(), String>> + Send {
        self.states
            .lock()
            .expect("recording is usable")
            .push("downloaded".to_owned());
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
    ) -> impl std::future::Future<Output = Result<(), String>> + Send {
        std::future::ready(Err("database is locked".to_owned()))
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
    ) -> impl std::future::Future<Output = Result<(), String>> + Send {
        std::future::poll_fn(|_| panic!("simulated crash between rename and finish"))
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
    assert!(staging.join("001.png").is_file());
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
async fn a_resume_skips_staged_pages_and_publishes_without_refetching() {
    let root = tempfile::tempdir().expect("temporary directory");
    let mut chapter = request(root.path());
    let series = series_dir(root.path());
    let staging = series.join(".staging");
    fs::create_dir_all(&staging).expect("create staging directory");
    fs::write(staging.join("001.png"), PNG).expect("write staged page");
    seed_owner(&staging);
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
    (chapter, staging)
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

#[cfg(unix)]
#[tokio::test]
async fn a_write_failure_retries_the_whole_page_attempt() {
    use std::os::unix::fs::PermissionsExt;

    let root = tempfile::tempdir().expect("temporary directory");
    let (mut chapter, staging) = kept_staging_after_a_page_failure(root.path()).await;
    // Force the write stage to fail once: make staging read-only inside the
    // first fetch of the missing page, restore it for the retry.
    chapter.resume_staging = Some(staging.clone());
    let second_url = chapter.page_urls[1].clone();
    let page_calls = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&page_calls);
    let target = staging.clone();
    let failing_url = second_url.clone();
    let fetch = move |url: String, _headers: Vec<(String, String)>| {
        let seen = Arc::clone(&seen);
        let target = target.clone();
        let failing_url = failing_url.clone();
        async move {
            if url == failing_url {
                let attempt = seen.fetch_add(1, Ordering::SeqCst);
                let mode = if attempt == 0 { 0o555 } else { 0o755 };
                let _ = fs::set_permissions(&target, fs::Permissions::from_mode(mode));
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

    let _ = fs::set_permissions(&staging, fs::Permissions::from_mode(0o755));
    assert_eq!(result.pages, 2);
    assert_eq!(page_calls.load(Ordering::SeqCst), 2, "page was not retried");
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
