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
    root.join("Alpha Source").join("Alpha Series")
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
        let (_url, release) = received.recv().await.expect("page request");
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
        let (_url, release) = received.recv().await.expect("page request");
        held.push(release);
    }
    drop(held);
    let result = task.await.expect("task").expect("download succeeds");

    assert_eq!(peak.load(Ordering::SeqCst), 5);
    assert_eq!(result.pages, 8);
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
    chapter.page_urls = vec!["https://series.test/one.bin".to_owned()];
    let fetch = |_url: String, _headers: Vec<(String, String)>| async {
        Err::<Vec<u8>, String>("missing".to_owned())
    };
    let job = RecordingJob::default();

    let failure = download_chapter(chapter, 3, fetch, &job, Retry::none(), page_slots())
        .await
        .expect_err("the page count gate fails the chapter");

    assert!(
        failure.message.contains("page count") || failure.message.contains("failed page"),
        "unexpected message: {}",
        failure.message
    );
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
