// SPDX-License-Identifier: GPL-3.0-or-later

//! Extension browse commands observed through the CLI against stored index data.

use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command as StdCommand, Stdio},
    sync::atomic::{AtomicUsize, Ordering},
};

use flate2::{Compression, write::GzEncoder};
use prost::Message;
use serde_json::Value;
use zxcp_ext::{
    ExtensionRecord, Repository, SourceRecord, Store, extension_summaries,
    index::{Extension, Index, Resources, decode_index},
};

const FINGERPRINT: &str = "9add655a78e96c4ec7a53ef89dccb557cb5d767489fac5e785d671a5a75d4da2";
const INLINE: &[u8] = include_bytes!("../../zxcp-ext/tests/fixtures/index-inline.pb.gz");

fn data_dir(name: &str) -> PathBuf {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("zxcp-ext-cli-{}-{id}-{name}", std::process::id()));
    fs::create_dir_all(&dir).expect("create test data directory");
    dir
}

fn cli(data_dir: &Path) -> StdCommand {
    let mut command = StdCommand::new(env!("CARGO_BIN_EXE_zxcp"));
    command.arg("--data-dir").arg(data_dir);
    command
}

fn repository() -> Repository {
    Repository {
        name: "Comic Repository".to_owned(),
        index_url: "http://127.0.0.1:8080/index.pb".to_owned(),
        badge: "verified".to_owned(),
        website: "https://repo.example.test".to_owned(),
        signing_key: FINGERPRINT.to_owned(),
    }
}

fn store_fixture(dir: &Path, bytes: &[u8]) {
    let index = decode_index(bytes).expect("decode index fixture");
    let summaries = extension_summaries(&index);
    let records: Vec<ExtensionRecord> = summaries.iter().map(ExtensionRecord::from).collect();
    let sources: Vec<SourceRecord> = summaries
        .iter()
        .flat_map(|summary| summary.sources.iter().cloned())
        .collect();
    let mut store = Store::open(dir.join("zxcp.sqlite3")).expect("open database");
    store
        .add_repository_with_extensions(&repository(), &sources, &records)
        .expect("store fixture");
}

fn index_with(extension: Extension) -> Vec<u8> {
    let index = Index {
        name: "Comic Repository".to_owned(),
        signing_key: FINGERPRINT.to_owned(),
        extension_list: Some(zxcp_ext::index::ExtensionList {
            extensions: vec![extension],
        }),
        ..Index::default()
    };
    let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
    encoder
        .write_all(&index.encode_to_vec())
        .expect("encode fixture");
    encoder.finish().expect("finish fixture")
}

fn json_output(arguments: &[&str], data_dir: &Path) -> (Value, std::process::Output) {
    let output = cli(data_dir)
        .arg("--json")
        .args(arguments)
        .output()
        .expect("run zxcp");
    let value = serde_json::from_slice(&output.stdout).expect("stdout is one JSON object");
    (value, output)
}

#[test]
fn ext_list_emits_every_index_field_as_one_json_object() {
    let dir = data_dir("list-json");
    store_fixture(&dir, INLINE);
    let (value, output) = json_output(&["ext", "list"], &dir);

    assert!(output.status.success());
    assert_eq!(value["ok"], true);
    assert_eq!(value["command"], "ext list");
    assert_eq!(value["count"], 2);
    let alpha = value["extensions"][0].clone();
    assert_eq!(alpha["package"], "dev.example.alpha");
    assert_eq!(alpha["name"], "Alpha Comics");
    assert_eq!(alpha["versionCode"], 106_001);
    assert_eq!(alpha["versionName"], "1.6.1");
    assert_eq!(alpha["language"], "all");
    assert_eq!(alpha["badge"], "verified");
    assert_eq!(alpha["installed"], false);
    assert_eq!(alpha["supported"], true);
    assert_eq!(alpha["unsupportedReason"], Value::Null);
    let source_names: Vec<_> = alpha["sources"]
        .as_array()
        .expect("sources array")
        .iter()
        .map(|source| source["name"].as_str().expect("source name"))
        .collect();
    assert!(source_names.contains(&"Alpha EN"), "{source_names:?}");
    assert!(source_names.contains(&"Alpha ES"), "{source_names:?}");
    assert!(
        alpha["sources"]
            .as_array()
            .expect("sources")
            .iter()
            .any(|source| source["id"] == "6806364484827870351")
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("2 extensions"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn ext_search_matches_a_source_name_ignoring_case() {
    let dir = data_dir("search-source");
    store_fixture(&dir, INLINE);
    let (value, output) = json_output(&["ext", "search", "FR"], &dir);

    assert!(output.status.success());
    assert_eq!(value["command"], "ext search");
    assert_eq!(value["query"], "FR");
    assert_eq!(value["count"], 1);
    assert_eq!(value["extensions"][0]["package"], "dev.example.beta");
}

#[test]
fn ext_search_matches_an_extension_name_ignoring_case() {
    let dir = data_dir("search-name");
    store_fixture(&dir, INLINE);
    let (value, output) = json_output(&["ext", "search", "alpha comics"], &dir);

    assert!(output.status.success());
    assert_eq!(value["count"], 1);
    assert_eq!(value["extensions"][0]["package"], "dev.example.alpha");
}

#[test]
fn an_empty_result_is_a_success_with_a_clear_message() {
    let dir = data_dir("empty");
    store_fixture(&dir, INLINE);
    let (value, output) = json_output(&["ext", "search", "missing"], &dir);

    assert!(output.status.success());
    assert_eq!(value["count"], 0);
    assert_eq!(value["extensions"], serde_json::json!([]));
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("no extensions found"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn an_extension_without_a_jar_is_flagged_and_stdout_stays_json() {
    let dir = data_dir("no-jar");
    let extension = Extension {
        name: "Alpha Comics".to_owned(),
        package_name: "dev.example.alpha".to_owned(),
        extension_lib: "1.6".to_owned(),
        version_code: 106_001,
        version_name: "1.6.1".to_owned(),
        resources: Some(Resources::default()),
        ..Extension::default()
    };
    store_fixture(&dir, &index_with(extension));
    let (value, output) = json_output(&["ext", "list"], &dir);

    assert!(output.status.success());
    assert_eq!(value["count"], 1);
    assert_eq!(value["extensions"][0]["supported"], false);
    assert_eq!(
        value["extensions"][0]["unsupportedReason"],
        "no JAR published, unsupported in v1"
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("unsupported"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn an_installed_extension_is_reported_as_installed_in_json() {
    let dir = data_dir("installed");
    store_fixture(&dir, INLINE);
    let store = Store::open(dir.join("zxcp.sqlite3")).expect("open database");
    store
        .set_installed("dev.example.beta", true)
        .expect("record installation");

    let (value, output) = json_output(&["ext", "list"], &dir);

    assert!(output.status.success());
    assert_eq!(
        value["extensions"]
            .as_array()
            .expect("extensions")
            .iter()
            .find(|row| row["package"] == "dev.example.beta")
            .expect("beta is listed")["installed"],
        true
    );
}

#[test]
fn an_unsupported_library_version_is_flagged_in_json() {
    let dir = data_dir("library");
    let extension = Extension {
        name: "Future Comics".to_owned(),
        package_name: "dev.example.future".to_owned(),
        extension_lib: "2.0".to_owned(),
        version_code: 1,
        version_name: "2.0.1".to_owned(),
        resources: Some(Resources {
            jar_url: Some("https://cdn.example.test/future.jar".to_owned()),
            ..Resources::default()
        }),
        ..Extension::default()
    };
    store_fixture(&dir, &index_with(extension));
    let (value, output) = json_output(&["ext", "list"], &dir);

    assert!(output.status.success());
    assert_eq!(value["extensions"][0]["supported"], false);
    assert!(
        value["extensions"][0]["unsupportedReason"]
            .as_str()
            .is_some_and(|reason| reason.contains("2.0")),
        "{}",
        value
    );
}

#[test]
fn a_closed_stderr_still_produces_exactly_one_json_object() {
    let dir = data_dir("closed-stderr");
    store_fixture(&dir, INLINE);
    let mut child = cli(&dir)
        .arg("--json")
        .args(["ext", "list"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn ext list");
    drop(child.stderr.take().expect("stderr pipe"));

    let output = child.wait_with_output().expect("wait for ext list");
    let value: Value =
        serde_json::from_slice(&output.stdout).expect("stdout is exactly one JSON object");

    assert!(output.status.success());
    assert_eq!(value["command"], "ext list");
    assert_eq!(value["count"], 2);
}

#[test]
fn ext_list_prints_a_human_table_without_json() {
    let dir = data_dir("human");
    store_fixture(&dir, INLINE);
    let output = cli(&dir)
        .args(["ext", "list"])
        .output()
        .expect("run ext list");

    assert!(output.status.success());
    let table = String::from_utf8_lossy(&output.stdout);
    assert!(table.contains("Alpha Comics"), "{table}");
    assert!(table.contains("dev.example.alpha"), "{table}");
    assert!(table.contains("106001"), "{table}");
    assert!(table.contains("1.6.1"), "{table}");
    assert!(table.contains("Alpha EN"), "{table}");
    assert!(table.contains("verified"), "{table}");
}
