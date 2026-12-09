// SPDX-License-Identifier: GPL-3.0-or-later

//! SQLite round-trips, idempotent migrations, and fingerprint pinning through the public store.

mod common;

use std::{fs, path::PathBuf};

use zxcp_ext::{Error, Repository, SourceRecord, Store, store::DownloadJob};

const FINGERPRINT: &str = "9add655a78e96c4ec7a53ef89dccb557cb5d767489fac5e785d671a5a75d4da2";
const INDEX_URL: &str = "http://127.0.0.1:8080/repo/index.pb";

fn temp_db(name: &str) -> (tempfile::TempDir, PathBuf) {
    let dir = common::test_dir(&format!("store-{name}"));
    let db = dir.path().join("state.sqlite3");
    (dir, db)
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
    let (_temp_dir, path) = temp_db("twice");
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
    let (_temp_dir, path) = temp_db("restart");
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
    let (_temp_dir, path) = temp_db("idempotent");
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
    let (_temp_dir, path) = temp_db("trust");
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
    let (_temp_dir, path) = temp_db("mirror");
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
    let (_temp_dir, path) = temp_db("unconfirmed");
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
fn a_download_job_tracks_its_state_staging_path_and_page_counts() {
    let (_temp_dir, path) = temp_db("download-job");
    let store = Store::open(&path).expect("open database");
    let id = store
        .insert_job(
            "https://series.test/a/12",
            "https://series.test/a",
            "Alpha Source",
        )
        .expect("insert job");

    let queued: DownloadJob = store
        .find_job(id)
        .expect("read queued job")
        .expect("job exists");
    assert_eq!(queued.chapter_url, "https://series.test/a/12");
    assert_eq!(queued.manga_url, "https://series.test/a");
    assert_eq!(queued.source, "Alpha Source");
    assert_eq!(queued.state, "queued");
    assert_eq!(queued.attempts, 0);

    store
        .mark_job_downloading(id, "/tmp/staging")
        .expect("mark downloading");
    let active = store
        .find_job(id)
        .expect("read active job")
        .expect("job exists");
    assert_eq!(active.state, "downloading");
    assert_eq!(active.staging_path.as_deref(), Some("/tmp/staging"));

    store
        .finish_job(id, "/tmp/staging", 3, 3)
        .expect("finish job");
    let finished = store
        .find_job(id)
        .expect("read finished job")
        .expect("job exists");
    assert_eq!(finished.state, "downloaded");
    assert_eq!(finished.total_pages, Some(3));
    assert_eq!(finished.downloaded_pages, Some(3));
    assert!(finished.error.is_none());
}

#[test]
fn a_failed_download_job_keeps_the_error_and_partial_counts() {
    let (_temp_dir, path) = temp_db("failed-job");
    let store = Store::open(&path).expect("open database");
    let id = store
        .insert_job(
            "https://series.test/a/13",
            "https://series.test/a",
            "Alpha Source",
        )
        .expect("insert job");
    store
        .fail_job(id, "/tmp/staging", 2, 1, "page could not be fetched")
        .expect("fail job");

    let job = store
        .find_job(id)
        .expect("read failed job")
        .expect("job exists");
    assert_eq!(job.state, "error");
    assert_eq!(job.total_pages, Some(2));
    assert_eq!(job.downloaded_pages, Some(1));
    assert_eq!(job.error.as_deref(), Some("page could not be fetched"));
}

#[test]
fn unfinished_jobs_exclude_finished_jobs_and_can_be_found_by_chapter_url() {
    let (_temp_dir, path) = temp_db("unfinished-jobs");
    let store = Store::open(&path).expect("open database");
    let first = store
        .insert_job(
            "https://series.test/a/1",
            "https://series.test/a",
            "Alpha Source",
        )
        .expect("queue first job");
    let second = store
        .insert_job(
            "https://series.test/a/2",
            "https://series.test/a",
            "Beta Source",
        )
        .expect("queue second job");
    let finished = store
        .insert_job(
            "https://series.test/a/3",
            "https://series.test/a",
            "Alpha Source",
        )
        .expect("queue finished job");
    store
        .mark_job_downloading(first, "/tmp/staging-1")
        .expect("start first job");
    store
        .fail_job(second, "/tmp/staging-2", 2, 1, "page failed")
        .expect("fail second job");
    store
        .finish_job(finished, "/tmp/staging-3", 1, 1)
        .expect("finish third job");

    let unfinished = store.find_unfinished_jobs().expect("list unfinished jobs");
    assert_eq!(
        unfinished.iter().map(|job| job.id).collect::<Vec<_>>(),
        [first, second]
    );
    let reused = store
        .find_unfinished_job("https://series.test/a/2", "Beta Source")
        .expect("look up unfinished job")
        .expect("job exists");
    assert_eq!(reused.id, second);
    assert_eq!(reused.state, "error");
    assert!(
        store
            .find_unfinished_job("https://series.test/a/3", "Alpha Source")
            .expect("look up finished job")
            .is_none()
    );
}

#[test]
fn resuming_a_job_keeps_its_staging_path_and_increments_attempts() {
    let (_temp_dir, path) = temp_db("resume-job");
    let store = Store::open(&path).expect("open database");
    let id = store
        .insert_job(
            "https://series.test/a/4",
            "https://series.test/a",
            "Alpha Source",
        )
        .expect("insert job");
    store
        .mark_job_downloading(id, "/tmp/staging-resume")
        .expect("first attempt");
    store
        .fail_job(id, "/tmp/staging-resume", 3, 2, "page failed")
        .expect("record failure");

    store
        .mark_job_downloading(id, "/tmp/staging-resume")
        .expect("resume attempt");
    let job = store
        .find_job(id)
        .expect("read resumed job")
        .expect("job exists");

    assert_eq!(job.attempts, 2);
    assert_eq!(job.staging_path.as_deref(), Some("/tmp/staging-resume"));
    assert_eq!(job.state, "downloading");
    assert!(job.error.is_none());
    assert_eq!(job.downloaded_pages, Some(2));
}

#[test]
fn an_invalid_fingerprint_is_never_stored() {
    let (_temp_dir, path) = temp_db("invalid-key");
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

#[test]
fn a_job_records_its_source_identity_and_finished_staging_path() {
    let (_temp_dir, path) = temp_db("source-identity");
    let store = Store::open(&path).expect("open database");
    let id = store
        .insert_job_with_source(
            "https://series.test/a/20",
            "https://series.test/a",
            "Shared Name",
            Some("101"),
            Some("/tmp/extension-1.jar"),
        )
        .expect("queue job");
    let other = store
        .insert_job_with_source(
            "https://series.test/a/20",
            "https://series.test/a",
            "Shared Name",
            Some("102"),
            Some("/tmp/extension-2.jar"),
        )
        .expect("queue a second source");

    let reused = store
        .find_unfinished_job_for("https://series.test/a/20", "102", "/tmp/extension-2.jar")
        .expect("look up by source identity")
        .expect("job exists");
    assert_eq!(reused.id, other);
    assert_eq!(reused.source_id.as_deref(), Some("102"));
    assert_eq!(reused.jar_path.as_deref(), Some("/tmp/extension-2.jar"));

    store
        .mark_job_downloading(id, "/tmp/finished-staging")
        .expect("start job");
    store
        .finish_job(id, "/tmp/finished-staging", 1, 1)
        .expect("finish job");
    assert_eq!(
        store
            .find_latest_job_staging(
                "https://series.test/a/20",
                Some("101"),
                Some("/tmp/extension-1.jar")
            )
            .expect("look up finished staging")
            .as_deref(),
        Some("/tmp/finished-staging")
    );
    assert!(
        store
            .find_latest_job_staging(
                "https://series.test/a/20",
                Some("102"),
                Some("/tmp/extension-2.jar")
            )
            .expect("look up other source")
            .is_none()
    );
}

fn extension(package: &str, code: i64) -> zxcp_ext::ExtensionRecord {
    zxcp_ext::ExtensionRecord {
        package: package.to_owned(),
        name: "Extension".to_owned(),
        version_code: code,
        version_name: format!("1.6.{code}"),
        extension_lib: "1.6".to_owned(),
        jar_url: Some(format!("https://files.test/{package}.jar")),
    }
}

#[test]
fn indexed_rows_are_listed_per_repository_in_package_order() {
    let (_temp_dir, path) = temp_db("indexed-rows");
    let mut store = Store::open(&path).expect("open database");
    store
        .add_repository_with_extensions(
            &repository(INDEX_URL, FINGERPRINT),
            &[],
            &[
                extension("dev.example.beta", 2),
                extension("dev.example.alpha", 1),
            ],
        )
        .expect("store first repository");
    let other = "https://other.example.test/index.pb";
    store
        .add_repository_with_extensions(
            &repository(other, FINGERPRINT),
            &[],
            &[extension("dev.example.gamma", 3)],
        )
        .expect("store other repository");

    let rows = store
        .list_indexed_by_repository(INDEX_URL)
        .expect("list indexed rows");

    assert_eq!(
        rows.iter()
            .map(|row| row.package.as_str())
            .collect::<Vec<_>>(),
        ["dev.example.alpha", "dev.example.beta"]
    );
}

#[test]
fn installed_count_only_counts_packages_from_the_named_repository() {
    let (_temp_dir, path) = temp_db("installed-count");
    let dir = path.parent().expect("test directory");
    let jar = dir.join("alpha.jar");
    fs::write(&jar, b"artifact").expect("write artifact");
    let mut store = Store::open(&path).expect("open database");
    store
        .add_repository_with_extensions(
            &repository(INDEX_URL, FINGERPRINT),
            &[],
            &[extension("dev.example.alpha", 1)],
        )
        .expect("store repository");
    store
        .insert_installed(&zxcp_ext::store::InstalledExtension {
            package: "dev.example.alpha".to_owned(),
            version_code: 1,
            version_name: "1.6.1".to_owned(),
            jar_path: jar.to_string_lossy().into_owned(),
            signer_fingerprint: FINGERPRINT.to_owned(),
            extension_lib: "1.6".to_owned(),
        })
        .expect("record installation");

    assert_eq!(
        store
            .installed_count_for_repository("Comic Repository")
            .expect("count installed"),
        1
    );
    assert_eq!(
        store
            .installed_count_for_repository("Unknown Repository")
            .expect("count installed"),
        0
    );
}

#[test]
fn removing_a_repository_keeps_installed_rows_and_their_fingerprints() {
    let (_temp_dir, path) = temp_db("remove-repository");
    let dir = path.parent().expect("test directory");
    let jar = dir.join("kept.jar");
    fs::write(&jar, b"artifact").expect("write artifact");
    let mut store = Store::open(&path).expect("open database");
    store
        .add_repository_with_extensions(
            &repository(INDEX_URL, FINGERPRINT),
            &sources(),
            &[extension("dev.example.alpha", 1)],
        )
        .expect("store repository");
    store
        .insert_installed(&zxcp_ext::store::InstalledExtension {
            package: "dev.example.alpha".to_owned(),
            version_code: 1,
            version_name: "1.6.1".to_owned(),
            jar_path: jar.to_string_lossy().into_owned(),
            signer_fingerprint: FINGERPRINT.to_owned(),
            extension_lib: "1.6".to_owned(),
        })
        .expect("record installation");

    store
        .remove_repository("Comic Repository")
        .expect("remove repository");

    assert_eq!(
        store.list_repositories().expect("list"),
        [] as [zxcp_ext::Repository; 0]
    );
    assert_eq!(
        store.list_sources(INDEX_URL).expect("sources"),
        [] as [zxcp_ext::SourceRecord; 0]
    );
    assert_eq!(
        store
            .list_indexed_by_repository(INDEX_URL)
            .expect("index rows"),
        [] as [zxcp_ext::ExtensionRecord; 0]
    );
    let installed = store
        .find_installed("dev.example.alpha")
        .expect("find installed")
        .expect("installed row survives");
    assert_eq!(installed.signer_fingerprint, FINGERPRINT);
    assert!(jar.exists());
}

#[test]
fn removing_an_unknown_repository_reports_the_name() {
    let (_temp_dir, path) = temp_db("remove-unknown");
    let store = Store::open(&path).expect("open database");

    let error = store
        .remove_repository("Missing Repository")
        .expect_err("unknown name is refused");

    assert!(matches!(error, Error::RepositoryNotFound { .. }));
    assert!(error.to_string().contains("Missing Repository"));
}

#[test]
fn a_repository_can_be_found_by_name() {
    let (_temp_dir, path) = temp_db("find-by-name");
    let mut store = Store::open(&path).expect("open database");
    store
        .add_repository(&repository(INDEX_URL, FINGERPRINT), &[])
        .expect("store repository");

    let found = store
        .repositories_by_name("Comic Repository")
        .expect("find by name");

    assert_eq!(found.len(), 1);
    assert_eq!(found[0].index_url, INDEX_URL);
}

#[test]
fn a_name_shared_by_two_repositories_refuses_removal() {
    let (_temp_dir, path) = temp_db("ambiguous-name");
    let mut store = Store::open(&path).expect("open database");
    let mirror = "https://mirror.example.test/index.pb";
    store
        .add_repository(&repository(INDEX_URL, FINGERPRINT), &[])
        .expect("store first repository");
    store
        .add_repository(&repository(mirror, FINGERPRINT), &[])
        .expect("store second repository");

    let error = store
        .remove_repository("Comic Repository")
        .expect_err("ambiguous name is refused");

    assert!(matches!(error, Error::AmbiguousRepositoryName { .. }));
    assert_eq!(
        store
            .repositories_by_name("Comic Repository")
            .expect("list")
            .len(),
        2
    );
}

#[test]
fn confirming_a_new_key_updates_the_pin_and_index_rows_together() {
    let (_temp_dir, path) = temp_db("atomic-key");
    let changed = "1111111111111111111111111111111111111111111111111111111111111111";
    let mut store = Store::open(&path).expect("open database");
    store
        .add_repository_with_extensions(
            &repository(INDEX_URL, FINGERPRINT),
            &[],
            &[extension("dev.example.alpha", 1)],
        )
        .expect("store repository");
    let mut replacement = repository(INDEX_URL, changed);
    replacement.name = "Renamed Repository".to_owned();

    store
        .confirm_key_and_store(
            &replacement,
            &[],
            &[extension("dev.example.beta", 2)],
            changed,
        )
        .expect("confirm new key");

    let stored = store
        .find_repository(INDEX_URL)
        .expect("find repository")
        .expect("repository exists");
    assert_eq!(stored.signing_key, changed);
    assert_eq!(stored.name, "Renamed Repository");
    let rows = store
        .list_indexed_by_repository(INDEX_URL)
        .expect("index rows");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].package, "dev.example.beta");
}

#[test]
fn confirming_an_unknown_repository_is_refused() {
    let (_temp_dir, path) = temp_db("confirm-unknown");
    let mut store = Store::open(&path).expect("open database");

    let error = store
        .confirm_key_and_store(&repository(INDEX_URL, FINGERPRINT), &[], &[], FINGERPRINT)
        .expect_err("unknown repository is refused");

    assert!(matches!(error, Error::RepositoryNotFound { .. }));
}
