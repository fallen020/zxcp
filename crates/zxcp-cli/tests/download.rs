// SPDX-License-Identifier: GPL-3.0-or-later

//! One-chapter CBZ downloads observed through CLI dispatch and a local image server.

mod common;
#[path = "../../zxcp-bridge/tests/common/respond.rs"]
mod respond;

use std::{
    collections::HashMap,
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use respond::Reply;
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
    sync::{Notify, mpsc},
    task::JoinHandle,
};
use zip::ZipArchive;
use zxcp_bridge::{BoxedTransport, SpawnTransport};
use zxcp_cli::{Cli, Command, no_confirmation, run_with_streams};
use zxcp_ext::{ExtensionRecord, Repository, SourceRecord, Store, store::InstalledExtension};

const PACKAGE: &str = "dev.example.alpha";
const FINGERPRINT: &str = "9add655a78e96c4ec7a53ef89dccb557cb5d767489fac5e785d671a5a75d4da2";
const CHAPTER_URL: &str = "https://series.test/a/12.5";
const SERIES_URL: &str = "https://series.test/a";
const SOURCES: &str = r#"{"sources":[{"id":"123","name":"Alpha Source","language":"en"}]}"#;
const PNG: &[u8] = b"\x89PNG\r\n\x1a\npage one";
const FIRST_CHAPTER_PNG: &[u8] = b"\x89PNG\r\n\x1a\nfirst chapter page";
const JPEG: &[u8] = b"\xff\xd8\xff\xe0page two";
const GIF: &[u8] = b"GIF89a\x00\x00cover bytes";

fn test_dir(name: &str) -> tempfile::TempDir {
    common::test_dir(&format!("download-{name}"))
}

fn seed_installed(data_dir: &Path) {
    let jar = data_dir.join("extension.jar");
    fs::write(&jar, b"signed fixture bytes").expect("write extension artifact");
    let store = Store::open(data_dir.join("zxcp.sqlite3")).expect("open database");
    store
        .insert_installed(&InstalledExtension {
            package: PACKAGE.to_owned(),
            version_code: 106_001,
            version_name: "1.6.1".to_owned(),
            jar_path: jar.to_string_lossy().into_owned(),
            signer_fingerprint: FINGERPRINT.to_owned(),
            extension_lib: "1.6".to_owned(),
            origin_index_url: None,
        })
        .expect("store installed extension");
    drop(store);
    let mut store = Store::open(data_dir.join("zxcp.sqlite3")).expect("reopen database");
    let repository = Repository {
        name: "Comic Repository".to_owned(),
        index_url: "https://repo.test/index.pb".to_owned(),
        badge: String::new(),
        website: String::new(),
        signing_key: FINGERPRINT.to_owned(),
    };
    let extension = ExtensionRecord {
        package: PACKAGE.to_owned(),
        name: "Alpha Comics".to_owned(),
        version_code: 106_001,
        version_name: "1.6.1".to_owned(),
        extension_lib: "1.6".to_owned(),
        jar_url: Some("https://repo.test/extension.jar".to_owned()),
    };
    store
        .add_repository_with_extensions(&repository, &[] as &[SourceRecord], &[extension])
        .expect("store index extension");
}

fn routes(with_thumbnail: bool) -> HashMap<String, Vec<u8>> {
    let mut routes = HashMap::new();
    routes.insert("/page1.bin".to_owned(), PNG.to_vec());
    routes.insert("/page2.bin".to_owned(), JPEG.to_vec());
    routes.insert("/fallback.bin".to_owned(), FIRST_CHAPTER_PNG.to_vec());
    if with_thumbnail {
        routes.insert("/cover.jpg".to_owned(), GIF.to_vec());
    }
    routes
}

/// Synchronization used to hold one image request while stderr is inspected.
#[derive(Clone)]
struct ServerGate {
    /// Signals that the first image request has arrived.
    seen: mpsc::UnboundedSender<()>,
    /// Released by the test after the assertion.
    release: Arc<Notify>,
    /// Whether the first page request has already been signaled.
    first: Arc<AtomicBool>,
}

async fn image_server(routes: HashMap<String, Vec<u8>>) -> (String, JoinHandle<()>) {
    image_server_with(routes, None).await
}

async fn image_server_with(
    routes: HashMap<String, Vec<u8>>,
    gate: Option<ServerGate>,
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
                if let Some(gate) = gate
                    && path.starts_with("/page")
                    && gate.first.swap(false, Ordering::Relaxed)
                {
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
                if writer.write_all(header.as_bytes()).await.is_err() {
                    return;
                }
                if writer.write_all(&body).await.is_err() {
                    return;
                }
                let _ = writer.flush().await;
            });
        }
    });
    (format!("http://{address}"), handle)
}

fn details(thumbnail_url: &str) -> Value {
    json!({
        "manga": {
            "url": SERIES_URL,
            "title": "Alpha: Series?",
            "thumbnailUrl": thumbnail_url,
            "artist": "Alpha Artist",
            "author": "Alpha Author",
            "status": 1,
            "description": "A series & its chapters",
            "genre": "Action, Drama"
        },
        "chapters": [
            {
                "url": "https://series.test/a/1",
                "name": "Chapter 1",
                "chapterNumber": 1.0,
                "scanlator": "Alpha Scanlator",
                "dateUpload": 1_700_000_000_000_i64
            },
            {
                "url": CHAPTER_URL,
                "name": "Chapter 12.5",
                "chapterNumber": 12.5,
                "scanlator": "Alpha Scanlator",
                "dateUpload": 1_700_000_100_000_i64
            }
        ]
    })
}

fn bridge_factory(base: &str, with_thumbnail: bool, fail_pages: bool) -> SpawnTransport {
    let sources: Value = serde_json::from_str(SOURCES).expect("source result");
    let thumbnail = if with_thumbnail {
        format!("{base}/cover.jpg")
    } else {
        String::new()
    };
    let info = details(&thumbnail);
    let chapter_pages = if fail_pages {
        json!([{"index":0,"url":format!("{base}/missing.bin"),"imageUrl":null}])
    } else {
        json!([
            {"index":0,"url":format!("{base}/original.png"),"imageUrl":format!("{base}/page1.bin")},
            {"index":1,"url":format!("{base}/page2.bin"),"imageUrl":null}
        ])
    };
    let cover_pages = json!([
        {"index":0,"url":format!("{base}/fallback.bin"),"imageUrl":null}
    ]);
    respond::responding_with(
        Arc::new(move |method, message| match method {
            "source.list" => Some(Reply::Result(sources.clone())),
            "getMangaUpdate" => Some(Reply::Result(info.clone())),
            "getPageList" => {
                let url = message["params"]["url"].as_str().unwrap_or_default();
                if url == CHAPTER_URL {
                    Some(Reply::Result(chapter_pages.clone()))
                } else {
                    Some(Reply::Result(cover_pages.clone()))
                }
            }
            _ => None,
        }),
        None,
    )
}

fn progress_factory(base: &str) -> SpawnTransport {
    let sources: Value = serde_json::from_str(SOURCES).expect("source result");
    let info = details(&format!("{base}/cover.jpg"));
    let chapter_pages = json!([
        {"index":0,"url":format!("{base}/page1.bin"),"imageUrl":null}
    ]);
    Box::new(move || {
        let sources = sources.clone();
        let info = info.clone();
        let chapter_pages = chapter_pages.clone();
        let (client_side, bridge_side) = tokio::io::duplex(64 * 1024);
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
                let notice = json!({
                    "jsonrpc": "2.0",
                    "method": "progress",
                    "params": {"method": method, "percent": 50},
                });
                let mut bytes = serde_json::to_vec(&notice).expect("serialize notification");
                bytes.push(b'\n');
                let _ = write.write_all(&bytes).await;
                let result = match method {
                    "initialize" => json!({
                        "protocolVersion": 1,
                        "bridgeVersion": "0.1.0",
                        "extensionLibVersions": [6],
                    }),
                    "source.list" => sources.clone(),
                    "getMangaUpdate" => info.clone(),
                    "getPageList" => chapter_pages.clone(),
                    _ => Value::Null,
                };
                let frame = json!({"jsonrpc": "2.0", "id": id, "result": result});
                let mut bytes = serde_json::to_vec(&frame).expect("serialize response");
                bytes.push(b'\n');
                let _ = write.write_all(&bytes).await;
            }
        });
        Box::pin(async move { Ok(Box::new(client_side) as BoxedTransport) })
    })
}

fn disconnecting_on_list_factory() -> SpawnTransport {
    use tokio::io::duplex;

    Box::new(move || {
        let (client_side, bridge_side) = duplex(64 * 1024);
        tokio::spawn(async move {
            let (read, mut write) = tokio::io::split(bridge_side);
            let mut lines = BufReader::new(read).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let Ok(message) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                let id = message.get("id").cloned().unwrap_or(Value::Null);
                let result = match message["method"].as_str().unwrap_or_default() {
                    "initialize" => json!({
                        "protocolVersion": 1,
                        "bridgeVersion": "0.1.0",
                        "extensionLibVersions": [6],
                    }),
                    "source.list" => break,
                    _ => continue,
                };
                let frame = json!({"jsonrpc": "2.0", "id": id, "result": result});
                let mut bytes = serde_json::to_vec(&frame).expect("serialize response");
                bytes.push(b'\n');
                let _ = write.write_all(&bytes).await;
                let _ = write.flush().await;
            }
        });
        Box::pin(async move { Ok(Box::new(client_side) as BoxedTransport) })
    })
}

#[tokio::test]
async fn a_bridge_disconnect_during_source_discovery_exits_five() {
    let dir = test_dir("dead-bridge-discovery");
    seed_installed(dir.path());
    let output = dir.path().join("out");

    let (code, stdout, stderr) = run(
        download(CHAPTER_URL, None, &output, dir.path()),
        disconnecting_on_list_factory(),
    )
    .await;

    assert_eq!(
        code,
        zxcp_core::EXIT_BRIDGE_UNAVAILABLE,
        "stderr: {stderr}, stdout: {stdout}"
    );
    let error = parse(&stdout);
    assert_eq!(error["code"], "bridge_unavailable");
    assert!(
        error["message"]
            .as_str()
            .is_some_and(|message| message.contains("cannot list sources for dev.example.alpha")),
        "message: {}",
        error["message"]
    );
}

#[tokio::test]
async fn a_qualified_selector_ignores_a_failing_unrelated_package_listing() {
    let dir = test_dir("qualified-unrelated-fails");
    seed_installed(dir.path());
    let beta_jar = dir.path().join("beta.jar");
    fs::write(&beta_jar, b"signed fixture bytes").expect("write beta artifact");
    {
        let store = Store::open(dir.path().join("zxcp.sqlite3")).expect("open database");
        store
            .insert_installed(&InstalledExtension {
                package: "dev.example.beta".to_owned(),
                version_code: 106_001,
                version_name: "1.6.1".to_owned(),
                jar_path: beta_jar.to_string_lossy().into_owned(),
                signer_fingerprint: FINGERPRINT.to_owned(),
                extension_lib: "1.6".to_owned(),
                origin_index_url: None,
            })
            .expect("store beta extension");
    }
    let (base, server) = image_server(routes(true)).await;
    let sources: Value = serde_json::from_str(SOURCES).expect("source result");
    let info = details(&format!("{base}/cover.jpg"));
    let chapter_pages = json!([
        {"index":0,"url":format!("{base}/page1.bin"),"imageUrl":null}
    ]);
    let cover_pages = json!([
        {"index":0,"url":format!("{base}/fallback.bin"),"imageUrl":null}
    ]);
    let listed = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&listed);
    let factory = respond::responding_with(
        Arc::new(move |method, message| match method {
            "source.list" => {
                let path = message["params"]["jarPath"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned();
                recorded
                    .lock()
                    .expect("capture is usable")
                    .push(path.clone());
                if path.contains("extension.jar") {
                    Some(Reply::Result(json!({ "sources": "broken" })))
                } else {
                    Some(Reply::Result(sources.clone()))
                }
            }
            "getMangaUpdate" => Some(Reply::Result(info.clone())),
            "getPageList" => {
                let url = message["params"]["url"].as_str().unwrap_or_default();
                if url == CHAPTER_URL {
                    Some(Reply::Result(chapter_pages.clone()))
                } else {
                    Some(Reply::Result(cover_pages.clone()))
                }
            }
            _ => None,
        }),
        None,
    );
    let output = dir.path().join("out");
    let (code, stdout, stderr) = run(
        download(
            CHAPTER_URL,
            Some("dev.example.beta:123"),
            &output,
            dir.path(),
        ),
        factory,
    )
    .await;
    server.abort();

    assert_eq!(code, 0, "stderr: {stderr}, stdout: {stdout}");
    assert_eq!(parse(&stdout)["source"], "Alpha Source");
    let listed = listed.lock().expect("capture is usable");
    assert_eq!(listed.len(), 1, "listed jars: {listed:?}");
    assert!(listed[0].contains("beta.jar"), "listed jars: {listed:?}");
}

fn download(url: &str, source: Option<&str>, output: &Path, data_dir: &Path) -> Cli {
    download_with_width(url, source, output, data_dir, 3)
}

fn download_with_width(
    url: &str,
    source: Option<&str>,
    output: &Path,
    data_dir: &Path,
    padding_width: usize,
) -> Cli {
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
            source: source.map(str::to_owned),
            output: Some(output.to_path_buf()),
            padding_width,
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

/// A writer whose bytes can be inspected while a download is still running.
struct SharedStream(Arc<Mutex<Vec<u8>>>);

impl Write for SharedStream {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0
            .lock()
            .expect("stream is usable")
            .extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn series_dir(output: &Path) -> PathBuf {
    // Production canonicalizes the series directory, so expected paths
    // must canonicalize the output prefix when the temp directory is
    // reached through a symlink.
    let base = fs::canonicalize(output).unwrap_or_else(|_| output.to_path_buf());
    base.join("Alpha Source").join("Alpha Series")
}

fn staging_entries(root: &Path) -> Vec<PathBuf> {
    fs::read_dir(root)
        .expect("read series directory")
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with(".staging"))
        })
        .collect()
}

#[tokio::test]
async fn a_download_writes_a_deterministic_cbz_cover_and_job_row() {
    let dir = test_dir("success");
    seed_installed(dir.path());
    let (base, server) = image_server(routes(true)).await;
    let output = dir.path().join("out");
    let (code, stdout, stderr) = run(
        download(CHAPTER_URL, Some("123"), &output, dir.path()),
        bridge_factory(&base, true, false),
    )
    .await;
    server.abort();

    assert_eq!(code, 0, "stderr: {stderr}, stdout: {stdout}");
    let data = parse(&stdout);
    assert_eq!(data["ok"], true);
    assert_eq!(data["command"], "download");
    assert_eq!(data["source"], "Alpha Source");
    assert_eq!(data["series"], "Alpha: Series?");
    assert_eq!(data["pages"], 2);
    let cbz = series_dir(&output).join("Chapter 012.5.cbz");
    assert_eq!(data["path"].as_str(), cbz.to_str());
    assert!(cbz.is_file(), "missing CBZ: {}", cbz.display());
    let cover = series_dir(&output).join("cover.gif");
    assert_eq!(data["cover"].as_str(), cover.to_str());
    assert_eq!(fs::read(&cover).expect("cover bytes"), GIF);

    let file = fs::File::open(&cbz).expect("open CBZ");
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
    assert_eq!(names, ["001.png", "002.jpg", "ComicInfo.xml"]);
    let mut info = archive.by_name("ComicInfo.xml").expect("metadata entry");
    let mut xml = String::new();
    info.read_to_string(&mut xml).expect("read metadata");
    assert!(xml.contains("<Series>Alpha: Series?</Series>"), "{xml}");
    assert!(xml.contains("<Number>12.5</Number>"), "{xml}");
    assert!(
        xml.contains("<Summary>A series &amp; its chapters</Summary>"),
        "{xml}"
    );

    let store = Store::open(dir.path().join("zxcp.sqlite3")).expect("reopen database");
    let job = store
        .find_job(data["job"].as_i64().expect("job id"))
        .expect("read job")
        .expect("job exists");
    assert_eq!(job.state, "downloaded");
    assert_eq!(job.chapter_url, CHAPTER_URL);
    assert_eq!(job.source, "Alpha Source");
    assert_eq!(job.downloaded_pages, Some(2));
    drop(store);
    assert!(
        staging_entries(&series_dir(&output)).is_empty(),
        "staging kept on success"
    );
}

#[tokio::test]
async fn a_second_download_gets_a_numeric_collision_suffix() {
    let dir = test_dir("collision");
    seed_installed(dir.path());
    let (base, server) = image_server(routes(true)).await;
    let output = dir.path().join("out");
    let first = run(
        download(CHAPTER_URL, Some("123"), &output, dir.path()),
        bridge_factory(&base, true, false),
    )
    .await;
    let second = run(
        download(CHAPTER_URL, Some("123"), &output, dir.path()),
        bridge_factory(&base, true, false),
    )
    .await;
    server.abort();

    assert_eq!(first.0, 0, "stderr: {}", first.2);
    assert_eq!(second.0, 0, "stderr: {}", second.2);
    assert_eq!(
        parse(&second.1)["path"].as_str(),
        series_dir(&output).join("Chapter 012.5-2.cbz").to_str()
    );
}

#[tokio::test]
async fn a_missing_thumbnail_falls_back_to_the_first_page_of_the_first_chapter() {
    let dir = test_dir("cover-fallback");
    seed_installed(dir.path());
    let (base, server) = image_server(routes(false)).await;
    let output = dir.path().join("out");
    let (code, stdout, stderr) = run(
        download(CHAPTER_URL, Some("123"), &output, dir.path()),
        bridge_factory(&base, false, false),
    )
    .await;
    server.abort();

    assert_eq!(code, 0, "stderr: {stderr}, stdout: {stdout}");
    let data = parse(&stdout);
    let cover = series_dir(&output).join("cover.png");
    assert_eq!(data["cover"].as_str(), cover.to_str());
    assert_eq!(
        fs::read(&cover).expect("fallback cover bytes"),
        FIRST_CHAPTER_PNG
    );
}

#[tokio::test]
async fn a_failed_keeps_its_staging_directory_and_records_an_error_job() {
    let dir = test_dir("failure");
    seed_installed(dir.path());
    let (base, server) = image_server(routes(true)).await;
    let output = dir.path().join("out");
    let (code, stdout, _) = run(
        download(CHAPTER_URL, Some("123"), &output, dir.path()),
        bridge_factory(&base, true, true),
    )
    .await;
    server.abort();

    assert_eq!(code, 1, "stdout: {stdout}");
    let error = parse(&stdout);
    assert_eq!(error["ok"], false);
    let staging = staging_entries(&series_dir(&output));
    assert_eq!(staging.len(), 1, "failed staging directory must be kept");
    let store = Store::open(dir.path().join("zxcp.sqlite3")).expect("reopen database");
    let job = store
        .find_job(error["details"]["job"].as_i64().expect("job id"))
        .expect("read job")
        .expect("job exists");
    assert_eq!(job.state, "error");
    assert!(job.error.is_some());
    let stored_path = Path::new(job.staging_path.as_deref().expect("staging path"));
    assert_eq!(stored_path.file_name(), staging[0].file_name());
    assert_eq!(
        fs::canonicalize(stored_path).expect("stored staging exists"),
        fs::canonicalize(&staging[0]).expect("kept staging exists")
    );
}

#[tokio::test]
async fn progress_notifications_go_to_stderr_while_json_stdout_has_one_object() {
    let dir = test_dir("progress");
    seed_installed(dir.path());
    let (base, server) = image_server(routes(true)).await;
    let output = dir.path().join("out");
    let (code, stdout, stderr) = run(
        download(CHAPTER_URL, Some("123"), &output, dir.path()),
        progress_factory(&base),
    )
    .await;
    server.abort();

    assert_eq!(code, 0, "stderr: {stderr}, stdout: {stdout}");
    assert!(
        stderr.contains("\"method\":\"progress\""),
        "stderr: {stderr}"
    );
    assert_eq!(parse(&stdout)["command"], "download");
    assert_eq!(stdout.lines().count(), 1, "stdout: {stdout}");
}

#[tokio::test]
async fn an_unmatched_source_selector_is_a_usage_error() {
    let dir = test_dir("unknown-source");
    seed_installed(dir.path());
    let factory = respond::responding_factory(
        vec![(
            "source.list",
            Reply::Result(serde_json::from_str(SOURCES).expect("source result")),
        )],
        None,
    );
    let (code, stdout, _) = run(
        download(
            CHAPTER_URL,
            Some("missing"),
            &dir.path().join("out"),
            dir.path(),
        ),
        factory,
    )
    .await;

    assert_eq!(code, 2);
    assert_eq!(parse(&stdout)["code"], "usage");
}

#[tokio::test]
async fn a_package_qualified_source_selector_downloads_the_chapter() {
    let dir = test_dir("qualified-source");
    seed_installed(dir.path());
    let (base, server) = image_server(routes(true)).await;
    let output = dir.path().join("out");
    let (code, stdout, stderr) = run(
        download(
            CHAPTER_URL,
            Some("dev.example.alpha:123"),
            &output,
            dir.path(),
        ),
        bridge_factory(&base, true, false),
    )
    .await;
    server.abort();

    assert_eq!(code, 0, "stderr: {stderr}, stdout: {stdout}");
    assert_eq!(parse(&stdout)["command"], "download");
}

#[tokio::test]
async fn an_empty_chapter_url_is_a_usage_error_without_a_queue_write() {
    let dir = test_dir("empty-url");
    let factory = respond::responding_factory(
        vec![(
            "source.list",
            Reply::Result(serde_json::from_str(SOURCES).expect("source result")),
        )],
        None,
    );
    let (code, stdout, stderr) = run(
        download("", None, &dir.path().join("out"), dir.path()),
        factory,
    )
    .await;

    assert_eq!(code, 2, "stderr: {stderr}, stdout: {stdout}");
    let error = parse(&stdout);
    assert_eq!(error["code"], "usage");
    assert!(
        error["message"]
            .as_str()
            .is_some_and(|message| message.contains("chapter URL")),
        "error: {error}"
    );
    assert!(
        !dir.path().join("zxcp.sqlite3").exists(),
        "empty URL created a store or queue row"
    );
}

#[tokio::test]
async fn a_selector_on_an_empty_store_is_a_usage_error() {
    let dir = test_dir("empty-store-selector");
    let factory = respond::responding_factory(
        vec![(
            "source.list",
            Reply::Result(serde_json::from_str(SOURCES).expect("source result")),
        )],
        None,
    );
    let (code, stdout, _) = run(
        download(
            CHAPTER_URL,
            Some("missing"),
            &dir.path().join("out"),
            dir.path(),
        ),
        factory,
    )
    .await;

    assert_eq!(code, 2);
    assert_eq!(parse(&stdout)["code"], "usage");
}

#[tokio::test]
async fn a_chapter_url_absent_from_the_series_is_a_general_error() {
    let dir = test_dir("unknown-chapter");
    seed_installed(dir.path());
    let (base, server) = image_server(routes(true)).await;
    let missing = "https://series.test/a/999";
    let (code, stdout, _) = run(
        download(missing, Some("123"), &dir.path().join("out"), dir.path()),
        bridge_factory(&base, true, false),
    )
    .await;
    server.abort();

    assert_eq!(code, 1);
    let error = parse(&stdout);
    assert_eq!(error["ok"], false);
    assert!(
        error["message"]
            .as_str()
            .is_some_and(|message| message.contains(missing)),
        "error: {error}"
    );
}

#[tokio::test]
async fn a_rejected_page_list_is_a_chapter_failure() {
    let dir = test_dir("bridge-rejected");
    seed_installed(dir.path());
    let sources: Value = serde_json::from_str(SOURCES).expect("source result");
    let factory = respond::responding_with(
        Arc::new(move |method, _message| match method {
            "source.list" => Some(Reply::Result(sources.clone())),
            "getMangaUpdate" => Some(Reply::Result(details("https://series.test/cover.jpg"))),
            "getPageList" => Some(Reply::Error {
                code: -32000,
                message: "source failed".to_owned(),
            }),
            _ => None,
        }),
        None,
    );

    let (code, stdout, _) = run(
        download(
            CHAPTER_URL,
            Some("123"),
            &dir.path().join("out"),
            dir.path(),
        ),
        factory,
    )
    .await;

    assert_eq!(code, 1);
    assert_eq!(parse(&stdout)["code"], "error");
}

#[tokio::test]
async fn remote_newlines_do_not_forge_extra_download_failure_human_lines() {
    let dir = test_dir("failure-forged-fields");
    seed_installed(dir.path());
    let sources: Value = serde_json::from_str(SOURCES).expect("source result");
    let factory = respond::responding_with(
        Arc::new(move |method, _message| match method {
            "source.list" => Some(Reply::Result(sources.clone())),
            "getMangaUpdate" => Some(Reply::Result(details("https://series.test/cover.jpg"))),
            "getPageList" => Some(Reply::Error {
                code: -32000,
                message: "bad\nFAILED=evil\u{1b}[31m".to_owned(),
            }),
            _ => None,
        }),
        None,
    );
    let mut cli = download(
        CHAPTER_URL,
        Some("123"),
        &dir.path().join("out"),
        dir.path(),
    );
    cli.json = false;
    let (code, stdout, stderr) = run(cli, factory).await;

    assert_eq!(code, 1, "stderr: {stderr}, stdout: {stdout}");
    assert_eq!(stdout.lines().count(), 1, "stdout: {stdout}");
    assert!(stdout.contains(r"bad\nFAILED=evil"), "stdout: {stdout}");
    assert!(!stdout.contains("\nFAILED=evil"), "stdout: {stdout}");
    assert!(!stdout.contains('\u{1b}'), "stdout: {stdout}");
    assert!(stdout.contains(r"\u{001b}"), "stdout: {stdout}");
}

#[tokio::test]
async fn a_non_default_padding_width_changes_the_archive_name() {
    let dir = test_dir("wide-padding");
    seed_installed(dir.path());
    let (base, server) = image_server(routes(true)).await;
    let output = dir.path().join("out");
    let (code, stdout, stderr) = run(
        download_with_width(CHAPTER_URL, Some("123"), &output, dir.path(), 5),
        bridge_factory(&base, true, false),
    )
    .await;
    server.abort();

    assert_eq!(code, 0, "stderr: {stderr}, stdout: {stdout}");
    assert_eq!(
        parse(&stdout)["path"].as_str(),
        series_dir(&output).join("Chapter 00012.5.cbz").to_str()
    );
}

#[tokio::test]
async fn a_zero_padding_width_is_a_usage_error() {
    let dir = test_dir("zero-padding");
    seed_installed(dir.path());
    let (code, stdout, _) = run(
        download_with_width(
            CHAPTER_URL,
            Some("123"),
            &dir.path().join("out"),
            dir.path(),
            0,
        ),
        respond::responding_factory(vec![], None),
    )
    .await;

    assert_eq!(code, 2);
    assert_eq!(parse(&stdout)["code"], "usage");
}

#[tokio::test]
async fn the_series_url_is_derived_from_the_chapter_url() {
    let dir = test_dir("derived-series-url");
    seed_installed(dir.path());
    let (base, server) = image_server(routes(true)).await;
    let seen: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&seen);
    let sources: Value = serde_json::from_str(SOURCES).expect("source result");
    let info = details(&format!("{base}/cover.jpg"));
    let pages = json!([{"index": 0, "url": format!("{base}/page1.bin"), "imageUrl": null}]);
    let factory = respond::responding_with(
        Arc::new(move |method, message| {
            if method == "getMangaUpdate" {
                recorded.lock().expect("recording is usable").push(
                    message["params"]["url"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned(),
                );
            }
            match method {
                "source.list" => Some(Reply::Result(sources.clone())),
                "getMangaUpdate" => Some(Reply::Result(info.clone())),
                "getPageList" => Some(Reply::Result(pages.clone())),
                _ => None,
            }
        }),
        None,
    );

    let (code, stdout, stderr) = run(
        download(
            CHAPTER_URL,
            Some("123"),
            &dir.path().join("out"),
            dir.path(),
        ),
        factory,
    )
    .await;
    server.abort();

    assert_eq!(code, 0, "stderr: {stderr}, stdout: {stdout}");
    assert_eq!(
        seen.lock().expect("recording is usable").as_slice(),
        [SERIES_URL]
    );
}

#[tokio::test]
async fn a_failed_thumbnail_fetch_falls_back_to_the_first_chapter_page() {
    let dir = test_dir("unreachable-cover");
    seed_installed(dir.path());
    let (base, server) = image_server(routes(false)).await;
    let output = dir.path().join("out");
    let (code, stdout, stderr) = run(
        download(CHAPTER_URL, Some("123"), &output, dir.path()),
        bridge_factory(&base, true, false),
    )
    .await;
    server.abort();

    assert_eq!(code, 0, "stderr: {stderr}, stdout: {stdout}");
    let cover = series_dir(&output).join("cover.png");
    assert_eq!(parse(&stdout)["cover"].as_str(), cover.to_str());
    assert_eq!(fs::read(&cover).expect("fallback cover bytes"), PNG);
}

#[tokio::test]
async fn progress_reaches_stderr_while_image_fetch_is_still_blocked() {
    let dir = test_dir("live-progress");
    seed_installed(dir.path());
    let (seen_tx, mut seen_rx) = mpsc::unbounded_channel();
    let release = Arc::new(Notify::new());
    let (base, server) = image_server_with(
        routes(true),
        Some(ServerGate {
            seen: seen_tx,
            release: Arc::clone(&release),
            first: Arc::new(AtomicBool::new(true)),
        }),
    )
    .await;
    let stdout_bytes = Arc::new(Mutex::new(Vec::new()));
    let stderr_bytes = Arc::new(Mutex::new(Vec::new()));
    let cli = download(
        CHAPTER_URL,
        Some("123"),
        &dir.path().join("out"),
        dir.path(),
    );
    let mut stdout_stream = SharedStream(Arc::clone(&stdout_bytes));
    let mut stderr_stream = SharedStream(Arc::clone(&stderr_bytes));
    let download = run_with_streams(
        cli,
        progress_factory(&base),
        &mut stdout_stream,
        &mut stderr_stream,
        no_confirmation(),
    );
    tokio::pin!(download);
    tokio::select! {
        _ = &mut download => panic!("download finished before the image request"),
        _ = seen_rx.recv() => {}
    }

    let progress = String::from_utf8(stderr_bytes.lock().expect("stream is usable").clone())
        .expect("stderr is UTF-8");
    assert!(
        progress.contains("\"method\":\"progress\""),
        "stderr: {progress}"
    );
    assert!(stdout_bytes.lock().expect("stream is usable").is_empty());

    release.notify_one();
    let code = download.await;
    server.abort();

    assert_eq!(code, 0);
    let stdout = String::from_utf8(stdout_bytes.lock().expect("stream is usable").clone())
        .expect("stdout is UTF-8");
    assert_eq!(parse(&stdout)["command"], "download");
    assert_eq!(stdout.lines().count(), 1, "stdout: {stdout}");
}

#[tokio::test]
async fn a_claim_lost_mid_download_is_a_json_and_human_failure_publishing_nothing() {
    let dir = test_dir("claim-lost-mid-download");
    seed_installed(dir.path());
    let (seen_tx, mut seen_rx) = mpsc::unbounded_channel();
    let release = Arc::new(Notify::new());
    let (base, server) = image_server_with(
        routes(true),
        Some(ServerGate {
            seen: seen_tx,
            release: Arc::clone(&release),
            first: Arc::new(AtomicBool::new(true)),
        }),
    )
    .await;
    let stdout_bytes = Arc::new(Mutex::new(Vec::new()));
    let stderr_bytes = Arc::new(Mutex::new(Vec::new()));
    let output = dir.path().join("out");
    let cli = download(CHAPTER_URL, Some("123"), &output, dir.path());
    let mut stdout_stream = SharedStream(Arc::clone(&stdout_bytes));
    let mut stderr_stream = SharedStream(Arc::clone(&stderr_bytes));
    let running = run_with_streams(
        cli,
        progress_factory(&base),
        &mut stdout_stream,
        &mut stderr_stream,
        no_confirmation(),
    );
    tokio::pin!(running);
    tokio::select! {
        _ = &mut running => panic!("download finished before the image request"),
        _ = seen_rx.recv() => {}
    }

    // The first page request is held, so the job claim is live. Expire it
    // and take the job over from a second store connection, as a later run
    // whose lease check wins would.
    let database = dir.path().join("zxcp.sqlite3");
    let connection = rusqlite::Connection::open(&database).expect("open raw connection");
    connection
        .busy_timeout(Duration::from_secs(5))
        .expect("busy timeout");
    connection
        .execute(
            "UPDATE queue SET claimed_at = claimed_at - 100000 WHERE state = 'downloading'",
            [],
        )
        .expect("backdate the live claim");
    let job_id: i64 = connection
        .query_row(
            "SELECT id FROM queue WHERE state = 'downloading'",
            [],
            |row| row.get(0),
        )
        .expect("read the downloading job");
    drop(connection);
    let thief = Store::open(&database).expect("open takeover store");
    thief
        .mark_job_downloading(job_id, "staging-thief")
        .expect("take over the expired claim");
    drop(thief);

    release.notify_one();
    let code = running.await;
    server.abort();

    assert_ne!(code, 0, "claim loss must exit nonzero");
    let stdout = String::from_utf8(stdout_bytes.lock().expect("stream is usable").clone())
        .expect("stdout is UTF-8");
    let data = parse(&stdout);
    assert_eq!(data["ok"], json!(false), "stdout: {stdout}");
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
    let stderr = String::from_utf8(stderr_bytes.lock().expect("stream is usable").clone())
        .expect("stderr is UTF-8");
    assert!(
        stderr.contains("FAILED=") && !stderr.contains("CHAPTER="),
        "stderr: {stderr}"
    );
    let series = series_dir(&output);
    assert!(
        !series.join("Chapter 012.5.cbz").exists(),
        "claim-lost run published its archive"
    );
    assert!(
        !series.join("cover.png").exists(),
        "claim-lost run published its cover"
    );
    assert!(
        !series.join("cover.gif").exists(),
        "claim-lost run published its GIF cover"
    );
}

async fn recording_image_server() -> (String, Arc<Mutex<Vec<String>>>, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind local server");
    let address = listener.local_addr().expect("local address");
    let seen = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&seen);
    let handle = tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let recorded = Arc::clone(&recorded);
            tokio::spawn(async move {
                let (reader, mut writer) = socket.split();
                let mut lines = BufReader::new(reader);
                let mut head = Vec::new();
                let mut line = Vec::new();
                if lines.read_until(b'\n', &mut line).await.unwrap_or(0) == 0 {
                    return;
                }
                head.extend_from_slice(&line);
                loop {
                    line.clear();
                    match lines.read_until(b'\n', &mut line).await {
                        Ok(0) | Err(_) => return,
                        Ok(_) if line == b"\r\n" || line == b"\n" => break,
                        Ok(_) => head.extend_from_slice(&line),
                    }
                }
                recorded
                    .lock()
                    .expect("recorded requests")
                    .push(String::from_utf8_lossy(&head).into_owned());
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    PNG.len()
                );
                let _ = writer.write_all(header.as_bytes()).await;
                let _ = writer.write_all(PNG).await;
                let _ = writer.flush().await;
            });
        }
    });
    (format!("http://{address}"), seen, handle)
}

fn relative_chapter_factory(base: &str, series_url: &str) -> SpawnTransport {
    let sources: Value = serde_json::from_str(SOURCES).expect("source result");
    let mut info = details("");
    info["manga"]["url"] = json!(series_url);
    info["chapters"] = json!([{
        "url": "/chapter/1",
        "name": "Chapter 1",
        "chapterNumber": 1.0,
        "scanlator": "Alpha Scanlator",
        "dateUpload": 1_700_000_000_000_i64
    }]);
    let page_headers = json!({"Authorization": ["Bearer page-secret"], "User-Agent": ["reader/1"]});
    let pages = json!([{
        "index": 0,
        "url": format!("{base}/page1.bin"),
        "imageUrl": null,
        "headers": page_headers
    }]);
    respond::responding_with(
        Arc::new(move |method, _message| match method {
            "source.list" => Some(Reply::Result(sources.clone())),
            "getMangaUpdate" => Some(Reply::Result(info.clone())),
            "getPageList" => Some(Reply::Result(pages.clone())),
            _ => None,
        }),
        None,
    )
}

#[tokio::test]
async fn a_relative_chapter_url_filters_page_credentials_by_the_series_origin() {
    for (case, same_origin) in [("same-origin", true), ("cross-origin", false)] {
        let dir = test_dir(&format!("relative-chapter-{case}"));
        seed_installed(dir.path());
        let (base, seen, server) = recording_image_server().await;
        let series_url = if same_origin {
            format!("{base}/series")
        } else {
            "https://series.test/a".to_owned()
        };
        let output = dir.path().join("out");
        let (code, stdout, stderr) = run(
            download("/chapter/1", Some("123"), &output, dir.path()),
            relative_chapter_factory(&base, &series_url),
        )
        .await;
        server.abort();

        assert_eq!(code, 0, "case {case} stderr: {stderr}, stdout: {stdout}");
        let requests = seen
            .lock()
            .expect("recorded requests")
            .join("\n")
            .to_lowercase();
        assert_eq!(
            requests.contains("bearer page-secret"),
            same_origin,
            "case {case} page credential reach: {requests}"
        );
    }
}
