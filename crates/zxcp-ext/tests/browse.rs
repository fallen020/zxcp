// SPDX-License-Identifier: GPL-3.0-or-later

//! Browsing stored index extensions through the public store, with no network access.

use std::{
    fs,
    io::Write,
    path::PathBuf,
    sync::atomic::{AtomicUsize, Ordering},
};

use flate2::{Compression, write::GzEncoder};
use prost::Message;
use zxcp_ext::{
    ExtensionRecord, Repository, SourceRecord, Store, extension_summaries,
    index::{Extension, Index, Resources, decode_index},
};

const FINGERPRINT: &str = "9add655a78e96c4ec7a53ef89dccb557cb5d767489fac5e785d671a5a75d4da2";
const INDEX_URL: &str = "http://127.0.0.1:8080/repo/index.pb";

fn temp_db(name: &str) -> PathBuf {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("zxcp-browse-{}-{id}-{name}", std::process::id()));
    fs::create_dir_all(&dir).expect("create test directory");
    dir.join("state.sqlite3")
}

fn repository() -> Repository {
    Repository {
        name: "Comic Repository".to_owned(),
        index_url: INDEX_URL.to_owned(),
        badge: "verified".to_owned(),
        website: "https://repo.example.test".to_owned(),
        signing_key: FINGERPRINT.to_owned(),
    }
}

fn sources() -> Vec<SourceRecord> {
    vec![
        SourceRecord {
            package: "dev.example.alpha".to_owned(),
            source_id: 6_806_364_484_827_870_351,
            name: "Alpha EN".to_owned(),
            language: "en".to_owned(),
            base_url: "https://alpha.example.test".to_owned(),
        },
        SourceRecord {
            package: "dev.example.beta".to_owned(),
            source_id: 42,
            name: "Beta FR".to_owned(),
            language: "fr".to_owned(),
            base_url: "https://beta.example.test".to_owned(),
        },
    ]
}

fn extensions() -> Vec<ExtensionRecord> {
    vec![
        ExtensionRecord {
            package: "dev.example.alpha".to_owned(),
            name: "Alpha Comics".to_owned(),
            version_code: 106_001,
            version_name: "1.6.1".to_owned(),
            extension_lib: "1.6".to_owned(),
            jar_url: Some("https://cdn.example.test/alpha.jar".to_owned()),
        },
        ExtensionRecord {
            package: "dev.example.beta".to_owned(),
            name: "Beta Comics".to_owned(),
            version_code: 106_002,
            version_name: "1.6.2".to_owned(),
            extension_lib: "1.6".to_owned(),
            jar_url: Some("https://cdn.example.test/beta.jar".to_owned()),
        },
    ]
}

fn gzip(bytes: &[u8]) -> Vec<u8> {
    let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
    encoder.write_all(bytes).expect("encode gzip fixture");
    encoder.finish().expect("finish gzip fixture")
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
    gzip(&index.encode_to_vec())
}

fn extension_with(jar_url: Option<&str>, library: &str) -> Extension {
    Extension {
        name: "Alpha Comics".to_owned(),
        package_name: "dev.example.alpha".to_owned(),
        resources: Some(Resources {
            jar_url: jar_url.map(str::to_owned),
            ..Resources::default()
        }),
        extension_lib: library.to_owned(),
        version_code: 106_001,
        version_name: "1.6.1".to_owned(),
        sources: vec![zxcp_ext::index::Source {
            name: "Alpha EN".to_owned(),
            language: "en".to_owned(),
            ..zxcp_ext::index::Source::default()
        }],
        ..Extension::default()
    }
}

fn stored_browse(name: &str, extension: Extension) -> zxcp_ext::BrowseExtension {
    let index = decode_index(&index_with(extension)).expect("decode fixture index");
    let records: Vec<ExtensionRecord> = extension_summaries(&index)
        .iter()
        .map(ExtensionRecord::from)
        .collect();
    let path = temp_db(name);
    let mut store = Store::open(&path).expect("open database");
    store
        .add_repository_with_extensions(&repository(), &[], &records)
        .expect("store repository and extensions");
    store
        .list_browse_extensions(None)
        .expect("list extensions")
        .pop()
        .expect("one extension is listed")
}

#[test]
fn an_extension_without_a_jar_is_flagged_with_an_explicit_reason() {
    let row = stored_browse("no-jar", extension_with(None, "1.6"));

    assert!(!row.supported);
    assert_eq!(
        row.unsupported_reason.as_deref(),
        Some("no JAR published, unsupported in v1")
    );
}

#[test]
fn an_extension_outside_the_supported_library_set_is_flagged_with_a_reason() {
    let row = stored_browse(
        "bad-library",
        extension_with(Some("https://a.test/x.jar"), "2.0"),
    );

    assert!(!row.supported);
    assert!(
        row.unsupported_reason
            .as_deref()
            .is_some_and(|reason| reason.contains("2.0") && reason.contains("supported")),
        "{:?}",
        row.unsupported_reason
    );
}

#[test]
fn an_extension_from_a_gzip_index_fixture_is_supported() {
    let fixture = include_bytes!("fixtures/index-inline.pb.gz");
    let index = decode_index(fixture).expect("decode inline index fixture");
    let records: Vec<ExtensionRecord> = extension_summaries(&index)
        .iter()
        .map(ExtensionRecord::from)
        .collect();

    assert_eq!(records.len(), 2);
    assert_eq!(records[0].version_code, 106_001);
    assert_eq!(
        records[0].jar_url.as_deref(),
        Some("https://cdn.example.test/alpha.jar")
    );
}

#[test]
fn list_returns_every_stored_extension_with_its_index_fields() {
    let path = temp_db("list-fields");
    let mut store = Store::open(&path).expect("open database");
    store
        .add_repository_with_extensions(&repository(), &sources(), &extensions())
        .expect("store repository and extensions");

    let rows = store
        .list_browse_extensions(None)
        .expect("list stored extensions");
    let alpha = rows
        .iter()
        .find(|row| row.package == "dev.example.alpha")
        .expect("alpha is listed");

    assert_eq!(rows.len(), 2);
    assert_eq!(alpha.name, "Alpha Comics");
    assert_eq!(alpha.version_code, 106_001);
    assert_eq!(alpha.version_name, "1.6.1");
    assert_eq!(alpha.language, "en");
    assert_eq!(alpha.badge, "verified");
    assert_eq!(alpha.sources.len(), 1);
    assert_eq!(alpha.sources[0].name, "Alpha EN");
    assert!(!alpha.installed);
    assert!(alpha.supported);
    assert_eq!(alpha.unsupported_reason, None);
}

#[test]
fn search_matches_extension_names_ignoring_case() {
    let path = temp_db("search-name");
    let mut store = Store::open(&path).expect("open database");
    store
        .add_repository_with_extensions(&repository(), &sources(), &extensions())
        .expect("store repository and extensions");

    let rows = store
        .list_browse_extensions(Some("ALPHA comics"))
        .expect("search extensions");

    assert_eq!(
        rows.iter()
            .map(|row| row.package.as_str())
            .collect::<Vec<_>>(),
        ["dev.example.alpha"]
    );
}

#[test]
fn search_matches_source_names_ignoring_case() {
    let path = temp_db("search-source");
    let mut store = Store::open(&path).expect("open database");
    store
        .add_repository_with_extensions(&repository(), &sources(), &extensions())
        .expect("store repository and extensions");

    let rows = store
        .list_browse_extensions(Some("FR"))
        .expect("search extensions");

    assert_eq!(
        rows.iter()
            .map(|row| row.package.as_str())
            .collect::<Vec<_>>(),
        ["dev.example.beta"]
    );
}

fn accented_store() -> Store {
    let path = temp_db("accented");
    let mut store = Store::open(&path).expect("open database");
    let records = vec![ExtensionRecord {
        package: "dev.example.eclair".to_owned(),
        name: "Éclair Comics".to_owned(),
        version_code: 1,
        version_name: "1.6.1".to_owned(),
        extension_lib: "1.6".to_owned(),
        jar_url: Some("https://cdn.example.test/eclair.jar".to_owned()),
    }];
    let sources = vec![SourceRecord {
        package: "dev.example.eclair".to_owned(),
        source_id: 7,
        name: "CAFÉ Source".to_owned(),
        language: "fr".to_owned(),
        base_url: "https://cafe.example.test".to_owned(),
    }];
    store
        .add_repository_with_extensions(&repository(), &sources, &records)
        .expect("store accented fixture");
    store
}

#[test]
fn search_folds_non_ascii_extension_names_in_both_directions() {
    let store = accented_store();

    let lower = store
        .list_browse_extensions(Some("éclair"))
        .expect("search with an accented lowercase query");
    let upper = store
        .list_browse_extensions(Some("ÉCLAIR"))
        .expect("search with an accented uppercase query");

    assert_eq!(lower.len(), 1);
    assert_eq!(upper.len(), 1);
}

#[test]
fn search_folds_non_ascii_source_names_in_both_directions() {
    let store = accented_store();

    let lower = store
        .list_browse_extensions(Some("café"))
        .expect("search source with an accented lowercase query");
    let upper = store
        .list_browse_extensions(Some("CAFÉ"))
        .expect("search source with an accented uppercase query");

    assert_eq!(lower.len(), 1);
    assert_eq!(upper.len(), 1);
}

#[test]
fn re_adding_a_repository_without_extensions_keeps_the_browse_rows() {
    let path = temp_db("shim-keeps-rows");
    let mut store = Store::open(&path).expect("open database");
    store
        .add_repository_with_extensions(&repository(), &sources(), &extensions())
        .expect("store repository and extensions");
    store
        .add_repository(&repository(), &sources())
        .expect("re-add through the repository shim");

    let rows = store
        .list_browse_extensions(None)
        .expect("list stored extensions");

    assert_eq!(rows.len(), 2);
}

#[test]
fn re_adding_with_an_explicit_empty_list_replaces_the_browse_rows() {
    let path = temp_db("explicit-empty");
    let mut store = Store::open(&path).expect("open database");
    store
        .add_repository_with_extensions(&repository(), &sources(), &extensions())
        .expect("store repository and extensions");
    store
        .add_repository_with_extensions(&repository(), &sources(), &[])
        .expect("replace extension rows explicitly");

    let rows = store
        .list_browse_extensions(None)
        .expect("list stored extensions");

    assert!(rows.is_empty(), "unexpected rows: {rows:?}");
}

#[test]
fn an_unmatched_query_returns_an_empty_list() {
    let path = temp_db("search-empty");
    let mut store = Store::open(&path).expect("open database");
    store
        .add_repository_with_extensions(&repository(), &sources(), &extensions())
        .expect("store repository and extensions");

    let rows = store
        .list_browse_extensions(Some("no such extension"))
        .expect("search extensions");

    assert!(rows.is_empty(), "unexpected rows: {rows:?}");
}

#[test]
fn list_includes_extensions_from_every_stored_repository() {
    let path = temp_db("two-repos");
    let mut store = Store::open(&path).expect("open database");
    store
        .add_repository_with_extensions(&repository(), &sources(), &extensions())
        .expect("store first repository");
    let mut second = repository();
    second.name = "Other Repository".to_owned();
    second.index_url = "http://127.0.0.1:8080/other/index.pb".to_owned();
    second.badge = "community".to_owned();
    store
        .add_repository_with_extensions(
            &second,
            &[],
            &[ExtensionRecord {
                package: "dev.example.gamma".to_owned(),
                name: "Gamma Comics".to_owned(),
                version_code: 3,
                version_name: "1.6.3".to_owned(),
                extension_lib: "1.6".to_owned(),
                jar_url: Some("https://cdn.example.test/gamma.jar".to_owned()),
            }],
        )
        .expect("store second repository");

    let rows = store
        .list_browse_extensions(None)
        .expect("list stored extensions");

    assert_eq!(rows.len(), 3);
    assert_eq!(
        rows.iter()
            .find(|row| row.package == "dev.example.gamma")
            .expect("gamma is listed")
            .badge,
        "community"
    );
}

#[test]
fn a_stored_packages_install_state_is_reported_in_results() {
    let path = temp_db("installed");
    let mut store = Store::open(&path).expect("open database");
    store
        .add_repository_with_extensions(&repository(), &sources(), &extensions())
        .expect("store repository and extensions");
    store
        .set_installed("dev.example.alpha", true)
        .expect("record installation");

    let rows = store
        .list_browse_extensions(None)
        .expect("list stored extensions");

    assert!(
        rows.iter()
            .find(|row| row.package == "dev.example.alpha")
            .expect("alpha is listed")
            .installed
    );
    assert!(
        !rows
            .iter()
            .find(|row| row.package == "dev.example.beta")
            .expect("beta is listed")
            .installed
    );
}
