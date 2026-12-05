// SPDX-License-Identifier: GPL-3.0-or-later

//! Extension source listing and series details observed through CLI dispatch.

#[path = "../../zxcp-bridge/tests/common/respond.rs"]
mod respond;

use std::{
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

use respond::{Reply, responding_factory, responding_with};
use serde_json::{Value, json};
use zxcp_bridge::SpawnTransport;
use zxcp_cli::{Cli, Command, ExtCommand, no_confirmation, run_with_streams};
use zxcp_ext::{ExtensionRecord, Repository, SourceRecord, Store, store::InstalledExtension};

const PACKAGE: &str = "dev.example.alpha";
const FINGERPRINT: &str = "9add655a78e96c4ec7a53ef89dccb557cb5d767489fac5e785d671a5a75d4da2";
const SOURCES: &str = r#"{"sources":[{"id":"123","name":"Alpha Source","language":"en"}]}"#;
const DETAILS: &str = r#"{
    "manga": {
        "url": "https://series.test/a",
        "title": "Alpha Series",
        "thumbnailUrl": "https://series.test/cover.jpg",
        "artist": "Alpha Artist",
        "author": "Alpha Author",
        "status": 1,
        "description": "A series used by the CLI test.",
        "genre": "Action, Drama"
    },
    "chapters": [{
        "url": "https://series.test/a/1",
        "name": "Chapter 1",
        "chapterNumber": 1.5,
        "scanlator": "Alpha Scanlator",
        "dateUpload": 1700000000000
    }]
}"#;

fn test_dir(name: &str) -> PathBuf {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("zxcp-manga-{}-{id}-{name}", std::process::id()));
    fs::create_dir_all(&dir).expect("create test directory");
    dir
}

fn seed_installed(dir: &Path, package: &str, jar: &str) -> String {
    let path = dir.join(jar).to_string_lossy().into_owned();
    fs::write(&path, b"signed fixture bytes").expect("write extension artifact");
    let database = dir.join("zxcp.sqlite3");
    let store = Store::open(&database).expect("open database");
    store
        .insert_installed(&InstalledExtension {
            package: package.to_owned(),
            version_code: 106_001,
            version_name: "1.6.1".to_owned(),
            jar_path: path.clone(),
            signer_fingerprint: FINGERPRINT.to_owned(),
            extension_lib: "1.6".to_owned(),
        })
        .expect("store installed extension");
    drop(store);
    let reopened = Store::open(&database).expect("reopen database");
    assert!(
        reopened
            .find_installed(package)
            .expect("read reopened row")
            .is_some(),
        "installed row survives reopen"
    );
    path
}

fn seed_index(dir: &Path, package: &str, library: &str) {
    let mut store = Store::open(dir.join("zxcp.sqlite3")).expect("open database");
    let repository = Repository {
        name: "Comic Repository".to_owned(),
        index_url: "https://repo.test/index.pb".to_owned(),
        badge: String::new(),
        website: String::new(),
        signing_key: FINGERPRINT.to_owned(),
    };
    let extension = ExtensionRecord {
        package: package.to_owned(),
        name: "Alpha Comics".to_owned(),
        version_code: 106_001,
        version_name: "1.6.1".to_owned(),
        extension_lib: library.to_owned(),
        jar_url: Some("https://repo.test/extension.jar".to_owned()),
    };
    store
        .add_repository_with_extensions(&repository, &[] as &[SourceRecord], &[extension])
        .expect("store index extension");
}

fn standard_factory() -> SpawnTransport {
    responding_factory(
        vec![
            (
                "source.list",
                Reply::Result(serde_json::from_str(SOURCES).expect("source result")),
            ),
            (
                "getMangaUpdate",
                Reply::Result(serde_json::from_str(DETAILS).expect("detail result")),
            ),
        ],
        None,
    )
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

fn info(package: &str, data_dir: &Path) -> Cli {
    Cli {
        json: true,
        yes: false,
        data_dir: Some(data_dir.to_path_buf()),
        quiet: false,
        verbose: 0,
        no_color: false,
        no_progress: false,
        config: None,
        command: Command::Ext {
            action: ExtCommand::Info {
                package: package.to_owned(),
            },
        },
    }
}

fn manga(url: &str, source: Option<&str>, data_dir: &Path) -> Cli {
    Cli {
        json: true,
        yes: false,
        data_dir: Some(data_dir.to_path_buf()),
        quiet: false,
        verbose: 0,
        no_color: false,
        no_progress: false,
        config: None,
        command: Command::Manga {
            url: url.to_owned(),
            source: source.map(str::to_owned),
        },
    }
}

fn parse(stdout: &str) -> Value {
    serde_json::from_str(stdout).expect("stdout is one JSON object")
}

#[tokio::test]
async fn ext_info_lists_source_ids_names_and_languages() {
    let dir = test_dir("info");
    seed_installed(&dir, PACKAGE, "extension.jar");
    let (code, stdout, stderr) = run(info(PACKAGE, &dir), standard_factory()).await;

    assert_eq!(code, 0, "stderr: {stderr}, stdout: {stdout}");
    let data = parse(&stdout);
    assert_eq!(data["ok"], true);
    assert_eq!(data["command"], "ext info");
    assert_eq!(data["sources"][0]["id"], "123");
    assert_eq!(data["sources"][0]["name"], "Alpha Source");
    assert_eq!(data["sources"][0]["language"], "en");
    assert!(stderr.contains("Alpha Source"), "stderr: {stderr}");
}

#[tokio::test]
async fn ext_info_passes_the_declared_library_version_to_the_handshake() {
    let dir = test_dir("declared-library");
    seed_installed(&dir, PACKAGE, "extension.jar");
    seed_index(&dir, PACKAGE, "1.6");
    let seen = Arc::new(Mutex::new(String::new()));
    let recorded = Arc::clone(&seen);
    let factory = responding_with(
        Arc::new(move |method, message| {
            if method == "initialize" {
                *recorded.lock().expect("capture is usable") = message["params"]["extensionLib"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned();
            }
            if method == "source.list" {
                return Some(Reply::Result(
                    serde_json::from_str(SOURCES).expect("source result"),
                ));
            }
            None
        }),
        None,
    );

    let (code, stdout, stderr) = run(info(PACKAGE, &dir), factory).await;

    assert_eq!(code, 0, "stderr: {stderr}, stdout: {stdout}");
    assert_eq!(seen.lock().expect("capture is usable").as_str(), "1.6");
}

#[tokio::test]
async fn ext_info_reports_a_package_that_is_not_installed() {
    let dir = test_dir("missing-info");
    let (code, stdout, _) = run(info("dev.example.missing", &dir), standard_factory()).await;

    assert_eq!(code, 1);
    let error = parse(&stdout);
    assert_eq!(error["ok"], false);
    assert!(
        error["message"]
            .as_str()
            .is_some_and(|m| m.contains("not installed"))
    );
}

#[tokio::test]
async fn manga_returns_series_fields_and_chapters() {
    let dir = test_dir("details");
    seed_installed(&dir, PACKAGE, "extension.jar");
    let (code, stdout, stderr) = run(
        manga("https://series.test/a", Some("123"), &dir),
        standard_factory(),
    )
    .await;

    assert_eq!(code, 0, "stderr: {stderr}, stdout: {stdout}");
    let data = parse(&stdout);
    assert_eq!(data["ok"], true);
    assert_eq!(data["command"], "manga");
    assert_eq!(data["title"], "Alpha Series");
    assert_eq!(data["author"], "Alpha Author");
    assert_eq!(data["artist"], "Alpha Artist");
    assert_eq!(data["status"], "ongoing");
    assert_eq!(data["description"], "A series used by the CLI test.");
    assert_eq!(data["genres"], json!(["Action", "Drama"]));
    assert_eq!(data["coverUrl"], "https://series.test/cover.jpg");
    assert_eq!(data["chapters"][0]["number"], 1.5);
    assert_eq!(data["chapters"][0]["dateUpload"], 1_700_000_000_000_i64);
}

#[tokio::test]
async fn an_unmatched_source_selector_is_an_error() {
    let dir = test_dir("no-source");
    seed_installed(&dir, PACKAGE, "extension.jar");
    let (code, stdout, _) = run(
        manga("https://series.test/a", Some("missing"), &dir),
        standard_factory(),
    )
    .await;

    assert_eq!(code, 1);
    let error = parse(&stdout);
    assert!(
        error["message"]
            .as_str()
            .is_some_and(|m| m.contains("no source matches missing"))
    );
}

#[tokio::test]
async fn an_ambiguous_source_requires_a_selector_and_lists_candidates() {
    let dir = test_dir("ambiguous");
    seed_installed(&dir, PACKAGE, "alpha.jar");
    seed_installed(&dir, "dev.example.beta", "beta.jar");
    let (code, stdout, _) = run(
        manga("https://series.test/a", None, &dir),
        standard_factory(),
    )
    .await;

    assert_eq!(code, 1);
    let error = parse(&stdout);
    let message = error["message"].as_str().expect("error message");
    assert!(message.contains("source is ambiguous"), "{message}");
    assert!(message.contains("Alpha Source (123)"), "{message}");
    assert!(message.contains("--source"), "{message}");
}

#[tokio::test]
async fn a_failing_source_list_warns_and_continues() {
    let dir = test_dir("partial-sources");
    seed_installed(&dir, PACKAGE, "bad.jar");
    seed_installed(&dir, "dev.example.beta", "good.jar");
    let factory = responding_with(
        Arc::new(|method, message| {
            if method == "getMangaUpdate" {
                return Some(Reply::Result(
                    serde_json::from_str(DETAILS).expect("detail result"),
                ));
            }
            if method != "source.list" {
                return None;
            }
            let path = message["params"]["jarPath"].as_str().unwrap_or_default();
            if path.contains("bad.jar") {
                return Some(Reply::Error {
                    code: -32000,
                    message: "unreadable extension".to_owned(),
                });
            }
            Some(Reply::Result(
                serde_json::from_str(SOURCES).expect("source result"),
            ))
        }),
        None,
    );

    let (code, stdout, stderr) =
        run(manga("https://series.test/a", Some("123"), &dir), factory).await;

    assert_eq!(code, 0, "stderr: {stderr}, stdout: {stdout}");
    assert_eq!(parse(&stdout)["title"], "Alpha Series");
    assert!(
        stderr.contains("warning: cannot list sources"),
        "stderr: {stderr}"
    );
}

#[tokio::test]
async fn an_empty_store_reports_that_no_source_is_available() {
    let dir = test_dir("empty-store");
    let (code, stdout, _) = run(
        manga("https://series.test/a", None, &dir),
        standard_factory(),
    )
    .await;

    assert_eq!(code, 1);
    let error = parse(&stdout);
    assert!(
        error["message"]
            .as_str()
            .is_some_and(|m| m.contains("no source is available"))
    );
}
