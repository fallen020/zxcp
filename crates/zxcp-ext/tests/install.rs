// SPDX-License-Identifier: GPL-3.0-or-later

//! Artifact staging, signer selection, and installed metadata observed through the public API.

mod common;

use std::{
    fs,
    io::{Read, Write},
    net::TcpListener,
    path::{Path, PathBuf},
    thread,
};

use zxcp_ext::{
    ExtensionRecord, Repository, Store,
    index::NO_SIGNING_KEY,
    install::{self, Preparation},
};

const FINGERPRINT: &str = "9add655a78e96c4ec7a53ef89dccb557cb5d767489fac5e785d671a5a75d4da2";
const OTHER_FINGERPRINT: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const PACKAGE: &str = "dev.example.alpha";

fn test_dir(name: &str) -> tempfile::TempDir {
    common::test_dir(&format!("install-{name}"))
}

fn repository(signing_key: &str) -> Repository {
    Repository {
        name: "Comic Repository".to_owned(),
        index_url: "http://127.0.0.1:1/index.pb".to_owned(),
        badge: String::new(),
        website: String::new(),
        signing_key: signing_key.to_owned(),
    }
}

fn extension(jar_url: Option<String>) -> ExtensionRecord {
    ExtensionRecord {
        package: "dev.example.alpha".to_owned(),
        name: "Alpha Comics".to_owned(),
        version_code: 106_001,
        version_name: "1.6.1".to_owned(),
        extension_lib: "1.6".to_owned(),
        jar_url,
    }
}

fn store_with(data_dir: &Path, signing_key: &str, jar_url: Option<String>) -> PathBuf {
    let database = data_dir.join("zxcp.sqlite3");
    let mut store = Store::open(&database).expect("open database");
    store
        .add_repository_with_extensions(&repository(signing_key), &[], &[extension(jar_url)])
        .expect("store fixture");
    database
}

fn serve_once(body: Vec<u8>) -> (String, thread::JoinHandle<()>) {
    serve_response("200 OK", body)
}

fn serve_response(status: &'static str, body: Vec<u8>) -> (String, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind test server");
    let address = listener.local_addr().expect("local address");
    let handle = thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept request");
        let mut request = [0u8; 4096];
        let _ = stream.read(&mut request).expect("read request");
        let header = format!(
            "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        stream.write_all(header.as_bytes()).expect("write header");
        stream.write_all(&body).expect("write body");
    });
    (format!("http://{address}/extension.jar"), handle)
}

fn serve_oversized() -> (String, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind test server");
    let address = listener.local_addr().expect("local address");
    let handle = thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept request");
        let mut request = [0u8; 4096];
        let _ = stream.read(&mut request).expect("read request");
        let total = usize::try_from(install::MAX_JAR_BYTES).expect("64-bit test target") + 1;
        let header =
            format!("HTTP/1.1 200 OK\r\nContent-Length: {total}\r\nConnection: close\r\n\r\n");
        stream.write_all(header.as_bytes()).expect("write header");
        let chunk = vec![b'x'; 64 * 1024];
        for _ in 0..(total / chunk.len()) {
            if stream.write_all(&chunk).is_err() {
                return;
            }
        }
        let _ = stream.write_all(b"x");
    });
    (format!("http://{address}/extension.jar"), handle)
}

fn manual_pending(dir: &Path, final_path: &Path, body: &[u8]) -> install::PendingInstall {
    let staging_dir = dir.join("extensions/staging");
    fs::create_dir_all(&staging_dir).expect("create staging directory");
    let staging_path = staging_dir.join("manual-update.jar");
    fs::write(&staging_path, body).expect("write staged update");
    let mut updated = extension(None);
    "1.6.2".clone_into(&mut updated.version_name);
    install::PendingInstall {
        extension: updated,
        repository: repository(FINGERPRINT),
        staging_path,
        final_path: final_path.to_path_buf(),
    }
}

fn pending_for(
    dir: &Path,
    final_path: &Path,
    version_code: i64,
    version_name: &str,
    extension_lib: &str,
    body: &[u8],
    staging_name: &str,
) -> install::PendingInstall {
    let staging_dir = dir.join("extensions/staging");
    fs::create_dir_all(&staging_dir).expect("create staging directory");
    let staging_path = staging_dir.join(staging_name);
    fs::write(&staging_path, body).expect("write staged artifact");
    let mut updated = extension(None);
    updated.version_code = version_code;
    updated.version_name = version_name.to_owned();
    updated.extension_lib = extension_lib.to_owned();
    install::PendingInstall {
        extension: updated,
        repository: repository(FINGERPRINT),
        staging_path,
        final_path: final_path.to_path_buf(),
    }
}

fn seeded_v1(dir: &Path, database: &Path) -> (zxcp_ext::store::InstalledExtension, PathBuf) {
    let final_path = dir.join("extensions/alpha-106001.jar");
    let pending = pending_for(
        dir,
        &final_path,
        106_001,
        "1.6.1",
        "1.6",
        b"v1 artifact",
        "seed-v1.jar",
    );
    install::finish(database, pending, FINGERPRINT).expect("publish v1");
    let row = Store::open(database)
        .expect("reopen database")
        .find_installed(PACKAGE)
        .expect("find row")
        .expect("v1 row exists");
    (row, final_path)
}

fn publish_leftovers(dir: &Path) -> Vec<String> {
    let extensions = dir.join("extensions");
    let Ok(entries) = fs::read_dir(&extensions) else {
        return Vec::new();
    };
    entries
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.ends_with(".publish") || name.contains("backup"))
        .collect()
}

fn staging_is_empty(dir: &Path) -> bool {
    let staging = dir.join("extensions/staging");
    !staging.exists()
        || fs::read_dir(staging)
            .expect("staging directory")
            .next()
            .is_none()
}

#[test]
fn an_artifact_one_byte_over_the_cap_is_rejected() {
    let dir = test_dir("cap");
    let (url, server) = serve_oversized();
    let database = store_with(dir.path(), FINGERPRINT, Some(url));

    let error = install::prepare(dir.path(), &database, PACKAGE).expect_err("oversized artifact");
    server.join().expect("server thread");

    assert!(
        matches!(
            error,
            zxcp_ext::Error::Download { ref detail, .. }
                if detail.contains("maximum size")
        ),
        "{error:?}"
    );
    assert!(
        staging_is_empty(dir.path()),
        "staging file survived the rejected artifact"
    );
    assert!(
        Store::open(&database)
            .expect("reopen database")
            .find_installed(PACKAGE)
            .expect("find row")
            .is_none()
    );
}

#[test]
fn a_failed_publication_discards_staging_and_records_nothing() {
    let dir = test_dir("publish-error");
    let (url, server) = serve_once(b"artifact".to_vec());
    let database = store_with(dir.path(), FINGERPRINT, Some(url));
    let pending = match install::prepare(dir.path(), &database, PACKAGE).expect("stage artifact") {
        Preparation::Install(pending) => pending,
        Preparation::AlreadyInstalled(_) => panic!("unexpected no-op"),
    };
    fs::create_dir_all(&pending.final_path).expect("block the final path with a directory");
    let blocked_path = pending.final_path.clone();

    let error = install::finish(&database, pending, FINGERPRINT).expect_err("publication fails");
    server.join().expect("server thread");

    assert!(
        matches!(error, zxcp_ext::Error::InstallIo { .. }),
        "{error:?}"
    );
    assert!(
        staging_is_empty(dir.path()),
        "staging file survived the failed publication"
    );
    // No rename happened: clear the intent only, leaving the blocking directory.
    let marker = PathBuf::from(format!("{}.publish", blocked_path.display()));
    assert!(
        !marker.exists(),
        "publish marker survived the failed publication"
    );
    let store = Store::open(&database).expect("reopen database");
    assert!(
        blocked_path.is_dir(),
        "blocking directory was removed by the failed publication"
    );
    assert_eq!(
        store.list_browse_extensions(None).expect("browse").len(),
        1,
        "unrelated browse was blocked by the failed publication"
    );
    assert!(
        store.find_installed(PACKAGE).expect("find row").is_none(),
        "a row was recorded for an unpublished artifact"
    );
    assert_eq!(
        store
            .find_repository(&repository(FINGERPRINT).index_url)
            .expect("find repository")
            .expect("repository exists")
            .signing_key,
        FINGERPRINT
    );
}

#[test]
fn a_stale_expected_version_is_refused_before_download() {
    let dir = test_dir("stale-snapshot");
    // Port 1 has no listener: reaching the download would fail as a download
    // error instead, so the refusal below proves no fetch was attempted.
    let database = store_with(
        dir.path(),
        FINGERPRINT,
        Some("http://127.0.0.1:1/extension.jar".to_owned()),
    );
    let mut expected = extension(Some("http://127.0.0.1:1/extension.jar".to_owned()));
    expected.version_code = 106_000;

    let error = install::prepare_with_expected(dir.path(), &database, PACKAGE, &expected)
        .expect_err("changed published version is refused");

    assert!(
        matches!(&error, zxcp_ext::Error::InstallIo { detail } if detail.contains("changed during the update")),
        "{error:?}"
    );
}

#[test]
fn a_matching_expected_version_is_downloaded() {
    let dir = test_dir("matching-snapshot");
    let (url, server) = serve_once(b"artifact".to_vec());
    let database = store_with(dir.path(), FINGERPRINT, Some(url.clone()));
    let expected = extension(Some(url));

    let prepared = install::prepare_with_expected(dir.path(), &database, PACKAGE, &expected)
        .expect("stage artifact against the validated snapshot");

    match prepared {
        Preparation::Install(pending) => install::discard(&pending),
        Preparation::AlreadyInstalled(row) => {
            panic!("expected a fresh download, got already installed: {row:?}")
        }
    }
    server.join().expect("server thread");
}

#[test]
fn preparing_an_install_keeps_recent_staging_and_removes_orphan_artifacts() {
    let dir = test_dir("orphans");
    let (url, server) = serve_once(b"artifact".to_vec());
    let database = store_with(dir.path(), FINGERPRINT, Some(url));
    let extensions = dir.path().join("extensions");
    let staging = extensions.join("staging");
    fs::create_dir_all(&staging).expect("create staging directory");
    let orphan = extensions.join("other.package-1.jar");
    let recent = staging.join("active.jar");
    fs::write(&orphan, b"orphan").expect("write orphan artifact");
    fs::write(&recent, b"active").expect("write recent staging artifact");

    let pending = install::prepare(dir.path(), &database, PACKAGE).expect("stage artifact");
    if let Preparation::Install(pending) = pending {
        install::discard(&pending);
    }
    server.join().expect("server thread");

    assert!(!orphan.exists(), "orphan artifact survived recovery");
    assert!(
        recent.exists(),
        "recent staging artifact was removed during recovery"
    );
}

#[test]
fn an_extension_published_by_two_repositories_is_rejected() {
    let dir = test_dir("ambiguous");
    let database = dir.path().join("zxcp.sqlite3");
    let mut store = Store::open(&database).expect("open database");
    let mut first = repository(FINGERPRINT);
    "First Repository".clone_into(&mut first.name);
    "http://first.test/index.pb".clone_into(&mut first.index_url);
    let mut second = repository(FINGERPRINT);
    "Second Repository".clone_into(&mut second.name);
    "http://second.test/index.pb".clone_into(&mut second.index_url);
    let published = extension(Some("http://files.test/extension.jar".to_owned()));
    store
        .add_repository_with_extensions(&first, &[], std::slice::from_ref(&published))
        .expect("store first repository");
    store
        .add_repository_with_extensions(&second, &[], &[published])
        .expect("store second repository");
    drop(store);

    let error = install::prepare(dir.path(), &database, PACKAGE).expect_err("ambiguous package");
    let message = error.to_string();

    assert!(
        matches!(error, zxcp_ext::Error::AmbiguousPackage { .. }),
        "{message}"
    );
    assert!(message.contains("First Repository"), "{message}");
    assert!(message.contains("Second Repository"), "{message}");
}

#[test]
fn signer_selection_accepts_a_pinned_digest() {
    let selected = install::select_signer(FINGERPRINT, &[FINGERPRINT.to_owned()])
        .expect("pinned signer is trusted");

    assert_eq!(selected, FINGERPRINT);
}

#[test]
fn signer_selection_rejects_an_unsigned_artifact() {
    let error = install::select_signer(FINGERPRINT, &[]).expect_err("unsigned is rejected");

    assert!(matches!(error, zxcp_ext::Error::UnsignedJar), "{error:?}");
}

#[test]
fn signer_selection_flags_a_different_signer() {
    let error = install::select_signer(FINGERPRINT, &[OTHER_FINGERPRINT.to_owned()])
        .expect_err("another signer is rejected");

    assert!(
        matches!(
            error,
            zxcp_ext::Error::FingerprintChanged { ref actual, .. }
                if actual == OTHER_FINGERPRINT
        ),
        "{error:?}"
    );
}

#[test]
fn signer_selection_flags_a_repository_without_a_pinned_key() {
    let error = install::select_signer(NO_SIGNING_KEY, &[FINGERPRINT.to_owned()])
        .expect_err("missing pin is rejected");

    assert!(
        matches!(error, zxcp_ext::Error::TrustConfirmationRequired { .. }),
        "{error:?}"
    );
}

#[test]
fn signer_selection_rejects_a_malformed_digest() {
    let error = install::select_signer(FINGERPRINT, &["not-a-digest".to_owned()])
        .expect_err("malformed digest is rejected");

    assert!(
        matches!(error, zxcp_ext::Error::InvalidIndex { .. }),
        "{error:?}"
    );
}

#[test]
fn an_installed_row_records_every_field_and_survives_a_reopen() {
    let dir = test_dir("row");
    let database = dir.path().join("zxcp.sqlite3");
    let jar = dir.path().join("extensions/alpha.jar");
    fs::create_dir_all(jar.parent().expect("artifact directory")).expect("create directory");
    fs::write(&jar, b"artifact").expect("write artifact");
    let installed = zxcp_ext::store::InstalledExtension {
        package: "dev.example.alpha".to_owned(),
        version_code: 106_001,
        version_name: "1.6.1".to_owned(),
        jar_path: jar.to_string_lossy().into_owned(),
        signer_fingerprint: FINGERPRINT.to_owned(),
        extension_lib: "1.6".to_owned(),
        origin_index_url: None,
    };
    {
        let mut store = Store::open(&database).expect("open database");
        store
            .add_repository_with_extensions(&repository(FINGERPRINT), &[], &[])
            .expect("store repository");
        store
            .insert_installed(&installed)
            .expect("record installation");
    }

    let reopened = Store::open(&database).expect("reopen database");

    assert_eq!(
        reopened
            .find_installed(&installed.package)
            .expect("find row"),
        Some(installed.clone())
    );
    let rows = reopened.list_browse_extensions(None).expect("browse");
    assert!(rows.is_empty(), "unexpected rows: {rows:?}");
}

#[test]
fn a_legacy_installed_row_survives_the_new_migration() {
    let dir = test_dir("legacy");
    let database = dir.path().join("legacy.sqlite3");
    let connection = rusqlite::Connection::open(&database).expect("create legacy database");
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
             CREATE TABLE installed_extensions (package TEXT PRIMARY KEY);
             PRAGMA user_version = 4;",
        )
        .expect("create legacy schema");
    connection
        .execute(
            "INSERT INTO installed_extensions (package) VALUES (?1)",
            ["dev.example.alpha"],
        )
        .expect("insert legacy row");
    drop(connection);

    let store = Store::open(&database).expect("migrate database");

    let row = store
        .find_installed("dev.example.alpha")
        .expect("legacy row survives");
    assert!(row.is_some(), "legacy row was dropped by a migration");
}

#[test]
fn preparing_an_extension_without_a_jar_is_refused() {
    let dir = test_dir("no-jar");
    let database = store_with(dir.path(), FINGERPRINT, None);

    let error = install::prepare(dir.path(), &database, "dev.example.alpha")
        .expect_err("missing JAR is refused");

    assert_eq!(error.to_string(), "no JAR published, unsupported in v1");
}

#[test]
fn a_downloaded_artifact_is_staged_then_published_with_its_metadata() {
    let dir = test_dir("happy");
    let (url, server) = serve_once(b"signed artifact".to_vec());
    let database = store_with(dir.path(), FINGERPRINT, Some(url));
    let pending = match install::prepare(dir.path(), &database, "dev.example.alpha")
        .expect("stage artifact")
    {
        Preparation::Install(pending) => pending,
        Preparation::AlreadyInstalled(_) => panic!("first install was a no-op"),
    };
    assert!(pending.staging_path.exists(), "artifact was not staged");
    assert!(
        !pending.final_path.exists(),
        "artifact was published too early"
    );

    let outcome = install::finish(&database, pending, FINGERPRINT).expect("publish artifact");
    server.join().expect("server thread");

    assert!(!outcome.already_installed);
    assert!(
        Path::new(&outcome.jar_path).exists(),
        "published JAR is missing"
    );
    let stored = Store::open(&database)
        .expect("reopen database")
        .find_installed("dev.example.alpha")
        .expect("find installed row")
        .expect("row exists");
    assert_eq!(stored.version_code, 106_001);
    assert_eq!(stored.version_name, "1.6.1");
    assert_eq!(stored.jar_path, outcome.jar_path);
    assert_eq!(stored.signer_fingerprint, FINGERPRINT);
    assert_eq!(
        stored.origin_index_url.as_deref(),
        Some("http://127.0.0.1:1/index.pb"),
        "publish stamps the origin repository index URL"
    );
}

#[test]
fn publishing_after_the_repository_is_repinned_is_refused() {
    let dir = test_dir("repinned");
    let (url, server) = serve_once(b"signed artifact".to_vec());
    let database = store_with(dir.path(), FINGERPRINT, Some(url));
    let pending = match install::prepare(dir.path(), &database, "dev.example.alpha")
        .expect("stage artifact")
    {
        Preparation::Install(pending) => pending,
        Preparation::AlreadyInstalled(_) => panic!("first install was a no-op"),
    };
    let final_path = pending.final_path.clone();
    let index_url = repository(FINGERPRINT).index_url;
    Store::open(&database)
        .expect("reopen database")
        .confirm_signing_key_if_expected(&index_url, FINGERPRINT, OTHER_FINGERPRINT)
        .expect("re-pin repository");

    let error = install::finish(&database, pending, FINGERPRINT)
        .expect_err("publication after a re-pin is refused");
    server.join().expect("server thread");

    assert!(
        matches!(&error, zxcp_ext::Error::FingerprintChanged { pinned, actual }
            if pinned == FINGERPRINT && actual == OTHER_FINGERPRINT),
        "{error:?}"
    );
    assert!(
        !final_path.exists(),
        "artifact was published after a re-pin"
    );
    assert!(
        staging_is_empty(dir.path()),
        "staging file survived the refused publication"
    );
    let store = Store::open(&database).expect("reopen database");
    assert!(
        store
            .find_installed("dev.example.alpha")
            .expect("find row")
            .is_none(),
        "a row was recorded after a re-pin"
    );
    assert_eq!(
        store
            .find_repository(&index_url)
            .expect("find repository")
            .expect("repository exists")
            .signing_key,
        OTHER_FINGERPRINT
    );
}

#[test]
fn publication_with_a_signer_differing_from_the_pin_is_refused_without_rewriting_it() {
    let dir = test_dir("publish-differing-signer");
    let (url, server) = serve_once(b"signed artifact".to_vec());
    let database = store_with(dir.path(), FINGERPRINT, Some(url));
    let pending = match install::prepare(dir.path(), &database, "dev.example.alpha")
        .expect("stage artifact")
    {
        Preparation::Install(pending) => pending,
        Preparation::AlreadyInstalled(_) => panic!("first install was a no-op"),
    };
    let final_path = pending.final_path.clone();
    let index_url = repository(FINGERPRINT).index_url;

    let error = install::finish(&database, pending, OTHER_FINGERPRINT)
        .expect_err("publication under a differing signer is refused");
    server.join().expect("server thread");

    assert!(
        matches!(&error, zxcp_ext::Error::FingerprintChanged { pinned, actual }
            if pinned == FINGERPRINT && actual == OTHER_FINGERPRINT),
        "{error:?}"
    );
    let store = Store::open(&database).expect("reopen database");
    assert_eq!(
        store
            .find_repository(&index_url)
            .expect("find repository")
            .expect("repository exists")
            .signing_key,
        FINGERPRINT,
        "publication rewrote the repository pin"
    );
    assert!(
        store
            .find_installed("dev.example.alpha")
            .expect("find row")
            .is_none(),
        "a row was recorded under a differing signer"
    );
    assert!(
        !final_path.exists(),
        "artifact was published under a differing signer"
    );
    assert!(
        staging_is_empty(dir.path()),
        "staging file survived the refused publication"
    );
}

#[test]
fn an_update_prepared_after_a_repository_repin_cannot_downgrade_the_pin() {
    let dir = test_dir("update-after-repin");
    let database = store_with(dir.path(), FINGERPRINT, None);
    let (expected_v1, v1_final) = seeded_v1(dir.path(), &database);
    let index_url = repository(FINGERPRINT).index_url;
    Store::open(&database)
        .expect("reopen database")
        .confirm_signing_key_if_expected(&index_url, FINGERPRINT, OTHER_FINGERPRINT)
        .expect("re-pin repository");

    let (url, server) = serve_once(b"v2 artifact".to_vec());
    let mut v2 = extension(Some(url));
    v2.version_code = 106_002;
    "1.6.2".clone_into(&mut v2.version_name);
    let mut store = Store::open(&database).expect("reopen database");
    store
        .add_repository_with_extensions(&repository(OTHER_FINGERPRINT), &[], &[v2])
        .expect("point the re-pinned index at v2");
    drop(store);

    let pending = match install::prepare(dir.path(), &database, PACKAGE).expect("stage v2") {
        Preparation::Install(pending) => pending,
        Preparation::AlreadyInstalled(row) => panic!("v2 was treated as installed: {row:?}"),
    };
    assert_eq!(
        pending.repository.signing_key, OTHER_FINGERPRINT,
        "precondition: the update was prepared after the re-pin"
    );
    let v2_final = pending.final_path.clone();
    // Select against the installed row, so the previously trusted signer verifies.
    let fingerprint =
        install::select_signer(&expected_v1.signer_fingerprint, &[FINGERPRINT.to_owned()])
            .expect("installed signer selects the old signer");

    let error = install::finish_with_expected(&database, pending, &fingerprint, &expected_v1)
        .expect_err("update signed by the old signer is refused after a re-pin");
    server.join().expect("server thread");

    assert!(
        matches!(&error, zxcp_ext::Error::FingerprintChanged { pinned, actual }
            if pinned == OTHER_FINGERPRINT && actual == FINGERPRINT),
        "{error:?}"
    );
    let store = Store::open(&database).expect("reopen database");
    assert_eq!(
        store
            .find_repository(&index_url)
            .expect("find repository")
            .expect("repository exists")
            .signing_key,
        OTHER_FINGERPRINT,
        "the update rewrote the repository pin"
    );
    assert_eq!(
        install::select_signer(OTHER_FINGERPRINT, &[OTHER_FINGERPRINT.to_owned()])
            .expect("a package signed by the re-pinned key is still accepted"),
        OTHER_FINGERPRINT
    );
    assert_eq!(
        store.find_installed(PACKAGE).expect("find row"),
        Some(expected_v1),
        "the refused update replaced the installed row"
    );
    assert_eq!(
        fs::read(&v1_final).expect("read v1 artifact"),
        b"v1 artifact",
        "the refused update replaced the installed artifact"
    );
    assert!(
        !v2_final.exists(),
        "the refused update published its artifact"
    );
    assert!(
        publish_leftovers(dir.path()).is_empty(),
        "the refused update left marker or backup files: {:?}",
        publish_leftovers(dir.path())
    );
    assert!(
        staging_is_empty(dir.path()),
        "staging file survived the refused update"
    );
}

#[test]
fn an_update_prepared_before_a_repository_repin_is_refused_at_publish() {
    let dir = test_dir("update-before-repin");
    let database = store_with(dir.path(), FINGERPRINT, None);
    let (expected_v1, v1_final) = seeded_v1(dir.path(), &database);
    let index_url = repository(FINGERPRINT).index_url;

    let (url, server) = serve_once(b"v2 artifact".to_vec());
    let mut v2 = extension(Some(url));
    v2.version_code = 106_002;
    "1.6.2".clone_into(&mut v2.version_name);
    let mut store = Store::open(&database).expect("reopen database");
    store
        .add_repository_with_extensions(&repository(FINGERPRINT), &[], &[v2])
        .expect("point the index at v2");
    drop(store);

    let pending = match install::prepare(dir.path(), &database, PACKAGE).expect("stage v2") {
        Preparation::Install(pending) => pending,
        Preparation::AlreadyInstalled(row) => panic!("v2 was treated as installed: {row:?}"),
    };
    assert_eq!(pending.repository.signing_key, FINGERPRINT);
    let v2_final = pending.final_path.clone();

    Store::open(&database)
        .expect("reopen database")
        .confirm_signing_key_if_expected(&index_url, FINGERPRINT, OTHER_FINGERPRINT)
        .expect("re-pin repository");

    let fingerprint =
        install::select_signer(&expected_v1.signer_fingerprint, &[FINGERPRINT.to_owned()])
            .expect("installed signer selects the old signer");

    let error = install::finish_with_expected(&database, pending, &fingerprint, &expected_v1)
        .expect_err("update staged before a re-pin is refused at publish");
    server.join().expect("server thread");

    assert!(
        matches!(&error, zxcp_ext::Error::FingerprintChanged { pinned, actual }
            if pinned == FINGERPRINT && actual == OTHER_FINGERPRINT),
        "{error:?}"
    );
    let store = Store::open(&database).expect("reopen database");
    assert_eq!(
        store
            .find_repository(&index_url)
            .expect("find repository")
            .expect("repository exists")
            .signing_key,
        OTHER_FINGERPRINT,
        "the refused update changed the repository pin"
    );
    assert_eq!(
        store.find_installed(PACKAGE).expect("find row"),
        Some(expected_v1),
        "the refused update replaced the installed row"
    );
    assert_eq!(
        fs::read(&v1_final).expect("read v1 artifact"),
        b"v1 artifact",
        "the refused update replaced the installed artifact"
    );
    assert!(
        !v2_final.exists(),
        "the refused update published its artifact"
    );
    assert!(
        publish_leftovers(dir.path()).is_empty(),
        "the refused update left marker or backup files: {:?}",
        publish_leftovers(dir.path())
    );
    assert!(
        staging_is_empty(dir.path()),
        "staging file survived the refused update"
    );
}

#[test]
fn publishing_after_the_repository_is_removed_is_refused() {
    let dir = test_dir("repo-removed");
    let (url, server) = serve_once(b"signed artifact".to_vec());
    let database = store_with(dir.path(), FINGERPRINT, Some(url));
    let pending = match install::prepare(dir.path(), &database, "dev.example.alpha")
        .expect("stage artifact")
    {
        Preparation::Install(pending) => pending,
        Preparation::AlreadyInstalled(_) => panic!("first install was a no-op"),
    };
    let final_path = pending.final_path.clone();
    let index_url = repository(FINGERPRINT).index_url;
    Store::open(&database)
        .expect("reopen database")
        .remove_repository_by_index_url(&index_url)
        .expect("remove repository");

    let error = install::finish(&database, pending, FINGERPRINT)
        .expect_err("publication after removal is refused");
    server.join().expect("server thread");

    assert!(
        matches!(&error, zxcp_ext::Error::RepositoryNotFound { url } if url == &index_url),
        "{error:?}"
    );
    assert!(!final_path.exists(), "artifact was published after removal");
    assert!(
        staging_is_empty(dir.path()),
        "staging file survived the refused publication"
    );
    assert!(
        Store::open(&database)
            .expect("reopen database")
            .find_installed("dev.example.alpha")
            .expect("find row")
            .is_none(),
        "a row was recorded after removal"
    );
}

#[test]
fn installing_the_same_package_and_version_twice_is_a_no_op() {
    let dir = test_dir("no-op");
    let (url, first_server) = serve_once(b"first artifact".to_vec());
    let database = store_with(dir.path(), FINGERPRINT, Some(url));
    let pending = match install::prepare(dir.path(), &database, "dev.example.alpha")
        .expect("stage first artifact")
    {
        Preparation::Install(pending) => pending,
        Preparation::AlreadyInstalled(_) => panic!("first install was a no-op"),
    };
    install::finish(&database, pending, FINGERPRINT).expect("publish first artifact");
    first_server.join().expect("server thread");

    let second =
        install::prepare(dir.path(), &database, "dev.example.alpha").expect("second prepare");

    match second {
        Preparation::AlreadyInstalled(row) => {
            assert_eq!(row.version_code, 106_001);
            assert_eq!(row.signer_fingerprint, FINGERPRINT);
        }
        Preparation::Install(_) => panic!("a second install staged a copy"),
    }
}

#[test]
fn reinstalling_the_same_version_after_the_jar_was_deleted_restores_it() {
    let dir = test_dir("reinstall-missing-jar");
    let (url, first_server) = serve_once(b"first artifact".to_vec());
    let database = store_with(dir.path(), FINGERPRINT, Some(url));
    let pending =
        match install::prepare(dir.path(), &database, PACKAGE).expect("stage first artifact") {
            Preparation::Install(pending) => pending,
            Preparation::AlreadyInstalled(_) => panic!("first install was a no-op"),
        };
    let final_path = pending.final_path.clone();
    install::finish(&database, pending, FINGERPRINT).expect("publish first artifact");
    first_server.join().expect("server thread");
    assert_eq!(
        fs::read(&final_path).expect("read first artifact"),
        b"first artifact"
    );
    fs::remove_file(&final_path).expect("delete installed JAR");

    let (url, second_server) = serve_once(b"restored artifact".to_vec());
    let mut store = Store::open(&database).expect("reopen database");
    store
        .add_repository_with_extensions(&repository(FINGERPRINT), &[], &[extension(Some(url))])
        .expect("point the index at the restored artifact");
    drop(store);

    let pending =
        match install::prepare(dir.path(), &database, PACKAGE).expect("stage restored artifact") {
            Preparation::Install(pending) => pending,
            Preparation::AlreadyInstalled(row) => {
                panic!("a deleted JAR was treated as installed: {row:?}")
            }
        };
    assert_eq!(pending.final_path, final_path);
    let outcome =
        install::finish(&database, pending, FINGERPRINT).expect("publish restored artifact");
    second_server.join().expect("server thread");

    assert!(!outcome.already_installed);
    assert_eq!(
        fs::read(&outcome.jar_path).expect("read restored artifact"),
        b"restored artifact"
    );
    let stored = Store::open(&database)
        .expect("reopen database")
        .find_installed(PACKAGE)
        .expect("find row")
        .expect("row exists");
    assert_eq!(stored.version_code, 106_001);
    assert_eq!(stored.jar_path, outcome.jar_path);

    let third = install::prepare(dir.path(), &database, PACKAGE).expect("prepare again");
    assert!(
        matches!(third, Preparation::AlreadyInstalled(_)),
        "a restored JAR is still reported as not installed: {third:?}"
    );
}

#[test]
fn publishing_the_same_version_restores_a_jar_deleted_before_publish() {
    let dir = test_dir("publish-missing-jar");
    let database = store_with(dir.path(), FINGERPRINT, None);
    let (_row, final_path) = seeded_v1(dir.path(), &database);
    let pending = pending_for(
        dir.path(),
        &final_path,
        106_001,
        "1.6.1",
        "1.6",
        b"restored artifact",
        "restage-same-version.jar",
    );
    fs::remove_file(&final_path).expect("delete installed JAR");

    let outcome =
        install::finish(&database, pending, FINGERPRINT).expect("publish the restored artifact");

    assert!(!outcome.already_installed);
    assert_eq!(
        fs::read(&outcome.jar_path).expect("read restored artifact"),
        b"restored artifact"
    );
    assert!(publish_leftovers(dir.path()).is_empty());
    assert!(staging_is_empty(dir.path()));
}

#[test]
fn publishing_the_same_version_is_a_no_op_when_the_jar_is_present() {
    let dir = test_dir("publish-present-jar");
    let database = store_with(dir.path(), FINGERPRINT, None);
    let (row, final_path) = seeded_v1(dir.path(), &database);
    let pending = pending_for(
        dir.path(),
        &final_path,
        106_001,
        "1.6.1",
        "1.6",
        b"replacement artifact",
        "restage-present-version.jar",
    );

    let outcome = install::finish(&database, pending, FINGERPRINT)
        .expect("exact version and library match is a no-op");

    assert!(outcome.already_installed);
    assert_eq!(
        fs::read(&final_path).expect("read present artifact"),
        b"v1 artifact",
        "no-op publish replaced the present artifact"
    );
    let stored = Store::open(&database)
        .expect("reopen database")
        .find_installed(PACKAGE)
        .expect("find row")
        .expect("row exists");
    assert_eq!(stored, row);
    assert!(staging_is_empty(dir.path()));
}

#[test]
fn an_update_staged_over_v1_cannot_overwrite_a_concurrently_committed_v3() {
    let dir = test_dir("stale-publish-core");
    let database = store_with(dir.path(), FINGERPRINT, None);
    let (expected_v1, _v1_final) = seeded_v1(dir.path(), &database);

    let v2_final = dir.path().join("extensions/alpha-106002.jar");
    let pending_v2 = pending_for(
        dir.path(),
        &v2_final,
        106_002,
        "1.6.2",
        "1.6",
        b"v2 artifact",
        "staged-v2.jar",
    );
    let v3_final = dir.path().join("extensions/alpha-106003.jar");
    let pending_v3 = pending_for(
        dir.path(),
        &v3_final,
        106_003,
        "1.6.3",
        "1.6",
        b"v3 artifact",
        "racing-v3.jar",
    );
    install::finish(&database, pending_v3, FINGERPRINT).expect("publish racing v3");
    let committed_v3 = Store::open(&database)
        .expect("reopen database")
        .find_installed(PACKAGE)
        .expect("find row")
        .expect("v3 row exists");

    let error = install::finish_with_expected(&database, pending_v2, FINGERPRINT, &expected_v1)
        .expect_err("stale publish over v3 is refused");

    assert!(
        matches!(&error, zxcp_ext::Error::InstallIo { detail } if detail.contains("changed during the update")),
        "{error:?}"
    );
    let stored = Store::open(&database)
        .expect("reopen database")
        .find_installed(PACKAGE)
        .expect("find row")
        .expect("row survives");
    assert_eq!(stored, committed_v3, "stale publish replaced the v3 row");
    assert_eq!(
        fs::read(&v3_final).expect("read v3 artifact"),
        b"v3 artifact",
        "stale publish overwrote the v3 artifact"
    );
    assert!(!v2_final.exists(), "stale publish left a v2 artifact");
    assert!(
        publish_leftovers(dir.path()).is_empty(),
        "stale publish left marker or backup files: {:?}",
        publish_leftovers(dir.path())
    );
    assert!(
        staging_is_empty(dir.path()),
        "stale publish left staging bytes behind"
    );
}

#[test]
fn an_update_publishes_when_the_installed_row_is_unchanged_since_staging() {
    let dir = test_dir("expected-unchanged");
    let database = store_with(dir.path(), FINGERPRINT, None);
    let (expected_v1, v1_final) = seeded_v1(dir.path(), &database);
    let v2_final = dir.path().join("extensions/alpha-106002.jar");
    let pending_v2 = pending_for(
        dir.path(),
        &v2_final,
        106_002,
        "1.6.2",
        "1.6",
        b"v2 artifact",
        "unchanged-v2.jar",
    );

    let outcome = install::finish_with_expected(&database, pending_v2, FINGERPRINT, &expected_v1)
        .expect("publish over the unchanged v1 row");

    assert!(!outcome.already_installed);
    assert_eq!(outcome.version_code, 106_002);
    let stored = Store::open(&database)
        .expect("reopen database")
        .find_installed(PACKAGE)
        .expect("find row")
        .expect("v2 row exists");
    assert_eq!(stored.version_code, 106_002);
    assert_eq!(stored.version_name, "1.6.2");
    assert_eq!(
        stored.origin_index_url.as_deref(),
        Some("http://127.0.0.1:1/index.pb"),
        "update publish stamps the origin repository index URL"
    );
    assert_eq!(
        fs::read(&v2_final).expect("read v2 artifact"),
        b"v2 artifact"
    );
    assert!(!v1_final.exists(), "previous artifact survived the update");
    assert!(publish_leftovers(dir.path()).is_empty());
    assert!(staging_is_empty(dir.path()));
}

#[test]
fn a_removal_since_staging_refuses_the_stale_update() {
    let dir = test_dir("expected-removed");
    let database = store_with(dir.path(), FINGERPRINT, None);
    let (expected_v1, _v1_final) = seeded_v1(dir.path(), &database);
    let v2_final = dir.path().join("extensions/alpha-106002.jar");
    let pending_v2 = pending_for(
        dir.path(),
        &v2_final,
        106_002,
        "1.6.2",
        "1.6",
        b"v2 artifact",
        "removed-v2.jar",
    );
    Store::open(&database)
        .expect("reopen database")
        .remove_installed(PACKAGE)
        .expect("remove v1 row");

    let error = install::finish_with_expected(&database, pending_v2, FINGERPRINT, &expected_v1)
        .expect_err("update over a removed package is refused");

    assert!(
        matches!(&error, zxcp_ext::Error::InstallIo { detail } if detail.contains("changed during the update")),
        "{error:?}"
    );
    assert!(
        Store::open(&database)
            .expect("reopen database")
            .find_installed(PACKAGE)
            .expect("find row")
            .is_none(),
        "stale publish resurrected the removed package"
    );
    assert!(!v2_final.exists(), "stale publish left a v2 artifact");
    assert!(publish_leftovers(dir.path()).is_empty());
    assert!(staging_is_empty(dir.path()));
}

#[test]
fn a_racing_row_with_the_same_code_but_a_higher_library_version_is_refused() {
    let dir = test_dir("expected-higher-lib");
    let database = store_with(dir.path(), FINGERPRINT, None);
    let (expected_v1, _v1_final) = seeded_v1(dir.path(), &database);
    let shared_final = dir.path().join("extensions/alpha-106002.jar");
    let pending_v2 = pending_for(
        dir.path(),
        &shared_final,
        106_002,
        "1.6.2",
        "1.6",
        b"v2 artifact",
        "staged-v2-lib.jar",
    );
    let racing = pending_for(
        dir.path(),
        &shared_final,
        106_002,
        "1.6.2",
        "1.7",
        b"racing artifact",
        "racing-lib.jar",
    );
    install::finish(&database, racing, FINGERPRINT).expect("publish racing row");
    let committed = Store::open(&database)
        .expect("reopen database")
        .find_installed(PACKAGE)
        .expect("find row")
        .expect("racing row exists");

    let error = install::finish_with_expected(&database, pending_v2, FINGERPRINT, &expected_v1)
        .expect_err("stale publish over the higher-library row is refused");

    assert!(
        matches!(&error, zxcp_ext::Error::InstallIo { detail } if detail.contains("changed during the update")),
        "{error:?}"
    );
    let stored = Store::open(&database)
        .expect("reopen database")
        .find_installed(PACKAGE)
        .expect("find row")
        .expect("racing row survives");
    assert_eq!(stored, committed);
    assert_eq!(
        fs::read(&shared_final).expect("read racing artifact"),
        b"racing artifact",
        "stale publish overwrote the racing artifact"
    );
    assert!(publish_leftovers(dir.path()).is_empty());
    assert!(staging_is_empty(dir.path()));
}

#[test]
fn a_racing_row_with_the_same_version_and_library_is_a_no_op_success() {
    let dir = test_dir("expected-exact-noop");
    let database = store_with(dir.path(), FINGERPRINT, None);
    let (expected_v1, _v1_final) = seeded_v1(dir.path(), &database);
    let shared_final = dir.path().join("extensions/alpha-106002.jar");
    let pending_v2 = pending_for(
        dir.path(),
        &shared_final,
        106_002,
        "1.6.2",
        "1.6",
        b"v2 artifact",
        "staged-v2-exact.jar",
    );
    let racing = pending_for(
        dir.path(),
        &shared_final,
        106_002,
        "1.6.2",
        "1.6",
        b"racing artifact",
        "racing-exact.jar",
    );
    install::finish(&database, racing, FINGERPRINT).expect("publish racing row");
    let committed = Store::open(&database)
        .expect("reopen database")
        .find_installed(PACKAGE)
        .expect("find row")
        .expect("racing row exists");

    let outcome = install::finish_with_expected(&database, pending_v2, FINGERPRINT, &expected_v1)
        .expect("exact version and library match is a no-op success");

    assert!(outcome.already_installed);
    assert_eq!(outcome.version_code, 106_002);
    let stored = Store::open(&database)
        .expect("reopen database")
        .find_installed(PACKAGE)
        .expect("find row")
        .expect("racing row survives");
    assert_eq!(stored, committed);
    assert_eq!(
        fs::read(&shared_final).expect("read racing artifact"),
        b"racing artifact",
        "no-op publish replaced the racing artifact"
    );
    assert!(publish_leftovers(dir.path()).is_empty());
    assert!(staging_is_empty(dir.path()));
}

#[test]
fn a_failed_download_leaves_no_staging_file_and_no_installed_row() {
    let dir = test_dir("download-error");
    let (url, server) = serve_response("404 Not Found", b"missing".to_vec());
    let database = store_with(dir.path(), FINGERPRINT, Some(url));

    let error = install::prepare(dir.path(), &database, PACKAGE).expect_err("download is refused");
    server.join().expect("server thread");

    assert!(
        matches!(
            error,
            zxcp_ext::Error::Download { ref detail, .. } if detail.contains("404")
        ),
        "{error:?}"
    );
    let staging = dir.path().join("extensions/staging");
    assert!(
        fs::read_dir(staging)
            .expect("staging directory")
            .next()
            .is_none(),
        "staging file survived the failed download"
    );
    assert!(
        Store::open(&database)
            .expect("reopen database")
            .find_installed(PACKAGE)
            .expect("find row")
            .is_none()
    );
}

#[test]
fn publishing_over_an_existing_destination_replaces_it_without_a_marker() {
    let dir = test_dir("replace-destination");
    let (url, first_server) = serve_once(b"old artifact".to_vec());
    let database = store_with(dir.path(), FINGERPRINT, Some(url));
    let pending = match install::prepare(dir.path(), &database, PACKAGE).expect("stage artifact") {
        Preparation::Install(pending) => pending,
        Preparation::AlreadyInstalled(_) => panic!("unexpected no-op"),
    };
    let final_path = pending.final_path.clone();
    install::finish(&database, pending, FINGERPRINT).expect("publish first artifact");
    first_server.join().expect("server thread");

    let mut pending = manual_pending(dir.path(), &final_path, b"new artifact");
    "1.7".clone_into(&mut pending.extension.extension_lib);
    let outcome = install::finish(&database, pending, FINGERPRINT).expect("replace artifact");

    assert!(!outcome.already_installed);
    assert_eq!(
        fs::read(&outcome.jar_path).expect("read replaced artifact"),
        b"new artifact"
    );
    let leftovers: Vec<String> = fs::read_dir(final_path.parent().expect("extensions directory"))
        .expect("read extensions directory")
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.ends_with(".publish") || name.contains("backup"))
        .collect();
    assert!(leftovers.is_empty(), "publish leftovers: {leftovers:?}");
    let stored = Store::open(&database)
        .expect("reopen database")
        .find_installed(PACKAGE)
        .expect("find row")
        .expect("row exists");
    assert_eq!(stored.version_name, "1.6.2");
    assert_eq!(stored.jar_path, outcome.jar_path);
}

#[test]
fn discarding_a_pending_install_removes_the_staging_file() {
    let dir = test_dir("discard");
    let (url, server) = serve_once(b"temporary artifact".to_vec());
    let database = store_with(dir.path(), FINGERPRINT, Some(url));
    let pending = match install::prepare(dir.path(), &database, "dev.example.alpha")
        .expect("stage artifact")
    {
        Preparation::Install(pending) => pending,
        Preparation::AlreadyInstalled(_) => panic!("unexpected no-op"),
    };
    let staging = pending.staging_path.clone();

    install::discard(&pending);
    server.join().expect("server thread");

    assert!(!staging.exists(), "staging file survived a failure");
    assert!(
        Store::open(&database)
            .expect("reopen database")
            .find_installed("dev.example.alpha")
            .expect("find row")
            .is_none()
    );
}
