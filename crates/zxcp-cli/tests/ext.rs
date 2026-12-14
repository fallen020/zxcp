// SPDX-License-Identifier: GPL-3.0-or-later

//! Extension browse commands observed through the CLI against stored index data.

mod common;

use std::{io::Write, path::Path, process::Command as StdCommand};

use flate2::{Compression, write::GzEncoder};
use prost::Message;
use serde_json::Value;
use zxcp_cli::{Cli, Command, ExtCommand, no_confirmation, run_with_streams};
use zxcp_ext::{
    ExtensionRecord, Repository, SourceRecord, Store, extension_summaries,
    index::{Extension, Index, Resources, decode_index},
};

const FINGERPRINT: &str = "9add655a78e96c4ec7a53ef89dccb557cb5d767489fac5e785d671a5a75d4da2";
const INLINE: &[u8] = include_bytes!("../../zxcp-ext/tests/fixtures/index-inline.pb.gz");

fn data_dir(name: &str) -> tempfile::TempDir {
    common::test_dir(&format!("ext-{name}"))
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

fn store_fixture(data_dir: &Path, bytes: &[u8]) {
    let index = decode_index(bytes).expect("decode index fixture");
    let summaries = extension_summaries(&index);
    let records: Vec<ExtensionRecord> = summaries.iter().map(ExtensionRecord::from).collect();
    let sources: Vec<SourceRecord> = summaries
        .iter()
        .flat_map(|summary| summary.sources.iter().cloned())
        .collect();
    let mut store = Store::open(data_dir.join("zxcp.sqlite3")).expect("open database");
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
    store_fixture(dir.path(), INLINE);
    let (value, output) = json_output(&["ext", "list"], dir.path());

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
    store_fixture(dir.path(), INLINE);
    let (value, output) = json_output(&["ext", "search", "FR"], dir.path());

    assert!(output.status.success());
    assert_eq!(value["command"], "ext search");
    assert_eq!(value["query"], "FR");
    assert_eq!(value["count"], 1);
    assert_eq!(value["extensions"][0]["package"], "dev.example.beta");
}

#[test]
fn ext_search_matches_an_extension_name_ignoring_case() {
    let dir = data_dir("search-name");
    store_fixture(dir.path(), INLINE);
    let (value, output) = json_output(&["ext", "search", "alpha comics"], dir.path());

    assert!(output.status.success());
    assert_eq!(value["count"], 1);
    assert_eq!(value["extensions"][0]["package"], "dev.example.alpha");
}

#[test]
fn an_empty_result_is_a_success_with_a_clear_message() {
    let dir = data_dir("empty");
    store_fixture(dir.path(), INLINE);
    let (value, output) = json_output(&["ext", "search", "missing"], dir.path());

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
    store_fixture(dir.path(), &index_with(extension));
    let (value, output) = json_output(&["ext", "list"], dir.path());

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
    store_fixture(dir.path(), INLINE);
    let store = Store::open(dir.path().join("zxcp.sqlite3")).expect("open database");
    store
        .set_installed("dev.example.beta", true)
        .expect("record installation");

    let (value, output) = json_output(&["ext", "list"], dir.path());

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
    store_fixture(dir.path(), &index_with(extension));
    let (value, output) = json_output(&["ext", "list"], dir.path());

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

struct FailingWriter {
    attempts: usize,
}

impl Write for FailingWriter {
    fn write(&mut self, _bytes: &[u8]) -> std::io::Result<usize> {
        self.attempts += 1;
        Err(std::io::Error::other("stderr is closed"))
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.attempts += 1;
        Err(std::io::Error::other("stderr is closed"))
    }
}

fn ext_list_cli(data_dir: &Path, json: bool) -> Cli {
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
            action: ExtCommand::List,
        },
    }
}

#[tokio::test]
async fn a_closed_stderr_still_produces_exactly_one_json_object() {
    let dir = data_dir("closed-stderr");
    store_fixture(dir.path(), INLINE);

    // The failing writer makes every stderr write fail, so the JSON result
    // is produced only if a failed stderr echo does not suppress it.
    let mut stdout = Vec::new();
    let mut stderr = FailingWriter { attempts: 0 };
    let code = run_with_streams(
        ext_list_cli(dir.path(), true),
        Box::new(|| Box::pin(async { Err(zxcp_bridge::BridgeError::JarNotEmbedded) })),
        &mut stdout,
        &mut stderr,
        no_confirmation(),
    )
    .await;

    assert_eq!(code, 0);
    assert!(stderr.attempts > 0, "stderr write was never attempted");
    let value: Value = serde_json::from_slice(&stdout).expect("stdout is exactly one JSON object");
    assert_eq!(value["command"], "ext list");
    assert_eq!(value["count"], 2);

    // In human mode stderr carries errors, so losing it turns a successful
    // result into a failure instead of being swallowed.
    let mut stdout = Vec::new();
    let mut stderr = FailingWriter { attempts: 0 };
    let code = run_with_streams(
        ext_list_cli(dir.path(), false),
        Box::new(|| Box::pin(async { Err(zxcp_bridge::BridgeError::JarNotEmbedded) })),
        &mut stdout,
        &mut stderr,
        no_confirmation(),
    )
    .await;

    assert_eq!(code, 1);
    assert!(stderr.attempts > 0, "stderr write was never attempted");
}

#[test]
fn remote_newlines_do_not_forge_extra_browse_human_lines() {
    let dir = data_dir("human-forged-fields");
    let extension = Extension {
        name: "Good\nNAME=evil\u{1b}[31m".to_owned(),
        package_name: "dev.example.alpha".to_owned(),
        extension_lib: "1.6".to_owned(),
        version_code: 106_001,
        version_name: "1.6.1".to_owned(),
        resources: Some(Resources {
            jar_url: Some("https://cdn.example.test/alpha.jar".to_owned()),
            ..Resources::default()
        }),
        sources: vec![zxcp_ext::index::Source {
            id: 123,
            name: "Alpha\nNAME=forged-source".to_owned(),
            language: "en".to_owned(),
            home_url: "https://series.test".to_owned(),
            ..zxcp_ext::index::Source::default()
        }],
        ..Extension::default()
    };
    store_fixture(dir.path(), &index_with(extension));
    let output = cli(dir.path())
        .args(["ext", "list"])
        .output()
        .expect("run ext list");

    assert!(output.status.success());
    let table = String::from_utf8_lossy(&output.stdout);
    assert_eq!(table.lines().count(), 2, "table: {table}");
    assert!(table.contains(r"NAME=Good\nNAME=evil"), "table: {table}");
    assert!(
        table.contains(r"Alpha\nNAME=forged-source"),
        "table: {table}"
    );
    assert!(!table.contains("\nNAME=evil"), "table: {table}");
    assert!(!table.contains('\u{1b}'), "table: {table}");
    assert!(table.contains(r"\u{001b}"), "table: {table}");

    let (value, _) = json_output(&["ext", "list"], dir.path());
    assert_eq!(value["extensions"][0]["name"], "Good\nNAME=evil\u{1b}[31m");
    assert_eq!(
        value["extensions"][0]["sources"][0]["name"],
        "Alpha\nNAME=forged-source"
    );
}

#[test]
fn ext_list_prints_a_human_table_without_json() {
    let dir = data_dir("human");
    store_fixture(dir.path(), INLINE);
    let output = cli(dir.path())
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
