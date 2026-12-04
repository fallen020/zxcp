// SPDX-License-Identifier: GPL-3.0-or-later

//! Installation and bookkeeping for a runtime managed by the CLI.
//!
//! An asset is kept in memory, checked against the published SHA-256 digest, and extracted into a
//! unique temporary directory. Only a complete extraction is renamed into place.

use std::{
    fmt::Write as _,
    fs::{self, File},
    io::Cursor,
    path::{Component, Path, PathBuf},
    sync::{
        LazyLock,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::java::java_executable_name;

/// Directory inside the data directory that holds managed runtimes.
pub const JRE_DIR: &str = "jre";
/// Name of the manifest that records the installed runtime.
pub const MANIFEST_FILE: &str = "manifest.json";

const ASSET_ENDPOINT: &str = "https://api.adoptium.net/v3/assets/latest/21/hotspot";
const MAX_ASSET_BYTES: u64 = 512 * 1024 * 1024;
const READ_TIMEOUT: Duration = Duration::from_secs(30);

/// A managed runtime recorded in the data directory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManagedJre {
    /// The version name published with the asset.
    pub version: String,
    /// The installed directory name, relative to the runtime directory.
    pub directory: String,
    /// The target operating system.
    pub os: String,
    /// The target architecture.
    pub arch: String,
}

/// A query against the release asset endpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssetQuery {
    /// The endpoint's operating system value.
    pub os: &'static str,
    /// The endpoint's architecture value.
    pub arch: &'static str,
    /// The complete request URL.
    pub url: String,
}

/// Fetches bytes from a URL. This is the only network boundary in runtime management.
pub trait AssetFetcher {
    /// Downloads `url` into memory.
    ///
    /// # Errors
    ///
    /// Returns an error when the request or response body fails.
    fn fetch(&self, url: &str) -> Result<Vec<u8>, JreError>;
}

/// A fetcher backed by a blocking HTTP client with a per-read timeout.
pub struct HttpFetcher;

static ASSET_AGENT: LazyLock<ureq::Agent> = LazyLock::new(|| build_agent(READ_TIMEOUT));

impl AssetFetcher for HttpFetcher {
    fn fetch(&self, url: &str) -> Result<Vec<u8>, JreError> {
        fetch_bytes(&ASSET_AGENT, url)
    }
}

fn build_agent(timeout: Duration) -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_per_read(Some(timeout))
        .build()
        .into()
}

fn fetch_bytes(agent: &ureq::Agent, url: &str) -> Result<Vec<u8>, JreError> {
    let mut response = agent
        .get(url)
        .call()
        .map_err(|error| JreError::Fetch(format!("{url}: {error}")))?;
    response
        .body_mut()
        .with_config()
        .limit(MAX_ASSET_BYTES)
        .read_to_vec()
        .map_err(|error| JreError::Fetch(format!("{url}: {error}")))
}

/// A failure to install, inspect, or remove a managed runtime.
#[derive(Debug, thiserror::Error)]
pub enum JreError {
    /// A filesystem operation failed.
    #[error("runtime filesystem error: {0}")]
    Io(String),
    /// The manifest could not be read or is malformed.
    #[error("runtime manifest error: {0}")]
    Manifest(String),
    /// The host operating system or architecture is not supported.
    #[error("unsupported runtime target: {0}")]
    UnsupportedTarget(String),
    /// A network request failed.
    #[error("runtime download failed: {0}")]
    Fetch(String),
    /// The asset response could not be interpreted.
    #[error("invalid asset response: {0}")]
    InvalidResponse(String),
    /// No asset matched the requested target.
    #[error("no matching runtime asset was published")]
    NoAsset,
    /// The published checksum is not a hex SHA-256 digest.
    #[error("invalid published checksum: {0}")]
    InvalidChecksum(String),
    /// The downloaded bytes did not match the published checksum.
    #[error("checksum mismatch: expected {expected}, got {actual}")]
    ChecksumMismatch {
        /// The digest published with the asset.
        expected: String,
        /// The digest of the downloaded bytes.
        actual: String,
    },
    /// The archive could not be read or extracted.
    #[error("runtime archive error: {0}")]
    Archive(String),
    /// An archive entry would write outside the extraction directory.
    #[error("unsafe archive entry: {0}")]
    UnsafeEntry(String),
    /// The archive did not contain a Java executable.
    #[error("runtime archive contains no java executable")]
    MissingJava,
}

#[derive(Debug, Deserialize)]
struct Release {
    release_name: String,
    binary: Binary,
}

#[derive(Debug, Deserialize)]
struct Binary {
    os: String,
    architecture: String,
    image_type: String,
    package: Package,
}

#[derive(Debug, Deserialize)]
struct Package {
    link: String,
    checksum: String,
}

struct Asset {
    version: String,
    link: String,
    checksum: String,
}

struct RuntimeLayout {
    root: PathBuf,
    java: PathBuf,
}

#[derive(Debug, Clone, Copy)]
enum ArchiveKind {
    TarGz,
    Zip,
}

/// Builds the asset query for a platform.
///
/// # Errors
///
/// Returns [`JreError::UnsupportedTarget`] for an unknown OS or architecture.
pub fn asset_query(os: &str, arch: &str) -> Result<AssetQuery, JreError> {
    let os: &'static str = match os {
        "linux" => "linux",
        "macos" => "mac",
        "windows" => "windows",
        other => return Err(JreError::UnsupportedTarget(format!("os {other}"))),
    };
    let arch = match arch {
        "x86_64" => "x64",
        "aarch64" => "aarch64",
        other => return Err(JreError::UnsupportedTarget(format!("architecture {other}"))),
    };
    Ok(AssetQuery {
        os,
        arch,
        url: format!("{ASSET_ENDPOINT}?architecture={arch}&image_type=jre&os={os}&vendor=eclipse"),
    })
}

/// Builds the asset query for the running platform.
///
/// # Errors
///
/// Returns [`JreError::UnsupportedTarget`] for an unsupported host.
pub fn host_asset_query() -> Result<AssetQuery, JreError> {
    asset_query(std::env::consts::OS, std::env::consts::ARCH)
}

/// Downloads, verifies, and installs a runtime into `data_dir`.
///
/// # Errors
///
/// Returns a [`JreError`] for a failed request, bad checksum, unsafe archive, or filesystem error.
pub fn install_jre(data_dir: &Path, fetcher: &dyn AssetFetcher) -> Result<ManagedJre, JreError> {
    install_jre_inner(data_dir, fetcher, &write_manifest)
}

type ManifestWriter = dyn Fn(&Path, &ManagedJre) -> Result<(), JreError>;

fn install_jre_inner(
    data_dir: &Path,
    fetcher: &dyn AssetFetcher,
    write: &ManifestWriter,
) -> Result<ManagedJre, JreError> {
    let query = host_asset_query()?;
    let response = fetcher.fetch(&query.url)?;
    let asset = select_asset(&response, &query)?;
    let expected_checksum = normalize_checksum(&asset.checksum)?;

    let archive = fetcher.fetch(&asset.link)?;
    let actual_checksum = hex_digest(&Sha256::digest(&archive));
    if actual_checksum != expected_checksum {
        return Err(JreError::ChecksumMismatch {
            expected: expected_checksum,
            actual: actual_checksum,
        });
    }

    let root = data_dir.join(JRE_DIR);
    fs::create_dir_all(&root)
        .map_err(|error| JreError::Io(format!("{}: {error}", root.display())))?;
    let prior = read_manifest(data_dir).ok().flatten();

    let kind = archive_kind(&asset.link)?;
    let token = unique_token();
    let mut staging = Cleanup::dir(root.join(format!(".stage-{token}")));
    fs::create_dir(&staging.path)
        .map_err(|error| JreError::Io(format!("{}: {error}", staging.path.display())))?;
    extract_archive(kind, &archive, &staging.path)?;
    let RuntimeLayout {
        root: runtime_root,
        java,
    } = find_runtime(&staging.path).ok_or(JreError::MissingJava)?;
    tracing::debug!(java = %java.display(), "prepared managed runtime");

    let directory = directory_name(&asset.version);
    let target = root.join(&directory);
    let previous = if target.exists() {
        Some(root.join(format!(".previous-{token}")))
    } else {
        None
    };
    if let Some(previous) = &previous {
        fs::rename(&target, previous).map_err(|error| {
            JreError::Io(format!("cannot set aside {}: {error}", target.display()))
        })?;
    }
    if let Err(error) = fs::rename(&runtime_root, &target) {
        if let Some(previous) = &previous {
            let _ = fs::rename(previous, &target);
        }
        return Err(JreError::Io(format!(
            "cannot publish {}: {error}",
            target.display()
        )));
    }
    if runtime_root == staging.path {
        staging.disarm();
    }

    let installed = ManagedJre {
        version: asset.version,
        directory,
        os: query.os.to_owned(),
        arch: query.arch.to_owned(),
    };
    if let Err(error) = write(&root, &installed) {
        let failed = root.join(format!(".failed-{token}"));
        let _ = fs::rename(&target, &failed);
        if let Some(previous) = &previous {
            fs::rename(previous, &target).map_err(|restore| {
                JreError::Io(format!(
                    "manifest publish failed ({error}); cannot restore the earlier runtime: {restore}"
                ))
            })?;
        }
        let _ = fs::remove_dir_all(&failed);
        return Err(error);
    }
    if let Some(previous) = previous {
        let _ = fs::remove_dir_all(previous);
    }
    if let Some(prior) = prior
        && prior.directory != installed.directory
    {
        let _ = fs::remove_dir_all(root.join(prior.directory));
    }
    Ok(installed)
}

/// Lists the recorded runtime, if any.
///
/// # Errors
///
/// Returns [`JreError::Manifest`] when a manifest exists but cannot be parsed.
pub fn list_jre(data_dir: &Path) -> Result<Option<ManagedJre>, JreError> {
    read_manifest(data_dir)
}

/// Removes the recorded runtime and its manifest.
///
/// Returns `false` when no runtime was recorded.
///
/// # Errors
///
/// Returns a [`JreError`] when the runtime or manifest cannot be removed.
pub fn remove_jre(data_dir: &Path) -> Result<bool, JreError> {
    let Some(manifest) = read_manifest(data_dir)? else {
        return Ok(false);
    };
    let root = data_dir.join(JRE_DIR);
    match fs::remove_dir_all(root.join(&manifest.directory)) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(JreError::Io(format!(
                "{}: {error}",
                root.join(&manifest.directory).display()
            )));
        }
    }
    fs::remove_file(root.join(MANIFEST_FILE)).map_err(|error| {
        JreError::Io(format!("{}: {error}", root.join(MANIFEST_FILE).display()))
    })?;
    Ok(true)
}

/// Reads the manifest, returning `None` when no runtime is recorded.
///
/// # Errors
///
/// Returns [`JreError::Manifest`] when a manifest exists but cannot be parsed.
pub fn read_manifest(data_dir: &Path) -> Result<Option<ManagedJre>, JreError> {
    let path = data_dir.join(JRE_DIR).join(MANIFEST_FILE);
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(JreError::Manifest(format!("{}: {error}", path.display()))),
    };
    let manifest: ManagedJre = serde_json::from_slice(&bytes)
        .map_err(|error| JreError::Manifest(format!("{}: {error}", path.display())))?;
    if manifest.directory.is_empty()
        || Path::new(&manifest.directory).components().count() != 1
        || manifest.directory.starts_with('.')
    {
        return Err(JreError::Manifest(format!(
            "{}: invalid directory name",
            path.display()
        )));
    }
    Ok(Some(manifest))
}

/// Returns the Java executable of the managed runtime, if one is recorded.
#[must_use]
pub fn managed_java_path(data_dir: &Path) -> Option<PathBuf> {
    let manifest = read_manifest(data_dir).ok()??;
    let executable = java_executable_name();
    Some(
        data_dir
            .join(JRE_DIR)
            .join(manifest.directory)
            .join("bin")
            .join(executable),
    )
}

fn select_asset(response: &[u8], query: &AssetQuery) -> Result<Asset, JreError> {
    let releases: Vec<Release> = serde_json::from_slice(response)
        .map_err(|error| JreError::InvalidResponse(error.to_string()))?;
    let release = releases.into_iter().find(|release| {
        release.binary.os == query.os
            && release.binary.architecture == query.arch
            && release.binary.image_type == "jre"
    });
    let Some(release) = release else {
        return Err(JreError::NoAsset);
    };
    if release.binary.package.link.is_empty() || release.binary.package.checksum.is_empty() {
        return Err(JreError::InvalidResponse(
            "asset has no download link or checksum".to_owned(),
        ));
    }
    Ok(Asset {
        version: release.release_name,
        link: release.binary.package.link,
        checksum: release.binary.package.checksum,
    })
}

fn hex_digest(bytes: &[u8]) -> String {
    let mut encoded = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(encoded, "{byte:02x}");
    }
    encoded
}

fn normalize_checksum(checksum: &str) -> Result<String, JreError> {
    if checksum.len() != 64 || !checksum.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(JreError::InvalidChecksum(checksum.to_owned()));
    }
    Ok(checksum.to_ascii_lowercase())
}

fn archive_kind(link: &str) -> Result<ArchiveKind, JreError> {
    let path = link.split(['?', '#']).next().unwrap_or(link);
    let file = Path::new(path);
    let file_name = file.file_name().and_then(|name| name.to_str());
    let tar_gz = file_name == Some(".tar.gz")
        || (file.extension().is_some_and(|extension| extension == "gz")
            && file
                .file_stem()
                .is_some_and(|stem| Path::new(stem).extension().is_some_and(|ext| ext == "tar")));
    if tar_gz {
        Ok(ArchiveKind::TarGz)
    } else if file_name == Some(".zip")
        || file.extension().is_some_and(|extension| extension == "zip")
    {
        Ok(ArchiveKind::Zip)
    } else {
        Err(JreError::Archive(format!(
            "unsupported archive link: {link}"
        )))
    }
}

fn extract_archive(kind: ArchiveKind, bytes: &[u8], stage: &Path) -> Result<(), JreError> {
    match kind {
        ArchiveKind::TarGz => {
            let decoder = flate2::read::GzDecoder::new(bytes);
            let mut archive = tar::Archive::new(decoder);
            let entries = archive
                .entries()
                .map_err(|error| JreError::Archive(error.to_string()))?;
            for entry in entries {
                let mut entry = entry.map_err(|error| JreError::Archive(error.to_string()))?;
                let path = entry
                    .path()
                    .map_err(|error| JreError::Archive(error.to_string()))?
                    .into_owned();
                guard_path(&path)?;
                if let Some(link) = entry
                    .link_name()
                    .map_err(|error| JreError::Archive(error.to_string()))?
                {
                    guard_path(&link)?;
                }
                let unpacked = entry
                    .unpack_in(stage)
                    .map_err(|error| JreError::Archive(error.to_string()))?;
                if !unpacked {
                    return Err(JreError::UnsafeEntry(path.display().to_string()));
                }
            }
        }
        ArchiveKind::Zip => {
            let mut archive = zip::ZipArchive::new(Cursor::new(bytes))
                .map_err(|error| JreError::Archive(error.to_string()))?;
            for index in 0..archive.len() {
                let mut entry = archive
                    .by_index(index)
                    .map_err(|error| JreError::Archive(error.to_string()))?;
                let name = entry.name().to_owned();
                let path = Path::new(&name);
                guard_path(path)?;
                if entry.enclosed_name().is_none() {
                    return Err(JreError::UnsafeEntry(name));
                }
                if entry.is_dir() {
                    continue;
                }
                let target = stage.join(path);
                let parent = target
                    .parent()
                    .ok_or_else(|| JreError::UnsafeEntry(name.clone()))?;
                fs::create_dir_all(parent)
                    .map_err(|error| JreError::Io(format!("{}: {error}", parent.display())))?;
                let mut file = File::create(&target)
                    .map_err(|error| JreError::Io(format!("{}: {error}", target.display())))?;
                std::io::copy(&mut entry, &mut file)
                    .map_err(|error| JreError::Archive(error.to_string()))?;
            }
        }
    }
    Ok(())
}

fn guard_path(path: &Path) -> Result<(), JreError> {
    let name = path.to_string_lossy().into_owned();
    let unsafe_path = path.as_os_str().is_empty()
        || path.is_absolute()
        || name.contains('\\')
        || path
            .components()
            .any(|component| !matches!(component, Component::Normal(_) | Component::CurDir));
    if unsafe_path {
        return Err(JreError::UnsafeEntry(name));
    }
    Ok(())
}

/// Locates the runtime root and its Java executable, including the nested bundle layout.
fn find_runtime(stage: &Path) -> Option<RuntimeLayout> {
    let executable = java_executable_name();
    let direct = stage.join("bin").join(executable);
    if direct.is_file() {
        return Some(RuntimeLayout {
            root: stage.to_path_buf(),
            java: direct,
        });
    }
    let entries = fs::read_dir(stage).ok()?;
    for entry in entries.flatten() {
        if !entry.file_type().ok()?.is_dir() {
            continue;
        }
        let candidate = entry.path().join("bin").join(executable);
        if candidate.is_file() {
            return Some(RuntimeLayout {
                root: entry.path(),
                java: candidate,
            });
        }
        let nested = entry.path().join("Contents/Home");
        let bundled = nested.join("bin").join(executable);
        if bundled.is_file() {
            return Some(RuntimeLayout {
                root: nested,
                java: bundled,
            });
        }
    }
    None
}

fn write_manifest(root: &Path, manifest: &ManagedJre) -> Result<(), JreError> {
    let bytes =
        serde_json::to_vec(manifest).map_err(|error| JreError::Manifest(error.to_string()))?;
    let temporary = root.join(format!(".manifest-{}.json", unique_token()));
    fs::write(&temporary, &bytes)
        .map_err(|error| JreError::Io(format!("{}: {error}", temporary.display())))?;
    let destination = root.join(MANIFEST_FILE);
    match fs::rename(&temporary, &destination) {
        Ok(()) => Ok(()),
        Err(error) if cfg!(windows) && error.kind() == std::io::ErrorKind::AlreadyExists => {
            fs::remove_file(&destination)
                .map_err(|error| JreError::Io(format!("{}: {error}", destination.display())))?;
            fs::rename(&temporary, &destination)
                .map_err(|error| JreError::Io(format!("{}: {error}", destination.display())))
        }
        Err(error) => {
            let _ = fs::remove_file(&temporary);
            Err(JreError::Io(format!("{}: {error}", destination.display())))
        }
    }
}

fn directory_name(version: &str) -> String {
    let name: String = version
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.') {
                character
            } else {
                '_'
            }
        })
        .collect();
    if name.is_empty() || name.starts_with('.') {
        "runtime".to_owned()
    } else {
        name
    }
}

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn unique_token() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let count = COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{}-{nanos}-{count}", std::process::id())
}

struct Cleanup {
    path: PathBuf,
    active: bool,
}

impl Cleanup {
    fn dir(path: PathBuf) -> Self {
        Self { path, active: true }
    }

    fn disarm(&mut self) {
        self.active = false;
    }
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        if self.active {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        io::{Read as _, Write as _},
        net::{TcpListener, TcpStream},
        sync::mpsc,
        time::{Duration, Instant},
    };

    use super::*;

    struct StubFetcher {
        link: String,
        response: Vec<u8>,
        archive: Vec<u8>,
    }

    impl AssetFetcher for StubFetcher {
        fn fetch(&self, url: &str) -> Result<Vec<u8>, JreError> {
            if url == self.link {
                Ok(self.archive.clone())
            } else {
                Ok(self.response.clone())
            }
        }
    }

    fn stub_fetcher() -> StubFetcher {
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        {
            let mut builder = tar::Builder::new(&mut encoder);
            let bytes = b"java executable";
            let name = b"jdk-21-jre/bin/java";
            let mut header = tar::Header::new_gnu();
            header.set_size(bytes.len() as u64);
            header.set_mode(0o755);
            header.as_mut_bytes()[..name.len()].copy_from_slice(name);
            header.set_cksum();
            builder.append(&header, &bytes[..]).expect("append entry");
            builder.finish().expect("finish archive");
        }
        let archive = encoder.finish().expect("finish gzip");
        let link = "https://assets.example/runtime.tar.gz".to_owned();
        let response = serde_json::to_vec(&serde_json::json!([{
            "release_name": "jdk-21.0.13+11",
            "binary": {
                "os": "linux",
                "architecture": "x64",
                "image_type": "jre",
                "package": {
                    "link": link,
                    "checksum": hex_digest(&Sha256::digest(&archive)),
                },
            },
        }]))
        .expect("serialize response");
        StubFetcher {
            link,
            response,
            archive,
        }
    }

    #[test]
    fn manifest_failure_keeps_the_previous_runtime() {
        let data_dir = tempfile::TempDir::new().expect("data directory");
        let fetcher = stub_fetcher();
        install_jre(data_dir.path(), &fetcher).expect("install first runtime");
        let before = read_manifest(data_dir.path()).expect("read manifest");

        let result = install_jre_inner(data_dir.path(), &fetcher, &|_, _| {
            Err(JreError::Manifest("injected failure".to_owned()))
        });

        assert!(matches!(result, Err(JreError::Manifest(_))));
        assert_eq!(
            read_manifest(data_dir.path()).expect("read manifest"),
            before
        );
        assert!(
            managed_java_path(data_dir.path())
                .expect("managed java")
                .is_file()
        );
    }

    #[test]
    fn stalled_response_hits_the_read_timeout() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind local listener");
        let address = listener.local_addr().expect("listener address");
        let (release, wait) = mpsc::channel::<()>();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept connection");
            let mut buffer = [0u8; 512];
            let _ = stream.read(&mut buffer);
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\n");
            let _ = wait.recv();
        });
        let agent = build_agent(Duration::from_millis(200));

        let started = Instant::now();
        let error = fetch_bytes(&agent, &format!("http://{address}/asset"))
            .expect_err("stalled body times out");

        assert!(matches!(error, JreError::Fetch(_)));
        assert!(started.elapsed() < Duration::from_secs(3));
        let _ = TcpStream::connect(address);
        let _ = release.send(());
        let _ = server.join();
    }
}
