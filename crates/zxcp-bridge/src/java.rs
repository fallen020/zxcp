// SPDX-License-Identifier: GPL-3.0-or-later

//! Java executable discovery and version checks.
//!
//! An explicit choice wins over a managed runtime, which wins over the system search path.
//! Every candidate is checked by running it with `-version` before it is accepted.

use std::{
    ffi::OsString,
    future::Future,
    path::{Path, PathBuf},
};

use tokio::process::Command;

use crate::jre::managed_java_path;

/// The lowest Java version the CLI can use.
pub const MIN_JAVA_MAJOR: u32 = 21;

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
    pub fn label(self) -> &'static str {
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
        if let Some(java) = zxcp_java {
            candidates.push(JavaCandidate {
                kind: CandidateKind::Override,
                path: PathBuf::from(java),
            });
        }
        if let Some(home) = java_home {
            candidates.push(JavaCandidate {
                kind: CandidateKind::Home,
                path: PathBuf::from(home).join("bin").join(executable),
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
                if directory.as_os_str().is_empty() {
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
    ///
    /// # Errors
    ///
    /// Returns an error when the executable cannot run or reports a failure.
    fn version(&self, java: &Path) -> impl Future<Output = Result<String, JavaError>> + Send;
}

/// A probe that starts the candidate with `java -version`.
pub struct CommandProbe;

impl VersionProbe for CommandProbe {
    async fn version(&self, java: &Path) -> Result<String, JavaError> {
        let output = Command::new(java)
            .arg("-version")
            .output()
            .await
            .map_err(|error| JavaError::ProbeFailed {
                path: java.to_path_buf(),
                message: error.to_string(),
            })?;
        let mut text = String::from_utf8_lossy(&output.stderr).into_owned();
        text.push_str(&String::from_utf8_lossy(&output.stdout));
        if !output.status.success() {
            return Err(JavaError::ProbeFailed {
                path: java.to_path_buf(),
                message: format!("{}", output.status),
            });
        }
        Ok(text)
    }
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
                    output,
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
            return Ok(candidate.path.clone());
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
