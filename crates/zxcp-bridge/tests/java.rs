// SPDX-License-Identifier: GPL-3.0-or-later

//! Java candidate resolution observed through the public resolver.

use std::{
    path::{Path, PathBuf},
    sync::Mutex,
};

use tempfile::TempDir;
use zxcp_bridge::{JavaError, JavaSources, VersionProbe, java_major_version, resolve_java};

struct FakeProbe {
    versions: Vec<(PathBuf, String)>,
    seen: Mutex<Vec<PathBuf>>,
}

impl FakeProbe {
    fn new(versions: &[(&Path, &str)]) -> Self {
        Self {
            versions: versions
                .iter()
                .map(|(path, version)| (path.to_path_buf(), (*version).to_owned()))
                .collect(),
            seen: Mutex::new(Vec::new()),
        }
    }

    fn seen(&self) -> Vec<PathBuf> {
        self.seen.lock().expect("probe history").clone()
    }
}

impl VersionProbe for FakeProbe {
    #[expect(
        clippy::unused_async_trait_impl,
        reason = "the probe trait declares an async method and the fake must match its signature"
    )]
    async fn version(&self, java: &Path) -> Result<String, JavaError> {
        self.seen
            .lock()
            .expect("probe history")
            .push(java.to_path_buf());
        self.versions
            .iter()
            .find(|(path, _)| path == java)
            .map(|(_, version)| version.clone())
            .ok_or_else(|| JavaError::ProbeFailed {
                path: java.to_path_buf(),
                message: "no fake response".to_owned(),
            })
    }
}

fn sources(
    override_java: Option<&Path>,
    home: Option<&Path>,
    path_dirs: &[&Path],
    data_dir: &Path,
) -> JavaSources {
    JavaSources::new(
        override_java.map(|path| path.as_os_str().to_owned()),
        home.map(|path| path.as_os_str().to_owned()),
        Some(std::env::join_paths(path_dirs.iter().map(|path| path.as_os_str())).expect("PATH")),
        data_dir,
    )
}

fn java_name() -> &'static str {
    if cfg!(windows) { "java.exe" } else { "java" }
}

fn write_manifest(data_dir: &Path, directory: &str) {
    let jre_dir = data_dir.join("jre");
    std::fs::create_dir_all(&jre_dir).expect("create jre directory");
    let manifest = serde_json::json!({
        "version": "jdk-21.0.13+11",
        "directory": directory,
        "os": "linux",
        "arch": "x64",
    });
    std::fs::write(
        jre_dir.join("manifest.json"),
        serde_json::to_vec(&manifest).expect("serialize manifest"),
    )
    .expect("write manifest");
}

#[test]
fn java_major_version_reads_a_modern_version() {
    assert_eq!(
        java_major_version("openjdk version \"21.0.13\" 2026-11-18"),
        Some(21)
    );
}

#[test]
fn java_major_version_reads_a_legacy_version() {
    assert_eq!(java_major_version("java version \"1.8.0_301\""), Some(8));
}

#[test]
fn java_major_version_rejects_unparsable_output() {
    assert_eq!(java_major_version("java is not installed"), None);
}

#[tokio::test]
async fn explicit_java_override_wins() {
    let data_dir = TempDir::new().expect("data directory");
    let override_java = Path::new("/override/bin/java");
    let sources = sources(
        Some(override_java),
        Some(Path::new("/home/jdk-21")),
        &[Path::new("/usr/bin")],
        data_dir.path(),
    );
    let probe = FakeProbe::new(&[
        (override_java, "openjdk version \"22.0.1\""),
        (
            Path::new("/home/jdk-21/bin/java"),
            "openjdk version \"21.0.13\"",
        ),
        (Path::new("/usr/bin/java"), "openjdk version \"21.0.13\""),
    ]);

    assert_eq!(
        resolve_java(&sources, &probe).await.expect("resolve java"),
        override_java
    );
}

#[tokio::test]
async fn java_home_wins_when_no_override_is_set() {
    let data_dir = TempDir::new().expect("data directory");
    let home_java = PathBuf::from("/home/jdk-21").join("bin").join(java_name());
    let path_java = PathBuf::from("/usr/bin").join(java_name());
    let sources = sources(
        None,
        Some(Path::new("/home/jdk-21")),
        &[Path::new("/usr/bin")],
        data_dir.path(),
    );
    let probe = FakeProbe::new(&[
        (&home_java, "openjdk version \"21.0.13\""),
        (&path_java, "openjdk version \"21.0.13\""),
    ]);

    assert_eq!(
        resolve_java(&sources, &probe).await.expect("resolve java"),
        home_java
    );
}

#[tokio::test]
async fn managed_java_wins_over_path() {
    let data_dir = TempDir::new().expect("data directory");
    write_manifest(data_dir.path(), "jdk-21.0.13_11");
    let managed = data_dir
        .path()
        .join("jre/jdk-21.0.13_11/bin")
        .join(java_name());
    let path_java = PathBuf::from("/usr/bin").join(java_name());
    let sources = sources(None, None, &[Path::new("/usr/bin")], data_dir.path());
    let probe = FakeProbe::new(&[
        (&managed, "openjdk version \"21.0.13\""),
        (&path_java, "openjdk version \"21.0.13\""),
    ]);

    assert_eq!(
        resolve_java(&sources, &probe).await.expect("resolve java"),
        managed
    );
}

#[tokio::test]
async fn path_java_is_the_last_resort() {
    let data_dir = TempDir::new().expect("data directory");
    let path_java = PathBuf::from("/usr/bin").join(java_name());
    let sources = sources(None, None, &[Path::new("/usr/bin")], data_dir.path());
    let probe = FakeProbe::new(&[(&path_java, "openjdk version \"21.0.13\"")]);

    assert_eq!(
        resolve_java(&sources, &probe).await.expect("resolve java"),
        path_java
    );
}

#[tokio::test]
async fn explicit_java_below_21_is_rejected_without_fallback() {
    let data_dir = TempDir::new().expect("data directory");
    let old_java = Path::new("/override/bin/java");
    let home_java = PathBuf::from("/home/jdk-21").join("bin").join(java_name());
    let path_java = PathBuf::from("/usr/bin").join(java_name());
    let sources = sources(
        Some(old_java),
        Some(Path::new("/home/jdk-21")),
        &[Path::new("/usr/bin")],
        data_dir.path(),
    );
    let probe = FakeProbe::new(&[
        (old_java, "openjdk version \"17.0.9\""),
        (&home_java, "openjdk version \"21.0.13\""),
        (&path_java, "openjdk version \"25.0.1\""),
    ]);

    assert!(matches!(
        resolve_java(&sources, &probe)
            .await
            .expect_err("old override is refused"),
        JavaError::Unsupported { version: 17, .. }
    ));
}

#[tokio::test]
async fn every_candidate_is_probed_before_reporting_no_suitable_java() {
    let data_dir = TempDir::new().expect("data directory");
    write_manifest(data_dir.path(), "jdk-17");
    let managed = data_dir.path().join("jre/jdk-17/bin").join(java_name());
    let path_java = PathBuf::from("/usr/bin").join(java_name());
    let sources = sources(None, None, &[Path::new("/usr/bin")], data_dir.path());
    let probe = FakeProbe::new(&[
        (&managed, "openjdk version \"17.0.9\""),
        (&path_java, "java version \"1.8.0_301\""),
    ]);

    let error = resolve_java(&sources, &probe)
        .await
        .expect_err("all candidates are old");
    assert_eq!(probe.seen(), vec![managed.clone(), path_java.clone()]);
    assert!(error.to_string().contains("17"));
    assert!(error.to_string().contains('8'));
}

#[tokio::test]
async fn unparsable_version_is_rejected() {
    let data_dir = TempDir::new().expect("data directory");
    let override_java = Path::new("/override/bin/java");
    let sources = sources(Some(override_java), None, &[], data_dir.path());
    let probe = FakeProbe::new(&[(override_java, "not a version")]);

    assert!(matches!(
        resolve_java(&sources, &probe)
            .await
            .expect_err("unparsable output is refused"),
        JavaError::Unparsable { .. }
    ));
}

#[cfg(unix)]
#[tokio::test]
async fn command_probe_runs_java_with_version_flag() {
    use std::os::unix::fs::PermissionsExt;

    let directory = TempDir::new().expect("script directory");
    let script = directory.path().join("java");
    std::fs::write(
        &script,
        "#!/bin/sh\n[ \"$1\" = \"-version\" ] || exit 2\necho 'openjdk version \"21.0.13\"' >&2\n",
    )
    .expect("write fake java");
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700))
        .expect("make fake java executable");

    let output = zxcp_bridge::CommandProbe
        .version(&script)
        .await
        .expect("fake java runs");

    assert_eq!(java_major_version(&output), Some(21));
}
