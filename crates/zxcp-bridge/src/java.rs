// SPDX-License-Identifier: GPL-3.0-or-later

//! Java executable discovery and version checks.
//!
//! An explicit choice wins over a managed runtime, which wins over the system search path.
//! Every candidate is checked by running it with `-version` before it is accepted.

use std::{
    ffi::OsString,
    future::Future,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use tokio::{io::AsyncReadExt, process::Command};

use crate::{
    jre::managed_java_path,
    process::{ChildGroupGuard, kill_tree, kill_tree_blocking, kill_tree_by_pid},
};

/// The lowest Java version the CLI can use.
pub(crate) const MIN_JAVA_MAJOR: u32 = 21;

/// How long one `java -version` probe may run.
pub const JAVA_PROBE_TIMEOUT: Duration = Duration::from_secs(10);

/// The most probe output kept from each stream; the rest is discarded.
pub(crate) const PROBE_OUTPUT_MAX_BYTES: u64 = 1024 * 1024;

/// Where a Java candidate came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CandidateKind {
    /// An explicit path override.
    Override,
    /// A Java home directory.
    Home,
    /// A runtime installed and recorded by the CLI.
    Managed,
    /// An executable found through the system search path.
    Path,
}

impl CandidateKind {
    /// A short human-readable name for this source.
    #[must_use]
    fn label(self) -> &'static str {
        match self {
            Self::Override => "explicit override",
            Self::Home => "JAVA_HOME",
            Self::Managed => "managed runtime",
            Self::Path => "PATH",
        }
    }
}

/// One Java executable to try, together with its source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JavaCandidate {
    /// Where this candidate came from.
    pub kind: CandidateKind,
    /// The executable to check.
    pub path: PathBuf,
}

/// Ordered Java candidates for this process and data directory.
#[derive(Debug, Default)]
pub struct JavaSources {
    /// Candidates in resolution order.
    pub candidates: Vec<JavaCandidate>,
}

impl JavaSources {
    /// Collects candidates from the process environment and the managed runtime manifest.
    #[must_use]
    pub fn from_env(data_dir: &Path) -> Self {
        Self::new(
            std::env::var_os("ZXCP_JAVA"),
            std::env::var_os("JAVA_HOME"),
            std::env::var_os("PATH"),
            data_dir,
        )
    }

    /// Builds candidates from explicit environment values.
    ///
    /// This keeps resolution order testable without changing process-wide environment variables.
    #[must_use]
    pub fn new(
        zxcp_java: Option<OsString>,
        java_home: Option<OsString>,
        path_var: Option<OsString>,
        data_dir: &Path,
    ) -> Self {
        let executable = java_executable_name();
        let mut candidates = Vec::new();
        // An empty value means unset. A relative JAVA_HOME is skipped, so
        // the JAVA_HOME candidate cannot resolve against the working directory.
        if let Some(java) = zxcp_java.filter(|value| !value.is_empty()) {
            candidates.push(JavaCandidate {
                kind: CandidateKind::Override,
                path: PathBuf::from(java),
            });
        }
        if let Some(home) = java_home
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .filter(|home| home.is_absolute())
        {
            candidates.push(JavaCandidate {
                kind: CandidateKind::Home,
                path: home.join("bin").join(executable),
            });
        }
        if let Some(java) = managed_java_path(data_dir) {
            candidates.push(JavaCandidate {
                kind: CandidateKind::Managed,
                path: java,
            });
        }
        if let Some(path_var) = path_var {
            for directory in std::env::split_paths(&path_var) {
                if directory.as_os_str().is_empty() || !directory.is_absolute() {
                    continue;
                }
                candidates.push(JavaCandidate {
                    kind: CandidateKind::Path,
                    path: directory.join(executable),
                });
            }
        }
        Self { candidates }
    }
}

/// Runs a candidate to learn its version. This is the only subprocess boundary in resolution.
pub trait VersionProbe {
    /// Runs `java -version` and returns its combined output.
    fn version(&self, java: &Path) -> impl Future<Output = Result<String, JavaError>> + Send;
}

/// A probe that starts the candidate with `java -version`.
#[derive(Debug, Clone, Copy)]
pub struct CommandProbe {
    timeout: Duration,
}

impl Default for CommandProbe {
    fn default() -> Self {
        Self::new(JAVA_PROBE_TIMEOUT)
    }
}

impl CommandProbe {
    /// Creates a probe with a non-default timeout, for tests proving the bound.
    #[must_use]
    pub fn new(timeout: Duration) -> Self {
        Self { timeout }
    }
}

/// Owns a probe child and its group registration until cleanup completes.
/// Dropping the future runs no awaited cleanup, so `Drop` signals the group.
/// Field order releases the registration before the child handle drops.
struct ProbeChild {
    _group: Option<ChildGroupGuard>,
    child: tokio::process::Child,
    pid: Option<u32>,
    cleaned: bool,
}

impl ProbeChild {
    fn new(child: tokio::process::Child) -> Self {
        let pid = child.id();
        let group = pid.map(ChildGroupGuard::new);
        Self {
            _group: group,
            child,
            pid,
            cleaned: false,
        }
    }

    async fn kill_tree(&mut self) {
        kill_tree(&mut self.child).await;
        self.cleaned = true;
    }

    async fn cleanup_group(&mut self) {
        if let Some(pid) = self.pid {
            kill_tree_by_pid(pid).await;
        }
        self.cleaned = true;
    }
}

impl Drop for ProbeChild {
    fn drop(&mut self) {
        // Bounded: on Unix one syscall; on Windows the `taskkill` bound in
        // process.rs. Only the cancellation path reaches this uncleaned.
        if !self.cleaned {
            kill_tree_blocking(&mut self.child);
        }
    }
}

impl VersionProbe for CommandProbe {
    async fn version(&self, java: &Path) -> Result<String, JavaError> {
        let path = java.to_path_buf();
        let probe_path = path.clone();
        let mut command = Command::new(&probe_path);
        // Own process group, so a timed-out wrapper cannot orphan the
        // real java as a grandchild (see kill_tree in process.rs).
        // Descendants that setsid themselves are out of scope.
        #[cfg(unix)]
        command.process_group(0);
        let mut probe = ProbeChild::new(
            command
                .arg("-version")
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true)
                .spawn()
                .map_err(|error| JavaError::ProbeFailed {
                    path: probe_path.clone(),
                    message: error.to_string(),
                })?,
        );
        // Registered for the whole probe so an interrupted CLI can kill the group.
        // Released after cleanup; a dropped future cleans up via `ProbeChild::drop`.
        let Some(stdout) = probe.child.stdout.take() else {
            probe.kill_tree().await;
            return Err(JavaError::ProbeFailed {
                path: probe_path.clone(),
                message: "could not capture version output".to_owned(),
            });
        };
        let Some(stderr) = probe.child.stderr.take() else {
            probe.kill_tree().await;
            return Err(JavaError::ProbeFailed {
                path: probe_path.clone(),
                message: "could not capture version output".to_owned(),
            });
        };
        let child_ref = &mut probe.child;
        let run = async move {
            let (out, err) = tokio::try_join!(
                read_capped(stdout, &probe_path),
                read_capped(stderr, &probe_path),
            )?;
            let status = child_ref
                .wait()
                .await
                .map_err(|error| JavaError::ProbeFailed {
                    path: probe_path.clone(),
                    message: error.to_string(),
                })?;
            Ok::<_, JavaError>((status, out, err))
        };
        let (status, stdout, stderr) = match tokio::time::timeout(self.timeout, run).await {
            Ok(Ok(result)) => {
                probe.cleanup_group().await;
                result
            }
            Ok(Err(error)) => {
                // The probe is abandoning a child that may still be
                // running under a wrapper; kill the tree, not only the
                // wrapper, before reporting the failure.
                probe.kill_tree().await;
                return Err(error);
            }
            Err(_) => {
                probe.kill_tree().await;
                return Err(JavaError::Timeout {
                    path,
                    timeout: self.timeout,
                });
            }
        };
        let mut text = String::from_utf8_lossy(&stderr.head).into_owned();
        text.push_str(&String::from_utf8_lossy(&stdout.head));
        if !status.success() {
            // Stderr goes last so the tail window keeps it even when stdout is long.
            let mut detail = String::from_utf8_lossy(&stdout.tail).into_owned();
            detail.push_str(&String::from_utf8_lossy(&stderr.tail));
            let detail: String = detail
                .trim()
                .chars()
                .rev()
                .take(512)
                .collect::<String>()
                .chars()
                .rev()
                .collect();
            let message = if detail.is_empty() {
                format!("{status}")
            } else {
                format!("{status}: {detail}")
            };
            return Err(JavaError::ProbeFailed {
                path: java.to_path_buf(),
                message,
            });
        }
        Ok(text)
    }
}

/// One stream's probe output: the head kept for version parsing and the
/// tail kept so a failed candidate still reports what it printed.
struct CappedOutput {
    head: Vec<u8>,
    tail: Vec<u8>,
}

const PROBE_TAIL_BYTES: usize = 4096;

/// Drains the stream to the end (so a noisy candidate never blocks on a
/// full pipe) while retaining at most the capped head and a short tail.
async fn read_capped<R>(mut reader: R, path: &Path) -> Result<CappedOutput, JavaError>
where
    R: tokio::io::AsyncRead + Unpin,
{
    let mut output = CappedOutput {
        head: Vec::new(),
        tail: Vec::new(),
    };
    let mut chunk = [0u8; 8192];
    loop {
        let read = reader
            .read(&mut chunk)
            .await
            .map_err(|error| JavaError::ProbeFailed {
                path: path.to_path_buf(),
                message: error.to_string(),
            })?;
        if read == 0 {
            break;
        }
        let bytes = &chunk[..read];
        let room = usize::try_from(PROBE_OUTPUT_MAX_BYTES)
            .unwrap_or(usize::MAX)
            .saturating_sub(output.head.len());
        output
            .head
            .extend_from_slice(&bytes[..room.min(bytes.len())]);
        output.tail.extend_from_slice(bytes);
        if output.tail.len() > PROBE_TAIL_BYTES {
            let excess = output.tail.len() - PROBE_TAIL_BYTES;
            output.tail.drain(..excess);
        }
    }
    Ok(output)
}

/// A failure to find or validate a Java executable.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum JavaError {
    /// The candidate could not be started.
    #[error("cannot run java at {path} with -version: {message}")]
    ProbeFailed {
        /// The candidate that failed.
        path: PathBuf,
        /// Why it could not run.
        message: String,
    },

    /// The candidate did not print a version the CLI can read.
    #[error("cannot read a Java version from {path}: {output}")]
    Unparsable {
        /// The candidate that failed.
        path: PathBuf,
        /// The output that could not be parsed.
        output: String,
    },

    /// The candidate is older than the supported version.
    #[error("java at {path} is version {version}; Java {MIN_JAVA_MAJOR} or newer is required")]
    Unsupported {
        /// The candidate that was rejected.
        path: PathBuf,
        /// The version it reported.
        version: u32,
    },

    /// The candidate did not answer `java -version` within its timeout.
    #[error("java -version at {path} timed out after {timeout:?}")]
    Timeout {
        /// The candidate that timed out.
        path: PathBuf,
        /// The timeout that elapsed.
        timeout: Duration,
    },

    /// No candidate was new enough.
    #[error("no Java {MIN_JAVA_MAJOR} or newer was found; tried: {details}")]
    NoSuitable {
        /// The reasons each candidate was rejected.
        details: String,
    },
}

/// Extracts the major Java version from the output of `java -version`.
///
/// Legacy version strings such as `1.8.0_301` report major version 8.
#[must_use]
pub fn java_major_version(output: &str) -> Option<u32> {
    let (_, after_label) = output.split_once("version \"")?;
    let value = after_label.split_once('"')?.0;
    let first = value.split('.').next()?;
    let component = if first == "1" {
        value.split('.').nth(1)?
    } else {
        first
    };
    component
        .chars()
        .take_while(char::is_ascii_digit)
        .collect::<String>()
        .parse()
        .ok()
}

/// Returns the first candidate that reports Java 21 or newer.
///
/// An explicit override or `JAVA_HOME` candidate is rejected immediately when it is unsuitable;
/// a managed runtime and search-path entries are skipped so another candidate can still win.
///
/// # Errors
///
/// Returns [`JavaError`] when no suitable candidate is found.
pub async fn resolve_java(
    sources: &JavaSources,
    probe: &impl VersionProbe,
) -> Result<PathBuf, JavaError> {
    Ok(resolve_java_candidate(sources, probe).await?.path)
}

/// Returns the first candidate that reports Java 21 or newer, with its source.
///
/// Selection and rejection follow [`resolve_java`]; callers that spawn the
/// executable use the kind to tell a managed runtime, which a reinstall can
/// retire and replace, from an explicit choice the user made.
///
/// # Errors
///
/// Returns [`JavaError`] for the first explicit candidate that fails, or
/// when no candidate passes the version check.
pub async fn resolve_java_candidate(
    sources: &JavaSources,
    probe: &impl VersionProbe,
) -> Result<JavaCandidate, JavaError> {
    let mut rejections = Vec::new();
    for candidate in &sources.candidates {
        let explicit = matches!(
            candidate.kind,
            CandidateKind::Override | CandidateKind::Home
        );
        let output = match probe.version(&candidate.path).await {
            Ok(output) => output,
            Err(error) if explicit => return Err(error),
            Err(error) => {
                rejections.push(format!(
                    "{} ({}): {error}",
                    candidate.kind.label(),
                    candidate.path.display()
                ));
                continue;
            }
        };
        let major = match java_major_version(&output) {
            Some(major) => major,
            None if explicit => {
                return Err(JavaError::Unparsable {
                    path: candidate.path.clone(),
                    output: output.chars().take(512).collect(),
                });
            }
            None => {
                rejections.push(format!(
                    "{} ({}): unreadable version output",
                    candidate.kind.label(),
                    candidate.path.display()
                ));
                continue;
            }
        };
        if major >= MIN_JAVA_MAJOR {
            return Ok(candidate.clone());
        }
        let rejection = JavaError::Unsupported {
            path: candidate.path.clone(),
            version: major,
        };
        if explicit {
            return Err(rejection);
        }
        rejections.push(rejection.to_string());
    }
    Err(JavaError::NoSuitable {
        details: if rejections.is_empty() {
            "no candidates were configured".to_owned()
        } else {
            rejections.join("; ")
        },
    })
}

pub(crate) fn java_executable_name() -> &'static str {
    if cfg!(windows) { "java.exe" } else { "java" }
}
