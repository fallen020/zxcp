// SPDX-License-Identifier: GPL-3.0-or-later

//! Managed runtime installation observed through the public API with mocked asset responses.

use std::{
    fmt::Write as _,
    io::{Cursor, Write},
    sync::Mutex,
};

use serde_json::json;
use sha2::{Digest, Sha256};
use tempfile::TempDir;
use zxcp_bridge::{
    AssetFetcher, AssetQuery, JreError, asset_query, install_jre, list_jre, managed_java_path,
    read_manifest, remove_jre,
};

type FetchHandler = Box<dyn Fn(&str) -> Result<Vec<u8>, JreError> + Send + Sync>;

struct MockFetcher {
    handler: FetchHandler,
    requested: Mutex<Vec<String>>,
}

impl MockFetcher {
    fn new(handler: FetchHandler) -> Self {
        Self {
            handler,
            requested: Mutex::new(Vec::new()),
        }
    }

    fn requested(&self) -> Vec<String> {
        self.requested.lock().expect("request log").clone()
    }
}

impl AssetFetcher for MockFetcher {
    fn fetch(&self, url: &str) -> Result<Vec<u8>, JreError> {
        self.requested
            .lock()
            .expect("request log")
            .push(url.to_owned());
        (self.handler)(url)
    }
}

fn release_response(version: &str, link: &str, checksum: &str, os: &str, arch: &str) -> Vec<u8> {
    serde_json::to_vec(&json!([{
        "release_name": version,
        "binary": {
            "os": os,
            "architecture": arch,
            "image_type": "jre",
            "jvm_impl": "hotspot",
            "vendor": "eclipse",
            "package": { "link": link, "checksum": checksum },
        },
    }]))
    .expect("serialize release response")
}

fn tarball(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    {
        let mut builder = tar::Builder::new(&mut encoder);
        for (name, bytes) in entries {
            let mut header = tar::Header::new_gnu();
            header.set_size(bytes.len() as u64);
            header.set_mode(0o755);
            let name_bytes = name.as_bytes();
            header.as_mut_bytes()[..name_bytes.len()].copy_from_slice(name_bytes);
            header.set_cksum();
            builder
                .append(&header, Cursor::new(bytes))
                .expect("append tar entry");
        }
        builder.finish().expect("finish tar archive");
    }
    encoder.finish().expect("finish gzip stream")
}

fn zip_archive(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
    for (name, bytes) in entries {
        writer
            .start_file(*name, zip::write::SimpleFileOptions::default())
            .expect("start zip entry");
        writer.write_all(bytes).expect("write zip entry");
    }
    writer.finish().expect("finish zip archive").into_inner()
}

fn checksum(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut encoded = String::with_capacity(digest.len() * 2);
    for byte in &digest {
        let _ = write!(encoded, "{byte:02x}");
    }
    encoded
}

fn host_response(version: &str, link: &str, checksum_value: &str) -> Vec<u8> {
    let query = zxcp_bridge::host_asset_query().expect("host query");
    release_response(version, link, checksum_value, query.os, query.arch)
}

fn install_fetcher(archive: &[u8], checksum_value: &str) -> MockFetcher {
    let archive = archive.to_vec();
    let link = "https://assets.example/runtime.tar.gz".to_owned();
    let response = host_response("jdk-21.0.13+11", &link, checksum_value);
    MockFetcher::new(Box::new(move |url| {
        if url == link {
            Ok(archive.clone())
        } else {
            Ok(response.clone())
        }
    }))
}

fn versioned_fetcher(version: &str, archive: &[u8], checksum_value: &str) -> MockFetcher {
    let archive = archive.to_vec();
    let link = format!("https://assets.example/{version}.tar.gz");
    let query = zxcp_bridge::host_asset_query().expect("host query");
    let response = release_response(version, &link, checksum_value, query.os, query.arch);
    MockFetcher::new(Box::new(move |url| {
        if url == link {
            Ok(archive.clone())
        } else {
            Ok(response.clone())
        }
    }))
}

fn archive_link_fetcher(link: &str, archive: &[u8]) -> MockFetcher {
    let archive = archive.to_vec();
    let link = link.to_owned();
    let response = host_response("jdk-21.0.13+11", &link, &checksum(&archive));
    MockFetcher::new(Box::new(move |url| {
        if url == link {
            Ok(archive.clone())
        } else {
            Ok(response.clone())
        }
    }))
}

fn jre_entries() -> Vec<(&'static str, &'static [u8])> {
    let name = if cfg!(windows) {
        "jdk-21.0.13+11-jre/bin/java.exe"
    } else {
        "jdk-21.0.13+11-jre/bin/java"
    };
    vec![(name, b"java executable")]
}

#[test]
fn asset_query_supports_all_six_targets() {
    let targets = [
        ("linux", "x86_64", "linux", "x64"),
        ("linux", "aarch64", "linux", "aarch64"),
        ("macos", "x86_64", "mac", "x64"),
        ("macos", "aarch64", "mac", "aarch64"),
        ("windows", "x86_64", "windows", "x64"),
        ("windows", "aarch64", "windows", "aarch64"),
    ];
    for (os, arch, expected_os, expected_arch) in targets {
        let query = asset_query(os, arch).expect("supported target");
        assert_eq!(
            query,
            AssetQuery {
                os: expected_os,
                arch: expected_arch,
                url: format!(
                    "https://api.adoptium.net/v3/assets/latest/21/hotspot?architecture={expected_arch}&image_type=jre&os={expected_os}&vendor=eclipse"
                ),
            }
        );
    }
}

#[test]
fn an_asset_link_with_a_query_and_fragment_is_installed() {
    let data_dir = TempDir::new().expect("data directory");
    let archive = tarball(&jre_entries());
    let link = "https://assets.example/runtime.tar.gz?token=1#checksum";
    let response = host_response("jdk-21.0.13+11", link, &checksum(&archive));
    let fetcher = MockFetcher::new(Box::new(move |url| {
        if url == link {
            Ok(archive.clone())
        } else {
            Ok(response.clone())
        }
    }));

    let installed = install_jre(data_dir.path(), &fetcher).expect("install runtime");

    assert_eq!(installed.version, "jdk-21.0.13+11");
}

#[test]
fn a_leading_dot_tar_gz_asset_name_is_installed() {
    let data_dir = TempDir::new().expect("data directory");
    let archive = tarball(&jre_entries());
    let fetcher = archive_link_fetcher("https://assets.example/.tar.gz", &archive);

    let installed = install_jre(data_dir.path(), &fetcher).expect("install runtime");

    assert_eq!(installed.version, "jdk-21.0.13+11");
}

#[test]
fn a_leading_dot_zip_asset_name_is_installed() {
    let data_dir = TempDir::new().expect("data directory");
    let archive = zip_archive(&jre_entries());
    let fetcher = archive_link_fetcher("https://assets.example/.zip", &archive);

    let installed = install_jre(data_dir.path(), &fetcher).expect("install runtime");

    assert_eq!(installed.version, "jdk-21.0.13+11");
}

#[test]
fn unsupported_target_is_rejected() {
    assert!(matches!(
        asset_query("plan9", "x86_64"),
        Err(JreError::UnsupportedTarget(_))
    ));
}

#[test]
fn install_fetches_verifies_and_records_the_runtime() {
    let data_dir = TempDir::new().expect("data directory");
    let archive = tarball(&jre_entries());
    let fetcher = install_fetcher(&archive, &checksum(&archive));

    let installed = install_jre(data_dir.path(), &fetcher).expect("install runtime");

    assert_eq!(installed.version, "jdk-21.0.13+11");
    assert_eq!(
        read_manifest(data_dir.path()).expect("read manifest"),
        Some(installed.clone())
    );
    assert_eq!(
        std::fs::read(managed_java_path(data_dir.path()).expect("managed java"))
            .expect("read java"),
        b"java executable"
    );
    assert!(fetcher.requested()[0].contains("/assets/latest/21/hotspot?"));
    assert_eq!(
        fetcher.requested()[1],
        "https://assets.example/runtime.tar.gz"
    );
}

#[test]
fn checksum_mismatch_aborts_without_a_partial_download() {
    let data_dir = TempDir::new().expect("data directory");
    let archive = tarball(&jre_entries());
    let fetcher = install_fetcher(&archive, &"0".repeat(64));

    let error = install_jre(data_dir.path(), &fetcher).expect_err("bad checksum is refused");

    assert!(matches!(error, JreError::ChecksumMismatch { .. }));
    assert_eq!(read_manifest(data_dir.path()).expect("read manifest"), None);
    let entries: Vec<String> = match std::fs::read_dir(data_dir.path().join("jre")) {
        Ok(entries) => entries
            .map(|entry| {
                entry
                    .expect("entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(error) => panic!("cannot read runtime directory: {error}"),
    };
    assert!(
        entries.is_empty(),
        "leftovers in runtime directory: {entries:?}"
    );
    assert_eq!(
        fetcher.requested().len(),
        2,
        "metadata and archive were fetched"
    );
}

#[test]
fn checksum_is_verified_before_extracting_an_unsafe_archive() {
    let data_dir = TempDir::new().expect("data directory");
    let archive = tarball(&[
        ("jdk-21-jre/bin/java", b"java"),
        ("jdk-21-jre/../../escape.txt", b"escaped"),
    ]);
    let wrong_checksum = "0".repeat(64);
    let fetcher = install_fetcher(&archive, &wrong_checksum);

    let error = install_jre(data_dir.path(), &fetcher).expect_err("checksum is checked first");

    assert!(matches!(error, JreError::ChecksumMismatch { .. }));
    assert!(!data_dir.path().join("escape.txt").exists());
}

#[test]
fn traversal_entry_cannot_escape_the_extraction_directory() {
    let data_dir = TempDir::new().expect("data directory");
    let archive = tarball(&[
        ("jdk-21-jre/bin/java", b"java"),
        ("jdk-21-jre/../../escape.txt", b"escaped"),
    ]);
    let archive_checksum = checksum(&archive);
    let fetcher = install_fetcher(&archive, &archive_checksum);

    let error = install_jre(data_dir.path(), &fetcher).expect_err("traversal is refused");

    assert!(matches!(error, JreError::UnsafeEntry(_)));
    assert!(!data_dir.path().join("escape.txt").exists());
    assert!(
        read_manifest(data_dir.path())
            .expect("read manifest")
            .is_none()
    );
    let entries: Vec<String> = std::fs::read_dir(data_dir.path().join("jre"))
        .expect("jre directory")
        .map(|entry| {
            entry
                .expect("entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    assert!(
        entries.is_empty(),
        "staging directory was left behind: {entries:?}"
    );
}

#[test]
fn truncated_archive_leaves_no_usable_runtime() {
    let data_dir = TempDir::new().expect("data directory");
    let mut archive = tarball(&[
        ("jdk-21-jre/bin/java", b"java executable"),
        ("jdk-21-jre/lib/modules", b"module data"),
    ]);
    archive.truncate(archive.len() / 2);
    let archive_checksum = checksum(&archive);
    let fetcher = install_fetcher(&archive, &archive_checksum);

    let error = install_jre(data_dir.path(), &fetcher).expect_err("truncated archive is refused");

    assert!(matches!(error, JreError::Archive(_)));
    assert!(
        read_manifest(data_dir.path())
            .expect("read manifest")
            .is_none()
    );
    let entries: Vec<String> = std::fs::read_dir(data_dir.path().join("jre"))
        .expect("jre directory")
        .map(|entry| {
            entry
                .expect("entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    assert!(
        entries.is_empty(),
        "partial runtime was left behind: {entries:?}"
    );
}

#[test]
fn archive_without_java_leaves_no_installed_runtime() {
    let data_dir = TempDir::new().expect("data directory");
    let archive = tarball(&[("jdk-21-jre/README", b"notes")]);
    let archive_checksum = checksum(&archive);
    let fetcher = install_fetcher(&archive, &archive_checksum);

    let error = install_jre(data_dir.path(), &fetcher).expect_err("no java executable");

    assert!(matches!(error, JreError::MissingJava));
    assert!(
        read_manifest(data_dir.path())
            .expect("read manifest")
            .is_none()
    );
    assert!(!data_dir.path().join("jre/jdk-21.0.13_11").exists());
}

#[test]
fn zip_archive_is_extracted_and_recorded() {
    let data_dir = TempDir::new().expect("data directory");
    let archive = zip_archive(&[
        ("jdk-21-jre/bin/java", b"java executable"),
        ("jdk-21-jre/bin/java.exe", b"java executable"),
    ]);
    let archive_checksum = checksum(&archive);
    let link = "https://assets.example/runtime.zip".to_owned();
    let query = zxcp_bridge::host_asset_query().expect("host query");
    let response = release_response(
        "jdk-21.0.13+11",
        &link,
        &archive_checksum,
        query.os,
        query.arch,
    );
    let fetcher = MockFetcher::new(Box::new(move |url| {
        if url == link {
            Ok(archive.clone())
        } else {
            Ok(response.clone())
        }
    }));

    let installed = install_jre(data_dir.path(), &fetcher).expect("install zip runtime");

    assert_eq!(installed.version, "jdk-21.0.13+11");
    assert!(
        managed_java_path(data_dir.path())
            .expect("managed java")
            .is_file()
    );
}

#[test]
fn zip_traversal_entry_is_rejected() {
    let data_dir = TempDir::new().expect("data directory");
    let archive = zip_archive(&[
        ("jdk-21-jre/bin/java", b"java"),
        ("../../escape.txt", b"escaped"),
    ]);
    let archive_checksum = checksum(&archive);
    let link = "https://assets.example/runtime.zip".to_owned();
    let query = zxcp_bridge::host_asset_query().expect("host query");
    let response = release_response(
        "jdk-21.0.13+11",
        &link,
        &archive_checksum,
        query.os,
        query.arch,
    );
    let fetcher = MockFetcher::new(Box::new(move |url| {
        if url == link {
            Ok(archive.clone())
        } else {
            Ok(response.clone())
        }
    }));

    let error = install_jre(data_dir.path(), &fetcher).expect_err("unsafe zip is refused");

    assert!(matches!(error, JreError::UnsafeEntry(_)));
    assert!(!data_dir.path().join("escape.txt").exists());
}

#[test]
fn empty_asset_response_is_rejected() {
    let data_dir = TempDir::new().expect("data directory");
    let fetcher = MockFetcher::new(Box::new(|_| Ok(b"[]".to_vec())));

    assert!(matches!(
        install_jre(data_dir.path(), &fetcher),
        Err(JreError::NoAsset)
    ));
}

#[test]
fn non_hex_checksum_is_rejected_before_download() {
    let data_dir = TempDir::new().expect("data directory");
    let response = host_response(
        "jdk-21.0.13+11",
        "https://assets.example/runtime.tar.gz",
        "sha256:deadbeef",
    );
    let fetcher = MockFetcher::new(Box::new(move |_| Ok(response.clone())));

    let error = install_jre(data_dir.path(), &fetcher).expect_err("bad checksum format");

    assert!(matches!(error, JreError::InvalidChecksum(_)));
    assert_eq!(fetcher.requested().len(), 1, "no archive download");
}

#[test]
fn list_reports_no_runtime_before_install() {
    let data_dir = TempDir::new().expect("data directory");
    assert_eq!(list_jre(data_dir.path()).expect("list runtimes"), None);
}

#[test]
fn list_reports_the_installed_runtime() {
    let data_dir = TempDir::new().expect("data directory");
    let archive = tarball(&jre_entries());
    let fetcher = install_fetcher(&archive, &checksum(&archive));
    let installed = install_jre(data_dir.path(), &fetcher).expect("install runtime");

    assert_eq!(
        list_jre(data_dir.path()).expect("list runtimes"),
        Some(installed)
    );
}

#[test]
fn remove_deletes_the_runtime_and_its_manifest() {
    let data_dir = TempDir::new().expect("data directory");
    let archive = tarball(&jre_entries());
    let fetcher = install_fetcher(&archive, &checksum(&archive));
    let installed = install_jre(data_dir.path(), &fetcher).expect("install runtime");

    assert!(remove_jre(data_dir.path()).expect("remove runtime"));
    assert_eq!(list_jre(data_dir.path()).expect("list runtimes"), None);
    assert!(
        !data_dir
            .path()
            .join("jre")
            .join(installed.directory)
            .exists()
    );
}

#[test]
fn remove_is_idempotent() {
    let data_dir = TempDir::new().expect("data directory");
    assert!(!remove_jre(data_dir.path()).expect("remove without install"));
}

#[test]
fn malformed_manifest_is_reported() {
    let data_dir = TempDir::new().expect("data directory");
    let jre_dir = data_dir.path().join("jre");
    std::fs::create_dir_all(&jre_dir).expect("create jre directory");
    std::fs::write(jre_dir.join("manifest.json"), b"not json").expect("write manifest");

    assert!(matches!(
        read_manifest(data_dir.path()),
        Err(JreError::Manifest(_))
    ));
}

#[test]
fn manifest_with_an_unsafe_directory_is_rejected() {
    let data_dir = TempDir::new().expect("data directory");
    let jre_dir = data_dir.path().join("jre");
    std::fs::create_dir_all(&jre_dir).expect("create jre directory");
    let manifest = json!({
        "version": "jdk-21.0.13+11",
        "directory": "../outside",
        "os": "linux",
        "arch": "x64",
    });
    std::fs::write(
        jre_dir.join("manifest.json"),
        serde_json::to_vec(&manifest).expect("serialize manifest"),
    )
    .expect("write manifest");

    assert!(matches!(
        read_manifest(data_dir.path()),
        Err(JreError::Manifest(_))
    ));
    assert!(managed_java_path(data_dir.path()).is_none());
}

#[test]
fn host_query_uses_the_running_platform() {
    let query = zxcp_bridge::host_asset_query().expect("host is supported");
    assert!(query.url.contains("/21/hotspot"));
    assert_eq!(query.os, expected_host_os());
    assert_eq!(query.arch, expected_host_arch());
}

fn expected_host_os() -> &'static str {
    match std::env::consts::OS {
        "linux" => "linux",
        "macos" => "mac",
        "windows" => "windows",
        other => panic!("unexpected host os: {other}"),
    }
}

fn expected_host_arch() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "aarch64",
        other => panic!("unexpected host arch: {other}"),
    }
}

#[test]
fn nested_contents_home_layout_is_installed() {
    let data_dir = TempDir::new().expect("data directory");
    let java = if cfg!(windows) {
        "jdk-21-jre/Contents/Home/bin/java.exe"
    } else {
        "jdk-21-jre/Contents/Home/bin/java"
    };
    let archive = tarball(&[(java, b"java executable")]);
    let fetcher = install_fetcher(&archive, &checksum(&archive));

    let installed = install_jre(data_dir.path(), &fetcher).expect("install nested runtime");

    assert_eq!(installed.version, "jdk-21.0.13+11");
    assert_eq!(
        std::fs::read(managed_java_path(data_dir.path()).expect("managed java"))
            .expect("read java"),
        b"java executable"
    );
}

#[test]
fn stale_stage_directory_does_not_block_a_later_install() {
    let data_dir = TempDir::new().expect("data directory");
    let root = data_dir.path().join("jre");
    std::fs::create_dir_all(&root).expect("create runtime directory");
    std::fs::create_dir(root.join(".stage-0")).expect("leave stale stage");
    let archive = tarball(&jre_entries());
    let fetcher = install_fetcher(&archive, &checksum(&archive));

    let installed = install_jre(data_dir.path(), &fetcher).expect("install after stale stage");

    assert!(
        managed_java_path(data_dir.path())
            .expect("managed java")
            .is_file()
    );
    assert_eq!(list_jre(data_dir.path()).expect("list"), Some(installed));
}

#[test]
fn installing_a_new_version_replaces_the_manifest_and_previous_copy() {
    let data_dir = TempDir::new().expect("data directory");
    let java_12 = if cfg!(windows) {
        "jdk-21.0.12-jre/bin/java.exe"
    } else {
        "jdk-21.0.12-jre/bin/java"
    };
    let java_13 = if cfg!(windows) {
        "jdk-21.0.13-jre/bin/java.exe"
    } else {
        "jdk-21.0.13-jre/bin/java"
    };
    let first = tarball(&[(java_12, b"first")]);
    let first_fetcher = versioned_fetcher("jdk-21.0.12+1", &first, &checksum(&first));
    install_jre(data_dir.path(), &first_fetcher).expect("install first version");
    let second = tarball(&[(java_13, b"second")]);
    let second_fetcher = versioned_fetcher("jdk-21.0.13+11", &second, &checksum(&second));

    let installed = install_jre(data_dir.path(), &second_fetcher).expect("install second version");

    assert_eq!(installed.version, "jdk-21.0.13+11");
    assert_eq!(
        list_jre(data_dir.path())
            .expect("list")
            .expect("record")
            .version,
        "jdk-21.0.13+11"
    );
    assert!(!data_dir.path().join("jre/jdk-21.0.12_1").exists());
    let leftovers: Vec<String> = std::fs::read_dir(data_dir.path().join("jre"))
        .expect("runtime directory")
        .map(|entry| {
            entry
                .expect("entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .filter(|name| name.starts_with(".previous-") || name.starts_with(".download-"))
        .collect();
    assert!(leftovers.is_empty(), "leftovers: {leftovers:?}");
}

#[test]
fn successful_install_leaves_no_download_file() {
    let data_dir = TempDir::new().expect("data directory");
    let archive = tarball(&jre_entries());
    let fetcher = install_fetcher(&archive, &checksum(&archive));

    install_jre(data_dir.path(), &fetcher).expect("install runtime");

    let leftovers: Vec<String> = std::fs::read_dir(data_dir.path().join("jre"))
        .expect("runtime directory")
        .map(|entry| {
            entry
                .expect("entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .filter(|name| name.starts_with(".download-") || name.starts_with(".stage-"))
        .collect();
    assert!(leftovers.is_empty(), "leftovers: {leftovers:?}");
}
