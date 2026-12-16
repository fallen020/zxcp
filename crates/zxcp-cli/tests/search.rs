// SPDX-License-Identifier: GPL-3.0-or-later

//! Source search observed through CLI dispatch with a fake bridge.

mod common;
#[path = "../../zxcp-bridge/tests/common/respond.rs"]
mod respond;

use std::{
    fs,
    io::Write,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

use respond::{Reply, responding_factory, responding_with};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, duplex},
    sync::mpsc,
};
use zxcp_bridge::{BoxedTransport, SpawnTransport};
use zxcp_cli::{Cli, Command, no_confirmation, run_with_streams};
use zxcp_core::EXIT_BRIDGE_UNAVAILABLE;
use zxcp_ext::{Store, store::InstalledExtension};

const FINGERPRINT: &str = "9add655a78e96c4ec7a53ef89dccb557cb5d767489fac5e785d671a5a75d4da2";
const ALPHA_SOURCES: &str = r#"{"sources":[{"id":"123","name":"Alpha Source","language":"en"}]}"#;
const BETA_SOURCES: &str = r#"{"sources":[{"id":"456","name":"Beta Source","language":"fr"}]}"#;
const ALPHA_PAGE: &str = r#"{
    "mangas": [{
        "url": "https://series.test/a",
        "title": "Alpha Series",
        "thumbnailUrl": "https://series.test/cover.jpg",
        "artist": "Alpha Artist",
        "author": "Alpha Author",
        "status": 1,
        "description": "A series used by the search test.",
        "genre": "Action"
    }],
    "hasNextPage": false
}"#;
const BETA_PAGE: &str = r#"{
    "mangas": [{
        "url": "https://series.test/b",
        "title": "Beta Series",
        "thumbnailUrl": "https://series.test/b-cover.jpg",
        "artist": "Beta Artist",
        "author": "Beta Author",
        "status": 2,
        "description": "Another series used by the search test.",
        "genre": "Drama"
    }],
    "hasNextPage": false
}"#;
const EMPTY_PAGE: &str = r#"{"mangas":[],"hasNextPage":false}"#;
const FORGED_PAGE: &str = r#"{
    "mangas": [{
        "url": "https://series.test/\nTITLE=forged",
        "title": "Good\nURL=evil",
        "thumbnailUrl": "https://series.test/cover.jpg",
        "artist": "Alpha Artist",
        "author": "Alpha Author",
        "status": 1,
        "description": "A series used by the search test.",
        "genre": "Action"
    }],
    "hasNextPage": false
}"#;

const EXPECTED_JSON: &str = r#"{
    "ok": true,
    "command": "search",
    "query": "alpha",
    "count": 1,
    "results": [{
        "title": "Alpha Series",
        "url": "https://series.test/a",
        "thumbnailUrl": "https://series.test/cover.jpg",
        "sourceId": "123",
        "sourceName": "Alpha Source",
        "package": "dev.example.alpha"
    }],
    "details": {
        "errors": []
    }
}"#;

fn test_dir(name: &str) -> tempfile::TempDir {
    common::test_dir(&format!("search-{name}"))
}

fn seed_installed_with_lib(data_dir: &Path, package: &str, jar: &str, extension_lib: &str) {
    let path = data_dir.join(jar).to_string_lossy().into_owned();
    fs::write(&path, b"fixture artifact bytes").expect("write extension artifact");
    let store = Store::open(data_dir.join("zxcp.sqlite3")).expect("open database");
    store
        .insert_installed(&InstalledExtension {
            package: package.to_owned(),
            version_code: 106_001,
            version_name: "1.6.1".to_owned(),
            jar_path: path,
            signer_fingerprint: FINGERPRINT.to_owned(),
            extension_lib: extension_lib.to_owned(),
            origin_index_url: None,
        })
        .expect("store installed extension");
}

fn seed_installed(data_dir: &Path, package: &str, jar: &str) {
    let path = data_dir.join(jar).to_string_lossy().into_owned();
    fs::write(&path, b"fixture artifact bytes").expect("write extension artifact");
    let store = Store::open(data_dir.join("zxcp.sqlite3")).expect("open database");
    store
        .insert_installed(&InstalledExtension {
            package: package.to_owned(),
            version_code: 106_001,
            version_name: "1.6.1".to_owned(),
            jar_path: path,
            signer_fingerprint: FINGERPRINT.to_owned(),
            extension_lib: "1.6".to_owned(),
            origin_index_url: None,
        })
        .expect("store installed extension");
}

fn search_factory(
    listings: Vec<(&'static str, &'static str)>,
    answers: Vec<(&'static str, Reply)>,
    requests: Option<mpsc::UnboundedSender<Value>>,
) -> SpawnTransport {
    responding_with(
        Arc::new(move |method, message| match method {
            "source.list" => {
                let path = message["params"]["jarPath"].as_str().unwrap_or_default();
                listings
                    .iter()
                    .find(|(needle, _)| path.contains(needle))
                    .map(|(_, body)| Reply::Result(serde_json::from_str(body).expect("sources")))
            }
            "getSearchManga" => {
                let id = message["params"]["sourceId"].as_str().unwrap_or_default();
                answers
                    .iter()
                    .find(|(needle, _)| id.contains(needle))
                    .map(|(_, reply)| reply.clone())
            }
            _ => None,
        }),
        requests,
    )
}

fn standard_factory() -> SpawnTransport {
    responding_factory(
        vec![
            (
                "source.list",
                Reply::Result(serde_json::from_str(ALPHA_SOURCES).expect("sources")),
            ),
            ("getSearchManga", page(ALPHA_PAGE)),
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

fn search(query: &str, source: Option<&str>, filters: &[&str], data_dir: &Path) -> Cli {
    Cli {
        json: true,
        yes: false,
        data_dir: Some(data_dir.to_path_buf()),
        quiet: false,
        verbose: 0,
        no_color: false,
        no_progress: false,
        config: None,
        command: Command::Search {
            query: query.to_owned(),
            source: source.map(str::to_owned),
            filters: filters.iter().map(|value| (*value).to_owned()).collect(),
        },
    }
}

fn parse(stdout: &str) -> Value {
    serde_json::from_str(stdout).expect("stdout is exactly one JSON object")
}

fn page(body: &str) -> Reply {
    Reply::Result(serde_json::from_str(body).expect("page fixture"))
}

fn source_error(message: &str) -> Reply {
    Reply::Error {
        code: -32000,
        message: message.to_owned(),
    }
}

fn disconnecting_factory() -> (SpawnTransport, Arc<AtomicUsize>) {
    let searches = Arc::new(AtomicUsize::new(0));
    let handle = Arc::clone(&searches);
    let factory: SpawnTransport = Box::new(move || {
        let recorded = Arc::clone(&searches);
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
                    "source.list" => serde_json::from_str(ALPHA_SOURCES).expect("sources"),
                    "getSearchManga" => {
                        recorded.fetch_add(1, Ordering::Relaxed);
                        break;
                    }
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
    });
    (factory, handle)
}

#[tokio::test]
async fn search_queries_every_installed_source_and_returns_series_fields() {
    let dir = test_dir("all-sources");
    seed_installed(dir.path(), "dev.example.alpha", "alpha.jar");
    seed_installed(dir.path(), "dev.example.beta", "beta.jar");
    let factory = search_factory(
        vec![("alpha.jar", ALPHA_SOURCES), ("beta.jar", BETA_SOURCES)],
        vec![("123", page(ALPHA_PAGE)), ("456", page(BETA_PAGE))],
        None,
    );

    let (code, stdout, stderr) = run(search("series", None, &[], dir.path()), factory).await;

    assert_eq!(code, 0, "stderr: {stderr}, stdout: {stdout}");
    let data = parse(&stdout);
    assert_eq!(data["ok"], true);
    assert_eq!(data["command"], "search");
    assert_eq!(data["query"], "series");
    assert_eq!(data["count"], 2);
    assert_eq!(data["results"][0]["title"], "Alpha Series");
    assert_eq!(data["results"][0]["url"], "https://series.test/a");
    assert_eq!(
        data["results"][0]["thumbnailUrl"],
        "https://series.test/cover.jpg"
    );
    assert_eq!(data["results"][0]["sourceId"], "123");
    assert_eq!(data["results"][0]["sourceName"], "Alpha Source");
    assert_eq!(data["results"][1]["title"], "Beta Series");
    assert_eq!(data["results"][1]["sourceId"], "456");
    assert_eq!(data["details"]["errors"], json!([]));
    assert!(stderr.contains("Alpha Series"), "stderr: {stderr}");
    assert!(stderr.contains("Beta Series"), "stderr: {stderr}");
}

#[tokio::test]
async fn a_source_selector_limits_the_search_to_one_source() {
    let dir = test_dir("one-source");
    seed_installed(dir.path(), "dev.example.alpha", "alpha.jar");
    seed_installed(dir.path(), "dev.example.beta", "beta.jar");
    let factory = search_factory(
        vec![("alpha.jar", ALPHA_SOURCES), ("beta.jar", BETA_SOURCES)],
        vec![("123", page(ALPHA_PAGE)), ("456", page(BETA_PAGE))],
        None,
    );

    let (code, stdout, _) = run(
        search("series", Some("Beta Source"), &[], dir.path()),
        factory,
    )
    .await;

    assert_eq!(code, 0);
    let data = parse(&stdout);
    assert_eq!(data["count"], 1);
    assert_eq!(data["results"][0]["sourceId"], "456");
}

#[tokio::test]
async fn a_legacy_row_with_no_library_version_does_not_block_search() {
    let dir = test_dir("legacy-row");
    seed_installed_with_lib(dir.path(), "dev.example.alpha", "alpha.jar", "1.6");
    seed_installed_with_lib(dir.path(), "dev.example.beta", "beta.jar", "");
    let factory = search_factory(
        vec![("alpha.jar", ALPHA_SOURCES), ("beta.jar", BETA_SOURCES)],
        vec![("123", page(ALPHA_PAGE)), ("456", page(EMPTY_PAGE))],
        None,
    );

    let (code, stdout, _) = run(search("alpha", None, &[], dir.path()), factory).await;

    assert_eq!(code, 0, "stdout: {stdout}");
    let data = parse(&stdout);
    assert_eq!(data["count"], 1);
    assert_eq!(data["results"][0]["package"], "dev.example.alpha");
}

#[tokio::test]
async fn an_unsupported_first_row_does_not_block_search() {
    let dir = test_dir("unsupported-first");
    seed_installed_with_lib(dir.path(), "dev.example.alpha", "alpha.jar", "2.0");
    seed_installed_with_lib(dir.path(), "dev.example.beta", "beta.jar", "1.6");
    let (requests, mut received) = mpsc::unbounded_channel();
    let factory = search_factory(
        vec![("alpha.jar", ALPHA_SOURCES), ("beta.jar", BETA_SOURCES)],
        vec![("123", page(ALPHA_PAGE)), ("456", page(EMPTY_PAGE))],
        Some(requests),
    );

    let (code, stdout, _) = run(search("alpha", None, &[], dir.path()), factory).await;

    assert_eq!(code, 0, "stdout: {stdout}");
    let initialize = received.recv().await.expect("initialize was sent");
    assert_eq!(initialize["method"], "initialize");
    assert_eq!(initialize["params"]["extensionLib"], "1.6");
}

#[tokio::test]
async fn no_supported_declared_version_sends_no_handshake_version() {
    let dir = test_dir("none-supported");
    seed_installed_with_lib(dir.path(), "dev.example.alpha", "alpha.jar", "2.0");
    seed_installed_with_lib(dir.path(), "dev.example.beta", "beta.jar", "");
    let (requests, mut received) = mpsc::unbounded_channel();
    let factory = search_factory(
        vec![("alpha.jar", ALPHA_SOURCES), ("beta.jar", BETA_SOURCES)],
        vec![("123", page(ALPHA_PAGE)), ("456", page(EMPTY_PAGE))],
        Some(requests),
    );

    let (code, stdout, _) = run(search("alpha", None, &[], dir.path()), factory).await;

    assert_eq!(code, 0, "stdout: {stdout}");
    let initialize = received.recv().await.expect("initialize was sent");
    assert_eq!(initialize["params"]["extensionLib"], Value::Null);
}

#[tokio::test]
async fn an_unknown_source_selector_is_a_usage_error() {
    let dir = test_dir("unknown-source");
    seed_installed(dir.path(), "dev.example.alpha", "alpha.jar");

    let (code, stdout, _) = run(
        search("series", Some("missing"), &[], dir.path()),
        standard_factory(),
    )
    .await;

    assert_eq!(code, 2);
    let error = parse(&stdout);
    assert_eq!(error["ok"], false);
    assert_eq!(error["code"], "usage");
    assert!(
        error["message"]
            .as_str()
            .is_some_and(|message| message.contains("no source matches missing"))
    );
}

#[tokio::test]
async fn filter_values_are_forwarded_as_name_value_pairs() {
    let dir = test_dir("filters");
    seed_installed(dir.path(), "dev.example.alpha", "alpha.jar");
    let (requests, mut received) = mpsc::unbounded_channel();
    let factory = search_factory(
        vec![("alpha.jar", ALPHA_SOURCES)],
        vec![("123", page(ALPHA_PAGE))],
        Some(requests),
    );

    let (code, stdout, _) = run(
        search(
            "series",
            None,
            &["Genre=1", "Ongoing=true", "Author=Smith"],
            dir.path(),
        ),
        factory,
    )
    .await;

    assert_eq!(code, 0, "stdout: {stdout}");
    let _initialize = received.recv().await.expect("initialize was sent");
    let _list = received.recv().await.expect("source.list was sent");
    let request = received.recv().await.expect("getSearchManga was sent");
    assert_eq!(request["method"], "getSearchManga");
    assert_eq!(
        request["params"]["filters"],
        json!([
            {"name": "Genre", "value": "1"},
            {"name": "Ongoing", "value": "true"},
            {"name": "Author", "value": "Smith"},
        ])
    );
}

#[tokio::test]
async fn an_empty_filter_list_uses_source_defaults() {
    let dir = test_dir("defaults");
    seed_installed(dir.path(), "dev.example.alpha", "alpha.jar");
    let (requests, mut received) = mpsc::unbounded_channel();
    let factory = search_factory(
        vec![("alpha.jar", ALPHA_SOURCES)],
        vec![("123", page(ALPHA_PAGE))],
        Some(requests),
    );

    let (code, _, _) = run(search("series", None, &[], dir.path()), factory).await;

    assert_eq!(code, 0);
    let _initialize = received.recv().await.expect("initialize was sent");
    let _list = received.recv().await.expect("source.list was sent");
    let request = received.recv().await.expect("getSearchManga was sent");
    assert_eq!(request["params"]["filters"], json!([]));
}

#[tokio::test]
async fn a_malformed_filter_is_a_usage_error() {
    let dir = test_dir("malformed-filter");
    seed_installed(dir.path(), "dev.example.alpha", "alpha.jar");

    let (code, stdout, _) = run(
        search("series", None, &["Genre"], dir.path()),
        standard_factory(),
    )
    .await;

    assert_eq!(code, 2);
    let error = parse(&stdout);
    assert_eq!(error["code"], "usage");
    assert!(
        error["message"]
            .as_str()
            .is_some_and(|message| message.contains("NAME=VALUE"))
    );
}

#[tokio::test]
async fn a_source_failure_is_isolated_and_reported_in_details() {
    let dir = test_dir("one-failure");
    seed_installed(dir.path(), "dev.example.alpha", "alpha.jar");
    seed_installed(dir.path(), "dev.example.beta", "beta.jar");
    let factory = search_factory(
        vec![("alpha.jar", ALPHA_SOURCES), ("beta.jar", BETA_SOURCES)],
        vec![
            ("123", source_error("search backend refused the query")),
            ("456", page(BETA_PAGE)),
        ],
        None,
    );

    let (code, stdout, stderr) = run(search("series", None, &[], dir.path()), factory).await;

    assert_eq!(code, 0, "stderr: {stderr}, stdout: {stdout}");
    let data = parse(&stdout);
    assert_eq!(data["ok"], true);
    assert_eq!(data["count"], 1);
    assert_eq!(data["results"][0]["sourceId"], "456");
    assert_eq!(data["errors"], Value::Null);
    assert_eq!(data["details"]["errors"][0]["sourceId"], "123");
    assert!(
        data["details"]["errors"][0]["message"]
            .as_str()
            .is_some_and(|message| message.contains("search backend refused the query"))
    );
    assert!(
        stderr.contains("warning: source 123 failed"),
        "stderr: {stderr}"
    );
}

#[tokio::test]
async fn when_every_source_fails_the_command_exits_one_with_the_errors() {
    let dir = test_dir("all-fail");
    seed_installed(dir.path(), "dev.example.alpha", "alpha.jar");
    seed_installed(dir.path(), "dev.example.beta", "beta.jar");
    let factory = search_factory(
        vec![("alpha.jar", ALPHA_SOURCES), ("beta.jar", BETA_SOURCES)],
        vec![
            ("123", source_error("alpha is down")),
            ("456", source_error("beta is down")),
        ],
        None,
    );

    let (code, stdout, stderr) = run(search("series", None, &[], dir.path()), factory).await;

    assert_eq!(code, 1, "stderr: {stderr}, stdout: {stdout}");
    let error = parse(&stdout);
    assert_eq!(error["ok"], false);
    assert_eq!(error["code"], "error");
    assert!(
        error["message"]
            .as_str()
            .is_some_and(|message| message.contains("no source returned results"))
    );
    assert_eq!(error["details"]["errors"][0]["sourceId"], "123");
    assert_eq!(error["details"]["errors"][1]["sourceId"], "456");
}

#[tokio::test]
async fn a_source_list_failure_is_reported_in_details_and_exits_one() {
    let dir = test_dir("list-failure");
    seed_installed(dir.path(), "dev.example.alpha", "alpha.jar");
    let factory = responding_factory(
        vec![(
            "source.list",
            Reply::Error {
                code: -32000,
                message: "unreadable extension".to_owned(),
            },
        )],
        None,
    );

    let (code, stdout, stderr) = run(
        search("series", Some("Alpha Source"), &[], dir.path()),
        factory,
    )
    .await;

    assert_eq!(code, 1, "stderr: {stderr}, stdout: {stdout}");
    let error = parse(&stdout);
    assert_eq!(error["ok"], false);
    assert_eq!(error["code"], "error");
    assert!(
        error["message"]
            .as_str()
            .is_some_and(|message| message.contains("cannot list sources for dev.example.alpha"))
    );
    assert!(
        error["message"]
            .as_str()
            .is_some_and(|message| !message.contains("no source matches"))
    );
    assert_eq!(
        error["details"]["errors"][0]["sourceId"],
        "dev.example.alpha"
    );
    assert!(
        error["details"]["errors"][0]["message"]
            .as_str()
            .is_some_and(|message| message.contains("unreadable extension"))
    );
}

#[tokio::test]
async fn a_disconnected_bridge_exits_five_and_stops_the_fan_out() {
    let dir = test_dir("dead-bridge");
    seed_installed(dir.path(), "dev.example.alpha", "alpha.jar");
    seed_installed(dir.path(), "dev.example.beta", "beta.jar");
    let (factory, searches) = disconnecting_factory();

    let (code, stdout, stderr) = run(search("series", None, &[], dir.path()), factory).await;

    assert_eq!(
        code, EXIT_BRIDGE_UNAVAILABLE,
        "stderr: {stderr}, stdout: {stdout}"
    );
    let error = parse(&stdout);
    assert_eq!(error["ok"], false);
    assert_eq!(error["code"], "bridge_unavailable");
    assert_eq!(searches.load(Ordering::Relaxed), 1);
}

fn disconnecting_on_list_factory() -> SpawnTransport {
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
    seed_installed(dir.path(), "dev.example.alpha", "alpha.jar");

    let (code, stdout, stderr) = run(
        search("series", None, &[], dir.path()),
        disconnecting_on_list_factory(),
    )
    .await;

    assert_eq!(
        code, EXIT_BRIDGE_UNAVAILABLE,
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
    assert_eq!(
        error["details"]["errors"][0]["sourceId"],
        "dev.example.alpha"
    );
}

#[tokio::test]
async fn an_empty_result_set_is_a_success_with_a_clear_message() {
    let dir = test_dir("empty");
    seed_installed(dir.path(), "dev.example.alpha", "alpha.jar");
    let factory = search_factory(
        vec![("alpha.jar", ALPHA_SOURCES)],
        vec![("123", page(EMPTY_PAGE))],
        None,
    );

    let (code, stdout, stderr) = run(search("nothing", None, &[], dir.path()), factory).await;

    assert_eq!(code, 0, "stderr: {stderr}, stdout: {stdout}");
    let data = parse(&stdout);
    assert_eq!(data["count"], 0);
    assert_eq!(data["results"], json!([]));
    assert_eq!(data["details"]["errors"], json!([]));
    assert!(stderr.contains("no series found"), "stderr: {stderr}");
}

#[tokio::test]
async fn the_json_output_matches_the_checked_in_snapshot() {
    let dir = test_dir("snapshot");
    seed_installed(dir.path(), "dev.example.alpha", "alpha.jar");

    let (code, stdout, _) = run(search("alpha", None, &[], dir.path()), standard_factory()).await;

    assert_eq!(code, 0);
    let actual = parse(&stdout);
    let expected: Value = serde_json::from_str(EXPECTED_JSON).expect("expected snapshot is valid");
    assert_eq!(actual, expected);
}

#[tokio::test]
async fn an_exact_source_id_wins_over_another_sources_name() {
    let dir = test_dir("exact-id-priority");
    seed_installed(dir.path(), "dev.example.alpha", "alpha.jar");
    seed_installed(dir.path(), "dev.example.beta", "beta.jar");
    // Alpha provides id 123. Beta provides a source whose name is also 123.
    let beta_named = r#"{"sources":[{"id":"456","name":"123","language":"fr"}]}"#;
    let factory = search_factory(
        vec![("alpha.jar", ALPHA_SOURCES), ("beta.jar", beta_named)],
        vec![("123", page(ALPHA_PAGE)), ("456", page(BETA_PAGE))],
        None,
    );

    let (code, stdout, stderr) = run(search("series", Some("123"), &[], dir.path()), factory).await;

    assert_eq!(code, 0, "stderr: {stderr}, stdout: {stdout}");
    let data = parse(&stdout);
    assert_eq!(data["count"], 1);
    assert_eq!(data["results"][0]["sourceId"], "123");
    assert_eq!(data["results"][0]["package"], "dev.example.alpha");
}

#[tokio::test]
async fn a_package_qualified_selector_selects_one_same_name_source() {
    let dir = test_dir("qualified-selector");
    seed_installed(dir.path(), "dev.example.alpha", "alpha.jar");
    seed_installed(dir.path(), "dev.example.beta", "beta.jar");
    let factory = search_factory(
        vec![("alpha.jar", ALPHA_SOURCES), ("beta.jar", BETA_SOURCES)],
        vec![("123", page(ALPHA_PAGE)), ("456", page(BETA_PAGE))],
        None,
    );

    let (code, stdout, stderr) = run(
        search("series", Some("dev.example.beta:456"), &[], dir.path()),
        factory,
    )
    .await;

    assert_eq!(code, 0, "stderr: {stderr}, stdout: {stdout}");
    let data = parse(&stdout);
    assert_eq!(data["count"], 1);
    assert_eq!(data["results"][0]["sourceId"], "456");
    assert_eq!(data["results"][0]["package"], "dev.example.beta");
}

#[tokio::test]
async fn a_qualified_selector_ignores_a_failing_unrelated_package_listing() {
    let dir = test_dir("qualified-unrelated-fails");
    seed_installed(dir.path(), "dev.example.alpha", "alpha.jar");
    seed_installed(dir.path(), "dev.example.beta", "beta.jar");
    let listed = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&listed);
    let factory = responding_with(
        Arc::new(move |method, message| {
            if method == "getSearchManga" {
                return Some(page(BETA_PAGE));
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
                serde_json::from_str(BETA_SOURCES).expect("sources"),
            ))
        }),
        None,
    );

    let (code, stdout, stderr) = run(
        search("series", Some("dev.example.beta:456"), &[], dir.path()),
        factory,
    )
    .await;

    assert_eq!(code, 0, "stderr: {stderr}, stdout: {stdout}");
    let data = parse(&stdout);
    assert_eq!(data["count"], 1);
    assert_eq!(data["results"][0]["title"], "Beta Series");
    assert_eq!(data["results"][0]["package"], "dev.example.beta");
    let listed = listed.lock().expect("capture is usable");
    assert_eq!(listed.len(), 1, "listed jars: {listed:?}");
    assert!(listed[0].contains("beta.jar"), "listed jars: {listed:?}");
}

#[tokio::test]
async fn a_source_named_with_a_colon_is_selectable_by_its_full_name() {
    let dir = test_dir("colon-name");
    seed_installed(dir.path(), "dev.example.alpha", "alpha.jar");
    seed_installed(dir.path(), "dev.example.beta", "beta.jar");
    let beta_colon = r#"{"sources":[{"id":"456","name":"Foo: Bar","language":"fr"}]}"#;
    let factory = search_factory(
        vec![("alpha.jar", ALPHA_SOURCES), ("beta.jar", beta_colon)],
        vec![("456", page(BETA_PAGE))],
        None,
    );

    let (code, stdout, stderr) =
        run(search("series", Some("Foo: Bar"), &[], dir.path()), factory).await;

    assert_eq!(code, 0, "stderr: {stderr}, stdout: {stdout}");
    let data = parse(&stdout);
    assert_eq!(data["count"], 1);
    assert_eq!(data["results"][0]["sourceId"], "456");
    assert_eq!(data["results"][0]["sourceName"], "Foo: Bar");
    assert_eq!(data["results"][0]["package"], "dev.example.beta");
}

#[tokio::test]
async fn selector_less_search_does_not_duplicate_one_source_results() {
    let dir = test_dir("dedup-results");
    seed_installed(dir.path(), "dev.example.alpha", "alpha.jar");
    seed_installed(dir.path(), "dev.example.beta", "beta.jar");
    // Both packages provide the same source id and return the same series.
    let factory = search_factory(
        vec![("alpha.jar", ALPHA_SOURCES), ("beta.jar", ALPHA_SOURCES)],
        vec![("123", page(ALPHA_PAGE))],
        None,
    );

    let (code, stdout, stderr) = run(search("series", None, &[], dir.path()), factory).await;

    assert_eq!(code, 0, "stderr: {stderr}, stdout: {stdout}");
    let data = parse(&stdout);
    assert_eq!(data["count"], 1, "results: {}", data["results"]);
}

#[tokio::test]
async fn an_empty_source_selector_is_a_usage_error_without_a_store_write() {
    let dir = test_dir("empty-selector");
    // No seed: validation must happen before the store is created.
    let (code, stdout, _) = run(
        search("series", Some(""), &[], dir.path()),
        standard_factory(),
    )
    .await;

    assert_eq!(code, 2);
    let error = parse(&stdout);
    assert_eq!(error["code"], "usage");
    assert!(
        !dir.path().join("zxcp.sqlite3").exists(),
        "empty selector created a store"
    );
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
async fn a_closed_stderr_still_produces_exactly_one_json_object() {
    let dir = test_dir("closed-stderr");
    seed_installed(dir.path(), "dev.example.alpha", "alpha.jar");
    let mut stdout = Vec::new();
    let code = run_with_streams(
        search("alpha", None, &[], dir.path()),
        standard_factory(),
        &mut stdout,
        &mut FailingWriter,
        no_confirmation(),
    )
    .await;

    assert_eq!(code, 0);
    let data = parse(&String::from_utf8(stdout).expect("stdout is UTF-8"));
    assert_eq!(data["command"], "search");
    assert_eq!(data["count"], 1);
}

#[tokio::test]
async fn human_output_goes_to_stdout_without_json() {
    let dir = test_dir("human");
    seed_installed(dir.path(), "dev.example.alpha", "alpha.jar");
    let mut cli = search("alpha", None, &[], dir.path());
    cli.json = false;

    let (code, stdout, stderr) = run(cli, standard_factory()).await;

    assert_eq!(code, 0, "stderr: {stderr}");
    assert!(stdout.contains("Alpha Series"), "stdout: {stdout}");
    assert!(!stdout.trim_start().starts_with('{'), "stdout: {stdout}");
}

fn forged_factory() -> SpawnTransport {
    search_factory(
        vec![("alpha.jar", ALPHA_SOURCES)],
        vec![("123", page(FORGED_PAGE))],
        None,
    )
}

#[tokio::test]
async fn remote_newlines_do_not_forge_extra_human_lines() {
    let dir = test_dir("human-forged-fields");
    seed_installed(dir.path(), "dev.example.alpha", "alpha.jar");
    let mut cli = search("alpha", None, &[], dir.path());
    cli.json = false;

    let (code, stdout, stderr) = run(cli, forged_factory()).await;

    assert_eq!(code, 0, "stderr: {stderr}");
    assert_eq!(stdout.lines().count(), 1, "stdout: {stdout}");
    assert!(stdout.contains(r"TITLE=Good\nURL=evil"), "stdout: {stdout}");
    assert!(
        stdout.contains(r"URL=https://series.test/\nTITLE=forged"),
        "stdout: {stdout}"
    );
    assert!(!stdout.contains("\nURL=evil"), "stdout: {stdout}");
    assert!(!stdout.contains("\nTITLE=forged"), "stdout: {stdout}");
}

#[tokio::test]
async fn json_output_keeps_remote_fields_unchanged() {
    let dir = test_dir("json-forged-fields");
    seed_installed(dir.path(), "dev.example.alpha", "alpha.jar");

    let (code, stdout, stderr) =
        run(search("alpha", None, &[], dir.path()), forged_factory()).await;

    assert_eq!(code, 0, "stderr: {stderr}");
    let data = parse(&stdout);
    assert_eq!(data["results"][0]["title"], "Good\nURL=evil");
    assert_eq!(
        data["results"][0]["url"],
        "https://series.test/\nTITLE=forged"
    );
    assert_eq!(stderr.lines().count(), 1, "stderr: {stderr}");
}

#[tokio::test]
async fn a_selector_on_an_empty_store_is_a_usage_error() {
    let dir = test_dir("empty-store-selector");

    let (code, stdout, _) = run(
        search("alpha", Some("missing"), &[], dir.path()),
        standard_factory(),
    )
    .await;

    assert_eq!(code, 2);
    let error = parse(&stdout);
    assert_eq!(error["code"], "usage");
    assert!(
        error["message"]
            .as_str()
            .is_some_and(|message| message.contains("no source matches missing")),
        "error: {error}"
    );
}

struct FailFirstStdout {
    attempts: usize,
    written: Vec<u8>,
}

impl Write for FailFirstStdout {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.attempts += 1;
        if self.attempts == 1 {
            return Err(std::io::Error::other("stdout is closed"));
        }
        self.written.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn a_stdout_failure_in_the_search_result_writes_no_second_result() {
    let dir = test_dir("stdout-fails-once");
    seed_installed(dir.path(), "dev.example.alpha", "alpha.jar");
    let mut stdout = FailFirstStdout {
        attempts: 0,
        written: Vec::new(),
    };
    let mut stderr = Vec::new();
    let code = run_with_streams(
        search("series", None, &[], dir.path()),
        standard_factory(),
        &mut stdout,
        &mut stderr,
        no_confirmation(),
    )
    .await;

    assert_eq!(code, 1);
    assert_eq!(stdout.attempts, 1, "a second result was written to stdout");
    assert!(stdout.written.is_empty(), "stdout received a second result");
    assert!(
        String::from_utf8_lossy(&stderr).contains("stdout is closed"),
        "stderr: {}",
        String::from_utf8_lossy(&stderr)
    );
}

#[tokio::test]
async fn an_empty_store_reports_that_no_source_is_available() {
    let dir = test_dir("no-sources");

    let (code, stdout, _) = run(search("alpha", None, &[], dir.path()), standard_factory()).await;

    assert_eq!(code, 1);
    let error = parse(&stdout);
    assert!(
        error["message"]
            .as_str()
            .is_some_and(|message| message.contains("no source is available"))
    );
}

#[tokio::test]
async fn search_sort_filter_sends_its_direction() {
    let dir = test_dir("sort-direction");
    seed_installed(dir.path(), "dev.example.alpha", "alpha.jar");
    let (requests, mut received) = mpsc::unbounded_channel();
    let factory = search_factory(
        vec![("alpha.jar", ALPHA_SOURCES)],
        vec![("123", page(ALPHA_PAGE))],
        Some(requests),
    );
    let (code, stdout, stderr) = run(
        search("alpha", None, &["Order=1:desc"], dir.path()),
        factory,
    )
    .await;

    assert_eq!(code, 0, "stderr: {stderr}, stdout: {stdout}");
    let mut search_request = None;
    while let Ok(request) = received.try_recv() {
        if request["method"] == "getSearchManga" {
            search_request = Some(request);
        }
    }
    let request = search_request.expect("search request was sent");
    assert_eq!(
        request["params"]["filters"],
        json!([{"name": "Order", "value": "1:desc"}])
    );
}

#[tokio::test]
async fn search_text_filter_keeps_a_desc_suffix_literally() {
    let dir = test_dir("text-suffix");
    seed_installed(dir.path(), "dev.example.alpha", "alpha.jar");
    let (requests, mut received) = mpsc::unbounded_channel();
    let factory = search_factory(
        vec![("alpha.jar", ALPHA_SOURCES)],
        vec![("123", page(ALPHA_PAGE))],
        Some(requests),
    );
    let (code, stdout, stderr) = run(
        search("alpha", None, &["Author=Smith:desc"], dir.path()),
        factory,
    )
    .await;

    assert_eq!(code, 0, "stderr: {stderr}, stdout: {stdout}");
    let mut search_request = None;
    while let Ok(request) = received.try_recv() {
        if request["method"] == "getSearchManga" {
            search_request = Some(request);
        }
    }
    let request = search_request.expect("search request was sent");
    assert_eq!(
        request["params"]["filters"],
        json!([{"name": "Author", "value": "Smith:desc"}])
    );
}
