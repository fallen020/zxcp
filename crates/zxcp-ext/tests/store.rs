// SPDX-License-Identifier: GPL-3.0-or-later

//! SQLite round-trips, idempotent migrations, and fingerprint pinning through the public store.

use std::{
    fs,
    path::PathBuf,
    sync::atomic::{AtomicUsize, Ordering},
};

use zxcp_ext::{Error, Repository, SourceRecord, Store};

const FINGERPRINT: &str = "9add655a78e96c4ec7a53ef89dccb557cb5d767489fac5e785d671a5a75d4da2";
const INDEX_URL: &str = "http://127.0.0.1:8080/repo/index.pb";

fn temp_db(name: &str) -> PathBuf {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("zxcp-store-{}-{id}-{name}", std::process::id()));
    fs::create_dir_all(&dir).expect("create test directory");
    dir.join("state.sqlite3")
}

fn repository(url: &str, fingerprint: &str) -> Repository {
    Repository {
        name: "Comic Repository".to_owned(),
        index_url: url.to_owned(),
        badge: "verified".to_owned(),
        website: "https://repo.example.test".to_owned(),
        signing_key: fingerprint.to_owned(),
    }
}

fn sources() -> Vec<SourceRecord> {
    vec![SourceRecord {
        package: "dev.example.alpha".to_owned(),
        source_id: 6_806_364_484_827_870_351,
        name: "Alpha EN".to_owned(),
        language: "en".to_owned(),
        base_url: "https://alpha.example.test".to_owned(),
    }]
}

#[test]
fn migrations_can_run_twice_on_the_same_database() {
    let path = temp_db("twice");
    drop(Store::open(&path).expect("first open applies migrations"));

    let store = Store::open(&path).expect("second open is idempotent");

    let repositories = store.list_repositories().expect("list repositories");
    assert!(
        repositories.is_empty(),
        "unexpected repositories: {repositories:?}"
    );
}

#[test]
fn repository_and_source_rows_survive_a_reopen() {
    let path = temp_db("restart");
    {
        let mut store = Store::open(&path).expect("open database");
        store
            .add_repository(&repository(INDEX_URL, FINGERPRINT), &sources())
            .expect("store repository");
    }
    let store = Store::open(&path).expect("reopen database");

    assert_eq!(
        store.list_repositories().expect("list")[0].signing_key,
        FINGERPRINT
    );
    assert_eq!(
        store.list_sources(INDEX_URL).expect("list sources")[0].source_id,
        6_806_364_484_827_870_351
    );
}

#[test]
fn re_adding_the_same_repository_does_not_duplicate_sources() {
    let path = temp_db("idempotent");
    let mut store = Store::open(&path).expect("open database");
    store
        .add_repository(&repository(INDEX_URL, FINGERPRINT), &sources())
        .expect("first add");
    store
        .add_repository(&repository(INDEX_URL, FINGERPRINT), &sources())
        .expect("second add");

    assert_eq!(
        store.list_sources(INDEX_URL).expect("list sources").len(),
        1
    );
}

#[test]
fn a_changed_fingerprint_is_rejected_and_the_pinned_one_is_kept() {
    let path = temp_db("trust");
    let mut store = Store::open(&path).expect("open database");
    store
        .add_repository(&repository(INDEX_URL, FINGERPRINT), &sources())
        .expect("first add pins the fingerprint");
    let changed = "1111111111111111111111111111111111111111111111111111111111111111";

    let error = store
        .add_repository(&repository(INDEX_URL, changed), &sources())
        .expect_err("fingerprint change is refused");

    assert!(matches!(error, Error::FingerprintChanged { .. }));
    assert_eq!(
        store
            .find_repository(INDEX_URL)
            .expect("find")
            .expect("repository exists")
            .signing_key,
        FINGERPRINT
    );
}

#[test]
fn repositories_with_the_same_name_can_use_different_urls() {
    let path = temp_db("mirror");
    let mut store = Store::open(&path).expect("open database");
    let mirror = "https://mirror.example.test/repo/index.pb";
    store
        .add_repository(&repository(INDEX_URL, FINGERPRINT), &sources())
        .expect("store first URL");
    store
        .add_repository(&repository(mirror, FINGERPRINT), &sources())
        .expect("store mirror URL");

    assert_eq!(store.list_repositories().expect("list").len(), 2);
}

#[test]
fn an_unconfirmed_fingerprint_is_never_stored() {
    let path = temp_db("unconfirmed");
    let mut store = Store::open(&path).expect("open database");

    let error = store
        .add_repository(&repository(INDEX_URL, "NO_SIGNING_KEY"), &sources())
        .expect_err("sentinel is untrusted");

    assert!(matches!(error, Error::TrustConfirmationRequired { .. }));
    let repositories = store.list_repositories().expect("list");
    assert!(
        repositories.is_empty(),
        "unexpected repositories: {repositories:?}"
    );
}

#[test]
fn an_invalid_fingerprint_is_never_stored() {
    let path = temp_db("invalid-key");
    let mut store = Store::open(&path).expect("open database");

    let error = store
        .add_repository(&repository(INDEX_URL, "abc123"), &sources())
        .expect_err("invalid fingerprint is refused");

    assert!(matches!(error, Error::InvalidIndex { .. }));
    let repositories = store.list_repositories().expect("list");
    assert!(
        repositories.is_empty(),
        "unexpected repositories: {repositories:?}"
    );
}
