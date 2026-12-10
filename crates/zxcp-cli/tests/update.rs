// SPDX-License-Identifier: GPL-3.0-or-later

//! Repository and extension update and removal observed through CLI dispatch and local servers.

mod common;

use std::{
    fs,
    io::Write as _,
    path::{Path, PathBuf},
    process::Command as StdCommand,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

use flate2::{Compression, write::GzEncoder};
use prost::Message;
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, duplex},
    net::TcpListener,
    task::JoinHandle,
};
use zxcp_bridge::{BoxedTransport, SpawnTransport};
use zxcp_cli::{
    Cli, Command, Confirmation, ExtCommand, RepoCommand, no_confirmation, run_with_streams,
};
use zxcp_core::{EXIT_BRIDGE_UNAVAILABLE, EXIT_TRUST_CONFIRMATION_REQUIRED};
use zxcp_ext::{
    ExtensionRecord, Repository, Store,
    index::{Extension, ExtensionList, Index, Resources, Source},
    store::InstalledExtension,
};

const FINGERPRINT: &str = "9add655a78e96c4ec7a53ef89dccb557cb5d767489fac5e785d671a5a75d4da2";
const OTHER: &str = "1111111111111111111111111111111111111111111111111111111111111111";
const NOT_GZIP: &[u8] = include_bytes!("../../zxcp-ext/tests/fixtures/index-not-gzip.bin");
const NO_KEY: &[u8] = include_bytes!("../../zxcp-ext/tests/fixtures/index-no-signing-key.pb.gz");

fn test_dir(name: &str) -> tempfile::TempDir {
    common::test_dir(&format!("cli-update-{name}"))
}

fn cli(data_dir: &Path) -> StdCommand {
    let mut command = StdCommand::new(env!("CARGO_BIN_EXE_zxcp"));
    command.arg("--data-dir").arg(data_dir);
    command
}

fn index_bytes(key: &str, entries: &[(&str, i64, &str, Option<&str>)]) -> Vec<u8> {
    let extensions = entries
        .iter()
        .map(|(package, code, library, jar)| Extension {
            name: format!("{package} Name"),
            package_name: (*package).to_owned(),
            extension_lib: (*library).to_owned(),
            version_code: *code,
            version_name: format!("{library}.{code}"),
            resources: jar.map(|url| Resources {
                jar_url: Some(url.to_owned()),
                ..Resources::default()
            }),
            ..Extension::default()
        })
        .collect();
    let index = Index {
        name: "Comic Repository".to_owned(),
        signing_key: key.to_owned(),
        extension_list: Some(ExtensionList { extensions }),
        ..Index::default()
    };
    let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
    encoder
        .write_all(&index.encode_to_vec())
        .expect("encode index");
    encoder.finish().expect("finish index")
}

async fn serve_indices(payloads: Vec<Vec<u8>>) -> (String, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind test server");
    let address = listener.local_addr().expect("local address");
    let requests = Arc::new(Mutex::new(0usize));
    let handle = tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let index = {
                let mut counter = requests.lock().expect("request counter");
                let index = *counter;
                *counter += 1;
                index
            };
            let payload = payloads
                .get(index)
                .or_else(|| payloads.last())
                .cloned()
                .unwrap_or_default();
            tokio::spawn(async move {
                let mut buffer = [0u8; 4096];
                let _ = socket.read(&mut buffer).await;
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
    (format!("http://{address}/index.pb"), handle)
}

async fn serve_artifact(body: Vec<u8>) -> (String, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind artifact server");
    let address = listener.local_addr().expect("local address");
    let handle = tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let body = body.clone();
            tokio::spawn(async move {
                let mut buffer = [0u8; 4096];
                let _ = socket.read(&mut buffer).await;
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = socket.write_all(header.as_bytes()).await;
                let _ = socket.write_all(&body).await;
                let _ = socket.shutdown().await;
            });
        }
    });
    (format!("http://{address}/extension.jar"), handle)
}

async fn dispatch(cli: Cli, confirmation: Confirmation) -> (i32, String, String) {
    dispatch_with(cli, verifying(&[]), confirmation).await
}

async fn dispatch_with(
    cli: Cli,
    factory: SpawnTransport,
    confirmation: Confirmation,
) -> (i32, String, String) {
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let code = run_with_streams(cli, factory, &mut stdout, &mut stderr, confirmation).await;
    (
        code,
        String::from_utf8(stdout).expect("stdout is UTF-8"),
        String::from_utf8(stderr).expect("stderr is UTF-8"),
    )
}

fn verifying(digests: &[&str]) -> SpawnTransport {
    let digests: Vec<String> = digests.iter().map(|digest| (*digest).to_owned()).collect();
    Box::new(move || {
        let digests = digests.clone();
        let (client_side, bridge_side) = duplex(64 * 1024);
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
                let result = match message.get("method").and_then(Value::as_str) {
                    Some("initialize") => json!({
                        "protocolVersion": 1,
                        "bridgeVersion": "0.1.0",
                        "extensionLibVersions": [6],
                    }),
                    Some("verifyJar") => json!({ "signerDigests": digests }),
                    _ => continue,
                };
                let frame = json!({ "jsonrpc": "2.0", "id": id, "result": result });
                let mut bytes = serde_json::to_vec(&frame).expect("serialize response");
                bytes.push(b'\n');
                let _ = write.write_all(&bytes).await;
                let _ = write.flush().await;
            }
        });
        Box::pin(async move { Ok(Box::new(client_side) as BoxedTransport) })
    })
}

fn disconnecting_on_verify() -> SpawnTransport {
    Box::new(move || {
        let (client_side, bridge_side) = duplex(64 * 1024);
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
                let result = match message.get("method").and_then(Value::as_str) {
                    Some("initialize") => json!({
                        "protocolVersion": 1,
                        "bridgeVersion": "0.1.0",
                        "extensionLibVersions": [6],
                    }),
                    Some("verifyJar") => break,
                    _ => continue,
                };
                let frame = json!({ "jsonrpc": "2.0", "id": id, "result": result });
                let mut bytes = serde_json::to_vec(&frame).expect("serialize response");
                bytes.push(b'\n');
                let _ = write.write_all(&bytes).await;
                let _ = write.flush().await;
            }
        });
        Box::pin(async move { Ok(Box::new(client_side) as BoxedTransport) })
    })
}

fn parse_json(stdout: &str) -> Value {
    serde_json::from_str(stdout).expect("stdout is exactly one JSON object")
}

fn json_cli(arguments: &[&str], data_dir: &Path) -> Value {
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

async fn add_repo(data_dir: &Path, url: &str) -> i32 {
    let cli = Cli {
        json: false,
        yes: false,
        data_dir: Some(data_dir.to_path_buf()),
        quiet: false,
        verbose: 0,
        no_color: false,
        no_progress: false,
        config: None,
        command: Command::Repo {
            action: RepoCommand::Add {
                url: url.to_owned(),
            },
        },
    };
    dispatch(cli, no_confirmation()).await.0
}

fn repository(url: &str) -> Repository {
    Repository {
        name: "Comic Repository".to_owned(),
        index_url: url.to_owned(),
        badge: "verified".to_owned(),
        website: "https://repo.example.test".to_owned(),
        signing_key: FINGERPRINT.to_owned(),
    }
}

fn extension(package: &str, code: i64, library: &str, jar_url: Option<&str>) -> ExtensionRecord {
    ExtensionRecord {
        package: package.to_owned(),
        name: format!("{package} Name"),
        version_code: code,
        version_name: format!("{library}.{code}"),
        extension_lib: library.to_owned(),
        jar_url: jar_url.map(str::to_owned),
    }
}

fn seed_installed(data_dir: &Path, package: &str, code: i64, library: &str, jar: &Path) {
    fs::create_dir_all(jar.parent().expect("artifact directory")).expect("create directory");
    fs::write(jar, b"stored artifact").expect("write artifact");
    let store = Store::open(data_dir.join("zxcp.sqlite3")).expect("open database");
    store
        .insert_installed(&InstalledExtension {
            package: package.to_owned(),
            version_code: code,
            version_name: format!("{library}.{code}"),
            jar_path: jar.to_string_lossy().into_owned(),
            signer_fingerprint: FINGERPRINT.to_owned(),
            extension_lib: library.to_owned(),
        })
        .expect("seed installed extension");
}

fn repo_update(data_dir: &Path, json: bool, yes: bool) -> Cli {
    Cli {
        json,
        yes,
        data_dir: Some(data_dir.to_path_buf()),
        quiet: false,
        verbose: 0,
        no_color: false,
        no_progress: false,
        config: None,
        command: Command::Repo {
            action: RepoCommand::Update,
        },
    }
}

fn repo_remove(data_dir: &Path, name: &str, json: bool, yes: bool) -> Cli {
    Cli {
        json,
        yes,
        data_dir: Some(data_dir.to_path_buf()),
        quiet: false,
        verbose: 0,
        no_color: false,
        no_progress: false,
        config: None,
        command: Command::Repo {
            action: RepoCommand::Remove {
                name: Some(name.to_owned()),
                url: None,
            },
        },
    }
}

fn repo_remove_url(data_dir: &Path, url: &str, json: bool, yes: bool) -> Cli {
    Cli {
        json,
        yes,
        data_dir: Some(data_dir.to_path_buf()),
        quiet: false,
        verbose: 0,
        no_color: false,
        no_progress: false,
        config: None,
        command: Command::Repo {
            action: RepoCommand::Remove {
                name: None,
                url: Some(url.to_owned()),
            },
        },
    }
}

fn repo_add_cli(data_dir: &Path, url: &str, json: bool, yes: bool) -> Cli {
    Cli {
        json,
        yes,
        data_dir: Some(data_dir.to_path_buf()),
        quiet: false,
        verbose: 0,
        no_color: false,
        no_progress: false,
        config: None,
        command: Command::Repo {
            action: RepoCommand::Add {
                url: url.to_owned(),
            },
        },
    }
}

fn index_with_sources(key: &str, sources: &[(&str, &str, &str)]) -> Vec<u8> {
    // One extension alpha carrying the given (id, name, base_url) sources.
    let extension = Extension {
        name: "Alpha Name".to_owned(),
        package_name: "dev.example.alpha".to_owned(),
        extension_lib: "1.6".to_owned(),
        version_code: 1,
        version_name: "1.6.1".to_owned(),
        sources: sources
            .iter()
            .map(|(id, name, base_url)| Source {
                id: id.parse().expect("numeric source id"),
                name: (*name).to_owned(),
                language: "en".to_owned(),
                home_url: (*base_url).to_owned(),
                ..Source::default()
            })
            .collect(),
        ..Extension::default()
    };
    let index = Index {
        name: "Comic Repository".to_owned(),
        signing_key: key.to_owned(),
        extension_list: Some(ExtensionList {
            extensions: vec![extension],
        }),
        ..Index::default()
    };
    let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
    encoder
        .write_all(&index.encode_to_vec())
        .expect("encode index");
    encoder.finish().expect("finish index")
}

#[tokio::test(flavor = "multi_thread")]
async fn repo_update_reports_added_removed_and_changed_and_keeps_installed_rows() {
    let old = index_bytes(
        FINGERPRINT,
        &[
            (
                "dev.example.alpha",
                106_001,
                "1.6",
                Some("http://files.test/a.jar"),
            ),
            (
                "dev.example.beta",
                106_001,
                "1.6",
                Some("http://files.test/b.jar"),
            ),
        ],
    );
    let new = index_bytes(
        FINGERPRINT,
        &[
            (
                "dev.example.alpha",
                106_002,
                "1.6",
                Some("http://files.test/a2.jar"),
            ),
            (
                "dev.example.gamma",
                106_001,
                "1.6",
                Some("http://files.test/g.jar"),
            ),
        ],
    );
    let (url, server) = serve_indices(vec![old, new]).await;
    let dir = test_dir("diff");
    assert_eq!(add_repo(dir.path(), &url).await, 0);
    let jar = dir.path().join("extensions/beta.jar");
    seed_installed(dir.path(), "dev.example.beta", 106_001, "1.6", &jar);

    let (code, stdout, stderr) =
        dispatch(repo_update(dir.path(), true, false), no_confirmation()).await;
    server.abort();

    assert_eq!(code, 0, "stderr: {stderr}");
    let data = parse_json(&stdout);
    assert_eq!(data["command"], "repo update");
    let row = &data["repositories"][0];
    assert_eq!(row["name"], "Comic Repository");
    assert_eq!(row["added"], json!(["dev.example.gamma"]));
    assert_eq!(row["removed"], json!(["dev.example.beta"]));
    assert_eq!(row["changed"], json!(["dev.example.alpha"]));
    assert!(stderr.contains("added 1"), "stderr: {stderr}");
    let listed = json_cli(&["ext", "list"], dir.path());
    let published: Value = listed["extensions"]
        .as_array()
        .expect("extensions")
        .iter()
        .find(|item| item["package"] == "dev.example.alpha")
        .expect("alpha is listed")
        .clone();
    assert_eq!(published["versionCode"], 106_002);
    assert!(
        listed["extensions"]
            .as_array()
            .expect("extensions")
            .iter()
            .all(|item| item["package"] != "dev.example.beta")
    );
    let store = Store::open(dir.path().join("zxcp.sqlite3")).expect("reopen database");
    let installed = store
        .find_installed("dev.example.beta")
        .expect("find installed")
        .expect("installed row survives");
    assert_eq!(installed.version_code, 106_001);
    assert_eq!(installed.signer_fingerprint, FINGERPRINT);
    assert_eq!(
        store
            .find_repository(&url)
            .expect("find repository")
            .expect("repository exists")
            .signing_key,
        FINGERPRINT
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn repo_update_human_output_stays_off_the_json_stream() {
    let index = index_bytes(FINGERPRINT, &[("dev.example.alpha", 1, "1.6", None)]);
    let (url, server) = serve_indices(vec![index]).await;
    let dir = test_dir("human");
    assert_eq!(add_repo(dir.path(), &url).await, 0);

    let (code, stdout, _) =
        dispatch(repo_update(dir.path(), false, false), no_confirmation()).await;
    server.abort();

    assert_eq!(code, 0);
    assert!(stdout.contains("added 0"), "stdout: {stdout}");
    assert!(!stdout.trim_start().starts_with('{'), "stdout: {stdout}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_changed_index_fingerprint_is_held_and_exits_four() {
    let old = index_bytes(FINGERPRINT, &[("dev.example.alpha", 1, "1.6", None)]);
    let changed = index_bytes(OTHER, &[("dev.example.alpha", 2, "1.6", None)]);
    let (url, server) = serve_indices(vec![old, changed]).await;
    let dir = test_dir("held-key");
    assert_eq!(add_repo(dir.path(), &url).await, 0);

    let (code, stdout, stderr) =
        dispatch(repo_update(dir.path(), true, false), no_confirmation()).await;
    server.abort();

    assert_eq!(code, EXIT_TRUST_CONFIRMATION_REQUIRED);
    let error = parse_json(&stdout);
    assert_eq!(error["code"], "trust_confirmation_required");
    assert_eq!(error["details"]["pinnedFingerprint"], FINGERPRINT);
    assert_eq!(error["details"]["candidateFingerprint"], OTHER);
    assert!(stderr.contains("fingerprint changed"), "stderr: {stderr}");
    let store = Store::open(dir.path().join("zxcp.sqlite3")).expect("reopen database");
    assert_eq!(
        store
            .find_repository(&url)
            .expect("find repository")
            .expect("repository exists")
            .signing_key,
        FINGERPRINT
    );
    assert_eq!(
        store.list_indexed_by_repository(&url).expect("index rows")[0].version_code,
        1
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn yes_accepts_a_changed_index_fingerprint_and_stores_the_new_index() {
    let old = index_bytes(FINGERPRINT, &[("dev.example.alpha", 1, "1.6", None)]);
    let changed = index_bytes(OTHER, &[("dev.example.alpha", 2, "1.6", None)]);
    let (url, server) = serve_indices(vec![old, changed]).await;
    let dir = test_dir("accepted-key");
    assert_eq!(add_repo(dir.path(), &url).await, 0);

    let (code, stdout, stderr) =
        dispatch(repo_update(dir.path(), true, true), no_confirmation()).await;
    server.abort();

    assert_eq!(code, 0, "stderr: {stderr}");
    let data = parse_json(&stdout);
    assert_eq!(
        data["repositories"][0]["changed"],
        json!(["dev.example.alpha"])
    );
    let store = Store::open(dir.path().join("zxcp.sqlite3")).expect("reopen database");
    assert_eq!(
        store
            .find_repository(&url)
            .expect("find repository")
            .expect("repository exists")
            .signing_key,
        OTHER
    );
    assert_eq!(
        store.list_indexed_by_repository(&url).expect("index rows")[0].version_code,
        2
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_injected_confirmation_accepts_a_changed_index_fingerprint() {
    let old = index_bytes(FINGERPRINT, &[("dev.example.alpha", 1, "1.6", None)]);
    let changed = index_bytes(OTHER, &[("dev.example.alpha", 2, "1.6", None)]);
    let (url, server) = serve_indices(vec![old, changed]).await;
    let dir = test_dir("injected-key");
    assert_eq!(add_repo(dir.path(), &url).await, 0);

    let (code, _, stderr) = dispatch(
        repo_update(dir.path(), false, false),
        Box::new(|prompt| prompt.contains(OTHER)),
    )
    .await;
    server.abort();

    assert_eq!(code, 0, "stderr: {stderr}");
    let store = Store::open(dir.path().join("zxcp.sqlite3")).expect("reopen database");
    assert_eq!(
        store
            .find_repository(&url)
            .expect("find repository")
            .expect("repository exists")
            .signing_key,
        OTHER
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn repo_update_without_a_tty_exits_four_instead_of_hanging() {
    let changed = index_bytes(OTHER, &[("dev.example.alpha", 2, "1.6", None)]);
    let (url, server) = serve_indices(vec![changed]).await;
    let dir = test_dir("no-tty");
    {
        let mut store = Store::open(dir.path().join("zxcp.sqlite3")).expect("open database");
        store
            .add_repository_with_extensions(
                &repository(&url),
                &[],
                &[extension("dev.example.alpha", 1, "1.6", None)],
            )
            .expect("seed repository");
    }
    let output = cli(dir.path())
        .arg("--json")
        .args(["repo", "update"])
        .output()
        .expect("run repo update");
    server.abort();

    assert_eq!(output.status.code(), Some(EXIT_TRUST_CONFIRMATION_REQUIRED));
    let error: Value = serde_json::from_slice(&output.stdout).expect("stdout is one JSON object");
    assert_eq!(error["code"], "trust_confirmation_required");
    assert_eq!(error["details"]["pinnedFingerprint"], FINGERPRINT);
    assert_eq!(error["details"]["candidateFingerprint"], OTHER);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_refetch_leaves_the_previous_index_and_pin_intact() {
    let old = index_bytes(FINGERPRINT, &[("dev.example.alpha", 1, "1.6", None)]);
    let (url, server) = serve_indices(vec![old, NOT_GZIP.to_vec()]).await;
    let dir = test_dir("failed-refetch");
    assert_eq!(add_repo(dir.path(), &url).await, 0);
    let before = json_cli(&["ext", "list"], dir.path());

    let (code, stdout, stderr) =
        dispatch(repo_update(dir.path(), true, false), no_confirmation()).await;
    server.abort();

    assert_eq!(code, 1, "stderr: {stderr}");
    let error = parse_json(&stdout);
    assert_eq!(error["code"], "error");
    assert_eq!(json_cli(&["ext", "list"], dir.path()), before);
    let store = Store::open(dir.path().join("zxcp.sqlite3")).expect("reopen database");
    assert_eq!(
        store
            .find_repository(&url)
            .expect("find repository")
            .expect("repository exists")
            .signing_key,
        FINGERPRINT
    );
}

#[test]
fn a_repository_removal_without_installed_extensions_needs_no_confirmation() {
    let dir = test_dir("remove-empty");
    {
        let mut store = Store::open(dir.path().join("zxcp.sqlite3")).expect("open database");
        store
            .add_repository_with_extensions(
                &repository("http://127.0.0.1:1/index.pb"),
                &[],
                &[extension("dev.example.alpha", 1, "1.6", None)],
            )
            .expect("seed repository");
    }
    let output = cli(dir.path())
        .arg("--json")
        .args(["repo", "remove", "Comic Repository"])
        .output()
        .expect("run repo remove");

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let data: Value = serde_json::from_slice(&output.stdout).expect("stdout is one JSON object");
    assert_eq!(data["command"], "repo remove");
    let store = Store::open(dir.path().join("zxcp.sqlite3")).expect("reopen database");
    assert_eq!(
        store.list_repositories().expect("list"),
        [] as [zxcp_ext::Repository; 0]
    );
}

#[test]
fn a_repository_removal_without_a_tty_fails_instead_of_hanging() {
    let dir = test_dir("remove-no-tty");
    let jar = dir.path().join("extensions/alpha.jar");
    fs::create_dir_all(jar.parent().expect("artifact directory")).expect("create directory");
    fs::write(&jar, b"artifact").expect("write artifact");
    {
        let mut store = Store::open(dir.path().join("zxcp.sqlite3")).expect("open database");
        let url = "http://127.0.0.1:1/index.pb";
        store
            .add_repository_with_extensions(
                &repository(url),
                &[],
                &[extension(
                    "dev.example.alpha",
                    1,
                    "1.6",
                    Some("http://files.test/a.jar"),
                )],
            )
            .expect("seed repository");
        store
            .insert_installed(&InstalledExtension {
                package: "dev.example.alpha".to_owned(),
                version_code: 1,
                version_name: "1.6.1".to_owned(),
                jar_path: jar.to_string_lossy().into_owned(),
                signer_fingerprint: FINGERPRINT.to_owned(),
                extension_lib: "1.6".to_owned(),
            })
            .expect("seed installed extension");
    }

    let output = cli(dir.path())
        .arg("--json")
        .args(["repo", "remove", "Comic Repository"])
        .output()
        .expect("run repo remove");

    assert_eq!(output.status.code(), Some(EXIT_TRUST_CONFIRMATION_REQUIRED));
    let error: Value = serde_json::from_slice(&output.stdout).expect("stdout is one JSON object");
    assert_eq!(error["code"], "confirmation_required");
    let store = Store::open(dir.path().join("zxcp.sqlite3")).expect("reopen database");
    assert_eq!(store.list_repositories().expect("list").len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_quiet_interactive_removal_declines_without_asking() {
    let dir = test_dir("quiet-declines");
    let jar = dir.path().join("extensions/alpha.jar");
    fs::create_dir_all(jar.parent().expect("artifact directory")).expect("create directory");
    fs::write(&jar, b"artifact").expect("write artifact");
    {
        let mut store = Store::open(dir.path().join("zxcp.sqlite3")).expect("open database");
        store
            .add_repository_with_extensions(
                &repository("http://127.0.0.1:1/index.pb"),
                &[],
                &[extension(
                    "dev.example.alpha",
                    1,
                    "1.6",
                    Some("http://files.test/a.jar"),
                )],
            )
            .expect("seed repository");
        store
            .insert_installed(&InstalledExtension {
                package: "dev.example.alpha".to_owned(),
                version_code: 1,
                version_name: "1.6.1".to_owned(),
                jar_path: jar.to_string_lossy().into_owned(),
                signer_fingerprint: FINGERPRINT.to_owned(),
                extension_lib: "1.6".to_owned(),
            })
            .expect("seed installed extension");
    }
    let mut cli = repo_remove(dir.path(), "Comic Repository", true, false);
    cli.quiet = true;
    let called = Arc::new(AtomicUsize::new(0));
    let observer = Arc::clone(&called);
    let confirmation: Confirmation = Box::new(move |_| {
        observer.fetch_add(1, Ordering::SeqCst);
        true
    });

    let (code, stdout, stderr) = dispatch(cli, confirmation).await;

    assert_eq!(code, EXIT_TRUST_CONFIRMATION_REQUIRED, "stderr: {stderr}");
    assert_eq!(
        called.load(Ordering::SeqCst),
        0,
        "quiet run asked for confirmation"
    );
    let error = parse_json(&stdout);
    assert_eq!(error["ok"], false);
    assert_eq!(error["code"], "confirmation_required");
    let store = Store::open(dir.path().join("zxcp.sqlite3")).expect("reopen database");
    assert_eq!(store.list_repositories().expect("list").len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn removing_a_repository_keeps_installed_extensions_after_confirmation() {
    let dir = test_dir("remove-confirmed");
    let jar = dir.path().join("extensions/alpha.jar");
    fs::create_dir_all(jar.parent().expect("artifact directory")).expect("create directory");
    fs::write(&jar, b"artifact").expect("write artifact");
    {
        let mut store = Store::open(dir.path().join("zxcp.sqlite3")).expect("open database");
        let url = "http://127.0.0.1:1/index.pb";
        store
            .add_repository_with_extensions(
                &repository(url),
                &[],
                &[extension(
                    "dev.example.alpha",
                    1,
                    "1.6",
                    Some("http://files.test/a.jar"),
                )],
            )
            .expect("seed repository");
        store
            .insert_installed(&InstalledExtension {
                package: "dev.example.alpha".to_owned(),
                version_code: 1,
                version_name: "1.6.1".to_owned(),
                jar_path: jar.to_string_lossy().into_owned(),
                signer_fingerprint: FINGERPRINT.to_owned(),
                extension_lib: "1.6".to_owned(),
            })
            .expect("seed installed extension");
    }

    let (declined, _, stderr) = dispatch(
        repo_remove(dir.path(), "Comic Repository", true, false),
        no_confirmation(),
    )
    .await;
    assert_eq!(
        declined, EXIT_TRUST_CONFIRMATION_REQUIRED,
        "stderr: {stderr}"
    );
    assert!(stderr.contains("installed"), "stderr: {stderr}");
    let (accepted, stdout, stderr) = dispatch(
        repo_remove(dir.path(), "Comic Repository", true, false),
        Box::new(|_| true),
    )
    .await;
    assert_eq!(accepted, 0, "stderr: {stderr}");
    let data = parse_json(&stdout);
    assert_eq!(data["keptInstalledExtensions"], 1);
    assert_eq!(data["removedInstalledExtensions"], 0);
    let store = Store::open(dir.path().join("zxcp.sqlite3")).expect("reopen database");
    assert_eq!(
        store.list_repositories().expect("list"),
        [] as [zxcp_ext::Repository; 0]
    );
    let installed = store
        .find_installed("dev.example.alpha")
        .expect("find installed")
        .expect("installed row survives");
    assert_eq!(installed.signer_fingerprint, FINGERPRINT);
    assert!(jar.exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn yes_bypasses_the_repository_removal_confirmation() {
    let dir = test_dir("remove-yes");
    let jar = dir.path().join("extensions/alpha.jar");
    fs::create_dir_all(jar.parent().expect("artifact directory")).expect("create directory");
    fs::write(&jar, b"artifact").expect("write artifact");
    {
        let mut store = Store::open(dir.path().join("zxcp.sqlite3")).expect("open database");
        let url = "http://127.0.0.1:1/index.pb";
        store
            .add_repository_with_extensions(
                &repository(url),
                &[],
                &[extension("dev.example.alpha", 1, "1.6", None)],
            )
            .expect("seed repository");
        store
            .insert_installed(&InstalledExtension {
                package: "dev.example.alpha".to_owned(),
                version_code: 1,
                version_name: "1.6.1".to_owned(),
                jar_path: jar.to_string_lossy().into_owned(),
                signer_fingerprint: FINGERPRINT.to_owned(),
                extension_lib: "1.6".to_owned(),
            })
            .expect("seed installed extension");
    }

    let (code, _, stderr) = dispatch(
        repo_remove(dir.path(), "Comic Repository", false, true),
        no_confirmation(),
    )
    .await;

    assert_eq!(code, 0, "stderr: {stderr}");
    let store = Store::open(dir.path().join("zxcp.sqlite3")).expect("reopen database");
    assert_eq!(
        store.list_repositories().expect("list"),
        [] as [zxcp_ext::Repository; 0]
    );
    assert!(
        store
            .find_installed("dev.example.alpha")
            .expect("find installed")
            .is_some()
    );
}

fn ext_update(data_dir: &Path, package: Option<&str>, all: bool, json: bool, yes: bool) -> Cli {
    Cli {
        json,
        yes,
        data_dir: Some(data_dir.to_path_buf()),
        quiet: false,
        verbose: 0,
        no_color: false,
        no_progress: false,
        config: None,
        command: Command::Ext {
            action: ExtCommand::Update {
                package: package.map(str::to_owned),
                all,
            },
        },
    }
}

fn ext_remove(data_dir: &Path, package: &str, json: bool, yes: bool) -> Cli {
    Cli {
        json,
        yes,
        data_dir: Some(data_dir.to_path_buf()),
        quiet: false,
        verbose: 0,
        no_color: false,
        no_progress: false,
        config: None,
        command: Command::Ext {
            action: ExtCommand::Remove {
                package: package.to_owned(),
            },
        },
    }
}

fn seed_catalog(data_dir: &Path, entries: &[ExtensionRecord]) {
    let mut store = Store::open(data_dir.join("zxcp.sqlite3")).expect("open database");
    store
        .add_repository_with_extensions(&repository("http://127.0.0.1:1/index.pb"), &[], entries)
        .expect("seed catalog");
}

fn installed_row(data_dir: &Path, package: &str) -> InstalledExtension {
    Store::open(data_dir.join("zxcp.sqlite3"))
        .expect("reopen database")
        .find_installed(package)
        .expect("find installed")
        .expect("installed row exists")
}

#[tokio::test(flavor = "multi_thread")]
async fn an_index_lookup_database_error_is_reported_instead_of_not_indexed() {
    let dir = test_dir("index-db-error");
    seed_catalog(
        dir.path(),
        &[extension("dev.example.alpha", 106_002, "1.6", None)],
    );
    let old_jar = dir.path().join("extensions/old.jar");
    seed_installed(dir.path(), "dev.example.alpha", 106_001, "1.6", &old_jar);
    rusqlite::Connection::open(dir.path().join("zxcp.sqlite3"))
        .expect("open database")
        .execute_batch("DROP TABLE index_extensions;")
        .expect("drop index table");

    let (code, stdout, stderr) = dispatch_with(
        ext_update(dir.path(), Some("dev.example.alpha"), false, true, false),
        verifying(&[]),
        no_confirmation(),
    )
    .await;

    assert_ne!(code, 0, "stdout: {stdout} stderr: {stderr}");
    let combined = format!("{stdout}{stderr}");
    assert!(
        combined.contains("database error"),
        "database error not reported: {combined}"
    );
    assert!(
        !combined.contains("no index entry"),
        "database error was hidden as not indexed: {combined}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn ext_update_without_a_package_or_all_is_a_usage_error_without_a_store_write() {
    for (name, package, all) in [
        ("neither", None, false),
        ("both", Some("dev.example.alpha"), true),
        ("empty-package", Some(""), false),
    ] {
        let dir = test_dir(&format!("update-usage-{name}"));
        let (code, stdout, stderr) = dispatch(
            ext_update(dir.path(), package, all, true, false),
            no_confirmation(),
        )
        .await;

        assert_eq!(code, 2, "{name}: stderr: {stderr}, stdout: {stdout}");
        let error = parse_json(&stdout);
        assert_eq!(error["code"], "usage", "{name}");
        assert_eq!(error["ok"], false, "{name}");
        assert!(
            !dir.path().join("zxcp.sqlite3").exists(),
            "{name}: validation created a store"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_database_error_during_the_update_scan_aborts_the_whole_scan() {
    // A database error while scanning update targets aborts the scan, so a
    // damaged store is not reported as a per-package outcome.
    let dir = test_dir("scan-db-abort");
    seed_catalog(
        dir.path(),
        &[extension("dev.example.alpha", 106_002, "1.6", None)],
    );
    let alpha_jar = dir.path().join("extensions/alpha.jar");
    let beta_jar = dir.path().join("extensions/beta.jar");
    seed_installed(dir.path(), "dev.example.alpha", 106_001, "1.6", &alpha_jar);
    seed_installed(dir.path(), "dev.example.beta", 106_001, "1.6", &beta_jar);
    rusqlite::Connection::open(dir.path().join("zxcp.sqlite3"))
        .expect("open database")
        .execute_batch("DROP TABLE index_extensions;")
        .expect("drop index table");

    let (code, stdout, stderr) = dispatch(
        ext_update(dir.path(), None, true, true, false),
        no_confirmation(),
    )
    .await;

    assert_eq!(code, 1, "stdout: {stdout} stderr: {stderr}");
    let error = parse_json(&stdout);
    assert_eq!(error["code"], "error");
    assert!(
        error["message"]
            .as_str()
            .is_some_and(|message| message.contains("database error")),
        "error: {error}"
    );
    assert_eq!(
        installed_row(dir.path(), "dev.example.alpha").version_code,
        106_001
    );
    assert_eq!(
        installed_row(dir.path(), "dev.example.beta").version_code,
        106_001
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_higher_version_code_is_updated_and_recorded() {
    let dir = test_dir("higher-code");
    let (url, server) = serve_artifact(b"new artifact".to_vec()).await;
    seed_catalog(
        dir.path(),
        &[extension("dev.example.alpha", 106_002, "1.6", Some(&url))],
    );
    let old_jar = dir.path().join("extensions/old.jar");
    seed_installed(dir.path(), "dev.example.alpha", 106_001, "1.6", &old_jar);

    let (code, stdout, stderr) = dispatch_with(
        ext_update(dir.path(), Some("dev.example.alpha"), false, true, false),
        verifying(&[FINGERPRINT]),
        no_confirmation(),
    )
    .await;
    server.abort();

    assert_eq!(code, 0, "stderr: {stderr}");
    let data = parse_json(&stdout);
    assert_eq!(data["command"], "ext update");
    assert_eq!(data["results"][0]["package"], "dev.example.alpha");
    assert_eq!(data["results"][0]["versionCode"], 106_002);
    assert_eq!(data["results"][0]["signerFingerprint"], FINGERPRINT);
    let stored = installed_row(dir.path(), "dev.example.alpha");
    assert_eq!(stored.version_code, 106_002);
    assert_eq!(stored.extension_lib, "1.6");
    assert_eq!(stored.signer_fingerprint, FINGERPRINT);
    assert!(Path::new(&stored.jar_path).exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn an_equal_code_with_a_higher_library_version_is_updated() {
    let dir = test_dir("higher-library");
    let (url, server) = serve_artifact(b"new artifact".to_vec()).await;
    seed_catalog(
        dir.path(),
        &[extension("dev.example.alpha", 106_001, "1.6", Some(&url))],
    );
    let old_jar = dir.path().join("extensions/old.jar");
    seed_installed(dir.path(), "dev.example.alpha", 106_001, "1.4", &old_jar);

    let (code, stdout, stderr) = dispatch_with(
        ext_update(dir.path(), Some("dev.example.alpha"), false, true, false),
        verifying(&[FINGERPRINT]),
        no_confirmation(),
    )
    .await;
    server.abort();

    assert_eq!(code, 0, "stderr: {stderr}");
    assert_eq!(parse_json(&stdout)["results"][0]["versionCode"], 106_001);
    let stored = installed_row(dir.path(), "dev.example.alpha");
    assert_eq!(stored.extension_lib, "1.6");
    assert!(Path::new(&stored.jar_path).exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_bridge_disconnect_during_verification_exits_five() {
    let dir = test_dir("verify-disconnect");
    let (url, server) = serve_artifact(b"new artifact".to_vec()).await;
    seed_catalog(
        dir.path(),
        &[extension("dev.example.alpha", 106_002, "1.6", Some(&url))],
    );
    let old_jar = dir.path().join("extensions/old.jar");
    seed_installed(dir.path(), "dev.example.alpha", 106_001, "1.6", &old_jar);

    let (code, stdout, stderr) = dispatch_with(
        ext_update(dir.path(), Some("dev.example.alpha"), false, true, false),
        disconnecting_on_verify(),
        no_confirmation(),
    )
    .await;
    server.abort();

    assert_eq!(code, EXIT_BRIDGE_UNAVAILABLE, "stderr: {stderr}");
    let data = parse_json(&stdout);
    assert_eq!(data["code"], "bridge_unavailable");
    assert_eq!(data["details"]["results"][0]["ok"], false);
    let message = data["details"]["results"][0]["message"]
        .as_str()
        .expect("failure message");
    assert!(
        message.contains("verify") && message.contains("bridge"),
        "message: {message}"
    );
    assert_eq!(
        installed_row(dir.path(), "dev.example.alpha").version_code,
        106_001
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lower_version_code_is_refused_without_touching_the_installed_row() {
    let dir = test_dir("lower-code");
    let (url, server) = serve_artifact(b"new artifact".to_vec()).await;
    seed_catalog(
        dir.path(),
        &[extension("dev.example.alpha", 106_000, "1.6", Some(&url))],
    );
    let old_jar = dir.path().join("extensions/old.jar");
    seed_installed(dir.path(), "dev.example.alpha", 106_001, "1.4", &old_jar);

    let (code, stdout, stderr) = dispatch_with(
        ext_update(dir.path(), Some("dev.example.alpha"), false, true, false),
        verifying(&[FINGERPRINT]),
        no_confirmation(),
    )
    .await;
    server.abort();

    assert_eq!(code, 1, "stderr: {stderr}");
    let data = parse_json(&stdout);
    assert_eq!(data["code"], "error");
    assert_eq!(data["details"]["results"][0]["ok"], false);
    assert!(
        data["details"]["results"][0]["message"]
            .as_str()
            .is_some_and(|message| message.contains("no newer version"))
    );
    let stored = installed_row(dir.path(), "dev.example.alpha");
    assert_eq!(stored.version_code, 106_001);
    assert_eq!(stored.extension_lib, "1.4");
    assert_eq!(stored.jar_path, old_jar.to_string_lossy());
    assert!(old_jar.exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn an_equal_code_with_a_lower_library_version_is_refused() {
    let dir = test_dir("lower-library");
    let (url, server) = serve_artifact(b"new artifact".to_vec()).await;
    seed_catalog(
        dir.path(),
        &[extension("dev.example.alpha", 106_001, "1.4", Some(&url))],
    );
    let old_jar = dir.path().join("extensions/old.jar");
    seed_installed(dir.path(), "dev.example.alpha", 106_001, "1.6", &old_jar);

    let (code, stdout, stderr) = dispatch_with(
        ext_update(dir.path(), Some("dev.example.alpha"), false, true, false),
        verifying(&[FINGERPRINT]),
        no_confirmation(),
    )
    .await;
    server.abort();

    assert_eq!(code, 1, "stderr: {stderr}");
    let data = parse_json(&stdout);
    assert_eq!(data["code"], "error");
    assert_eq!(data["details"]["results"][0]["ok"], false);
    assert_eq!(
        installed_row(dir.path(), "dev.example.alpha").extension_lib,
        "1.6"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_malformed_library_version_is_refused_at_an_equal_code() {
    let dir = test_dir("malformed-library");
    let (url, server) = serve_artifact(b"new artifact".to_vec()).await;
    seed_catalog(
        dir.path(),
        &[extension("dev.example.alpha", 106_001, "1.x", Some(&url))],
    );
    let old_jar = dir.path().join("extensions/old.jar");
    seed_installed(dir.path(), "dev.example.alpha", 106_001, "1.6", &old_jar);

    let (code, stdout, stderr) = dispatch_with(
        ext_update(dir.path(), Some("dev.example.alpha"), false, true, false),
        verifying(&[FINGERPRINT]),
        no_confirmation(),
    )
    .await;
    server.abort();

    assert_eq!(code, 1, "stderr: {stderr}");
    let data = parse_json(&stdout);
    assert_eq!(data["code"], "error");
    assert!(
        data["details"]["results"][0]["message"]
            .as_str()
            .is_some_and(|message| message.contains("invalid extension library version"))
    );
    assert_eq!(
        installed_row(dir.path(), "dev.example.alpha").extension_lib,
        "1.6"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_different_signer_is_refused_even_with_yes() {
    let dir = test_dir("mismatched-signer");
    let (url, server) = serve_artifact(b"new artifact".to_vec()).await;
    seed_catalog(
        dir.path(),
        &[extension("dev.example.alpha", 106_002, "1.6", Some(&url))],
    );
    let old_jar = dir.path().join("extensions/old.jar");
    seed_installed(dir.path(), "dev.example.alpha", 106_001, "1.6", &old_jar);

    let (code, stdout, stderr) = dispatch_with(
        ext_update(dir.path(), Some("dev.example.alpha"), false, true, true),
        verifying(&[OTHER]),
        no_confirmation(),
    )
    .await;
    server.abort();

    assert_eq!(code, EXIT_TRUST_CONFIRMATION_REQUIRED, "stderr: {stderr}");
    let data = parse_json(&stdout);
    assert_eq!(data["code"], "trust_confirmation_required");
    assert_eq!(data["details"]["results"][0]["ok"], false);
    assert!(
        data["details"]["results"][0]["message"]
            .as_str()
            .is_some_and(|message| message.contains("signer"))
    );
    let stored = installed_row(dir.path(), "dev.example.alpha");
    assert_eq!(stored.version_code, 106_001);
    assert_eq!(stored.signer_fingerprint, FINGERPRINT);
    assert_eq!(stored.jar_path, old_jar.to_string_lossy());
    let store = Store::open(dir.path().join("zxcp.sqlite3")).expect("reopen database");
    assert_eq!(
        store
            .find_repository("http://127.0.0.1:1/index.pb")
            .expect("find repository")
            .expect("repository exists")
            .signing_key,
        FINGERPRINT
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn updating_all_reports_each_outcome_and_exits_one_when_any_fails() {
    let dir = test_dir("all-mixed");
    let (url, server) = serve_artifact(b"new artifact".to_vec()).await;
    seed_catalog(
        dir.path(),
        &[
            extension("dev.example.alpha", 106_002, "1.6", Some(&url)),
            extension("dev.example.beta", 106_000, "1.6", Some(&url)),
        ],
    );
    let alpha_jar = dir.path().join("extensions/alpha.jar");
    let beta_jar = dir.path().join("extensions/beta.jar");
    seed_installed(dir.path(), "dev.example.alpha", 106_001, "1.6", &alpha_jar);
    seed_installed(dir.path(), "dev.example.beta", 106_001, "1.6", &beta_jar);

    let (code, stdout, stderr) = dispatch_with(
        ext_update(dir.path(), None, true, true, false),
        verifying(&[FINGERPRINT]),
        no_confirmation(),
    )
    .await;
    server.abort();

    assert_eq!(code, 1, "stderr: {stderr}");
    let data = parse_json(&stdout);
    assert_eq!(data["code"], "error");
    assert_eq!(
        data["details"]["results"]
            .as_array()
            .expect("results")
            .len(),
        2
    );
    assert_eq!(
        data["details"]["results"][0]["package"],
        "dev.example.alpha"
    );
    assert_eq!(data["details"]["results"][0]["ok"], true);
    assert_eq!(data["details"]["results"][1]["package"], "dev.example.beta");
    assert_eq!(data["details"]["results"][1]["ok"], false);
    assert_eq!(
        installed_row(dir.path(), "dev.example.alpha").version_code,
        106_002
    );
    assert_eq!(
        installed_row(dir.path(), "dev.example.beta").version_code,
        106_001
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn removing_an_extension_deletes_its_row_and_jar() {
    let dir = test_dir("remove-extension");
    let jar = dir.path().join("extensions/alpha.jar");
    seed_installed(dir.path(), "dev.example.alpha", 106_001, "1.6", &jar);

    let (code, stdout, stderr) = dispatch(
        ext_remove(dir.path(), "dev.example.alpha", true, true),
        no_confirmation(),
    )
    .await;

    assert_eq!(code, 0, "stderr: {stderr}");
    let data = parse_json(&stdout);
    assert_eq!(data["command"], "ext remove");
    assert_eq!(data["package"], "dev.example.alpha");
    assert!(!jar.exists());
    let store = Store::open(dir.path().join("zxcp.sqlite3")).expect("reopen database");
    assert!(
        store
            .find_installed("dev.example.alpha")
            .expect("find installed")
            .is_none()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_artifact_path_outside_the_data_directory_is_not_deleted() {
    let dir = test_dir("path-guard");
    let outside_dir = common::test_dir("cli-update-path-guard-outside");
    let outside = outside_dir.path().join("artifact");
    fs::write(&outside, b"artifact").expect("write artifact outside data directory");
    seed_installed(dir.path(), "dev.example.alpha", 106_001, "1.6", &outside);

    let (code, stdout, stderr) = dispatch(
        ext_remove(dir.path(), "dev.example.alpha", true, true),
        no_confirmation(),
    )
    .await;

    assert_eq!(code, 1, "stderr: {stderr}");
    let error = parse_json(&stdout);
    assert!(
        error["message"]
            .as_str()
            .is_some_and(|message| message.contains("outside the data directory"))
    );
    assert!(outside.exists());
    assert_eq!(
        installed_row(dir.path(), "dev.example.alpha").package,
        "dev.example.alpha"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_injected_confirmation_declines_extension_removal() {
    let dir = test_dir("remove-declined");
    let jar = dir.path().join("extensions/alpha.jar");
    seed_installed(dir.path(), "dev.example.alpha", 106_001, "1.6", &jar);

    let (code, stdout, stderr) = dispatch(
        ext_remove(dir.path(), "dev.example.alpha", true, false),
        Box::new(|prompt| {
            assert!(prompt.contains("dev.example.alpha"), "prompt: {prompt}");
            false
        }),
    )
    .await;

    assert_eq!(code, EXIT_TRUST_CONFIRMATION_REQUIRED, "stderr: {stderr}");
    let error = parse_json(&stdout);
    assert_eq!(error["code"], "confirmation_required");
    assert_eq!(error["details"]["package"], "dev.example.alpha");
    assert!(
        stderr.contains("remove installed extension"),
        "stderr: {stderr}"
    );
    assert!(jar.exists());
    assert_eq!(
        installed_row(dir.path(), "dev.example.alpha").package,
        "dev.example.alpha"
    );
}

#[test]
fn extension_removal_without_a_tty_fails_instead_of_hanging() {
    let dir = test_dir("remove-extension-no-tty");
    let jar = dir.path().join("extensions/alpha.jar");
    seed_installed(dir.path(), "dev.example.alpha", 106_001, "1.6", &jar);

    let output = cli(dir.path())
        .arg("--json")
        .args(["ext", "remove", "dev.example.alpha"])
        .output()
        .expect("run ext remove");

    assert_eq!(output.status.code(), Some(EXIT_TRUST_CONFIRMATION_REQUIRED));
    let error: Value = serde_json::from_slice(&output.stdout).expect("stdout is one JSON object");
    assert_eq!(error["code"], "confirmation_required");
    assert!(String::from_utf8_lossy(&output.stderr).contains("remove installed extension"));
    assert!(jar.exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn two_changed_keys_in_one_update_both_get_confirmed() {
    let second_key = "2222222222222222222222222222222222222222222222222222222222222222";
    let first = index_bytes(OTHER, &[("dev.example.alpha", 2, "1.6", None)]);
    let second = index_bytes(second_key, &[("dev.example.beta", 2, "1.6", None)]);
    let (base, server) = serve_indices(vec![first, second]).await;
    let dir = test_dir("two-keys");
    let first_url = format!("{base}/first/index.pb");
    let second_url = format!("{base}/second/index.pb");
    {
        let mut store = Store::open(dir.path().join("zxcp.sqlite3")).expect("open database");
        for (name, url, package) in [
            ("A Repository", &first_url, "dev.example.alpha"),
            ("B Repository", &second_url, "dev.example.beta"),
        ] {
            let mut repo = repository(url);
            repo.name = name.to_owned();
            store
                .add_repository_with_extensions(&repo, &[], &[extension(package, 1, "1.6", None)])
                .expect("seed repository");
        }
    }
    let seen = Arc::new(Mutex::new(0usize));
    let counter = Arc::clone(&seen);
    let confirmation: Confirmation = Box::new(move |_prompt| {
        let mut value = counter.lock().expect("count confirmations");
        *value += 1;
        true
    });

    let (code, stdout, stderr) = dispatch(repo_update(dir.path(), true, false), confirmation).await;
    server.abort();

    assert_eq!(code, 0, "stderr: {stderr}");
    assert_eq!(*seen.lock().expect("count confirmations"), 2);
    let data = parse_json(&stdout);
    assert_eq!(data["repositories"][0]["signingKeyAccepted"], true);
    assert_eq!(data["repositories"][1]["signingKeyAccepted"], true);
    let store = Store::open(dir.path().join("zxcp.sqlite3")).expect("reopen database");
    assert_eq!(
        store
            .find_repository(&first_url)
            .expect("find first")
            .expect("exists")
            .signing_key,
        OTHER
    );
    assert_eq!(
        store
            .find_repository(&second_url)
            .expect("find second")
            .expect("exists")
            .signing_key,
        second_key
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_rotated_key_between_confirmation_and_storage_is_not_fetched_twice() {
    let third = "2222222222222222222222222222222222222222222222222222222222222222";
    let old = index_bytes(FINGERPRINT, &[("dev.example.alpha", 1, "1.6", None)]);
    let first = index_bytes(OTHER, &[("dev.example.alpha", 2, "1.6", None)]);
    let rotated = index_bytes(third, &[("dev.example.alpha", 3, "1.6", None)]);
    let (url, server) = serve_indices(vec![old, first, rotated]).await;
    let dir = test_dir("rotated-key");
    assert_eq!(add_repo(dir.path(), &url).await, 0);

    let (code, stdout, stderr) =
        dispatch(repo_update(dir.path(), true, true), no_confirmation()).await;
    server.abort();

    assert_eq!(code, 0, "stderr: {stderr}");
    assert_eq!(
        parse_json(&stdout)["repositories"][0]["signingKeyAccepted"],
        true
    );
    let store = Store::open(dir.path().join("zxcp.sqlite3")).expect("reopen database");
    assert_eq!(
        store
            .find_repository(&url)
            .expect("find repository")
            .expect("repository exists")
            .signing_key,
        OTHER
    );
    assert_eq!(
        store.list_indexed_by_repository(&url).expect("index rows")[0].version_code,
        2
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn repo_update_diff_includes_source_changes() {
    let old = index_with_sources(FINGERPRINT, &[("1", "Alpha", "https://alpha.test")]);
    let new = index_with_sources(
        FINGERPRINT,
        &[
            ("1", "Alpha Renamed", "https://alpha.test"),
            ("2", "Beta", "https://beta.test"),
        ],
    );
    let (url, server) = serve_indices(vec![old, new]).await;
    let dir = test_dir("source-diff");
    assert_eq!(add_repo(dir.path(), &url).await, 0);

    let (code, stdout, stderr) =
        dispatch(repo_update(dir.path(), true, false), no_confirmation()).await;
    server.abort();

    assert_eq!(code, 0, "stderr: {stderr}");
    let row = &parse_json(&stdout)["repositories"][0];
    assert_eq!(row["sourcesAdded"], json!(["dev.example.alpha/2"]));
    assert_eq!(row["sourcesRemoved"], json!([]));
    assert_eq!(row["sourcesChanged"], json!(["dev.example.alpha/1"]));
    assert!(stderr.contains("sources added 1"), "stderr: {stderr}");
}

#[tokio::test(flavor = "multi_thread")]
async fn repo_add_yes_confirms_a_changed_fingerprint_and_prints_the_pin() {
    let old = index_bytes(FINGERPRINT, &[("dev.example.alpha", 1, "1.6", None)]);
    let changed = index_bytes(OTHER, &[("dev.example.alpha", 2, "1.6", None)]);
    let (url, server) = serve_indices(vec![old, changed]).await;
    let dir = test_dir("add-yes-changed");
    assert_eq!(add_repo(dir.path(), &url).await, 0);

    let (code, stdout, stderr) = dispatch(
        repo_add_cli(dir.path(), &url, false, true),
        no_confirmation(),
    )
    .await;
    server.abort();

    assert_eq!(code, 0, "stderr: {stderr}, stdout: {stdout}");
    assert!(
        stdout.contains(OTHER),
        "human output omits the pin: {stdout}"
    );
    let store = Store::open(dir.path().join("zxcp.sqlite3")).expect("reopen database");
    assert_eq!(
        store
            .find_repository(&url)
            .expect("find repository")
            .expect("repository exists")
            .signing_key,
        OTHER
    );
    assert_eq!(
        store.list_indexed_by_repository(&url).expect("index rows")[0].version_code,
        2
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn repo_add_prompt_confirms_a_changed_fingerprint() {
    let old = index_bytes(FINGERPRINT, &[("dev.example.alpha", 1, "1.6", None)]);
    let changed = index_bytes(OTHER, &[("dev.example.alpha", 2, "1.6", None)]);
    let (url, server) = serve_indices(vec![old, changed]).await;
    let dir = test_dir("add-prompt-changed");
    assert_eq!(add_repo(dir.path(), &url).await, 0);

    let (code, stdout, stderr) = dispatch(
        repo_add_cli(dir.path(), &url, true, false),
        Box::new(|prompt| {
            assert!(prompt.contains(OTHER), "prompt: {prompt}");
            true
        }),
    )
    .await;
    server.abort();

    assert_eq!(code, 0, "stderr: {stderr}, stdout: {stdout}");
    let data = parse_json(&stdout);
    assert_eq!(data["repository"]["fingerprint"], OTHER);
    let store = Store::open(dir.path().join("zxcp.sqlite3")).expect("reopen database");
    assert_eq!(
        store
            .find_repository(&url)
            .expect("find repository")
            .expect("repository exists")
            .signing_key,
        OTHER
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn repo_update_after_signing_key_removal_is_a_trust_failure_with_details() {
    let old = index_bytes(FINGERPRINT, &[("dev.example.alpha", 1, "1.6", None)]);
    let (url, server) = serve_indices(vec![old, NO_KEY.to_vec()]).await;
    let dir = test_dir("update-key-removed");
    assert_eq!(add_repo(dir.path(), &url).await, 0);

    let (code, stdout, stderr) =
        dispatch(repo_update(dir.path(), true, false), no_confirmation()).await;
    server.abort();

    assert_eq!(code, EXIT_TRUST_CONFIRMATION_REQUIRED, "stderr: {stderr}");
    let error = parse_json(&stdout);
    assert_eq!(error["code"], "trust_confirmation_required");
    assert_eq!(error["details"]["pinnedFingerprint"], FINGERPRINT);
    assert_eq!(error["details"]["candidateFingerprint"], "NO_SIGNING_KEY");
    assert!(
        error["details"]["repositories"].is_array(),
        "details: {error}"
    );
    let store = Store::open(dir.path().join("zxcp.sqlite3")).expect("reopen database");
    assert_eq!(
        store
            .find_repository(&url)
            .expect("find repository")
            .expect("repository exists")
            .signing_key,
        FINGERPRINT
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_approval_cannot_overwrite_a_pin_changed_while_the_prompt_was_open() {
    let third = "2222222222222222222222222222222222222222222222222222222222222222";
    let old = index_bytes(FINGERPRINT, &[("dev.example.alpha", 1, "1.6", None)]);
    let changed = index_bytes(OTHER, &[("dev.example.alpha", 2, "1.6", None)]);
    let (url, server) = serve_indices(vec![old, changed]).await;
    let dir = test_dir("prompt-pin-moved");
    assert_eq!(add_repo(dir.path(), &url).await, 0);
    let database = dir.path().join("zxcp.sqlite3");
    let moved_pin = third.to_owned();
    let callback_url = url.clone();
    let confirmation: Confirmation = Box::new(move |_prompt| {
        // Another run re-pins the repository while this prompt is open.
        let connection = rusqlite::Connection::open(&database).expect("open database");
        connection
            .execute(
                "UPDATE repos SET signing_key = ?1 WHERE index_url = ?2",
                rusqlite::params![moved_pin, callback_url],
            )
            .expect("move pin");
        true
    });

    let (code, stdout, stderr) = dispatch(repo_update(dir.path(), true, false), confirmation).await;
    server.abort();

    assert_eq!(code, EXIT_TRUST_CONFIRMATION_REQUIRED, "stderr: {stderr}");
    let error = parse_json(&stdout);
    assert_eq!(error["code"], "trust_confirmation_required");
    assert_eq!(error["details"]["candidateFingerprint"], third);
    let store = Store::open(dir.path().join("zxcp.sqlite3")).expect("reopen database");
    assert_eq!(
        store
            .find_repository(&url)
            .expect("find repository")
            .expect("repository exists")
            .signing_key,
        third
    );
    assert_eq!(
        store.list_indexed_by_repository(&url).expect("index rows")[0].version_code,
        1
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_changed_pin_is_detected_before_the_extension_list_is_fetched() {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind test server");
    let address = listener.local_addr().expect("local address");
    let paths = Arc::new(Mutex::new(Vec::<String>::new()));
    let recorded = Arc::clone(&paths);
    let old = index_bytes(FINGERPRINT, &[("dev.example.alpha", 1, "1.6", None)]);
    let server = tokio::spawn(async move {
        let mut requests = 0usize;
        while let Ok((mut socket, _)) = listener.accept().await {
            requests += 1;
            let payload = if requests == 1 {
                old.clone()
            } else {
                let changed_index = Index {
                    name: "Comic Repository".to_owned(),
                    signing_key: OTHER.to_owned(),
                    extension_list_url: Some(format!("http://{address}/extensionList.pb")),
                    ..Index::default()
                };
                let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
                encoder
                    .write_all(&changed_index.encode_to_vec())
                    .expect("encode index");
                encoder.finish().expect("finish index")
            };
            let recorded = Arc::clone(&recorded);
            tokio::spawn(async move {
                let mut buffer = [0u8; 4096];
                let read = socket.read(&mut buffer).await.expect("read request");
                let request = String::from_utf8_lossy(&buffer[..read]);
                let path = request.split_whitespace().nth(1).unwrap_or("/").to_owned();
                recorded.lock().expect("recorded paths").push(path);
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
    let dir = test_dir("pin-before-list");
    let url = format!("http://{address}/index.pb");
    assert_eq!(add_repo(dir.path(), &url).await, 0);
    paths.lock().expect("recorded paths").clear();

    let (code, stdout, stderr) =
        dispatch(repo_update(dir.path(), true, false), no_confirmation()).await;
    server.abort();

    assert_eq!(code, EXIT_TRUST_CONFIRMATION_REQUIRED, "stderr: {stderr}");
    assert_eq!(parse_json(&stdout)["code"], "trust_confirmation_required");
    let fetched = paths.lock().expect("recorded paths").clone();
    assert_eq!(
        fetched,
        vec!["/index.pb".to_owned()],
        "fetched: {fetched:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_repository_removed_during_refresh_is_not_recreated() {
    let dir = test_dir("vanished-during-refresh");
    let database = dir.path().join("zxcp.sqlite3");
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind test server");
    let address = listener.local_addr().expect("local address");
    let payload = index_bytes(FINGERPRINT, &[("dev.example.alpha", 1, "1.6", None)]);
    let delete_database = database.clone();
    let server = tokio::spawn(async move {
        let mut requests = 0usize;
        while let Ok((mut socket, _)) = listener.accept().await {
            requests += 1;
            if requests == 2 {
                // The repository is removed while the refresh fetch is in flight.
                let connection =
                    rusqlite::Connection::open(&delete_database).expect("open database");
                connection
                    .execute("DELETE FROM repos", [])
                    .expect("remove repository during refresh");
            }
            let payload = payload.clone();
            tokio::spawn(async move {
                let mut buffer = [0u8; 4096];
                let _ = socket.read(&mut buffer).await;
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
    let url = format!("http://{address}/index.pb");
    assert_eq!(add_repo(dir.path(), &url).await, 0);

    let (code, stdout, stderr) =
        dispatch(repo_update(dir.path(), true, false), no_confirmation()).await;
    server.abort();

    assert_eq!(code, 1, "stderr: {stderr}, stdout: {stdout}");
    let error = parse_json(&stdout);
    assert_eq!(error["code"], "error");
    assert!(
        error["message"]
            .as_str()
            .is_some_and(|message| message.contains("repository not found")),
        "error: {error}"
    );
    let store = Store::open(&database).expect("reopen database");
    assert_eq!(
        store.list_repositories().expect("list repositories"),
        [] as [zxcp_ext::Repository; 0],
        "refresh recreated the removed repository"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn one_of_two_same_name_repositories_can_be_removed_by_url() {
    let dir = test_dir("remove-by-url");
    let first_url = "http://127.0.0.1:1/index.pb";
    let second_url = "http://127.0.0.1:2/index.pb";
    let jar = dir.path().join("extensions/alpha.jar");
    {
        let mut store = Store::open(dir.path().join("zxcp.sqlite3")).expect("open database");
        let mut first = repository(first_url);
        first.name = "Comic".to_owned();
        let mut second = repository(second_url);
        second.name = "Comic".to_owned();
        store
            .add_repository_with_extensions(
                &first,
                &[],
                &[extension("dev.example.alpha", 1, "1.6", None)],
            )
            .expect("seed first repository");
        store
            .add_repository_with_extensions(
                &second,
                &[],
                &[extension("dev.example.beta", 1, "1.6", None)],
            )
            .expect("seed second repository");
    }
    seed_installed(dir.path(), "dev.example.alpha", 106_001, "1.6", &jar);

    let (code, stdout, stderr) = dispatch(
        repo_remove_url(dir.path(), first_url, true, true),
        no_confirmation(),
    )
    .await;

    assert_eq!(code, 0, "stderr: {stderr}, stdout: {stdout}");
    let data = parse_json(&stdout);
    assert_eq!(data["keptInstalledExtensions"], 1);
    assert_eq!(data["removedInstalledExtensions"], 0);
    assert_eq!(data["indexUrl"], first_url);
    let store = Store::open(dir.path().join("zxcp.sqlite3")).expect("reopen database");
    let remaining = store.list_repositories().expect("list repositories");
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].index_url, second_url);
    assert!(
        store
            .find_installed("dev.example.alpha")
            .expect("find installed")
            .is_some()
    );
}

#[test]
fn removing_an_ambiguous_repository_name_is_refused() {
    let dir = test_dir("ambiguous-repo");
    {
        let mut store = Store::open(dir.path().join("zxcp.sqlite3")).expect("open database");
        for index in 0..2 {
            let mut repo = repository(&format!("http://127.0.0.1:{index}/index.pb"));
            repo.name = "Comic".to_owned();
            store.add_repository(&repo, &[]).expect("seed repository");
        }
    }

    let output = cli(dir.path())
        .arg("--json")
        .args(["repo", "remove", "Comic"])
        .output()
        .expect("run repo remove");

    assert_eq!(output.status.code(), Some(1));
    let error: Value = serde_json::from_slice(&output.stdout).expect("stdout is one JSON object");
    let message = error["message"].as_str().expect("error message");
    assert!(
        message.contains("multiple repositories are named Comic"),
        "{message}"
    );
    assert!(message.contains("http://127.0.0.1:0/index.pb"), "{message}");
    assert!(message.contains("http://127.0.0.1:1/index.pb"), "{message}");
    assert!(message.contains("--url"), "{message}");
    assert_eq!(
        error["details"]["candidates"],
        json!(["http://127.0.0.1:0/index.pb", "http://127.0.0.1:1/index.pb"])
    );
    let store = Store::open(dir.path().join("zxcp.sqlite3")).expect("reopen database");
    assert_eq!(store.list_repositories().expect("list").len(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn repo_remove_without_a_selector_is_a_usage_error() {
    let dir = test_dir("remove-no-selector");
    let cli = Cli {
        json: true,
        yes: false,
        data_dir: Some(dir.path().to_path_buf()),
        quiet: false,
        verbose: 0,
        no_color: false,
        no_progress: false,
        config: None,
        command: Command::Repo {
            action: RepoCommand::Remove {
                name: None,
                url: None,
            },
        },
    };
    let (code, stdout, stderr) = dispatch(cli, no_confirmation()).await;
    assert_eq!(code, 2, "stderr: {stderr}");
    assert_eq!(parse_json(&stdout)["code"], "usage");
}

#[tokio::test(flavor = "multi_thread")]
async fn repo_remove_with_a_mismatched_name_and_url_is_a_usage_error() {
    let dir = test_dir("remove-mismatch");
    let url = "http://127.0.0.1:1/index.pb";
    {
        let mut repo = repository(url);
        repo.name = "Comic".to_owned();
        let mut store = Store::open(dir.path().join("zxcp.sqlite3")).expect("open database");
        store.add_repository(&repo, &[]).expect("seed repository");
    }
    let cli = Cli {
        json: true,
        yes: true,
        data_dir: Some(dir.path().to_path_buf()),
        quiet: false,
        verbose: 0,
        no_color: false,
        no_progress: false,
        config: None,
        command: Command::Repo {
            action: RepoCommand::Remove {
                name: Some("Other".to_owned()),
                url: Some(url.to_owned()),
            },
        },
    };
    let (code, stdout, stderr) = dispatch(cli, no_confirmation()).await;
    assert_eq!(code, 2, "stderr: {stderr}");
    assert_eq!(parse_json(&stdout)["code"], "usage");
    let store = Store::open(dir.path().join("zxcp.sqlite3")).expect("reopen database");
    assert_eq!(store.list_repositories().expect("list").len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn repo_remove_by_base_url_removes_the_index_repository() {
    let dir = test_dir("remove-by-base-url");
    let url = "http://127.0.0.1:1/index.pb";
    {
        let mut repo = repository(url);
        repo.name = "Comic".to_owned();
        let mut store = Store::open(dir.path().join("zxcp.sqlite3")).expect("open database");
        store.add_repository(&repo, &[]).expect("seed repository");
    }
    let (code, stdout, stderr) = dispatch(
        repo_remove_url(dir.path(), "http://127.0.0.1:1", true, true),
        no_confirmation(),
    )
    .await;
    assert_eq!(code, 0, "stderr: {stderr}, stdout: {stdout}");
    assert_eq!(parse_json(&stdout)["indexUrl"], url);
    let store = Store::open(dir.path().join("zxcp.sqlite3")).expect("reopen database");
    assert_eq!(store.list_repositories().expect("list").len(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn repo_add_with_an_empty_url_is_a_usage_error() {
    let dir = test_dir("add-empty-url");
    let (code, stdout, stderr) =
        dispatch(repo_add_cli(dir.path(), "", true, false), no_confirmation()).await;
    assert_eq!(code, 2, "stderr: {stderr}, stdout: {stdout}");
    assert_eq!(parse_json(&stdout)["code"], "usage");
}

#[tokio::test(flavor = "multi_thread")]
async fn repo_update_trust_failure_wins_over_an_earlier_general_failure() {
    // Aardvark fails to fetch (general error, recorded first by name order).
    // Zebra has a changed key and the prompt is declined. The trust outcome
    // is the reported failure either way, so the exit code does not depend
    // on repository names.
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind test server");
    let address = listener.local_addr().expect("local address");
    let changed = index_bytes(OTHER, &[("dev.example.alpha", 2, "1.6", None)]);
    let refreshed = index_bytes(FINGERPRINT, &[("dev.example.alpha", 2, "1.6", None)]);
    let server = tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let changed = changed.clone();
            let refreshed = refreshed.clone();
            tokio::spawn(async move {
                let mut buffer = [0u8; 4096];
                let read = socket.read(&mut buffer).await.expect("read request");
                let request = String::from_utf8_lossy(&buffer[..read]);
                let path = request.split_whitespace().nth(1).unwrap_or("/").to_owned();
                let (status, payload) = if path.starts_with("/zebra") {
                    ("200 OK", changed)
                } else if path.starts_with("/zulu") {
                    ("200 OK", refreshed)
                } else {
                    ("404 Not Found", b"not found".to_vec())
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
    let dir = test_dir("update-mixed-failures");
    let zulu_url = format!("http://{address}/zulu/index.pb");
    {
        let mut store = Store::open(dir.path().join("zxcp.sqlite3")).expect("open database");
        for (name, path) in [("Aardvark", "aardvark"), ("Zebra", "zebra")] {
            let mut repo = repository(&format!("http://{address}/{path}/index.pb"));
            repo.name = name.to_owned();
            store.add_repository(&repo, &[]).expect("seed repository");
        }
        let mut zulu = repository(&zulu_url);
        zulu.name = "Zulu".to_owned();
        store
            .add_repository_with_extensions(
                &zulu,
                &[],
                &[extension("dev.example.alpha", 1, "1.6", None)],
            )
            .expect("seed zulu repository");
    }

    let (code, stdout, stderr) =
        dispatch(repo_update(dir.path(), true, false), no_confirmation()).await;
    server.abort();

    assert_eq!(code, EXIT_TRUST_CONFIRMATION_REQUIRED, "stderr: {stderr}");
    let error = parse_json(&stdout);
    assert_eq!(error["code"], "trust_confirmation_required");
    assert_eq!(error["details"]["pinnedFingerprint"], FINGERPRINT);
    assert_eq!(error["details"]["candidateFingerprint"], OTHER);
    let store = Store::open(dir.path().join("zxcp.sqlite3")).expect("reopen database");
    assert_eq!(
        store
            .list_indexed_by_repository(&zulu_url)
            .expect("index rows")[0]
            .version_code,
        2,
        "repositories after the declined one must still refresh"
    );
}

fn relative_dir(name: &str) -> (tempfile::TempDir, PathBuf, PathBuf) {
    let root = PathBuf::from("zxcp");
    fs::create_dir_all(&root).expect("create relative test root");
    let dir = tempfile::Builder::new()
        .prefix(&format!("relative-{name}-"))
        .tempdir_in(&root)
        .expect("create relative data directory");
    let absolute = fs::canonicalize(dir.path()).expect("canonicalize relative directory");
    let relative = dir.path().to_path_buf();
    (dir, relative, absolute)
}

#[tokio::test(flavor = "multi_thread")]
async fn install_with_a_relative_data_dir_stores_an_absolute_jar_path() {
    let (_dir, relative, absolute) = relative_dir("install");
    let (url, server) = serve_artifact(b"artifact".to_vec()).await;
    seed_catalog(
        &absolute,
        &[extension("dev.example.alpha", 1, "1.6", Some(&url))],
    );
    let cli = Cli {
        json: true,
        yes: false,
        data_dir: Some(relative.clone()),
        quiet: false,
        verbose: 0,
        no_color: false,
        no_progress: false,
        config: None,
        command: Command::Ext {
            action: ExtCommand::Install {
                package: "dev.example.alpha".to_owned(),
            },
        },
    };

    let (code, stdout, stderr) =
        dispatch_with(cli, verifying(&[FINGERPRINT]), no_confirmation()).await;
    server.abort();

    assert_eq!(code, 0, "stderr: {stderr}");
    let jar_path = parse_json(&stdout)["jarPath"]
        .as_str()
        .expect("jar path")
        .to_owned();
    assert!(Path::new(&jar_path).is_absolute(), "jar path: {jar_path}");
    assert!(Path::new(&jar_path).exists());
    assert_eq!(
        installed_row(&absolute, "dev.example.alpha").jar_path,
        jar_path
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn update_and_remove_with_a_relative_data_dir() {
    let (_dir, relative, absolute) = relative_dir("update-remove");
    let (url, server) = serve_artifact(b"new artifact".to_vec()).await;
    seed_catalog(
        &absolute,
        &[extension("dev.example.alpha", 106_002, "1.6", Some(&url))],
    );
    let jar = absolute.join("extensions/alpha.jar");
    seed_installed(&absolute, "dev.example.alpha", 106_001, "1.6", &jar);

    let (code, stdout, stderr) = dispatch_with(
        ext_update(&relative, Some("dev.example.alpha"), false, true, false),
        verifying(&[FINGERPRINT]),
        no_confirmation(),
    )
    .await;
    server.abort();

    assert_eq!(code, 0, "stderr: {stderr}");
    assert_eq!(parse_json(&stdout)["results"][0]["versionCode"], 106_002);
    let updated = installed_row(&absolute, "dev.example.alpha");
    assert!(Path::new(&updated.jar_path).is_absolute());
    assert!(Path::new(&updated.jar_path).exists());

    let (code, _, stderr) = dispatch(
        ext_remove(&relative, "dev.example.alpha", true, true),
        no_confirmation(),
    )
    .await;

    assert_eq!(code, 0, "stderr: {stderr}");
    assert!(
        Store::open(absolute.join("zxcp.sqlite3"))
            .expect("reopen database")
            .find_installed("dev.example.alpha")
            .expect("find installed")
            .is_none()
    );
    assert!(!Path::new(&updated.jar_path).exists());
}
