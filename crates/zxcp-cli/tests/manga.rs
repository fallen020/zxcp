// SPDX-License-Identifier: GPL-3.0-or-later

//! Extension source listing and series details observed through CLI dispatch.

mod common;
#[path = "../../zxcp-bridge/tests/common/respond.rs"]
mod respond;

use std::{
    fs,
    path::Path,
    sync::{Arc, Mutex},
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

fn test_dir(name: &str) -> tempfile::TempDir {
    common::test_dir(&format!("manga-{name}"))
}

fn seed_installed(data_dir: &Path, package: &str, jar: &str) -> String {
    let path = data_dir.join(jar).to_string_lossy().into_owned();
    fs::write(&path, b"signed fixture bytes").expect("write extension artifact");
    let database = data_dir.join("zxcp.sqlite3");
    let store = Store::open(&database).expect("open database");
    store
        .insert_installed(&InstalledExtension {
            package: package.to_owned(),
            version_code: 106_001,
            version_name: "1.6.1".to_owned(),
            jar_path: path.clone(),
            signer_fingerprint: FINGERPRINT.to_owned(),
            extension_lib: "1.6".to_owned(),
            origin_index_url: None,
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

fn seed_index(data_dir: &Path, package: &str, library: &str) {
    let mut store = Store::open(data_dir.join("zxcp.sqlite3")).expect("open database");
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
    seed_installed(dir.path(), PACKAGE, "extension.jar");
    let (code, stdout, stderr) = run(info(PACKAGE, dir.path()), standard_factory()).await;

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
    seed_installed(dir.path(), PACKAGE, "extension.jar");
    seed_index(dir.path(), PACKAGE, "1.6");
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

    let (code, stdout, stderr) = run(info(PACKAGE, dir.path()), factory).await;

    assert_eq!(code, 0, "stderr: {stderr}, stdout: {stdout}");
    assert_eq!(seen.lock().expect("capture is usable").as_str(), "1.6");
}

#[tokio::test]
async fn ext_info_on_a_corrupt_jar_exits_one_with_the_cause() {
    let dir = test_dir("info-corrupt-jar");
    let jar_path = seed_installed(dir.path(), PACKAGE, "extension.jar");
    let cause = format!("cannot read extension JAR {jar_path}: zip END header not found");
    let factory = responding_factory(
        vec![(
            "source.list",
            Reply::Error {
                code: -32000,
                message: cause.clone(),
            },
        )],
        None,
    );

    let (code, stdout, stderr) = run(info(PACKAGE, dir.path()), factory).await;

    assert_eq!(code, 1, "stderr: {stderr}, stdout: {stdout}");
    let error = parse(&stdout);
    assert_eq!(error["code"], "error");
    let message = error["message"].as_str().expect("error message");
    assert!(message.contains(PACKAGE), "message: {message}");
    assert!(
        message.contains("zip END header not found"),
        "message: {message}"
    );
    assert!(message.contains(&jar_path), "message: {message}");
}

#[tokio::test]
async fn ext_info_reports_a_package_that_is_not_installed() {
    let dir = test_dir("missing-info");
    let (code, stdout, _) = run(info("dev.example.missing", dir.path()), standard_factory()).await;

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
    seed_installed(dir.path(), PACKAGE, "extension.jar");
    let (code, stdout, stderr) = run(
        manga("https://series.test/a", Some("123"), dir.path()),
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
async fn remote_newlines_do_not_forge_extra_manga_human_lines() {
    let dir = test_dir("manga-forged-fields");
    seed_installed(dir.path(), PACKAGE, "extension.jar");
    let forged_title = "Good\nCHAPTER 999 forged\u{1b}[31m";
    let forged_chapter = "Chapter 1\nCHAPTER 2 forged";
    let make_factory = || {
        let title = forged_title.to_owned();
        let chapter_name = forged_chapter.to_owned();
        responding_with(
            Arc::new(move |method, _message| match method {
                "source.list" => Some(Reply::Result(
                    serde_json::from_str(SOURCES).expect("source result"),
                )),
                "getMangaUpdate" => Some(Reply::Result(json!({
                    "manga": {
                        "url": "https://series.test/a",
                        "title": title,
                        "thumbnailUrl": "https://series.test/cover.jpg",
                        "artist": "Alpha Artist",
                        "author": "Alpha Author",
                        "status": 1,
                        "description": "A series.\nTITLE=forged",
                        "genre": "Action, Drama"
                    },
                    "chapters": [{
                        "url": "https://series.test/a/1",
                        "name": chapter_name,
                        "chapterNumber": 1.5,
                        "scanlator": "Alpha Scanlator",
                        "dateUpload": 1700000000000_i64
                    }]
                }))),
                _ => None,
            }),
            None,
        )
    };
    let mut human_cli = manga("https://series.test/a", Some("123"), dir.path());
    human_cli.json = false;
    let (code, stdout, stderr) = run(human_cli, make_factory()).await;

    assert_eq!(code, 0, "stderr: {stderr}, stdout: {stdout}");
    assert_eq!(stdout.lines().count(), 8, "stdout: {stdout}");
    assert!(
        stdout.contains(r"TITLE=Good\nCHAPTER 999 forged"),
        "stdout: {stdout}"
    );
    assert!(
        stdout.contains(r"DESCRIPTION=A series.\nTITLE=forged"),
        "stdout: {stdout}"
    );
    assert!(
        stdout.contains(r"1.5 Chapter 1\nCHAPTER 2 forged"),
        "stdout: {stdout}"
    );
    assert!(!stdout.contains("\nCHAPTER 999 forged"), "stdout: {stdout}");
    assert!(!stdout.contains("\nTITLE=forged"), "stdout: {stdout}");
    assert!(!stdout.contains('\u{1b}'), "stdout: {stdout}");
    assert!(stdout.contains(r"\u{001b}"), "stdout: {stdout}");

    let (code, stdout, stderr) = run(
        manga("https://series.test/a", Some("123"), dir.path()),
        make_factory(),
    )
    .await;
    assert_eq!(code, 0, "stderr: {stderr}, stdout: {stdout}");
    assert_eq!(parse(&stdout)["title"], forged_title);
    assert_eq!(parse(&stdout)["chapters"][0]["name"], forged_chapter);
    assert_eq!(stderr.lines().count(), 8, "stderr: {stderr}");
}

#[tokio::test]
async fn an_unmatched_source_selector_is_a_usage_error() {
    let dir = test_dir("no-source");
    seed_installed(dir.path(), PACKAGE, "extension.jar");
    let (code, stdout, _) = run(
        manga("https://series.test/a", Some("missing"), dir.path()),
        standard_factory(),
    )
    .await;

    assert_eq!(code, 2);
    let error = parse(&stdout);
    assert_eq!(error["code"], "usage");
    assert!(
        error["message"]
            .as_str()
            .is_some_and(|m| m.contains("no source matches missing"))
    );
}

#[tokio::test]
async fn a_package_qualified_source_selector_selects_one_source() {
    let dir = test_dir("qualified");
    seed_installed(dir.path(), PACKAGE, "alpha.jar");
    let beta_jar = seed_installed(dir.path(), "dev.example.beta", "beta.jar");
    let detail_jar = Arc::new(Mutex::new(String::new()));
    let recorded = Arc::clone(&detail_jar);
    let factory = responding_with(
        Arc::new(move |method, message| {
            if method == "getMangaUpdate" {
                *recorded.lock().expect("capture is usable") = message["params"]["jarPath"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned();
                return Some(Reply::Result(
                    serde_json::from_str(DETAILS).expect("detail result"),
                ));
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
    let (code, stdout, stderr) = run(
        manga(
            "https://series.test/a",
            Some("dev.example.beta:123"),
            dir.path(),
        ),
        factory,
    )
    .await;

    assert_eq!(code, 0, "stderr: {stderr}, stdout: {stdout}");
    assert_eq!(parse(&stdout)["title"], "Alpha Series");
    assert_eq!(
        detail_jar.lock().expect("capture is usable").as_str(),
        beta_jar
    );
}

#[tokio::test]
async fn a_qualified_selector_ignores_a_failing_unrelated_package_listing() {
    let dir = test_dir("qualified-unrelated-fails");
    seed_installed(dir.path(), PACKAGE, "alpha.jar");
    seed_installed(dir.path(), "dev.example.beta", "beta.jar");
    let listed = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&listed);
    let factory = responding_with(
        Arc::new(move |method, message| {
            if method == "getMangaUpdate" {
                return Some(Reply::Result(
                    serde_json::from_str(DETAILS).expect("detail result"),
                ));
            }
            if method != "source.list" {
                return None;
            }
            let path = message["params"]["jarPath"]
                .as_str()
                .unwrap_or_default()
                .to_owned();
            recorded
                .lock()
                .expect("capture is usable")
                .push(path.clone());
            if path.contains("alpha.jar") {
                // A malformed listing is a bridge failure, like a timeout.
                return Some(Reply::Result(json!({ "sources": "broken" })));
            }
            Some(Reply::Result(
                serde_json::from_str(SOURCES).expect("source result"),
            ))
        }),
        None,
    );

    let (code, stdout, stderr) = run(
        manga(
            "https://series.test/a",
            Some("dev.example.beta:123"),
            dir.path(),
        ),
        factory,
    )
    .await;

    assert_eq!(code, 0, "stderr: {stderr}, stdout: {stdout}");
    assert_eq!(parse(&stdout)["title"], "Alpha Series");
    let listed = listed.lock().expect("capture is usable");
    assert_eq!(listed.len(), 1, "listed jars: {listed:?}");
    assert!(listed[0].contains("beta.jar"), "listed jars: {listed:?}");
}

#[tokio::test]
async fn a_source_named_with_a_colon_is_selectable_by_its_full_name() {
    let dir = test_dir("colon-name");
    seed_installed(dir.path(), "dev.example.beta", "beta.jar");
    let colon_sources = r#"{"sources":[{"id":"456","name":"Foo: Bar","language":"fr"}]}"#;
    let factory = responding_factory(
        vec![
            (
                "source.list",
                Reply::Result(serde_json::from_str(colon_sources).expect("source result")),
            ),
            (
                "getMangaUpdate",
                Reply::Result(serde_json::from_str(DETAILS).expect("detail result")),
            ),
        ],
        None,
    );

    let (code, stdout, stderr) = run(
        manga("https://series.test/a", Some("Foo: Bar"), dir.path()),
        factory,
    )
    .await;

    assert_eq!(code, 0, "stderr: {stderr}, stdout: {stdout}");
    assert_eq!(parse(&stdout)["title"], "Alpha Series");
}

#[tokio::test]
async fn an_ambiguous_source_requires_a_selector_and_lists_candidates() {
    let dir = test_dir("ambiguous");
    seed_installed(dir.path(), PACKAGE, "alpha.jar");
    seed_installed(dir.path(), "dev.example.beta", "beta.jar");
    let (code, stdout, _) = run(
        manga("https://series.test/a", None, dir.path()),
        standard_factory(),
    )
    .await;

    assert_eq!(code, 1);
    let error = parse(&stdout);
    let message = error["message"].as_str().expect("error message");
    assert!(message.contains("source is ambiguous"), "{message}");
    assert!(
        message.contains("Alpha Source (123) from dev.example.alpha"),
        "{message}"
    );
    assert!(
        message.contains("Alpha Source (123) from dev.example.beta"),
        "{message}"
    );
    assert!(message.contains("dev.example.alpha:123"), "{message}");
    assert!(message.contains("--source"), "{message}");
}

#[tokio::test]
async fn a_failing_source_list_warns_and_continues() {
    let dir = test_dir("partial-sources");
    seed_installed(dir.path(), PACKAGE, "bad.jar");
    seed_installed(dir.path(), "dev.example.beta", "good.jar");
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

    let (code, stdout, stderr) = run(
        manga("https://series.test/a", Some("123"), dir.path()),
        factory,
    )
    .await;

    assert_eq!(code, 0, "stderr: {stderr}, stdout: {stdout}");
    assert_eq!(parse(&stdout)["title"], "Alpha Series");
    assert!(
        stderr.contains("warning: cannot list sources"),
        "stderr: {stderr}"
    );
}

#[tokio::test]
async fn a_selector_on_an_empty_store_is_a_usage_error() {
    let dir = test_dir("empty-store-selector");

    let (code, stdout, _) = run(
        manga("https://series.test/a", Some("missing"), dir.path()),
        standard_factory(),
    )
    .await;

    assert_eq!(code, 2);
    let error = parse(&stdout);
    assert_eq!(error["code"], "usage");
}

#[tokio::test]
async fn an_empty_series_url_and_empty_selector_are_usage_errors() {
    let dir = test_dir("empty-inputs");
    for (url, source) in [
        ("", None),
        ("https://series.test/a", Some("")),
        ("https://series.test/a", Some("  ")),
    ] {
        let (code, stdout, _) = run(manga(url, source, dir.path()), standard_factory()).await;
        assert_eq!(code, 2, "url: {url:?} source: {source:?}");
        assert_eq!(parse(&stdout)["code"], "usage");
    }
    assert!(
        !dir.path().join("zxcp.sqlite3").exists(),
        "empty inputs created a store"
    );
}

#[tokio::test]
async fn a_source_listed_twice_is_searched_once() {
    let dir = test_dir("duplicate-listing");
    seed_installed(dir.path(), PACKAGE, "extension.jar");
    let duplicated = r#"{"sources":[
        {"id":"123","name":"Alpha Source","language":"en"},
        {"id":"123","name":"Alpha Source","language":"en"}
    ]}"#;
    let factory = responding_factory(
        vec![
            (
                "source.list",
                Reply::Result(serde_json::from_str(duplicated).expect("source result")),
            ),
            (
                "getMangaUpdate",
                Reply::Result(serde_json::from_str(DETAILS).expect("detail result")),
            ),
        ],
        None,
    );

    let (code, stdout, stderr) = run(
        manga("https://series.test/a", Some("123"), dir.path()),
        factory,
    )
    .await;

    assert_eq!(code, 0, "stderr: {stderr}, stdout: {stdout}");
    assert_eq!(parse(&stdout)["title"], "Alpha Series");
}

#[tokio::test]
async fn an_empty_store_reports_that_no_source_is_available() {
    let dir = test_dir("empty-store");
    let (code, stdout, _) = run(
        manga("https://series.test/a", None, dir.path()),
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

const FILTERS: &str = r#"{"filters":[
    {"name":"Author","kind":"text","value":"Smith"},
    {"name":"Order","kind":"sort","values":["Latest","Oldest"],"value":{"index":1,"ascending":false}}
]}"#;
const SCREEN: &str = r#"{"configured":true,"preferences":[
    {"kind":"switch","key":"probe_enabled","title":"Probe enabled","summary":null,"enabled":true,"visible":true,"defaultValue":false,"checked":true}
]}"#;

fn detail_factory() -> SpawnTransport {
    responding_factory(
        vec![
            (
                "source.list",
                Reply::Result(serde_json::from_str(SOURCES).expect("source result")),
            ),
            (
                "getFilterList",
                Reply::Result(serde_json::from_str(FILTERS).expect("filter result")),
            ),
            (
                "getPreferenceScreen",
                Reply::Result(serde_json::from_str(SCREEN).expect("screen result")),
            ),
        ],
        None,
    )
}

fn filters_cli(data_dir: &Path, json: bool) -> Cli {
    Cli {
        json,
        yes: false,
        data_dir: Some(data_dir.to_path_buf()),
        quiet: false,
        verbose: 0,
        no_color: false,
        no_progress: false,
        config: None,
        command: Command::Ext {
            action: ExtCommand::Filters {
                package: PACKAGE.to_owned(),
                source: None,
            },
        },
    }
}

fn preferences_cli(data_dir: &Path, json: bool) -> Cli {
    Cli {
        json,
        yes: false,
        data_dir: Some(data_dir.to_path_buf()),
        quiet: false,
        verbose: 0,
        no_color: false,
        no_progress: false,
        config: None,
        command: Command::Ext {
            action: ExtCommand::Preferences {
                package: PACKAGE.to_owned(),
                source: None,
            },
        },
    }
}

#[tokio::test]
async fn ext_filters_emits_definitions_as_json() {
    let dir = test_dir("filters-json");
    seed_installed(dir.path(), PACKAGE, "extension.jar");
    let (code, stdout, stderr) = run(filters_cli(dir.path(), true), detail_factory()).await;

    assert_eq!(code, 0, "stderr: {stderr}, stdout: {stdout}");
    let data = parse(&stdout);
    assert_eq!(data["command"], "ext filters");
    assert_eq!(data["source"]["id"], "123");
    assert_eq!(data["filters"][0]["kind"], "text");
    assert_eq!(data["filters"][1]["kind"], "sort");
    assert_eq!(data["filters"][1]["value"]["index"], 1);
    assert_eq!(data["filters"][1]["value"]["ascending"], false);
}

#[tokio::test]
async fn ext_filters_human_output_renders_sort_direction() {
    let dir = test_dir("filters-human");
    seed_installed(dir.path(), PACKAGE, "extension.jar");
    let (code, stdout, stderr) = run(filters_cli(dir.path(), false), detail_factory()).await;

    assert_eq!(code, 0, "stderr: {stderr}, stdout: {stdout}");
    assert!(
        stdout.contains("TEXT name=Author default=Smith"),
        "stdout: {stdout}"
    );
    assert!(
        stdout.contains("SORT name=Order values=Latest|Oldest default=1 ascending=false"),
        "stdout: {stdout}"
    );
}

#[tokio::test]
async fn remote_newlines_do_not_forge_extra_filter_or_preference_human_lines() {
    let dir = test_dir("detail-forged-fields");
    seed_installed(dir.path(), PACKAGE, "extension.jar");
    let factory = responding_with(
        Arc::new(move |method, _message| match method {
            "source.list" => Some(Reply::Result(
                serde_json::from_str(SOURCES).expect("source result"),
            )),
            "getFilterList" => Some(Reply::Result(json!({
                "filters": [
                    {"name": "Author\nTEXT name=evil", "kind": "text", "value": "Smith\u{1b}[31m"},
                ]
            }))),
            "getPreferenceScreen" => Some(Reply::Result(json!({
                "configured": true,
                "preferences": [
                    {"kind": "switch", "key": "probe_enabled", "title": "Probe\nPREFERENCE kind=evil", "summary": null, "enabled": true, "visible": true, "defaultValue": false, "checked": true}
                ]
            }))),
            _ => None,
        }),
        None,
    );
    let (code, stdout, stderr) = run(filters_cli(dir.path(), false), factory).await;
    assert_eq!(code, 0, "stderr: {stderr}, stdout: {stdout}");
    assert_eq!(stdout.lines().count(), 1, "stdout: {stdout}");
    assert!(
        stdout.contains(r"TEXT name=Author\nTEXT name=evil default=Smith"),
        "stdout: {stdout}"
    );
    assert!(!stdout.contains("\nTEXT name=evil"), "stdout: {stdout}");
    assert!(!stdout.contains('\u{1b}'), "stdout: {stdout}");

    let factory = responding_with(
        Arc::new(move |method, _message| match method {
            "source.list" => Some(Reply::Result(
                serde_json::from_str(SOURCES).expect("source result"),
            )),
            "getPreferenceScreen" => Some(Reply::Result(json!({
                "configured": true,
                "preferences": [
                    {"kind": "switch", "key": "probe_enabled", "title": "Probe\nPREFERENCE kind=evil", "summary": null, "enabled": true, "visible": true, "defaultValue": false, "checked": true}
                ]
            }))),
            _ => None,
        }),
        None,
    );
    let (code, stdout, stderr) = run(preferences_cli(dir.path(), false), factory).await;
    assert_eq!(code, 0, "stderr: {stderr}, stdout: {stdout}");
    assert_eq!(stdout.lines().count(), 1, "stdout: {stdout}");
    assert!(
        stdout.contains(r"title=Probe\nPREFERENCE kind=evil"),
        "stdout: {stdout}"
    );
    assert!(
        !stdout.contains("\nPREFERENCE kind=evil"),
        "stdout: {stdout}"
    );
}

#[tokio::test]
async fn ext_preferences_emits_the_recorded_screen() {
    let dir = test_dir("preferences-json");
    seed_installed(dir.path(), PACKAGE, "extension.jar");
    let (code, stdout, stderr) = run(preferences_cli(dir.path(), true), detail_factory()).await;

    assert_eq!(code, 0, "stderr: {stderr}, stdout: {stdout}");
    let data = parse(&stdout);
    assert_eq!(data["command"], "ext preferences");
    assert_eq!(data["configured"], true);
    assert_eq!(data["preferences"][0]["key"], "probe_enabled");
    assert_eq!(data["preferences"][0]["checked"], true);
}
