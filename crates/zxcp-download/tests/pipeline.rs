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
        cover_url: Some("https://series.test/cover.jpg".to_owned()),
        cover_fallback_url: None,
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
    let fetch = move |_url: String| {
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
    let fetch = move |url: String| {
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
    let fetch = move |url: String| {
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
    let fetch = move |url: String| {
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
async fn a_short_page_list_is_rejected_before_publication() {
    let root = tempfile::tempdir().expect("temporary directory");
    let mut chapter = request(root.path());
    chapter.page_urls = vec!["https://series.test/one.bin".to_owned()];
    let fetch = |_url: String| async { Err::<Vec<u8>, String>("missing".to_owned()) };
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
    let fetch = move |url: String| {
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
