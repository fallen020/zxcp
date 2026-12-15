// SPDX-License-Identifier: GPL-3.0-or-later

//! Installation and bookkeeping for a runtime managed by the CLI.
//!
//! An asset is kept in memory, checked against the published SHA-256 digest, and extracted into a
//! unique temporary directory. Only a complete extraction is renamed into place.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    fmt::Write as _,
    fs::{self, File},
    io::Cursor,
    path::{Component, Path, PathBuf},
    sync::{
        LazyLock,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::java::java_executable_name;

/// Directory inside the data directory that holds managed runtimes.
pub(crate) const JRE_DIR: &str = "jre";
/// Name of the manifest that records the installed runtime.
pub(crate) const MANIFEST_FILE: &str = "manifest.json";

const MANIFEST_LOCK_FILE: &str = ".manifest.lock";
const MANIFEST_LOCK_TIMEOUT: Duration = Duration::from_secs(120);

/// An exclusive lock file over the managed-runtime manifest.
///
/// Install and remove hold it while they read the prior manifest, publish a new
/// runtime, and delete the old one. The lock is never broken automatically: a holder
/// that was killed leaves the file behind, and waiting expires with an error naming
/// the file instead of racing a live holder.
struct ManifestLock {
    path: PathBuf,
    pid: u32,
}

impl ManifestLock {
    fn acquire(data_dir: &Path, timeout: Duration) -> Result<Self, JreError> {
        Self::acquire_inner(data_dir, timeout, &|file, pid| {
            use std::io::Write as _;
            write!(file, "{pid}")
        })
    }

    fn acquire_inner(
        data_dir: &Path,
        timeout: Duration,
        write_owner: &dyn Fn(&mut File, u32) -> std::io::Result<()>,
    ) -> Result<Self, JreError> {
        let path = data_dir.join(MANIFEST_LOCK_FILE);
        fs::create_dir_all(data_dir)
            .map_err(|error| JreError::Io(format!("{}: {error}", data_dir.display())))?;
        let started = Instant::now();
        loop {
            match fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
            {
                Ok(mut file) => {
                    let pid = std::process::id();
                    if let Err(error) = write_owner(&mut file, pid) {
                        drop(file);
                        let _ = fs::remove_file(&path);
                        return Err(JreError::Io(format!("{}: {error}", path.display())));
                    }
                    return Ok(Self { path, pid });
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    if started.elapsed() > timeout {
                        let holder = fs::read_to_string(&path)
                            .map(|text| text.trim().to_owned())
                            .unwrap_or_default();
                        let holder_note = if holder.is_empty() {
                            String::new()
                        } else {
                            format!(" (holder pid {holder})")
                        };
                        return Err(JreError::Io(format!(
                            "timed out waiting for the runtime manifest lock at {}{holder_note}; \
                             if no install or remove is running, remove the lock file and retry",
                            path.display()
                        )));
                    }
                    std::thread::sleep(Duration::from_millis(25));
                }
                Err(error) => {
                    return Err(JreError::Io(format!("{}: {error}", path.display())));
                }
            }
        }
    }
}

impl Drop for ManifestLock {
    fn drop(&mut self) {
        // Remove only our own lock: if the file now names another holder, a
        // successor acquired it after ours was taken away.
        let ours =
            fs::read_to_string(&self.path).is_ok_and(|text| text.trim() == self.pid.to_string());
        if ours {
            let _ = fs::remove_file(&self.path);
        }
    }
}

const MAX_LINK_STEPS: usize = 128;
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

/// Fetches bytes from a URL.
pub trait AssetFetcher {
    /// Downloads `url` into memory.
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

impl HttpFetcher {
    /// Downloads `url` into memory with the given request headers.
    ///
    /// Header and redirect policy is the module's origin policy; the body
    /// is capped at [`MAX_IMAGE_BYTES`] during the read.
    ///
    /// # Errors
    ///
    /// Returns an error when the request or response body fails, the scheme
    /// policy refuses the fetch, the redirect chain is invalid or too long,
    /// or the body exceeds the image limit.
    pub fn fetch_with_headers(
        &self,
        url: &str,
        headers: &[(String, String)],
    ) -> Result<Vec<u8>, JreError> {
        fetch_image_bytes(&PAGE_AGENT, url, headers)
    }
}

/// Largest page or cover body a header fetch will read, in bytes.
pub(crate) const MAX_IMAGE_BYTES: u64 = 32 * 1024 * 1024;

const MAX_REDIRECTS: usize = 5;

static PAGE_AGENT: LazyLock<ureq::Agent> = LazyLock::new(|| {
    ureq::Agent::config_builder()
        .timeout_per_read(Some(READ_TIMEOUT))
        .max_redirects(0)
        .max_redirects_will_error(false)
        .build()
        .into()
});

fn build_agent(timeout: Duration) -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_per_read(Some(timeout))
        .build()
        .into()
}

struct ParsedUrl {
    scheme: String,
    host: String,
    authority: String,
    origin: String,
}

fn parse_url(url: &str) -> Option<ParsedUrl> {
    let (scheme, rest) = url.split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    if scheme.is_empty()
        || !scheme
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'-' | b'.'))
    {
        return None;
    }
    let authority = rest
        .split(['/', '?', '#'])
        .next()
        .filter(|authority| !authority.is_empty())?;
    let hostport = authority.rsplit('@').next().unwrap_or(authority);
    let (host, port) = if let Some(stripped) = hostport.strip_prefix('[') {
        let (host, tail) = stripped.split_once(']')?;
        let port = tail.strip_prefix(':').and_then(|text| text.parse().ok());
        (host.to_owned(), port)
    } else if let Some((host, tail)) = hostport.rsplit_once(':')
        && let Ok(port) = tail.parse::<u16>()
    {
        (host.to_owned(), Some(port))
    } else {
        (hostport.to_owned(), None)
    };
    if host.is_empty() {
        return None;
    }
    let effective_port = port.unwrap_or(if scheme == "https" { 443 } else { 80 });
    Some(ParsedUrl {
        origin: format!(
            "{}://{}:{effective_port}",
            scheme,
            host.to_ascii_lowercase()
        ),
        authority: authority.to_owned(),
        scheme,
        host: host.to_ascii_lowercase(),
    })
}

/// Returns the origin (`scheme://host:port`) of `url`, when it parses.
#[must_use]
pub(crate) fn origin_of(url: &str) -> Option<String> {
    parse_url(url).map(|parsed| parsed.origin)
}

fn is_loopback_host(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|addr| addr.is_loopback())
}

fn check_header_policy(url: &str, headers: &[(String, String)]) -> Result<(), JreError> {
    if headers.is_empty() {
        return Ok(());
    }
    let Some(parsed) = parse_url(url) else {
        return Err(JreError::Fetch(format!(
            "{url}: refusing to send source headers to an unparseable URL"
        )));
    };
    let allowed =
        parsed.scheme == "https" || (parsed.scheme == "http" && is_loopback_host(&parsed.host));
    if allowed {
        Ok(())
    } else {
        Err(JreError::Fetch(format!(
            "{url}: refusing to send source headers over {} to {}; use https",
            parsed.scheme, parsed.host
        )))
    }
}

/// Headers kept when a request crosses to another origin. Anything not on
/// this list is dropped, so a credential header under an unanticipated name
/// cannot leak by spelling. `Referer` is kept only as its own origin.
const CROSS_ORIGIN_KEPT_HEADERS: [&str; 3] = ["accept", "accept-language", "user-agent"];

fn cross_origin_headers(headers: &[(String, String)]) -> Vec<(String, String)> {
    let mut kept = Vec::new();
    for (name, value) in headers {
        if CROSS_ORIGIN_KEPT_HEADERS
            .iter()
            .any(|allowed| name.eq_ignore_ascii_case(allowed))
        {
            kept.push((name.clone(), value.clone()));
        } else if name.eq_ignore_ascii_case("referer")
            && let Some(origin) = origin_of(value)
        {
            kept.push((name.clone(), origin));
        }
    }
    kept
}

/// Returns the headers `target` may receive relative to `reference`.
///
/// Same origin keeps every header. Across origins only the allowlist in
/// `CROSS_ORIGIN_KEPT_HEADERS` survives, with `Referer` reduced to its
/// origin (its path and query can carry session data).
#[must_use]
pub fn headers_for_cross_origin(
    target: &str,
    reference: &str,
    headers: &[(String, String)],
) -> Vec<(String, String)> {
    let cross_origin = match (origin_of(target), origin_of(reference)) {
        (Some(target_origin), Some(reference_origin)) => target_origin != reference_origin,
        _ => true,
    };
    if !cross_origin {
        return headers.to_vec();
    }
    cross_origin_headers(headers)
}

fn is_absolute_url(location: &str) -> bool {
    let Some((scheme, _)) = location.split_once("://") else {
        return false;
    };
    let mut chars = scheme.chars();
    matches!(chars.next(), Some(first) if first.is_ascii_alphabetic())
        && scheme
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'-' | b'.'))
}

fn normalize_path(path: &str) -> String {
    // Callers re-add the leading slash, so drop only that root marker.
    // Later empty segments are real segments and must survive.
    let path = path.strip_prefix('/').unwrap_or(path);
    let mut segments: Vec<&str> = Vec::new();
    let mut last = "";
    for segment in path.split('/') {
        last = segment;
        match segment {
            "." => {}
            ".." => {
                segments.pop();
            }
            other => segments.push(other),
        }
    }
    let mut normalized = segments.join("/");
    // A terminal dot segment stands for the directory itself, so the
    // result keeps the trailing slash even though the segment is dropped
    // (or pops the last segment). Appending to an empty result would turn
    // the caller's root slash into a double slash, so only a non-empty
    // segment list gains the slash; a path that reduced to the root
    // already gets its slash from the caller.
    if matches!(last, "." | "..") && !segments.is_empty() {
        normalized.push('/');
    }
    normalized
}

fn resolve_redirect(current_url: &str, location: &str) -> Result<String, JreError> {
    let trimmed = location.trim();
    let no_fragment = |text: &str| text.split('#').next().unwrap_or(text).to_owned();
    if trimmed.starts_with('#') {
        return Ok(no_fragment(
            current_url
                .split_once('#')
                .map_or(current_url, |(base, _)| base),
        ));
    }
    let location = no_fragment(trimmed);
    if location.is_empty() {
        return Err(JreError::Fetch(format!(
            "{current_url}: cannot resolve redirect Location {trimmed:?}"
        )));
    }
    if is_absolute_url(&location) {
        return Ok(location);
    }
    let Some(parsed) = parse_url(current_url) else {
        return Err(JreError::Fetch(format!(
            "{current_url}: cannot resolve redirect Location {location:?} against an unparseable URL"
        )));
    };
    if let Some(rest) = location.strip_prefix("//") {
        return Ok(format!("{}://{rest}", parsed.scheme));
    }
    let origin_prefix = format!("{}://{}", parsed.scheme, parsed.authority);
    if let Some(query) = location.strip_prefix('?') {
        let base_path = current_url
            .split(['?', '#'])
            .next()
            .unwrap_or(current_url)
            .strip_prefix(&origin_prefix)
            .unwrap_or("");
        return Ok(format!("{origin_prefix}{base_path}?{query}"));
    }
    let (location_path, location_suffix) = match location.split_once('?') {
        Some((path, query)) => (path, format!("?{query}")),
        None => (location.as_str(), String::new()),
    };
    if location_path.starts_with('/') {
        return Ok(format!(
            "{origin_prefix}{}{location_suffix}",
            normalize_path(location_path)
                .split(['?', '#'])
                .next()
                .map_or_else(String::new, |path| format!("/{path}"))
        ));
    }
    let base = current_url.split(['?', '#']).next().unwrap_or(current_url);
    let current_path = base.strip_prefix(&origin_prefix).unwrap_or("");
    let merged = match current_path.rfind('/') {
        Some(index) => format!("{}{}", &current_path[..=index], location_path),
        None => format!("/{location_path}"),
    };
    let normalized = normalize_path(&merged);
    Ok(format!("{origin_prefix}/{normalized}{location_suffix}"))
}

fn fetch_image_bytes(
    agent: &ureq::Agent,
    url: &str,
    headers: &[(String, String)],
) -> Result<Vec<u8>, JreError> {
    check_header_policy(url, headers)?;
    let mut current_url = url.to_owned();
    let mut current_headers = headers.to_vec();
    for hop in 0..=MAX_REDIRECTS {
        let mut request = agent.get(&current_url);
        for (name, value) in &current_headers {
            request = request.header(name.as_str(), value.as_str());
        }
        let mut response = request
            .call()
            .map_err(|error| JreError::Fetch(format!("{current_url}: {error}")))?;
        let status = response.status().as_u16();
        if (300..400).contains(&status) {
            let location = response
                .headers()
                .get("location")
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned)
                .ok_or_else(|| {
                    JreError::Fetch(format!(
                        "{current_url}: HTTP {status} redirect without a Location header"
                    ))
                })?;
            if hop == MAX_REDIRECTS {
                return Err(JreError::Fetch(format!(
                    "{current_url}: too many redirects (maximum {MAX_REDIRECTS}) after Location {location:?}"
                )));
            }
            let next = resolve_redirect(&current_url, &location)?;
            if origin_of(&next) != origin_of(&current_url) {
                current_headers = cross_origin_headers(&current_headers);
            }
            check_header_policy(&next, &current_headers)?;
            current_url = next;
            continue;
        }
        let bytes = response
            .body_mut()
            .with_config()
            .limit(MAX_IMAGE_BYTES)
            .read_to_vec()
            .map_err(|error| match error {
                ureq::Error::BodyExceedsLimit(limit) => JreError::Fetch(format!(
                    "{current_url}: image exceeds the {limit}-byte limit (32 MiB)"
                )),
                other => JreError::Fetch(format!(
                    "{current_url}: image read failed (limit 32 MiB): {other}"
                )),
            })?;
        return Ok(bytes);
    }
    Err(JreError::Fetch(format!(
        "{current_url}: too many redirects (maximum {MAX_REDIRECTS})"
    )))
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
/// Returns a [`JreError`] for a failed request, bad checksum, unsafe archive,
/// an unreadable prior manifest, or filesystem error.
pub fn install_jre(data_dir: &Path, fetcher: &dyn AssetFetcher) -> Result<ManagedJre, JreError> {
    install_jre_inner(data_dir, fetcher, &write_manifest)
}

type ManifestWriter = dyn Fn(&Path, &ManagedJre) -> Result<(), JreError>;

type PublishHook = dyn Fn() -> Result<(), JreError>;

/// Removes one sweep entry; `true` means it is a directory.
type SweepRemover = dyn Fn(&Path, bool) -> std::io::Result<()>;

fn install_jre_inner(
    data_dir: &Path,
    fetcher: &dyn AssetFetcher,
    write: &ManifestWriter,
) -> Result<ManagedJre, JreError> {
    install_jre_with_publish_hook(data_dir, fetcher, write, &|| Ok(()), &remove_sweep_entry)
}

// The publish hook is a test seam for a crash after staging and before the
// replacement is placed: returning an error abandons the install at that
// point without restoring anything, matching the on-disk state a killed
// process would leave. Production passes a no-op hook.
fn install_jre_with_publish_hook(
    data_dir: &Path,
    fetcher: &dyn AssetFetcher,
    write: &ManifestWriter,
    before_publish: &PublishHook,
    remove_leftover: &SweepRemover,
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

    let _manifest_lock = ManifestLock::acquire(data_dir, MANIFEST_LOCK_TIMEOUT)?;
    let root = data_dir.join(JRE_DIR);
    fs::create_dir_all(&root)
        .map_err(|error| JreError::Io(format!("{}: {error}", root.display())))?;
    let prior = read_manifest(data_dir)?;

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
    // Publish beside the selected runtime under a fresh name when the
    // version-derived name is taken (a same-version reinstall), so the
    // manifest keeps pointing at the complete previous runtime until the
    // replacement is in place. The manifest rewrite below is then the only
    // step that changes which runtime is selected, and both runtimes exist
    // at that moment. Renaming onto the absent fresh name also avoids
    // renaming over an existing directory, which Windows refuses.
    let publish_directory = if target.exists() {
        format!("{directory}-{token}")
    } else {
        directory.clone()
    };
    let publish = root.join(&publish_directory);
    sweep_install_leftovers(
        &root,
        prior.as_ref().map(|prior| prior.directory.as_str()),
        &staging.path,
        remove_leftover,
    );
    before_publish()?;
    if let Err(error) = fs::rename(&runtime_root, &publish) {
        return Err(JreError::Io(format!(
            "cannot publish {}: {error}",
            publish.display()
        )));
    }
    if runtime_root == staging.path {
        staging.disarm();
    }
    // Sweep under the published directory name, before the manifest selects
    // this runtime: `..` segments must resolve as they will in the published
    // layout, so a link that re-enters by the staging name is rejected here
    // instead of dangling after the rename.
    if let Err(error) = sweep_path_links(&publish) {
        let _ = fs::remove_dir_all(&publish);
        return Err(error);
    }

    let installed = ManagedJre {
        version: asset.version,
        directory: publish_directory,
        os: query.os.to_owned(),
        arch: query.arch.to_owned(),
    };
    if let Err(error) = write(&root, &installed) {
        let _ = fs::remove_dir_all(&publish);
        return Err(error);
    }
    if let Some(prior) = prior
        && prior.directory != installed.directory
    {
        let _ = fs::remove_dir_all(root.join(prior.directory));
    }
    if directory != installed.directory {
        let _ = fs::remove_dir_all(&target);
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
    let _manifest_lock = ManifestLock::acquire(data_dir, MANIFEST_LOCK_TIMEOUT)?;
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
            let mut symlinks: Vec<(PathBuf, PathBuf, SymlinkTargetKind)> = Vec::new();
            let mut directories: Vec<PathBuf> = Vec::new();
            let mut files: Vec<PathBuf> = Vec::new();
            for entry in entries {
                let mut entry = entry.map_err(|error| JreError::Archive(error.to_string()))?;
                let path = entry
                    .path()
                    .map_err(|error| JreError::Archive(error.to_string()))?
                    .into_owned();
                guard_path(&path)?;
                let entry_type = entry.header().entry_type();
                let hard_link = entry_type.is_hard_link();
                let link_name = entry
                    .link_name()
                    .map_err(|error| JreError::Archive(error.to_string()))?
                    .map(std::borrow::Cow::into_owned);
                if let Some(link) = &link_name {
                    guard_link(&path, link, hard_link)?;
                }
                if entry_type.is_symlink() {
                    let link = link_name
                        .ok_or_else(|| JreError::UnsafeEntry(path.display().to_string()))?;
                    symlinks.push((
                        normalized_entry_path(&path),
                        link,
                        SymlinkTargetKind::Unknown,
                    ));
                    continue;
                }
                if entry_type.is_dir() {
                    directories.push(normalized_entry_path(&path));
                } else {
                    files.push(normalized_entry_path(&path));
                }
                let unpacked = entry
                    .unpack_in(stage)
                    .map_err(|error| JreError::Archive(error.to_string()))?;
                if !unpacked {
                    return Err(JreError::UnsafeEntry(path.display().to_string()));
                }
            }
            // Record each link's target kind from the collected entries
            // before creating any link, so the choice does not depend on
            // intermediate links already existing or targets being on disk.
            let directory_set: HashSet<PathBuf> = directories.iter().cloned().collect();
            let file_set: HashSet<PathBuf> = files.iter().cloned().collect();
            let mut implied_directories: HashSet<PathBuf> = HashSet::new();
            for path in directories
                .iter()
                .chain(&files)
                .chain(symlinks.iter().map(|(path, _, _)| path))
            {
                implied_directories.extend(path.ancestors().skip(1).map(Path::to_path_buf));
            }
            // The last entry for a path is the one left on disk, so a later
            // insert replaces an earlier link target at the same path.
            let mut link_targets: HashMap<PathBuf, PathBuf> = HashMap::new();
            for (path, link, _) in &symlinks {
                link_targets.insert(path.clone(), link.clone());
            }
            for (path, link, kind) in &mut symlinks {
                *kind = recorded_target_kind(
                    path,
                    link,
                    &directory_set,
                    &file_set,
                    &implied_directories,
                    &link_targets,
                );
            }
            create_collected_symlinks(symlinks, stage)?;
        }
        ArchiveKind::Zip => {
            let mut archive = zip::ZipArchive::new(Cursor::new(bytes))
                .map_err(|error| JreError::Archive(error.to_string()))?;
            for index in 0..archive.len() {
                let mut entry = archive
                    .by_index(index)
                    .map_err(|error| JreError::Archive(error.to_string()))?;
                let name = entry
                    .name()
                    .map_err(|error| JreError::Archive(error.to_string()))?
                    .into_owned();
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

/// Checks that a link target resolves inside the extraction directory.
///
/// Published archives link legal notices to sibling files. The sweep after
/// extraction resolves full link chains, which a depth count cannot follow.
fn guard_link(entry_path: &Path, link: &Path, hard_link: bool) -> Result<(), JreError> {
    let name = link.to_string_lossy().into_owned();
    if link.as_os_str().is_empty() || link.is_absolute() || name.contains('\\') {
        return Err(JreError::UnsafeEntry(name));
    }
    let mut depth = if hard_link {
        0
    } else {
        entry_path.parent().map_or(0, |parent| {
            parent
                .components()
                .filter(|component| matches!(component, Component::Normal(_)))
                .count()
        })
    };
    for component in link.components() {
        match component {
            Component::Normal(_) => depth += 1,
            Component::CurDir => {}
            Component::ParentDir => {
                if depth == 0 {
                    return Err(JreError::UnsafeEntry(name));
                }
                depth -= 1;
            }
            Component::Prefix(_) | Component::RootDir => {
                return Err(JreError::UnsafeEntry(name));
            }
        }
    }
    Ok(())
}

/// Creates the collected symlinks after the regular entries exist.
///
/// Only the last entry for each destination is created, matching the
/// collected target index: earlier duplicates are never materialized, so
/// they cannot replace the winner on disk after a dependent was created
/// through it.
///
/// Each link's dependencies are the collected symlinks at its parent
/// ancestors, at every pending path its target traversal crosses with
/// `..`, and at every ancestor of its resolved target. Ready links
/// (dependencies created and the target present in the stage) are created
/// first. Links whose target stays missing are then created in the
/// fallback phase, which only waits for the same dependencies. A link in
/// a dependency cycle, or one whose target cannot be resolved inside the
/// archive, is never created; the first such link in archive order is
/// reported. Dependencies are always created first, so creation order
/// does not decide the Windows symlink type: the type choice reads the
/// kind recorded from the collected archive entries (see
/// `recorded_target_kind`), and only an unknown kind falls back to
/// checking the target on disk at creation time.
fn create_collected_symlinks(
    symlinks: Vec<(PathBuf, PathBuf, SymlinkTargetKind)>,
    stage: &Path,
) -> Result<(), JreError> {
    // Retaining only winners keeps one dependency per destination.
    let mut winner_by_path: HashMap<PathBuf, usize> = HashMap::new();
    for (index, (path, _, _)) in symlinks.iter().enumerate() {
        winner_by_path.insert(normalized_entry_path(path), index);
    }
    let symlinks: Vec<(PathBuf, PathBuf, SymlinkTargetKind)> = symlinks
        .into_iter()
        .enumerate()
        .filter(|(index, (path, _, _))| {
            winner_by_path.get(&normalized_entry_path(path)) == Some(index)
        })
        .map(|(_, link)| link)
        .collect();
    let count = symlinks.len();
    let mut by_path: HashMap<PathBuf, usize> = HashMap::new();
    for (index, (path, _, _)) in symlinks.iter().enumerate() {
        by_path.insert(normalized_entry_path(path), index);
    }
    let mut plans: Vec<SymlinkPlan> = Vec::with_capacity(count);
    let mut dependents: Vec<Vec<usize>> = vec![Vec::new(); count];
    let mut remaining: Vec<usize> = Vec::with_capacity(count);
    for (index, (path, link, _)) in symlinks.iter().enumerate() {
        let plan = symlink_dependencies(path, link, &by_path);
        for dependency in &plan.dependencies {
            dependents[*dependency].push(index);
        }
        remaining.push(plan.dependencies.len());
        plans.push(plan);
    }
    let mut created = vec![false; count];
    let mut parked: Vec<usize> = Vec::new();
    let mut queue: VecDeque<usize> = (0..count)
        .filter(|index| remaining[*index] == 0 && plans[*index].target.is_some())
        .collect();
    while let Some(index) = queue.pop_front() {
        let ready = plans[index]
            .target
            .as_ref()
            .is_some_and(|target| stage.join(target).symlink_metadata().is_ok());
        if !ready {
            parked.push(index);
            continue;
        }
        let (path, link, kind) = &symlinks[index];
        create_symlink(path, link, *kind, stage)?;
        created[index] = true;
        release_dependents(index, &dependents, &plans, &mut remaining, &mut queue);
    }
    parked.sort_unstable();
    let mut queue: VecDeque<usize> = parked.into_iter().collect();
    while let Some(index) = queue.pop_front() {
        let (path, link, kind) = &symlinks[index];
        create_symlink(path, link, *kind, stage)?;
        created[index] = true;
        release_dependents(index, &dependents, &plans, &mut remaining, &mut queue);
    }
    if let Some(index) = created.iter().position(|done| !done) {
        return Err(JreError::UnsafeEntry(
            symlinks[index].0.display().to_string(),
        ));
    }
    Ok(())
}

/// Decrements the dependents of a created link, queueing each one whose
/// dependencies are all created and whose target resolved.
fn release_dependents(
    index: usize,
    dependents: &[Vec<usize>],
    plans: &[SymlinkPlan],
    remaining: &mut [usize],
    queue: &mut VecDeque<usize>,
) {
    for dependent in &dependents[index] {
        remaining[*dependent] -= 1;
        if remaining[*dependent] == 0 && plans[*dependent].target.is_some() {
            queue.push_back(*dependent);
        }
    }
}

/// The collected symlinks that must be created before one link, and the
/// archive path its target resolves to. A `None` target means the link
/// traversal escapes the archive root or is absolute, so the link can
/// never be created.
struct SymlinkPlan {
    dependencies: Vec<usize>,
    target: Option<PathBuf>,
}

fn symlink_dependencies(
    entry_path: &Path,
    link: &Path,
    by_path: &HashMap<PathBuf, usize>,
) -> SymlinkPlan {
    fn extend_with(deps: &mut Vec<usize>, by_path: &HashMap<PathBuf, usize>, path: &Path) {
        if let Some(index) = by_path.get(path) {
            deps.push(*index);
        }
    }
    let normalized_entry = normalized_entry_path(entry_path);
    let mut dependencies: Vec<usize> = Vec::new();
    for ancestor in normalized_entry.ancestors().skip(1) {
        extend_with(&mut dependencies, by_path, ancestor);
    }
    let mut normalized = normalized_entry
        .parent()
        .map_or_else(PathBuf::new, normalized_entry_path);
    for component in link.components() {
        match component {
            Component::Normal(name) => normalized.push(name),
            Component::CurDir => {}
            Component::ParentDir => {
                extend_with(&mut dependencies, by_path, &normalized);
                if !normalized.pop() {
                    return SymlinkPlan {
                        dependencies: Vec::new(),
                        target: None,
                    };
                }
            }
            Component::Prefix(_) | Component::RootDir => {
                return SymlinkPlan {
                    dependencies: Vec::new(),
                    target: None,
                };
            }
        }
    }
    for ancestor in normalized.ancestors() {
        extend_with(&mut dependencies, by_path, ancestor);
    }
    dependencies.sort_unstable();
    dependencies.dedup();
    SymlinkPlan {
        dependencies,
        target: Some(normalized),
    }
}

fn normalized_entry_path(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        if let Component::Normal(name) = component {
            normalized.push(name);
        }
    }
    normalized
}

/// The kind of a collected symlink target, recorded during extraction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SymlinkTargetKind {
    Directory,
    File,
    Unknown,
}

/// Records the kind of a collected symlink target from the archive entries.
///
/// The target path is resolved against the collected entries, expanding
/// collected symlinks on the way, so the result does not depend on what
/// exists on disk when the link is created. A collected directory entry
/// at the target, or any collected entry under the target, records a
/// directory; a collected file entry at the target records a file.
/// Anything else (including a target that escapes the archive root or a
/// symlink cycle) is unknown.
fn recorded_target_kind(
    entry_path: &Path,
    link: &Path,
    directories: &HashSet<PathBuf>,
    files: &HashSet<PathBuf>,
    implied_directories: &HashSet<PathBuf>,
    link_targets: &HashMap<PathBuf, PathBuf>,
) -> SymlinkTargetKind {
    let Some(target) = resolve_collected_target(entry_path, link, link_targets) else {
        return SymlinkTargetKind::Unknown;
    };
    if target.as_os_str().is_empty() || directories.contains(&target) {
        return SymlinkTargetKind::Directory;
    }
    if files.contains(&target) {
        return SymlinkTargetKind::File;
    }
    if implied_directories.contains(&target) {
        SymlinkTargetKind::Directory
    } else {
        SymlinkTargetKind::Unknown
    }
}

/// Resolves a link target to a normalized archive path, expanding any
/// collected symlink the path passes through. Returns `None` for an
/// absolute target, a target that escapes the archive root, or a chain
/// longer than the link step limit.
fn resolve_collected_target(
    entry_path: &Path,
    link: &Path,
    link_targets: &HashMap<PathBuf, PathBuf>,
) -> Option<PathBuf> {
    enum Part {
        Name(std::ffi::OsString),
        Parent,
        Current,
    }
    fn queue_parts(path: &Path) -> Option<VecDeque<Part>> {
        let mut queue = VecDeque::new();
        for component in path.components() {
            match component {
                Component::Normal(name) => queue.push_back(Part::Name(name.to_os_string())),
                Component::ParentDir => queue.push_back(Part::Parent),
                Component::CurDir => queue.push_back(Part::Current),
                Component::Prefix(_) | Component::RootDir => return None,
            }
        }
        Some(queue)
    }
    let mut queue = queue_parts(link)?;
    let mut resolved = normalized_entry_path(entry_path)
        .parent()
        .map_or_else(PathBuf::new, Path::to_path_buf);
    let mut steps = 0usize;
    while let Some(part) = queue.pop_front() {
        steps += 1;
        if steps > MAX_LINK_STEPS {
            return None;
        }
        match part {
            Part::Current => {}
            Part::Parent => {
                if !resolved.pop() {
                    return None;
                }
            }
            Part::Name(name) => {
                let mut candidate = resolved.clone();
                candidate.push(&name);
                // The index keeps the last collected entry for a path, the
                // one left on disk.
                let Some(pointed) = link_targets.get(&candidate) else {
                    resolved.push(name);
                    continue;
                };
                let mut spliced = queue_parts(pointed)?;
                spliced.extend(queue);
                queue = spliced;
            }
        }
    }
    Some(resolved)
}

/// Chooses the Windows symlink type from the recorded target kind.
///
/// A recorded directory or file wins over the target's state on disk at
/// creation time, so a dangling directory link still gets a directory
/// symlink. An unknown kind keeps the previous fallback: the type
/// follows whether the target is a directory on disk right now.
#[cfg(any(windows, test))]
fn windows_symlink_is_dir(kind: SymlinkTargetKind, target_is_dir: bool) -> bool {
    match kind {
        SymlinkTargetKind::Directory => true,
        SymlinkTargetKind::File => false,
        SymlinkTargetKind::Unknown => target_is_dir,
    }
}

/// Prepares the destination of one collected symlink inside the stage.
///
/// The deepest existing parent must resolve inside the stage before any
/// parent folders are created or an existing destination is removed. An
/// ancestor symlink that leads outside the stage is refused here, so
/// creation never follows it.
fn prepare_symlink_destination(entry_path: &Path, stage: &Path) -> Result<PathBuf, JreError> {
    let destination = stage.join(entry_path);
    let parent = destination
        .parent()
        .map_or_else(|| stage.to_path_buf(), Path::to_path_buf);
    let canonical_stage = fs::canonicalize(stage)
        .map_err(|error| JreError::Io(format!("{}: {error}", stage.display())))?;
    let mut existing = parent.clone();
    while existing.symlink_metadata().is_err() && !existing.pop() {}
    let canonical_existing = fs::canonicalize(&existing)
        .map_err(|_| JreError::UnsafeEntry(destination.display().to_string()))?;
    if !canonical_existing.starts_with(&canonical_stage) {
        return Err(JreError::UnsafeEntry(destination.display().to_string()));
    }
    fs::create_dir_all(&parent)
        .map_err(|error| JreError::Io(format!("{}: {error}", parent.display())))?;
    let canonical_parent = fs::canonicalize(&parent)
        .map_err(|_| JreError::UnsafeEntry(destination.display().to_string()))?;
    if !canonical_parent.starts_with(&canonical_stage) {
        return Err(JreError::UnsafeEntry(destination.display().to_string()));
    }
    if let Ok(metadata) = destination.symlink_metadata() {
        if metadata.file_type().is_dir() {
            return Err(JreError::UnsafeEntry(destination.display().to_string()));
        }
        fs::remove_file(&destination)
            .map_err(|error| JreError::Io(format!("{}: {error}", destination.display())))?;
    }
    Ok(destination)
}

/// Creates a symlink with a target rebuilt from platform components.
///
/// Archive targets use forward slashes on every platform. Rebuilding the
/// target component by component stores a native relative target, so the
/// installed link can be read back through the platform path handling. The
/// symlink type follows the target kind recorded during extraction (see
/// `recorded_target_kind`); only an unknown kind falls back to checking
/// whether the target is a directory on disk right now.
#[cfg(windows)]
fn create_windows_symlink(
    entry_path: &Path,
    link: &Path,
    kind: SymlinkTargetKind,
    stage: &Path,
) -> Result<(), JreError> {
    let mut target = PathBuf::new();
    for component in link.components() {
        match component {
            Component::Normal(name) => target.push(name),
            Component::ParentDir => target.push(".."),
            Component::CurDir => target.push("."),
            Component::Prefix(_) | Component::RootDir => {
                return Err(JreError::UnsafeEntry(link.display().to_string()));
            }
        }
    }
    let destination = prepare_symlink_destination(entry_path, stage)?;
    let parent = destination
        .parent()
        .map_or_else(|| stage.to_path_buf(), Path::to_path_buf);
    let resolved_target = parent.join(&target);
    let link_result = if windows_symlink_is_dir(kind, resolved_target.is_dir()) {
        std::os::windows::fs::symlink_dir(&target, &destination)
    } else {
        std::os::windows::fs::symlink_file(&target, &destination)
    };
    link_result
        .map_err(|error| JreError::Archive(format!("{}: {error}", destination.display())))?;
    Ok(())
}

/// Creates one collected symlink in the staging tree.
///
/// The recorded target kind only selects the Windows symlink type; Unix
/// creation does not use it.
fn create_symlink(
    entry_path: &Path,
    link: &Path,
    kind: SymlinkTargetKind,
    stage: &Path,
) -> Result<(), JreError> {
    #[cfg(windows)]
    {
        create_windows_symlink(entry_path, link, kind, stage)
    }
    #[cfg(unix)]
    {
        let _ = kind;
        create_unix_symlink(entry_path, link, stage)
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = (entry_path, link, kind, stage);
        Err(JreError::Archive("symlinks are unsupported".to_owned()))
    }
}

/// Creates a symlink with the stored target on Unix systems.
#[cfg(unix)]
fn create_unix_symlink(entry_path: &Path, link: &Path, stage: &Path) -> Result<(), JreError> {
    let destination = prepare_symlink_destination(entry_path, stage)?;
    std::os::unix::fs::symlink(link, &destination)
        .map_err(|error| JreError::Archive(format!("{}: {error}", destination.display())))?;
    Ok(())
}

/// Rejects any link in the runtime tree whose resolved target leaves it.
///
/// Installation runs this after renaming the runtime root to its published
/// directory and before the manifest selects it, so a chain of links cannot
/// point the installed runtime outside the published runtime root.
fn sweep_path_links(root: &Path) -> Result<(), JreError> {
    let canonical_root = fs::canonicalize(root)
        .map_err(|error| JreError::Io(format!("{}: {error}", root.display())))?;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = fs::read_dir(&dir)
            .map_err(|error| JreError::Io(format!("{}: {error}", dir.display())))?;
        for entry in entries {
            let entry =
                entry.map_err(|error| JreError::Io(format!("{}: {error}", dir.display())))?;
            let file_type = entry
                .file_type()
                .map_err(|error| JreError::Io(format!("{}: {error}", dir.display())))?;
            let path = entry.path();
            if file_type.is_symlink() {
                let resolved = resolve_link(&path)?;
                if !resolved.starts_with(&canonical_root) {
                    return Err(JreError::UnsafeEntry(path.display().to_string()));
                }
            } else if file_type.is_dir() {
                stack.push(path);
            }
        }
    }
    Ok(())
}

/// Resolves one link to the path its target chain ends at, without requiring
/// the final target to exist.
fn resolve_link(link_path: &Path) -> Result<PathBuf, JreError> {
    let io_error =
        |error: std::io::Error| JreError::Io(format!("{}: {error}", link_path.display()));
    let target = fs::read_link(link_path).map_err(io_error)?;
    let mut resolved = if target.is_absolute() {
        let mut root = PathBuf::new();
        root.push(Component::RootDir.as_os_str());
        root
    } else {
        let parent = link_path
            .parent()
            .ok_or_else(|| JreError::UnsafeEntry(link_path.display().to_string()))?;
        fs::canonicalize(parent).map_err(io_error)?
    };
    let mut queue = link_queue(&target);
    let mut steps = 0usize;
    while let Some(part) = queue.pop_front() {
        steps += 1;
        if steps > MAX_LINK_STEPS {
            return Err(JreError::UnsafeEntry(link_path.display().to_string()));
        }
        if part == ".." {
            resolved.pop();
            continue;
        }
        if part == "." {
            continue;
        }
        let candidate = resolved.join(&part);
        let is_link = candidate.is_symlink();
        if is_link {
            let next = fs::read_link(&candidate).map_err(io_error)?;
            if next.is_absolute() {
                let mut root = PathBuf::new();
                root.push(Component::RootDir.as_os_str());
                resolved = root;
            }
            let mut spliced = link_queue(&next);
            spliced.extend(queue);
            queue = spliced;
        } else {
            resolved = candidate;
        }
    }
    Ok(resolved)
}

/// Splits a link target into queue entries, keeping parent references.
fn link_queue(target: &Path) -> std::collections::VecDeque<std::ffi::OsString> {
    target
        .components()
        .filter_map(|component| match component {
            Component::Normal(name) => Some(name.to_os_string()),
            Component::ParentDir => Some(std::ffi::OsString::from("..")),
            Component::CurDir => Some(std::ffi::OsString::from(".")),
            Component::Prefix(_) | Component::RootDir => None,
        })
        .collect()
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

/// Removes entries in the runtime root that no manifest selects.
///
/// Runs under the manifest lock after the replacement is staged, so every
/// entry except the manifest, the runtime the manifest selects, and the
/// current staging directory is a leftover from an interrupted install: a
/// staging or backup directory, a temporary manifest file, a published
/// replacement that was never selected by a manifest update, or a runtime
/// no manifest records.
///
/// Removal is best effort: the replacement publishes under a fresh name,
/// so a leftover that cannot be removed must not block the install; it is
/// reported and left for a later sweep.
/// An unreadable manifest aborts the install before this runs, so the
/// selected runtime is never swept on an unread manifest.
fn sweep_install_leftovers(
    root: &Path,
    selected: Option<&str>,
    staging: &Path,
    remove_leftover: &SweepRemover,
) {
    let entries = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) => {
            tracing::warn!(path = %root.display(), %error, "could not sweep runtime leftovers");
            return;
        }
    };
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                tracing::warn!(path = %root.display(), %error, "could not sweep runtime leftovers");
                continue;
            }
        };
        let path = entry.path();
        let name = entry.file_name();
        if name == MANIFEST_FILE
            || path == staging
            || selected.is_some_and(|directory| name == directory)
        {
            continue;
        }
        let file_type = match entry.file_type() {
            Ok(file_type) => file_type,
            Err(error) => {
                tracing::warn!(path = %path.display(), %error, "could not sweep runtime leftover");
                continue;
            }
        };
        let remove = remove_leftover(&path, file_type.is_dir());
        if let Err(error) = remove {
            tracing::warn!(path = %path.display(), %error, "could not sweep runtime leftover");
        }
    }
}

fn remove_sweep_entry(path: &Path, is_dir: bool) -> std::io::Result<()> {
    if is_dir {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    }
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

    const TEST_JRE_ROOT: &str = "jdk-21-jre";
    const TEST_LICENSE_PATH: &str = "jdk-21-jre/legal/java.base/LICENSE";
    const TEST_MODULE_LICENSE_PATH: &str = "jdk-21-jre/legal/module/LICENSE";
    const TEST_CHAIN_LINK_PATH: &str = "jdk-21-jre/a/b/c";
    const TEST_EVIL_LINK_PATH: &str = "jdk-21-jre/evil";
    #[test]
    fn manifest_lock_blocks_a_second_acquirer_until_released() {
        let dir = tempfile::tempdir().expect("temporary directory");
        let lock = ManifestLock::acquire(dir.path(), Duration::from_secs(5)).expect("acquire lock");

        let blocked = ManifestLock::acquire(dir.path(), Duration::from_millis(50));

        assert!(
            matches!(blocked, Err(JreError::Io(_))),
            "second acquirer was not blocked"
        );
        drop(lock);
        let again = ManifestLock::acquire(dir.path(), Duration::from_secs(5));
        assert!(again.is_ok(), "lock was not released on drop");
    }

    #[test]
    fn a_stale_manifest_lock_error_names_the_holder_and_the_remedy() {
        let dir = tempfile::tempdir().expect("temporary directory");
        fs::write(dir.path().join(".manifest.lock"), "999999").expect("seed stale lock");

        let result = ManifestLock::acquire(dir.path(), Duration::from_millis(50));

        match result {
            Err(JreError::Io(detail)) => {
                assert!(detail.contains("999999"), "holder pid missing: {detail}");
                assert!(
                    detail.contains("remove the lock file"),
                    "remedy missing: {detail}"
                );
            }
            Err(other) => panic!("unexpected error: {other:?}"),
            Ok(_) => panic!("stale lock was acquired"),
        }
    }

    #[test]
    fn manifest_lock_drop_keeps_a_successors_lock_file() {
        let dir = tempfile::tempdir().expect("temporary directory");
        let lock = ManifestLock::acquire(dir.path(), Duration::from_secs(5)).expect("acquire lock");
        let lock_path = dir.path().join(".manifest.lock");
        fs::write(&lock_path, "424242").expect("replace holder with a successor");

        drop(lock);

        assert!(lock_path.exists(), "drop removed the successor's lock");
    }

    #[test]
    fn a_failed_lock_owner_write_is_not_reported_as_acquired() {
        let dir = tempfile::tempdir().expect("temporary directory");
        let lock_path = dir.path().join(".manifest.lock");

        let result = ManifestLock::acquire_inner(dir.path(), Duration::from_secs(5), &|_, _| {
            Err(std::io::Error::other("injected owner write failure"))
        });

        match result {
            Err(JreError::Io(_)) => {}
            Err(other) => panic!("unexpected error: {other:?}"),
            Ok(_) => panic!("failed owner write was reported as acquired"),
        }
        assert!(!lock_path.exists(), "failed owner write left a lock file");
        let again = ManifestLock::acquire(dir.path(), Duration::from_secs(5));
        assert!(again.is_ok(), "failed acquisition left the lock blocked");
    }

    const TEST_JAVA_BYTES: &[u8] = b"java executable";
    const TEST_LICENSE_BYTES: &[u8] = b"license text";
    const TEST_LICENSE_TARGET: &str = "../java.base/LICENSE";
    const TEST_CHAIN_TARGET: &str = "a/b/c/../../../outside";

    fn test_java_path() -> String {
        format!("{TEST_JRE_ROOT}/bin/{}", java_executable_name())
    }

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

    fn stub_response(link: &str, archive: &[u8]) -> Vec<u8> {
        let query = host_asset_query().expect("host query");
        serde_json::to_vec(&serde_json::json!([{
            "release_name": "jdk-21.0.13+11",
            "binary": {
                "os": query.os,
                "architecture": query.arch,
                "image_type": "jre",
                "package": {
                    "link": link,
                    "checksum": hex_digest(&Sha256::digest(archive)),
                },
            },
        }]))
        .expect("serialize response")
    }

    fn stub_fetcher() -> StubFetcher {
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        {
            let mut builder = tar::Builder::new(&mut encoder);
            append_file(&mut builder, &test_java_path(), TEST_JAVA_BYTES);
            builder.finish().expect("finish archive");
        }
        let archive = encoder.finish().expect("finish gzip");
        let link = "https://assets.example/runtime.tar.gz".to_owned();
        let response = stub_response(&link, &archive);
        StubFetcher {
            link,
            response,
            archive,
        }
    }

    fn append_file<W: std::io::Write>(builder: &mut tar::Builder<W>, name: &str, bytes: &[u8]) {
        let mut header = tar::Header::new_gnu();
        header.set_size(bytes.len() as u64);
        header.set_mode(0o644);
        header.set_path(name).expect("set entry path");
        header.set_cksum();
        builder.append(&header, bytes).expect("append entry");
    }

    fn stub_fetcher_with_symlink(target: &str) -> StubFetcher {
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        {
            let mut builder = tar::Builder::new(&mut encoder);
            append_file(&mut builder, &test_java_path(), TEST_JAVA_BYTES);
            append_file(&mut builder, TEST_LICENSE_PATH, TEST_LICENSE_BYTES);
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(tar::EntryType::Symlink);
            header.set_size(0);
            header.set_mode(0o777);
            builder
                .append_link(&mut header, TEST_MODULE_LICENSE_PATH, target)
                .expect("append symlink");
            builder.finish().expect("finish archive");
        }
        let archive = encoder.finish().expect("finish gzip");
        let link = "https://assets.example/runtime.tar.gz".to_owned();
        let response = stub_response(&link, &archive);
        StubFetcher {
            link,
            response,
            archive,
        }
    }

    fn stub_fetcher_with_link_to_staging_sibling() -> StubFetcher {
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        {
            let mut builder = tar::Builder::new(&mut encoder);
            append_file(&mut builder, &test_java_path(), TEST_JAVA_BYTES);
            append_file(&mut builder, "outside.txt", b"outside the runtime");
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(tar::EntryType::Symlink);
            header.set_size(0);
            header.set_mode(0o777);
            builder
                .append_link(&mut header, TEST_EVIL_LINK_PATH, "../outside.txt")
                .expect("append symlink");
            builder.finish().expect("finish archive");
        }
        let archive = encoder.finish().expect("finish gzip");
        let link = "https://assets.example/runtime.tar.gz".to_owned();
        let response = stub_response(&link, &archive);
        StubFetcher {
            link,
            response,
            archive,
        }
    }

    #[test]
    fn install_rejects_a_link_from_the_runtime_root_to_a_staging_sibling() {
        let data_dir = tempfile::TempDir::new().expect("data directory");
        let fetcher = stub_fetcher_with_link_to_staging_sibling();

        let error = install_jre(data_dir.path(), &fetcher)
            .expect_err("link leaving the runtime root is rejected");

        assert!(
            matches!(error, JreError::UnsafeEntry(_)),
            "error: {error:?}"
        );
    }

    #[test]
    fn install_rejects_a_link_that_goes_up_and_back_in_by_the_staging_name() {
        let data_dir = tempfile::TempDir::new().expect("data directory");
        // The link leaves the runtime root and re-enters it by its staging
        // bundle name. That name is gone after the rename to the published
        // directory, so the link would dangle there.
        let fetcher = stub_fetcher_with_symlink("../../../jdk-21-jre/legal/java.base/LICENSE");

        let error = install_jre(data_dir.path(), &fetcher)
            .expect_err("link that only resolves under the staging name is rejected");

        assert!(
            matches!(error, JreError::UnsafeEntry(_)),
            "error: {error:?}"
        );
        assert!(
            read_manifest(data_dir.path())
                .expect("read manifest")
                .is_none()
        );
    }

    #[test]
    fn install_accepts_a_relative_symlink_that_stays_inside_the_archive() {
        let data_dir = tempfile::TempDir::new().expect("data directory");
        let fetcher = stub_fetcher_with_symlink(TEST_LICENSE_TARGET);

        let installed = install_jre(data_dir.path(), &fetcher).expect("install runtime");

        let java = managed_java_path(data_dir.path()).expect("managed java");
        assert!(java.is_file());
        let relative = Path::new(TEST_MODULE_LICENSE_PATH)
            .strip_prefix(TEST_JRE_ROOT)
            .expect("module license path sits inside the runtime root");
        let link = data_dir
            .path()
            .join(JRE_DIR)
            .join(&installed.directory)
            .join(relative);
        assert!(link.is_symlink(), "runtime lost its internal symlink");
        let stored_target = fs::read_link(&link).expect("read stored symlink target");
        assert_eq!(
            stored_target,
            Path::new("..").join("java.base").join("LICENSE")
        );
        assert_eq!(
            fs::read_to_string(&link).expect("read through symlink"),
            str::from_utf8(TEST_LICENSE_BYTES).expect("license bytes are text")
        );
    }

    fn stub_fetcher_with_dir_symlink(symlink_first: bool) -> StubFetcher {
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        {
            let mut builder = tar::Builder::new(&mut encoder);
            if symlink_first {
                append_symlink(&mut builder, "jdk-21-jre/legal/module", "java.base");
            }
            append_file(&mut builder, &test_java_path(), TEST_JAVA_BYTES);
            append_file(&mut builder, TEST_LICENSE_PATH, TEST_LICENSE_BYTES);
            if !symlink_first {
                append_symlink(&mut builder, "jdk-21-jre/legal/module", "java.base");
            }
            builder.finish().expect("finish archive");
        }
        let archive = encoder.finish().expect("finish gzip");
        let link = "https://assets.example/runtime.tar.gz".to_owned();
        let response = stub_response(&link, &archive);
        StubFetcher {
            link,
            response,
            archive,
        }
    }

    #[test]
    fn install_accepts_a_relative_directory_symlink_that_stays_inside_the_archive() {
        let data_dir = tempfile::TempDir::new().expect("data directory");
        let fetcher = stub_fetcher_with_dir_symlink(false);

        let installed = install_jre(data_dir.path(), &fetcher).expect("install runtime");

        let java = managed_java_path(data_dir.path()).expect("managed java");
        assert!(java.is_file());
        let link = data_dir
            .path()
            .join(JRE_DIR)
            .join(&installed.directory)
            .join("legal/module");
        assert!(link.is_symlink(), "runtime lost its internal symlink");
        let stored_target = fs::read_link(&link).expect("read stored symlink target");
        assert_eq!(stored_target, Path::new("java.base"));
        assert!(
            link.is_dir(),
            "directory symlink must resolve to a directory"
        );
        assert_eq!(
            fs::read_to_string(link.join("LICENSE")).expect("read through directory symlink"),
            str::from_utf8(TEST_LICENSE_BYTES).expect("license bytes are text")
        );
    }

    #[test]
    fn install_accepts_a_directory_symlink_listed_before_its_target() {
        let data_dir = tempfile::TempDir::new().expect("data directory");
        let fetcher = stub_fetcher_with_dir_symlink(true);

        let installed = install_jre(data_dir.path(), &fetcher).expect("install runtime");

        let java = managed_java_path(data_dir.path()).expect("managed java");
        assert!(java.is_file());
        let link = data_dir
            .path()
            .join(JRE_DIR)
            .join(&installed.directory)
            .join("legal/module");
        assert!(link.is_symlink(), "runtime lost its internal symlink");
        let stored_target = fs::read_link(&link).expect("read stored symlink target");
        assert_eq!(stored_target, Path::new("java.base"));
        assert!(
            link.is_dir(),
            "directory symlink must resolve to a directory"
        );
        assert_eq!(
            fs::read_to_string(link.join("LICENSE")).expect("read through directory symlink"),
            str::from_utf8(TEST_LICENSE_BYTES).expect("license bytes are text")
        );
    }

    fn stub_fetcher_with_chained_dir_symlink() -> StubFetcher {
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        {
            let mut builder = tar::Builder::new(&mut encoder);
            append_file(&mut builder, &test_java_path(), TEST_JAVA_BYTES);
            append_file(&mut builder, TEST_LICENSE_PATH, TEST_LICENSE_BYTES);
            append_symlink(&mut builder, "jdk-21-jre/legal/link", "module");
            append_symlink(&mut builder, "jdk-21-jre/legal/module", "java.base");
            builder.finish().expect("finish archive");
        }
        let archive = encoder.finish().expect("finish gzip");
        let link = "https://assets.example/runtime.tar.gz".to_owned();
        let response = stub_response(&link, &archive);
        StubFetcher {
            link,
            response,
            archive,
        }
    }

    #[test]
    fn install_accepts_a_chained_directory_symlink() {
        let data_dir = tempfile::TempDir::new().expect("data directory");
        let fetcher = stub_fetcher_with_chained_dir_symlink();

        let installed = install_jre(data_dir.path(), &fetcher).expect("install runtime");

        let java = managed_java_path(data_dir.path()).expect("managed java");
        assert!(java.is_file());
        let link = data_dir
            .path()
            .join(JRE_DIR)
            .join(&installed.directory)
            .join("legal/link");
        assert!(link.is_symlink(), "runtime lost its internal symlink");
        let stored_target = fs::read_link(&link).expect("read stored symlink target");
        assert_eq!(stored_target, Path::new("module"));
        assert!(
            link.is_dir(),
            "directory symlink must resolve to a directory"
        );
        assert_eq!(
            fs::read_to_string(link.join("LICENSE")).expect("read through directory symlink"),
            str::from_utf8(TEST_LICENSE_BYTES).expect("license bytes are text")
        );
    }

    fn stub_fetcher_with_escaping_chain_outside_file(descendant_first: bool) -> StubFetcher {
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        {
            let mut builder = tar::Builder::new(&mut encoder);
            append_file(&mut builder, &test_java_path(), TEST_JAVA_BYTES);
            if descendant_first {
                append_symlink(&mut builder, "jdk-21-jre/evil/victim", "../x");
            }
            append_symlink(&mut builder, TEST_CHAIN_LINK_PATH, "..");
            append_symlink(&mut builder, TEST_EVIL_LINK_PATH, TEST_CHAIN_TARGET);
            if !descendant_first {
                append_symlink(&mut builder, "jdk-21-jre/evil/victim", "../x");
            }
            builder.finish().expect("finish archive");
        }
        let archive = encoder.finish().expect("finish gzip");
        let link = "https://assets.example/runtime.tar.gz".to_owned();
        let response = stub_response(&link, &archive);
        StubFetcher {
            link,
            response,
            archive,
        }
    }

    #[derive(Debug, PartialEq, Eq)]
    enum OutsideKind {
        Directory,
        Symlink(PathBuf),
        File,
    }

    #[derive(Debug, PartialEq, Eq)]
    struct OutsideEntry {
        kind: OutsideKind,
        contents: Vec<u8>,
        mode: Option<u32>,
    }

    fn snapshot_outside_tree(root: &Path) -> Vec<(String, OutsideEntry)> {
        let mut snapshot = Vec::new();
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            let mut entries: Vec<PathBuf> = fs::read_dir(&dir)
                .expect("read outside directory")
                .filter_map(Result::ok)
                .map(|entry| entry.path())
                .collect();
            entries.sort();
            for path in entries {
                let relative = path
                    .strip_prefix(root)
                    .expect("outside entry")
                    .display()
                    .to_string();
                let metadata = path.symlink_metadata().expect("outside metadata");
                #[cfg(unix)]
                let mode = Some(std::os::unix::fs::MetadataExt::mode(&metadata));
                #[cfg(windows)]
                let mode = Some(std::os::windows::fs::MetadataExt::file_attributes(
                    &metadata,
                ));
                #[cfg(not(any(unix, windows)))]
                let mode = None;
                let (kind, contents) = if metadata.file_type().is_symlink() {
                    let target = fs::read_link(&path).expect("outside symlink target");
                    (OutsideKind::Symlink(target), Vec::new())
                } else if metadata.is_dir() {
                    stack.push(path);
                    (OutsideKind::Directory, Vec::new())
                } else {
                    (
                        OutsideKind::File,
                        fs::read(&path).expect("outside file bytes"),
                    )
                };
                snapshot.push((
                    relative,
                    OutsideEntry {
                        kind,
                        contents,
                        mode,
                    },
                ));
            }
        }
        snapshot.sort_by(|left, right| left.0.cmp(&right.0));
        snapshot
    }

    #[test]
    fn install_rejects_a_symlink_under_an_escaping_symlink_without_touching_outside() {
        for descendant_first in [false, true] {
            let data_dir = tempfile::TempDir::new().expect("data directory");
            let outside = data_dir.path().join(JRE_DIR).join("outside");
            fs::create_dir_all(outside.join("subdir")).expect("outside directory");
            fs::write(outside.join("victim"), "keep me").expect("outside file");
            fs::write(outside.join("subdir/nested"), "nested").expect("outside nested file");
            let before = snapshot_outside_tree(&outside);
            let fetcher = stub_fetcher_with_escaping_chain_outside_file(descendant_first);

            let result = install_jre(data_dir.path(), &fetcher);

            assert!(matches!(result, Err(JreError::UnsafeEntry(_))));
            assert_eq!(
                snapshot_outside_tree(&outside),
                before,
                "outside file untouched"
            );
            assert!(
                read_manifest(data_dir.path())
                    .expect("read manifest")
                    .is_none()
            );
        }
    }

    fn stub_fetcher_with_symlink_under_dangling_symlink() -> StubFetcher {
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        {
            let mut builder = tar::Builder::new(&mut encoder);
            append_file(&mut builder, &test_java_path(), TEST_JAVA_BYTES);
            append_symlink(&mut builder, "jdk-21-jre/dirlink/inner", "../real");
            append_symlink(&mut builder, "jdk-21-jre/dirlink", "missingdir");
            builder.finish().expect("finish archive");
        }
        let archive = encoder.finish().expect("finish gzip");
        let link = "https://assets.example/runtime.tar.gz".to_owned();
        let response = stub_response(&link, &archive);
        StubFetcher {
            link,
            response,
            archive,
        }
    }

    #[test]
    fn install_rejects_a_symlink_under_a_dangling_symlink() {
        let data_dir = tempfile::TempDir::new().expect("data directory");
        let fetcher = stub_fetcher_with_symlink_under_dangling_symlink();

        let result = install_jre(data_dir.path(), &fetcher);

        assert!(matches!(result, Err(JreError::UnsafeEntry(_))));
        assert!(
            read_manifest(data_dir.path())
                .expect("read manifest")
                .is_none()
        );
    }

    fn stub_fetcher_with_symlink_replacing_directory() -> StubFetcher {
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        {
            let mut builder = tar::Builder::new(&mut encoder);
            append_file(&mut builder, &test_java_path(), TEST_JAVA_BYTES);
            append_dir(&mut builder, "jdk-21-jre/x");
            append_symlink(&mut builder, "jdk-21-jre/x", "bin");
            builder.finish().expect("finish archive");
        }
        let archive = encoder.finish().expect("finish gzip");
        let link = "https://assets.example/runtime.tar.gz".to_owned();
        let response = stub_response(&link, &archive);
        StubFetcher {
            link,
            response,
            archive,
        }
    }

    #[test]
    fn install_rejects_a_symlink_replacing_a_directory_entry() {
        let data_dir = tempfile::TempDir::new().expect("data directory");
        let fetcher = stub_fetcher_with_symlink_replacing_directory();

        let result = install_jre(data_dir.path(), &fetcher);

        assert!(matches!(result, Err(JreError::UnsafeEntry(_))));
        assert!(
            read_manifest(data_dir.path())
                .expect("read manifest")
                .is_none()
        );
    }

    fn append_dir<W: std::io::Write>(builder: &mut tar::Builder<W>, name: &str) {
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Directory);
        header.set_size(0);
        header.set_mode(0o755);
        header.set_path(name).expect("set entry path");
        header.set_cksum();
        builder.append(&header, &[][..]).expect("append directory");
    }

    fn dependency_plan(entry: &Path, link: &Path, pending: &[PathBuf]) -> SymlinkPlan {
        let mut by_path: HashMap<PathBuf, usize> = HashMap::new();
        for (index, path) in pending.iter().enumerate() {
            by_path.insert(normalized_entry_path(path), index);
        }
        symlink_dependencies(entry, link, &by_path)
    }

    #[test]
    fn symlink_dependencies_wait_for_a_pending_component_cancelled_by_parent() {
        // The `p` component is cancelled by the following `..`, but the
        // link still waits for the pending symlink at `p`.
        let plan = dependency_plan(
            Path::new("jdk/a/link"),
            Path::new("../p/../realdir"),
            &[PathBuf::from("jdk/a/link"), PathBuf::from("jdk/p")],
        );
        assert!(plan.dependencies.contains(&1));
        let plan = dependency_plan(
            Path::new("jdk/link"),
            Path::new("realdir"),
            &[PathBuf::from("jdk/link")],
        );
        assert!(plan.dependencies.is_empty());
        assert_eq!(plan.target, Some(PathBuf::from("jdk/realdir")));
        let plan = dependency_plan(
            Path::new("jdk/legal/link"),
            Path::new("module"),
            &[
                PathBuf::from("jdk/legal/link"),
                PathBuf::from("jdk/legal/module"),
            ],
        );
        assert!(plan.dependencies.contains(&1));
        let plan = dependency_plan(
            Path::new("jdk/link"),
            Path::new("../../outside"),
            &[PathBuf::from("jdk/link")],
        );
        assert_eq!(plan.target, None);
        let plan = dependency_plan(
            Path::new("./jdk/a/link"),
            Path::new("../p/../realdir"),
            &[PathBuf::from("jdk/a/link"), PathBuf::from("jdk/p")],
        );
        assert!(plan.dependencies.contains(&1));
        let plan = dependency_plan(
            Path::new("./jdk/dirlink/inner"),
            Path::new("../real"),
            &[
                PathBuf::from("jdk/dirlink/inner"),
                PathBuf::from("jdk/dirlink"),
            ],
        );
        assert!(plan.dependencies.contains(&1));
    }

    #[test]
    fn recorded_symlink_kind_uses_collected_entries_for_dangling_targets() {
        let directories = [
            PathBuf::from("jdk/legal/empty-dir"),
            PathBuf::from("jdk/legal/java.base"),
        ];
        let files = [
            PathBuf::from("jdk/legal/java.base/LICENSE"),
            PathBuf::from("jdk/legal/real-file.txt"),
            PathBuf::from("jdk/legal/implied/NOTES"),
        ];
        let symlinks = [
            (
                PathBuf::from("jdk/legal/module"),
                PathBuf::from("java.base"),
            ),
            (PathBuf::from("jdk/legal/link"), PathBuf::from("module")),
        ];
        let directory_set: HashSet<PathBuf> = directories.iter().cloned().collect();
        let file_set: HashSet<PathBuf> = files.iter().cloned().collect();
        let mut implied_directories: HashSet<PathBuf> = HashSet::new();
        for path in directories
            .iter()
            .chain(&files)
            .chain(symlinks.iter().map(|(path, _)| path))
        {
            implied_directories.extend(path.ancestors().skip(1).map(Path::to_path_buf));
        }
        let link_targets: HashMap<PathBuf, PathBuf> = symlinks.iter().cloned().collect();
        // The empty directory is a collected entry but nothing is on disk
        // in this test, so a disk check would guess a file symlink.
        assert_eq!(
            recorded_target_kind(
                Path::new("jdk/legal/dirlink"),
                Path::new("empty-dir"),
                &directory_set,
                &file_set,
                &implied_directories,
                &link_targets,
            ),
            SymlinkTargetKind::Directory
        );
        assert_eq!(
            recorded_target_kind(
                Path::new("jdk/legal/impliedlink"),
                Path::new("implied"),
                &directory_set,
                &file_set,
                &implied_directories,
                &link_targets,
            ),
            SymlinkTargetKind::Directory
        );
        assert_eq!(
            recorded_target_kind(
                Path::new("jdk/legal/filelink"),
                Path::new("real-file.txt"),
                &directory_set,
                &file_set,
                &implied_directories,
                &link_targets,
            ),
            SymlinkTargetKind::File
        );
        assert_eq!(
            recorded_target_kind(
                Path::new("jdk/legal/link"),
                Path::new("module"),
                &directory_set,
                &file_set,
                &implied_directories,
                &link_targets,
            ),
            SymlinkTargetKind::Directory
        );
        assert_eq!(
            recorded_target_kind(
                Path::new("jdk/legal/throughlink"),
                Path::new("module/LICENSE"),
                &directory_set,
                &file_set,
                &implied_directories,
                &link_targets,
            ),
            SymlinkTargetKind::File
        );
        assert_eq!(
            recorded_target_kind(
                Path::new("jdk/legal/missinglink"),
                Path::new("missing"),
                &directory_set,
                &file_set,
                &implied_directories,
                &link_targets,
            ),
            SymlinkTargetKind::Unknown
        );
        // Recorded kinds win over the disk state; unknown kinds keep the
        // previous fallback of checking the target on disk.
        assert!(windows_symlink_is_dir(SymlinkTargetKind::Directory, false));
        assert!(!windows_symlink_is_dir(SymlinkTargetKind::File, true));
        assert!(windows_symlink_is_dir(SymlinkTargetKind::Unknown, true));
        assert!(!windows_symlink_is_dir(SymlinkTargetKind::Unknown, false));
    }

    fn stub_fetcher_with_cyclic_parent_symlink() -> StubFetcher {
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        {
            let mut builder = tar::Builder::new(&mut encoder);
            append_file(&mut builder, &test_java_path(), TEST_JAVA_BYTES);
            append_symlink(&mut builder, "jdk-21-jre/dirlink/inner", "../real");
            append_symlink(&mut builder, "jdk-21-jre/dirlink", "dirlink");
            builder.finish().expect("finish archive");
        }
        let archive = encoder.finish().expect("finish gzip");
        let link = "https://assets.example/runtime.tar.gz".to_owned();
        let response = stub_response(&link, &archive);
        StubFetcher {
            link,
            response,
            archive,
        }
    }

    #[test]
    fn extract_rejects_a_cyclic_symlink_without_materializing_its_parent() {
        let fetcher = stub_fetcher_with_cyclic_parent_symlink();
        let stage = tempfile::TempDir::new().expect("stage directory");

        let result = extract_archive(ArchiveKind::TarGz, &fetcher.archive, stage.path());

        assert!(matches!(result, Err(JreError::UnsafeEntry(_))));
        assert!(
            stage
                .path()
                .join("jdk-21-jre/dirlink")
                .symlink_metadata()
                .is_err(),
            "parent symlink must not be materialized as a directory"
        );
    }

    fn stub_fetcher_with_prefixed_cyclic_parent_symlink() -> StubFetcher {
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        {
            let mut builder = tar::Builder::new(&mut encoder);
            append_file(&mut builder, &test_java_path(), TEST_JAVA_BYTES);
            append_symlink(&mut builder, "./jdk-21-jre/dirlink/inner", "../real");
            append_symlink(&mut builder, "jdk-21-jre/dirlink", "dirlink");
            builder.finish().expect("finish archive");
        }
        let archive = encoder.finish().expect("finish gzip");
        let link = "https://assets.example/runtime.tar.gz".to_owned();
        let response = stub_response(&link, &archive);
        StubFetcher {
            link,
            response,
            archive,
        }
    }

    #[test]
    fn extract_rejects_a_prefixed_cyclic_symlink_without_materializing_its_parent() {
        let fetcher = stub_fetcher_with_prefixed_cyclic_parent_symlink();
        let stage = tempfile::TempDir::new().expect("stage directory");

        let result = extract_archive(ArchiveKind::TarGz, &fetcher.archive, stage.path());

        assert!(matches!(result, Err(JreError::UnsafeEntry(_))));
        assert!(
            stage
                .path()
                .join("jdk-21-jre/dirlink")
                .symlink_metadata()
                .is_err(),
            "parent symlink must not be materialized as a directory"
        );
    }

    #[test]
    fn symlink_dependencies_wait_for_a_pending_duplicate_destination() {
        let stage = tempfile::TempDir::new().expect("stage directory");
        let root = stage.path().join("jdk");
        fs::create_dir_all(root.join("realdir")).expect("real directory");
        fs::write(root.join("p"), "file").expect("intermediate file");
        fs::write(root.join("realdir/keep"), TEST_LICENSE_BYTES).expect("kept file");
        let orders: Vec<Vec<PathBuf>> = vec![
            vec![PathBuf::from("jdk/q"), PathBuf::from("jdk/p")],
            vec![PathBuf::from("jdk/p"), PathBuf::from("jdk/q")],
        ];
        for pending in &orders {
            let duplicate = pending
                .iter()
                .position(|path| path == Path::new("jdk/p"))
                .expect("pending duplicate destination");
            let plan = dependency_plan(Path::new("jdk/q"), Path::new("p"), pending);
            assert!(plan.dependencies.contains(&duplicate));
        }
        let plan = dependency_plan(
            Path::new("jdk/q"),
            Path::new("p"),
            &[PathBuf::from("jdk/q")],
        );
        assert!(plan.dependencies.is_empty());
        assert_eq!(plan.target, Some(PathBuf::from("jdk/p")));
        assert!(stage.path().join("jdk/p").symlink_metadata().is_ok());
    }

    #[test]
    fn duplicate_destination_yields_one_planner_dependency_per_destination() {
        let mut pending = vec![PathBuf::from("jdk/q")];
        pending.extend((0..32).map(|_| PathBuf::from("jdk/p")));
        let plan = dependency_plan(Path::new("jdk/q"), Path::new("p"), &pending);
        assert_eq!(plan.dependencies, vec![32]);

        let plan = dependency_plan(
            Path::new("jdk/dir/inner"),
            Path::new("../real"),
            &[
                PathBuf::from("jdk/dir/inner"),
                PathBuf::from("jdk/dir"),
                PathBuf::from("jdk/dir"),
            ],
        );
        assert_eq!(plan.dependencies, vec![2]);
    }

    fn stub_fetcher_with_duplicate_destination_symlink() -> StubFetcher {
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        {
            let mut builder = tar::Builder::new(&mut encoder);
            append_file(&mut builder, &test_java_path(), TEST_JAVA_BYTES);
            append_file(&mut builder, "jdk-21-jre/p", b"replaced file");
            append_file(&mut builder, "jdk-21-jre/realdir/keep", TEST_LICENSE_BYTES);
            append_symlink(&mut builder, "jdk-21-jre/q", "p");
            append_symlink(&mut builder, "jdk-21-jre/p", "realdir");
            builder.finish().expect("finish archive");
        }
        let archive = encoder.finish().expect("finish gzip");
        let link = "https://assets.example/runtime.tar.gz".to_owned();
        let response = stub_response(&link, &archive);
        StubFetcher {
            link,
            response,
            archive,
        }
    }

    fn stub_fetcher_with_duplicate_dir_flip() -> StubFetcher {
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        {
            let mut builder = tar::Builder::new(&mut encoder);
            append_file(&mut builder, &test_java_path(), TEST_JAVA_BYTES);
            append_file(&mut builder, "jdk-21-jre/LICENSE", TEST_LICENSE_BYTES);
            append_file(&mut builder, "jdk-21-jre/realdir/keep", TEST_LICENSE_BYTES);
            append_symlink(&mut builder, "jdk-21-jre/dir", "missing-dir");
            append_symlink(&mut builder, "jdk-21-jre/dir/inner", "../LICENSE");
            append_symlink(&mut builder, "jdk-21-jre/dir", "realdir");
            builder.finish().expect("finish archive");
        }
        let archive = encoder.finish().expect("finish gzip");
        let link = "https://assets.example/runtime.tar.gz".to_owned();
        let response = stub_response(&link, &archive);
        StubFetcher {
            link,
            response,
            archive,
        }
    }

    #[test]
    fn install_keeps_a_dependent_reachable_when_a_duplicate_winner_replaces_a_parked_link() {
        let data_dir = tempfile::TempDir::new().expect("data directory");
        let fetcher = stub_fetcher_with_duplicate_dir_flip();

        let installed = install_jre(data_dir.path(), &fetcher).expect("install runtime");

        let root = data_dir.path().join(JRE_DIR).join(&installed.directory);
        assert_eq!(
            fs::read_link(root.join("dir")).expect("read winning duplicate target"),
            Path::new("realdir")
        );
        assert_eq!(
            fs::read_to_string(root.join("dir/inner"))
                .expect("read dependent through the winning duplicate"),
            str::from_utf8(TEST_LICENSE_BYTES).expect("license bytes are text")
        );
    }

    fn stub_fetcher_with_duplicate_direct_flip() -> StubFetcher {
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        {
            let mut builder = tar::Builder::new(&mut encoder);
            append_file(&mut builder, &test_java_path(), TEST_JAVA_BYTES);
            append_file(&mut builder, "jdk-21-jre/real.txt", b"real bytes");
            append_symlink(&mut builder, "jdk-21-jre/p", "missing");
            append_symlink(&mut builder, "jdk-21-jre/q", "p");
            append_symlink(&mut builder, "jdk-21-jre/p", "real.txt");
            builder.finish().expect("finish archive");
        }
        let archive = encoder.finish().expect("finish gzip");
        let link = "https://assets.example/runtime.tar.gz".to_owned();
        let response = stub_response(&link, &archive);
        StubFetcher {
            link,
            response,
            archive,
        }
    }

    #[test]
    fn install_keeps_a_direct_dependent_on_the_winning_duplicate_target() {
        let data_dir = tempfile::TempDir::new().expect("data directory");
        let fetcher = stub_fetcher_with_duplicate_direct_flip();

        let installed = install_jre(data_dir.path(), &fetcher).expect("install runtime");

        let root = data_dir.path().join(JRE_DIR).join(&installed.directory);
        assert_eq!(
            fs::read_link(root.join("p")).expect("read winning duplicate target"),
            Path::new("real.txt")
        );
        assert_eq!(
            fs::read_to_string(root.join("q")).expect("read through direct dependent"),
            "real bytes"
        );
    }

    fn stub_fetcher_with_duplicate_loser_cycle() -> StubFetcher {
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        {
            let mut builder = tar::Builder::new(&mut encoder);
            append_file(&mut builder, &test_java_path(), TEST_JAVA_BYTES);
            append_file(&mut builder, "jdk-21-jre/real.txt", b"real bytes");
            append_symlink(&mut builder, "jdk-21-jre/a", "b");
            append_symlink(&mut builder, "jdk-21-jre/b", "a");
            append_symlink(&mut builder, "jdk-21-jre/a", "real.txt");
            builder.finish().expect("finish archive");
        }
        let archive = encoder.finish().expect("finish gzip");
        let link = "https://assets.example/runtime.tar.gz".to_owned();
        let response = stub_response(&link, &archive);
        StubFetcher {
            link,
            response,
            archive,
        }
    }

    #[test]
    fn install_ignores_a_duplicate_cycle_through_a_non_winner() {
        let data_dir = tempfile::TempDir::new().expect("data directory");
        let fetcher = stub_fetcher_with_duplicate_loser_cycle();

        let installed = install_jre(data_dir.path(), &fetcher).expect("install runtime");

        let root = data_dir.path().join(JRE_DIR).join(&installed.directory);
        assert_eq!(
            fs::read_link(root.join("a")).expect("read winning duplicate target"),
            Path::new("real.txt")
        );
        assert_eq!(
            fs::read_to_string(root.join("a")).expect("read through winning duplicate"),
            "real bytes"
        );
        assert_eq!(
            fs::read_to_string(root.join("b")).expect("read through the dependent link"),
            "real bytes"
        );
    }

    #[test]
    fn install_resolves_a_symlink_through_a_replaced_duplicate_destination() {
        let data_dir = tempfile::TempDir::new().expect("data directory");
        let fetcher = stub_fetcher_with_duplicate_destination_symlink();

        let installed = install_jre(data_dir.path(), &fetcher).expect("install runtime");

        let link = data_dir
            .path()
            .join(JRE_DIR)
            .join(&installed.directory)
            .join("q");
        assert!(link.is_symlink(), "runtime lost its internal symlink");
        assert_eq!(
            fs::read_link(&link).expect("read stored symlink target"),
            Path::new("p")
        );
        assert!(
            link.is_dir(),
            "directory symlink must resolve to a directory"
        );
        assert_eq!(
            fs::read_to_string(link.join("keep")).expect("read through replaced destination"),
            str::from_utf8(TEST_LICENSE_BYTES).expect("license bytes are text")
        );
    }

    fn append_symlink<W: std::io::Write>(builder: &mut tar::Builder<W>, name: &str, target: &str) {
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Symlink);
        header.set_size(0);
        header.set_mode(0o777);
        builder
            .append_link(&mut header, name, target)
            .expect("append symlink");
    }

    fn stub_fetcher_with_link_chain() -> StubFetcher {
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        {
            let mut builder = tar::Builder::new(&mut encoder);
            append_file(&mut builder, &test_java_path(), TEST_JAVA_BYTES);
            append_symlink(&mut builder, TEST_CHAIN_LINK_PATH, "..");
            append_symlink(&mut builder, TEST_EVIL_LINK_PATH, TEST_CHAIN_TARGET);
            builder.finish().expect("finish archive");
        }
        let archive = encoder.finish().expect("finish gzip");
        let link = "https://assets.example/runtime.tar.gz".to_owned();
        let response = stub_response(&link, &archive);
        StubFetcher {
            link,
            response,
            archive,
        }
    }

    #[test]
    fn install_rejects_a_symlink_chain_that_leaves_the_archive() {
        let data_dir = tempfile::TempDir::new().expect("data directory");
        let fetcher = stub_fetcher_with_link_chain();

        let result = install_jre(data_dir.path(), &fetcher);

        assert!(matches!(result, Err(JreError::UnsafeEntry(_))));
        assert!(
            read_manifest(data_dir.path())
                .expect("read manifest")
                .is_none()
        );
    }

    #[test]
    fn install_rejects_a_symlink_that_leaves_the_archive() {
        let data_dir = tempfile::TempDir::new().expect("data directory");
        let fetcher = stub_fetcher_with_symlink("../../../../outside/LICENSE");

        let result = install_jre(data_dir.path(), &fetcher);

        assert!(matches!(result, Err(JreError::UnsafeEntry(_))));
        assert!(
            read_manifest(data_dir.path())
                .expect("read manifest")
                .is_none()
        );
    }

    #[test]
    fn guard_link_rejects_an_absolute_target() {
        let result = guard_link(
            Path::new("jdk-21-jre/legal/module/LICENSE"),
            Path::new("/outside/LICENSE"),
            false,
        );

        assert!(matches!(result, Err(JreError::UnsafeEntry(_))));
    }

    #[test]
    fn guard_link_rejects_a_target_with_a_windows_separator() {
        let result = guard_link(
            Path::new("jdk-21-jre/legal/module/LICENSE"),
            Path::new("..\\outside\\LICENSE"),
            false,
        );

        assert!(matches!(result, Err(JreError::UnsafeEntry(_))));
    }

    #[test]
    fn guard_link_rejects_a_hard_link_that_leaves_the_archive() {
        let result = guard_link(
            Path::new("jdk-21-jre/legal/module/LICENSE"),
            Path::new("../../outside/LICENSE"),
            true,
        );

        assert!(matches!(result, Err(JreError::UnsafeEntry(_))));
    }

    #[test]
    fn install_rejects_an_absolute_symlink_target() {
        let data_dir = tempfile::TempDir::new().expect("data directory");
        let fetcher = stub_fetcher_with_symlink("/outside/LICENSE");

        let result = install_jre(data_dir.path(), &fetcher);

        assert!(matches!(result, Err(JreError::UnsafeEntry(_))));
        assert!(
            read_manifest(data_dir.path())
                .expect("read manifest")
                .is_none()
        );
    }

    fn stub_fetcher_with_hard_link(target: &str) -> StubFetcher {
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        {
            let mut builder = tar::Builder::new(&mut encoder);
            append_file(&mut builder, &test_java_path(), TEST_JAVA_BYTES);
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(tar::EntryType::Link);
            header.set_size(0);
            header.set_mode(0o644);
            builder
                .append_link(&mut header, TEST_MODULE_LICENSE_PATH, target)
                .expect("append hard link");
            builder.finish().expect("finish archive");
        }
        let archive = encoder.finish().expect("finish gzip");
        let link = "https://assets.example/runtime.tar.gz".to_owned();
        let response = stub_response(&link, &archive);
        StubFetcher {
            link,
            response,
            archive,
        }
    }

    #[test]
    fn install_rejects_a_hard_link_that_leaves_the_archive() {
        let data_dir = tempfile::TempDir::new().expect("data directory");
        let fetcher = stub_fetcher_with_hard_link("../../outside/LICENSE");

        let result = install_jre(data_dir.path(), &fetcher);

        assert!(matches!(result, Err(JreError::UnsafeEntry(_))));
        assert!(
            read_manifest(data_dir.path())
                .expect("read manifest")
                .is_none()
        );
    }

    #[test]
    fn install_keeps_a_dangling_symlink_whose_target_stays_inside_the_archive() {
        let data_dir = tempfile::TempDir::new().expect("data directory");
        let fetcher = stub_fetcher_with_symlink("missing.txt");

        let installed = install_jre(data_dir.path(), &fetcher).expect("install runtime");

        let link = data_dir
            .path()
            .join(JRE_DIR)
            .join(installed.directory)
            .join("legal/module/LICENSE");
        assert!(link.is_symlink());
        assert!(!link.exists());
        assert!(
            read_manifest(data_dir.path())
                .expect("read manifest")
                .is_some()
        );
    }

    #[test]
    fn extract_resolves_a_long_symlink_chain_within_a_bounded_time() {
        const LINKS: usize = 1000;
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        {
            let mut builder = tar::Builder::new(&mut encoder);
            append_file(&mut builder, "jdk-21-jre/real.txt", b"real");
            // Reversed archive order: the last link in the chain comes first,
            // so each link depends on the next one listed.
            for index in (0..LINKS).rev() {
                let target = if index + 1 < LINKS {
                    format!("link-{}", index + 1)
                } else {
                    "real.txt".to_owned()
                };
                append_symlink(&mut builder, &format!("jdk-21-jre/link-{index}"), &target);
            }
            builder.finish().expect("finish archive");
        }
        let archive = encoder.finish().expect("finish gzip");
        let stage = tempfile::TempDir::new().expect("stage directory");

        let started = Instant::now();
        extract_archive(ArchiveKind::TarGz, &archive, stage.path()).expect("extract archive");
        let elapsed = started.elapsed();

        assert!(
            elapsed < Duration::from_secs(10),
            "extracting a {LINKS}-link chain took {elapsed:?}"
        );
        for index in 0..LINKS {
            let link = stage.path().join(format!("jdk-21-jre/link-{index}"));
            let expected = if index + 1 < LINKS {
                PathBuf::from(format!("link-{}", index + 1))
            } else {
                PathBuf::from("real.txt")
            };
            assert_eq!(
                fs::read_link(&link).expect("read stored symlink target"),
                expected,
                "link-{index} target"
            );
        }
        let last = stage.path().join(format!("jdk-21-jre/link-{}", LINKS - 1));
        assert_eq!(
            fs::read_to_string(&last).expect("read through last link"),
            "real"
        );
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
    fn unreadable_manifest_keeps_the_previous_runtime_on_failed_replacement() {
        let data_dir = tempfile::TempDir::new().expect("data directory");
        let fetcher = stub_fetcher();
        install_jre(data_dir.path(), &fetcher).expect("install first runtime");
        let before = read_manifest(data_dir.path())
            .expect("read manifest")
            .expect("manifest after first install");
        let manifest_path = data_dir.path().join(JRE_DIR).join(MANIFEST_FILE);
        let original_manifest = fs::read(&manifest_path).expect("read manifest bytes");
        let previous_java = data_dir
            .path()
            .join(JRE_DIR)
            .join(&before.directory)
            .join("bin")
            .join(java_executable_name());
        assert!(previous_java.is_file(), "previous java missing before test");

        fs::write(&manifest_path, b"not a manifest").expect("corrupt manifest");

        let result = install_jre_inner(data_dir.path(), &fetcher, &|_, _| {
            Err(JreError::Manifest("injected failure".to_owned()))
        });

        let message = match &result {
            Err(JreError::Manifest(message)) => message,
            other => panic!("unreadable manifest did not fail closed: {other:?}"),
        };
        assert!(
            previous_java.is_file(),
            "previous runtime was swept after an unreadable manifest: {}",
            previous_java.display()
        );
        assert_eq!(
            fs::read(&previous_java).expect("read previous java"),
            TEST_JAVA_BYTES
        );
        assert!(
            message.contains(MANIFEST_FILE),
            "error did not name the manifest: {message}"
        );
        assert!(
            !message.contains("injected failure"),
            "error came from the injected writer, not the manifest read: {message}"
        );

        fs::write(&manifest_path, &original_manifest).expect("restore manifest");
        assert_eq!(
            read_manifest(data_dir.path()).expect("read restored manifest"),
            Some(before)
        );
        assert!(
            managed_java_path(data_dir.path())
                .expect("managed java after restore")
                .is_file()
        );
    }

    #[test]
    fn manifest_io_error_keeps_the_previous_runtime_on_failed_replacement() {
        let data_dir = tempfile::TempDir::new().expect("data directory");
        let fetcher = stub_fetcher();
        install_jre(data_dir.path(), &fetcher).expect("install first runtime");
        let before = read_manifest(data_dir.path())
            .expect("read manifest")
            .expect("manifest after first install");
        let manifest_path = data_dir.path().join(JRE_DIR).join(MANIFEST_FILE);
        let previous_java = data_dir
            .path()
            .join(JRE_DIR)
            .join(&before.directory)
            .join("bin")
            .join(java_executable_name());
        assert!(previous_java.is_file(), "previous java missing before test");

        fs::remove_file(&manifest_path).expect("remove manifest file");
        fs::create_dir(&manifest_path).expect("replace manifest with a directory");

        let result = install_jre_inner(data_dir.path(), &fetcher, &|_, _| {
            Err(JreError::Manifest("injected failure".to_owned()))
        });

        let message = match &result {
            Err(JreError::Manifest(message)) => message,
            other => panic!("unreadable manifest did not fail closed: {other:?}"),
        };
        assert!(
            previous_java.is_file(),
            "previous runtime was swept after an unreadable manifest: {}",
            previous_java.display()
        );
        assert_eq!(
            fs::read(&previous_java).expect("read previous java"),
            TEST_JAVA_BYTES
        );
        assert!(
            message.contains(MANIFEST_FILE),
            "error did not name the manifest: {message}"
        );
        assert!(
            !message.contains("injected failure"),
            "error came from the injected writer, not the manifest read: {message}"
        );
    }

    #[test]
    fn install_succeeds_when_an_unrelated_runtime_cannot_be_swept() {
        let data_dir = tempfile::TempDir::new().expect("data directory");
        let fetcher = stub_fetcher();
        install_jre(data_dir.path(), &fetcher).expect("install first runtime");

        let unrelated = data_dir.path().join(JRE_DIR).join("unrelated-old");
        fs::create_dir_all(&unrelated).expect("create unrelated runtime");
        fs::write(unrelated.join("keep"), b"keep").expect("seed unrelated runtime");

        // Inject the sweep failure at the removal seam instead of relying on
        // directory permission bits, which a privileged test runner bypasses.
        let attempted = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let attempted_in_hook = attempted.clone();
        let installed = install_jre_with_publish_hook(
            data_dir.path(),
            &fetcher,
            &write_manifest,
            &|| Ok(()),
            &move |path, is_dir| {
                attempted_in_hook
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .push(path.to_path_buf());
                if path.file_name().is_some_and(|name| name == "unrelated-old") {
                    Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "injected sweep failure",
                    ))
                } else {
                    remove_sweep_entry(path, is_dir)
                }
            },
        )
        .expect("fresh-name install succeeds despite the unrelated sweep failure");
        assert!(
            attempted
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .contains(&unrelated),
            "sweep never attempted to remove the unrelated runtime"
        );

        let java = managed_java_path(data_dir.path()).expect("managed java");
        assert_eq!(
            java.parent().and_then(Path::parent),
            Some(
                data_dir
                    .path()
                    .join(JRE_DIR)
                    .join(&installed.directory)
                    .as_path()
            )
        );
        assert!(
            java.is_file(),
            "newly installed java is missing: {}",
            java.display()
        );
        assert!(
            unrelated.join("keep").is_file(),
            "unrelated runtime vanished even though it could not be swept"
        );
    }

    #[test]
    fn crash_before_publish_keeps_the_manifest_executable_on_same_version_reinstall() {
        let data_dir = tempfile::TempDir::new().expect("data directory");
        let fetcher = stub_fetcher();
        install_jre(data_dir.path(), &fetcher).expect("install first runtime");
        let before = read_manifest(data_dir.path()).expect("read manifest");

        let result = install_jre_with_publish_hook(
            data_dir.path(),
            &fetcher,
            &write_manifest,
            &|| Err(JreError::Io("simulated crash before publish".to_owned())),
            &remove_sweep_entry,
        );

        assert!(
            matches!(result, Err(JreError::Io(_))),
            "crash seam did not abort the reinstall: {result:?}"
        );
        assert_eq!(
            read_manifest(data_dir.path()).expect("read manifest"),
            before
        );
        let java = managed_java_path(data_dir.path()).expect("managed java");
        assert!(
            java.is_file(),
            "manifest executable missing after crash: {}",
            java.display()
        );
        assert_eq!(
            fs::read(&java).expect("read java"),
            TEST_JAVA_BYTES,
            "manifest executable is not the complete previous runtime"
        );

        // The hook above returns an orderly error, so the failed install
        // drops its cleanup guards and leaves nothing behind. A killed
        // installer leaves its staging directory in the runtime root
        // instead; seed that leftover so the retry must sweep it.
        let stale_staging = data_dir
            .path()
            .join(JRE_DIR)
            .join(".stage-killed-installer");
        fs::create_dir_all(&stale_staging).expect("seed stale staging directory");
        fs::write(stale_staging.join("leftover"), b"killed installer staging")
            .expect("seed stale staging contents");
        assert!(
            stale_staging.exists(),
            "stale staging was not seeded before the retry"
        );

        let installed = install_jre(data_dir.path(), &fetcher).expect("install after crash");
        assert!(
            !stale_staging.exists(),
            "retry left the killed installer's stale staging behind"
        );
        assert_eq!(
            read_manifest(data_dir.path()).expect("read manifest"),
            Some(installed)
        );
        let java = managed_java_path(data_dir.path()).expect("managed java");
        assert!(
            java.is_file(),
            "reinstalled executable missing: {}",
            java.display()
        );
        assert_eq!(fs::read(&java).expect("read java"), TEST_JAVA_BYTES);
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

    #[test]
    fn fetch_with_headers_sends_the_given_headers() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind local listener");
        let address = listener.local_addr().expect("listener address");
        let (sent, received) = mpsc::channel::<String>();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept connection");
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .expect("set read timeout");
            let mut head = Vec::new();
            let mut buffer = [0u8; 1024];
            while !head.windows(4).any(|window| window == b"\r\n\r\n") {
                let count = stream.read(&mut buffer).expect("read request head");
                if count == 0 {
                    break;
                }
                head.extend_from_slice(&buffer[..count]);
            }
            let _ = sent.send(String::from_utf8_lossy(&head).into_owned());
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhello");
        });

        let headers = vec![("Referer".to_owned(), "https://site.test/".to_owned())];
        let body = HttpFetcher
            .fetch_with_headers(&format!("http://{address}/page.webp"), &headers)
            .expect("fetch with headers succeeds");

        assert_eq!(body, b"hello");
        let head = received.recv().expect("server captured the request head");
        assert!(
            head.to_lowercase().contains("referer: https://site.test/"),
            "request head does not carry the referer:\n{head}"
        );
        let _ = server.join();
    }

    fn serve_head_then_respond(
        response: Vec<u8>,
    ) -> (String, mpsc::Receiver<String>, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind local listener");
        let address = listener.local_addr().expect("listener address");
        let (sent, received) = mpsc::channel::<String>();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept connection");
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .expect("set read timeout");
            let mut head = Vec::new();
            let mut buffer = [0u8; 1024];
            while !head.windows(4).any(|window| window == b"\r\n\r\n") {
                let count = stream.read(&mut buffer).expect("read request head");
                if count == 0 {
                    break;
                }
                head.extend_from_slice(&buffer[..count]);
            }
            let _ = sent.send(String::from_utf8_lossy(&head).into_owned());
            let _ = stream.write_all(&response);
        });
        (format!("http://{address}"), received, server)
    }

    #[test]
    fn headers_for_cross_origin_keeps_only_the_allowlist_and_downgrades_referer() {
        let headers = vec![
            ("Authorization".to_owned(), "Bearer secret".to_owned()),
            ("ApiKey".to_owned(), "key-secret".to_owned()),
            ("X-Access-Key".to_owned(), "other-secret".to_owned()),
            ("User-Agent".to_owned(), "reader/1".to_owned()),
            (
                "Referer".to_owned(),
                "https://site.test/chapter?token=abc".to_owned(),
            ),
        ];
        assert_eq!(
            headers_for_cross_origin(
                "https://cdn.test/cover.jpg",
                "https://site.test/chapter",
                &headers,
            ),
            vec![
                ("User-Agent".to_owned(), "reader/1".to_owned()),
                ("Referer".to_owned(), "https://site.test:443".to_owned()),
            ]
        );
        assert_eq!(
            headers_for_cross_origin(
                "https://site.test:443/cover.jpg",
                "https://site.test/chapter",
                &headers,
            ),
            headers
        );
        assert_eq!(
            origin_of("https://user@Site.Test:8443/a?x=1"),
            Some("https://site.test:8443".to_owned())
        );
    }

    #[test]
    fn resolve_redirect_handles_relative_query_and_fragment_locations() {
        let cases = [
            ("https://host", "final.jpg", "https://host/final.jpg"),
            ("https://host/a/b.jpg", "c.jpg", "https://host/a/c.jpg"),
            (
                "https://host/a/b.jpg?old=1",
                "c.jpg",
                "https://host/a/c.jpg",
            ),
            ("https://host/a/b.jpg", "../x.jpg", "https://host/x.jpg"),
            ("https://host/a/b.jpg", "./c.jpg", "https://host/a/c.jpg"),
            (
                "https://host/a/b.jpg",
                "?page=2",
                "https://host/a/b.jpg?page=2",
            ),
            ("https://host/a/b.jpg", "#frag", "https://host/a/b.jpg"),
            (
                "https://host/a/b.jpg",
                "/redir?u=https://x.test/",
                "https://host/redir?u=https://x.test/",
            ),
            (
                "https://host/a/b.jpg",
                "//cdn.test/x.jpg",
                "https://cdn.test/x.jpg",
            ),
            (
                "https://host/a/b.jpg",
                "https://cdn.test/x.jpg",
                "https://cdn.test/x.jpg",
            ),
            ("https://host", "/x.jpg", "https://host/x.jpg"),
        ];
        for (current, location, expected) in cases {
            assert_eq!(
                resolve_redirect(current, location).expect("resolve redirect"),
                expected,
                "{current} + {location}"
            );
        }
    }

    #[test]
    fn resolve_redirect_preserves_empty_path_segments() {
        let cases = [
            ("https://host/", "a//b", "https://host/a//b"),
            (
                "https://host/a/b.jpg",
                "c//d.jpg",
                "https://host/a/c//d.jpg",
            ),
            ("https://host/a/b.jpg", "/x//y.jpg", "https://host/x//y.jpg"),
            (
                "https://host/a/b.jpg",
                "/x///y.jpg",
                "https://host/x///y.jpg",
            ),
            ("https://host/a/b.jpg", "/x//y/", "https://host/x//y/"),
            ("https://host/a/b.jpg", "c//", "https://host/a/c//"),
            (
                "https://host/a/b.jpg",
                "/x//y.jpg?a//b",
                "https://host/x//y.jpg?a//b",
            ),
            (
                "https://host/a/b.jpg",
                "//cdn.test//x.jpg",
                "https://cdn.test//x.jpg",
            ),
            (
                "https://host/a/b.jpg",
                "/x//./y/../z.jpg",
                "https://host/x//z.jpg",
            ),
            (
                "https://host/a/b.jpg",
                "../x//y.jpg",
                "https://host/x//y.jpg",
            ),
            ("https://host/a/b.jpg", "/x/y/", "https://host/x/y/"),
        ];
        for (current, location, expected) in cases {
            assert_eq!(
                resolve_redirect(current, location).expect("resolve redirect"),
                expected,
                "{current} + {location}"
            );
        }
    }

    #[test]
    fn resolve_redirect_preserves_a_trailing_slash_after_terminal_dot_segments() {
        let cases = [
            ("https://host/a/b.jpg", "c/.", "https://host/a/c/"),
            ("https://host/a/b.jpg", "c/..", "https://host/a/"),
            ("https://host/a/b.jpg", "/x/y/.", "https://host/x/y/"),
            ("https://host/a/b.jpg", "/x/y/..", "https://host/x/"),
            ("https://host/a/b.jpg", "c//.", "https://host/a/c//"),
            ("https://host/a/b.jpg", "c//..", "https://host/a/c/"),
            ("https://host/a/b.jpg", "/x//y/.", "https://host/x//y/"),
            ("https://host/a/b.jpg", "/x//y/..", "https://host/x//"),
            ("https://host/a/b.jpg", ".", "https://host/a/"),
            ("https://host/a/b.jpg", "..", "https://host/"),
            ("https://host/a/b.jpg", "c/.?q=1", "https://host/a/c/?q=1"),
            ("https://host/a/b.jpg", "/x/y/..?q=1", "https://host/x/?q=1"),
            ("https://host/a/b.jpg", "/..", "https://host/"),
            ("https://host/a/b.jpg", "/.", "https://host/"),
            ("https://host/a/b.jpg", "c/.#f", "https://host/a/c/"),
        ];
        for (current, location, expected) in cases {
            assert_eq!(
                resolve_redirect(current, location).expect("resolve redirect"),
                expected,
                "{current} + {location}"
            );
        }
    }

    #[test]
    fn fetch_with_headers_refuses_plain_http_to_a_non_loopback_host() {
        let headers = vec![("Authorization".to_owned(), "Bearer secret".to_owned())];
        let error = HttpFetcher
            .fetch_with_headers("http://example.test/page.jpg", &headers)
            .expect_err("plain http with headers is refused");
        let message = error.to_string();
        assert!(message.contains("https"), "{message}");
        assert!(!message.contains("secret"), "{message}");
    }

    #[test]
    fn page_fetch_is_capped_during_the_read() {
        let total = 32 * 1024 * 1024 + 4096;
        let mut response =
            format!("HTTP/1.1 200 OK\r\nContent-Length: {total}\r\nConnection: close\r\n\r\n")
                .into_bytes();
        response.extend(std::iter::repeat_n(b'x', total));
        let (base, _head, server) = serve_head_then_respond(response);
        let headers = vec![("Referer".to_owned(), "https://site.test/".to_owned())];

        let error = HttpFetcher
            .fetch_with_headers(&format!("{base}/page.jpg"), &headers)
            .expect_err("an oversized page fails during the read");

        let message = error.to_string();
        assert!(
            message.contains("image exceeds the 33554432-byte limit (32 MiB)"),
            "{message}"
        );
        let _ = server.join();
    }

    #[test]
    fn a_truncated_body_is_not_reported_as_over_the_limit() {
        let response =
            b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\nConnection: close\r\n\r\nshort".to_vec();
        let (base, _head, server) = serve_head_then_respond(response);
        let headers = vec![("Referer".to_owned(), "https://site.test/".to_owned())];

        let error = HttpFetcher
            .fetch_with_headers(&format!("{base}/page.jpg"), &headers)
            .expect_err("a truncated body fails");

        let message = error.to_string();
        assert!(
            !message.contains("exceeds the 32 MiB limit"),
            "truncation mislabelled as over-limit: {message}"
        );
        assert!(message.contains("read failed"), "{message}");
        let _ = server.join();
    }

    #[test]
    fn a_cross_origin_redirect_strips_credential_headers() {
        let (final_base, final_head, final_server) = serve_head_then_respond(
            b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nfinal".to_vec(),
        );
        let redirect = format!(
            "HTTP/1.1 302 Found\r\nLocation: {final_base}/page.jpg\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        )
        .into_bytes();
        let (base, _head, server) = serve_head_then_respond(redirect);
        let headers = vec![
            ("Authorization".to_owned(), "Bearer secret".to_owned()),
            ("Cookie".to_owned(), "session=secret".to_owned()),
            ("ApiKey".to_owned(), "key-secret".to_owned()),
            ("X-Secret".to_owned(), "hidden-secret".to_owned()),
            (
                "Referer".to_owned(),
                "https://site.test/chapter?token=abc".to_owned(),
            ),
        ];

        let body = HttpFetcher
            .fetch_with_headers(&format!("{base}/start"), &headers)
            .expect("redirected fetch succeeds");

        assert_eq!(body, b"final");
        let head = final_head
            .recv_timeout(Duration::from_secs(10))
            .expect("final server captured the request head");
        let lowered = head.to_lowercase();
        assert!(
            !lowered.contains("authorization"),
            "authorization leaked:\n{head}"
        );
        assert!(!lowered.contains("cookie"), "cookie leaked:\n{head}");
        assert!(!lowered.contains("apikey"), "api key leaked:\n{head}");
        assert!(
            !lowered.contains("x-secret"),
            "secret header leaked:\n{head}"
        );
        assert!(
            lowered.contains("referer: https://site.test:443"),
            "referer was not downgraded to its origin:\n{head}"
        );
        assert!(
            !lowered.contains("/chapter"),
            "referer path and query leaked:\n{head}"
        );
        let _ = server.join();
        let _ = final_server.join();
    }

    #[test]
    fn a_same_origin_redirect_keeps_headers() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind local listener");
        let address = listener.local_addr().expect("listener address");
        let (sent, received) = mpsc::channel::<String>();
        let server = std::thread::spawn(move || {
            for step in 0..2 {
                let (mut stream, _) = listener.accept().expect("accept connection");
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .expect("set read timeout");
                let mut head = Vec::new();
                let mut buffer = [0u8; 1024];
                while !head.windows(4).any(|window| window == b"\r\n\r\n") {
                    let count = stream.read(&mut buffer).expect("read request head");
                    if count == 0 {
                        break;
                    }
                    head.extend_from_slice(&buffer[..count]);
                }
                if step == 0 {
                    let _ = stream.write_all(
                        b"HTTP/1.1 302 Found\r\nLocation: /final.jpg\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                } else {
                    let _ = sent.send(String::from_utf8_lossy(&head).into_owned());
                    let _ = stream.write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nfinal",
                    );
                }
            }
        });
        let headers = vec![
            ("Authorization".to_owned(), "Bearer secret".to_owned()),
            ("ApiKey".to_owned(), "key-secret".to_owned()),
            ("Referer".to_owned(), "https://site.test/chapter".to_owned()),
        ];

        let body = HttpFetcher
            .fetch_with_headers(&format!("http://{address}/start"), &headers)
            .expect("same origin redirect succeeds");

        assert_eq!(body, b"final");
        let head = received
            .recv_timeout(Duration::from_secs(10))
            .expect("server captured the final head");
        assert!(
            head.to_lowercase().contains("authorization: bearer secret"),
            "same origin authorization was stripped:\n{head}"
        );
        assert!(
            head.to_lowercase().contains("apikey: key-secret"),
            "same origin api key was stripped:\n{head}"
        );
        let _ = server.join();
    }
}
