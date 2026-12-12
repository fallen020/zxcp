// SPDX-License-Identifier: GPL-3.0-or-later

//! Binary-level tests that run the compiled executable as a separate process.
//!
//! The offline tests cover help, version, argument errors, empty state, and
//! argument validation against a temporary data directory. The live test is
//! disabled unless `ZXCP_E2E_LIVE` is exactly `1`; it then uses only the
//! runtime installed through the CLI itself.
//!
//! The executable is `CARGO_BIN_EXE_zxcp` by default. Setting `ZXCP_BIN`
//! overrides it at runtime, which allows the release binary to be tested
//! without going through Cargo's test harness binary selection.

use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::mpsc,
    time::{Duration, Instant},
};

use serde_json::Value;
use tempfile::TempDir;
use zip::ZipArchive;

const LIVE_INDEX_URL: &str = "https://github.com/keiyoushi/extensions/raw/repo/index.pb";
const LIVE_FINGERPRINT: &str = "9add655a78e96c4ec7a53ef89dccb557cb5d767489fac5e785d671a5a75d4da2";
const LIVE_PACKAGE: &str = "eu.kanade.tachiyomi.extension.en.comicasura";
const LIVE_QUERY: &str = "Berserk";

/// One finished run of the executable under test.
#[derive(Debug)]
struct Outcome {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

impl Outcome {
    fn json(&self) -> Value {
        serde_json::from_str(self.stdout.trim()).unwrap_or_else(|error| {
            panic!(
                "stdout is not one JSON object ({error}):\n{}\nstderr:\n{}",
                self.stdout, self.stderr
            )
        })
    }
}

/// Returns the executable to test, honoring the runtime override.
fn executable() -> PathBuf {
    match std::env::var_os("ZXCP_BIN") {
        Some(value) if !value.is_empty() => PathBuf::from(value),
        _ => PathBuf::from(env!("CARGO_BIN_EXE_zxcp")),
    }
}

/// Runs the executable with no extra environment entries.
fn run(args: &[&str], cwd: &Path) -> Outcome {
    run_env(args, cwd, &[])
}

/// Runs the executable with owned arguments, for values built at runtime.
fn run_owned(args: &[String], cwd: &Path, envs: &[(&str, &str)]) -> Outcome {
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    run_env(&refs, cwd, envs)
}

/// Longest one subprocess may run before the test kills and reports it.
const SUBPROCESS_TIMEOUT: Duration = Duration::from_secs(600);
/// Extra time to drain stdout/stderr after the child has already exited.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

/// Runs the executable in `cwd` with a controlled environment and no stdin.
///
/// The helper clears Java-related variables so developer settings cannot
/// affect results. A test can set them explicitly through `envs`. `HOME`
/// points at the working directory, so a test that forgets an explicit data
/// directory still stays inside its temporary tree.
#[expect(
    clippy::too_many_lines,
    reason = "e2e runner keeps child spawn, waiter and pipe draining in one timeout sequence"
)]
fn run_env(args: &[&str], cwd: &Path, envs: &[(&str, &str)]) -> Outcome {
    let mut command = Command::new(executable());
    command
        .args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env_remove("ZXCP_JAVA")
        .env_remove("JAVA_HOME")
        .env_remove("ZXCP_BRIDGE_JAR")
        .env("NO_COLOR", "1")
        .env("HOME", cwd);
    for (key, value) in envs {
        command.env(key, value);
    }
    let mut child = command
        .spawn()
        .unwrap_or_else(|error| panic!("cannot run {}: {error}", executable().display()));
    let mut stdout_pipe = child.stdout.take().expect("stdout is piped");
    let mut stderr_pipe = child.stderr.take().expect("stderr is piped");
    let (stdout_tx, stdout_rx) = mpsc::channel::<Vec<u8>>();
    let (stderr_tx, stderr_rx) = mpsc::channel::<Vec<u8>>();
    std::thread::spawn(move || {
        let mut buffer = Vec::new();
        let _ = stdout_pipe.read_to_end(&mut buffer);
        let _ = stdout_tx.send(buffer);
    });
    std::thread::spawn(move || {
        let mut buffer = Vec::new();
        let _ = stderr_pipe.read_to_end(&mut buffer);
        let _ = stderr_tx.send(buffer);
    });
    let (kill_tx, kill_rx) = mpsc::channel::<()>();
    let (status_tx, status_rx) = mpsc::channel::<Result<Option<i32>, String>>();
    let waiter = std::thread::spawn(move || {
        let poll = Duration::from_millis(50);
        loop {
            match kill_rx.recv_timeout(poll) {
                Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return;
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
            match child.try_wait() {
                Ok(Some(status)) => {
                    let _ = status_tx.send(Ok(status.code()));
                    return;
                }
                Ok(None) => {}
                Err(error) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = status_tx.send(Err(format!(
                        "waiting for {} failed: {error}",
                        executable().display()
                    )));
                    return;
                }
            }
        }
    });
    let status = match status_rx.recv_timeout(SUBPROCESS_TIMEOUT) {
        Ok(result) => result,
        Err(error) => {
            let _ = kill_tx.send(());
            let _ = waiter.join();
            match error {
                mpsc::RecvTimeoutError::Timeout => panic!(
                    "command timed out after {}s: {args:?}",
                    SUBPROCESS_TIMEOUT.as_secs()
                ),
                mpsc::RecvTimeoutError::Disconnected => {
                    panic!(
                        "waiting for {} failed: output readers stopped",
                        executable().display()
                    )
                }
            }
        }
    };
    let code = match status {
        Ok(code) => code,
        Err(message) => {
            let _ = kill_tx.send(());
            let _ = waiter.join();
            panic!("{message}");
        }
    };
    let drain_deadline = Instant::now() + DRAIN_TIMEOUT;
    let drain_remaining = || {
        let now = Instant::now();
        if now >= drain_deadline {
            Duration::from_millis(0)
        } else {
            drain_deadline - now
        }
    };
    let exit_label = code.map_or_else(|| "signal".to_owned(), |value| value.to_string());
    let stdout = match stdout_rx.recv_timeout(drain_remaining()) {
        Ok(bytes) => bytes,
        Err(error) => {
            let _ = kill_tx.send(());
            let _ = waiter.join();
            match error {
                mpsc::RecvTimeoutError::Timeout => panic!(
                    "process exited with code {exit_label} but stdout pipe stayed open: {args:?}"
                ),
                mpsc::RecvTimeoutError::Disconnected => {
                    panic!(
                        "waiting for {} failed: output readers stopped",
                        executable().display()
                    )
                }
            }
        }
    };
    let stderr = match stderr_rx.recv_timeout(drain_remaining()) {
        Ok(bytes) => bytes,
        Err(error) => {
            let _ = kill_tx.send(());
            let _ = waiter.join();
            match error {
                mpsc::RecvTimeoutError::Timeout => panic!(
                    "process exited with code {exit_label} but stderr pipe stayed open: {args:?}"
                ),
                mpsc::RecvTimeoutError::Disconnected => {
                    panic!(
                        "waiting for {} failed: output readers stopped",
                        executable().display()
                    )
                }
            }
        }
    };
    let _ = waiter.join();
    Outcome {
        code,
        stdout: String::from_utf8_lossy(&stdout).into_owned(),
        stderr: String::from_utf8_lossy(&stderr).into_owned(),
    }
}

/// Fetches the source page list for a chapter through the bridge client.
///
/// This observes the page list through a fresh bridge session. It never
/// touches the CBZ the download wrote, so the count stays independent.
fn source_page_count(
    data_dir: &Path,
    jar_path: &Path,
    source_id: &str,
    chapter_url: &str,
) -> usize {
    let runtime = tokio::runtime::Runtime::new().expect("runtime");
    let factory_dir = data_dir.to_path_buf();
    let jar = jar_path.to_path_buf();
    let source_id = source_id.to_owned();
    let chapter_url = chapter_url.to_owned();
    // The bridge client bounds every request; this outer deadline bounds the
    // whole in-process check (connect plus page list) as well.
    let deadline = zxcp_bridge::BRIDGE_REQUEST_TIMEOUT * 4;
    runtime
        .block_on(async move {
            tokio::time::timeout(deadline, async move {
                let factory: zxcp_bridge::SpawnTransport = Box::new(move || {
                    let dir = factory_dir.clone();
                    Box::pin(async move {
                        let sources = zxcp_bridge::JavaSources::new(
                            None,
                            None,
                            Some(std::ffi::OsString::from("")),
                            &dir,
                        );
                        let java = zxcp_bridge::resolve_java(
                            &sources,
                            &zxcp_bridge::CommandProbe::default(),
                        )
                        .await
                        .map_err(|error| zxcp_bridge::BridgeError::Java(error.to_string()))?;
                        zxcp_bridge::spawn_bridge(&java, Some(&dir)).await
                    })
                });
                let mut session = zxcp_bridge::BridgeSession::new(factory);
                let (mut client, _handshake) = session
                    .connect()
                    .await
                    .expect("bridge connects for the source page list");
                let list = client
                    .get_page_list_with_headers(&jar, &source_id, &chapter_url)
                    .await
                    .expect("source page list returns a result");
                let count = list.pages.len();
                client.close().await;
                count
            })
            .await
        })
        .expect("in-process bridge check finishes within its deadline")
}

/// Asserts an exact exit code, printing both streams on failure.
fn assert_code(outcome: &Outcome, expected: i32) {
    assert_eq!(
        outcome.code,
        Some(expected),
        "stdout:\n{}\nstderr:\n{}",
        outcome.stdout,
        outcome.stderr
    );
}

/// Asserts that a live-test step succeeded, naming the step on failure.
///
/// A failure here can mean the network, the published index, the chosen
/// extension, or the stock runtime. The message asks the reader to check the
/// captured output for a missing Java module before changing the runtime.
fn assert_live_success(outcome: &Outcome, step: &str) {
    assert_eq!(
        outcome.code,
        Some(0),
        "live step `{step}` failed:\nstdout:\n{}\nstderr:\n{}\n\
         If the output reports a missing Java module, the stock Temurin 21 JRE \
         lacks a module this workflow needs; revisit the Java 21 decision \
         before adding a linked runtime image.",
        outcome.stdout,
        outcome.stderr
    );
}

/// Prepends the JSON and data-directory global flags to a command.
fn json_data_args<'a>(data_dir: &'a Path, args: &[&'a str]) -> Vec<&'a str> {
    let mut out = vec![
        "--json",
        "--data-dir",
        data_dir
            .to_str()
            .unwrap_or_else(|| panic!("data path is not UTF-8: {}", data_dir.display())),
    ];
    out.extend_from_slice(args);
    out
}

/// Converts a path into one argument value, so spaces stay inside one argv.
fn path_arg(path: &Path) -> String {
    path.to_str()
        .unwrap_or_else(|| panic!("path is not UTF-8: {}", path.display()))
        .to_owned()
}

/// Escapes text the way XML metadata requires it.
fn xml_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

#[test]
fn help_and_version_work_without_a_runtime() {
    let dir = TempDir::new().expect("working directory");

    let help = run(&["--help"], dir.path());
    assert_code(&help, 0);
    for command in [
        "handshake",
        "repo",
        "ext",
        "manga",
        "download",
        "search",
        "jre",
        "completions",
    ] {
        assert!(
            help.stdout.contains(command),
            "help does not list `{command}`:\n{}",
            help.stdout
        );
    }

    let version = run(&["--version"], dir.path());
    assert_code(&version, 0);
    assert!(
        version.stdout.contains(env!("CARGO_PKG_VERSION")),
        "version output:\n{}",
        version.stdout
    );

    for (args, needle) in [
        (&["repo", "--help"][..], "add"),
        (&["ext", "--help"][..], "install"),
        (&["jre", "--help"][..], "install"),
        (&["search", "--help"][..], "--source"),
        (&["download", "--help"][..], "--padding-width"),
        (&["completions", "--help"][..], "bash"),
    ] {
        let output = run(args, dir.path());
        assert_code(&output, 0);
        assert!(
            output.stdout.contains(needle),
            "help for {args:?} does not contain `{needle}`:\n{}",
            output.stdout
        );
    }
}

#[test]
fn invalid_arguments_exit_with_the_usage_code() {
    let dir = TempDir::new().expect("working directory");

    let cases: Vec<&[&str]> = vec![
        &["no-such-command"],
        &["--definitely-not-a-flag"],
        &["search"],
        &["repo", "add"],
        &["ext", "install"],
        &["manga"],
        &["repo", "list", "unexpected"],
        &["completions", "tcsh"],
        &[
            "download",
            "--padding-width",
            "wide",
            "https://example.invalid/a/1",
        ],
    ];
    for args in cases {
        let output = run(args, dir.path());
        assert_eq!(
            output.code,
            Some(2),
            "arguments {args:?} should exit 2:\n{}\n{}",
            output.stdout,
            output.stderr
        );
    }

    let unknown_flag = run(&["--definitely-not-a-flag"], dir.path());
    assert!(
        unknown_flag.stderr.contains("unexpected argument"),
        "stderr:\n{}",
        unknown_flag.stderr
    );
}

#[test]
fn completions_generate_shell_scripts() {
    let dir = TempDir::new().expect("working directory");

    for shell in ["bash", "zsh", "fish"] {
        let output = run(&["completions", shell], dir.path());
        assert_code(&output, 0);
        assert!(
            output.stdout.contains("zxcp"),
            "completions for {shell}:\n{}",
            output.stdout
        );
    }
}

#[test]
fn missing_and_malformed_config_files_are_usage_errors() {
    let dir = TempDir::new().expect("working directory");

    let missing = run(
        &[
            "--json",
            "--config",
            &path_arg(&dir.path().join("absent.json")),
            "jre",
            "list",
        ],
        dir.path(),
    );
    assert_code(&missing, 2);
    let error = missing.json();
    assert_eq!(error["ok"], false);
    assert_eq!(error["code"], "usage");
    assert!(
        error["message"]
            .as_str()
            .is_some_and(|text| !text.is_empty())
    );

    let bad_path = dir.path().join("bad.json");
    fs::write(&bad_path, b"{not json").expect("write malformed config");
    let malformed = run(
        &["--json", "--config", &path_arg(&bad_path), "jre", "list"],
        dir.path(),
    );
    assert_code(&malformed, 2);
    assert_eq!(malformed.json()["code"], "usage");
}

#[test]
fn empty_state_commands_report_empty_results_and_repeat_cleanly() {
    let dir = TempDir::new().expect("working directory");
    let data_dir = dir.path().join("data dir ünïcode");

    for attempt in 0..2 {
        let repos = run(&json_data_args(&data_dir, &["repo", "list"]), dir.path());
        assert_code(&repos, 0);
        let repos = repos.json();
        assert_eq!(repos["ok"], true, "attempt {attempt}");
        assert_eq!(repos["command"], "repo list");
        assert_eq!(repos["repositories"], serde_json::json!([]));

        let extensions = run(&json_data_args(&data_dir, &["ext", "list"]), dir.path());
        assert_code(&extensions, 0);
        let extensions = extensions.json();
        assert_eq!(extensions["ok"], true);
        assert_eq!(extensions["count"], 0);
        assert_eq!(extensions["extensions"], serde_json::json!([]));

        let runtime = run(&json_data_args(&data_dir, &["jre", "remove"]), dir.path());
        assert_code(&runtime, 0);
        assert_eq!(runtime.json()["removed"], false);
    }

    let search = run(
        &json_data_args(&data_dir, &["ext", "search", "nothing-here"]),
        dir.path(),
    );
    assert_code(&search, 0);
    assert_eq!(search.json()["count"], 0);

    let update = run(&json_data_args(&data_dir, &["repo", "update"]), dir.path());
    assert_code(&update, 0);
    let update = update.json();
    assert_eq!(update["ok"], true);
    assert_eq!(update["repositories"], serde_json::json!([]));

    let runtime = run(&json_data_args(&data_dir, &["jre", "list"]), dir.path());
    assert_code(&runtime, 0);
    let runtime = runtime.json();
    assert_eq!(runtime["ok"], true);
    assert!(runtime["installed"].is_null());

    let missing_repo = run(
        &json_data_args(&data_dir, &["repo", "remove", "absent-repository"]),
        dir.path(),
    );
    assert_code(&missing_repo, 1);
    let missing_repo = missing_repo.json();
    assert_eq!(missing_repo["ok"], false);
    assert_eq!(missing_repo["code"], "error");

    let missing_ext = run(
        &json_data_args(&data_dir, &["ext", "info", "eu.example.absent"]),
        dir.path(),
    );
    assert_code(&missing_ext, 1);
    assert_eq!(missing_ext.json()["code"], "error");

    let no_source = run(
        &json_data_args(&data_dir, &["search", "anything"]),
        dir.path(),
    );
    assert_code(&no_source, 1);
    assert_eq!(no_source.json()["code"], "error");
}

#[test]
fn a_relative_data_directory_is_created_inside_the_working_directory() {
    let dir = TempDir::new().expect("working directory");

    let output = run(
        &["--json", "--data-dir", "relative data", "repo", "list"],
        dir.path(),
    );
    assert_code(&output, 0);
    assert_eq!(output.json()["ok"], true);
    assert!(
        dir.path().join("relative data").is_dir(),
        "relative data directory was not created"
    );
}

#[test]
fn an_unwritable_data_directory_is_a_general_error() {
    let dir = TempDir::new().expect("working directory");
    let blocker = dir.path().join("blocker");
    fs::write(&blocker, b"a file, not a directory").expect("write blocker file");
    let data_dir = blocker.join("data");

    let output = run(&json_data_args(&data_dir, &["repo", "list"]), dir.path());
    assert_code(&output, 1);
    let error = output.json();
    assert_eq!(error["ok"], false);
    assert_eq!(error["code"], "error");
}

#[test]
fn download_argument_validation_happens_before_any_runtime_work() {
    let dir = TempDir::new().expect("working directory");
    let data_dir = dir.path().join("data");

    for extra in [
        &["--padding-width", "0"][..],
        &["--retry-delays", "0"][..],
        &["--retry-delays", "later"][..],
        &["--retry-delays", ""][..],
    ] {
        let mut args = vec!["download", "https://example.invalid/series/1"];
        args.extend_from_slice(extra);
        let output = run(&json_data_args(&data_dir, &args), dir.path());
        assert_eq!(
            output.code,
            Some(2),
            "arguments {args:?} should exit 2:\n{}\n{}",
            output.stdout,
            output.stderr
        );
        assert_eq!(output.json()["code"], "usage");
    }
}

#[test]
fn a_missing_runtime_reports_bridge_unavailable_as_json() {
    let dir = TempDir::new().expect("working directory");
    let data_dir = dir.path().join("data");
    let envs = [("ZXCP_JAVA", "/nonexistent/zxcp-no-java")];

    let handshake = run_env(
        &json_data_args(&data_dir, &["handshake"]),
        dir.path(),
        &envs,
    );
    assert_code(&handshake, 5);
    let handshake = handshake.json();
    assert_eq!(handshake["ok"], false);
    assert_eq!(handshake["code"], "bridge_unavailable");
    assert_eq!(handshake["details"], serde_json::json!({}));
}

/// Runs the live workflow against the published index and one extension.
///
/// The live workflow runs only when `ZXCP_E2E_LIVE` is `1` on Linux x64.
/// Normal `cargo test` runs stay offline. The runtime is installed through
/// the CLI into a temporary data directory and every later step runs with
/// an empty `PATH` and no Java environment variables, so only that managed
/// runtime can be found. A live run on any other platform fails.
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "install, browse, download, and archive checks form one live workflow"
)]
fn live_index_extension_search_and_chapter_download() {
    if std::env::var("ZXCP_E2E_LIVE").as_deref() != Ok("1") {
        eprintln!("skipping live test: set ZXCP_E2E_LIVE=1 to run it");
        return;
    }
    let platform_supported = std::env::consts::OS == "linux" && std::env::consts::ARCH == "x86_64";
    assert!(
        platform_supported,
        "live test requested on this platform; it runs on Linux x64 only"
    );

    let managed_only = [("PATH", "")];

    let dir = TempDir::new().expect("working directory");
    let data_dir = dir.path().join("data dir");
    let output_dir = dir.path().join("output dir");

    let install = run_env(
        &json_data_args(&data_dir, &["jre", "install"]),
        dir.path(),
        &managed_only,
    );
    assert_live_success(&install, "jre install");
    let installed = install.json();
    assert_eq!(installed["ok"], true);
    let runtime_version = installed["version"]
        .as_str()
        .expect("jre install reports a version")
        .to_owned();
    assert_ne!(runtime_version, "");

    let list = run_env(
        &json_data_args(&data_dir, &["jre", "list"]),
        dir.path(),
        &managed_only,
    );
    assert_live_success(&list, "jre list");
    assert_eq!(list.json()["installed"]["version"], runtime_version);

    let handshake = run_env(
        &json_data_args(&data_dir, &["handshake"]),
        dir.path(),
        &managed_only,
    );
    assert_live_success(&handshake, "handshake");
    let handshake = handshake.json();
    assert_eq!(handshake["ok"], true);
    assert!(
        handshake["extensionLibVersions"]
            .as_array()
            .is_some_and(|versions| versions.iter().any(|value| value == &Value::from(6))),
        "handshake: {handshake}"
    );

    let added = run_env(
        &json_data_args(&data_dir, &["repo", "add", LIVE_INDEX_URL]),
        dir.path(),
        &managed_only,
    );
    assert_live_success(&added, "repo add");
    let added = added.json();
    assert_eq!(added["ok"], true);
    let actual_fingerprint = added["repository"]["fingerprint"].as_str().unwrap_or("");
    assert_eq!(
        actual_fingerprint, LIVE_FINGERPRINT,
        "index fingerprint changed; verify the new signing key through the upstream \
         repository page out of band before updating LIVE_FINGERPRINT"
    );
    assert!(
        added["extensionCount"]
            .as_u64()
            .is_some_and(|count| count > 0),
        "repo add reported no extensions: {added}"
    );
    assert!(
        added["sourceCount"].as_u64().is_some_and(|count| count > 0),
        "repo add reported no sources: {added}"
    );

    let repos = run_env(
        &json_data_args(&data_dir, &["repo", "list"]),
        dir.path(),
        &managed_only,
    );
    assert_live_success(&repos, "repo list");
    let repos = repos.json();
    let stored = repos["repositories"]
        .as_array()
        .and_then(|rows| {
            rows.iter()
                .find(|row| row["fingerprint"] == LIVE_FINGERPRINT)
        })
        .unwrap_or_else(|| panic!("repository pin was not stored: {repos}"));
    assert_eq!(stored["indexUrl"], LIVE_INDEX_URL);

    let refreshed = run_env(
        &json_data_args(&data_dir, &["repo", "update"]),
        dir.path(),
        &managed_only,
    );
    assert_live_success(&refreshed, "repo update");

    let listed = run_env(
        &json_data_args(&data_dir, &["ext", "list"]),
        dir.path(),
        &managed_only,
    );
    assert_live_success(&listed, "ext list");
    let listed = listed.json();
    let listed = listed["extensions"]
        .as_array()
        .and_then(|rows| rows.iter().find(|row| row["package"] == LIVE_PACKAGE))
        .unwrap_or_else(|| {
            panic!(
                "extension {LIVE_PACKAGE} was not listed; check the upstream index \
                 and site for a removal or rename before changing LIVE_PACKAGE"
            )
        });
    assert_eq!(listed["supported"], true, "extension row: {listed}");

    let installed_ext = run_env(
        &json_data_args(&data_dir, &["ext", "install", LIVE_PACKAGE]),
        dir.path(),
        &managed_only,
    );
    assert_live_success(&installed_ext, "ext install");
    let installed_ext = installed_ext.json();
    assert_eq!(installed_ext["ok"], true);
    assert_eq!(installed_ext["package"], LIVE_PACKAGE);
    assert_eq!(installed_ext["alreadyInstalled"], false);
    assert_eq!(installed_ext["signerFingerprint"], LIVE_FINGERPRINT);
    let jar_path = PathBuf::from(
        installed_ext["jarPath"]
            .as_str()
            .unwrap_or_else(|| panic!("ext install reported no JAR path: {installed_ext}")),
    );
    let jar_meta = fs::metadata(&jar_path).expect("installed JAR exists");
    assert!(jar_meta.len() > 0, "installed JAR is empty");

    let info = run_env(
        &json_data_args(&data_dir, &["ext", "info", LIVE_PACKAGE]),
        dir.path(),
        &managed_only,
    );
    assert_live_success(&info, "ext info");
    let info = info.json();
    let sources = info["sources"]
        .as_array()
        .unwrap_or_else(|| panic!("ext info reported no sources: {info}"));
    let source = sources
        .iter()
        .find(|row| row["language"] == "en")
        .unwrap_or_else(|| {
            panic!(
                "ext info reported no English source; check the upstream index \
                 before changing the source selection in this test"
            )
        });
    let source_id = source["id"]
        .as_str()
        .unwrap_or_else(|| panic!("source has no id: {source}"))
        .to_owned();
    assert_ne!(source_id, "");

    let search_args = vec![
        "--json".to_owned(),
        "--data-dir".to_owned(),
        path_arg(&data_dir),
        "search".to_owned(),
        LIVE_QUERY.to_owned(),
        "--source".to_owned(),
        source_id.clone(),
    ];
    let found = run_owned(&search_args, dir.path(), &managed_only);
    assert_live_success(&found, "search");
    let found = found.json();
    assert_eq!(found["ok"], true);
    assert!(
        found["count"].as_u64().is_some_and(|count| count > 0),
        "search found nothing: {found}"
    );
    let first_title = found["results"][0]["title"]
        .as_str()
        .unwrap_or_else(|| panic!("search result has no title: {found}"));
    assert!(
        first_title
            .to_lowercase()
            .contains(&LIVE_QUERY.to_lowercase()),
        "top search result {first_title:?} does not match query {LIVE_QUERY:?}"
    );
    let series_url = found["results"][0]["url"]
        .as_str()
        .unwrap_or_else(|| panic!("search result has no URL: {found}"))
        .to_owned();

    let manga_args = vec![
        "--json".to_owned(),
        "--data-dir".to_owned(),
        path_arg(&data_dir),
        "manga".to_owned(),
        series_url.clone(),
        "--source".to_owned(),
        source_id.clone(),
    ];
    let manga = run_owned(&manga_args, dir.path(), &managed_only);
    assert_live_success(&manga, "manga");
    let manga = manga.json();
    assert_eq!(manga["ok"], true);
    let title = manga["title"]
        .as_str()
        .unwrap_or_else(|| panic!("manga reported no title: {manga}"))
        .to_owned();
    assert_ne!(title, "");
    let chapters = manga["chapters"]
        .as_array()
        .unwrap_or_else(|| panic!("manga reported no chapter list: {manga}"));
    assert!(!chapters.is_empty(), "manga reported no chapters: {manga}");
    let chapter = chapters
        .iter()
        .find(|row| row["url"].as_str().is_some_and(|url| !url.is_empty()))
        .unwrap_or_else(|| panic!("no chapter has a URL: {manga}"));
    let chapter_url = chapter["url"].as_str().expect("chapter URL").to_owned();
    let chapter_number = chapter["number"]
        .as_f64()
        .unwrap_or_else(|| panic!("chapter has no number: {chapter}"));

    let download_args = vec![
        "--json".to_owned(),
        "--data-dir".to_owned(),
        path_arg(&data_dir),
        "download".to_owned(),
        chapter_url.clone(),
        "--source".to_owned(),
        source_id.clone(),
        "--output".to_owned(),
        path_arg(&output_dir),
        "--retry-delays".to_owned(),
        "1,1,1".to_owned(),
    ];
    let downloaded = run_owned(&download_args, dir.path(), &managed_only);
    assert_live_success(&downloaded, "download");
    let downloaded = downloaded.json();
    assert_eq!(downloaded["ok"], true);
    assert_eq!(downloaded["command"], "download");
    assert_eq!(downloaded["chapterUrl"], chapter_url);

    let reported_pages = usize::try_from(
        downloaded["pages"]
            .as_u64()
            .unwrap_or_else(|| panic!("download reported no page count: {downloaded}")),
    )
    .expect("reported page count fits in memory");
    assert!(
        reported_pages > 0,
        "download reported no pages: {downloaded}"
    );

    let cbz_path = PathBuf::from(
        downloaded["path"]
            .as_str()
            .unwrap_or_else(|| panic!("download reported no CBZ path: {downloaded}")),
    );
    assert!(
        cbz_path.starts_with(&output_dir),
        "CBZ path {} is outside the output directory",
        cbz_path.display()
    );
    let cbz_name = cbz_path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default()
        .to_owned();
    assert!(
        cbz_name.starts_with("Chapter ")
            && Path::new(&cbz_name)
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("cbz")),
        "unexpected CBZ name: {cbz_name}"
    );

    let cover_path = PathBuf::from(
        downloaded["cover"]
            .as_str()
            .unwrap_or_else(|| panic!("download reported no cover path: {downloaded}")),
    );
    let cover_meta = fs::metadata(&cover_path).expect("cover file exists");
    assert!(cover_meta.len() > 0, "cover file is empty");
    assert_eq!(
        cover_path.parent(),
        cbz_path.parent(),
        "cover and CBZ should sit in the same series directory"
    );

    let source_pages = source_page_count(&data_dir, &jar_path, &source_id, &chapter_url);
    assert!(source_pages > 0, "source page list is empty");
    assert_eq!(
        reported_pages, source_pages,
        "download reported {reported_pages} pages but the source page list has {source_pages}"
    );

    let file = fs::File::open(&cbz_path).expect("open CBZ");
    let mut archive = ZipArchive::new(file).expect("read CBZ");
    let names: Vec<String> = (0..archive.len())
        .map(|index| {
            archive
                .by_index(index)
                .expect("CBZ entry")
                .name()
                .expect("CBZ entry name")
                .into_owned()
        })
        .collect();
    assert_eq!(
        names.len(),
        source_pages + 1,
        "CBZ entries {names:?} do not match the source page count {source_pages}"
    );
    for (position, name) in names.iter().take(source_pages).enumerate() {
        assert!(
            name.starts_with(&format!("{:03}.", position + 1)),
            "page entry {position} has an unexpected name: {name}"
        );
    }
    assert_eq!(names.last().map(String::as_str), Some("ComicInfo.xml"));

    let mut info_entry = archive
        .by_name("ComicInfo.xml")
        .expect("ComicInfo entry in CBZ");
    let mut xml = String::new();
    info_entry
        .read_to_string(&mut xml)
        .expect("read ComicInfo.xml");
    assert!(
        xml.starts_with("<?xml version=\"1.0\" encoding=\"utf-8\"?>"),
        "ComicInfo.xml:\n{xml}"
    );
    assert!(
        xml.contains(&format!("<Series>{}</Series>", xml_escape(&title))),
        "ComicInfo.xml does not carry the series title:\n{xml}"
    );
    let number_text = xml
        .split("<Number>")
        .nth(1)
        .and_then(|rest| rest.split("</Number>").next())
        .unwrap_or_else(|| panic!("ComicInfo.xml has no Number:\n{xml}"));
    let number_in_file: f64 = number_text
        .trim()
        .parse()
        .unwrap_or_else(|_| panic!("ComicInfo number is not numeric: {number_text}"));
    assert!(
        (number_in_file - chapter_number).abs() < 0.001,
        "ComicInfo number {number_in_file} differs from chapter number {chapter_number}:\n{xml}"
    );
}
