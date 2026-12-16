// SPDX-License-Identifier: GPL-3.0-or-later

//! Java candidate resolution observed through the public resolver.

use std::{
    path::{Path, PathBuf},
    sync::Mutex,
};

use tempfile::TempDir;
use zxcp_bridge::{
    CandidateKind, JAVA_PROBE_TIMEOUT, JavaError, JavaSources, VersionProbe, java_major_version,
    resolve_java, resolve_java_candidate,
};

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

// The state field follows the parenthesised comm, which may itself
// contain spaces or parens, so split after the last close paren.
#[cfg(unix)]
fn proc_stat_is_dead(stat: &str) -> bool {
    stat.rsplit(')')
        .next()
        .and_then(|rest| rest.split_whitespace().next())
        .is_some_and(|state| matches!(state, "Z" | "X" | "x"))
}

// A zombie still answers `kill -0`, so check the /proc state where present.
// Keep in sync with the copy in src/process.rs.
#[cfg(unix)]
async fn grandchild_is_dead(pid: u32) -> bool {
    if let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat"))
        && proc_stat_is_dead(&stat)
    {
        return true;
    }
    match tokio::process::Command::new("kill")
        .arg("-0")
        .arg(pid.to_string())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .await
    {
        Ok(status) => !status.success(),
        Err(error) => panic!("could not probe grandchild pid {pid}: {error}"),
    }
}

#[cfg(unix)]
#[test]
fn proc_stat_dead_states_are_exited() {
    assert!(proc_stat_is_dead("123 (sleep) Z 1 123 123 0 -1 4194304"));
    assert!(proc_stat_is_dead("123 (sleep) X 1 123 123 0 -1 4194304"));
    assert!(!proc_stat_is_dead("123 (sleep) S 1 123 123 0 -1 4194304"));
    assert!(!proc_stat_is_dead("123 (a) comm) R 1 123 123 0 -1 4194304"));
    assert!(!proc_stat_is_dead("malformed"));
}

// Fake roots live under the test data directory, inheriting its
// absoluteness: a TempDir path is absolute on every platform, unlike a
// Unix-style rooted path on Windows.
fn fake_override_java(data_dir: &Path) -> PathBuf {
    data_dir.join("override").join("bin").join(java_name())
}

fn fake_java_home(data_dir: &Path) -> PathBuf {
    data_dir.join("jdk-21")
}

fn fake_path_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("usr").join("bin")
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
    let override_java = fake_override_java(data_dir.path());
    let home = fake_java_home(data_dir.path());
    let usr_bin = fake_path_dir(data_dir.path());
    let sources = sources(
        Some(&override_java),
        Some(&home),
        &[usr_bin.as_path()],
        data_dir.path(),
    );
    let probe = FakeProbe::new(&[
        (&override_java, "openjdk version \"22.0.1\""),
        (
            &home.join("bin").join(java_name()),
            "openjdk version \"21.0.13\"",
        ),
        (&usr_bin.join(java_name()), "openjdk version \"21.0.13\""),
    ]);

    assert_eq!(
        resolve_java(&sources, &probe).await.expect("resolve java"),
        override_java
    );
}

#[tokio::test]
async fn java_home_wins_when_no_override_is_set() {
    let data_dir = TempDir::new().expect("data directory");
    let home = fake_java_home(data_dir.path());
    let usr_bin = fake_path_dir(data_dir.path());
    let home_java = home.join("bin").join(java_name());
    let path_java = usr_bin.join(java_name());
    let sources = sources(None, Some(&home), &[usr_bin.as_path()], data_dir.path());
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
    let usr_bin = fake_path_dir(data_dir.path());
    let path_java = usr_bin.join(java_name());
    let sources = sources(None, None, &[usr_bin.as_path()], data_dir.path());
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
async fn managed_candidate_keeps_its_kind_when_resolved() {
    let data_dir = TempDir::new().expect("data directory");
    write_manifest(data_dir.path(), "jdk-21.0.13_11");
    let managed = data_dir
        .path()
        .join("jre/jdk-21.0.13_11/bin")
        .join(java_name());
    let sources = sources(None, None, &[], data_dir.path());
    let probe = FakeProbe::new(&[(&managed, "openjdk version \"21.0.13\"")]);

    let candidate = resolve_java_candidate(&sources, &probe)
        .await
        .expect("resolve managed candidate");

    assert_eq!(candidate.kind, CandidateKind::Managed);
    assert_eq!(candidate.path, managed);
}

#[tokio::test]
async fn path_java_is_the_last_resort() {
    let data_dir = TempDir::new().expect("data directory");
    let usr_bin = fake_path_dir(data_dir.path());
    let path_java = usr_bin.join(java_name());
    let sources = sources(None, None, &[usr_bin.as_path()], data_dir.path());
    let probe = FakeProbe::new(&[(&path_java, "openjdk version \"21.0.13\"")]);

    assert_eq!(
        resolve_java(&sources, &probe).await.expect("resolve java"),
        path_java
    );
}

#[tokio::test]
async fn explicit_java_below_21_is_rejected_without_fallback() {
    let data_dir = TempDir::new().expect("data directory");
    let old_java = fake_override_java(data_dir.path());
    let home = fake_java_home(data_dir.path());
    let usr_bin = fake_path_dir(data_dir.path());
    let home_java = home.join("bin").join(java_name());
    let path_java = usr_bin.join(java_name());
    let sources = sources(
        Some(&old_java),
        Some(&home),
        &[usr_bin.as_path()],
        data_dir.path(),
    );
    let probe = FakeProbe::new(&[
        (&old_java, "openjdk version \"17.0.9\""),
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
    let usr_bin = fake_path_dir(data_dir.path());
    let path_java = usr_bin.join(java_name());
    let sources = sources(None, None, &[usr_bin.as_path()], data_dir.path());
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
    let override_java = fake_override_java(data_dir.path());
    let sources = sources(Some(&override_java), None, &[], data_dir.path());
    let probe = FakeProbe::new(&[(&override_java, "not a version")]);

    assert!(matches!(
        resolve_java(&sources, &probe)
            .await
            .expect_err("unparsable output is refused"),
        JavaError::Unparsable { .. }
    ));
}

#[test]
fn empty_environment_values_are_treated_as_unset() {
    let data_dir = TempDir::new().expect("data directory");
    let usr_bin = fake_path_dir(data_dir.path());
    let sources = JavaSources::new(
        Some(std::ffi::OsString::from("")),
        Some(std::ffi::OsString::from("")),
        Some(usr_bin.as_os_str().to_owned()),
        data_dir.path(),
    );

    let paths: Vec<_> = sources
        .candidates
        .iter()
        .map(|candidate| candidate.path.clone())
        .collect();
    assert_eq!(paths, vec![usr_bin.join(java_name())]);
}

#[test]
fn a_relative_java_home_is_not_a_candidate() {
    let data_dir = TempDir::new().expect("data directory");
    let usr_bin = fake_path_dir(data_dir.path());
    let sources = JavaSources::new(
        None,
        Some("relative/jdk".into()),
        Some(usr_bin.as_os_str().to_owned()),
        data_dir.path(),
    );

    assert!(
        sources
            .candidates
            .iter()
            .all(|candidate| candidate.path.is_absolute()),
        "candidates: {:?}",
        sources.candidates
    );
    assert!(
        sources
            .candidates
            .iter()
            .any(|candidate| candidate.path == usr_bin.join(java_name()))
    );
}

#[test]
fn probe_and_request_timeout_defaults_are_the_documented_values() {
    assert_eq!(JAVA_PROBE_TIMEOUT, std::time::Duration::from_secs(10));
    assert_eq!(
        zxcp_bridge::BRIDGE_REQUEST_TIMEOUT,
        std::time::Duration::from_secs(120)
    );
}

/// Serializes the tests that spawn a real probe child: terminating child
/// groups is process-wide, so a parallel probe child could be killed by
/// the interrupt test.
#[cfg(unix)]
static PROBE_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[cfg(unix)]
#[tokio::test]
async fn command_probe_times_out_on_a_hung_candidate() {
    let _guard = PROBE_TEST_LOCK.lock().await;
    use std::os::unix::fs::PermissionsExt;

    let directory = TempDir::new().expect("script directory");
    let script = directory.path().join("java");
    std::fs::write(&script, "#!/bin/sh\nexec sleep 30\n").expect("write fake java");
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700))
        .expect("make fake java executable");
    let probe = zxcp_bridge::CommandProbe::new(std::time::Duration::from_millis(200));

    let started = std::time::Instant::now();
    let error = probe
        .version(&script)
        .await
        .expect_err("hung probe times out");

    assert!(matches!(error, JavaError::Timeout { .. }), "error: {error}");
    assert!(
        started.elapsed() < std::time::Duration::from_secs(10),
        "probe took {:?}",
        started.elapsed()
    );
}

#[cfg(unix)]
#[tokio::test]
async fn command_probe_timeout_kills_the_wrapper_grandchild() {
    let _guard = PROBE_TEST_LOCK.lock().await;
    use std::os::unix::fs::PermissionsExt;

    let directory = TempDir::new().expect("script directory");
    let pid_path = directory.path().join("grandchild.pid");
    let script = directory.path().join("java");
    // A wrapper that forks the sleeper and waits, never exec-ing: killing
    // the wrapper alone orphans the grandchild. The pid file sits beside
    // the script and is derived from $0, so no temporary path is
    // interpolated into the script text.
    std::fs::write(
        &script,
        "#!/bin/sh\ndir=$(dirname \"$0\")\nsleep 30 &\nprintf '%s' \"$!\" > \"$dir/grandchild.pid\"\nwait\n",
    )
    .expect("write fake java wrapper");
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700))
        .expect("make fake java wrapper executable");

    let probe = zxcp_bridge::CommandProbe::new(std::time::Duration::from_secs(2));
    let error = probe
        .version(&script)
        .await
        .expect_err("hung wrapper probe times out");
    assert!(matches!(error, JavaError::Timeout { .. }), "error: {error}");

    // Bounded poll: first wait for startup evidence (the pidfile the
    // wrapper writes), then the grandchild must be dead, not merely
    // orphaned. On failure, kill it before panicking so the test does
    // not leak it.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let pid = std::fs::read_to_string(&pid_path)
            .ok()
            .and_then(|text| text.trim().parse::<u32>().ok());
        if let Some(pid) = pid
            && grandchild_is_dead(pid).await
        {
            break;
        }
        if std::time::Instant::now() >= deadline {
            match pid {
                Some(pid) => {
                    let _ = tokio::process::Command::new("kill")
                        .arg("-KILL")
                        .arg(pid.to_string())
                        .status()
                        .await;
                    panic!("wrapper grandchild survived the probe timeout");
                }
                None => {
                    panic!("wrapper grandchild never published its pid after probe timeout")
                }
            }
        }
        tokio::task::yield_now().await;
    }
}

#[cfg(unix)]
#[tokio::test]
async fn terminating_child_groups_kills_a_running_probe() {
    let _guard = PROBE_TEST_LOCK.lock().await;
    use std::os::unix::fs::PermissionsExt;

    let directory = TempDir::new().expect("script directory");
    let pid_path = directory.path().join("grandchild.pid");
    let script = directory.path().join("java");
    std::fs::write(
        &script,
        "#!/bin/sh\ndir=$(dirname \"$0\")\nsleep 30 &\nprintf '%s' \"$!\" > \"$dir/grandchild.pid\"\nwait\n",
    )
    .expect("write fake java wrapper");
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700))
        .expect("make fake java wrapper executable");

    // A probe bound far beyond the test bound: only the interrupt path can
    // end it quickly.
    let probe = zxcp_bridge::CommandProbe::new(std::time::Duration::from_secs(30));
    let script_path = script.clone();
    let mut probe_task = tokio::spawn(async move { probe.version(&script_path).await });
    // Bounded wait until the wrapper is running and has recorded the
    // grandchild pid.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        if std::fs::read_to_string(&pid_path)
            .ok()
            .and_then(|text| text.trim().parse::<u32>().ok())
            .is_some()
        {
            break;
        }
        if std::time::Instant::now() >= deadline {
            probe_task.abort();
            panic!("probe wrapper did not start");
        }
        tokio::task::yield_now().await;
    }

    // The interrupt path the CLI runs on Ctrl+C, signalled directly at the
    // seam instead of sending SIGINT to the test process.
    zxcp_bridge::terminate_child_groups();
    let finished = tokio::time::timeout(std::time::Duration::from_secs(10), &mut probe_task).await;
    if finished.is_err() {
        let pid = std::fs::read_to_string(&pid_path)
            .ok()
            .and_then(|text| text.trim().parse::<u32>().ok());
        if let Some(pid) = pid {
            let _ = tokio::process::Command::new("kill")
                .arg("-KILL")
                .arg(pid.to_string())
                .status()
                .await;
        }
        probe_task.abort();
        panic!("running probe survived terminate_child_groups within the bound");
    }
    let error = finished
        .expect("probe finished")
        .expect("probe task panicked")
        .expect_err("killed probe does not report a version");
    assert!(
        matches!(error, JavaError::ProbeFailed { .. }),
        "error: {error}"
    );

    // Bounded poll: the grandchild must be dead, not merely orphaned. On
    // failure, kill it before panicking so the test does not leak it.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let pid = std::fs::read_to_string(&pid_path)
            .ok()
            .and_then(|text| text.trim().parse::<u32>().ok());
        if let Some(pid) = pid
            && grandchild_is_dead(pid).await
        {
            break;
        }
        if std::time::Instant::now() >= deadline {
            if let Some(pid) = pid {
                let _ = tokio::process::Command::new("kill")
                    .arg("-KILL")
                    .arg(pid.to_string())
                    .status()
                    .await;
            }
            panic!("wrapper grandchild survived terminate_child_groups");
        }
        tokio::task::yield_now().await;
    }
}

#[cfg(unix)]
#[tokio::test]
async fn dropping_a_running_probe_kills_its_wrapper_tree() {
    let _guard = PROBE_TEST_LOCK.lock().await;
    use std::os::unix::fs::PermissionsExt;

    let directory = TempDir::new().expect("script directory");
    let pid_path = directory.path().join("grandchild.pid");
    let script = directory.path().join("java");
    std::fs::write(
        &script,
        "#!/bin/sh\ndir=$(dirname \"$0\")\nsleep 30 &\nprintf '%s' \"$!\" > \"$dir/grandchild.pid\"\nwait\n",
    )
    .expect("write fake java wrapper");
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700))
        .expect("make fake java wrapper executable");

    // Only dropping the future (as an outer deadline does) can end this probe.
    let probe = zxcp_bridge::CommandProbe::new(std::time::Duration::from_secs(30));
    let script_path = script.clone();
    let probe_task = tokio::spawn(async move { probe.version(&script_path).await });
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        if std::fs::read_to_string(&pid_path)
            .ok()
            .and_then(|text| text.trim().parse::<u32>().ok())
            .is_some()
        {
            break;
        }
        if std::time::Instant::now() >= deadline {
            probe_task.abort();
            panic!("probe wrapper did not start");
        }
        tokio::task::yield_now().await;
    }

    // Dropping the future must kill the whole wrapper tree, not only the child.
    probe_task.abort();
    let join_error = probe_task
        .await
        .expect_err("dropped probe does not settle with a result");
    assert!(join_error.is_cancelled(), "error: {join_error}");

    // Bounded poll: the grandchild must be dead, not merely orphaned. On
    // failure, kill it before panicking so the test does not leak it.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let pid = std::fs::read_to_string(&pid_path)
            .ok()
            .and_then(|text| text.trim().parse::<u32>().ok());
        if let Some(pid) = pid
            && grandchild_is_dead(pid).await
        {
            break;
        }
        if std::time::Instant::now() >= deadline {
            if let Some(pid) = pid {
                let _ = tokio::process::Command::new("kill")
                    .arg("-KILL")
                    .arg(pid.to_string())
                    .status()
                    .await;
            }
            panic!("wrapper grandchild survived the probe future being dropped");
        }
        tokio::task::yield_now().await;
    }
}

#[cfg(unix)]
#[tokio::test]
async fn command_probe_keeps_the_error_detail_of_a_failed_candidate() {
    let _guard = PROBE_TEST_LOCK.lock().await;
    use std::os::unix::fs::PermissionsExt;

    let directory = TempDir::new().expect("script directory");
    let script = directory.path().join("java");
    std::fs::write(
        &script,
        "#!/bin/sh\necho 'stdout detail'\necho 'error: boom detail' >&2\nexit 1\n",
    )
    .expect("write fake java");
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700))
        .expect("make fake java executable");

    let error = zxcp_bridge::CommandProbe::default()
        .version(&script)
        .await
        .expect_err("failed candidate reports its output");

    assert!(
        matches!(&error, JavaError::ProbeFailed { message, .. }
            if message.contains("boom detail") && message.contains("stdout detail")),
        "error: {error}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn command_probe_keeps_stderr_when_stdout_is_large() {
    let _guard = PROBE_TEST_LOCK.lock().await;
    use std::os::unix::fs::PermissionsExt;

    let directory = TempDir::new().expect("script directory");
    let script = directory.path().join("java");
    std::fs::write(
        &script,
        "#!/bin/sh\n\
         head -c 600 /dev/zero | tr '\\0' 'y'\n\
         printf 'stdout-tail-marker\\n'\n\
         printf 'error: stderr-marker-line\\n' >&2\n\
         exit 1\n",
    )
    .expect("write fake java");
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700))
        .expect("make fake java executable");

    let error = zxcp_bridge::CommandProbe::default()
        .version(&script)
        .await
        .expect_err("failed candidate reports its output");

    assert!(
        matches!(&error, JavaError::ProbeFailed { message, .. }
            if message.contains("stderr-marker-line")
                && message.contains("stdout-tail-marker")
                && message.chars().count() <= 512 + "exit status: 1: ".len()),
        "error: {error}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn command_probe_drains_past_the_output_cap_without_stalling() {
    let _guard = PROBE_TEST_LOCK.lock().await;
    use std::os::unix::fs::PermissionsExt;

    let directory = TempDir::new().expect("script directory");
    let script = directory.path().join("java");
    std::fs::write(
        &script,
        "#!/bin/sh\nhead -c 2097152 /dev/zero >&2\necho 'openjdk version \"21.0.13\"' >&2\n",
    )
    .expect("write fake java");
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700))
        .expect("make fake java executable");

    let started = std::time::Instant::now();
    let sources = zxcp_bridge::JavaSources::new(
        Some(script.as_os_str().to_owned()),
        None,
        None,
        directory.path(),
    );
    let error = resolve_java(&sources, &zxcp_bridge::CommandProbe::default())
        .await
        .expect_err("the version banner past the cap is not retained");

    assert!(
        matches!(error, JavaError::Unparsable { .. }),
        "error: {error}"
    );
    assert!(
        started.elapsed() < std::time::Duration::from_secs(5),
        "probe took {:?} (drain stalled on the cap)",
        started.elapsed()
    );
}

#[cfg(unix)]
#[tokio::test]
async fn command_probe_runs_java_with_version_flag() {
    let _guard = PROBE_TEST_LOCK.lock().await;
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

    let output = zxcp_bridge::CommandProbe::default()
        .version(&script)
        .await
        .expect("fake java runs");

    assert_eq!(java_major_version(&output), Some(21));
}

#[cfg(unix)]
async fn assert_grandchild_dead(pid_path: &Path) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let pid = std::fs::read_to_string(pid_path)
            .ok()
            .and_then(|text| text.trim().parse::<u32>().ok());
        if let Some(pid) = pid
            && grandchild_is_dead(pid).await
        {
            return;
        }
        if std::time::Instant::now() >= deadline {
            if let Some(pid) = pid {
                let _ = tokio::process::Command::new("kill")
                    .arg("-KILL")
                    .arg(pid.to_string())
                    .status()
                    .await;
            }
            panic!("wrapper grandchild survived the probe");
        }
        tokio::task::yield_now().await;
    }
}

#[cfg(unix)]
fn write_exiting_wrapper(directory: &TempDir, exit_code: i32) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;

    let script = directory.path().join("java");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\ndir=$(dirname \"$0\")\nsleep 30 >/dev/null 2>&1 &\nprintf '%s' \"$!\" > \"$dir/grandchild.pid\"\necho 'openjdk version \"21.0.13\"' >&2\nexit {exit_code}\n"
        ),
    )
    .expect("write fake java wrapper");
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700))
        .expect("make fake java wrapper executable");
    script
}

#[cfg(unix)]
#[tokio::test]
async fn command_probe_kills_a_redirected_helper_left_by_an_exiting_wrapper() {
    let _guard = PROBE_TEST_LOCK.lock().await;

    let directory = TempDir::new().expect("script directory");
    let pid_path = directory.path().join("grandchild.pid");
    let script = write_exiting_wrapper(&directory, 0);

    let output = zxcp_bridge::CommandProbe::default()
        .version(&script)
        .await
        .expect("a valid version from an exiting wrapper is accepted");

    assert_eq!(java_major_version(&output), Some(21));
    assert_grandchild_dead(&pid_path).await;
}

#[cfg(unix)]
#[tokio::test]
async fn command_probe_kills_a_redirected_helper_left_by_a_failing_wrapper() {
    let _guard = PROBE_TEST_LOCK.lock().await;

    let directory = TempDir::new().expect("script directory");
    let pid_path = directory.path().join("grandchild.pid");
    let script = write_exiting_wrapper(&directory, 1);

    let error = zxcp_bridge::CommandProbe::default()
        .version(&script)
        .await
        .expect_err("a failing wrapper reports its exit");

    assert!(
        matches!(error, JavaError::ProbeFailed { .. }),
        "error: {error}"
    );
    assert_grandchild_dead(&pid_path).await;
}
