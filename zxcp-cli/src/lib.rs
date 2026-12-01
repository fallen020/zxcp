// SPDX-License-Identifier: GPL-3.0-or-later

//! CLI wiring for ZXCP.
//!
//! `main.rs` owns the terminal and process exit code. This module holds the command dispatch so
//! integration tests can exercise it with an injected fake bridge or a fake asset fetcher.

#![deny(missing_docs)]

use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
};

use clap::{Parser, Subcommand};
use serde_json::{Value, json};
use zxcp_bridge::{
    AssetFetcher, BridgeError, BridgeSession, CommandProbe, Handshake, HttpFetcher, JavaSources,
    SpawnTransport, install_jre, list_jre, remove_jre, resolve_java, spawn_bridge,
};
use zxcp_core::{EXIT_BRIDGE_UNAVAILABLE, EXIT_TRUST_CONFIRMATION_REQUIRED};
use zxcp_ext::{Store, load_repository, resolve_index_url};

const DATABASE_FILE: &str = "zxcp.sqlite3";

/// Top-level command line arguments.
#[derive(Debug, Parser)]
#[command(name = "zxcp", version, about = "CLI downloader for comics")]
pub struct Cli {
    /// Print one machine-readable result on stdout.
    #[arg(long, global = true)]
    pub json: bool,

    /// Directory that holds configuration, state, and managed runtimes.
    #[arg(long, global = true, value_name = "DIR")]
    pub data_dir: Option<PathBuf>,

    /// The command to run.
    #[command(subcommand)]
    pub command: Command,
}

/// Commands available in this build.
#[derive(Debug, Subcommand)]
pub enum Command {
    /// Initialize the JVM bridge and print the negotiated protocol version.
    Handshake,

    /// Manage configured repositories.
    Repo {
        /// The repository operation to run.
        #[command(subcommand)]
        action: RepoCommand,
    },

    /// Manage a runtime installed by the CLI.
    Jre {
        /// The management action to perform.
        #[command(subcommand)]
        command: JreCommand,
    },
}

/// Repository operations available in this build.
#[derive(Debug, Subcommand)]
pub enum RepoCommand {
    /// Add a repository by index URL or by base URL.
    Add {
        /// Published index URL, or a base URL that publishes `index.pb`.
        url: String,
    },

    /// List configured repositories.
    List,
}

/// Actions available under `jre`.
#[derive(Debug, Clone, Subcommand)]
pub enum JreCommand {
    /// Download and install a Java 21 runtime.
    Install,
    /// Show the installed managed runtime.
    List,
    /// Remove the installed managed runtime.
    Remove,
}

/// Returns the default data directory for this platform.
pub fn default_data_dir() -> PathBuf {
    directories::ProjectDirs::from("", "", "zxcp")
        .map(|directories| directories.data_dir().to_path_buf())
        .unwrap_or_else(|| std::env::temp_dir().join("zxcp"))
}

/// Runs the selected command and returns its process exit code.
///
/// Bridge failures are reported on stderr and mapped to exit code 5.
pub async fn run(cli: Cli) -> i32 {
    let data_dir = cli.data_dir.clone().unwrap_or_else(default_data_dir);
    run_with(cli, jvm_factory(data_dir)).await
}

/// Runs the selected command against a bridge started through `factory`.
///
/// Repository and runtime commands run on a blocking worker because fetching and SQLite access
/// are synchronous. Bridge failures are reported on stderr and mapped to exit code 5.
pub async fn run_with(cli: Cli, factory: SpawnTransport) -> i32 {
    let json = cli.json;
    let data_dir = cli.data_dir.clone().unwrap_or_else(default_data_dir);
    match cli.command {
        Command::Handshake => run_handshake(factory, json).await,
        Command::Repo { action } => {
            let outcome =
                tokio::task::spawn_blocking(move || run_repo(action, json, &data_dir)).await;
            match outcome {
                Ok(code) => code,
                Err(error) => report(&error.to_string(), json, 1, "error"),
            }
        }
        Command::Jre { command } => {
            let command = command.clone();
            match tokio::task::spawn_blocking(move || {
                run_jre_with(&command, &data_dir, &HttpFetcher, json)
            })
            .await
            {
                Ok(code) => code,
                Err(error) => report(&error.to_string(), json, 1, "error"),
            }
        }
    }
}

async fn run_handshake(factory: SpawnTransport, json: bool) -> i32 {
    let mut stdout = std::io::stdout().lock();
    let mut stderr = std::io::stderr().lock();
    run_handshake_with(factory, json, &mut stdout, &mut stderr).await
}

/// Runs the handshake and writes its result to the supplied output streams.
///
/// This is the testable seam behind the `handshake` command. It returns the process exit code.
pub async fn run_handshake_with(
    factory: SpawnTransport,
    json: bool,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> i32 {
    match handshake_with(factory).await {
        Ok(handshake) => {
            let written = if json {
                let object = json!({
                    "ok": true,
                    "command": "handshake",
                    "protocolVersion": handshake.protocol_version,
                    "bridgeVersion": handshake.bridge_version,
                    "extensionLibVersions": handshake.extension_lib_versions,
                });
                writeln!(
                    stderr,
                    "protocol version: {}\nbridge version: {}",
                    handshake.protocol_version, handshake.bridge_version
                )
                .and_then(|()| writeln!(stdout, "{object}"))
            } else {
                writeln!(stdout, "protocol version: {}", handshake.protocol_version)
                    .and_then(|()| writeln!(stdout, "bridge version: {}", handshake.bridge_version))
            };
            match written {
                Ok(()) => 0,
                Err(error) => report_to(stdout, stderr, &error.to_string(), json, 1, "error"),
            }
        }
        Err(error) => report_to(
            stdout,
            stderr,
            &error.to_string(),
            json,
            EXIT_BRIDGE_UNAVAILABLE,
            "bridge_unavailable",
        ),
    }
}

/// Runs a runtime management command against `fetcher`.
///
/// Under `--json` this prints one data object or one error object. Otherwise it prints prose.
/// Failures return exit code 1.
pub fn run_jre_with(
    command: &JreCommand,
    data_dir: &Path,
    fetcher: &dyn AssetFetcher,
    json: bool,
) -> i32 {
    let outcome: Result<(Value, String), String> = match command {
        JreCommand::Install => install_jre(data_dir, fetcher)
            .map(|installed| {
                let human = format!("installed runtime {}", installed.version);
                (
                    json!({
                        "ok": true,
                        "command": "jre install",
                        "version": installed.version,
                    }),
                    human,
                )
            })
            .map_err(|error| error.to_string()),
        JreCommand::List => list_jre(data_dir)
            .map(|record| match record {
                Some(installed) => {
                    let human = format!(
                        "{} ({}, {})",
                        installed.version, installed.os, installed.arch
                    );
                    let data = json!({
                        "ok": true,
                        "command": "jre list",
                        "installed": {
                            "version": installed.version,
                            "directory": installed.directory,
                            "os": installed.os,
                            "arch": installed.arch,
                        },
                    });
                    (data, human)
                }
                None => (
                    json!({
                        "ok": true,
                        "command": "jre list",
                        "installed": Value::Null,
                    }),
                    "no managed runtime installed".to_owned(),
                ),
            })
            .map_err(|error| error.to_string()),
        JreCommand::Remove => remove_jre(data_dir)
            .map(|removed| {
                let human = if removed {
                    "removed managed runtime"
                } else {
                    "no managed runtime installed"
                };
                (
                    json!({
                        "ok": true,
                        "command": "jre remove",
                        "removed": removed,
                    }),
                    human.to_owned(),
                )
            })
            .map_err(|error| error.to_string()),
    };
    match outcome {
        Ok((data, human)) => {
            let message = if json { data.to_string() } else { human };
            emit_output(&message, json)
        }
        Err(message) => report(&message, json, 1, "error"),
    }
}

/// Performs the handshake against a bridge started through `factory`.
///
/// # Errors
///
/// Returns the startup or handshake error from [`BridgeSession::connect`].
pub async fn handshake_with(factory: SpawnTransport) -> Result<Handshake, BridgeError> {
    let mut session = BridgeSession::new(factory);
    let (_client, handshake) = session.connect().await?;
    Ok(handshake)
}

fn run_repo(action: RepoCommand, json: bool, data_dir: &Path) -> i32 {
    if let Err(error) = fs::create_dir_all(data_dir) {
        return report(&error.to_string(), json, 1, "error");
    }
    let database = data_dir.join(DATABASE_FILE);
    match action {
        RepoCommand::Add { url } => match add_repository(&url, &database) {
            Ok(added) => {
                let message = if json {
                    json!({
                        "ok": true,
                        "command": "repo add",
                        "repository": repository_json(&added.repository),
                        "extensionCount": added.extension_count,
                        "sourceCount": added.source_count,
                    })
                    .to_string()
                } else {
                    format!(
                        "added {} ({}) with {} extensions and {} sources",
                        added.repository.name,
                        added.repository.index_url,
                        added.extension_count,
                        added.source_count
                    )
                };
                emit_output(&message, json)
            }
            Err(error) => report_index_error(&error, json),
        },
        RepoCommand::List => {
            match Store::open(&database).and_then(|store| store.list_repositories()) {
                Ok(repositories) => {
                    let message = if json {
                        let rows: Vec<_> = repositories.iter().map(repository_json).collect();
                        json!({
                            "ok": true,
                            "command": "repo list",
                            "repositories": rows,
                        })
                        .to_string()
                    } else {
                        let mut lines = vec!["NAME INDEX URL FINGERPRINT".to_owned()];
                        for repository in &repositories {
                            lines.push(format!(
                                "{} {} {}",
                                repository.name, repository.index_url, repository.signing_key
                            ));
                        }
                        lines.join("\n")
                    };
                    emit_output(&message, json)
                }
                Err(error) => report(&error.to_string(), json, 1, "error"),
            }
        }
    }
}

fn add_repository(url: &str, database: &Path) -> Result<AddedRepository, zxcp_ext::Error> {
    let index_url = resolve_index_url(url)?;
    let mut store = Store::open(database)?;
    let pinned = store
        .find_repository(&index_url)?
        .map(|repo| repo.signing_key);
    let loaded = load_repository(&index_url, pinned.as_deref())?;
    let sources = loaded.sources();
    let source_count = sources.len();
    let extension_count = loaded.extensions.len();
    store.add_repository(&loaded.repository, &sources)?;
    Ok(AddedRepository {
        repository: loaded.repository,
        extension_count,
        source_count,
    })
}

struct AddedRepository {
    repository: zxcp_ext::Repository,
    extension_count: usize,
    source_count: usize,
}

fn repository_json(repository: &zxcp_ext::Repository) -> Value {
    json!({
        "name": repository.name,
        "indexUrl": repository.index_url,
        "fingerprint": repository.signing_key,
    })
}

fn report(message: &str, json: bool, exit_code: i32, error_code: &str) -> i32 {
    let mut stdout = std::io::stdout().lock();
    let mut stderr = std::io::stderr().lock();
    report_to(
        &mut stdout,
        &mut stderr,
        message,
        json,
        exit_code,
        error_code,
    )
}

fn report_to(
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
    message: &str,
    json: bool,
    exit_code: i32,
    error_code: &str,
) -> i32 {
    if json {
        let _ = writeln!(
            stdout,
            "{}",
            json!({
                "ok": false,
                "code": error_code,
                "message": message,
                "details": serde_json::Map::new(),
            })
        );
    } else {
        let _ = writeln!(stderr, "{message}");
    }
    exit_code
}

fn emit_output(message: &str, json: bool) -> i32 {
    let mut stdout = std::io::stdout().lock();
    let mut stderr = std::io::stderr().lock();
    match writeln!(stdout, "{message}") {
        Ok(()) => 0,
        Err(error) => report_to(
            &mut stdout,
            &mut stderr,
            &error.to_string(),
            json,
            1,
            "error",
        ),
    }
}

fn report_index_error(error: &zxcp_ext::Error, json: bool) -> i32 {
    if matches!(
        error,
        zxcp_ext::Error::FingerprintChanged { .. }
            | zxcp_ext::Error::TrustConfirmationRequired { .. }
    ) {
        report(
            &error.to_string(),
            json,
            EXIT_TRUST_CONFIRMATION_REQUIRED,
            "trust_confirmation_required",
        )
    } else {
        report(&error.to_string(), json, 1, "error")
    }
}

fn jvm_factory(data_dir: PathBuf) -> SpawnTransport {
    Box::new(move || {
        let data_dir = data_dir.clone();
        Box::pin(async move {
            let sources = JavaSources::from_env(&data_dir);
            let java = resolve_java(&sources, &CommandProbe)
                .await
                .map_err(|error| BridgeError::Java(error.to_string()))?;
            spawn_bridge(&java).await
        })
    })
}
