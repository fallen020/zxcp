// SPDX-License-Identifier: GPL-3.0-or-later

//! Extension installation observed through CLI dispatch with a fake bridge and a local artifact.

mod common;
#[path = "../../zxcp-bridge/tests/common/respond.rs"]
mod respond;

use std::{
    collections::HashMap,
    fmt::Write as _,
    fs,
    io::Write,
    path::Path,
    process::Command as ToolCommand,
    sync::{Arc, Mutex},
};

use respond::{Reply, responding_factory};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, duplex},
    net::TcpListener,
    task::JoinHandle,
};
use zxcp_bridge::{BoxedTransport, BridgeError, SpawnTransport};
use zxcp_cli::{Cli, Command, Confirmation, ExtCommand, no_confirmation, run_with_streams};
use zxcp_core::{EXIT_BRIDGE_UNAVAILABLE, EXIT_TRUST_CONFIRMATION_REQUIRED};
use zxcp_ext::{ExtensionRecord, Repository, Store, index::NO_SIGNING_KEY};

const PACKAGE: &str = "dev.example.alpha";
const FINGERPRINT: &str = "9add655a78e96c4ec7a53ef89dccb557cb5d767489fac5e785d671a5a75d4da2";

fn test_dir(name: &str) -> tempfile::TempDir {
    common::test_dir(&format!("cli-install-{name}"))
}

fn tool(program: &str, arguments: &[&str]) -> String {
    let output = ToolCommand::new(program)
        .args(arguments)
        .output()
        .unwrap_or_else(|error| panic!("run {program}: {error}"));
    assert!(
        output.status.success(),
        "{program} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("tool output is UTF-8")
}

fn signed_jar(name: &str, alias: &str) -> (Vec<u8>, String) {
    let dir = test_dir(name);
    let store = dir.path().join(format!("{alias}.p12"));
    let store = store.to_str().expect("keystore path");
    tool(
        "keytool",
        &[
            "-genkeypair",
            "-alias",
            alias,
            "-keyalg",
            "RSA",
            "-keysize",
            "2048",
            "-validity",
            "1",
            "-dname",
            "CN=Signer",
            "-keystore",
            store,
            "-storetype",
            "PKCS12",
            "-storepass",
            "changeit",
            "-keypass",
            "changeit",
            "-noprompt",
        ],
    );
    let classes = dir.path().join("classes");
    fs::create_dir_all(&classes).expect("create classes directory");
    fs::write(classes.join("data.txt"), b"extension content\n").expect("write content");
    let jar = dir.path().join("extension.jar");
    tool(
        "jar",
        &[
            "--create",
            "--file",
            jar.to_str().expect("JAR path"),
            "-C",
            classes.to_str().expect("classes path"),
            "data.txt",
        ],
    );
    tool(
        "jarsigner",
        &[
            "-keystore",
            store,
            "-storepass",
            "changeit",
            jar.to_str().expect("JAR path"),
            alias,
        ],
    );
    let listing = tool(
        "keytool",
        &["-list", "-v", "-keystore", store, "-storepass", "changeit"],
    );
    let fingerprint = listing
        .lines()
        .find_map(|line| line.trim().strip_prefix("SHA256:").map(str::trim))
        .expect("certificate fingerprint")
        .replace(':', "")
        .to_lowercase();
    assert_eq!(fingerprint.len(), 64, "fingerprint has 64 hex characters");
    (fs::read(jar).expect("read signed JAR"), fingerprint)
}

fn hex(bytes: impl AsRef<[u8]>) -> String {
    let bytes = bytes.as_ref();
    let mut encoded = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(encoded, "{byte:02x}");
    }
    encoded
}

fn digest_map(jar: &[u8], digests: &[&str]) -> HashMap<String, Vec<String>> {
    HashMap::from([(
        hex(Sha256::digest(jar)),
        digests.iter().map(|digest| (*digest).to_owned()).collect(),
    )])
}

fn verifying_factory(digests: HashMap<String, Vec<String>>) -> SpawnTransport {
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
                    Some("verifyJar") => {
                        let path = message["params"]["jarPath"]
                            .as_str()
                            .unwrap_or_default()
                            .to_owned();
                        let bytes = tokio::fs::read(path).await.unwrap_or_default();
                        let signer_digests = digests
                            .get(&hex(Sha256::digest(&bytes)))
                            .cloned()
                            .unwrap_or_default();
                        json!({ "signerDigests": signer_digests })
                    }
                    _ => continue,
                };
                let response = json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": result,
                });
                let mut bytes = serde_json::to_vec(&response).expect("serialize response");
                bytes.push(b'\n');
                let _ = write.write_all(&bytes).await;
                let _ = write.flush().await;
            }
        });
        Box::pin(async move { Ok(Box::new(client_side) as BoxedTransport) })
    })
}

fn failing_factory() -> SpawnTransport {
    Box::new(|| Box::pin(async { Err(BridgeError::JarNotEmbedded) }))
}

fn rejecting_verification_factory() -> SpawnTransport {
    responding_factory(
        vec![(
            "verifyJar",
            Reply::Error {
                code: -32000,
                message: "JAR entry failed verification".to_owned(),
            },
        )],
        None,
    )
}

async fn serve_artifact(body: Vec<u8>) -> (String, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind test server");
    let address = listener.local_addr().expect("local address");
    let handle = tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let body = body.clone();
            tokio::spawn(async move {
                let mut buffer = [0u8; 4096];
                let _ = socket.read(&mut buffer).await.expect("read request");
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

fn seed_store(data_dir: &Path, signing_key: &str, jar_url: Option<&str>) {
    let repository = Repository {
        name: "Comic Repository".to_owned(),
        index_url: "http://127.0.0.1:1/index.pb".to_owned(),
        badge: String::new(),
        website: String::new(),
        signing_key: signing_key.to_owned(),
    };
    let extension = ExtensionRecord {
        package: PACKAGE.to_owned(),
        name: "Alpha Comics".to_owned(),
        version_code: 106_001,
        version_name: "1.6.1".to_owned(),
        extension_lib: "1.6".to_owned(),
        jar_url: jar_url.map(str::to_owned),
    };
    let mut store = Store::open(data_dir.join("zxcp.sqlite3")).expect("open database");
    store
        .add_repository_with_extensions(&repository, &[], &[extension])
        .expect("store fixture");
}

fn unpin_store(data_dir: &Path) {
    let connection =
        rusqlite::Connection::open(data_dir.join("zxcp.sqlite3")).expect("open database");
    connection
        .execute("UPDATE repos SET signing_key = ?1", [NO_SIGNING_KEY])
        .expect("unpin repository");
}

fn set_library_version(data_dir: &Path, version: &str) {
    let connection =
        rusqlite::Connection::open(data_dir.join("zxcp.sqlite3")).expect("open database");
    connection
        .execute("UPDATE index_extensions SET extension_lib = ?1", [version])
        .expect("set library version");
}

async fn install_with_confirmation(
    dir: &Path,
    json: bool,
    yes: bool,
    factory: SpawnTransport,
    confirmation: Confirmation,
) -> (i32, String, String) {
    let cli = Cli {
        json,
        yes,
        data_dir: Some(dir.to_path_buf()),
        quiet: false,
        verbose: 0,
        no_color: false,
        no_progress: false,
        config: None,
        command: Command::Ext {
            action: ExtCommand::Install {
                package: PACKAGE.to_owned(),
            },
        },
    };
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let code = run_with_streams(cli, factory, &mut stdout, &mut stderr, confirmation).await;
    (
        code,
        String::from_utf8(stdout).expect("stdout is UTF-8"),
        String::from_utf8(stderr).expect("stderr is UTF-8"),
    )
}

async fn install(
    dir: &Path,
    json: bool,
    yes: bool,
    factory: SpawnTransport,
) -> (i32, String, String) {
    install_with_confirmation(dir, json, yes, factory, no_confirmation()).await
}

fn parse_json(stdout: &str) -> Value {
    serde_json::from_str(stdout).expect("stdout is exactly one JSON object")
}

fn no_staging_files(root: &Path) -> bool {
    let staging = root.join("extensions/staging");
    !staging.exists()
        || fs::read_dir(staging)
            .expect("read staging directory")
            .next()
            .is_none()
}

fn no_published_jar(root: &Path) -> bool {
    let extensions = root.join("extensions");
    !extensions.exists()
        || fs::read_dir(extensions)
            .expect("read extensions directory")
            .filter_map(Result::ok)
            .all(|entry| entry.file_type().expect("file type").is_dir())
}

#[tokio::test]
async fn an_empty_package_is_a_usage_error_for_install_info_and_remove() {
    let dir = test_dir("empty-package");
    for action in [
        ExtCommand::Install {
            package: String::new(),
        },
        ExtCommand::Info {
            package: "  ".to_owned(),
        },
        ExtCommand::Remove {
            package: String::new(),
        },
    ] {
        let cli = Cli {
            json: true,
            yes: false,
            data_dir: Some(dir.path().to_path_buf()),
            quiet: false,
            verbose: 0,
            no_color: false,
            no_progress: false,
            config: None,
            command: Command::Ext { action },
        };
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let code = run_with_streams(
            cli,
            responding_factory(vec![], None),
            &mut stdout,
            &mut stderr,
            no_confirmation(),
        )
        .await;
        assert_eq!(code, 2, "stderr: {}", String::from_utf8_lossy(&stderr));
        let error = parse_json(&String::from_utf8(stdout).expect("stdout is UTF-8"));
        assert_eq!(error["code"], "usage");
        assert!(
            error["message"]
                .as_str()
                .is_some_and(|message| message.contains("package must not be empty")),
            "error: {error}"
        );
    }
    assert!(
        !dir.path().join("zxcp.sqlite3").exists(),
        "empty package created a store"
    );
}

#[tokio::test]
async fn a_signed_extension_is_installed_with_one_json_object() {
    let dir = test_dir("signed");
    let (jar, fingerprint) = signed_jar("signed-key", "signer");
    let (url, server) = serve_artifact(jar.clone()).await;
    seed_store(dir.path(), &fingerprint, Some(&url));

    let (code, stdout, stderr) = install(
        dir.path(),
        true,
        false,
        verifying_factory(digest_map(&jar, &[&fingerprint])),
    )
    .await;
    server.abort();

    assert_eq!(code, 0, "stderr: {stderr}");
    let data = parse_json(&stdout);
    assert_eq!(data["ok"], true);
    assert_eq!(data["command"], "ext install");
    assert_eq!(data["package"], PACKAGE);
    assert_eq!(data["versionCode"], 106_001);
    assert_eq!(data["versionName"], "1.6.1");
    assert_eq!(data["signerFingerprint"], fingerprint);
    assert_eq!(data["alreadyInstalled"], false);
    assert!(Path::new(data["jarPath"].as_str().expect("jar path")).exists());
    assert!(stderr.contains("installed"), "stderr: {stderr}");
    let stored = Store::open(dir.path().join("zxcp.sqlite3"))
        .expect("reopen database")
        .find_installed(PACKAGE)
        .expect("find row")
        .expect("row exists");
    assert_eq!(stored.signer_fingerprint, fingerprint);
}

#[tokio::test]
async fn installing_the_same_version_twice_is_a_no_op() {
    let dir = test_dir("twice");
    let (jar, fingerprint) = signed_jar("twice-key", "signer");
    let (url, server) = serve_artifact(jar.clone()).await;
    seed_store(dir.path(), &fingerprint, Some(&url));
    let factory = || verifying_factory(digest_map(&jar, &[&fingerprint]));
    let (first, _, _) = install(dir.path(), true, false, factory()).await;
    assert_eq!(first, 0);

    let (code, stdout, _) = install(dir.path(), true, false, factory()).await;
    server.abort();

    assert_eq!(code, 0);
    assert_eq!(parse_json(&stdout)["alreadyInstalled"], true);
}

#[tokio::test]
async fn an_unsigned_artifact_is_rejected_without_an_installed_row() {
    let dir = test_dir("unsigned");
    let (jar, fingerprint) = signed_jar("unsigned-key", "signer");
    let (url, server) = serve_artifact(jar.clone()).await;
    seed_store(dir.path(), &fingerprint, Some(&url));

    let (code, stdout, _) = install(
        dir.path(),
        true,
        false,
        verifying_factory(digest_map(&jar, &[])),
    )
    .await;
    server.abort();

    assert_eq!(code, 1);
    let error = parse_json(&stdout);
    assert_eq!(error["ok"], false);
    assert_eq!(error["code"], "error");
    assert!(
        error["message"]
            .as_str()
            .is_some_and(|m| m.contains("signer"))
    );
    assert!(
        Store::open(dir.path().join("zxcp.sqlite3"))
            .expect("reopen database")
            .find_installed(PACKAGE)
            .expect("find row")
            .is_none()
    );
    assert!(no_published_jar(dir.path()));
    assert!(no_staging_files(dir.path()));
}

#[tokio::test]
async fn a_signer_mismatch_exits_four_without_a_prompt() {
    let dir = test_dir("mismatch");
    let (_jar, pinned) = signed_jar("pinned-key", "signer");
    let (other, actual) = signed_jar("other-key", "other");
    let (url, server) = serve_artifact(other.clone()).await;
    seed_store(dir.path(), &pinned, Some(&url));

    let (code, stdout, _) = install(
        dir.path(),
        true,
        false,
        verifying_factory(digest_map(&other, &[&actual])),
    )
    .await;
    server.abort();

    assert_eq!(code, EXIT_TRUST_CONFIRMATION_REQUIRED);
    let error = parse_json(&stdout);
    assert_eq!(error["code"], "trust_confirmation_required");
    assert!(
        error["message"]
            .as_str()
            .is_some_and(|m| m.contains("confirmation"))
    );
    assert!(no_staging_files(dir.path()));
    assert!(no_published_jar(dir.path()));
}

#[tokio::test]
async fn an_injected_confirmation_cannot_accept_a_changed_signer() {
    let dir = test_dir("injected-confirmation");
    let (_jar, pinned) = signed_jar("injected-pinned-key", "signer");
    let (other, actual) = signed_jar("injected-other-key", "other");
    let (url, server) = serve_artifact(other.clone()).await;
    seed_store(dir.path(), &pinned, Some(&url));

    let (code, stdout, _) = install_with_confirmation(
        dir.path(),
        true,
        false,
        verifying_factory(digest_map(&other, &[&actual])),
        Box::new(|_| true),
    )
    .await;
    server.abort();

    assert_eq!(code, EXIT_TRUST_CONFIRMATION_REQUIRED, "stdout: {stdout}");
    assert_eq!(parse_json(&stdout)["code"], "trust_confirmation_required");
    let store = Store::open(dir.path().join("zxcp.sqlite3")).expect("reopen database");
    let repository = store
        .find_repository("http://127.0.0.1:1/index.pb")
        .expect("find repository")
        .expect("repository exists");
    assert_eq!(repository.signing_key, pinned, "install must not re-pin");
    assert!(no_published_jar(dir.path()));
}

#[tokio::test]
async fn yes_does_not_accept_a_changed_signer_or_repin_the_repository() {
    let dir = test_dir("changed-yes");
    let (_jar, pinned) = signed_jar("changed-pinned-key", "signer");
    let (other, actual) = signed_jar("changed-other-key", "other");
    let (url, server) = serve_artifact(other.clone()).await;
    seed_store(dir.path(), &pinned, Some(&url));

    let (code, stdout, _) = install(
        dir.path(),
        true,
        true,
        verifying_factory(digest_map(&other, &[&actual])),
    )
    .await;
    server.abort();

    assert_eq!(code, EXIT_TRUST_CONFIRMATION_REQUIRED, "stdout: {stdout}");
    assert_eq!(parse_json(&stdout)["code"], "trust_confirmation_required");
    assert!(no_staging_files(dir.path()));
    assert!(no_published_jar(dir.path()));
    let store = Store::open(dir.path().join("zxcp.sqlite3")).expect("reopen database");
    let repository = store
        .find_repository("http://127.0.0.1:1/index.pb")
        .expect("find repository")
        .expect("repository exists");
    assert_eq!(repository.signing_key, pinned, "install must not re-pin");
}

#[tokio::test]
async fn a_repository_without_a_pinned_key_needs_yes() {
    let dir = test_dir("no-key");
    let (jar, fingerprint) = signed_jar("no-key-signer", "signer");
    let (url, server) = serve_artifact(jar.clone()).await;
    seed_store(dir.path(), &fingerprint, Some(&url));
    unpin_store(dir.path());
    let factory = || verifying_factory(digest_map(&jar, &[&fingerprint]));

    let seen = Arc::new(Mutex::new(String::new()));
    let capture = Arc::clone(&seen);
    let (refused, refused_stdout, refused_stderr) = install_with_confirmation(
        dir.path(),
        true,
        false,
        factory(),
        Box::new(move |prompt| {
            *capture.lock().expect("capture is usable") = prompt.to_owned();
            false
        }),
    )
    .await;
    assert_eq!(refused, EXIT_TRUST_CONFIRMATION_REQUIRED);
    let refused_error = parse_json(&refused_stdout);
    assert_eq!(refused_error["code"], "trust_confirmation_required");
    assert_eq!(
        refused_error["details"]["candidateFingerprint"],
        fingerprint
    );
    let prompt = seen.lock().expect("capture is usable").clone();
    assert!(prompt.contains(&fingerprint), "prompt: {prompt}");
    assert!(
        refused_stderr.contains(&fingerprint),
        "stderr: {refused_stderr}"
    );

    let (accepted, accepted_stdout, _) = install(dir.path(), true, true, factory()).await;
    server.abort();

    assert_eq!(accepted, 0, "stdout: {accepted_stdout}");
    let store = Store::open(dir.path().join("zxcp.sqlite3")).expect("reopen database");
    assert_eq!(
        store
            .find_repository("http://127.0.0.1:1/index.pb")
            .expect("find repository")
            .expect("repository exists")
            .signing_key,
        fingerprint
    );
}

#[tokio::test]
async fn a_pin_created_by_a_concurrent_install_with_the_same_signer_does_not_fail_the_loser() {
    let dir = test_dir("no-key-concurrent-create");
    let (jar, fingerprint) = signed_jar("no-key-concurrent-signer", "signer");
    let (url, server) = serve_artifact(jar.clone()).await;
    seed_store(dir.path(), &fingerprint, Some(&url));
    unpin_store(dir.path());
    let database = dir.path().join("zxcp.sqlite3");
    let created_pin = fingerprint.clone();
    let confirmation: Confirmation = Box::new(move |_prompt| {
        let connection = rusqlite::Connection::open(&database).expect("open database");
        connection
            .execute(
                "UPDATE repos SET signing_key = ?1 WHERE index_url = ?2",
                rusqlite::params![created_pin, "http://127.0.0.1:1/index.pb"],
            )
            .expect("create the pin from the concurrent install");
        true
    });

    let (code, stdout, stderr) = install_with_confirmation(
        dir.path(),
        true,
        false,
        verifying_factory(digest_map(&jar, &[&fingerprint])),
        confirmation,
    )
    .await;
    server.abort();

    assert_eq!(code, 0, "stderr: {stderr}, stdout: {stdout}");
    assert_eq!(parse_json(&stdout)["signerFingerprint"], fingerprint);
    let store = Store::open(dir.path().join("zxcp.sqlite3")).expect("reopen database");
    assert_eq!(
        store
            .find_repository("http://127.0.0.1:1/index.pb")
            .expect("find repository")
            .expect("repository exists")
            .signing_key,
        fingerprint
    );
}

#[tokio::test]
async fn a_bridge_failure_exits_five_and_cleans_up_staging() {
    let dir = test_dir("bridge-down");
    let (jar, fingerprint) = signed_jar("bridge-key", "signer");
    let (url, server) = serve_artifact(jar).await;
    seed_store(dir.path(), &fingerprint, Some(&url));

    let (code, stdout, _) = install(dir.path(), true, false, failing_factory()).await;
    server.abort();

    assert_eq!(code, EXIT_BRIDGE_UNAVAILABLE);
    assert_eq!(parse_json(&stdout)["code"], "bridge_unavailable");
    assert!(no_staging_files(dir.path()));
    assert!(no_published_jar(dir.path()));
}

#[tokio::test]
async fn an_extension_without_a_jar_url_reports_the_exact_message() {
    let dir = test_dir("no-jar");
    seed_store(dir.path(), FINGERPRINT, None);

    let (code, stdout, _) =
        install(dir.path(), true, false, verifying_factory(HashMap::new())).await;

    assert_eq!(code, 1);
    let error = parse_json(&stdout);
    assert_eq!(error["code"], "error");
    assert_eq!(error["message"], "no JAR published, unsupported in v1");
}

#[tokio::test]
async fn an_unsupported_library_version_is_refused_before_a_download() {
    let dir = test_dir("bad-library");
    seed_store(
        dir.path(),
        FINGERPRINT,
        Some("http://127.0.0.1:1/extension.jar"),
    );
    set_library_version(dir.path(), "2.0");

    let (code, stdout, _) =
        install(dir.path(), true, false, verifying_factory(HashMap::new())).await;

    assert_eq!(code, 1);
    let error = parse_json(&stdout);
    assert_eq!(error["code"], "error");
    assert!(
        error["message"]
            .as_str()
            .is_some_and(|m| m.contains("library version 2.0 is not supported"))
    );
    assert!(no_staging_files(dir.path()));
    assert!(no_published_jar(dir.path()));
}

#[tokio::test]
async fn a_tampered_jar_reports_verification_failed() {
    let dir = test_dir("tampered");
    let (jar, fingerprint) = signed_jar("tampered-key", "signer");
    let (url, server) = serve_artifact(jar).await;
    seed_store(dir.path(), &fingerprint, Some(&url));

    let (code, stdout, _) =
        install(dir.path(), true, false, rejecting_verification_factory()).await;
    server.abort();

    assert_eq!(code, 1);
    let error = parse_json(&stdout);
    assert_eq!(error["code"], "error");
    assert!(
        error["message"]
            .as_str()
            .is_some_and(|m| m.contains("failed verification"))
    );
    assert!(no_staging_files(dir.path()));
    assert!(no_published_jar(dir.path()));
}

struct FailingWriter;

impl Write for FailingWriter {
    fn write(&mut self, _bytes: &[u8]) -> std::io::Result<usize> {
        Err(std::io::Error::other("stderr is closed"))
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Err(std::io::Error::other("stderr is closed"))
    }
}

#[tokio::test]
async fn a_closed_stderr_still_produces_one_json_object() {
    let dir = test_dir("closed-stderr");
    let (jar, fingerprint) = signed_jar("closed-key", "signer");
    let (url, server) = serve_artifact(jar.clone()).await;
    seed_store(dir.path(), &fingerprint, Some(&url));
    let cli = Cli {
        json: true,
        yes: false,
        data_dir: Some(dir.path().to_path_buf()),
        quiet: false,
        verbose: 0,
        no_color: false,
        no_progress: false,
        config: None,
        command: Command::Ext {
            action: ExtCommand::Install {
                package: PACKAGE.to_owned(),
            },
        },
    };
    let mut stdout = Vec::new();
    let code = run_with_streams(
        cli,
        verifying_factory(digest_map(&jar, &[&fingerprint])),
        &mut stdout,
        &mut FailingWriter,
        no_confirmation(),
    )
    .await;
    server.abort();

    assert_eq!(code, 0);
    let data = parse_json(&String::from_utf8(stdout).expect("stdout is UTF-8"));
    assert_eq!(data["command"], "ext install");
}

#[tokio::test]
async fn human_output_goes_to_stdout_without_json() {
    let dir = test_dir("human");
    let (jar, fingerprint) = signed_jar("human-key", "signer");
    let (url, server) = serve_artifact(jar.clone()).await;
    seed_store(dir.path(), &fingerprint, Some(&url));

    let (code, stdout, stderr) = install(
        dir.path(),
        false,
        false,
        verifying_factory(digest_map(&jar, &[&fingerprint])),
    )
    .await;
    server.abort();

    assert_eq!(code, 0, "stderr: {stderr}");
    assert!(stdout.contains("installed"), "stdout: {stdout}");
    assert!(!stdout.trim_start().starts_with('{'), "stdout: {stdout}");
}
