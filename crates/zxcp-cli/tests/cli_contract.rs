// SPDX-License-Identifier: GPL-3.0-or-later

//! Scriptable CLI surface: global flags, configuration, codes, and output streams.

#[path = "../../zxcp-bridge/tests/common/respond.rs"]
mod respond;

use assert_cmd::Command;
use clap::CommandFactory;
use insta::{assert_debug_snapshot, assert_snapshot};
use respond::{Reply, responding_factory, responding_with};
use serde_json::{Value, json};
use tempfile::TempDir;
use tracing::level_filters::LevelFilter;
use zxcp_bridge::SpawnTransport;
use zxcp_cli::{
    Cli, Command as CliCommand, EXIT_CODE_TABLE, FAILURE_CODES, no_confirmation, run_with_streams,
    tracing_level,
};
use zxcp_ext::{Store, store::InstalledExtension};

fn cli() -> Command {
    Command::cargo_bin("zxcp").expect("zxcp binary")
}

/// Remove the platform executable suffix clap copies from the argv0 file name.
///
/// On Windows the binary file is `zxcp.exe`, so help renders
/// `Usage: zxcp.exe ...`. The snapshot records the canonical name.
fn normalize_help_for_snapshot(text: String) -> String {
    text.replacen("Usage: zxcp.exe", "Usage: zxcp", 1)
}

fn config_file(dir: &TempDir, body: &Value) -> std::path::PathBuf {
    let path = dir.path().join("config.json");
    std::fs::write(&path, serde_json::to_vec(body).expect("serialize config"))
        .expect("write config");
    path
}

fn entry_names(dir: &std::path::Path) -> Vec<std::ffi::OsString> {
    let mut names: Vec<_> = std::fs::read_dir(dir)
        .expect("read directory entries")
        .filter_map(Result::ok)
        .map(|entry| entry.file_name())
        .collect();
    names.sort();
    names
}

#[test]
fn top_level_help_lists_every_command_with_a_description() {
    let output = cli().arg("--help").output().expect("run --help");

    let text = String::from_utf8(output.stdout).expect("help is UTF-8");
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let mut found = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        let Some(name) = trimmed.split_whitespace().next() else {
            continue;
        };
        if [
            "handshake",
            "repo",
            "ext",
            "manga",
            "download",
            "search",
            "jre",
            "completions",
        ]
        .contains(&name)
        {
            assert!(
                trimmed.len() > name.len(),
                "command {name} has no short description: {line}"
            );
            found.push(name);
        }
    }
    assert_eq!(
        found,
        [
            "handshake",
            "repo",
            "ext",
            "manga",
            "download",
            "search",
            "jre",
            "completions"
        ]
    );
}

#[test]
fn a_bad_global_flag_exits_two() {
    let output = cli()
        .arg("--definitely-not-a-flag")
        .output()
        .expect("run bad flag");

    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("unexpected argument"), "stderr: {stderr}");
}

#[test]
fn global_flags_are_accepted_on_several_commands() {
    let config = TempDir::new().expect("config directory");
    let data = TempDir::new().expect("data directory");
    let config = config_file(&config, &json!({}));

    // Each command has one expected outcome under the same flag set. Search
    // on an empty data directory exits 1 with the no-source error.
    let expected: &[(&[&str], Option<i32>)] = &[
        (&["repo", "list"], Some(0)),
        (&["ext", "list"], Some(0)),
        (&["jre", "list"], Some(0)),
        (&["search", "nothing"], Some(1)),
    ];
    for (args, code) in expected {
        let output = cli()
            .args(["-q", "-vv", "--no-color", "--no-progress"])
            .arg("--config")
            .arg(&config)
            .arg("--data-dir")
            .arg(data.path())
            .args(*args)
            .output()
            .expect("run with global flags");

        assert_eq!(
            output.status.code(),
            *code,
            "command {args:?} stderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        if *args == ["search", "nothing"] {
            assert!(
                String::from_utf8_lossy(&output.stderr).contains("no source is available"),
                "stderr: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }
}

#[test]
fn the_config_data_dir_is_used_without_an_explicit_one() {
    let config = TempDir::new().expect("config directory");
    let data = TempDir::new().expect("data directory");
    // Seed the runtime manifest only in the configured directory. The seeded
    // version in the list result proves that directory was read.
    let jre_dir = data.path().join("jre");
    std::fs::create_dir_all(&jre_dir).expect("create runtime directory");
    std::fs::write(
        jre_dir.join("manifest.json"),
        br#"{"version":"21-test","directory":"runtime-test","os":"linux","arch":"x86_64"}"#,
    )
    .expect("write runtime manifest");
    let config = config_file(&config, &json!({ "data_dir": data.path() }));

    let output = cli()
        .arg("--json")
        .arg("--config")
        .arg(&config)
        .args(["jre", "list"])
        .output()
        .expect("run with config");

    assert!(output.status.success());
    let result: Value = serde_json::from_slice(&output.stdout).expect("one JSON object");
    assert_eq!(result["ok"], true);
    assert_eq!(result["installed"]["version"], "21-test");
    assert_eq!(result["installed"]["directory"], "runtime-test");
}

#[test]
fn an_explicit_data_dir_overrides_the_config() {
    let config = TempDir::new().expect("config directory");
    let from_config = TempDir::new().expect("config data directory");
    let explicit = TempDir::new().expect("explicit data directory");
    let config = config_file(&config, &json!({ "data_dir": from_config.path() }));
    let sentinel = explicit.path().join("sentinel");
    std::fs::write(&sentinel, b"kept").expect("write sentinel");

    let output = cli()
        .arg("--json")
        .arg("--config")
        .arg(&config)
        .arg("--data-dir")
        .arg(explicit.path())
        .args(["jre", "list"])
        .output()
        .expect("run with both directories");

    assert!(output.status.success());
    assert!(sentinel.exists(), "explicit directory was not used");
}

#[test]
fn a_missing_config_is_a_usage_error() {
    let dir = TempDir::new().expect("directory");
    let missing = dir.path().join("absent.json");

    let output = cli()
        .arg("--json")
        .arg("--config")
        .arg(&missing)
        .args(["jre", "list"])
        .output()
        .expect("run with missing config");

    assert_eq!(output.status.code(), Some(2));
    let error: Value = serde_json::from_slice(&output.stdout).expect("one JSON object");
    assert_eq!(error["code"], "usage");
}

#[test]
fn an_explicit_data_dir_still_requires_a_valid_config() {
    let dir = TempDir::new().expect("directory");
    let data = TempDir::new().expect("data directory");
    let malformed = dir.path().join("bad.json");
    std::fs::write(&malformed, b"{not json").expect("write malformed config");

    for config in [malformed, dir.path().join("absent.json")] {
        let output = cli()
            .arg("--json")
            .arg("--config")
            .arg(&config)
            .arg("--data-dir")
            .arg(data.path())
            .args(["jre", "list"])
            .output()
            .expect("run with explicit data dir and bad config");

        assert_eq!(
            output.status.code(),
            Some(2),
            "config: {}",
            config.display()
        );
        let error: Value = serde_json::from_slice(&output.stdout).expect("one JSON object");
        assert_eq!(error["code"], "usage");
    }
}

#[test]
fn an_unknown_config_key_is_a_usage_error() {
    let config = TempDir::new().expect("config directory");
    let config = config_file(&config, &json!({ "dta_dir": "/tmp/nowhere" }));

    let output = cli()
        .arg("--json")
        .arg("--config")
        .arg(&config)
        .args(["jre", "list"])
        .output()
        .expect("run with unknown config key");

    assert_eq!(output.status.code(), Some(2));
    let error: Value = serde_json::from_slice(&output.stdout).expect("one JSON object");
    assert_eq!(error["code"], "usage");
    assert!(
        error["message"]
            .as_str()
            .is_some_and(|message| message.contains("unknown field")),
        "message: {}",
        error["message"]
    );
}

#[test]
fn an_empty_config_data_dir_is_a_usage_error() {
    let config = TempDir::new().expect("config directory");
    let config = config_file(&config, &json!({ "data_dir": "" }));

    let output = cli()
        .arg("--json")
        .arg("--config")
        .arg(&config)
        .args(["jre", "list"])
        .output()
        .expect("run with empty config data dir");

    assert_eq!(output.status.code(), Some(2));
    let error: Value = serde_json::from_slice(&output.stdout).expect("one JSON object");
    assert_eq!(error["code"], "usage");
}

#[test]
fn a_whitespace_only_data_dir_is_a_usage_error() {
    let config_dir = TempDir::new().expect("config directory");
    let config = config_file(&config_dir, &json!({ "data_dir": " " }));
    let config_before = entry_names(config_dir.path());

    let from_config = cli()
        .current_dir(config_dir.path())
        .arg("--json")
        .arg("--config")
        .arg(&config)
        .args(["jre", "list"])
        .output()
        .expect("run with whitespace config data dir");
    assert_eq!(from_config.status.code(), Some(2));
    assert_eq!(
        entry_names(config_dir.path()),
        config_before,
        "directory entries changed"
    );

    let work = TempDir::new().expect("working directory");
    let work_before = entry_names(work.path());
    let from_flag = cli()
        .current_dir(work.path())
        .arg("--json")
        .arg("--data-dir")
        .arg(" ")
        .args(["jre", "list"])
        .output()
        .expect("run with whitespace data dir flag");
    assert_eq!(from_flag.status.code(), Some(2));
    assert_eq!(
        entry_names(work.path()),
        work_before,
        "directory entries changed"
    );

    let empty_flag = cli()
        .current_dir(work.path())
        .arg("--json")
        .arg("--data-dir")
        .arg("")
        .args(["jre", "list"])
        .output()
        .expect("run with empty data dir flag");
    assert_eq!(empty_flag.status.code(), Some(2));
}

#[test]
fn a_relative_config_data_dir_resolves_against_the_working_directory() {
    let work = TempDir::new().expect("working directory");
    let config_dir = TempDir::new().expect("config directory");
    let config = config_file(&config_dir, &json!({ "data_dir": "relative-data" }));

    let output = cli()
        .current_dir(work.path())
        .arg("--json")
        .arg("--config")
        .arg(&config)
        .args(["repo", "list"])
        .output()
        .expect("run with relative config data dir");

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        work.path().join("relative-data/zxcp.sqlite3").exists(),
        "relative data dir was not created under the working directory"
    );
    assert!(
        !config_dir.path().join("relative-data").exists(),
        "relative data dir resolved against the config directory"
    );
}

#[test]
fn top_level_help_documents_every_exit_code_in_the_table() {
    let output = cli().arg("--help").output().expect("run --help");
    assert!(output.status.success());
    let text = String::from_utf8(output.stdout).expect("help is UTF-8");
    for (code, description) in EXIT_CODE_TABLE {
        assert!(
            text.contains(&format!("{code} {description}")),
            "help omits exit code {code} ({description}): {text}"
        );
    }
}

#[test]
fn a_malformed_config_is_a_usage_error() {
    let dir = TempDir::new().expect("directory");
    let path = dir.path().join("bad.json");
    std::fs::write(&path, b"{not json").expect("write malformed config");

    let output = cli()
        .arg("--json")
        .arg("--config")
        .arg(&path)
        .args(["jre", "list"])
        .output()
        .expect("run with malformed config");

    assert_eq!(output.status.code(), Some(2));
    let error: Value = serde_json::from_slice(&output.stdout).expect("one JSON object");
    assert_eq!(error["code"], "usage");
    assert_eq!(error["ok"], false);
    assert_eq!(error["details"], json!({}));
}

#[test]
fn no_color_and_piped_output_have_no_escape_sequences() {
    let output = cli()
        .arg("--help")
        .env("NO_COLOR", "1")
        .output()
        .expect("run help with NO_COLOR");

    assert!(output.status.success());
    assert!(
        !output.stdout.contains(&0x1b),
        "stdout contains an escape sequence"
    );
    assert!(
        !output.stderr.contains(&0x1b),
        "stderr contains an escape sequence"
    );
}

#[test]
fn the_no_color_flag_has_no_escape_sequences() {
    let output = cli()
        .args(["--no-color", "--help"])
        .output()
        .expect("run help with --no-color");

    assert!(output.status.success());
    assert!(!output.stdout.contains(&0x1b));
}

#[test]
fn quiet_suppresses_human_output_but_keeps_the_json_result() {
    let data = TempDir::new().expect("data directory");
    let human = cli()
        .arg("--data-dir")
        .arg(data.path())
        .args(["-q", "jre", "list"])
        .output()
        .expect("run quiet command");

    assert!(human.status.success());
    assert!(
        human.stdout.is_empty(),
        "stdout: {}",
        String::from_utf8_lossy(&human.stdout)
    );
    assert!(
        human.stderr.is_empty(),
        "stderr: {}",
        String::from_utf8_lossy(&human.stderr)
    );

    let machine = cli()
        .arg("--data-dir")
        .arg(data.path())
        .args(["--json", "-q", "jre", "list"])
        .output()
        .expect("run quiet json command");

    assert!(machine.status.success());
    let result: Value = serde_json::from_slice(&machine.stdout).expect("one JSON object");
    assert_eq!(result["ok"], true);
}

#[tokio::test]
async fn quiet_suppresses_human_stdout_with_a_working_bridge() {
    let dir = TempDir::new().expect("data directory");
    let cli = Cli {
        json: false,
        yes: false,
        data_dir: Some(dir.path().to_path_buf()),
        quiet: true,
        verbose: 0,
        no_color: false,
        no_progress: false,
        config: None,
        command: CliCommand::Handshake,
    };

    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let code = run_with_streams(
        cli,
        responding_factory(Vec::new(), None),
        &mut stdout,
        &mut stderr,
        no_confirmation(),
    )
    .await;

    assert_eq!(code, 0);
    assert!(
        stdout.is_empty(),
        "stdout: {}",
        String::from_utf8_lossy(&stdout)
    );
    assert!(
        stderr.is_empty(),
        "stderr: {}",
        String::from_utf8_lossy(&stderr)
    );
}

#[tokio::test]
async fn json_and_quiet_keep_the_result_but_silence_stderr() {
    let dir = TempDir::new().expect("data directory");
    let cli = Cli {
        json: true,
        yes: false,
        data_dir: Some(dir.path().to_path_buf()),
        quiet: true,
        verbose: 0,
        no_color: false,
        no_progress: false,
        config: None,
        command: CliCommand::Handshake,
    };

    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let code = run_with_streams(
        cli,
        responding_factory(Vec::new(), None),
        &mut stdout,
        &mut stderr,
        no_confirmation(),
    )
    .await;

    assert_eq!(code, 0);
    let text = String::from_utf8(stdout).expect("stdout is UTF-8");
    assert_eq!(text.lines().count(), 1, "stdout: {text}");
    let data: Value = serde_json::from_str(text.trim()).expect("one JSON object");
    assert_eq!(data["ok"], true);
    assert_eq!(data["command"], "handshake");
    assert!(
        stderr.is_empty(),
        "stderr: {}",
        String::from_utf8_lossy(&stderr)
    );
}

struct ClosedStdout;

impl std::io::Write for ClosedStdout {
    fn write(&mut self, _bytes: &[u8]) -> std::io::Result<usize> {
        Err(std::io::Error::other("stdout is closed"))
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Err(std::io::Error::other("stdout is closed"))
    }
}

#[tokio::test]
async fn quiet_json_stdout_failure_keeps_the_stderr_fallback() {
    let dir = TempDir::new().expect("data directory");
    let cli = Cli {
        json: true,
        yes: false,
        data_dir: Some(dir.path().to_path_buf()),
        quiet: true,
        verbose: 0,
        no_color: false,
        no_progress: false,
        config: None,
        command: CliCommand::Handshake,
    };

    let mut stdout = ClosedStdout;
    let mut stderr = Vec::new();
    let code = run_with_streams(
        cli,
        responding_factory(Vec::new(), None),
        &mut stdout,
        &mut stderr,
        no_confirmation(),
    )
    .await;

    assert_eq!(code, 1);
    let errors = String::from_utf8_lossy(&stderr);
    assert!(
        errors.contains("stdout is closed"),
        "stderr fallback was swallowed; stderr: {errors}"
    );
}

#[test]
fn exit_code_table_is_snapshotted() {
    assert_debug_snapshot!(EXIT_CODE_TABLE);
}

#[test]
fn failure_code_set_is_snapshotted() {
    assert_debug_snapshot!(FAILURE_CODES);
}

#[test]
fn top_level_help_is_snapshotted() {
    let output = cli().arg("--help").output().expect("run --help");
    assert!(output.status.success());
    let text = String::from_utf8(output.stdout).expect("help is UTF-8");
    assert_snapshot!(normalize_help_for_snapshot(text));
}

#[test]
fn help_snapshot_normalizes_the_executable_suffix() {
    let rendered = "Usage: zxcp.exe [OPTIONS] <COMMAND>\n\nCommands:\n";
    assert_eq!(
        normalize_help_for_snapshot(rendered.to_owned()),
        "Usage: zxcp [OPTIONS] <COMMAND>\n\nCommands:\n"
    );
    let plain = "Usage: zxcp [OPTIONS] <COMMAND>\n";
    assert_eq!(normalize_help_for_snapshot(plain.to_owned()), plain);
    let elsewhere = "Usage: zxcp.exe [OPTIONS] <COMMAND>\nRun zxcp.exe --help later.\n";
    assert_eq!(
        normalize_help_for_snapshot(elsewhere.to_owned()),
        "Usage: zxcp [OPTIONS] <COMMAND>\nRun zxcp.exe --help later.\n"
    );
}

#[test]
fn completions_write_a_script_to_stdout() {
    let output = cli()
        .args(["completions", "bash"])
        .output()
        .expect("generate completions");

    assert!(output.status.success());
    let script = String::from_utf8(output.stdout).expect("script is UTF-8");
    assert!(script.contains("complete"), "script: {script}");
    assert!(!script.as_bytes().contains(&0x1b));
}

#[test]
fn completions_lists_the_supported_shells() {
    let output = cli()
        .args(["completions", "--help"])
        .output()
        .expect("completions help");

    let text = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success());
    for shell in ["bash", "elvish", "fish", "powershell", "zsh"] {
        assert!(text.contains(shell), "missing {shell}: {text}");
    }
}

#[test]
fn the_parsed_command_describes_every_top_level_argument() {
    let mut command = Cli::command();
    command.build();
    let options: Vec<_> = command.get_arguments().map(clap::Arg::get_id).collect();

    assert_eq!(
        options,
        [
            "json",
            "data_dir",
            "yes",
            "quiet",
            "verbose",
            "no_color",
            "no_progress",
            "config",
            "help",
            "version"
        ]
    );
}

#[test]
fn generated_man_page_matches_the_parsed_command() {
    let embedded = include_str!(concat!(env!("OUT_DIR"), "/zxcp.1"));
    let mut rendered = Vec::new();
    // The build disables the autogenerated help subcommand when it
    // generates the manual pages, so the mirror render does the same.
    clap_mangen::Man::new(Cli::command().disable_help_subcommand(true))
        .render(&mut rendered)
        .expect("render manual page");

    assert_eq!(
        String::from_utf8(rendered).expect("manual page is UTF-8"),
        embedded
    );
}

#[test]
fn build_generates_every_subcommand_page_referenced_by_the_manual() {
    // The pages named in the SUBCOMMANDS section of zxcp.1, plus the pages
    // the repo, ext, and jre pages name for their own subcommands. The
    // autogenerated help subcommand is disabled for manual generation, so
    // no help pages are referenced or expected.
    let expected = [
        "zxcp.1",
        "zxcp-handshake.1",
        "zxcp-repo.1",
        "zxcp-repo-add.1",
        "zxcp-repo-list.1",
        "zxcp-repo-update.1",
        "zxcp-repo-remove.1",
        "zxcp-ext.1",
        "zxcp-ext-list.1",
        "zxcp-ext-search.1",
        "zxcp-ext-install.1",
        "zxcp-ext-info.1",
        "zxcp-ext-update.1",
        "zxcp-ext-remove.1",
        "zxcp-manga.1",
        "zxcp-download.1",
        "zxcp-search.1",
        "zxcp-jre.1",
        "zxcp-jre-install.1",
        "zxcp-jre-list.1",
        "zxcp-jre-remove.1",
        "zxcp-completions.1",
    ];
    let out_dir = std::path::Path::new(env!("OUT_DIR"));
    let missing: Vec<&str> = expected
        .iter()
        .copied()
        .filter(|name| !out_dir.join(name).is_file())
        .collect();

    assert!(
        missing.is_empty(),
        "missing generated man pages in {}: {}",
        out_dir.display(),
        missing.join(", ")
    );
}

#[test]
fn verbosity_maps_to_tracing_levels() {
    assert_eq!(tracing_level(false, 0), LevelFilter::WARN);
    assert_eq!(tracing_level(false, 1), LevelFilter::INFO);
    assert_eq!(tracing_level(false, 2), LevelFilter::DEBUG);
    assert_eq!(tracing_level(false, 3), LevelFilter::TRACE);
    assert_eq!(tracing_level(false, u8::MAX), LevelFilter::TRACE);
    assert_eq!(tracing_level(true, 3), LevelFilter::OFF);
}

const FINGERPRINT: &str = "9add655a78e96c4ec7a53ef89dccb557cb5d767489fac5e785d671a5a75d4da2";
const ALPHA_SOURCES: &str = r#"{"sources":[{"id":"123","name":"Alpha","language":"en"}]}"#;
const ALPHA_PAGE: &str = r#"{
    "mangas": [{
        "url": "https://series.test/a",
        "title": "Alpha Series",
        "thumbnailUrl": "https://series.test/cover.jpg",
        "artist": "Alpha Artist",
        "author": "Alpha Author",
        "status": 1,
        "description": "A series used by the polish test.",
        "genre": "Action"
    }],
    "hasNextPage": false
}"#;

fn seed_installed(dir: &TempDir, package: &str, jar: &str) {
    let path = dir.path().join(jar).to_string_lossy().into_owned();
    std::fs::write(&path, b"fixture artifact bytes").expect("write artifact");
    let store = Store::open(dir.path().join("zxcp.sqlite3")).expect("open store");
    store
        .insert_installed(&InstalledExtension {
            package: package.to_owned(),
            version_code: 106_001,
            version_name: "1.6.1".to_owned(),
            jar_path: path,
            signer_fingerprint: FINGERPRINT.to_owned(),
            extension_lib: "1.6".to_owned(),
            origin_index_url: None,
        })
        .expect("store extension");
}

fn warning_factory() -> SpawnTransport {
    responding_with(
        std::sync::Arc::new(|method, message| match method {
            "source.list" => {
                let path = message["params"]["jarPath"].as_str().unwrap_or_default();
                if path.contains("alpha.jar") {
                    Some(Reply::Result(
                        serde_json::from_str(ALPHA_SOURCES).expect("sources"),
                    ))
                } else {
                    Some(Reply::Error {
                        code: -32000,
                        message: "backend refused the request".to_owned(),
                    })
                }
            }
            "getSearchManga" => Some(Reply::Result(
                serde_json::from_str(ALPHA_PAGE).expect("page"),
            )),
            _ => None,
        }),
        None,
    )
}

#[tokio::test]
async fn quiet_human_mode_still_reports_the_error() {
    use tokio::io::duplex;
    use zxcp_bridge::BoxedTransport;

    let dir = TempDir::new().expect("data directory");
    let crashing: SpawnTransport = Box::new(|| {
        let (client_side, bridge_side) = duplex(1024);
        drop(bridge_side);
        Box::pin(async move { Ok(Box::new(client_side) as BoxedTransport) })
    });
    let cli = Cli {
        json: false,
        yes: false,
        data_dir: Some(dir.path().to_path_buf()),
        quiet: true,
        verbose: 0,
        no_color: false,
        no_progress: false,
        config: None,
        command: CliCommand::Handshake,
    };
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let code = run_with_streams(cli, crashing, &mut stdout, &mut stderr, no_confirmation()).await;

    assert_eq!(code, zxcp_core::EXIT_BRIDGE_UNAVAILABLE);
    let errors = String::from_utf8(stderr).expect("stderr is UTF-8");
    assert!(
        errors.contains("bridge"),
        "quiet mode hid the error; stderr: {errors}"
    );
}

#[tokio::test]
async fn repo_list_and_ext_list_write_to_the_injected_streams() {
    use zxcp_cli::{Command as Cmd, ExtCommand, RepoCommand};

    let dir = TempDir::new().expect("data directory");
    let inline = include_bytes!("../../zxcp-ext/tests/fixtures/index-inline.pb.gz");
    let index = zxcp_ext::index::decode_index(inline).expect("decode index fixture");
    let summaries = zxcp_ext::extension_summaries(&index);
    let records: Vec<zxcp_ext::ExtensionRecord> = summaries.iter().map(Into::into).collect();
    let sources: Vec<zxcp_ext::SourceRecord> = summaries
        .iter()
        .flat_map(|summary| summary.sources.iter().cloned())
        .collect();
    let repository = zxcp_ext::Repository {
        name: "Comic Repository".to_owned(),
        index_url: "https://repo.example.test/index.pb".to_owned(),
        badge: "verified".to_owned(),
        website: "https://repo.example.test".to_owned(),
        signing_key: FINGERPRINT.to_owned(),
    };
    let mut store = Store::open(dir.path().join("zxcp.sqlite3")).expect("open store");
    store
        .add_repository_with_extensions(&repository, &sources, &records)
        .expect("store fixture");
    drop(store);

    fn unused_factory() -> SpawnTransport {
        Box::new(|| Box::pin(async { Err(zxcp_bridge::BridgeError::JarNotEmbedded) }))
    }
    let repo_cli = Cli {
        json: true,
        yes: false,
        data_dir: Some(dir.path().to_path_buf()),
        quiet: false,
        verbose: 0,
        no_color: false,
        no_progress: false,
        config: None,
        command: Cmd::Repo {
            action: RepoCommand::List,
        },
    };
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let code = run_with_streams(
        repo_cli,
        unused_factory(),
        &mut stdout,
        &mut stderr,
        no_confirmation(),
    )
    .await;
    assert_eq!(code, 0, "stderr: {}", String::from_utf8_lossy(&stderr));
    let data: Value = serde_json::from_slice(&stdout).expect("repo list JSON on injected stdout");
    assert_eq!(data["repositories"][0]["name"], "Comic Repository");

    let ext_cli = Cli {
        json: true,
        yes: false,
        data_dir: Some(dir.path().to_path_buf()),
        quiet: false,
        verbose: 0,
        no_color: false,
        no_progress: false,
        config: None,
        command: Cmd::Ext {
            action: ExtCommand::List,
        },
    };
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let code = run_with_streams(
        ext_cli,
        unused_factory(),
        &mut stdout,
        &mut stderr,
        no_confirmation(),
    )
    .await;
    assert_eq!(code, 0, "stderr: {}", String::from_utf8_lossy(&stderr));
    let data: Value = serde_json::from_slice(&stdout).expect("ext list JSON on injected stdout");
    assert_eq!(data["command"], "ext list");
    assert!(data["count"].as_u64().is_some_and(|count| count > 0));
}

#[test]
fn top_level_help_documents_the_bridge_timeouts() {
    let output = cli().arg("--help").output().expect("run --help");
    let text = String::from_utf8(output.stdout).expect("help is UTF-8");

    let probe = zxcp_bridge::JAVA_PROBE_TIMEOUT.as_secs();
    let request = zxcp_bridge::BRIDGE_REQUEST_TIMEOUT.as_secs();
    assert!(
        text.contains(&format!("{request} seconds")),
        "help omits the request bound: {text}"
    );
    assert!(
        text.contains(&format!("{probe} seconds")),
        "help omits the probe bound: {text}"
    );
}

#[tokio::test]
async fn json_stdout_is_one_object_while_warnings_stay_on_stderr() {
    let dir = TempDir::new().expect("data directory");
    seed_installed(&dir, "dev.example.alpha", "alpha.jar");
    seed_installed(&dir, "dev.example.beta", "beta.jar");
    let cli = Cli {
        json: true,
        yes: false,
        data_dir: Some(dir.path().to_path_buf()),
        quiet: false,
        verbose: 0,
        no_color: false,
        no_progress: false,
        config: None,
        command: CliCommand::Search {
            query: "series".to_owned(),
            source: None,
            filters: Vec::new(),
        },
    };

    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let code = run_with_streams(
        cli,
        warning_factory(),
        &mut stdout,
        &mut stderr,
        no_confirmation(),
    )
    .await;

    assert_eq!(code, 0);
    let text = String::from_utf8(stdout).expect("stdout is UTF-8");
    assert_eq!(text.lines().count(), 1, "stdout: {text}");
    let data: Value = serde_json::from_str(text.trim()).expect("one JSON object");
    assert_eq!(data["ok"], true);
    let warnings = String::from_utf8(stderr).expect("stderr is UTF-8");
    assert!(warnings.contains("warning:"), "stderr: {warnings}");
}

#[tokio::test]
async fn no_progress_keeps_human_warnings() {
    let dir = TempDir::new().expect("data directory");
    seed_installed(&dir, "dev.example.alpha", "alpha.jar");
    seed_installed(&dir, "dev.example.beta", "beta.jar");
    let cli = Cli {
        json: true,
        yes: false,
        data_dir: Some(dir.path().to_path_buf()),
        quiet: false,
        verbose: 0,
        no_color: false,
        no_progress: true,
        config: None,
        command: CliCommand::Search {
            query: "series".to_owned(),
            source: None,
            filters: Vec::new(),
        },
    };

    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let code = run_with_streams(
        cli,
        warning_factory(),
        &mut stdout,
        &mut stderr,
        no_confirmation(),
    )
    .await;

    assert_eq!(code, 0);
    let warnings = String::from_utf8(stderr).expect("stderr is UTF-8");
    assert!(warnings.contains("warning:"), "stderr: {warnings}");
    serde_json::from_slice::<Value>(&stdout).expect("stdout is one JSON object");
}
