// SPDX-License-Identifier: GPL-3.0-or-later

//! Queue scheduling observed through CLI dispatch: source overlap, exit codes and resume.

mod common;
#[path = "../../zxcp-bridge/tests/common/respond.rs"]
mod respond;

#[cfg(unix)]
use std::os::unix::fs::symlink;
use std::{
    collections::HashMap,
    fs,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use respond::Reply;
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
    sync::{Barrier, Notify, Semaphore, mpsc},
    task::JoinHandle,
    time::timeout,
};
use zip::ZipArchive;
use zxcp_bridge::SpawnTransport;
use zxcp_cli::{Cli, Command, no_confirmation, parse_retry_delays, run_with_streams};
use zxcp_ext::{ExtensionRecord, Repository, SourceRecord, Store, store::InstalledExtension};

const FINGERPRINT: &str = "9add655a78e96c4ec7a53ef89dccb557cb5d767489fac5e785d671a5a75d4da2";
const PNG: &[u8] = b"\x89PNG\r\n\x1a\nqueued page";

fn test_dir(name: &str) -> tempfile::TempDir {
    common::test_dir(&format!("queue-{name}"))
}

#[derive(Clone)]
struct Spec {
    jar_path: String,
    source_id: String,
    name: String,
    series_url: String,
    chapter_url: String,
    page_path: String,
    thumbnail: String,
}

impl Spec {
    fn new(index: usize, base: &str, thumbnail: bool) -> Self {
        Self {
            jar_path: format!("source-{index}.jar"),
            source_id: format!("{}01", index + 1),
            name: format!("Source {}", index + 1),
            series_url: format!("https://series.test/{index}"),
            chapter_url: format!("https://series.test/{index}/1"),
            page_path: format!("/page-{index}.bin"),
            thumbnail: if thumbnail {
                format!("{base}/cover.jpg")
            } else {
                String::new()
            },
        }
    }
}

fn seed(data_dir: &Path, specs: &[Spec]) {
    let mut store = Store::open(data_dir.join("zxcp.sqlite3")).expect("open database");
    for (index, spec) in specs.iter().enumerate() {
        let jar = data_dir.join(&spec.jar_path);
        fs::write(&jar, b"fixture artifact").expect("write fixture artifact");
        let package = format!("dev.example.source{}", index + 1);
        store
            .insert_installed(&InstalledExtension {
                package: package.clone(),
                version_code: 106_001,
                version_name: "1.6.1".to_owned(),
                jar_path: jar.to_string_lossy().into_owned(),
                signer_fingerprint: FINGERPRINT.to_owned(),
                extension_lib: "1.6".to_owned(),
                origin_index_url: None,
            })
            .expect("store installed extension");
        let repository = Repository {
            name: format!("Repository {}", index + 1),
            index_url: format!("https://repo.test/{index}/index.pb"),
            badge: String::new(),
            website: String::new(),
            signing_key: FINGERPRINT.to_owned(),
        };
        let extension = ExtensionRecord {
            package,
            name: format!("Extension {}", index + 1),
            version_code: 106_001,
            version_name: "1.6.1".to_owned(),
            extension_lib: "1.6".to_owned(),
            jar_url: Some(format!("https://repo.test/{index}/extension.jar")),
        };
        store
            .add_repository_with_extensions(&repository, &[] as &[SourceRecord], &[extension])
            .expect("store index extension");
    }
}

fn details(spec: &Spec) -> Value {
    json!({
        "manga": {
            "url": spec.series_url,
            "title": format!("Series {}", spec.name),
            "thumbnailUrl": spec.thumbnail,
            "artist": "Artist",
            "author": "Author",
            "status": 1,
            "description": "Description",
            "genre": "Action"
        },
        "chapters": [
            {
                "url": format!("{}/first", spec.series_url),
                "name": "Chapter 1",
                "chapterNumber": 1.0,
                "scanlator": "Scanner",
                "dateUpload": 1_700_000_000_000_i64
            },
            {
                "url": spec.chapter_url,
                "name": "Chapter 2",
                "chapterNumber": 2.0,
                "scanlator": "Scanner",
                "dateUpload": 1_700_000_100_000_i64
            }
        ]
    })
}

fn factory(base: &str, specs: Vec<Spec>, failing_jar: Option<String>) -> SpawnTransport {
    let base = base.to_owned();
    respond::responding_with(
        Arc::new(move |method, message| {
            let jar = message["params"]["jarPath"].as_str().unwrap_or_default();
            let url = message["params"]["url"].as_str().unwrap_or_default();
            if method == "source.list"
                && failing_jar
                    .as_deref()
                    .is_some_and(|failing| jar.ends_with(failing))
            {
                return Some(Reply::Error {
                    code: -32000,
                    message: "namesake listing rejected".to_owned(),
                });
            }
            let spec = specs.iter().find(|spec| {
                jar.ends_with(&spec.jar_path) || url == spec.series_url || url == spec.chapter_url
            });
            match (method, spec) {
                ("source.list", Some(spec)) => Some(Reply::Result(json!({
                    "sources": [{"id": spec.source_id, "name": spec.name, "language": "en"}]
                }))),
                ("getMangaUpdate", Some(spec)) => Some(Reply::Result(details(spec))),
                ("getPageList", Some(spec)) if url == spec.chapter_url => Some(Reply::Result(
                    json!([{"index": 0, "url": format!("{base}{}", spec.page_path), "imageUrl": null}]),
                )),
                ("getPageList", Some(_)) => Some(Reply::Result(json!([]))),
                _ => None,
            }
        }),
        None,
    )
}

async fn image_server(
    routes: HashMap<String, Vec<u8>>,
    barrier: Option<Arc<Barrier>>,
) -> (String, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind local server");
    let address = listener.local_addr().expect("local address");
    let shared = Arc::new(routes);
    let handle = tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let routes = Arc::clone(&shared);
            let barrier = barrier.clone();
            tokio::spawn(async move {
                let (reader, mut writer) = socket.split();
                let mut lines = BufReader::new(reader);
                let mut request = Vec::new();
                if lines.read_until(b'\n', &mut request).await.unwrap_or(0) == 0 {
                    return;
                }
                let head = String::from_utf8_lossy(&request).into_owned();
                let path = head
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or_default()
                    .to_owned();
                loop {
                    request.clear();
                    match lines.read_until(b'\n', &mut request).await {
                        Ok(0) | Err(_) => return,
                        Ok(_) if request == b"\r\n" || request == b"\n" => break,
                        Ok(_) => {}
                    }
                }
                let page = path.starts_with("/page-");
                if page
                    && let Some(guard) = barrier.as_ref()
                    && timeout(Duration::from_secs(10), guard.wait())
                        .await
                        .is_err()
                {
                    return;
                }
                let (status, body) = routes
                    .get(&path)
                    .map_or(("404 Not Found", Vec::new()), |body| {
                        ("200 OK", body.clone())
                    });
                let header = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                if writer.write_all(header.as_bytes()).await.is_err()
                    || writer.write_all(&body).await.is_err()
                {
                    return;
                }
                let _ = writer.flush().await;
            });
        }
    });
    (format!("http://{address}"), handle)
}

fn queue_run(data_dir: &Path, output: &Path) -> Cli {
    Cli {
        json: true,
        yes: false,
        data_dir: Some(data_dir.to_path_buf()),
        quiet: false,
        verbose: 0,
        no_color: false,
        no_progress: false,
        config: None,
        command: Command::Download {
            url: None,
            source: None,
            output: Some(output.to_path_buf()),
            padding_width: 3,
            retry_delays: "2,4,8".to_owned(),
        },
    }
}

async fn run(cli: Cli, factory: SpawnTransport) -> (i32, String, String) {
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let code = run_with_streams(cli, factory, &mut stdout, &mut stderr, no_confirmation()).await;
    (
        code,
        String::from_utf8(stdout).expect("stdout is UTF-8"),
        String::from_utf8(stderr).expect("stderr is UTF-8"),
    )
}

fn parse(stdout: &str) -> Value {
    serde_json::from_str(stdout).expect("stdout is one JSON object")
}

fn request_counts(path: &Path) -> usize {
    fs::read_dir(path)
        .expect("read series directory")
        .filter_map(Result::ok)
        .filter(|entry| entry.path().is_dir())
        .filter(|entry| {
            entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.starts_with(".staging"))
        })
        .count()
}

#[tokio::test]
async fn three_sources_run_at_the_same_time() {
    let dir = test_dir("three-sources");
    let barrier = Arc::new(Barrier::new(3));
    let mut routes = HashMap::new();
    routes.insert("/cover.jpg".to_owned(), b"GIF89acover".to_vec());
    for index in 0..3 {
        routes.insert(format!("/page-{index}.bin"), PNG.to_vec());
    }
    let (base, server) = image_server(routes, Some(Arc::clone(&barrier))).await;
    let specs: Vec<_> = (0..3).map(|index| Spec::new(index, &base, true)).collect();
    seed(dir.path(), &specs);
    {
        let store = Store::open(dir.path().join("zxcp.sqlite3")).expect("open database");
        for spec in &specs {
            store
                .insert_job(&spec.chapter_url, &spec.series_url, &spec.name)
                .expect("queue chapter");
        }
    }
    let output = dir.path().join("out");
    let (code, stdout, stderr) =
        run(queue_run(dir.path(), &output), factory(&base, specs, None)).await;
    server.abort();

    assert_eq!(code, 0, "stderr: {stderr}, stdout: {stdout}");
    let data = parse(&stdout);
    assert_eq!(data["ok"], true);
    assert_eq!(data["chapters"].as_array().map(Vec::len), Some(3));
}

#[tokio::test]
async fn a_mixed_run_exits_three_and_lists_the_failed_item() {
    let dir = test_dir("mixed");
    let (base, server) = image_server(
        HashMap::from([
            ("/page-0.bin".to_owned(), PNG.to_vec()),
            ("/cover.jpg".to_owned(), b"GIF89acover".to_vec()),
        ]),
        None,
    )
    .await;
    let good = Spec::new(0, &base, true);
    let mut bad = Spec::new(1, &base, false);
    bad.thumbnail.clear();
    let specs = vec![good, bad.clone()];
    seed(dir.path(), &specs);
    {
        let store = Store::open(dir.path().join("zxcp.sqlite3")).expect("open database");
        for spec in &specs {
            store
                .insert_job(&spec.chapter_url, &spec.series_url, &spec.name)
                .expect("queue chapter");
        }
    }
    let output = dir.path().join("out");
    let (code, stdout, stderr) =
        run(queue_run(dir.path(), &output), factory(&base, specs, None)).await;
    server.abort();

    assert_eq!(code, 3, "stderr: {stderr}, stdout: {stdout}");
    let data = parse(&stdout);
    assert_eq!(data["ok"], false);
    assert_eq!(data["code"], "partial_download");
    let failed = data["details"]["failed"].as_array().expect("failed items");
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0]["chapterUrl"], bad.chapter_url);
    assert_eq!(
        data["details"]["succeeded"].as_array().map(Vec::len),
        Some(1)
    );
    assert_eq!(stdout.lines().count(), 1, "stdout: {stdout}");
}

#[tokio::test]
async fn an_all_failed_run_exits_one() {
    let dir = test_dir("all-failed");
    let (base, server) = image_server(HashMap::new(), None).await;
    let mut spec = Spec::new(0, &base, false);
    spec.thumbnail.clear();
    seed(dir.path(), std::slice::from_ref(&spec));
    {
        let store = Store::open(dir.path().join("zxcp.sqlite3")).expect("open database");
        store
            .insert_job(&spec.chapter_url, &spec.series_url, &spec.name)
            .expect("queue chapter");
    }
    let output = dir.path().join("out");
    let (code, stdout, stderr) = run(
        queue_run(dir.path(), &output),
        factory(&base, vec![spec], None),
    )
    .await;
    server.abort();

    assert_eq!(code, 1, "stderr: {stderr}, stdout: {stdout}");
    let data = parse(&stdout);
    assert_eq!(data["ok"], false);
    assert_eq!(data["code"], "error");
    assert_eq!(data["details"]["failed"].as_array().map(Vec::len), Some(1));
}

#[tokio::test]
async fn an_unfinished_job_resumes_its_staged_page() {
    let dir = test_dir("resume");
    let calls = Arc::new(AtomicUsize::new(0));
    let mut routes = HashMap::new();
    routes.insert("/cover.jpg".to_owned(), b"GIF89acover".to_vec());
    routes.insert("/page-0.bin".to_owned(), PNG.to_vec());
    let (base, server) =
        image_server_with_counter(routes, Arc::clone(&calls), "/page-0.bin".to_owned(), 0).await;
    let spec = Spec::new(0, &base, true);
    seed(dir.path(), std::slice::from_ref(&spec));
    let series = dir
        .path()
        .join("out")
        .join(spec.name.clone())
        .join("Series Source 1");
    let staging = series.join(".staging");
    fs::create_dir_all(&staging).expect("create staging directory");
    fs::write(staging.join("001.png"), PNG).expect("write staged page");
    seed_staging_owner(&staging, &spec);
    seed_staging_manifest(&staging, &spec, &base);

    let job_id = {
        let store = Store::open(dir.path().join("zxcp.sqlite3")).expect("open database");
        let id = store
            .insert_job(&spec.chapter_url, &spec.series_url, &spec.name)
            .expect("queue chapter");
        let token = store
            .mark_job_downloading(id, &staging.to_string_lossy())
            .expect("record first attempt");
        store
            .fail_job_claimed(
                id,
                &token,
                &staging.to_string_lossy(),
                1,
                1,
                "cover was unavailable on the first attempt",
            )
            .expect("record failure");
        id
    };

    let (code, stdout, stderr) = run(
        queue_run(dir.path(), &dir.path().join("out")),
        factory(&base, vec![spec], None),
    )
    .await;
    server.abort();

    assert_eq!(code, 0, "stderr: {stderr}, stdout: {stdout}");
    let data = parse(&stdout);
    assert_eq!(data["pages"], 1);
    assert_eq!(data["job"], job_id);
    assert_eq!(calls.load(Ordering::SeqCst), 0, "staged page was refetched");
    assert!(!staging.exists());
    let store = Store::open(dir.path().join("zxcp.sqlite3")).expect("reopen database");
    let job = store
        .find_job(job_id)
        .expect("read job")
        .expect("job exists");
    assert_eq!(job.state, "downloaded");
    assert_eq!(job.attempts, 2);
    drop(store);
    assert_eq!(request_counts(&series), 0);
    let cbz = series.join("Chapter 002.cbz");
    assert!(cbz.is_file());
    let file = fs::File::open(cbz).expect("open CBZ");
    let mut archive = ZipArchive::new(file).expect("read CBZ");
    let names: Vec<_> = (0..archive.len())
        .map(|index| {
            archive
                .by_index(index)
                .expect("entry")
                .name()
                .expect("entry name")
                .into_owned()
        })
        .collect();
    assert_eq!(names, ["001.png", "ComicInfo.xml"]);
}

#[tokio::test]
async fn a_takeover_of_an_expired_claim_recovers_the_published_archive() {
    let dir = test_dir("takeover-recovery");
    let calls = Arc::new(AtomicUsize::new(0));
    let mut routes = HashMap::new();
    routes.insert("/cover.jpg".to_owned(), b"GIF89acover".to_vec());
    routes.insert("/page-0.bin".to_owned(), PNG.to_vec());
    let (base, server) =
        image_server_with_counter(routes, Arc::clone(&calls), "/page-0.bin".to_owned(), 0).await;
    let spec = Spec::new(0, &base, true);
    seed(dir.path(), std::slice::from_ref(&spec));
    let series = dir
        .path()
        .join("out")
        .join(spec.name.clone())
        .join("Series Source 1");
    let staging = series.join(".staging");
    fs::create_dir_all(&staging).expect("create staging directory");
    fs::write(staging.join("001.png"), PNG).expect("write staged page");
    seed_staging_owner(&staging, &spec);
    seed_staging_manifest(&staging, &spec, &base);
    seed_published_archive(&series, &staging, &base, PNG, false);
    let job_id = seed_expired_downloading_job(dir.path(), &spec, &staging);

    let output = dir.path().join("out");
    let (code, stdout, stderr) = run(
        queue_run(dir.path(), &output),
        factory(&base, vec![spec], None),
    )
    .await;
    server.abort();

    assert_eq!(code, 0, "stderr: {stderr}, stdout: {stdout}");
    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "takeover refetched pages instead of recovering the published archive"
    );
    assert!(!staging.exists(), "recovered staging was not cleaned up");
    assert_eq!(
        archive_names_in(&series),
        ["Chapter 002.cbz"],
        "takeover published a second archive"
    );
    let store = Store::open(dir.path().join("zxcp.sqlite3")).expect("reopen database");
    let job = store
        .find_job(job_id)
        .expect("read job")
        .expect("job exists");
    assert_eq!(job.state, "downloaded");
    assert_eq!(job.attempts, 2);
}

#[tokio::test]
async fn a_takeover_with_an_unverifiable_marker_discards_stale_pages_strictly() {
    use std::io::Read as _;
    let dir = test_dir("takeover-discard");
    let calls = Arc::new(AtomicUsize::new(0));
    let mut routes = HashMap::new();
    routes.insert("/cover.jpg".to_owned(), b"GIF89acover".to_vec());
    routes.insert("/page-0.bin".to_owned(), PNG.to_vec());
    let (base, server) =
        image_server_with_counter(routes, Arc::clone(&calls), "/page-0.bin".to_owned(), 0).await;
    let spec = Spec::new(0, &base, true);
    seed(dir.path(), std::slice::from_ref(&spec));
    let series = dir
        .path()
        .join("out")
        .join(spec.name.clone())
        .join("Series Source 1");
    let staging = series.join(".staging");
    fs::create_dir_all(&staging).expect("create staging directory");
    let stale_page: &[u8] = b"\x89PNG\r\n\x1a\nstale page";
    fs::write(staging.join("001.png"), stale_page).expect("write stale staged page");
    seed_staging_owner(&staging, &spec);
    // No manifest: nothing proves the staged page belongs to this page list.
    seed_published_archive(&series, &staging, &base, stale_page, true);
    let job_id = seed_expired_downloading_job(dir.path(), &spec, &staging);

    let output = dir.path().join("out");
    let (code, stdout, stderr) = run(
        queue_run(dir.path(), &output),
        factory(&base, vec![spec], None),
    )
    .await;
    server.abort();

    assert_eq!(code, 0, "stderr: {stderr}, stdout: {stdout}");
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "stale page was not refetched after strict discard"
    );
    assert!(!staging.exists(), "successor staging was not cleaned up");
    assert_eq!(
        archive_names_in(&series),
        ["Chapter 002-2.cbz", "Chapter 002.cbz"],
        "corrupt predecessor archive must be kept and the rebuild suffixed"
    );
    let rebuilt = fs::File::open(series.join("Chapter 002-2.cbz")).expect("open rebuilt archive");
    let mut archive = ZipArchive::new(rebuilt).expect("read rebuilt archive");
    assert_eq!(archive.len(), 2);
    let mut page_bytes = Vec::new();
    archive
        .by_name("001.png")
        .expect("rebuilt page entry")
        .read_to_end(&mut page_bytes)
        .expect("read rebuilt page entry");
    assert_eq!(
        page_bytes, PNG,
        "archive holds stale bytes, not fetched bytes"
    );
    let store = Store::open(dir.path().join("zxcp.sqlite3")).expect("reopen database");
    let job = store
        .find_job(job_id)
        .expect("read job")
        .expect("job exists");
    assert_eq!(job.state, "downloaded");
    assert_eq!(job.attempts, 2);
}

#[derive(Clone)]
struct PageGate {
    seen: mpsc::UnboundedSender<()>,
    release: Arc<Notify>,
    first: Arc<AtomicBool>,
}

async fn image_server_with_gate(
    routes: HashMap<String, Vec<u8>>,
    gate: PageGate,
) -> (String, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind local server");
    let address = listener.local_addr().expect("local address");
    let shared = Arc::new(routes);
    let handle = tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let routes = Arc::clone(&shared);
            let gate = gate.clone();
            tokio::spawn(async move {
                let (reader, mut writer) = socket.split();
                let mut lines = BufReader::new(reader);
                let mut request = Vec::new();
                if lines.read_until(b'\n', &mut request).await.unwrap_or(0) == 0 {
                    return;
                }
                let head = String::from_utf8_lossy(&request).into_owned();
                let path = head
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or_default()
                    .to_owned();
                loop {
                    request.clear();
                    match lines.read_until(b'\n', &mut request).await {
                        Ok(0) | Err(_) => return,
                        Ok(_) if request == b"\r\n" || request == b"\n" => break,
                        Ok(_) => {}
                    }
                }
                if path.starts_with("/page-") && gate.first.swap(false, Ordering::Relaxed) {
                    let _ = gate.seen.send(());
                    gate.release.notified().await;
                }
                let (status, body) = routes
                    .get(&path)
                    .map_or(("404 Not Found", Vec::new()), |body| {
                        ("200 OK", body.clone())
                    });
                let header = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                if writer.write_all(header.as_bytes()).await.is_err()
                    || writer.write_all(&body).await.is_err()
                {
                    return;
                }
                let _ = writer.flush().await;
            });
        }
    });
    (format!("http://{address}"), handle)
}

#[tokio::test]
async fn chapters_of_one_source_run_sequentially() {
    let dir = test_dir("sequential");
    let (seen_tx, mut seen_rx) = mpsc::unbounded_channel();
    let release = Arc::new(Notify::new());
    let (base, server) = image_server_with_gate(
        HashMap::from([
            ("/cover.jpg".to_owned(), b"GIF89acover".to_vec()),
            ("/page-0.bin".to_owned(), PNG.to_vec()),
        ]),
        PageGate {
            seen: seen_tx,
            release: Arc::clone(&release),
            first: Arc::new(AtomicBool::new(true)),
        },
    )
    .await;
    let spec = Spec::new(0, &base, true);
    let second_chapter = format!("{}/2", spec.series_url);
    seed(dir.path(), std::slice::from_ref(&spec));
    {
        let store = Store::open(dir.path().join("zxcp.sqlite3")).expect("open database");
        store
            .insert_job(&spec.chapter_url, &spec.series_url, &spec.name)
            .expect("queue first chapter");
        store
            .insert_job(&second_chapter, &spec.series_url, &spec.name)
            .expect("queue second chapter");
    }
    let (resolved_tx, mut resolved_rx) = mpsc::unbounded_channel::<String>();
    let info = details(&spec);
    let mut with_second = info.clone();
    with_second["chapters"]
        .as_array_mut()
        .expect("chapters")
        .push(json!({
            "url": second_chapter,
            "name": "Chapter 3",
            "chapterNumber": 3.0,
            "scanlator": "Scanner",
            "dateUpload": 1_700_000_200_000_i64
        }));
    let spec_for_factory = spec.clone();
    let base = base.clone();
    let factory = respond::responding_with(
        Arc::new(move |method, message| {
            let url = message["params"]["url"].as_str().unwrap_or_default();
            if method == "getMangaUpdate" {
                let _ = resolved_tx.send(url.to_owned());
            }
            match method {
                "source.list" => Some(Reply::Result(json!({
                    "sources": [{
                        "id": spec_for_factory.source_id,
                        "name": spec_for_factory.name,
                        "language": "en"
                    }]
                }))),
                "getMangaUpdate" => Some(Reply::Result(with_second.clone())),
                "getPageList" => Some(Reply::Result(json!([{
                    "index": 0,
                    "url": format!("{base}{}", spec_for_factory.page_path),
                    "imageUrl": null
                }]))),
                _ => None,
            }
        }),
        None,
    );
    let output = dir.path().join("out");
    let run = run(queue_run(dir.path(), &output), factory);
    tokio::pin!(run);
    tokio::select! {
        _ = &mut run => panic!("download finished before the first page request"),
        _ = seen_rx.recv() => {}
    }
    let first_resolution = tokio::time::timeout(Duration::from_secs(10), resolved_rx.recv())
        .await
        .expect("resolution arrives within 10s")
        .expect("first chapter resolved");
    assert_eq!(first_resolution, spec.series_url);
    assert!(
        resolved_rx.try_recv().is_err(),
        "the second chapter started while the first was still active"
    );

    release.notify_one();
    let (code, stdout, stderr) = run.await;
    server.abort();

    assert_eq!(code, 0, "stderr: {stderr}, stdout: {stdout}");
    assert_eq!(parse(&stdout)["chapters"].as_array().map(Vec::len), Some(2));
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(10), resolved_rx.recv())
            .await
            .expect("resolution arrives within 10s")
            .expect("second chapter"),
        spec.series_url
    );
}

async fn image_server_with_counter(
    routes: HashMap<String, Vec<u8>>,
    calls: Arc<AtomicUsize>,
    counted_path: String,
    failing_attempts: usize,
) -> (String, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind local server");
    let address = listener.local_addr().expect("local address");
    let shared = Arc::new(routes);
    let handle = tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let routes = Arc::clone(&shared);
            let calls = Arc::clone(&calls);
            let counted_path = counted_path.clone();
            tokio::spawn(async move {
                let (reader, mut writer) = socket.split();
                let mut lines = BufReader::new(reader);
                let mut request = Vec::new();
                if lines.read_until(b'\n', &mut request).await.unwrap_or(0) == 0 {
                    return;
                }
                let head = String::from_utf8_lossy(&request).into_owned();
                let path = head
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or_default()
                    .to_owned();
                loop {
                    request.clear();
                    match lines.read_until(b'\n', &mut request).await {
                        Ok(0) | Err(_) => return,
                        Ok(_) if request == b"\r\n" || request == b"\n" => break,
                        Ok(_) => {}
                    }
                }
                let attempt = if path == counted_path {
                    calls.fetch_add(1, Ordering::SeqCst) + 1
                } else {
                    0
                };
                let (status, body) = if path == counted_path && attempt <= failing_attempts {
                    ("404 Not Found", Vec::new())
                } else {
                    routes
                        .get(&path)
                        .map_or(("404 Not Found", Vec::new()), |body| {
                            ("200 OK", body.clone())
                        })
                };
                let header = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                if writer.write_all(header.as_bytes()).await.is_err()
                    || writer.write_all(&body).await.is_err()
                {
                    return;
                }
                let _ = writer.flush().await;
            });
        }
    });
    (format!("http://{address}"), handle)
}

fn queue_run_with_delays(data_dir: &Path, output: &Path, delays: &str) -> Cli {
    let mut cli = queue_run(data_dir, output);
    if let Command::Download { retry_delays, .. } = &mut cli.command {
        delays.clone_into(retry_delays);
    }
    cli
}

#[derive(Clone)]
struct ConcurrencyGate {
    seen: mpsc::UnboundedSender<String>,
    release: Arc<Semaphore>,
    active: Arc<AtomicUsize>,
    peak: Arc<AtomicUsize>,
}

async fn concurrency_server(
    routes: HashMap<String, Vec<u8>>,
    gate: ConcurrencyGate,
) -> (String, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind local server");
    let address = listener.local_addr().expect("local address");
    let shared = Arc::new(routes);
    let handle = tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let routes = Arc::clone(&shared);
            let gate = gate.clone();
            tokio::spawn(async move {
                let (reader, mut writer) = socket.split();
                let mut lines = BufReader::new(reader);
                let mut request = Vec::new();
                if lines.read_until(b'\n', &mut request).await.unwrap_or(0) == 0 {
                    return;
                }
                let head = String::from_utf8_lossy(&request).into_owned();
                let path = head
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or_default()
                    .to_owned();
                loop {
                    request.clear();
                    match lines.read_until(b'\n', &mut request).await {
                        Ok(0) | Err(_) => return,
                        Ok(_) if request == b"\r\n" || request == b"\n" => break,
                        Ok(_) => {}
                    }
                }
                if path.starts_with("/page-") {
                    let current = gate.active.fetch_add(1, Ordering::SeqCst) + 1;
                    gate.peak.fetch_max(current, Ordering::SeqCst);
                    let _ = gate.seen.send(path.clone());
                    let Ok(_wait) = Arc::clone(&gate.release).acquire_owned().await else {
                        return;
                    };
                    gate.active.fetch_sub(1, Ordering::SeqCst);
                }
                let (status, body) = routes
                    .get(&path)
                    .map_or(("404 Not Found", Vec::new()), |body| {
                        ("200 OK", body.clone())
                    });
                let header = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                if writer.write_all(header.as_bytes()).await.is_err()
                    || writer.write_all(&body).await.is_err()
                {
                    return;
                }
                let _ = writer.flush().await;
            });
        }
    });
    (format!("http://{address}"), handle)
}

fn multi_page_factory(base: &str, spec: &Spec, chapters: &[String]) -> SpawnTransport {
    let base = base.to_owned();
    let spec = spec.clone();
    let chapters = chapters.to_vec();
    respond::responding_with(
        Arc::new(move |method, message| {
            let url = message["params"]["url"].as_str().unwrap_or_default();
            match method {
                "source.list" => Some(Reply::Result(json!({
                    "sources": [{
                        "id": spec.source_id,
                        "name": spec.name,
                        "language": "en"
                    }]
                }))),
                "getMangaUpdate" => {
                    let mut info = details(&spec);
                    for chapter in &chapters {
                        info["chapters"]
                            .as_array_mut()
                            .expect("chapters")
                            .push(json!({
                                "url": chapter,
                                "name": "Extra chapter",
                                "chapterNumber": 3.0,
                                "scanlator": "Scanner",
                                "dateUpload": 1_700_000_200_000_i64
                            }));
                    }
                    Some(Reply::Result(info))
                }
                "getPageList" => {
                    let pages: Vec<_> = (0..6)
                        .map(|index| {
                            json!({
                                "index": index,
                                "url": format!("{base}/page-{index}.bin"),
                                "imageUrl": null
                            })
                        })
                        .collect();
                    let _ = url;
                    Some(Reply::Result(json!(pages)))
                }
                _ => None,
            }
        }),
        None,
    )
}

#[tokio::test]
async fn two_chapters_share_one_five_page_limit() {
    let dir = test_dir("shared-page-limit");
    let (seen_tx, mut seen_rx) = mpsc::unbounded_channel();
    let release = Arc::new(Semaphore::new(0));
    let active = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let mut routes = HashMap::new();
    routes.insert("/cover.jpg".to_owned(), b"GIF89acover".to_vec());
    for index in 0..6 {
        routes.insert(format!("/page-{index}.bin"), PNG.to_vec());
    }
    let (base, server) = concurrency_server(
        routes,
        ConcurrencyGate {
            seen: seen_tx,
            release: Arc::clone(&release),
            active: Arc::clone(&active),
            peak: Arc::clone(&peak),
        },
    )
    .await;
    let spec = Spec::new(0, &base, true);
    let second = format!("{}/2", spec.series_url);
    seed(dir.path(), std::slice::from_ref(&spec));
    {
        let store = Store::open(dir.path().join("zxcp.sqlite3")).expect("open database");
        store
            .insert_job(&spec.chapter_url, &spec.series_url, &spec.name)
            .expect("queue first chapter");
        store
            .insert_job(&second, &spec.series_url, &spec.name)
            .expect("queue second chapter");
    }
    let output = dir.path().join("out");
    let task = run(
        queue_run(dir.path(), &output),
        multi_page_factory(&base, &spec, &[second]),
    );
    tokio::pin!(task);
    for _ in 0..5 {
        tokio::select! {
            result = &mut task => panic!("download finished before page requests: {result:?}"),
            seen = seen_rx.recv() => { seen.expect("page request"); }
        }
    }
    tokio::task::yield_now().await;
    assert_eq!(active.load(Ordering::SeqCst), 5);
    assert!(
        seen_rx.try_recv().is_err(),
        "a sixth page started without a slot"
    );
    release.add_permits(5);
    for _ in 5..12 {
        tokio::select! {
            result = &mut task => panic!("download finished early: {result:?}"),
            seen = seen_rx.recv() => { seen.expect("page request"); }
        }
        release.add_permits(1);
    }
    release.add_permits(12);
    let (code, stdout, stderr) = task.await;
    server.abort();

    assert_eq!(code, 0, "stderr: {stderr}, stdout: {stdout}");
    assert_eq!(peak.load(Ordering::SeqCst), 5);
    assert_eq!(parse(&stdout)["chapters"].as_array().map(Vec::len), Some(2));
}

#[tokio::test]
async fn overlapping_source_groups_share_one_five_page_limit() {
    let dir = test_dir("shared-page-limit-groups");
    let (seen_tx, mut seen_rx) = mpsc::unbounded_channel();
    let release = Arc::new(Semaphore::new(0));
    let active = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let mut routes = HashMap::new();
    routes.insert("/cover.jpg".to_owned(), b"GIF89acover".to_vec());
    for letter in ["a", "b"] {
        for index in 0..3 {
            routes.insert(format!("/page-{letter}-{index}.bin"), PNG.to_vec());
        }
    }
    let (base, server) = concurrency_server(
        routes,
        ConcurrencyGate {
            seen: seen_tx,
            release: Arc::clone(&release),
            active: Arc::clone(&active),
            peak: Arc::clone(&peak),
        },
    )
    .await;
    let specs: Vec<Spec> = (0..2).map(|index| Spec::new(index, &base, true)).collect();
    seed(dir.path(), &specs);
    {
        let store = Store::open(dir.path().join("zxcp.sqlite3")).expect("open database");
        for spec in &specs {
            let jar = dir
                .path()
                .join(&spec.jar_path)
                .to_string_lossy()
                .into_owned();
            store
                .insert_job_with_source(
                    &spec.chapter_url,
                    &spec.series_url,
                    &spec.name,
                    Some(&spec.source_id),
                    Some(&jar),
                )
                .expect("queue chapter with source identity");
        }
    }
    let factory_base = base.clone();
    let factory_specs = specs.clone();
    let factory = respond::responding_with(
        Arc::new(move |method, message| {
            let jar = message["params"]["jarPath"].as_str().unwrap_or_default();
            let url = message["params"]["url"].as_str().unwrap_or_default();
            let spec = factory_specs.iter().find(|spec| {
                jar.ends_with(&spec.jar_path) || url == spec.series_url || url == spec.chapter_url
            });
            match (method, spec) {
                ("source.list", Some(spec)) => Some(Reply::Result(json!({
                    "sources": [{"id": spec.source_id, "name": spec.name, "language": "en"}]
                }))),
                ("getMangaUpdate", Some(spec)) => Some(Reply::Result(details(spec))),
                ("getPageList", Some(spec)) if url == spec.chapter_url => {
                    let letter = if spec.source_id == "101" { "a" } else { "b" };
                    let pages: Vec<_> = (0..3)
                        .map(|index| {
                            json!({
                                "index": index,
                                "url": format!("{factory_base}/page-{letter}-{index}.bin"),
                                "imageUrl": null
                            })
                        })
                        .collect();
                    Some(Reply::Result(json!(pages)))
                }
                ("getPageList", Some(_)) => Some(Reply::Result(json!([]))),
                _ => None,
            }
        }),
        None,
    );
    let output = dir.path().join("out");
    let task = run(queue_run(dir.path(), &output), factory);
    tokio::pin!(task);
    // Each chapter has only 3 pages, so a first wave of 5 in-flight
    // fetches can only be filled by both groups together. A serialized
    // dispatch stalls at 3 arrivals and fails the bounded wait.
    let mut first_wave = Vec::new();
    for _ in 0..5 {
        tokio::select! {
            result = &mut task => panic!("download finished before page requests: {result:?}"),
            seen = tokio::time::timeout(Duration::from_secs(10), seen_rx.recv()) => {
                first_wave.push(
                    seen.expect("page requests arrive within 10s").expect("page request"),
                );
            }
        }
    }
    assert!(
        first_wave.iter().any(|path| path.starts_with("/page-a-")),
        "first group has a fetch in flight: {first_wave:?}"
    );
    assert!(
        first_wave.iter().any(|path| path.starts_with("/page-b-")),
        "second group overlaps the first: {first_wave:?}"
    );
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
    assert_eq!(active.load(Ordering::SeqCst), 5);
    assert!(
        seen_rx.try_recv().is_err(),
        "a sixth page started without a slot across overlapping groups"
    );
    release.add_permits(12);
    let (code, stdout, stderr) = task.await;
    server.abort();

    assert_eq!(code, 0, "stderr: {stderr}, stdout: {stdout}");
    assert_eq!(peak.load(Ordering::SeqCst), 5);
    assert_eq!(parse(&stdout)["chapters"].as_array().map(Vec::len), Some(2));
}

fn rejected_pages_factory(base: &str, specs: Vec<Spec>, failing_url: &str) -> SpawnTransport {
    let base = base.to_owned();
    let failing_url = failing_url.to_owned();
    respond::responding_with(
        Arc::new(move |method, message| {
            let jar = message["params"]["jarPath"].as_str().unwrap_or_default();
            let url = message["params"]["url"].as_str().unwrap_or_default();
            let spec = specs.iter().find(|spec| {
                jar.ends_with(&spec.jar_path) || url == spec.series_url || url == spec.chapter_url
            });
            match (method, spec) {
                ("source.list", Some(spec)) => Some(Reply::Result(json!({
                    "sources": [{"id": spec.source_id, "name": spec.name, "language": "en"}]
                }))),
                ("getMangaUpdate", Some(spec)) => Some(Reply::Result(details(spec))),
                ("getPageList", Some(_spec)) if url == failing_url => Some(Reply::Error {
                    code: -32000,
                    message: "source failed".to_owned(),
                }),
                ("getPageList", Some(spec)) => Some(Reply::Result(json!([{
                    "index": 0,
                    "url": format!("{base}{}", spec.page_path),
                    "imageUrl": null
                }]))),
                _ => None,
            }
        }),
        None,
    )
}

#[tokio::test]
async fn a_failed_rpc_keeps_the_other_chapters_in_the_same_run() {
    let dir = test_dir("rpc-failure");
    let (base, server) = image_server(
        HashMap::from([
            ("/cover.jpg".to_owned(), b"GIF89acover".to_vec()),
            ("/page-0.bin".to_owned(), PNG.to_vec()),
            ("/page-1.bin".to_owned(), PNG.to_vec()),
        ]),
        None,
    )
    .await;
    let good = Spec::new(0, &base, true);
    let bad = Spec::new(1, &base, true);
    let specs = vec![good.clone(), bad.clone()];
    seed(dir.path(), &specs);
    {
        let store = Store::open(dir.path().join("zxcp.sqlite3")).expect("open database");
        for spec in &specs {
            store
                .insert_job(&spec.chapter_url, &spec.series_url, &spec.name)
                .expect("queue chapter");
        }
    }
    let output = dir.path().join("out");
    let (code, stdout, stderr) = run(
        queue_run(dir.path(), &output),
        rejected_pages_factory(&base, specs, &bad.chapter_url),
    )
    .await;
    server.abort();

    assert_eq!(code, 3, "stderr: {stderr}, stdout: {stdout}");
    let data = parse(&stdout);
    assert_eq!(data["code"], "partial_download");
    let failed = data["details"]["failed"].as_array().expect("failed items");
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0]["chapterUrl"], bad.chapter_url);
    assert_eq!(
        data["details"]["succeeded"].as_array().map(Vec::len),
        Some(1)
    );
}

fn seed_staging_owner(staging: &Path, spec: &Spec) {
    fs::write(
        staging.join(".owner"),
        format!(
            "{}\n{}\nSeries {}\n2\n",
            spec.chapter_url, spec.name, spec.name
        ),
    )
    .expect("seed staging owner");
}

/// A real attempt records its page URLs in `.pages` before fetching pages,
/// so a staging directory left by one always carries the manifest.
fn seed_staging_manifest(staging: &Path, spec: &Spec, base: &str) {
    fs::write(
        staging.join(".pages"),
        format!("{base}{}\n", spec.page_path),
    )
    .expect("seed staging manifest");
}

/// Writes the published cover, archive and marker a finished-but-unrecorded
/// attempt leaves in the series directory and its staging directory.
fn seed_published_archive(series: &Path, staging: &Path, base: &str, page: &[u8], corrupt: bool) {
    use std::io::Write as _;
    let info = b"<comicInfo>seeded</comicInfo>";
    fs::write(staging.join("ComicInfo.xml"), info).expect("seed staged comic info");
    let cover = series.join("cover.gif");
    fs::write(&cover, b"GIF89acover").expect("seed published cover");
    let destination = series.join("Chapter 002.cbz");
    if corrupt {
        fs::write(&destination, b"").expect("seed empty published archive");
    } else {
        let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        writer
            .start_file("001.png", zip::write::SimpleFileOptions::default())
            .expect("start seeded page entry");
        writer.write_all(page).expect("write seeded page entry");
        writer
            .start_file("ComicInfo.xml", zip::write::SimpleFileOptions::default())
            .expect("start seeded info entry");
        writer.write_all(info).expect("write seeded info entry");
        let bytes = writer.finish().expect("finish seeded archive").into_inner();
        fs::write(&destination, bytes).expect("seed published archive");
    }
    fs::write(
        staging.join(".published"),
        format!(
            "destination={}\ncover={}\ntotal=1\npages=1\npage={base}/page-0.bin\n",
            destination.display(),
            cover.display(),
        ),
    )
    .expect("seed published marker");
}

/// Queues a job, claims it against `staging`, then backdates the claim past the
/// lease so the next run takes it over. The job stays `downloading`.
fn seed_expired_downloading_job(data_dir: &Path, spec: &Spec, staging: &Path) -> i64 {
    let id = {
        let store = Store::open(data_dir.join("zxcp.sqlite3")).expect("open database");
        let id = store
            .insert_job(&spec.chapter_url, &spec.series_url, &spec.name)
            .expect("queue chapter");
        store
            .mark_job_downloading(id, &staging.to_string_lossy())
            .expect("record predecessor claim");
        id
    };
    let connection =
        rusqlite::Connection::open(data_dir.join("zxcp.sqlite3")).expect("open raw database");
    connection
        .execute(
            "UPDATE queue SET claimed_at = claimed_at - 100000 WHERE id = ?1",
            [id],
        )
        .expect("expire the predecessor claim");
    id
}

fn archive_names_in(series: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(series)
        .expect("read series directory")
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.ends_with(".cbz"))
        .collect();
    names.sort();
    names
}

fn fatal_second_chapter_factory(base: &str, spec: &Spec, first_url: &str) -> SpawnTransport {
    let base = base.to_owned();
    let spec = spec.clone();
    let first_url = first_url.to_owned();
    respond::responding_with(
        Arc::new(move |method, message| {
            let url = message["params"]["url"].as_str().unwrap_or_default();
            match method {
                "source.list" => Some(Reply::Result(json!({
                    "sources": [{
                        "id": spec.source_id,
                        "name": spec.name,
                        "language": "en"
                    }]
                }))),
                "getMangaUpdate" => Some(Reply::Result(details(&spec))),
                "getPageList" if url == first_url => Some(Reply::Result(json!([{
                    "index": 0,
                    "url": format!("{base}{}", spec.page_path),
                    "imageUrl": null
                }]))),
                "getPageList" => Some(Reply::Result(json!(42))),
                _ => None,
            }
        }),
        None,
    )
}

#[tokio::test]
async fn completed_chapters_are_reported_beside_a_fatal_bridge_error() {
    let dir = test_dir("fatal-beside-completed");
    let (base, server) = image_server(
        HashMap::from([
            ("/cover.jpg".to_owned(), b"GIF89acover".to_vec()),
            ("/page-0.bin".to_owned(), PNG.to_vec()),
        ]),
        None,
    )
    .await;
    let spec = Spec::new(0, &base, true);
    let first_chapter = format!("{}/first", spec.series_url);
    seed(dir.path(), std::slice::from_ref(&spec));
    let (first_job, second_job) = {
        let store = Store::open(dir.path().join("zxcp.sqlite3")).expect("open database");
        let first = store
            .insert_job(&first_chapter, &spec.series_url, &spec.name)
            .expect("queue first chapter");
        let second = store
            .insert_job(&spec.chapter_url, &spec.series_url, &spec.name)
            .expect("queue second chapter");
        (first, second)
    };
    let output = dir.path().join("out");
    let (code, stdout, stderr) = run(
        queue_run(dir.path(), &output),
        fatal_second_chapter_factory(&base, &spec, &first_chapter),
    )
    .await;
    server.abort();

    assert_eq!(code, 5, "stderr: {stderr}, stdout: {stdout}");
    let data = parse(&stdout);
    assert_eq!(data["ok"], false);
    assert_eq!(data["code"], "bridge_unavailable");
    let succeeded = data["details"]["succeeded"]
        .as_array()
        .expect("succeeded chapters beside the fatal error");
    assert_eq!(succeeded.len(), 1);
    assert_eq!(succeeded[0]["chapterUrl"], first_chapter);
    let cbz = output
        .join("Source 1")
        .join("Series Source 1")
        .join("Chapter 001.cbz");
    assert!(cbz.is_file(), "completed chapter archive missing");
    let store = Store::open(dir.path().join("zxcp.sqlite3")).expect("reopen database");
    let first = store
        .find_job(first_job)
        .expect("read first job")
        .expect("job exists");
    assert_eq!(first.state, "downloaded");
    let second = store
        .find_job(second_job)
        .expect("read second job")
        .expect("job exists");
    assert_ne!(second.state, "downloaded");
}

#[tokio::test]
async fn a_preparation_failure_records_the_job_as_error() {
    let dir = test_dir("prep-failure-recorded");
    let (base, server) = image_server(
        HashMap::from([
            ("/cover.jpg".to_owned(), b"GIF89acover".to_vec()),
            ("/page-0.bin".to_owned(), PNG.to_vec()),
        ]),
        None,
    )
    .await;
    let spec = Spec::new(0, &base, true);
    seed(dir.path(), std::slice::from_ref(&spec));
    let job_id = {
        let store = Store::open(dir.path().join("zxcp.sqlite3")).expect("open database");
        store
            .insert_job(&spec.chapter_url, &spec.series_url, &spec.name)
            .expect("queue chapter")
    };
    let output = dir.path().join("out");
    let (code, stdout, stderr) = run(
        queue_run(dir.path(), &output),
        rejected_pages_factory(&base, vec![spec.clone()], &spec.chapter_url),
    )
    .await;
    server.abort();

    assert_eq!(code, 1, "stderr: {stderr}, stdout: {stdout}");
    let store = Store::open(dir.path().join("zxcp.sqlite3")).expect("reopen database");
    let job = store
        .find_job(job_id)
        .expect("read job")
        .expect("job exists");
    assert_eq!(job.state, "error", "prep failure left the row {job:?}");
    assert!(
        job.error
            .as_deref()
            .is_some_and(|text| text.contains("source failed")),
        "recorded error missing: {job:?}"
    );
}

fn failing_fallback_factory(base: &str, spec: &Spec) -> SpawnTransport {
    let base = base.to_owned();
    let spec = spec.clone();
    respond::responding_with(
        Arc::new(move |method, message| {
            let url = message["params"]["url"].as_str().unwrap_or_default();
            match method {
                "source.list" => Some(Reply::Result(json!({
                    "sources": [{
                        "id": spec.source_id,
                        "name": spec.name,
                        "language": "en"
                    }]
                }))),
                "getMangaUpdate" => Some(Reply::Result(details(&spec))),
                "getPageList" if url == spec.chapter_url => Some(Reply::Result(json!([{
                    "index": 0,
                    "url": format!("{base}{}", spec.page_path),
                    "imageUrl": null
                }]))),
                "getPageList" => Some(Reply::Error {
                    code: -32000,
                    message: "fallback list failed".to_owned(),
                }),
                _ => None,
            }
        }),
        None,
    )
}

#[tokio::test]
async fn a_usable_thumbnail_does_not_need_the_fallback_page_list() {
    let dir = test_dir("thumbnail-cover");
    let (base, server) = image_server(
        HashMap::from([
            ("/cover.jpg".to_owned(), b"GIF89acover".to_vec()),
            ("/page-0.bin".to_owned(), PNG.to_vec()),
        ]),
        None,
    )
    .await;
    let spec = Spec::new(0, &base, true);
    seed(dir.path(), std::slice::from_ref(&spec));
    {
        let store = Store::open(dir.path().join("zxcp.sqlite3")).expect("open database");
        store
            .insert_job(&spec.chapter_url, &spec.series_url, &spec.name)
            .expect("queue chapter");
    }
    let output = dir.path().join("out");
    let (code, stdout, stderr) = run(
        queue_run(dir.path(), &output),
        failing_fallback_factory(&base, &spec),
    )
    .await;
    server.abort();

    assert_eq!(code, 0, "stderr: {stderr}, stdout: {stdout}");
    let cover = dir
        .path()
        .join("out")
        .join("Source 1")
        .join("Series Source 1")
        .join("cover.gif");
    assert!(cover.is_file());
}

#[tokio::test]
async fn two_sources_with_the_same_name_both_run() {
    let dir = test_dir("same-name");
    let barrier = Arc::new(Barrier::new(2));
    let mut routes = HashMap::new();
    routes.insert("/cover.jpg".to_owned(), b"GIF89acover".to_vec());
    for index in 0..2 {
        routes.insert(format!("/page-{index}.bin"), PNG.to_vec());
    }
    let (base, server) = image_server(routes, Some(barrier)).await;
    let mut first = Spec::new(0, &base, true);
    let mut second = Spec::new(1, &base, true);
    first.name = "Same Source".to_owned();
    second.name = first.name.clone();
    let specs = vec![first.clone(), second.clone()];
    seed(dir.path(), &specs);
    {
        let store = Store::open(dir.path().join("zxcp.sqlite3")).expect("open database");
        for spec in &specs {
            let jar = dir
                .path()
                .join(&spec.jar_path)
                .to_string_lossy()
                .into_owned();
            store
                .insert_job_with_source(
                    &spec.chapter_url,
                    &spec.series_url,
                    &spec.name,
                    Some(&spec.source_id),
                    Some(&jar),
                )
                .expect("queue chapter with source identity");
        }
    }
    let output = dir.path().join("out");
    let (code, stdout, stderr) =
        run(queue_run(dir.path(), &output), factory(&base, specs, None)).await;
    server.abort();

    assert_eq!(code, 0, "stderr: {stderr}, stdout: {stdout}");
    assert_eq!(parse(&stdout)["chapters"].as_array().map(Vec::len), Some(2));
}

#[tokio::test]
async fn an_explicit_selection_reuses_a_legacy_job_for_a_same_named_source() {
    let dir = test_dir("legacy-explicit-selection");
    let mut routes = HashMap::new();
    routes.insert("/cover.jpg".to_owned(), b"GIF89acover".to_vec());
    routes.insert("/page-1.bin".to_owned(), PNG.to_vec());
    let (base, server) = image_server(routes, None).await;
    let mut first = Spec::new(0, &base, true);
    let mut second = Spec::new(1, &base, true);
    first.name = "Same Source".to_owned();
    second.name = first.name.clone();
    let specs = vec![first, second.clone()];
    seed(dir.path(), &specs);
    let legacy_id = {
        let store = Store::open(dir.path().join("zxcp.sqlite3")).expect("open database");
        store
            .insert_job(&second.chapter_url, &second.series_url, &second.name)
            .expect("queue the legacy job")
    };
    let output = dir.path().join("out");
    let (code, stdout, stderr) = run(
        url_run(dir.path(), &output, &second.chapter_url, &second.source_id),
        factory(&base, specs, None),
    )
    .await;
    server.abort();

    assert_eq!(code, 0, "stderr: {stderr}, stdout: {stdout}");
    let data = parse(&stdout);
    assert_eq!(data["chapterUrl"], second.chapter_url, "data: {data}");
    assert_eq!(data["job"], legacy_id, "the legacy job was not reused");
    let store = Store::open(dir.path().join("zxcp.sqlite3")).expect("reopen database");
    assert!(
        store
            .find_unfinished_jobs()
            .expect("unfinished jobs")
            .is_empty(),
        "the selected chapter stayed unfinished"
    );
}

#[tokio::test]
async fn a_queued_legacy_job_with_an_ambiguous_name_fails_without_a_selection() {
    let dir = test_dir("legacy-ambiguous-name");
    let (base, server) = image_server(HashMap::new(), None).await;
    let mut first = Spec::new(0, &base, true);
    let mut second = Spec::new(1, &base, true);
    first.name = "Same Source".to_owned();
    second.name = first.name.clone();
    let specs = vec![first, second.clone()];
    seed(dir.path(), &specs);
    {
        let store = Store::open(dir.path().join("zxcp.sqlite3")).expect("open database");
        store
            .insert_job(&second.chapter_url, &second.series_url, &second.name)
            .expect("queue the legacy job");
    }
    let output = dir.path().join("out");
    let (code, stdout, stderr) =
        run(queue_run(dir.path(), &output), factory(&base, specs, None)).await;
    server.abort();

    assert_eq!(code, 1, "stderr: {stderr}, stdout: {stdout}");
    let data = parse(&stdout);
    assert_eq!(data["ok"], false, "data: {data}");
    let failed = data["details"]["failed"].as_array().expect("failed items");
    assert_eq!(failed.len(), 1, "data: {data}");
    assert_eq!(failed[0]["chapterUrl"], second.chapter_url, "data: {data}");
    assert_eq!(
        failed[0]["message"], "no source is available for Same Source",
        "data: {data}"
    );
    let store = Store::open(dir.path().join("zxcp.sqlite3")).expect("reopen database");
    let unfinished = store.find_unfinished_jobs().expect("unfinished jobs");
    assert_eq!(
        unfinished.len(),
        1,
        "the ambiguous job must not be consumed"
    );
    assert_eq!(
        unfinished[0].source_id, None,
        "no source may be silently adopted for the ambiguous job"
    );
}

#[tokio::test]
async fn a_package_qualified_queued_run_does_not_adopt_an_ambiguous_legacy_job() {
    let dir = test_dir("legacy-ambiguous-qualified");
    let mut routes = HashMap::new();
    routes.insert("/cover.jpg".to_owned(), b"GIF89acover".to_vec());
    routes.insert("/page-0.bin".to_owned(), PNG.to_vec());
    routes.insert("/page-1.bin".to_owned(), PNG.to_vec());
    let (base, server) = image_server(routes, None).await;
    let mut first = Spec::new(0, &base, true);
    let mut second = Spec::new(1, &base, true);
    first.name = "Same Source".to_owned();
    second.name = first.name.clone();
    let specs = vec![first, second.clone()];
    seed(dir.path(), &specs);
    {
        let store = Store::open(dir.path().join("zxcp.sqlite3")).expect("open database");
        store
            .insert_job(&second.chapter_url, &second.series_url, &second.name)
            .expect("queue the legacy job");
    }
    let output = dir.path().join("out");
    let mut cli = queue_run(dir.path(), &output);
    if let Command::Download { source, .. } = &mut cli.command {
        *source = Some("dev.example.source2:201".to_owned());
    }
    let (code, stdout, stderr) = run(cli, factory(&base, specs, None)).await;
    server.abort();

    assert_eq!(code, 0, "stderr: {stderr}, stdout: {stdout}");
    let data = parse(&stdout);
    assert_eq!(data["ok"], true, "data: {data}");
    assert_eq!(
        data["chapters"],
        json!([]),
        "the ambiguous legacy job must not run: {data}"
    );
    let store = Store::open(dir.path().join("zxcp.sqlite3")).expect("reopen database");
    let unfinished = store.find_unfinished_jobs().expect("unfinished jobs");
    assert_eq!(
        unfinished.len(),
        1,
        "the ambiguous job must stay queued, not run through the qualified package"
    );
    assert_eq!(
        unfinished[0].source_id, None,
        "no source may be silently adopted for the ambiguous job"
    );
    assert_eq!(
        unfinished[0].jar_path, None,
        "no artifact may be silently adopted for the ambiguous job"
    );
}

#[tokio::test]
async fn a_package_qualified_queued_run_does_not_adopt_a_legacy_job_when_a_namesake_listing_fails()
{
    let dir = test_dir("legacy-ambiguous-qualified-listing-fails");
    let mut routes = HashMap::new();
    routes.insert("/cover.jpg".to_owned(), b"GIF89acover".to_vec());
    routes.insert("/page-0.bin".to_owned(), PNG.to_vec());
    routes.insert("/page-1.bin".to_owned(), PNG.to_vec());
    let (base, server) = image_server(routes, None).await;
    let mut first = Spec::new(0, &base, true);
    let mut second = Spec::new(1, &base, true);
    first.name = "Same Source".to_owned();
    second.name = first.name.clone();
    let specs = vec![first, second.clone()];
    seed(dir.path(), &specs);
    {
        let store = Store::open(dir.path().join("zxcp.sqlite3")).expect("open database");
        store
            .insert_job(&second.chapter_url, &second.series_url, &second.name)
            .expect("queue the legacy job");
    }
    let namesake_jar = specs[0].jar_path.clone();
    let soft_failing_factory = factory(&base, specs, Some(namesake_jar));
    let output = dir.path().join("out");
    let mut cli = queue_run(dir.path(), &output);
    if let Command::Download { source, .. } = &mut cli.command {
        *source = Some("dev.example.source2:201".to_owned());
    }
    let (code, stdout, stderr) = run(cli, soft_failing_factory).await;
    server.abort();

    assert!(
        stderr.contains("cannot list sources for dev.example.source1"),
        "the namesake listing failure must be reported: {stderr}"
    );
    assert_eq!(code, 0, "stderr: {stderr}, stdout: {stdout}");
    let data = parse(&stdout);
    assert_eq!(data["ok"], true, "data: {data}");
    assert_eq!(
        data["chapters"],
        json!([]),
        "the legacy job must not run against an incomplete catalog: {data}"
    );
    let store = Store::open(dir.path().join("zxcp.sqlite3")).expect("reopen database");
    let unfinished = store.find_unfinished_jobs().expect("unfinished jobs");
    assert_eq!(
        unfinished.len(),
        1,
        "the ambiguous job must stay queued, not run through the qualified package"
    );
    assert_eq!(
        unfinished[0].source_id, None,
        "no source may be silently adopted for the ambiguous job"
    );
    assert_eq!(
        unfinished[0].jar_path, None,
        "no artifact may be silently adopted for the ambiguous job"
    );
}

#[tokio::test]
async fn an_unqualified_queued_run_does_not_adopt_a_legacy_job_when_a_namesake_listing_fails() {
    let dir = test_dir("legacy-ambiguous-unqualified-listing-fails");
    let mut routes = HashMap::new();
    routes.insert("/cover.jpg".to_owned(), b"GIF89acover".to_vec());
    routes.insert("/page-0.bin".to_owned(), PNG.to_vec());
    routes.insert("/page-1.bin".to_owned(), PNG.to_vec());
    let (base, server) = image_server(routes, None).await;
    let mut first = Spec::new(0, &base, true);
    let mut second = Spec::new(1, &base, true);
    first.name = "Same Source".to_owned();
    second.name = first.name.clone();
    let specs = vec![first, second.clone()];
    seed(dir.path(), &specs);
    {
        let store = Store::open(dir.path().join("zxcp.sqlite3")).expect("open database");
        store
            .insert_job(&second.chapter_url, &second.series_url, &second.name)
            .expect("queue the legacy job");
    }
    let namesake_jar = specs[0].jar_path.clone();
    let soft_failing_factory = factory(&base, specs, Some(namesake_jar));
    let output = dir.path().join("out");
    let (code, stdout, stderr) = run(queue_run(dir.path(), &output), soft_failing_factory).await;
    server.abort();

    assert!(
        stderr.contains("cannot list sources for dev.example.source1"),
        "the namesake listing failure must be reported: {stderr}"
    );
    assert_eq!(code, 1, "stderr: {stderr}, stdout: {stdout}");
    let data = parse(&stdout);
    assert_eq!(data["ok"], false, "data: {data}");
    let failed = data["details"]["failed"].as_array().expect("failed items");
    assert_eq!(failed.len(), 1, "data: {data}");
    assert_eq!(failed[0]["chapterUrl"], second.chapter_url, "data: {data}");
    assert_eq!(
        failed[0]["message"], "no source is available for Same Source",
        "data: {data}"
    );
    let store = Store::open(dir.path().join("zxcp.sqlite3")).expect("open database");
    let unfinished = store.find_unfinished_jobs().expect("unfinished jobs");
    assert_eq!(
        unfinished.len(),
        1,
        "the ambiguous job must stay queued, not run against an incomplete catalog"
    );
    assert_eq!(
        unfinished[0].source_id, None,
        "no source may be silently adopted for the ambiguous job"
    );
    assert_eq!(
        unfinished[0].jar_path, None,
        "no artifact may be silently adopted for the ambiguous job"
    );
}

#[tokio::test]
async fn a_direct_run_does_not_adopt_a_source_when_a_namesake_listing_fails() {
    let dir = test_dir("direct-ambiguous-listing-fails");
    let mut routes = HashMap::new();
    routes.insert("/cover.jpg".to_owned(), b"GIF89acover".to_vec());
    routes.insert("/page-0.bin".to_owned(), PNG.to_vec());
    routes.insert("/page-1.bin".to_owned(), PNG.to_vec());
    let (base, server) = image_server(routes, None).await;
    let mut first = Spec::new(0, &base, true);
    let mut second = Spec::new(1, &base, true);
    first.name = "Same Source".to_owned();
    second.name = first.name.clone();
    let specs = vec![first, second.clone()];
    seed(dir.path(), &specs);
    let namesake_jar = specs[0].jar_path.clone();
    let soft_failing_factory = factory(&base, specs, Some(namesake_jar));
    let output = dir.path().join("out");
    let (code, stdout, stderr) = run(
        url_run(dir.path(), &output, &second.chapter_url, &second.source_id),
        soft_failing_factory,
    )
    .await;
    server.abort();

    assert!(
        stderr.contains("cannot list sources for dev.example.source1"),
        "the namesake listing failure must be reported: {stderr}"
    );
    assert_eq!(code, 1, "stderr: {stderr}, stdout: {stdout}");
    let data = parse(&stdout);
    assert_eq!(data["ok"], false, "data: {data}");
    assert_eq!(data["code"], "error", "data: {data}");
    assert!(
        data["message"]
            .as_str()
            .is_some_and(|message| message.contains("source is ambiguous")
                && message.contains("dev.example.source2:201")),
        "the single visible source must not be adopted from an incomplete catalog: {data}"
    );
    let store = Store::open(dir.path().join("zxcp.sqlite3")).expect("open database");
    assert!(
        store
            .find_unfinished_jobs()
            .expect("unfinished jobs")
            .is_empty(),
        "no job may be enqueued against an incomplete catalog"
    );
}

#[tokio::test]
async fn a_package_qualified_queued_run_runs_a_partially_identified_job_by_its_recorded_source_id()
{
    let dir = test_dir("legacy-partial-qualified");
    let mut routes = HashMap::new();
    routes.insert("/cover.jpg".to_owned(), b"GIF89acover".to_vec());
    routes.insert("/page-0.bin".to_owned(), PNG.to_vec());
    routes.insert(
        "/page-1.bin".to_owned(),
        b"\x89PNG\r\n\x1a\nrecorded-source-page".to_vec(),
    );
    let (base, server) = image_server(routes, None).await;
    let mut first = Spec::new(0, &base, true);
    let mut second = Spec::new(1, &base, true);
    first.name = "Same Source".to_owned();
    second.name = first.name.clone();
    let specs = vec![first, second.clone()];
    seed(dir.path(), &specs);
    let job_id = {
        let store = Store::open(dir.path().join("zxcp.sqlite3")).expect("open database");
        store
            .insert_job_with_source(
                &second.chapter_url,
                &second.series_url,
                &second.name,
                Some(&second.source_id),
                None,
            )
            .expect("queue the partially identified job")
    };
    let output = dir.path().join("out");
    let mut cli = queue_run(dir.path(), &output);
    if let Command::Download { source, .. } = &mut cli.command {
        *source = Some("dev.example.source2:201".to_owned());
    }
    let strict_specs = specs.clone();
    let strict_base = base.clone();
    let strict_factory = respond::responding_with(
        Arc::new(move |method, message| {
            let jar = message["params"]["jarPath"].as_str().unwrap_or_default();
            let url = message["params"]["url"].as_str().unwrap_or_default();
            let source_id = message["params"]["sourceId"].as_str().unwrap_or_default();
            let expected = &strict_specs[1];
            let identity_ok = jar.ends_with(&expected.jar_path) && source_id == expected.source_id;
            let spec = strict_specs.iter().find(|candidate| {
                jar.ends_with(&candidate.jar_path)
                    || url == candidate.series_url
                    || url == candidate.chapter_url
            });
            match (method, spec) {
                ("source.list", Some(spec)) => Some(Reply::Result(json!({
                    "sources": [{"id": spec.source_id, "name": spec.name, "language": "en"}]
                }))),
                ("getMangaUpdate" | "getPageList", _) if !identity_ok => Some(Reply::Error {
                    code: -32000,
                    message: format!("identity mismatch: sourceId={source_id} jarPath={jar}"),
                }),
                ("getMangaUpdate", Some(spec)) => Some(Reply::Result(details(spec))),
                ("getPageList", Some(_)) if url == expected.chapter_url => Some(Reply::Result(
                    json!([{"index": 0, "url": format!("{strict_base}{}", expected.page_path), "imageUrl": null}]),
                )),
                ("getPageList", Some(_)) => Some(Reply::Result(json!([]))),
                _ => None,
            }
        }),
        None,
    );
    let (code, stdout, stderr) = run(cli, strict_factory).await;
    server.abort();

    assert_eq!(code, 0, "stderr: {stderr}, stdout: {stdout}");
    let data = parse(&stdout);
    assert_eq!(data["ok"], true, "data: {data}");
    // A one-chapter success is the chapter object itself, with no list.
    assert_eq!(
        data["chapterUrl"], second.chapter_url,
        "the job recorded for source2:201 must run under that selection: {data}"
    );
    assert_eq!(data["pages"], 1, "data: {data}");
    let store = Store::open(dir.path().join("zxcp.sqlite3")).expect("reopen database");
    assert!(
        store
            .find_unfinished_jobs()
            .expect("unfinished jobs")
            .is_empty(),
        "the partially identified job must have run"
    );
    let finished = store
        .find_job(job_id)
        .expect("read job")
        .expect("job exists");
    assert_eq!(finished.state, "downloaded", "job: {finished:?}");
    assert_eq!(
        finished.source_id.as_deref(),
        Some(second.source_id.as_str()),
        "the recorded source must handle the job"
    );
    // The archived bytes prove the second source's JAR served this page.
    use std::io::Read as _;

    let cbz = fs::File::open(data["path"].as_str().expect("archive path"))
        .expect("open downloaded archive");
    let mut archive = ZipArchive::new(cbz).expect("read downloaded archive");
    let pages: Vec<Vec<u8>> = (0..archive.len())
        .map(|index| {
            let mut bytes = Vec::new();
            archive
                .by_index(index)
                .expect("archive entry")
                .read_to_end(&mut bytes)
                .expect("read archive entry");
            bytes
        })
        .collect();
    assert!(
        pages
            .iter()
            .any(|page| page == b"\x89PNG\r\n\x1a\nrecorded-source-page"),
        "the recorded source's JAR must handle the chapter: {pages:?}"
    );
}

#[tokio::test]
async fn an_id_only_job_is_not_dispatched_when_a_namesake_listing_fails() {
    let dir = test_dir("partial-id-incomplete-catalog");
    let mut routes = HashMap::new();
    routes.insert("/cover.jpg".to_owned(), b"GIF89acover".to_vec());
    routes.insert("/page-0.bin".to_owned(), PNG.to_vec());
    routes.insert("/page-1.bin".to_owned(), PNG.to_vec());
    let (base, server) = image_server(routes, None).await;
    let mut first = Spec::new(0, &base, true);
    let second = Spec::new(1, &base, true);
    first.source_id = second.source_id.clone();
    let specs = vec![first, second.clone()];
    seed(dir.path(), &specs);
    let job_id = {
        let store = Store::open(dir.path().join("zxcp.sqlite3")).expect("open database");
        store
            .insert_job_with_source(
                &second.chapter_url,
                &second.series_url,
                &second.name,
                Some(&second.source_id),
                None,
            )
            .expect("queue the id-only job")
    };
    let failing_jar = specs[1].jar_path.clone();
    let output = dir.path().join("out");
    let (code, stdout, stderr) = run(
        queue_run(dir.path(), &output),
        factory(&base, specs, Some(failing_jar)),
    )
    .await;
    server.abort();

    assert_eq!(code, 1, "stderr: {stderr}, stdout: {stdout}");
    let data = parse(&stdout);
    let failed = data["details"]["failed"].as_array().expect("failed items");
    assert_eq!(failed.len(), 1, "data: {data}");
    assert_eq!(
        failed[0]["message"],
        format!("no source is available for {}", second.name),
        "data: {data}"
    );
    let store = Store::open(dir.path().join("zxcp.sqlite3")).expect("reopen database");
    let recorded = store
        .find_job(job_id)
        .expect("read job")
        .expect("job exists");
    assert_eq!(recorded.state, "error", "job: {recorded:?}");
    assert_eq!(
        recorded.error.as_deref(),
        Some(format!("no source is available for {}", second.name).as_str()),
        "job: {recorded:?}"
    );
    assert_eq!(
        recorded.source_id.as_deref(),
        Some(second.source_id.as_str()),
        "job: {recorded:?}"
    );
}

#[tokio::test]
async fn a_package_qualified_queued_run_does_not_run_a_job_recorded_for_a_different_source() {
    let dir = test_dir("legacy-partial-qualified-mismatch");
    let mut routes = HashMap::new();
    routes.insert("/cover.jpg".to_owned(), b"GIF89acover".to_vec());
    routes.insert("/page-0.bin".to_owned(), PNG.to_vec());
    routes.insert("/page-1.bin".to_owned(), PNG.to_vec());
    let (base, server) = image_server(routes, None).await;
    let mut first = Spec::new(0, &base, true);
    let mut second = Spec::new(1, &base, true);
    first.name = "Same Source".to_owned();
    second.name = first.name.clone();
    let specs = vec![first.clone(), second.clone()];
    seed(dir.path(), &specs);
    let job_id = {
        let store = Store::open(dir.path().join("zxcp.sqlite3")).expect("open database");
        store
            .insert_job_with_source(
                &second.chapter_url,
                &second.series_url,
                &second.name,
                Some(&first.source_id),
                None,
            )
            .expect("queue the mismatched job")
    };
    let output = dir.path().join("out");
    let mut cli = queue_run(dir.path(), &output);
    if let Command::Download { source, .. } = &mut cli.command {
        *source = Some("dev.example.source2:201".to_owned());
    }
    let (code, stdout, stderr) = run(cli, factory(&base, specs, None)).await;
    server.abort();

    assert_eq!(code, 0, "stderr: {stderr}, stdout: {stdout}");
    let data = parse(&stdout);
    assert_eq!(data["ok"], true, "data: {data}");
    assert_eq!(
        data["chapters"],
        json!([]),
        "a job recorded for a different source must not run: {data}"
    );
    let store = Store::open(dir.path().join("zxcp.sqlite3")).expect("reopen database");
    let seeded = store
        .find_job(job_id)
        .expect("read job")
        .expect("job exists");
    assert_eq!(seeded.state, "queued", "job: {seeded:?}");
    assert_eq!(seeded.attempts, 0, "job: {seeded:?}");
    assert_eq!(seeded.error, None, "job: {seeded:?}");
    let unfinished = store.find_unfinished_jobs().expect("unfinished jobs");
    assert_eq!(unfinished.len(), 1, "the mismatched job must stay queued");
    assert_eq!(unfinished[0].chapter_url, second.chapter_url);
    assert_eq!(
        unfinished[0].source_id.as_deref(),
        Some(first.source_id.as_str()),
        "the recorded identity must be left unchanged"
    );
    assert_eq!(
        unfinished[0].jar_path, None,
        "no artifact may be silently adopted for the mismatched job"
    );
}

#[tokio::test]
async fn a_package_qualified_queued_run_runs_a_stable_job_beside_an_ambiguous_legacy_job() {
    let dir = test_dir("legacy-mixed-qualified");
    let mut routes = HashMap::new();
    routes.insert("/cover.jpg".to_owned(), b"GIF89acover".to_vec());
    routes.insert("/page-0.bin".to_owned(), PNG.to_vec());
    routes.insert("/page-1.bin".to_owned(), PNG.to_vec());
    let (base, server) = image_server(routes, None).await;
    let mut first = Spec::new(0, &base, true);
    let mut second = Spec::new(1, &base, true);
    first.name = "Same Source".to_owned();
    second.name = first.name.clone();
    let specs = vec![first, second.clone()];
    seed(dir.path(), &specs);
    {
        let store = Store::open(dir.path().join("zxcp.sqlite3")).expect("open database");
        let jar = dir
            .path()
            .join(&second.jar_path)
            .to_string_lossy()
            .into_owned();
        store
            .insert_job_with_source(
                &second.chapter_url,
                &second.series_url,
                &second.name,
                Some(&second.source_id),
                Some(&jar),
            )
            .expect("queue the stable job");
        store
            .insert_job(&second.chapter_url, &second.series_url, &second.name)
            .expect("queue the legacy job");
    }
    let output = dir.path().join("out");
    let mut cli = queue_run(dir.path(), &output);
    if let Command::Download { source, .. } = &mut cli.command {
        *source = Some("dev.example.source2:201".to_owned());
    }
    let (code, stdout, stderr) = run(cli, factory(&base, specs, None)).await;
    server.abort();

    assert_eq!(code, 0, "stderr: {stderr}, stdout: {stdout}");
    let data = parse(&stdout);
    assert_eq!(data["ok"], true, "data: {data}");
    assert_eq!(
        data["chapterUrl"], second.chapter_url,
        "the stable job must run: {data}"
    );
    let store = Store::open(dir.path().join("zxcp.sqlite3")).expect("reopen database");
    let unfinished = store.find_unfinished_jobs().expect("unfinished jobs");
    assert_eq!(
        unfinished.len(),
        1,
        "the ambiguous legacy job must stay queued beside the stable job"
    );
    assert_eq!(unfinished[0].chapter_url, second.chapter_url);
    assert_eq!(
        unfinished[0].source_id, None,
        "no source may be silently adopted for the ambiguous job"
    );
    assert_eq!(
        unfinished[0].jar_path, None,
        "no artifact may be silently adopted for the ambiguous job"
    );
}

#[tokio::test]
async fn a_selector_on_a_queued_run_downloads_only_matching_jobs() {
    let dir = test_dir("queued-selector");
    let mut routes = HashMap::new();
    routes.insert("/cover.jpg".to_owned(), b"GIF89acover".to_vec());
    for index in 0..2 {
        routes.insert(format!("/page-{index}.bin"), PNG.to_vec());
    }
    let (base, server) = image_server(routes, None).await;
    let specs: Vec<_> = (0..2).map(|index| Spec::new(index, &base, true)).collect();
    seed(dir.path(), &specs);
    {
        let store = Store::open(dir.path().join("zxcp.sqlite3")).expect("open database");
        for spec in &specs {
            store
                .insert_job(&spec.chapter_url, &spec.series_url, &spec.name)
                .expect("queue chapter");
        }
    }
    let output = dir.path().join("out");
    let mut cli = queue_run(dir.path(), &output);
    if let Command::Download { source, .. } = &mut cli.command {
        *source = Some("dev.example.source2:201".to_owned());
    }
    let (code, stdout, stderr) = run(cli, factory(&base, specs.clone(), None)).await;
    server.abort();

    assert_eq!(code, 0, "stderr: {stderr}, stdout: {stdout}");
    let data = parse(&stdout);
    // A one-chapter success is the chapter object itself, with no list.
    assert_eq!(data["chapterUrl"], specs[1].chapter_url, "data: {data}");
    assert!(data["chapters"].is_null(), "second job also ran: {data}");
    let store = Store::open(dir.path().join("zxcp.sqlite3")).expect("reopen database");
    let unfinished = store.find_unfinished_jobs().expect("unfinished jobs");
    assert_eq!(unfinished.len(), 1, "the other source job must stay queued");
    assert_eq!(unfinished[0].chapter_url, specs[0].chapter_url);
}

#[tokio::test]
async fn a_selector_matching_no_queued_source_is_a_usage_error() {
    let dir = test_dir("queued-selector-missing");
    let (base, server) = image_server(HashMap::new(), None).await;
    let specs: Vec<_> = (0..2).map(|index| Spec::new(index, &base, true)).collect();
    seed(dir.path(), &specs);
    {
        let store = Store::open(dir.path().join("zxcp.sqlite3")).expect("open database");
        for spec in &specs {
            store
                .insert_job(&spec.chapter_url, &spec.series_url, &spec.name)
                .expect("queue chapter");
        }
    }
    let output = dir.path().join("out");
    let mut cli = queue_run(dir.path(), &output);
    if let Command::Download { source, .. } = &mut cli.command {
        *source = Some("missing".to_owned());
    }
    let (code, stdout, stderr) = run(cli, factory(&base, specs, None)).await;
    server.abort();

    assert_eq!(code, 2, "stderr: {stderr}, stdout: {stdout}");
    assert_eq!(parse(&stdout)["code"], "usage");
    let store = Store::open(dir.path().join("zxcp.sqlite3")).expect("reopen database");
    assert_eq!(
        store.find_unfinished_jobs().expect("unfinished jobs").len(),
        2,
        "no job may run for an unmatched selector"
    );
}

#[tokio::test]
async fn retry_delays_are_validated_and_configurable() {
    assert_eq!(
        parse_retry_delays("1,2,3").expect("valid schedule"),
        [
            Duration::from_secs(1),
            Duration::from_secs(2),
            Duration::from_secs(3)
        ]
    );
    for invalid in ["", "0", "2,x", "1,,2", "-1"] {
        assert!(
            parse_retry_delays(invalid).is_err(),
            "{invalid} should be refused"
        );
    }

    let dir = test_dir("invalid-delays");
    let (code, stdout, _) = run(
        queue_run_with_delays(dir.path(), &dir.path().join("out"), "0"),
        respond::responding_factory(vec![], None),
    )
    .await;
    assert_eq!(code, 2);
    assert_eq!(parse(&stdout)["code"], "usage");
}

#[tokio::test]
async fn a_custom_retry_schedule_is_passed_to_the_pipeline() {
    let dir = test_dir("custom-delays");
    let calls = Arc::new(AtomicUsize::new(0));
    let (base, server) = image_server_with_counter(
        HashMap::from([
            ("/cover.jpg".to_owned(), b"GIF89acover".to_vec()),
            ("/page-0.bin".to_owned(), PNG.to_vec()),
        ]),
        Arc::clone(&calls),
        "/page-0.bin".to_owned(),
        2,
    )
    .await;
    let spec = Spec::new(0, &base, true);
    seed(dir.path(), std::slice::from_ref(&spec));
    {
        let store = Store::open(dir.path().join("zxcp.sqlite3")).expect("open database");
        store
            .insert_job(&spec.chapter_url, &spec.series_url, &spec.name)
            .expect("queue chapter");
    }
    let output = dir.path().join("out");
    // One retry delay means exactly two attempts. Ignoring the schedule
    // would stop after one attempt; the default schedule would reach a
    // third attempt and succeed.
    let (code, stdout, stderr) = run(
        queue_run_with_delays(dir.path(), &output, "1"),
        factory(&base, vec![spec], None),
    )
    .await;
    server.abort();

    assert_eq!(code, 1, "stderr: {stderr}, stdout: {stdout}");
    assert_eq!(calls.load(Ordering::SeqCst), 2, "page attempts");
    let data = parse(&stdout);
    assert_eq!(data["code"], "error");
    assert_eq!(data["details"]["failed"].as_array().map(Vec::len), Some(1));
}

fn url_run(data_dir: &Path, output: &Path, url: &str, source: &str) -> Cli {
    Cli {
        json: true,
        yes: false,
        data_dir: Some(data_dir.to_path_buf()),
        quiet: false,
        verbose: 0,
        no_color: false,
        no_progress: false,
        config: None,
        command: Command::Download {
            url: Some(url.to_owned()),
            source: Some(source.to_owned()),
            output: Some(output.to_path_buf()),
            padding_width: 3,
            retry_delays: "2,4,8".to_owned(),
        },
    }
}

#[tokio::test]
async fn a_rerun_reuses_the_staging_left_by_a_finished_job() {
    let dir = test_dir("finished-staging");
    let calls = Arc::new(AtomicUsize::new(0));
    let mut routes = HashMap::new();
    routes.insert("/cover.jpg".to_owned(), b"GIF89acover".to_vec());
    routes.insert("/page-0.bin".to_owned(), PNG.to_vec());
    let (base, server) =
        image_server_with_counter(routes, Arc::clone(&calls), "/page-0.bin".to_owned(), 0).await;
    let spec = Spec::new(0, &base, true);
    let jar = dir
        .path()
        .join(&spec.jar_path)
        .to_string_lossy()
        .into_owned();
    seed(dir.path(), std::slice::from_ref(&spec));
    let series = dir
        .path()
        .join("out")
        .join(spec.name.clone())
        .join("Series Source 1");
    let staging = series.join(".staging");
    fs::create_dir_all(&staging).expect("create staging directory");
    fs::write(staging.join("001.png"), PNG).expect("write staged page");
    seed_staging_owner(&staging, &spec);
    seed_staging_manifest(&staging, &spec, &base);
    {
        let store = Store::open(dir.path().join("zxcp.sqlite3")).expect("open database");
        let id = store
            .insert_job_with_source(
                &spec.chapter_url,
                &spec.series_url,
                &spec.name,
                Some(&spec.source_id),
                Some(&jar),
            )
            .expect("queue first job");
        let token = store
            .mark_job_downloading(id, &staging.to_string_lossy())
            .expect("start first job");
        store
            .finish_job_claimed(id, &token, &staging.to_string_lossy(), 1, 1)
            .expect("finish first job without cleanup");
    }

    let output = dir.path().join("out");
    let (code, stdout, stderr) = run(
        url_run(dir.path(), &output, &spec.chapter_url, &spec.source_id),
        factory(&base, vec![spec], None),
    )
    .await;
    server.abort();

    assert_eq!(code, 0, "stderr: {stderr}, stdout: {stdout}");
    assert_eq!(calls.load(Ordering::SeqCst), 0, "staged page was refetched");
    assert!(!staging.exists());
    assert_eq!(parse(&stdout)["pages"], 1);
    assert_eq!(request_counts(&series), 0);
}

#[cfg(unix)]
#[tokio::test]
async fn an_existing_cover_link_keeps_its_name() {
    let dir = test_dir("cover-link");
    let (base, server) = image_server(
        HashMap::from([
            ("/cover.jpg".to_owned(), b"GIF89acover".to_vec()),
            ("/page-0.bin".to_owned(), PNG.to_vec()),
        ]),
        None,
    )
    .await;
    let spec = Spec::new(0, &base, true);
    seed(dir.path(), std::slice::from_ref(&spec));
    let series = dir
        .path()
        .join("out")
        .join(spec.name.clone())
        .join("Series Source 1");
    fs::create_dir_all(&series).expect("create series directory");
    let cover = series.join("cover.gif");
    symlink("/proc/self/no-such-target", &cover).expect("create broken cover link");

    let output = dir.path().join("out");
    let (code, stdout, stderr) = run(
        url_run(dir.path(), &output, &spec.chapter_url, &spec.source_id),
        factory(&base, vec![spec], None),
    )
    .await;
    server.abort();

    assert_eq!(code, 0, "stderr: {stderr}, stdout: {stdout}");
    let claimed = parse(&stdout)["cover"]
        .as_str()
        .expect("cover path")
        .to_owned();
    assert!(
        claimed.ends_with("cover-2.gif"),
        "existing cover name was taken over: {claimed}"
    );
    assert!(cover.is_symlink(), "existing cover link was replaced");
    let archives: Vec<_> = fs::read_dir(&series)
        .expect("read series directory")
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| {
            std::path::Path::new(name)
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("cbz"))
        })
        .collect();
    assert_eq!(archives, ["Chapter 002.cbz"]);
}

fn noisy_factory(base: &str, spec: &Spec) -> SpawnTransport {
    let base = base.to_owned();
    let spec = spec.clone();
    Box::new(move || {
        let spec = spec.clone();
        let base = base.clone();
        let (client_side, bridge_side) = tokio::io::duplex(256 * 1024);
        tokio::spawn(async move {
            let (read, mut write) = tokio::io::split(bridge_side);
            let mut lines = BufReader::new(read).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let Ok(message) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                let Some(id) = message.get("id").cloned() else {
                    continue;
                };
                let method = message["method"].as_str().unwrap_or_default();
                if method == "source.list" {
                    for index in 0..40 {
                        let notice = json!({
                            "jsonrpc": "2.0",
                            "method": "progress",
                            "params": {"index": index}
                        });
                        let mut bytes = serde_json::to_vec(&notice).expect("serialize notice");
                        bytes.push(b'\n');
                        let _ = write.write_all(&bytes).await;
                    }
                }
                let result = match method {
                    "initialize" => json!({
                        "protocolVersion": 1,
                        "bridgeVersion": "0.1.0",
                        "extensionLibVersions": [6],
                    }),
                    "source.list" => json!({
                        "sources": [{
                            "id": spec.source_id,
                            "name": spec.name,
                            "language": "en"
                        }]
                    }),
                    "getMangaUpdate" => details(&spec),
                    "getPageList" => json!([{
                        "index": 0,
                        "url": format!("{base}{}", spec.page_path),
                        "imageUrl": null
                    }]),
                    _ => Value::Null,
                };
                let frame = json!({"jsonrpc": "2.0", "id": id, "result": result});
                let mut bytes = serde_json::to_vec(&frame).expect("serialize response");
                bytes.push(b'\n');
                let _ = write.write_all(&bytes).await;
            }
        });
        Box::pin(async move { Ok(Box::new(client_side) as zxcp_bridge::BoxedTransport) })
    })
}

#[tokio::test]
async fn notices_emitted_during_source_discovery_reach_stderr() {
    let dir = test_dir("early-notices");
    let (base, server) = image_server(
        HashMap::from([
            ("/cover.jpg".to_owned(), b"GIF89acover".to_vec()),
            ("/page-0.bin".to_owned(), PNG.to_vec()),
        ]),
        None,
    )
    .await;
    let spec = Spec::new(0, &base, true);
    seed(dir.path(), std::slice::from_ref(&spec));
    {
        let store = Store::open(dir.path().join("zxcp.sqlite3")).expect("open database");
        store
            .insert_job(&spec.chapter_url, &spec.series_url, &spec.name)
            .expect("queue chapter");
    }
    let output = dir.path().join("out");
    let (code, stdout, stderr) =
        run(queue_run(dir.path(), &output), noisy_factory(&base, &spec)).await;
    server.abort();

    assert_eq!(code, 0, "stderr: {stderr}, stdout: {stdout}");
    assert_eq!(
        stderr.matches("\"method\":\"progress\"").count(),
        40,
        "stderr: {stderr}"
    );
}

#[expect(
    clippy::too_many_lines,
    reason = "gated-server setup, queueing, and grouping assertions form one rename scenario"
)]
#[tokio::test]
async fn a_source_rename_between_queue_and_run_keeps_one_group() {
    let dir = test_dir("renamed-source");
    let (seen_tx, mut seen_rx) = mpsc::unbounded_channel();
    let release = Arc::new(Notify::new());
    let (base, server) = image_server_with_gate(
        HashMap::from([
            ("/cover.jpg".to_owned(), b"GIF89acover".to_vec()),
            ("/page-0.bin".to_owned(), PNG.to_vec()),
        ]),
        PageGate {
            seen: seen_tx,
            release: Arc::clone(&release),
            first: Arc::new(AtomicBool::new(true)),
        },
    )
    .await;
    let spec = Spec::new(0, &base, true);
    let queued_name = spec.name.clone();
    let catalog_name = "Renamed Source".to_owned();
    let second_chapter = format!("{}/2", spec.series_url);
    let jar = dir
        .path()
        .join(&spec.jar_path)
        .to_string_lossy()
        .into_owned();
    seed(dir.path(), std::slice::from_ref(&spec));
    {
        let store = Store::open(dir.path().join("zxcp.sqlite3")).expect("open database");
        store
            .insert_job_with_source(
                &spec.chapter_url,
                &spec.series_url,
                &queued_name,
                Some(&spec.source_id),
                Some(&jar),
            )
            .expect("queue first chapter");
        store
            .insert_job_with_source(
                &second_chapter,
                &spec.series_url,
                &queued_name,
                Some(&spec.source_id),
                Some(&jar),
            )
            .expect("queue second chapter");
    }

    let (resolved_tx, mut resolved_rx) = mpsc::unbounded_channel::<String>();
    let mut info = details(&spec);
    info["chapters"]
        .as_array_mut()
        .expect("chapters")
        .push(json!({
            "url": second_chapter,
            "name": "Chapter 3",
            "chapterNumber": 3.0,
            "scanlator": "Scanner",
            "dateUpload": 1_700_000_200_000_i64
        }));
    let factory_spec = spec.clone();
    let factory_catalog_name = catalog_name.clone();
    let factory_base = base.clone();
    let factory = respond::responding_with(
        Arc::new(move |method, message| {
            let url = message["params"]["url"].as_str().unwrap_or_default();
            if method == "getMangaUpdate" {
                let _ = resolved_tx.send(url.to_owned());
            }
            match method {
                "source.list" => Some(Reply::Result(json!({
                    "sources": [{
                        "id": factory_spec.source_id,
                        "name": factory_catalog_name,
                        "language": "en"
                    }]
                }))),
                "getMangaUpdate" => Some(Reply::Result(info.clone())),
                "getPageList" => Some(Reply::Result(json!([{
                    "index": 0,
                    "url": format!("{factory_base}{}", factory_spec.page_path),
                    "imageUrl": null
                }]))),
                _ => None,
            }
        }),
        None,
    );

    let output = dir.path().join("out");
    let task = run(queue_run(dir.path(), &output), factory);
    tokio::pin!(task);
    tokio::select! {
        result = &mut task => panic!("download finished before the first page request: {result:?}"),
        seen = seen_rx.recv() => { seen.expect("page request"); }
    }
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(10), resolved_rx.recv())
            .await
            .expect("resolution arrives within 10s")
            .expect("first resolution"),
        spec.series_url
    );
    assert!(
        resolved_rx.try_recv().is_err(),
        "the renamed source started a second chapter while the first was active"
    );

    release.notify_one();
    let (code, stdout, stderr) = task.await;
    server.abort();

    assert_eq!(code, 0, "stderr: {stderr}, stdout: {stdout}");
    let data = parse(&stdout);
    let chapters = data["chapters"].as_array().expect("chapters");
    assert_eq!(chapters.len(), 2);
    assert_eq!(chapters[0]["source"], queued_name);
    assert_eq!(chapters[1]["source"], queued_name);
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(10), resolved_rx.recv())
            .await
            .expect("resolution arrives within 10s")
            .expect("second resolution"),
        spec.series_url
    );
}

/// Installs one extension whose single JAR lists every given source, as a
/// real multi-source package does. Returns the recorded JAR path.
fn seed_shared_jar(data_dir: &Path) -> String {
    let jar = data_dir.join("shared.jar");
    fs::write(&jar, b"fixture artifact").expect("write fixture artifact");
    let jar_text = jar.to_string_lossy().into_owned();
    let mut store = Store::open(data_dir.join("zxcp.sqlite3")).expect("open database");
    store
        .insert_installed(&InstalledExtension {
            package: "dev.example.shared".to_owned(),
            version_code: 106_001,
            version_name: "1.6.1".to_owned(),
            jar_path: jar_text.clone(),
            signer_fingerprint: FINGERPRINT.to_owned(),
            extension_lib: "1.6".to_owned(),
            origin_index_url: None,
        })
        .expect("store installed extension");
    let repository = Repository {
        name: "Repository 1".to_owned(),
        index_url: "https://repo.test/0/index.pb".to_owned(),
        badge: String::new(),
        website: String::new(),
        signing_key: FINGERPRINT.to_owned(),
    };
    let extension = ExtensionRecord {
        package: "dev.example.shared".to_owned(),
        name: "Extension 1".to_owned(),
        version_code: 106_001,
        version_name: "1.6.1".to_owned(),
        extension_lib: "1.6".to_owned(),
        jar_url: Some("https://repo.test/0/extension.jar".to_owned()),
    };
    store
        .add_repository_with_extensions(&repository, &[] as &[SourceRecord], &[extension])
        .expect("store index extension");
    jar_text
}

/// Bridge for every source of the shared JAR; answers only for the owning
/// `sourceId`, so wrong-source jobs fail instead of borrowing series data.
fn shared_jar_factory(base: &str, specs: Vec<Spec>) -> SpawnTransport {
    let base = base.to_owned();
    respond::responding_with(
        Arc::new(move |method, message| {
            let url = message["params"]["url"].as_str().unwrap_or_default();
            let source_id = message["params"]["sourceId"].as_str().unwrap_or_default();
            let for_url = specs
                .iter()
                .find(|spec| url == spec.series_url || url == spec.chapter_url);
            let owned = for_url.is_some_and(|spec| spec.source_id == source_id);
            match method {
                "source.list" => Some(Reply::Result(json!({
                    "sources": specs.iter().map(|spec| json!({
                        "id": spec.source_id, "name": spec.name, "language": "en"
                    })).collect::<Vec<_>>()
                }))),
                "getMangaUpdate" if owned => Some(Reply::Result(details(
                    for_url.expect("owned source has a URL"),
                ))),
                "getMangaUpdate" => {
                    let mut info = details(for_url.unwrap_or(&specs[0]));
                    info["chapters"] = json!([]);
                    Some(Reply::Result(info))
                }
                "getPageList" if owned && url == for_url.expect("owned source").chapter_url => {
                    let spec = for_url.expect("owned source");
                    Some(Reply::Result(
                        json!([{"index": 0, "url": format!("{base}{}", spec.page_path), "imageUrl": null}]),
                    ))
                }
                "getPageList" => Some(Reply::Result(json!([]))),
                _ => None,
            }
        }),
        None,
    )
}

fn two_jar_factory(base: &str, specs: Vec<Spec>) -> SpawnTransport {
    let base = base.to_owned();
    respond::responding_with(
        Arc::new(move |method, message| {
            let jar = message["params"]["jarPath"].as_str().unwrap_or_default();
            let url = message["params"]["url"].as_str().unwrap_or_default();
            let source_id = message["params"]["sourceId"].as_str().unwrap_or_default();
            let for_url = specs
                .iter()
                .find(|spec| url == spec.series_url || url == spec.chapter_url);
            let owned = for_url.is_some_and(|spec| spec.source_id == source_id);
            match method {
                "source.list" if jar.ends_with("shared.jar") => Some(Reply::Result(json!({
                    "sources": specs.iter().map(|spec| json!({
                        "id": spec.source_id, "name": spec.name, "language": "en"
                    })).collect::<Vec<_>>()
                }))),
                "source.list" if jar.ends_with("other.jar") => Some(Reply::Result(json!({
                    "sources": [{"id": specs[1].source_id, "name": specs[1].name, "language": "en"}]
                }))),
                "getMangaUpdate" | "getPageList" if !jar.ends_with("shared.jar") => {
                    Some(Reply::Error {
                        code: -32000,
                        message: format!("chapter RPC used the wrong JAR: {jar}"),
                    })
                }
                "getMangaUpdate" if owned => Some(Reply::Result(details(
                    for_url.expect("owned source has a URL"),
                ))),
                "getMangaUpdate" => {
                    let mut info = details(for_url.unwrap_or(&specs[0]));
                    info["chapters"] = json!([]);
                    Some(Reply::Result(info))
                }
                "getPageList" if owned && url == for_url.expect("owned source").chapter_url => {
                    let spec = for_url.expect("owned source");
                    Some(Reply::Result(
                        json!([{"index": 0, "url": format!("{base}{}", spec.page_path), "imageUrl": null}]),
                    ))
                }
                "getPageList" => Some(Reply::Result(json!([]))),
                _ => None,
            }
        }),
        None,
    )
}

fn seed_two_jars(data_dir: &Path) -> String {
    let shared = data_dir.join("shared.jar");
    let other = data_dir.join("other.jar");
    fs::write(&shared, b"fixture artifact").expect("write shared fixture artifact");
    fs::write(&other, b"fixture artifact").expect("write other fixture artifact");
    let mut store = Store::open(data_dir.join("zxcp.sqlite3")).expect("open database");
    for (package, jar) in [
        ("dev.example.shared", &shared),
        ("dev.example.other", &other),
    ] {
        store
            .insert_installed(&InstalledExtension {
                package: package.to_owned(),
                version_code: 106_001,
                version_name: "1.6.1".to_owned(),
                jar_path: jar.to_string_lossy().into_owned(),
                signer_fingerprint: FINGERPRINT.to_owned(),
                extension_lib: "1.6".to_owned(),
                origin_index_url: None,
            })
            .expect("store installed extension");
    }
    let repository = Repository {
        name: "Repository 1".to_owned(),
        index_url: "https://repo.test/0/index.pb".to_owned(),
        badge: String::new(),
        website: String::new(),
        signing_key: FINGERPRINT.to_owned(),
    };
    let extension = ExtensionRecord {
        package: "dev.example.shared".to_owned(),
        name: "Extension 1".to_owned(),
        version_code: 106_001,
        version_name: "1.6.1".to_owned(),
        extension_lib: "1.6".to_owned(),
        jar_url: Some("https://repo.test/0/extension.jar".to_owned()),
    };
    store
        .add_repository_with_extensions(&repository, &[] as &[SourceRecord], &[extension])
        .expect("store index extension");
    shared.to_string_lossy().into_owned()
}

#[tokio::test]
async fn a_jar_only_job_resolves_to_the_same_jar_source_named_on_the_job() {
    let dir = test_dir("jar-only-same-jar");
    let mut first_page = PNG.to_vec();
    first_page.extend_from_slice(b"first source page");
    let mut second_page = PNG.to_vec();
    second_page.extend_from_slice(b"second source page");
    let (base, server) = image_server(
        HashMap::from([
            ("/cover.jpg".to_owned(), b"GIF89acover".to_vec()),
            ("/page-0.bin".to_owned(), first_page.clone()),
            ("/page-1.bin".to_owned(), second_page.clone()),
        ]),
        None,
    )
    .await;
    let specs: Vec<_> = (0..2).map(|index| Spec::new(index, &base, true)).collect();
    let jar = seed_two_jars(dir.path());
    let second = &specs[1];
    let job_id = {
        let store = Store::open(dir.path().join("zxcp.sqlite3")).expect("open database");
        store
            .insert_job_with_source(
                &second.chapter_url,
                &second.series_url,
                &second.name,
                None,
                Some(&jar),
            )
            .expect("queue the jar-only job for the second source")
    };
    let output = dir.path().join("out");
    let (code, stdout, stderr) = run(
        queue_run(dir.path(), &output),
        two_jar_factory(&base, specs.clone()),
    )
    .await;
    server.abort();

    assert_eq!(code, 0, "stderr: {stderr}, stdout: {stdout}");
    let data = parse(&stdout);
    assert_eq!(data["chapterUrl"], second.chapter_url, "data: {data}");
    assert_eq!(data["source"], second.name, "data: {data}");
    assert_eq!(data["job"], job_id, "data: {data}");
    use std::io::Read as _;

    let cbz = fs::File::open(data["path"].as_str().expect("archive path"))
        .expect("open downloaded archive");
    let mut archive = ZipArchive::new(cbz).expect("read downloaded archive");
    let mut page = Vec::new();
    archive
        .by_name("001.png")
        .expect("page entry")
        .read_to_end(&mut page)
        .expect("read page entry");
    assert_eq!(
        page, second_page,
        "the second same-JAR source must handle its jar-only job"
    );
    let store = Store::open(dir.path().join("zxcp.sqlite3")).expect("reopen database");
    let finished = store
        .find_job(job_id)
        .expect("read job")
        .expect("job exists");
    assert_eq!(finished.state, "downloaded", "job: {finished:?}");
}

#[tokio::test]
async fn a_jar_only_job_named_for_two_same_jar_sources_stays_unresolved() {
    let dir = test_dir("jar-only-same-jar-ambiguous");
    let (base, server) = image_server(HashMap::new(), None).await;
    let mut specs: Vec<_> = (0..2).map(|index| Spec::new(index, &base, true)).collect();
    for spec in &mut specs {
        spec.name = "Same Source".to_owned();
    }
    let jar = seed_shared_jar(dir.path());
    let second = specs[1].clone();
    let job_id = {
        let store = Store::open(dir.path().join("zxcp.sqlite3")).expect("open database");
        store
            .insert_job_with_source(
                &second.chapter_url,
                &second.series_url,
                &second.name,
                None,
                Some(&jar),
            )
            .expect("queue the ambiguous jar-only job")
    };
    let output = dir.path().join("out");
    let (code, stdout, stderr) = run(
        queue_run(dir.path(), &output),
        shared_jar_factory(&base, specs),
    )
    .await;
    server.abort();

    assert_eq!(code, 1, "stderr: {stderr}, stdout: {stdout}");
    let data = parse(&stdout);
    assert_eq!(data["ok"], false, "data: {data}");
    let failed = data["details"]["failed"].as_array().expect("failed items");
    assert_eq!(failed.len(), 1, "data: {data}");
    assert_eq!(failed[0]["chapterUrl"], second.chapter_url, "data: {data}");
    assert_eq!(
        failed[0]["message"], "no source is available for Same Source",
        "data: {data}"
    );
    let store = Store::open(dir.path().join("zxcp.sqlite3")).expect("reopen database");
    let recorded = store
        .find_job(job_id)
        .expect("read job")
        .expect("job exists");
    assert_eq!(recorded.state, "error", "job: {recorded:?}");
    assert_eq!(
        recorded.error.as_deref(),
        Some("no source is available for Same Source"),
        "job: {recorded:?}"
    );
    let unfinished = store.find_unfinished_jobs().expect("unfinished jobs");
    assert_eq!(
        unfinished.len(),
        1,
        "the ambiguous jar-only job must not be consumed"
    );
    assert_eq!(
        unfinished[0].source_id, None,
        "no source may be silently adopted for the ambiguous job"
    );
    assert_eq!(
        unfinished[0].jar_path.as_deref(),
        Some(jar.as_str()),
        "the recorded artifact must be left unchanged"
    );
}
