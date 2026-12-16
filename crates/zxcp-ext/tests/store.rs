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

    let token = store
        .mark_job_downloading(id, "/tmp/staging")
        .expect("mark downloading");
    let active = store
        .find_job(id)
        .expect("read active job")
        .expect("job exists");
    assert_eq!(active.state, "downloading");
    assert_eq!(active.staging_path.as_deref(), Some("/tmp/staging"));

    store
        .finish_job_claimed(id, &token, "/tmp/staging", 3, 3)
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
    let token = store
        .mark_job_downloading(id, "/tmp/staging")
        .expect("mark downloading");
    store
        .fail_job_claimed(
            id,
            &token,
            "/tmp/staging",
            2,
            1,
            "page could not be fetched",
        )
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
    let second_token = store
        .mark_job_downloading(second, "/tmp/staging-2")
        .expect("start second job");
    store
        .fail_job_claimed(second, &second_token, "/tmp/staging-2", 2, 1, "page failed")
        .expect("fail second job");
    let finished_token = store
        .mark_job_downloading(finished, "/tmp/staging-3")
        .expect("start finished job");
    store
        .finish_job_claimed(finished, &finished_token, "/tmp/staging-3", 1, 1)
        .expect("finish third job");

    let unfinished = store.find_unfinished_jobs().expect("list unfinished jobs");
    assert_eq!(
        unfinished.iter().map(|job| job.id).collect::<Vec<_>>(),
        [first, second]
    );
    let reused = unfinished
        .iter()
        .find(|job| job.chapter_url == "https://series.test/a/2" && job.source == "Beta Source")
        .expect("job exists");
    assert_eq!(reused.id, second);
    assert_eq!(reused.state, "error");
    assert!(
        !unfinished
            .iter()
            .any(|job| job.chapter_url == "https://series.test/a/3")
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
    let token = store
        .mark_job_downloading(id, "/tmp/staging-resume")
        .expect("first attempt");
    store
        .fail_job_claimed(id, &token, "/tmp/staging-resume", 3, 2, "page failed")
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

    let token = store
        .mark_job_downloading(id, "/tmp/finished-staging")
        .expect("start job");
    store
        .finish_job_claimed(id, &token, "/tmp/finished-staging", 1, 1)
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
            origin_index_url: None,
        })
        .expect("record installation");

    assert_eq!(
        store
            .installed_count_for_index_url(INDEX_URL)
            .expect("count installed"),
        1
    );
    assert_eq!(
        store
            .installed_count_for_index_url("http://127.0.0.1:8080/unknown/index.pb")
            .expect("count installed"),
        0
    );
}

fn installed_with_origin(
    package: &str,
    jar_path: &std::path::Path,
    origin: Option<&str>,
) -> zxcp_ext::store::InstalledExtension {
    zxcp_ext::store::InstalledExtension {
        package: package.to_owned(),
        version_code: 1,
        version_name: "1.6.1".to_owned(),
        jar_path: jar_path.to_string_lossy().into_owned(),
        signer_fingerprint: FINGERPRINT.to_owned(),
        extension_lib: "1.6".to_owned(),
        origin_index_url: origin.map(str::to_owned),
    }
}

#[test]
fn installed_count_uses_recorded_origin_when_package_left_the_index() {
    let (_temp_dir, path) = temp_db("origin-left-index");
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
        .insert_installed(&installed_with_origin(
            "dev.example.alpha",
            &jar,
            Some(INDEX_URL),
        ))
        .expect("record installation from the repository");
    store
        .add_repository_with_extensions(
            &repository(INDEX_URL, FINGERPRINT),
            &[],
            &[extension("dev.example.beta", 1)],
        )
        .expect("replace index without the installed package");

    assert_eq!(
        store
            .installed_count_for_index_url(INDEX_URL)
            .expect("count installed"),
        1
    );
}

#[test]
fn installed_count_for_a_package_in_two_repositories_uses_recorded_origin() {
    let (_temp_dir, path) = temp_db("origin-two-repos");
    let dir = path.parent().expect("test directory");
    let jar = dir.join("alpha.jar");
    fs::write(&jar, b"artifact").expect("write artifact");
    let other_url = "http://127.0.0.1:8080/other/index.pb";
    let mut store = Store::open(&path).expect("open database");
    store
        .add_repository_with_extensions(
            &repository(INDEX_URL, FINGERPRINT),
            &[],
            &[extension("dev.example.alpha", 1)],
        )
        .expect("store first repository");
    store
        .add_repository_with_extensions(
            &repository(other_url, FINGERPRINT),
            &[],
            &[extension("dev.example.alpha", 1)],
        )
        .expect("store second repository publishing the same package");
    store
        .insert_installed(&installed_with_origin(
            "dev.example.alpha",
            &jar,
            Some(INDEX_URL),
        ))
        .expect("record installation from the first repository");

    assert_eq!(
        store
            .installed_count_for_index_url(INDEX_URL)
            .expect("count first repository"),
        1
    );
    assert_eq!(
        store
            .installed_count_for_index_url(other_url)
            .expect("count second repository"),
        0
    );
}

#[test]
fn installed_count_falls_back_to_overlap_for_rows_without_origin() {
    let (_temp_dir, path) = temp_db("origin-legacy-fallback");
    let dir = path.parent().expect("test directory");
    let jar = dir.join("alpha.jar");
    let other_jar = dir.join("gamma.jar");
    fs::write(&jar, b"artifact").expect("write artifact");
    fs::write(&other_jar, b"artifact").expect("write artifact");
    let other_url = "http://127.0.0.1:8080/other/index.pb";
    let mut store = Store::open(&path).expect("open database");
    store
        .add_repository_with_extensions(
            &repository(INDEX_URL, FINGERPRINT),
            &[],
            &[extension("dev.example.alpha", 1)],
        )
        .expect("store first repository");
    store
        .add_repository_with_extensions(
            &repository(other_url, FINGERPRINT),
            &[],
            &[extension("dev.example.alpha", 1)],
        )
        .expect("store second repository publishing the same package");
    store
        .insert_installed(&installed_with_origin("dev.example.alpha", &jar, None))
        .expect("record legacy installation without origin");
    store
        .insert_installed(&installed_with_origin(
            "dev.example.gamma",
            &other_jar,
            None,
        ))
        .expect("record legacy installation outside every index");

    assert_eq!(
        store
            .installed_count_for_index_url(INDEX_URL)
            .expect("count first repository"),
        1
    );
    assert_eq!(
        store
            .installed_count_for_index_url(other_url)
            .expect("count second repository"),
        1
    );
}

#[test]
fn installed_count_keeps_origin_when_repository_is_readded_at_same_url() {
    let (_temp_dir, path) = temp_db("origin-readded");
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
        .insert_installed(&installed_with_origin(
            "dev.example.alpha",
            &jar,
            Some(INDEX_URL),
        ))
        .expect("record installation from the repository");
    store
        .remove_repository("Comic Repository")
        .expect("remove repository");
    let mut replacement = repository(INDEX_URL, FINGERPRINT);
    replacement.name = "Replacement Repository".to_owned();
    store
        .add_repository_with_extensions(&replacement, &[], &[extension("dev.example.beta", 1)])
        .expect("re-add a different registration at the same URL");

    assert_eq!(
        store
            .installed_count_for_index_url(INDEX_URL)
            .expect("count installed"),
        1
    );
}

#[test]
fn migration_13_keeps_legacy_rows_with_null_origin() {
    let (_temp_dir, path) = temp_db("origin-migration");
    let dir = path.parent().expect("test directory");
    let jar = dir.join("alpha.jar");
    fs::write(&jar, b"artifact").expect("write artifact");
    let jar_text = jar.to_string_lossy().into_owned();
    {
        let connection = rusqlite::Connection::open(&path).expect("create version 12 database");
        connection
            .execute_batch(&format!(
                "CREATE TABLE repos (
                     id INTEGER PRIMARY KEY AUTOINCREMENT,
                     name TEXT NOT NULL,
                     index_url TEXT NOT NULL UNIQUE,
                     badge TEXT NOT NULL DEFAULT '',
                     website TEXT NOT NULL DEFAULT '',
                     signing_key TEXT NOT NULL
                 );
                 CREATE TABLE sources (
                     id INTEGER PRIMARY KEY AUTOINCREMENT,
                     repo_id INTEGER NOT NULL REFERENCES repos(id) ON DELETE CASCADE,
                     package TEXT NOT NULL,
                     source_id INTEGER NOT NULL,
                     name TEXT NOT NULL,
                     language TEXT NOT NULL,
                     base_url TEXT NOT NULL,
                     UNIQUE(repo_id, package, source_id)
                 );
                 CREATE TABLE index_extensions (
                     id INTEGER PRIMARY KEY AUTOINCREMENT,
                     repo_id INTEGER NOT NULL REFERENCES repos(id) ON DELETE CASCADE,
                     package TEXT NOT NULL,
                     name TEXT NOT NULL,
                     version_code INTEGER NOT NULL,
                     version_name TEXT NOT NULL,
                     extension_lib TEXT NOT NULL,
                     jar_url TEXT,
                     UNIQUE(repo_id, package)
                 );
                 CREATE TABLE installed_extensions (
                     package TEXT PRIMARY KEY,
                     version_code INTEGER,
                     version_name TEXT,
                     jar_path TEXT,
                     signer_fingerprint TEXT,
                     extension_lib TEXT
                 );
                 CREATE TABLE queue (
                     id INTEGER PRIMARY KEY AUTOINCREMENT,
                     chapter_url TEXT NOT NULL,
                     manga_url TEXT NOT NULL,
                     source TEXT NOT NULL,
                     state TEXT NOT NULL,
                     attempts INTEGER NOT NULL DEFAULT 0,
                     source_id TEXT,
                     jar_path TEXT,
                     claim_token TEXT,
                     claimed_at INTEGER,
                     finished_at INTEGER
                 );
                 CREATE TABLE downloads (
                     job_id INTEGER PRIMARY KEY REFERENCES queue(id) ON DELETE CASCADE,
                     staging_path TEXT,
                     total_pages INTEGER,
                     downloaded_pages INTEGER,
                     error TEXT
                 );
                 CREATE UNIQUE INDEX queue_unfinished_identity
                     ON queue (chapter_url, source_id, jar_path)
                     WHERE state IN ('queued', 'downloading', 'error')
                       AND source_id IS NOT NULL AND jar_path IS NOT NULL;
                 CREATE INDEX index_extensions_package ON index_extensions(package);
                 CREATE INDEX queue_state_chapter
                     ON queue (state, chapter_url, source_id, jar_path);
                 PRAGMA user_version = 12;
                 INSERT INTO repos (name, index_url, badge, website, signing_key)
                     VALUES ('Comic Repository', '{INDEX_URL}', 'verified', '', '{FINGERPRINT}');
                 INSERT INTO index_extensions (repo_id, package, name, version_code, version_name, extension_lib, jar_url)
                     VALUES (1, 'dev.example.alpha', 'Extension', 1, '1.6.1', '1.6', NULL);"
            ))
            .expect("create version 12 schema and rows");
        // Bind the JAR path as a parameter: interpolating it into the SQL
        // text breaks when the temporary path holds an apostrophe.
        connection
            .execute(
                "INSERT INTO installed_extensions
                     (package, version_code, version_name, jar_path, signer_fingerprint, extension_lib)
                     VALUES (?, ?, ?, ?, ?, ?)",
                rusqlite::params!["dev.example.alpha", 1, "1.6.1", jar_text, FINGERPRINT, "1.6"],
            )
            .expect("insert legacy installed row");
    }

    let store = Store::open(&path).expect("migrate version 12 database");

    let row = store
        .find_installed("dev.example.alpha")
        .expect("find legacy row")
        .expect("legacy row survives migration 13");
    assert_eq!(row.origin_index_url, None);
    assert_eq!(row.signer_fingerprint, FINGERPRINT);
    assert_eq!(row.version_code, 1);
    assert_eq!(
        store
            .installed_count_for_index_url(INDEX_URL)
            .expect("count installed"),
        1,
        "legacy row counts by overlap fallback after migration"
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
            origin_index_url: None,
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
fn removing_an_unchanged_inspected_repository_deletes_it() {
    let (_temp_dir, path) = temp_db("remove-unchanged");
    let mut store = Store::open(&path).expect("open database");
    store
        .add_repository(&repository(INDEX_URL, FINGERPRINT), &[])
        .expect("store repository");
    let inspected = store
        .find_repository(INDEX_URL)
        .expect("find repository")
        .expect("repository exists");

    let kept = store
        .remove_repository_if_unchanged(&inspected)
        .expect("remove unchanged repository");

    assert_eq!(kept, 0);
    assert_eq!(
        store.list_repositories().expect("list"),
        [] as [zxcp_ext::Repository; 0]
    );
    let error = store
        .remove_repository_if_unchanged(&inspected)
        .expect_err("removed repository is not found again");
    assert!(matches!(error, Error::RepositoryNotFound { .. }));
}

#[test]
fn removal_recounts_installed_extensions_inside_the_delete_transaction() {
    let (_temp_dir, path) = temp_db("remove-recount");
    let dir = path.parent().expect("test directory");
    let jar = dir.join("alpha.jar");
    let beta_jar = dir.join("beta.jar");
    fs::write(&jar, b"artifact").expect("write artifact");
    fs::write(&beta_jar, b"artifact").expect("write second artifact");
    let mut store = Store::open(&path).expect("open database");
    store
        .add_repository_with_extensions(
            &repository(INDEX_URL, FINGERPRINT),
            &[],
            &[
                extension("dev.example.alpha", 1),
                extension("dev.example.beta", 1),
            ],
        )
        .expect("store repository");
    // A legacy row without a recorded origin, counted by index overlap.
    store
        .insert_installed(&installed_with_origin("dev.example.alpha", &jar, None))
        .expect("record installation before inspection");
    let inspected = store
        .find_repository(INDEX_URL)
        .expect("find repository")
        .expect("repository exists");
    assert_eq!(
        store
            .installed_count_for_index_url(INDEX_URL)
            .expect("count at inspection"),
        1
    );
    // An install from this repository commits after inspection.
    store
        .insert_installed(&installed_with_origin(
            "dev.example.beta",
            &beta_jar,
            Some(INDEX_URL),
        ))
        .expect("record installation after inspection");

    let kept = store
        .remove_repository_if_unchanged(&inspected)
        .expect("remove unchanged repository");

    assert_eq!(kept, 2);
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
    assert!(
        store
            .find_installed("dev.example.beta")
            .expect("find installed")
            .is_some()
    );
}

#[test]
fn removal_reports_an_install_that_committed_after_a_zero_inspection() {
    let (_temp_dir, path) = temp_db("remove-recount-zero");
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
    let inspected = store
        .find_repository(INDEX_URL)
        .expect("find repository")
        .expect("repository exists");
    assert_eq!(
        store
            .installed_count_for_index_url(INDEX_URL)
            .expect("count at inspection"),
        0
    );
    store
        .insert_installed(&installed_with_origin(
            "dev.example.alpha",
            &jar,
            Some(INDEX_URL),
        ))
        .expect("record installation after inspection");

    let kept = store
        .remove_repository_if_unchanged(&inspected)
        .expect("remove unchanged repository");

    assert_eq!(kept, 1);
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

#[test]
fn removing_a_changed_inspected_repository_keeps_the_new_registration() {
    let (_temp_dir, path) = temp_db("remove-changed");
    let mut store = Store::open(&path).expect("open database");
    store
        .add_repository(&repository(INDEX_URL, FINGERPRINT), &[])
        .expect("store repository");
    let inspected = repository(INDEX_URL, FINGERPRINT);
    // Same URL and fingerprint, but the stored badge changed after inspection.
    let mut changed = repository(INDEX_URL, FINGERPRINT);
    changed.badge = "unverified".to_owned();
    store
        .add_repository(&changed, &[])
        .expect("replace registration");

    let error = store
        .remove_repository_if_unchanged(&inspected)
        .expect_err("changed registration is refused");

    assert!(
        matches!(error, Error::RepositoryChanged { .. }),
        "{error:?}"
    );
    assert_eq!(
        store
            .find_repository(INDEX_URL)
            .expect("find repository")
            .expect("replacement survives")
            .badge,
        "unverified"
    );
}

#[test]
fn removal_within_an_approved_count_refuses_a_registration_changed_since_inspection() {
    let (_temp_dir, path) = temp_db("remove-approved-changed");
    let dir = path.parent().expect("test directory");
    let jar = dir.join("alpha.jar");
    fs::write(&jar, b"artifact").expect("write artifact");
    let mut store = Store::open(&path).expect("open database");
    store
        .add_repository(&repository(INDEX_URL, FINGERPRINT), &[])
        .expect("store repository");
    store
        .insert_installed(&installed_with_origin(
            "dev.example.alpha",
            &jar,
            Some(INDEX_URL),
        ))
        .expect("record installation before inspection");
    let inspected = store
        .find_repository(INDEX_URL)
        .expect("find repository")
        .expect("repository exists");
    let mut changed = repository(INDEX_URL, FINGERPRINT);
    changed.badge = "unverified".to_owned();
    store
        .add_repository(&changed, &[])
        .expect("replace registration");
    let beta_jar = dir.join("beta.jar");
    fs::write(&beta_jar, b"artifact").expect("write second artifact");
    store
        .insert_installed(&installed_with_origin(
            "dev.example.beta",
            &beta_jar,
            Some(INDEX_URL),
        ))
        .expect("record installation after inspection");

    let error = store
        .remove_repository_if_unchanged_within_approved_count(&inspected, Some(1))
        .expect_err("changed registration is refused before renewed approval");

    assert!(
        matches!(error, Error::RepositoryChanged { .. }),
        "{error:?}"
    );
    assert_eq!(
        store
            .find_repository(INDEX_URL)
            .expect("find repository")
            .expect("replacement survives")
            .badge,
        "unverified"
    );
}

#[test]
fn removal_within_an_approved_count_returns_the_count_when_only_the_count_grew() {
    let (_temp_dir, path) = temp_db("remove-approved-grown");
    let dir = path.parent().expect("test directory");
    let jar = dir.join("alpha.jar");
    fs::write(&jar, b"artifact").expect("write artifact");
    let mut store = Store::open(&path).expect("open database");
    store
        .add_repository(&repository(INDEX_URL, FINGERPRINT), &[])
        .expect("store repository");
    store
        .insert_installed(&installed_with_origin(
            "dev.example.alpha",
            &jar,
            Some(INDEX_URL),
        ))
        .expect("record installation before inspection");
    let inspected = store
        .find_repository(INDEX_URL)
        .expect("find repository")
        .expect("repository exists");
    let beta_jar = dir.join("beta.jar");
    fs::write(&beta_jar, b"artifact").expect("write second artifact");
    store
        .insert_installed(&installed_with_origin(
            "dev.example.beta",
            &beta_jar,
            Some(INDEX_URL),
        ))
        .expect("record installation after inspection");

    let kept = store
        .remove_repository_if_unchanged_within_approved_count(&inspected, Some(1))
        .expect("growth past the approved count asks for renewed approval");

    assert_eq!(kept, 2);
    assert_eq!(store.list_repositories().expect("list").len(), 1);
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
        .confirm_key_and_store_capturing_replaced(
            &replacement,
            &[],
            &[extension("dev.example.beta", 2)],
            changed,
            FINGERPRINT,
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
fn duplicate_unfinished_jobs_for_one_chapter_are_reused() {
    let (_dir, path) = temp_db("duplicate-job");
    let store = Store::open(&path).expect("open database");

    let first = store
        .insert_job_with_source(
            "https://series.test/a/30",
            "https://series.test/a",
            "Alpha Source",
            Some("101"),
            Some("/tmp/extension-1.jar"),
        )
        .expect("queue first job");
    let second = store
        .insert_job_with_source(
            "https://series.test/a/30",
            "https://series.test/a",
            "Alpha Source",
            Some("101"),
            Some("/tmp/extension-1.jar"),
        )
        .expect("queue same job again");

    assert_eq!(second, first);
    assert_eq!(store.find_unfinished_jobs().expect("list jobs").len(), 1);
}

#[test]
fn legacy_jobs_match_by_source_name_instead_of_by_null_fields() {
    let (_dir, path) = temp_db("legacy-job-name");
    let store = Store::open(&path).expect("open database");

    let alpha = store
        .insert_job(
            "https://series.test/a/40",
            "https://series.test/a",
            "Alpha Source",
        )
        .expect("queue legacy alpha job");
    let beta = store
        .insert_job(
            "https://series.test/a/40",
            "https://series.test/a",
            "Beta Source",
        )
        .expect("queue legacy beta job");

    assert_ne!(beta, alpha);
    assert_eq!(
        store
            .insert_job(
                "https://series.test/a/40",
                "https://series.test/a",
                "Alpha Source",
            )
            .expect("queue legacy alpha job again"),
        alpha
    );
    assert_eq!(
        store
            .insert_job(
                "https://series.test/a/40",
                "https://series.test/a",
                "Beta Source",
            )
            .expect("queue legacy beta job again"),
        beta
    );
    assert_eq!(
        store
            .insert_job_with_source(
                "https://series.test/a/40",
                "https://series.test/a",
                "Alpha Source",
                Some("101"),
                Some("/tmp/extension-1.jar"),
            )
            .expect("queue with stable identity over a legacy job"),
        alpha
    );
    assert_eq!(store.find_unfinished_jobs().expect("list jobs").len(), 2);
}

#[test]
fn a_stable_identity_match_wins_over_a_legacy_name_match() {
    let (_dir, path) = temp_db("stable-job-precedence");
    let store = Store::open(&path).expect("open database");

    let legacy = store
        .insert_job(
            "https://series.test/a/41",
            "https://series.test/a",
            "Shared Name",
        )
        .expect("queue legacy job");
    let stable = store
        .insert_job_with_source(
            "https://series.test/a/41",
            "https://series.test/a",
            "Other Name",
            Some("101"),
            Some("/tmp/extension-1.jar"),
        )
        .expect("queue stable job");

    assert_ne!(stable, legacy);
    assert_eq!(
        store
            .insert_job_with_source(
                "https://series.test/a/41",
                "https://series.test/a",
                "Shared Name",
                Some("101"),
                Some("/tmp/extension-1.jar"),
            )
            .expect("queue job matching both identities"),
        stable
    );
    assert_eq!(store.find_unfinished_jobs().expect("list jobs").len(), 2);
}

#[test]
fn reusing_a_legacy_job_preserves_the_explicit_source_identity() {
    let (_dir, path) = temp_db("legacy-explicit-identity");
    let store = Store::open(&path).expect("open database");

    let legacy = store
        .insert_job(
            "https://series.test/a/50",
            "https://series.test/a",
            "Shared Name",
        )
        .expect("queue legacy job");
    let reused = store
        .insert_job_with_source(
            "https://series.test/a/50",
            "https://series.test/a",
            "Shared Name",
            Some("102"),
            Some("/tmp/extension-2.jar"),
        )
        .expect("queue with the selected source identity");

    assert_eq!(reused, legacy);
    let found = store
        .find_unfinished_job_for("https://series.test/a/50", "102", "/tmp/extension-2.jar")
        .expect("look up by the selected identity")
        .expect("the reused job keeps the selected identity");
    assert_eq!(found.id, legacy);
    assert_eq!(found.source_id.as_deref(), Some("102"));
    assert_eq!(found.jar_path.as_deref(), Some("/tmp/extension-2.jar"));
    assert_eq!(store.find_unfinished_jobs().expect("list jobs").len(), 1);

    // The other same-named source stays a separate job.
    let other = store
        .insert_job_with_source(
            "https://series.test/a/50",
            "https://series.test/a",
            "Shared Name",
            Some("101"),
            Some("/tmp/extension-1.jar"),
        )
        .expect("queue the other same-named source");
    assert_ne!(other, legacy);
    assert_eq!(store.find_unfinished_jobs().expect("list jobs").len(), 2);
}

#[test]
fn a_claimed_legacy_job_is_not_relabeled_by_an_explicit_identity() {
    let (_dir, path) = temp_db("claimed-legacy-label");
    let store = Store::open(&path).expect("open database");

    let legacy = store
        .insert_job(
            "https://series.test/a/60",
            "https://series.test/a",
            "Shared Name",
        )
        .expect("queue legacy job");
    let token = store
        .mark_job_downloading(legacy, "/tmp/staging-a")
        .expect("claim legacy job for source A");

    let other = store
        .insert_job_with_source(
            "https://series.test/a/60",
            "https://series.test/a",
            "Shared Name",
            Some("102"),
            Some("/tmp/extension-2.jar"),
        )
        .expect("queue explicit identity over a claimed legacy job");

    assert_ne!(
        other, legacy,
        "explicit identity for source B reused source A's claimed legacy job"
    );
    assert_eq!(store.find_unfinished_jobs().expect("list jobs").len(), 2);
    let claimed = store
        .find_job(legacy)
        .expect("read claimed job")
        .expect("claimed job exists");
    assert_eq!(claimed.state, "downloading");
    assert!(
        claimed.source_id.is_none() && claimed.jar_path.is_none(),
        "claimed legacy job was relabeled: {claimed:?}"
    );

    store
        .finish_job_claimed(legacy, &token, "/tmp/staging-a", 1, 1)
        .expect("source A worker still finishes its claimed job");

    assert_eq!(
        store
            .find_unfinished_job_for("https://series.test/a/60", "102", "/tmp/extension-2.jar")
            .expect("look up source B job")
            .expect("source B job exists")
            .id,
        other,
        "source B job was displaced by source A's finish"
    );
    assert!(
        store
            .find_latest_job_staging(
                "https://series.test/a/60",
                Some("102"),
                Some("/tmp/extension-2.jar")
            )
            .expect("look up source B staging")
            .is_none(),
        "source A's result was recorded under source B's identity"
    );
}

#[test]
fn a_second_claim_on_a_downloading_job_is_refused() {
    let (_dir, path) = temp_db("second-claim");
    let store = Store::open(&path).expect("open database");
    let id = store
        .insert_job(
            "https://series.test/a/31",
            "https://series.test/a",
            "Alpha Source",
        )
        .expect("insert job");
    store
        .mark_job_downloading(id, "/tmp/staging-claim")
        .expect("first claim");

    let error = store
        .mark_job_downloading(id, "/tmp/staging-other")
        .expect_err("second claim is refused");

    assert!(matches!(error, Error::JobAlreadyClaimed { id: claimed } if claimed == id));
    let job = store.find_job(id).expect("read job").expect("job exists");
    assert_eq!(job.attempts, 1);
    assert_eq!(job.staging_path.as_deref(), Some("/tmp/staging-claim"));
}

#[test]
fn a_result_with_the_wrong_token_leaves_the_claim_intact() {
    let (_dir, path) = temp_db("wrong-token");
    let store = Store::open(&path).expect("open database");
    let id = store
        .insert_job(
            "https://series.test/a/34",
            "https://series.test/a",
            "Alpha Source",
        )
        .expect("insert job");
    let token = store
        .mark_job_downloading(id, "/tmp/staging-owner")
        .expect("claim job");

    let error = store
        .finish_job_claimed(id, "not-the-owner-token", "/tmp/staging-other", 1, 1)
        .expect_err("foreign finish is refused");

    assert!(matches!(error, Error::JobClaimLost { id: lost } if lost == id));
    let job = store.find_job(id).expect("read job").expect("job exists");
    assert_eq!(job.state, "downloading");
    assert_eq!(job.staging_path.as_deref(), Some("/tmp/staging-owner"));
    store
        .finish_job_claimed(id, &token, "/tmp/staging-owner", 1, 1)
        .expect("owner finish still records");
}

#[test]
fn a_finished_job_cannot_be_claimed_again() {
    let (_dir, path) = temp_db("finished-reclaim");
    let store = Store::open(&path).expect("open database");
    let id = store
        .insert_job(
            "https://series.test/a/35",
            "https://series.test/a",
            "Alpha Source",
        )
        .expect("insert job");
    let token = store
        .mark_job_downloading(id, "/tmp/staging-done")
        .expect("claim job");
    store
        .finish_job_claimed(id, &token, "/tmp/staging-done", 1, 1)
        .expect("finish job");

    let error = store
        .mark_job_downloading(id, "/tmp/staging-again")
        .expect_err("finished job claim is refused");

    assert!(matches!(error, Error::JobAlreadyFinished { id: done } if done == id));
    assert_eq!(
        store
            .find_job(id)
            .expect("read job")
            .expect("job exists")
            .state,
        "downloaded"
    );
}

#[test]
fn a_claim_refresh_extends_the_lease_for_the_owner_only() {
    let (_dir, path) = temp_db("claim-refresh");
    let store = Store::open(&path).expect("open database");
    let id = store
        .insert_job(
            "https://series.test/a/36",
            "https://series.test/a",
            "Alpha Source",
        )
        .expect("insert job");
    let token = store
        .mark_job_downloading(id, "/tmp/staging-refresh")
        .expect("claim job");
    let connection = rusqlite::Connection::open(&path).expect("open raw connection");
    connection
        .execute(
            "UPDATE queue SET claimed_at = claimed_at - 100000 WHERE id = ?1",
            [id],
        )
        .expect("expire the claim first");

    store
        .refresh_job_claim(id, &token)
        .expect("owner refresh records");

    let error = store
        .refresh_job_claim(id, "not-the-owner-token")
        .expect_err("foreign refresh is refused");
    assert!(matches!(error, Error::JobClaimLost { id: lost } if lost == id));
    let refused = store
        .mark_job_downloading(id, "/tmp/staging-thief")
        .expect_err("refreshed claim stays exclusive");
    assert!(matches!(refused, Error::JobAlreadyClaimed { .. }));
}

#[test]
fn a_stale_claim_can_be_taken_over() {
    let (_dir, path) = temp_db("stale-claim");
    let store = Store::open(&path).expect("open database");
    let id = store
        .insert_job(
            "https://series.test/a/32",
            "https://series.test/a",
            "Alpha Source",
        )
        .expect("insert job");
    store
        .mark_job_downloading(id, "/tmp/staging-stale")
        .expect("first claim");
    let connection = rusqlite::Connection::open(&path).expect("open raw connection");
    connection
        .execute(
            "UPDATE queue SET claimed_at = claimed_at - 100000 WHERE id = ?1",
            [id],
        )
        .expect("backdate the claim");

    store
        .mark_job_downloading(id, "/tmp/staging-takeover")
        .expect("take over stale claim");

    let job = store.find_job(id).expect("read job").expect("job exists");
    assert_eq!(job.attempts, 2);
    assert_eq!(job.staging_path.as_deref(), Some("/tmp/staging-takeover"));
}

#[test]
fn a_forced_failure_mid_transition_leaves_the_job_unchanged() {
    let (_dir, path) = temp_db("forced-failure");
    let store = Store::open(&path).expect("open database");
    let id = store
        .insert_job(
            "https://series.test/a/33",
            "https://series.test/a",
            "Alpha Source",
        )
        .expect("insert job");
    let connection = rusqlite::Connection::open(&path).expect("open raw connection");
    connection
        .execute_batch(
            "CREATE TRIGGER fail_downloads_insert BEFORE INSERT ON downloads
             BEGIN SELECT RAISE(ABORT, 'forced failure'); END;",
        )
        .expect("install failing trigger");

    let result = store.mark_job_downloading(id, "/tmp/staging-forced");

    assert!(result.is_err(), "transition unexpectedly succeeded");
    let job = store.find_job(id).expect("read job").expect("job exists");
    assert_eq!(job.state, "queued");
    assert_eq!(job.attempts, 0);
    assert!(job.staging_path.is_none());
}

#[test]
fn a_concurrent_add_is_never_deleted_by_a_repository_remove() {
    let (_dir, path) = temp_db("remove-race");
    {
        let mut store = Store::open(&path).expect("open database");
        store
            .add_repository(&repository(INDEX_URL, FINGERPRINT), &[])
            .expect("store first repository");
    }
    let mirror_url = "https://mirror.example.test/index.pb";
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
    let remove_path = path.clone();
    let remove_barrier = std::sync::Arc::clone(&barrier);
    let remover = std::thread::spawn(move || {
        let store = Store::open(&remove_path).expect("open database for remove");
        remove_barrier.wait();
        store.remove_repository("Comic Repository")
    });
    let add_path = path.clone();
    let adder = std::thread::spawn(move || {
        let mut store = Store::open(&add_path).expect("open database for add");
        barrier.wait();
        store.add_repository(&repository(mirror_url, FINGERPRINT), &[])
    });
    let removed = remover.join().expect("remove thread");
    adder
        .join()
        .expect("add thread")
        .expect("add mirror repository");

    let store = Store::open(&path).expect("reopen database");
    assert!(
        store
            .find_repository(mirror_url)
            .expect("find mirror")
            .is_some(),
        "concurrent add was deleted by the remove"
    );
    // Exactly one of the two serialised orders is visible: the remove either
    // deleted only the original row it checked, or it refused after the add
    // landed and both rows remain.
    let original = store.find_repository(INDEX_URL).expect("find original");
    match removed {
        Ok(()) => assert!(
            original.is_none(),
            "remove reported success but kept the original"
        ),
        Err(Error::AmbiguousRepositoryName { .. }) => {
            assert!(original.is_some(), "ambiguous remove deleted the original")
        }
        Err(error) => panic!("unexpected remove outcome: {error:?}"),
    }
}

#[test]
fn a_removed_repository_is_not_recreated_by_a_late_refresh() {
    let (_dir, path) = temp_db("replace-removed");
    let mut store = Store::open(&path).expect("open database");
    store
        .add_repository(&repository(INDEX_URL, FINGERPRINT), &[])
        .expect("store repository");
    store
        .remove_repository("Comic Repository")
        .expect("remove repository");

    let error = store
        .replace_repository_if_current_capturing_replaced(
            &repository(INDEX_URL, FINGERPRINT),
            &[],
            &[],
            FINGERPRINT,
        )
        .expect_err("removed repository is not recreated");

    assert!(matches!(error, Error::RepositoryNotFound { .. }));
    assert!(store.find_repository(INDEX_URL).expect("find").is_none());
}

#[test]
fn capturing_replace_returns_the_rows_it_replaced_after_a_concurrent_write() {
    let (_dir, path) = temp_db("capture-replaced");
    let mut store = Store::open(&path).expect("open database");
    store
        .add_repository_with_extensions(
            &repository(INDEX_URL, FINGERPRINT),
            &[],
            &[
                extension("dev.example.alpha", 1),
                extension("dev.example.beta", 1),
            ],
        )
        .expect("seed repository");
    // A concurrent writer lands new rows before the refresh applies: alpha
    // is already at v2 and delta exists only in this landed state.
    let delta_source = SourceRecord {
        package: "dev.example.delta".to_owned(),
        source_id: 42,
        name: "Delta EN".to_owned(),
        language: "en".to_owned(),
        base_url: "https://delta.example.test".to_owned(),
    };
    {
        let mut landed = Store::open(&path).expect("open landed database");
        landed
            .add_repository_with_extensions(
                &repository(INDEX_URL, FINGERPRINT),
                std::slice::from_ref(&delta_source),
                &[
                    extension("dev.example.alpha", 2),
                    extension("dev.example.beta", 1),
                    extension("dev.example.delta", 1),
                ],
            )
            .expect("concurrent writer replaces rows");
    }

    let replaced = store
        .replace_repository_if_current_capturing_replaced(
            &repository(INDEX_URL, FINGERPRINT),
            &[],
            &[extension("dev.example.alpha", 2)],
            FINGERPRINT,
        )
        .expect("capturing replace applies");

    assert_eq!(
        replaced.extensions,
        vec![
            extension("dev.example.alpha", 2),
            extension("dev.example.beta", 1),
            extension("dev.example.delta", 1),
        ]
    );
    assert_eq!(replaced.sources, vec![delta_source]);
    assert_eq!(
        store
            .list_indexed_by_repository(INDEX_URL)
            .expect("final index rows"),
        vec![extension("dev.example.alpha", 2)]
    );
}

#[test]
fn capturing_confirm_returns_the_rows_it_replaced() {
    let (_dir, path) = temp_db("capture-confirm-replaced");
    let changed = "1111111111111111111111111111111111111111111111111111111111111111";
    let mut store = Store::open(&path).expect("open database");
    store
        .add_repository_with_extensions(
            &repository(INDEX_URL, FINGERPRINT),
            &sources(),
            &[extension("dev.example.alpha", 1)],
        )
        .expect("seed repository");

    let replaced = store
        .confirm_key_and_store_capturing_replaced(
            &repository(INDEX_URL, changed),
            &[],
            &[extension("dev.example.alpha", 2)],
            changed,
            FINGERPRINT,
        )
        .expect("capturing confirm applies");

    assert_eq!(replaced.extensions, vec![extension("dev.example.alpha", 1)]);
    assert_eq!(replaced.sources, sources());
    let stored = store
        .find_repository(INDEX_URL)
        .expect("find")
        .expect("repository exists");
    assert_eq!(stored.signing_key, changed);
    assert_eq!(
        store
            .list_indexed_by_repository(INDEX_URL)
            .expect("final index rows"),
        vec![extension("dev.example.alpha", 2)]
    );
}

#[test]
fn a_key_confirmation_with_a_stale_expected_pin_is_refused() {
    let (_dir, path) = temp_db("confirm-stale-pin");
    let changed = "1111111111111111111111111111111111111111111111111111111111111111";
    let mut store = Store::open(&path).expect("open database");
    store
        .add_repository_with_extensions(
            &repository(INDEX_URL, FINGERPRINT),
            &[],
            &[extension("dev.example.alpha", 1)],
        )
        .expect("store repository");
    store
        .confirm_signing_key_if_expected(INDEX_URL, FINGERPRINT, changed)
        .expect("pin changed concurrently");

    let mut replacement = repository(INDEX_URL, changed);
    replacement.name = "Renamed Repository".to_owned();
    let error = store
        .confirm_key_and_store_capturing_replaced(
            &replacement,
            &[],
            &[extension("dev.example.beta", 2)],
            changed,
            FINGERPRINT,
        )
        .expect_err("stale expected pin is refused");

    assert!(matches!(error, Error::FingerprintChanged { .. }));
    let stored = store
        .find_repository(INDEX_URL)
        .expect("find")
        .expect("repository exists");
    assert_eq!(stored.name, "Comic Repository");
    assert_eq!(
        store
            .list_indexed_by_repository(INDEX_URL)
            .expect("index rows")[0]
            .package,
        "dev.example.alpha"
    );
}

fn installed_alpha(jar_path: &std::path::Path) -> zxcp_ext::store::InstalledExtension {
    zxcp_ext::store::InstalledExtension {
        package: "dev.example.alpha".to_owned(),
        version_code: 1,
        version_name: "1.6.1".to_owned(),
        jar_path: jar_path.to_string_lossy().into_owned(),
        signer_fingerprint: FINGERPRINT.to_owned(),
        extension_lib: "1.6".to_owned(),
        origin_index_url: None,
    }
}

#[test]
fn a_moved_data_directory_keeps_its_installed_rows() {
    let (dir, _db) = temp_db("moved");
    let base = dir.path().to_path_buf();
    let data_a = base.join("a");
    let data_b = base.join("b");
    let jar_a = data_a.join("extensions/alpha.jar");
    fs::create_dir_all(jar_a.parent().expect("extensions directory"))
        .expect("create extensions directory");
    fs::write(&jar_a, b"artifact").expect("write artifact");
    let database_a = data_a.join("state.sqlite3");
    {
        let mut store = Store::open(&database_a).expect("open database");
        store
            .add_repository_with_extensions(&repository(INDEX_URL, FINGERPRINT), &[], &[])
            .expect("store repository");
        store
            .insert_installed(&installed_alpha(&jar_a))
            .expect("record installation");
    }
    fs::rename(&data_a, &data_b).expect("move data directory");

    let store = Store::open(data_b.join("state.sqlite3")).expect("reopen moved database");

    let row = store
        .find_installed("dev.example.alpha")
        .expect("find row")
        .expect("row survives the move");
    assert!(
        std::path::Path::new(&row.jar_path).exists(),
        "relocated jar path does not exist: {}",
        row.jar_path
    );
}

#[test]
fn a_moved_data_directory_rewrites_queued_job_paths() {
    let (dir, _db) = temp_db("moved-queue");
    // Relocation stores canonical paths, so expectations must
    // canonicalize the temp root when it sits behind a symlink.
    let base = fs::canonicalize(dir.path()).unwrap_or_else(|_| dir.path().to_path_buf());
    let data_a = base.join("a");
    let data_b = base.join("b");
    let jar_a = data_a.join("extensions/alpha.jar");
    fs::create_dir_all(jar_a.parent().expect("extensions directory"))
        .expect("create extensions directory");
    fs::write(&jar_a, b"artifact").expect("write artifact");
    let database_a = data_a.join("state.sqlite3");
    let job_id = {
        let mut store = Store::open(&database_a).expect("open database");
        store
            .add_repository_with_extensions(&repository(INDEX_URL, FINGERPRINT), &[], &[])
            .expect("store repository");
        store
            .insert_installed(&installed_alpha(&jar_a))
            .expect("record installation");
        store
            .insert_job_with_source(
                "https://series.test/a/40",
                "https://series.test/a",
                "Alpha Source",
                Some("101"),
                Some(&jar_a.to_string_lossy()),
            )
            .expect("queue job")
    };
    fs::rename(&data_a, &data_b).expect("move data directory");

    let store = Store::open(data_b.join("state.sqlite3")).expect("reopen moved database");

    let job = store
        .find_job(job_id)
        .expect("read job")
        .expect("job exists");
    assert_eq!(
        job.jar_path.as_deref(),
        Some(
            data_b
                .join("extensions/alpha.jar")
                .to_string_lossy()
                .as_ref()
        ),
        "queued job still points at the pre-move path"
    );
}

#[test]
fn a_directory_as_the_store_file_is_refused_by_name() {
    let (dir, _db) = temp_db("directory-store");
    let target = dir.path().join("state.sqlite3");
    fs::create_dir_all(&target).expect("create directory where the file belongs");
    let error = match Store::open(&target) {
        Ok(_) => panic!("a directory opened as a store"),
        Err(error) => error,
    };

    assert!(
        error.to_string().contains("state.sqlite3"),
        "error does not name the path: {error}"
    );
}

#[test]
fn legacy_duplicate_unfinished_jobs_are_deduped_by_migration() {
    let (dir, path) = temp_db("legacy-dupes");
    let _ = dir;
    {
        let connection = rusqlite::Connection::open(&path).expect("create legacy database");
        connection
            .execute_batch(
                "CREATE TABLE repos (
                     id INTEGER PRIMARY KEY AUTOINCREMENT,
                     name TEXT NOT NULL,
                     index_url TEXT NOT NULL UNIQUE,
                     badge TEXT NOT NULL DEFAULT '',
                     website TEXT NOT NULL DEFAULT '',
                     signing_key TEXT NOT NULL
                 );
                 CREATE TABLE sources (
                     id INTEGER PRIMARY KEY AUTOINCREMENT,
                     repo_id INTEGER NOT NULL REFERENCES repos(id) ON DELETE CASCADE,
                     package TEXT NOT NULL,
                     source_id INTEGER NOT NULL,
                     name TEXT NOT NULL,
                     language TEXT NOT NULL,
                     base_url TEXT NOT NULL,
                     UNIQUE(repo_id, package, source_id)
                 );
                 CREATE TABLE index_extensions (
                     id INTEGER PRIMARY KEY AUTOINCREMENT,
                     repo_id INTEGER NOT NULL REFERENCES repos(id) ON DELETE CASCADE,
                     package TEXT NOT NULL,
                     name TEXT NOT NULL,
                     version_code INTEGER NOT NULL,
                     version_name TEXT NOT NULL,
                     extension_lib TEXT NOT NULL,
                     jar_url TEXT,
                     UNIQUE(repo_id, package)
                 );
                 CREATE TABLE installed_extensions (
                     package TEXT PRIMARY KEY,
                     version_code INTEGER,
                     version_name TEXT,
                     jar_path TEXT,
                     signer_fingerprint TEXT,
                     extension_lib TEXT
                 );
                 CREATE TABLE queue (
                     id INTEGER PRIMARY KEY AUTOINCREMENT,
                     chapter_url TEXT NOT NULL,
                     manga_url TEXT NOT NULL,
                     source TEXT NOT NULL,
                     state TEXT NOT NULL,
                     attempts INTEGER NOT NULL DEFAULT 0,
                     source_id TEXT,
                     jar_path TEXT
                 );
                 CREATE TABLE downloads (
                     job_id INTEGER PRIMARY KEY REFERENCES queue(id) ON DELETE CASCADE,
                     staging_path TEXT,
                     total_pages INTEGER,
                     downloaded_pages INTEGER,
                     error TEXT
                 );
                 PRAGMA user_version = 8;",
            )
            .expect("create legacy schema");
        for (chapter, state, source_id, jar) in [
            (
                "https://series.test/a/1",
                "queued",
                Some("101"),
                Some("/tmp/a.jar"),
            ),
            (
                "https://series.test/a/1",
                "error",
                Some("101"),
                Some("/tmp/a.jar"),
            ),
            (
                "https://series.test/a/1",
                "downloaded",
                Some("101"),
                Some("/tmp/a.jar"),
            ),
            ("https://series.test/a/2", "queued", None, None),
            ("https://series.test/a/2", "error", None, None),
        ] {
            connection
                .execute(
                    "INSERT INTO queue (chapter_url, manga_url, source, state, source_id, jar_path)
                     VALUES (?1, 'https://series.test/a', 'Alpha Source', ?2, ?3, ?4)",
                    rusqlite::params![chapter, state, source_id, jar],
                )
                .expect("insert legacy job");
        }
    }

    let store = Store::open(&path).expect("migrate legacy database");

    let unfinished = store.find_unfinished_jobs().expect("list unfinished");
    assert_eq!(
        unfinished.iter().map(|job| job.id).collect::<Vec<_>>(),
        [1, 4],
        "oldest duplicate of each identity survives"
    );
    let connection = rusqlite::Connection::open(&path).expect("reopen raw");
    let index: String = connection
        .query_row(
            "SELECT name FROM sqlite_master WHERE type = 'index' AND name = 'queue_unfinished_identity'",
            [],
            |row| row.get(0),
        )
        .expect("unique index exists");
    assert_eq!(index, "queue_unfinished_identity");
}

#[test]
fn a_peer_creating_the_store_file_is_not_refused_as_empty() {
    let (_dir, path) = temp_db("peer-create");
    fs::write(&path, b"").expect("create empty peer file");
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
    let peer_barrier = std::sync::Arc::clone(&barrier);
    let peer_path = path.clone();
    let peer = std::thread::spawn(move || {
        peer_barrier.wait();
        // A peer creating the store writes its first schema bytes right away.
        let connection = rusqlite::Connection::open(&peer_path).expect("peer creates file");
        connection
            .execute_batch("CREATE TABLE peer_marker (id INTEGER PRIMARY KEY);")
            .expect("peer writes schema");
    });
    barrier.wait();

    let store = Store::open(&path).expect("open while peer creates");

    drop(store);
    peer.join().expect("peer thread");
}

#[test]
fn a_deleted_jar_keeps_its_installed_row_on_open() {
    let (dir, path) = temp_db("deleted-jar");
    let missing = dir.path().join("extensions/alpha.jar");
    {
        let mut store = Store::open(&path).expect("open database");
        store
            .add_repository_with_extensions(&repository(INDEX_URL, FINGERPRINT), &[], &[])
            .expect("store repository");
        store
            .insert_installed(&installed_alpha(&missing))
            .expect("record installation");
    }

    let store = Store::open(&path).expect("reopen database");

    assert!(
        store
            .find_installed("dev.example.alpha")
            .expect("find row")
            .is_some(),
        "row was dropped for a missing JAR"
    );
}

#[test]
fn a_zero_byte_store_is_refused_with_the_file_named() {
    let (_dir, path) = temp_db("zero-byte");
    fs::write(&path, b"").expect("create empty store file");

    let error = match Store::open(&path) {
        Ok(_) => panic!("empty store opened as a fresh database"),
        Err(error) => error,
    };

    assert!(
        error.to_string().contains("state.sqlite3"),
        "error does not name the file: {error}"
    );
    assert_eq!(fs::metadata(&path).expect("metadata").len(), 0);
}

#[test]
fn a_garbage_store_is_refused_with_the_file_named() {
    let (_dir, path) = temp_db("garbage");
    fs::write(
        &path,
        b"this is not a sqlite database at all, junk bytes padded out......",
    )
    .expect("write garbage store file");

    let error = match Store::open(&path) {
        Ok(_) => panic!("garbage store opened without an error"),
        Err(error) => error,
    };

    assert!(
        matches!(&error, Error::DamagedStore { .. }),
        "garbage store not reported as damaged: {error:?}"
    );
    assert!(
        error.to_string().contains("state.sqlite3"),
        "error does not name the file: {error}"
    );
}

#[test]
fn a_locked_store_is_reported_as_busy_not_damaged() {
    let (_dir, path) = temp_db("locked");
    drop(Store::open(&path).expect("open database"));

    let lock = rusqlite::Connection::open(&path).expect("open locking connection");
    lock.execute_batch("BEGIN EXCLUSIVE;")
        .expect("hold the exclusive lock");

    let error = match Store::open(&path) {
        Ok(_) => panic!("locked store opened without an error"),
        Err(error) => error,
    };
    drop(lock);

    assert!(
        matches!(&error, Error::StoreBusy { path, .. } if path.contains("state.sqlite3")),
        "locked store not reported as busy: {error:?}"
    );
    assert!(
        !error.to_string().contains("damaged"),
        "locked store reported as damaged: {error}"
    );
}

#[test]
fn confirming_an_unknown_repository_is_refused() {
    let (_temp_dir, path) = temp_db("confirm-unknown");
    let mut store = Store::open(&path).expect("open database");

    let error = store
        .confirm_key_and_store_capturing_replaced(
            &repository(INDEX_URL, FINGERPRINT),
            &[],
            &[],
            FINGERPRINT,
            FINGERPRINT,
        )
        .expect_err("unknown repository is refused");

    assert!(matches!(error, Error::RepositoryNotFound { .. }));
}

#[test]
fn finished_jobs_are_purged_to_the_newest_thousand() {
    let (_temp_dir, path) = temp_db("purge-finished");
    let store = Store::open(&path).expect("open database");
    let unfinished = store
        .insert_job(
            "https://series.test/keep-me",
            "https://series.test/a",
            "Alpha Source",
        )
        .expect("insert unfinished job");
    let mut finished_ids = Vec::new();
    for index in 0..1003 {
        let id = store
            .insert_job(
                &format!("https://series.test/done-{index}"),
                "https://series.test/a",
                "Alpha Source",
            )
            .expect("insert finished job");
        let token = store
            .mark_job_downloading(id, "/tmp/staging")
            .expect("mark downloading");
        store
            .finish_job_claimed(id, &token, "/tmp/staging", 1, 1)
            .expect("finish job");
        finished_ids.push(id);
    }

    let kept = store
        .find_job(unfinished)
        .expect("read unfinished job")
        .expect("unfinished job survives the purge");
    assert_eq!(kept.state, "queued");
    let present: Vec<i64> = finished_ids
        .iter()
        .copied()
        .filter(|id| store.find_job(*id).expect("read job").is_some())
        .collect();
    assert_eq!(present.len(), 1000);
    assert_eq!(present.first(), finished_ids.get(3));
    assert_eq!(present.last(), finished_ids.last());
    assert!(store.find_job(finished_ids[0]).expect("read job").is_none());
}

#[test]
fn browse_groups_sources_by_package_within_each_repository() {
    use zxcp_ext::ExtensionRecord;

    let (_temp_dir, path) = temp_db("browse-grouping");
    let mut store = Store::open(&path).expect("open database");
    let source = |package: &str, source_id: i64, name: &str| SourceRecord {
        package: package.to_owned(),
        source_id,
        name: name.to_owned(),
        language: "en".to_owned(),
        base_url: "https://source.example.test".to_owned(),
    };
    let extension = |package: &str, name: &str| ExtensionRecord {
        package: package.to_owned(),
        name: name.to_owned(),
        version_code: 1,
        version_name: "1.0".to_owned(),
        extension_lib: "1.6".to_owned(),
        jar_url: Some("https://repo.example.test/ext.jar".to_owned()),
    };
    let repo_a = Repository {
        name: "Repo A".to_owned(),
        ..repository("https://a.example.test/index.pb", FINGERPRINT)
    };
    let repo_b = Repository {
        name: "Repo B".to_owned(),
        ..repository("https://b.example.test/index.pb", FINGERPRINT)
    };
    store
        .add_repository_with_extensions(
            &repo_a,
            &[
                source("dev.example.one", 11, "One A1"),
                source("dev.example.one", 12, "One A2"),
                source("dev.example.two", 21, "Two A1"),
            ],
            &[
                extension("dev.example.one", "One"),
                extension("dev.example.two", "Two"),
            ],
        )
        .expect("store repo a");
    store
        .add_repository_with_extensions(
            &repo_b,
            &[source("dev.example.one", 91, "One B1")],
            &[extension("dev.example.one", "One")],
        )
        .expect("store repo b");

    let rows = store.list_browse_extensions(None).expect("browse");
    let mut by_repo_package: Vec<(String, String, Vec<i64>)> = rows
        .iter()
        .map(|row| {
            (
                row.repository.clone(),
                row.package.clone(),
                row.sources.iter().map(|s| s.source_id).collect(),
            )
        })
        .collect();
    by_repo_package.sort();
    assert_eq!(
        by_repo_package,
        [
            (
                "Repo A".to_owned(),
                "dev.example.one".to_owned(),
                vec![11, 12]
            ),
            ("Repo A".to_owned(), "dev.example.two".to_owned(), vec![21]),
            ("Repo B".to_owned(), "dev.example.one".to_owned(), vec![91]),
        ]
    );
}

#[test]
fn purge_keeps_the_most_recently_finished_jobs_not_the_newest_inserted() {
    let (_temp_dir, path) = temp_db("purge-finish-order");
    let store = Store::open(&path).expect("open database");
    let mut ids = Vec::new();
    for index in 0..1002 {
        ids.push(
            store
                .insert_job(
                    &format!("https://series.test/order-{index}"),
                    "https://series.test/a",
                    "Alpha Source",
                )
                .expect("insert job"),
        );
    }
    // Finish in reverse insertion order: the last inserted job finishes
    // first, the first inserted finishes last and must survive its purge.
    for id in ids.iter().rev() {
        let token = store
            .mark_job_downloading(*id, "/tmp/staging")
            .expect("mark downloading");
        store
            .finish_job_claimed(*id, &token, "/tmp/staging", 1, 1)
            .expect("finish job");
    }

    let last_finished = store
        .find_job(ids[0])
        .expect("read job")
        .expect("most recently finished job survives");
    assert_eq!(last_finished.state, "downloaded");
    assert!(
        store.find_job(ids[1001]).expect("read job").is_none(),
        "job finished first is purged first"
    );
    let present = ids
        .iter()
        .copied()
        .filter(|id| store.find_job(*id).expect("read job").is_some())
        .count();
    assert_eq!(present, 1000);
}

#[test]
fn a_purge_failure_does_not_roll_back_the_finish() {
    let (_temp_dir, path) = temp_db("purge-failure");
    let store = Store::open(&path).expect("open database");
    // Fill past the retention bound so the next finish must purge a row.
    for index in 0..1001 {
        let seeded = store
            .insert_job(
                &format!("https://series.test/seed-{index}"),
                "https://series.test/a",
                "Alpha Source",
            )
            .expect("insert seed job");
        let seeded_token = store
            .mark_job_downloading(seeded, "/tmp/staging")
            .expect("mark seed downloading");
        store
            .finish_job_claimed(seeded, &seeded_token, "/tmp/staging", 1, 1)
            .expect("finish seed job");
    }
    let id = store
        .insert_job(
            "https://series.test/purge-fails",
            "https://series.test/a",
            "Alpha Source",
        )
        .expect("insert job");
    let token = store
        .mark_job_downloading(id, "/tmp/staging")
        .expect("mark downloading");
    {
        let raw = rusqlite::Connection::open(&path).expect("raw connection");
        raw.execute_batch(
            "CREATE TRIGGER fail_purge BEFORE DELETE ON queue
             BEGIN SELECT RAISE(ABORT, 'purge blocked'); END;",
        )
        .expect("install purge-blocking trigger");
    }

    store
        .finish_job_claimed(id, &token, "/tmp/staging", 1, 1)
        .expect("finish succeeds even though the purge is blocked");

    let job = store
        .find_job(id)
        .expect("read job")
        .expect("finished job is recorded");
    assert_eq!(job.state, "downloaded");
}

#[test]
fn purge_orders_pre_upgrade_rows_without_a_finish_time_last() {
    let (_temp_dir, path) = temp_db("purge-null-finished-at");
    let store = Store::open(&path).expect("open database");
    let mut legacy_ids = Vec::new();
    {
        let raw = rusqlite::Connection::open(&path).expect("raw connection");
        for index in 0..1002 {
            raw.execute(
                "INSERT INTO queue (chapter_url, manga_url, source, state)
                 VALUES (?1, 'https://series.test/a', 'Alpha Source', 'downloaded')",
                rusqlite::params![format!("https://series.test/legacy-{index}")],
            )
            .expect("insert legacy downloaded row");
            legacy_ids.push(raw.last_insert_rowid());
        }
    }

    let fresh = store
        .insert_job(
            "https://series.test/fresh",
            "https://series.test/a",
            "Alpha Source",
        )
        .expect("insert fresh job");
    let token = store
        .mark_job_downloading(fresh, "/tmp/staging")
        .expect("mark downloading");
    store
        .finish_job_claimed(fresh, &token, "/tmp/staging", 1, 1)
        .expect("finish fresh job");

    let kept = store
        .find_job(fresh)
        .expect("read fresh job")
        .expect("freshly finished job survives");
    assert_eq!(kept.state, "downloaded");
    assert!(
        store.find_job(legacy_ids[0]).expect("read job").is_none(),
        "oldest pre-upgrade row (no finish time) purges first"
    );
    assert!(
        store
            .find_job(*legacy_ids.last().expect("legacy ids"))
            .expect("read job")
            .is_some(),
        "newest pre-upgrade row outranks older ones devoid of a finish time"
    );
    let present = legacy_ids
        .iter()
        .copied()
        .filter(|id| store.find_job(*id).expect("read job").is_some())
        .count();
    assert_eq!(present, 999);
}
