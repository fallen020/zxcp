// SPDX-License-Identifier: GPL-3.0-or-later

//! Repository commands observed through the CLI against a local HTTP server.

mod common;

use std::{
    io::BufRead as _,
    path::Path,
    process::{Command as StdCommand, Stdio},
    time::{Duration, Instant},
};

use prost::Message;
use serde_json::Value;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    task::JoinHandle,
};
use zxcp_ext::index::{Index, MAX_INDEX_BYTES};
use zxcp_ext::{Repository, Store};

const FINGERPRINT: &str = "9add655a78e96c4ec7a53ef89dccb557cb5d767489fac5e785d671a5a75d4da2";
const INLINE: &[u8] = include_bytes!("../../zxcp-ext/tests/fixtures/index-inline.pb.gz");
const EXTENSION_LIST: &[u8] = include_bytes!("../../zxcp-ext/tests/fixtures/extension-list.pb.gz");
const NOT_GZIP: &[u8] = include_bytes!("../../zxcp-ext/tests/fixtures/index-not-gzip.bin");
const NO_KEY: &[u8] = include_bytes!("../../zxcp-ext/tests/fixtures/index-no-signing-key.pb.gz");

fn data_dir(name: &str) -> tempfile::TempDir {
    common::test_dir(&format!("repo-{name}"))
}

/// Cap on request-head bytes read before replying; a test client sends
/// a small head, so this only bounds a trickling peer.
const MAX_REQUEST_HEAD_BYTES: usize = 64 * 1024;

/// Reads a request head before the handler replies: closing a socket
/// with unread data can RST and discard the response, so the whole head
/// must be consumed. Stops at the blank line ending the head
/// (`\r\n\r\n` or `\n\n`), at EOF, or at [`MAX_REQUEST_HEAD_BYTES`].
async fn read_request_head(socket: &mut TcpStream) -> Vec<u8> {
    let mut request = Vec::new();
    let mut buffer = [0u8; 1024];
    loop {
        let read = socket.read(&mut buffer).await.expect("read request");
        if read == 0 {
            break;
        }
        request.extend_from_slice(&buffer[..read]);
        if request.windows(4).any(|w| w == b"\r\n\r\n")
            || request.windows(2).any(|w| w == b"\n\n")
            || request.len() >= MAX_REQUEST_HEAD_BYTES
        {
            break;
        }
    }
    request
}

fn cli(data_dir: &Path) -> StdCommand {
    let mut command = StdCommand::new(env!("CARGO_BIN_EXE_zxcp"));
    command.arg("--data-dir").arg(data_dir);
    command
}

async fn serve<F>(routes: F) -> (String, JoinHandle<()>)
where
    F: FnOnce(&str) -> Vec<(&'static str, Vec<u8>)>,
{
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind test server");
    let address = listener.local_addr().expect("local address");
    let base = format!("http://{address}");
    let routes = routes(&base);
    let handle = tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let routes = routes.clone();
            tokio::spawn(async move {
                let request = read_request_head(&mut socket).await;
                let request = String::from_utf8_lossy(&request);
                let path = request.split_whitespace().nth(1).unwrap_or("/");
                let body = routes
                    .iter()
                    .find(|(route, _)| *route == path)
                    .map(|(_, bytes)| bytes.clone());
                let (status, payload) = match body {
                    Some(bytes) => ("200 OK", bytes),
                    None => ("404 Not Found", b"not found".to_vec()),
                };
                let header = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    payload.len()
                );
                let _ = socket.write_all(header.as_bytes()).await;
                let _ = socket.write_all(&payload).await;
                let _ = socket.shutdown().await;
            });
        }
    });
    (base, handle)
}

fn index_with(fingerprint: &str, list_url: Option<String>) -> Vec<u8> {
    let mut index = Index {
        name: "Comic Repository".to_owned(),
        signing_key: fingerprint.to_owned(),
        badge_label: "verified".to_owned(),
        ..Index::default()
    };
    index.extension_list_url = list_url;
    index.encode_to_vec()
}

fn json_output(arguments: &[&str], data_dir: &Path) -> Value {
    let output = cli(data_dir)
        .arg("--json")
        .args(arguments)
        .output()
        .expect("run zxcp");
    assert!(
        output.status.success(),
        "command failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("stdout is one JSON object")
}

#[tokio::test(flavor = "multi_thread")]
async fn repo_add_by_index_url_stores_repository_and_sources() {
    let (base, server) = serve(|_| vec![("/repo/index.pb", INLINE.to_vec())]).await;
    let dir = data_dir("index-url");
    let output = cli(dir.path())
        .arg("repo")
        .arg("add")
        .arg(format!("{base}/repo/index.pb"))
        .output()
        .expect("run repo add");
    server.abort();

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let listed = json_output(&["repo", "list"], dir.path());
    assert_eq!(listed["repositories"][0]["name"], "Comic Repository");
    assert_eq!(
        listed["repositories"][0]["indexUrl"],
        format!("{base}/repo/index.pb")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn repo_add_keeps_index_extensions_available_for_browsing() {
    let (base, server) = serve(|_| vec![("/index.pb", INLINE.to_vec())]).await;
    let dir = data_dir("browse-after-add");
    let added = cli(dir.path())
        .arg("repo")
        .arg("add")
        .arg(format!("{base}/index.pb"))
        .output()
        .expect("run repo add");
    server.abort();

    assert!(added.status.success());
    let listed = json_output(&["ext", "list"], dir.path());
    assert_eq!(listed["count"], 2);
    assert_eq!(listed["extensions"][0]["package"], "dev.example.alpha");
}

#[tokio::test(flavor = "multi_thread")]
async fn repo_add_by_base_url_resolves_the_published_index_url() {
    let (base, server) = serve(|_| vec![("/short/index.pb", INLINE.to_vec())]).await;
    let dir = data_dir("base-url");
    let output = cli(dir.path())
        .arg("repo")
        .arg("add")
        .arg(format!("{base}/short"))
        .output()
        .expect("run repo add");
    server.abort();

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let listed = json_output(&["repo", "list"], dir.path());
    assert_eq!(
        listed["repositories"][0]["indexUrl"],
        format!("{base}/short/index.pb")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn repo_add_fetches_a_second_list_and_stores_nothing_when_it_fails() {
    let (base, server) = serve(|base| {
        vec![(
            "/index.pb",
            index_with(FINGERPRINT, Some(format!("{base}/missing.pb"))),
        )]
    })
    .await;
    let dir = data_dir("list-url-failure");
    let output = cli(dir.path())
        .arg("repo")
        .arg("add")
        .arg(format!("{base}/index.pb"))
        .output()
        .expect("run repo add");
    server.abort();

    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("cannot fetch"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let listed = json_output(&["repo", "list"], dir.path());
    assert_eq!(listed["repositories"].as_array().expect("array").len(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn repo_add_parses_a_fetched_second_list() {
    let (base, server) = serve(|base| {
        vec![
            (
                "/index.pb",
                index_with(FINGERPRINT, Some(format!("{base}/extensionList.pb"))),
            ),
            ("/extensionList.pb", EXTENSION_LIST.to_vec()),
        ]
    })
    .await;
    let dir = data_dir("list-url-success");
    let output = cli(dir.path())
        .arg("--json")
        .arg("repo")
        .arg("add")
        .arg(format!("{base}/index.pb"))
        .output()
        .expect("run repo add");
    server.abort();

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let added: Value = serde_json::from_slice(&output.stdout).expect("JSON result");
    assert_eq!(added["sourceCount"], 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_later_fingerprint_change_is_reported_and_the_pin_is_kept() {
    let changed = "1111111111111111111111111111111111111111111111111111111111111111";
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind test server");
    let address = listener.local_addr().expect("local address");
    let requests = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let server = tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let requests = requests.clone();
            tokio::spawn(async move {
                // Read the request head before replying, like serve().
                let _ = read_request_head(&mut socket).await;
                let request_number = requests.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                let payload = if request_number == 1 {
                    INLINE.to_vec()
                } else {
                    index_with(changed, None)
                };
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    payload.len()
                );
                let _ = socket.write_all(header.as_bytes()).await;
                let _ = socket.write_all(&payload).await;
                let _ = socket.shutdown().await;
            });
        }
    });
    let dir = data_dir("trust-change");
    let url = format!("http://{address}/index.pb");
    let first = cli(dir.path())
        .arg("repo")
        .arg("add")
        .arg(&url)
        .output()
        .expect("first add");
    let second = cli(dir.path())
        .arg("repo")
        .arg("add")
        .arg(&url)
        .output()
        .expect("second add");
    let third = cli(dir.path())
        .arg("--json")
        .arg("repo")
        .arg("add")
        .arg(&url)
        .output()
        .expect("third add");
    server.abort();

    assert!(
        first.status.success(),
        "first add failed with status {:?}: stdout={} stderr={}",
        first.status,
        String::from_utf8_lossy(&first.stdout),
        String::from_utf8_lossy(&first.stderr)
    );
    assert_eq!(
        second.status.code(),
        Some(zxcp_core::EXIT_TRUST_CONFIRMATION_REQUIRED)
    );
    assert!(
        String::from_utf8_lossy(&second.stderr).contains("fingerprint changed"),
        "{}",
        String::from_utf8_lossy(&second.stderr)
    );
    assert_eq!(
        third.status.code(),
        Some(zxcp_core::EXIT_TRUST_CONFIRMATION_REQUIRED)
    );
    let failure: Value = serde_json::from_slice(&third.stdout).expect("JSON failure object");
    assert_eq!(failure["code"], "trust_confirmation_required");
    assert_eq!(failure["ok"], false);
    assert_eq!(failure["details"]["pinnedFingerprint"], FINGERPRINT);
    assert_eq!(
        failure["details"]["candidateFingerprint"],
        "1111111111111111111111111111111111111111111111111111111111111111"
    );
    let listed = json_output(&["repo", "list"], dir.path());
    assert_eq!(listed["repositories"][0]["fingerprint"], FINGERPRINT);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_changed_fingerprint_wins_over_a_failing_second_fetch() {
    let changed = "1111111111111111111111111111111111111111111111111111111111111111";
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind test server");
    let address = listener.local_addr().expect("local address");
    let requests = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let fetched = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let recorded = std::sync::Arc::clone(&fetched);
    let server = tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let requests = requests.clone();
            let recorded = std::sync::Arc::clone(&recorded);
            tokio::spawn(async move {
                // Read the request head before replying, like serve().
                let request = read_request_head(&mut socket).await;
                let request = String::from_utf8_lossy(&request);
                let requested_path = request.split_whitespace().nth(1).unwrap_or("/").to_owned();
                recorded
                    .lock()
                    .expect("recorded paths")
                    .push(requested_path.clone());
                let target = socket.local_addr().expect("local address");
                let missing_url = format!("http://{target}/missing.pb");
                let (status, payload) = if requested_path == "/missing.pb" {
                    ("404 Not Found", b"not found".to_vec())
                } else {
                    let request_number =
                        requests.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                    let payload = if request_number == 1 {
                        INLINE.to_vec()
                    } else {
                        index_with(changed, Some(missing_url))
                    };
                    ("200 OK", payload)
                };
                let header = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    payload.len()
                );
                let _ = socket.write_all(header.as_bytes()).await;
                let _ = socket.write_all(&payload).await;
                let _ = socket.shutdown().await;
            });
        }
    });
    // The named missing list must fail if it is ever requested, so a fetch
    // attempted before the pin check cannot succeed silently. Probe the
    // fixture directly, then clear the log so only CLI fetches are asserted.
    {
        let mut socket = TcpStream::connect(address).await.expect("connect probe");
        socket
            .write_all(b"GET /missing.pb HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .await
            .expect("write probe");
        let mut response = Vec::new();
        socket.read_to_end(&mut response).await.expect("read probe");
        let response = String::from_utf8_lossy(&response);
        assert!(
            response.contains("HTTP/1.1 404"),
            "probe response: {response}"
        );
    }
    fetched.lock().expect("recorded paths").clear();
    let dir = data_dir("trust-before-second-fetch");
    let url = format!("http://{address}/index.pb");
    let first = cli(dir.path())
        .arg("repo")
        .arg("add")
        .arg(&url)
        .output()
        .expect("first add");
    let second = cli(dir.path())
        .arg("--json")
        .arg("repo")
        .arg("add")
        .arg(&url)
        .output()
        .expect("second add");
    server.abort();

    assert!(
        first.status.success(),
        "first add failed with status {:?}: stdout={} stderr={}",
        first.status,
        String::from_utf8_lossy(&first.stdout),
        String::from_utf8_lossy(&first.stderr)
    );
    assert_eq!(
        second.status.code(),
        Some(zxcp_core::EXIT_TRUST_CONFIRMATION_REQUIRED)
    );
    let failure: Value = serde_json::from_slice(&second.stdout).expect("JSON failure object");
    assert_eq!(failure["code"], "trust_confirmation_required");
    let fetched_paths = fetched.lock().expect("recorded paths").clone();
    assert_eq!(
        fetched_paths
            .iter()
            .filter(|path| path.as_str() == "/missing.pb")
            .count(),
        0,
        "fetched: {fetched_paths:?}"
    );
    assert_eq!(
        fetched_paths,
        vec!["/index.pb".to_owned(), "/index.pb".to_owned()],
        "fetched: {fetched_paths:?}"
    );
    let listed = json_output(&["repo", "list"], dir.path());
    assert_eq!(listed["repositories"][0]["fingerprint"], FINGERPRINT);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unconfirmed_fingerprint_exits_four_and_stores_nothing() {
    let (base, server) = serve(|_| vec![("/index.pb", NO_KEY.to_vec())]).await;
    let dir = data_dir("no-key");
    let output = cli(dir.path())
        .arg("--json")
        .arg("repo")
        .arg("add")
        .arg(format!("{base}/index.pb"))
        .output()
        .expect("run repo add");
    server.abort();

    assert_eq!(
        output.status.code(),
        Some(zxcp_core::EXIT_TRUST_CONFIRMATION_REQUIRED)
    );
    let failure: Value = serde_json::from_slice(&output.stdout).expect("JSON failure object");
    assert_eq!(failure["code"], "trust_confirmation_required");
    let listed = json_output(&["repo", "list"], dir.path());
    assert_eq!(listed["repositories"].as_array().expect("array").len(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn repo_add_after_key_removal_reports_the_pinned_fingerprint() {
    let (base, server) = serve(|_| vec![("/index.pb", NO_KEY.to_vec())]).await;
    let dir = data_dir("add-key-removed");
    {
        let mut store = Store::open(dir.path().join("zxcp.sqlite3")).expect("open database");
        store
            .add_repository(
                &Repository {
                    name: "Comic Repository".to_owned(),
                    index_url: format!("{base}/index.pb"),
                    badge: "verified".to_owned(),
                    website: "https://example.test".to_owned(),
                    signing_key: FINGERPRINT.to_owned(),
                },
                &[],
            )
            .expect("seed pinned repository");
    }
    let output = cli(dir.path())
        .arg("--json")
        .arg("repo")
        .arg("add")
        .arg(format!("{base}/index.pb"))
        .output()
        .expect("run repo add");
    server.abort();

    assert_eq!(
        output.status.code(),
        Some(zxcp_core::EXIT_TRUST_CONFIRMATION_REQUIRED)
    );
    let failure: Value = serde_json::from_slice(&output.stdout).expect("JSON failure object");
    assert_eq!(failure["code"], "trust_confirmation_required");
    assert_eq!(failure["details"]["pinnedFingerprint"], FINGERPRINT);
    assert_eq!(failure["details"]["candidateFingerprint"], "NO_SIGNING_KEY");
    let store = Store::open(dir.path().join("zxcp.sqlite3")).expect("reopen database");
    assert_eq!(
        store
            .find_repository(&format!("{base}/index.pb"))
            .expect("find repository")
            .expect("repository exists")
            .signing_key,
        FINGERPRINT
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn repo_list_prints_a_table_with_name_url_and_fingerprint() {
    let (base, server) = serve(|_| vec![("/index.pb", INLINE.to_vec())]).await;
    let dir = data_dir("table");
    let added = cli(dir.path())
        .arg("repo")
        .arg("add")
        .arg(format!("{base}/index.pb"))
        .output()
        .expect("run repo add");
    let listed = cli(dir.path())
        .arg("repo")
        .arg("list")
        .output()
        .expect("repo list");
    server.abort();

    assert!(added.status.success());
    let table = String::from_utf8_lossy(&listed.stdout);
    assert!(table.contains("NAME"), "{table}");
    assert!(table.contains("Comic Repository"), "{table}");
    assert!(table.contains(&format!("{base}/index.pb")), "{table}");
    assert!(table.contains(FINGERPRINT), "{table}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_query_bearing_base_url_keeps_the_query_on_the_index_url() {
    let (base, server) = serve(|_| vec![("/short/index.pb?ref=main", INLINE.to_vec())]).await;
    let dir = data_dir("query-url");
    let output = cli(dir.path())
        .arg("repo")
        .arg("add")
        .arg(format!("{base}/short?ref=main"))
        .output()
        .expect("run repo add");
    server.abort();

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let listed = json_output(&["repo", "list"], dir.path());
    assert_eq!(
        listed["repositories"][0]["indexUrl"],
        format!("{base}/short/index.pb?ref=main")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stalled_index_server_fails_instead_of_hanging() {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind stalled server");
    let address = listener.local_addr().expect("local address");
    let (drip_tx, mut drip_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
    let server = tokio::spawn(async move {
        if let Ok((mut socket, _)) = listener.accept().await {
            // Read the request head before replying, like serve().
            let _ = read_request_head(&mut socket).await;
            let header = "HTTP/1.1 200 OK\r\nContent-Length: 1000000\r\nConnection: close\r\n\r\n";
            let _ = socket.write_all(header.as_bytes()).await;
            while drip_rx.recv().await.is_some() {
                let _ = socket.write_all(b"x").await;
            }
        }
    });
    let dripper = tokio::spawn(async move {
        let mut ticks = tokio::time::interval(Duration::from_secs(1));
        ticks.tick().await;
        for _ in 0..40 {
            if drip_tx.send(()).is_err() {
                break;
            }
            ticks.tick().await;
        }
    });
    let dir = data_dir("stalled");
    let started = Instant::now();
    let output = cli(dir.path())
        .arg("repo")
        .arg("add")
        .arg(format!("http://{address}/index.pb"))
        .output()
        .expect("run repo add");

    assert!(!output.status.success());
    assert!(
        started.elapsed() < Duration::from_secs(45),
        "a slow drip must still be bounded by the global timeout"
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("cannot fetch"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    server.abort();
    dripper.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn an_oversized_index_response_is_rejected() {
    let oversized = vec![0u8; usize::try_from(MAX_INDEX_BYTES).expect("64-bit test target") + 1];
    let (base, server) = serve(|_| vec![("/index.pb", oversized)]).await;
    let dir = data_dir("oversized");
    let output = cli(dir.path())
        .arg("repo")
        .arg("add")
        .arg(format!("{base}/index.pb"))
        .output()
        .expect("run repo add");
    server.abort();

    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("exceeds maximum size"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_non_protobuf_index_is_rejected_with_a_clear_error() {
    let (base, server) = serve(|_| vec![("/index.pb", NOT_GZIP.to_vec())]).await;
    let dir = data_dir("garbage");
    let output = cli(dir.path())
        .arg("repo")
        .arg("add")
        .arg(format!("{base}/index.pb"))
        .output()
        .expect("run repo add");
    server.abort();

    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("not a valid gzip protobuf"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

struct FailingWriter;

impl std::io::Write for FailingWriter {
    fn write(&mut self, _bytes: &[u8]) -> std::io::Result<usize> {
        Err(std::io::Error::other("stdout is closed"))
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Err(std::io::Error::other("stdout is closed"))
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn repo_update_human_write_failure_exits_one() {
    use zxcp_cli::{Cli, Command as CliCommand, RepoCommand, no_confirmation, run_with_streams};

    let (base, server) = serve(|_| vec![("/index.pb", INLINE.to_vec())]).await;
    let dir = data_dir("update-write-failure");
    {
        let mut store = Store::open(dir.path().join("zxcp.sqlite3")).expect("open store");
        store
            .add_repository(
                &Repository {
                    name: "Comic Repository".to_owned(),
                    index_url: format!("{base}/index.pb"),
                    badge: "community".to_owned(),
                    website: "https://example.test".to_owned(),
                    signing_key: FINGERPRINT.to_owned(),
                },
                &[],
            )
            .expect("insert repository");
    }
    let cli = Cli {
        json: false,
        yes: false,
        data_dir: Some(dir.path().to_path_buf()),
        quiet: false,
        verbose: 0,
        no_color: false,
        no_progress: false,
        config: None,
        command: CliCommand::Repo {
            action: RepoCommand::Update,
        },
    };
    let mut stderr = Vec::new();
    let code = run_with_streams(
        cli,
        Box::new(|| Box::pin(async { Err(zxcp_bridge::BridgeError::JarNotEmbedded) })),
        &mut FailingWriter,
        &mut stderr,
        no_confirmation(),
    )
    .await;
    server.abort();

    assert_eq!(code, 1);
    let errors = String::from_utf8_lossy(&stderr);
    assert!(errors.contains("stdout is closed"), "stderr: {errors}");
}

#[tokio::test(flavor = "multi_thread")]
async fn repo_update_failure_retains_the_repository_url_in_json_and_human_output() {
    let (base, server) = serve(|_| {
        vec![
            ("/good/index.pb", INLINE.to_vec()),
            ("/bad/index.pb", NOT_GZIP.to_vec()),
        ]
    })
    .await;
    let dir = data_dir("update-failure-url");
    {
        let mut store = Store::open(dir.path().join("zxcp.sqlite3")).expect("open store");
        for (name, path) in [
            ("Alpha Repository", "/good/index.pb"),
            ("Beta Repository", "/bad/index.pb"),
        ] {
            store
                .add_repository(
                    &Repository {
                        name: name.to_owned(),
                        index_url: format!("{base}{path}"),
                        badge: "community".to_owned(),
                        website: "https://example.test".to_owned(),
                        signing_key: FINGERPRINT.to_owned(),
                    },
                    &[],
                )
                .expect("insert repository");
        }
    }
    let failing_url = format!("{base}/bad/index.pb");

    let json_run = cli(dir.path())
        .arg("--json")
        .args(["repo", "update"])
        .output()
        .expect("run repo update");
    assert_eq!(json_run.status.code(), Some(zxcp_core::EXIT_ERROR));
    let failure: Value = serde_json::from_slice(&json_run.stdout).expect("one JSON object");
    assert_eq!(failure["code"], "error");
    let failed = failure["details"]["failedRepositories"]
        .as_array()
        .expect("failed repository entries");
    assert_eq!(failed.len(), 1, "details: {failure}");
    assert_eq!(failed[0]["name"], "Beta Repository");
    assert_eq!(failed[0]["indexUrl"], failing_url);
    assert!(
        failed[0]["message"]
            .as_str()
            .is_some_and(|message| message.contains("not a valid gzip protobuf")),
        "details: {failure}"
    );
    let succeeded = failure["details"]["repositories"]
        .as_array()
        .expect("updated repository entries");
    assert_eq!(succeeded.len(), 1, "details: {failure}");
    assert_eq!(succeeded[0]["indexUrl"], format!("{base}/good/index.pb"));

    let human_run = cli(dir.path())
        .args(["repo", "update"])
        .output()
        .expect("run repo update");
    server.abort();

    assert_eq!(human_run.status.code(), Some(zxcp_core::EXIT_ERROR));
    let errors = String::from_utf8_lossy(&human_run.stderr);
    assert!(errors.contains(&failing_url), "stderr: {errors}");
    assert!(errors.contains("Beta Repository"), "stderr: {errors}");
}

#[test]
fn repo_list_with_a_closed_stdout_exits_one_without_panicking() {
    let dir = data_dir("closed-stdout");
    {
        let mut store = Store::open(dir.path().join("zxcp.sqlite3")).expect("open database");
        for index in 0..2000 {
            let repository = Repository {
                name: "Comic Repository".to_owned(),
                index_url: format!("https://example.test/{index}/index.pb"),
                badge: "community".to_owned(),
                website: "https://example.test".to_owned(),
                signing_key: FINGERPRINT.to_owned(),
            };
            store
                .add_repository(&repository, &[])
                .expect("insert repository");
        }
    }
    let mut child = cli(dir.path())
        .arg("repo")
        .arg("list")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn repo list");
    let stdout = child.stdout.take().expect("stdout pipe");
    let mut reader = std::io::BufReader::new(stdout);
    let mut first_line = String::new();
    reader.read_line(&mut first_line).expect("read first line");
    drop(reader);

    let status = child.wait().expect("wait for repo list");

    assert_eq!(status.code(), Some(1));
}

#[test]
fn repo_list_escapes_terminal_control_characters_in_repository_names() {
    let dir = data_dir("escape-name");
    {
        let mut store = Store::open(dir.path().join("zxcp.sqlite3")).expect("open database");
        store
            .add_repository(
                &Repository {
                    name: "Bad\u{1b}[31mRepo\nNext".to_owned(),
                    index_url: "https://example.test/index.pb".to_owned(),
                    badge: "community".to_owned(),
                    website: "https://example.test".to_owned(),
                    signing_key: FINGERPRINT.to_owned(),
                },
                &[],
            )
            .expect("insert repository");
    }

    let output = cli(dir.path())
        .arg("repo")
        .arg("list")
        .output()
        .expect("repo list");

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let table = String::from_utf8(output.stdout).expect("table is UTF-8");
    assert!(!table.contains('\u{1b}'), "raw escape in output: {table:?}");
    assert!(
        table.contains("\\u{001b}"),
        "escaped name missing: {table:?}"
    );
    assert!(
        table.contains("\\nNext"),
        "escaped newline missing: {table:?}"
    );
    assert_eq!(
        table.lines().count(),
        2,
        "table split by embedded newline: {table:?}"
    );
}
