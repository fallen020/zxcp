// SPDX-License-Identifier: GPL-3.0-or-later

//! CLI behavior seen by a subprocess, plus the handshake command against a fake bridge.

use std::process::Command as StdCommand;

use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, duplex};
use zxcp_bridge::{AssetFetcher, BoxedTransport, BridgeError, JreError, SpawnTransport};
use zxcp_cli::{Cli, Command, JreCommand, run_jre_with};

const FAKE_BRIDGE_VERSION: &str = "0.2.0";

fn cli() -> StdCommand {
    StdCommand::new(env!("CARGO_BIN_EXE_zxcp"))
}

#[test]
fn search_help_lists_the_source_and_filter_flags() {
    let output = cli()
        .args(["search", "--help"])
        .output()
        .expect("run zxcp search --help");

    let text = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success());
    assert!(text.contains("--source"), "{text}");
    assert!(text.contains("--filter <NAME=VALUE>"), "{text}");
}

fn missing_jar_factory() -> SpawnTransport {
    Box::new(|| Box::pin(async { Err(BridgeError::JarNotEmbedded) }))
}

#[tokio::test]
async fn missing_bridge_jar_exits_five() {
    let cli = Cli {
        json: false,
        yes: false,
        data_dir: None,
        quiet: false,
        verbose: 0,
        no_color: false,
        no_progress: false,
        config: None,
        command: Command::Handshake,
    };

    assert_eq!(
        zxcp_cli::run_with(cli, missing_jar_factory()).await,
        zxcp_core::EXIT_BRIDGE_UNAVAILABLE
    );
}

fn fake_factory(protocol_version: u32) -> SpawnTransport {
    Box::new(move || {
        let (client_side, bridge_side) = duplex(64 * 1024);
        tokio::spawn(async move {
            let (read, mut write) = tokio::io::split(bridge_side);
            let mut lines = BufReader::new(read).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let Ok(message) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                if message.get("method").and_then(Value::as_str) == Some("initialize") {
                    let id = message.get("id").cloned().unwrap_or(Value::Null);
                    let response = json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "protocolVersion": protocol_version,
                            "bridgeVersion": FAKE_BRIDGE_VERSION,
                            "extensionLibVersions": [6],
                        },
                    });
                    let mut bytes = serde_json::to_vec(&response).expect("serialize response");
                    bytes.push(b'\n');
                    let _ = write.write_all(&bytes).await;
                }
            }
        });
        Box::pin(async move { Ok(Box::new(client_side) as BoxedTransport) })
    })
}

#[tokio::test]
async fn handshake_returns_the_negotiated_protocol_version() {
    let handshake = zxcp_cli::handshake_with(fake_factory(1))
        .await
        .expect("handshake succeeds");

    assert_eq!(handshake.protocol_version, 1);
    assert_eq!(handshake.bridge_version, FAKE_BRIDGE_VERSION);
    assert_eq!(handshake.extension_lib_versions, vec![6]);
}

fn crashing_factory() -> SpawnTransport {
    Box::new(|| {
        let (client_side, bridge_side) = duplex(1024);
        drop(bridge_side);
        Box::pin(async move { Ok(Box::new(client_side) as BoxedTransport) })
    })
}

#[tokio::test]
async fn handshake_mismatch_exits_five() {
    let cli = Cli {
        json: false,
        yes: false,
        data_dir: None,
        quiet: false,
        verbose: 0,
        no_color: false,
        no_progress: false,
        config: None,
        command: Command::Handshake,
    };

    assert_eq!(
        zxcp_cli::run_with(cli, fake_factory(99)).await,
        zxcp_core::EXIT_BRIDGE_UNAVAILABLE
    );
}

#[tokio::test]
async fn unrecoverable_bridge_failure_exits_five() {
    let cli = Cli {
        json: false,
        yes: false,
        data_dir: None,
        quiet: false,
        verbose: 0,
        no_color: false,
        no_progress: false,
        config: None,
        command: Command::Handshake,
    };

    assert_eq!(
        zxcp_cli::run_with(cli, crashing_factory()).await,
        zxcp_core::EXIT_BRIDGE_UNAVAILABLE
    );
}

#[test]
fn json_handshake_failure_is_one_error_object_and_exits_five() {
    let output = cli()
        .arg("--json")
        .arg("handshake")
        .env("ZXCP_JAVA", "/nonexistent/java")
        .output()
        .expect("run");

    assert_eq!(
        output.status.code(),
        Some(zxcp_core::EXIT_BRIDGE_UNAVAILABLE)
    );
    let error: Value = serde_json::from_slice(&output.stdout).expect("JSON error object");
    assert_eq!(error["ok"], false);
    assert_eq!(error["code"], "bridge_unavailable");
    assert!(error["message"].as_str().is_some_and(|m| !m.is_empty()));
    assert_eq!(error["details"], json!({}));
}

#[tokio::test]
async fn json_handshake_success_is_one_data_object() {
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();

    let code = zxcp_cli::run_handshake_with(fake_factory(1), true, &mut stdout, &mut stderr).await;

    assert_eq!(code, 0);
    let data: Value = serde_json::from_slice(&stdout).expect("stdout is one JSON object");
    assert_eq!(data["ok"], true);
    assert_eq!(data["command"], "handshake");
    assert_eq!(data["protocolVersion"], 1);
    assert_eq!(data["bridgeVersion"], FAKE_BRIDGE_VERSION);
    assert_eq!(data["extensionLibVersions"], json!([6]));
}

#[test]
fn jre_help_lists_install_list_and_remove() {
    let output = cli()
        .args(["jre", "--help"])
        .output()
        .expect("run jre help");

    let text = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success());
    assert!(text.contains("install") && text.contains("list") && text.contains("remove"));
}

#[test]
fn jre_list_reports_no_runtime_without_a_manifest() {
    let data_dir = TempDir::new().expect("data directory");
    let output = cli()
        .args(["--data-dir"])
        .arg(data_dir.path())
        .args(["jre", "list"])
        .output()
        .expect("run jre list");

    assert!(output.status.success());
    assert!(String::from_utf8_lossy(&output.stdout).contains("no managed runtime installed"));
}

#[test]
fn json_jre_list_emits_one_data_object_without_a_runtime() {
    let data_dir = TempDir::new().expect("data directory");
    let output = cli()
        .arg("--json")
        .arg("--data-dir")
        .arg(data_dir.path())
        .args(["jre", "list"])
        .output()
        .expect("run jre list");

    assert!(output.status.success());
    let data: Value = serde_json::from_slice(&output.stdout).expect("stdout is one JSON object");
    assert_eq!(data["ok"], true);
    assert_eq!(data["command"], "jre list");
    assert!(data["installed"].is_null());
}

#[test]
fn json_jre_list_sends_the_human_message_to_stderr() {
    let data_dir = TempDir::new().expect("data directory");
    let output = cli()
        .arg("--json")
        .arg("--data-dir")
        .arg(data_dir.path())
        .args(["jre", "list"])
        .output()
        .expect("run jre list");

    assert!(output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("no managed runtime installed"),
        "stderr: {stderr}"
    );
}

#[test]
fn json_jre_list_emits_the_recorded_runtime() {
    let data_dir = TempDir::new().expect("data directory");
    write_manifest(&data_dir);
    let output = cli()
        .arg("--json")
        .arg("--data-dir")
        .arg(data_dir.path())
        .args(["jre", "list"])
        .output()
        .expect("run jre list");

    assert!(output.status.success());
    let data: Value = serde_json::from_slice(&output.stdout).expect("stdout is one JSON object");
    assert_eq!(data["installed"]["version"], "jdk-21.0.13+11");
    assert_eq!(data["installed"]["os"], "linux");
    assert_eq!(data["installed"]["arch"], "x64");
}

#[test]
fn jre_remove_is_idempotent() {
    let data_dir = TempDir::new().expect("data directory");
    let output = cli()
        .args(["--data-dir"])
        .arg(data_dir.path())
        .args(["jre", "remove"])
        .output()
        .expect("run jre remove");

    assert!(output.status.success());
    assert!(String::from_utf8_lossy(&output.stdout).contains("no managed runtime installed"));
}

fn write_manifest(data_dir: &TempDir) {
    let jre_dir = data_dir.path().join("jre/jdk-21.0.13_11/bin");
    std::fs::create_dir_all(&jre_dir).expect("create runtime directory");
    std::fs::write(jre_dir.join("java"), b"java").expect("write java");
    let manifest = json!({
        "version": "jdk-21.0.13+11",
        "directory": "jdk-21.0.13_11",
        "os": "linux",
        "arch": "x64",
    });
    std::fs::write(
        data_dir.path().join("jre/manifest.json"),
        serde_json::to_vec(&manifest).expect("serialize manifest"),
    )
    .expect("write manifest");
}

#[test]
fn jre_list_shows_the_recorded_version() {
    let data_dir = TempDir::new().expect("data directory");
    write_manifest(&data_dir);
    let output = cli()
        .args(["--data-dir"])
        .arg(data_dir.path())
        .args(["jre", "list"])
        .output()
        .expect("run jre list");

    assert!(output.status.success());
    assert!(String::from_utf8_lossy(&output.stdout).contains("jdk-21.0.13+11"));
}

#[test]
fn jre_remove_deletes_the_recorded_runtime() {
    let data_dir = TempDir::new().expect("data directory");
    write_manifest(&data_dir);
    let output = cli()
        .args(["--data-dir"])
        .arg(data_dir.path())
        .args(["jre", "remove"])
        .output()
        .expect("run jre remove");

    assert!(output.status.success());
    assert!(!data_dir.path().join("jre/manifest.json").exists());
    assert!(!data_dir.path().join("jre/jdk-21.0.13_11").exists());
}

#[cfg(unix)]
#[test]
fn explicit_java_below_21_exits_five() {
    use std::os::unix::fs::PermissionsExt;

    let data_dir = TempDir::new().expect("data directory");
    let script = data_dir.path().join("old-java");
    std::fs::write(&script, "#!/bin/sh\necho 'java version \"17.0.9\"' >&2\n")
        .expect("write fake java");
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700))
        .expect("make fake java executable");

    let output = cli()
        .args(["--data-dir"])
        .arg(data_dir.path())
        .args(["handshake"])
        .env("ZXCP_JAVA", &script)
        .output()
        .expect("run handshake with old java");

    assert_eq!(
        output.status.code(),
        Some(zxcp_core::EXIT_BRIDGE_UNAVAILABLE)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("version 17"), "stderr: {stderr}");
    assert!(stderr.contains("21 or newer"), "stderr: {stderr}");
}

/// Sends SIGINT to a child process by pid via the external `kill` command.
#[cfg(unix)]
fn signal_pid(pid: u32, signal: &str) {
    let status = StdCommand::new("kill")
        .arg(signal)
        .arg(pid.to_string())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .expect("run kill");
    assert!(status.success(), "kill {signal} {pid} failed");
}

/// Whether `pid` is live; `kill -0` also succeeds for zombies, so check
/// the Linux `/proc` state.
#[cfg(unix)]
fn pid_is_live(pid: u32) -> std::io::Result<bool> {
    let exists = StdCommand::new("kill")
        .arg("-0")
        .arg(pid.to_string())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()?
        .success();
    if !exists {
        return Ok(false);
    }
    if let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat"))
        && let Some(close) = stat.rfind(')')
        && let Some(state) = stat[close + 1..].trim_start().chars().next()
    {
        return Ok(!matches!(state, 'Z' | 'X' | 'x'));
    }
    Ok(true)
}

/// Bounded poll until the process is gone or only an unreaped zombie remains.
#[cfg(unix)]
fn wait_until_pid_gone(pid: u32) -> bool {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        if !pid_is_live(pid).expect("probe whether the grandchild is still live") {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::yield_now();
    }
}

/// Kills the spawned CLI and probe grandchild on every exit path.
/// Cleanup is best-effort on panics; the tested SIGINT uses `signal_pid`.
#[cfg(unix)]
struct ProcessCleanup {
    child: Option<std::process::Child>,
    grandchild_pid: Option<u32>,
    grandchild_pid_path: std::path::PathBuf,
    disarmed: bool,
}

#[cfg(unix)]
impl ProcessCleanup {
    fn known_grandchild_pid(&self) -> Option<u32> {
        if self.disarmed {
            return None;
        }
        self.grandchild_pid.or_else(|| {
            std::fs::read_to_string(&self.grandchild_pid_path)
                .ok()
                .and_then(|text| text.trim().parse::<u32>().ok())
        })
    }

    fn kill_grandchild(&self) {
        if let Some(pid) = self.known_grandchild_pid() {
            let _ = StdCommand::new("kill")
                .arg("-KILL")
                .arg(pid.to_string())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
        }
    }
}

#[cfg(unix)]
impl Drop for ProcessCleanup {
    fn drop(&mut self) {
        self.kill_grandchild();
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

#[cfg(unix)]
#[test]
fn ctrl_c_during_a_blocked_probe_exits_130_and_kills_the_probe_group() {
    use std::os::unix::fs::PermissionsExt;

    let data_dir = TempDir::new().expect("data directory");
    let grandchild_pid_path = data_dir.path().join("grandchild.pid");
    let script = data_dir.path().join("blocking-java");
    // A wrapper that forks the sleeper and waits, never exec-ing: killing
    // the wrapper alone (kill-on-drop) would orphan the grandchild, so
    // this only passes if the interrupt terminates the whole probe group
    // before the probe future is dropped. The pid files sit beside the
    // script and are derived from $0, so no temporary path is
    // interpolated into the script text.
    std::fs::write(
        &script,
        "#!/bin/sh\ndir=$(dirname \"$0\")\nprintf '%s' \"$$\" > \"$dir/wrapper.pid\"\nsleep 30 &\nprintf '%s' \"$!\" > \"$dir/grandchild.pid\"\nwait\n",
    )
    .expect("write fake java");
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700))
        .expect("make fake java executable");

    let child = cli()
        .args(["--data-dir"])
        .arg(data_dir.path())
        .arg("handshake")
        .env("ZXCP_JAVA", &script)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn zxcp");
    let cli_pid = child.id();
    let mut cleanup = ProcessCleanup {
        child: Some(child),
        grandchild_pid: None,
        grandchild_pid_path: grandchild_pid_path.clone(),
        disarmed: false,
    };

    // Bounded wait until the probe wrapper is running and has recorded the
    // grandchild pid; only then is the CLI certainly blocked in the probe
    // with its Ctrl+C handler installed.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let grandchild_pid = loop {
        if let Some(pid) = std::fs::read_to_string(&grandchild_pid_path)
            .ok()
            .and_then(|text| text.trim().parse::<u32>().ok())
        {
            break pid;
        }
        if std::time::Instant::now() >= deadline {
            panic!("probe wrapper did not start");
        }
        std::thread::yield_now();
    };
    cleanup.grandchild_pid = Some(grandchild_pid);

    signal_pid(cli_pid, "-INT");

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let status = loop {
        let waited = cleanup
            .child
            .as_mut()
            .expect("child held by cleanup guard")
            .try_wait()
            .expect("poll zxcp exit");
        match waited {
            Some(status) => break status,
            None if std::time::Instant::now() >= deadline => {
                panic!("zxcp did not exit within the bound after SIGINT");
            }
            None => std::thread::yield_now(),
        }
    };

    assert_eq!(
        status.code(),
        Some(130),
        "interrupted zxcp exit code was {:?}",
        status.code()
    );
    if !wait_until_pid_gone(grandchild_pid) {
        panic!("probe grandchild survived SIGINT to zxcp");
    }
    // Verified gone; the guard must not signal a possibly reused pid.
    cleanup.grandchild_pid = None;
    cleanup.disarmed = true;
}

struct RejectingFetcher;

impl AssetFetcher for RejectingFetcher {
    fn fetch(&self, _url: &str) -> Result<Vec<u8>, JreError> {
        Err(JreError::Fetch("network disabled in test".to_owned()))
    }
}

#[test]
fn install_failure_exits_nonzero_without_a_manifest() {
    let data_dir = TempDir::new().expect("data directory");
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let code = run_jre_with(
        &JreCommand::Install,
        data_dir.path(),
        &RejectingFetcher,
        false,
        false,
        &mut stdout,
        &mut stderr,
    );
    assert!(
        String::from_utf8_lossy(&stderr).contains("network disabled"),
        "stderr: {}",
        String::from_utf8_lossy(&stderr)
    );

    assert_ne!(code, 0);
    assert!(!data_dir.path().join("jre/manifest.json").exists());
}

struct BadChecksumFetcher {
    link: String,
    response: Vec<u8>,
}

impl AssetFetcher for BadChecksumFetcher {
    fn fetch(&self, url: &str) -> Result<Vec<u8>, JreError> {
        if url == self.link {
            Ok(b"corrupt archive".to_vec())
        } else {
            Ok(self.response.clone())
        }
    }
}

#[test]
fn checksum_mismatch_exits_nonzero() {
    let data_dir = TempDir::new().expect("data directory");
    let link = "https://assets.example/runtime.tar.gz".to_owned();
    let query = zxcp_bridge::host_asset_query().expect("host query");
    let response = serde_json::to_vec(&json!([{
        "release_name": "jdk-21.0.13+11",
        "binary": {
            "os": query.os,
            "architecture": query.arch,
            "image_type": "jre",
            "package": { "link": link, "checksum": "0".repeat(64) },
        },
    }]))
    .expect("serialize response");
    let fetcher = BadChecksumFetcher { link, response };

    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let code = run_jre_with(
        &JreCommand::Install,
        data_dir.path(),
        &fetcher,
        false,
        false,
        &mut stdout,
        &mut stderr,
    );

    assert_ne!(code, 0);
    assert!(!data_dir.path().join("jre/manifest.json").exists());
}
