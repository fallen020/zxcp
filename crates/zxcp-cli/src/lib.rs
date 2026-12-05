// SPDX-License-Identifier: GPL-3.0-or-later

//! CLI wiring for ZXCP.
//!
//! `main.rs` owns the terminal and process exit code. This module holds the command dispatch so
//! integration tests can exercise it with an injected fake bridge or a fake asset fetcher.
//!
//! The exit codes in [`EXIT_CODE_TABLE`] and the failure strings in [`FAILURE_CODES`] are
//! append-only. A published value is never renamed, reused, or removed, because scripts match on
//! it. New values are added at the end.

#![deny(missing_docs)]

use std::{
    collections::{BTreeMap, HashMap},
    fs,
    io::{IsTerminal, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use std::fmt::Write as _;

use clap::{CommandFactory, Parser, Subcommand};
use clap_complete::aot::{Shell, generate};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::{sync::Semaphore, sync::mpsc, task::JoinSet};
use tracing::level_filters::LevelFilter;
use zxcp_bridge::{
    AssetFetcher, BridgeClient, BridgeError, BridgeSession, Chapter, CommandProbe, Handshake,
    HttpFetcher, JavaSources, Notification, Page, SearchFilter, SeriesUpdate, SourceInfo,
    SpawnTransport, install_jre, list_jre, remove_jre, resolve_java, spawn_bridge,
};
use zxcp_core::{
    EXIT_BRIDGE_UNAVAILABLE, EXIT_ERROR, EXIT_PARTIAL_DOWNLOAD, EXIT_SUCCESS,
    EXIT_TRUST_CONFIRMATION_REQUIRED, library_version_supported,
};
use zxcp_download::{
    ChapterFailure, ChapterRequest, ChapterResult, JobHandle, PAGE_CONCURRENCY, Retry,
    download_chapter,
};
use zxcp_ext::{
    BrowseExtension, ExtensionRecord, ExtensionSummary, LoadedRepository, Store, can_update,
    install, load_repository, resolve_index_url,
    store::{DownloadJob, InstalledExtension},
};

/// Exit codes published for scripting, in numeric order. Append-only.
pub const EXIT_CODE_TABLE: &[(i32, &str)] = &[
    (EXIT_SUCCESS, "success"),
    (EXIT_ERROR, "general error"),
    (EXIT_USAGE, "usage error"),
    (EXIT_PARTIAL_DOWNLOAD, "partial download"),
    (EXIT_TRUST_CONFIRMATION_REQUIRED, "confirmation required"),
    (
        EXIT_BRIDGE_UNAVAILABLE,
        "bridge unavailable or incompatible",
    ),
];

/// JSON failure code strings published for scripting. Append-only.
pub const FAILURE_CODES: &[&str] = &[
    "error",
    "usage",
    "partial_download",
    "trust_confirmation_required",
    "bridge_unavailable",
];

const DATABASE_FILE: &str = "zxcp.sqlite3";
const EXIT_USAGE: i32 = 2;
const DEFAULT_PADDING_WIDTH: usize = 3;
const MAX_IMAGE_BYTES: usize = 32 * 1024 * 1024;
const NOTIFICATION_QUEUE: usize = 64;
const MAX_ACTIVE_SOURCES: usize = 3;
const DEFAULT_RETRY_DELAYS: &str = "2,4,8";

/// Callback that answers a confirmation prompt on a blocking worker.
pub type Confirmation = Box<dyn Fn(&str) -> bool + Send + Sync>;

/// Returns a callback that reads the answer from a terminal, or declines without one.
pub fn terminal_confirmation() -> Confirmation {
    Box::new(|_prompt| {
        if !std::io::stdin().is_terminal() {
            return false;
        }
        let mut line = String::new();
        if std::io::stdin().read_line(&mut line).is_err() {
            return false;
        }
        matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes")
    })
}

/// Returns a callback that never confirms, for runs without a terminal.
pub fn no_confirmation() -> Confirmation {
    Box::new(|_| false)
}

/// Top-level command line arguments.
#[derive(Debug, Parser)]
#[command(name = "zxcp", version, about = "CLI downloader for comics")]
pub struct Cli {
    /// Print results as JSON.
    #[arg(long, global = true)]
    pub json: bool,

    /// Directory that holds configuration, state, and managed runtimes.
    #[arg(long, global = true, value_name = "DIR")]
    pub data_dir: Option<PathBuf>,

    /// Approve all prompts without asking.
    #[arg(long, global = true)]
    pub yes: bool,

    /// Print only essential messages.
    #[arg(short = 'q', long, global = true)]
    pub quiet: bool,

    /// Increase tracing verbosity; repeat up to three times.
    #[arg(short = 'v', long, global = true, action = clap::ArgAction::Count)]
    pub verbose: u8,

    /// Disable colored output.
    #[arg(long, global = true)]
    pub no_color: bool,

    /// Suppress progress notices.
    #[arg(long, global = true)]
    pub no_progress: bool,

    /// Read settings from this JSON file.
    #[arg(long, global = true, value_name = "FILE")]
    pub config: Option<PathBuf>,

    /// The command to run.
    #[command(subcommand)]
    pub command: Command,
}

/// Commands available in this build.
#[derive(Debug, Subcommand)]
pub enum Command {
    /// Check that the source runtime is available.
    Handshake,

    /// Manage configured repositories.
    Repo {
        /// The repository operation to run.
        #[command(subcommand)]
        action: RepoCommand,
    },

    /// Browse the extensions published by stored repositories.
    Ext {
        /// The browse operation to run.
        #[command(subcommand)]
        action: ExtCommand,
    },

    /// Read the details and chapters of one series.
    Manga {
        /// Series URL published by a source.
        url: String,
        /// Source id or name, needed when the URL is ambiguous.
        #[arg(long)]
        source: Option<String>,
    },

    /// Download queued Chapters into CBZ archives.
    Download {
        /// Chapter URL published by a source; omit to resume unfinished jobs.
        url: Option<String>,
        /// Source id or name, needed when the URL is ambiguous.
        #[arg(long)]
        source: Option<String>,
        /// Directory that receives the source and series folders.
        #[arg(short, long, value_name = "DIR")]
        output: Option<PathBuf>,
        /// Minimum digit count of the chapter number's integer part.
        #[arg(long, value_name = "N", default_value_t = DEFAULT_PADDING_WIDTH)]
        padding_width: usize,
        /// Seconds to wait between page attempts, in order.
        #[arg(long, value_name = "S,S,S", default_value = DEFAULT_RETRY_DELAYS)]
        retry_delays: String,
    },

    /// Search installed Sources for Series matching a query.
    Search {
        /// Text to match in Series titles.
        query: String,
        /// Source id or name that limits the search.
        #[arg(long)]
        source: Option<String>,
        /// Filter as `NAME=VALUE`; repeat for several filters.
        #[arg(long = "filter", value_name = "NAME=VALUE")]
        filters: Vec<String>,
    },

    /// Manage a runtime installed by the CLI.
    Jre {
        /// The management action to perform.
        #[command(subcommand)]
        command: JreCommand,
    },

    /// Generate a shell completion script.
    Completions {
        /// Shell to generate a completion script for.
        #[arg(value_enum)]
        shell: Shell,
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

    /// Refetch the index of every configured repository.
    Update,

    /// Remove a configured repository.
    Remove {
        /// Name of the repository to remove.
        name: String,
    },
}

/// Extension browse operations available in this build.
#[derive(Debug, Clone, Subcommand)]
pub enum ExtCommand {
    /// List every extension from the stored indexes.
    List,
    /// Find extensions by name or source name.
    Search {
        /// Text to match, ignoring case.
        query: String,
    },
    /// Download and verify the JAR artifact published for a package.
    Install {
        /// Package identifier from a stored index.
        package: String,
    },
    /// List the Sources provided by an installed Extension.
    Info {
        /// Package identifier of the installed Extension.
        package: String,
    },
    /// Replace an installed Extension with its published version.
    Update {
        /// Package identifier to update; omitted with `--all`.
        package: Option<String>,
        /// Update every installed Extension.
        #[arg(long)]
        all: bool,
    },
    /// Remove an installed Extension and its JAR artifact.
    Remove {
        /// Package identifier of the installed Extension.
        package: String,
    },
}

/// Actions available under `jre`.
#[derive(Debug, Clone, Subcommand)]
pub enum JreCommand {
    /// Download and install a managed Java runtime.
    Install,
    /// Show the installed managed runtime.
    List,
    /// Remove the installed managed runtime.
    Remove,
}

/// Returns the default data directory for this platform.
#[must_use]
pub fn default_data_dir() -> PathBuf {
    directories::ProjectDirs::from("", "", "zxcp").map_or_else(
        || std::env::temp_dir().join("zxcp"),
        |directories| directories.data_dir().to_path_buf(),
    )
}

fn prepare_data_dir(directory: &Path) -> std::io::Result<PathBuf> {
    fs::create_dir_all(directory)?;
    fs::canonicalize(directory)
}

#[derive(Deserialize)]
struct ConfigFile {
    data_dir: Option<PathBuf>,
}

/// Resolves the data directory from the explicit flag, the config file, then the default.
///
/// # Errors
///
/// Returns a usage message when the requested config file cannot be read or parsed.
fn resolve_data_dir(explicit: Option<&Path>, config: Option<&Path>) -> Result<PathBuf, String> {
    if let Some(directory) = explicit {
        return Ok(directory.to_path_buf());
    }
    let Some(path) = config else {
        return Ok(default_data_dir());
    };
    let contents = fs::read_to_string(path)
        .map_err(|error| format!("cannot read config {}: {error}", path.display()))?;
    let parsed: ConfigFile = serde_json::from_str(&contents)
        .map_err(|error| format!("invalid config {}: {error}", path.display()))?;
    Ok(parsed.data_dir.unwrap_or_else(default_data_dir))
}

/// Resolves the data directory on a blocking worker.
async fn resolved_data_dir(cli: &Cli) -> Result<PathBuf, (i32, &'static str, String)> {
    let explicit = cli.data_dir.clone();
    let config = cli.config.clone();
    match tokio::task::spawn_blocking(move || {
        resolve_data_dir(explicit.as_deref(), config.as_deref())
    })
    .await
    {
        Ok(Ok(directory)) => Ok(directory),
        Ok(Err(message)) => Err((EXIT_USAGE, "usage", message)),
        Err(error) => Err((1, "error", error.to_string())),
    }
}

/// Maps the quiet and repeatable verbose flags to a tracing level.
#[must_use]
pub fn tracing_level(quiet: bool, verbose: u8) -> LevelFilter {
    if quiet {
        LevelFilter::OFF
    } else {
        match verbose {
            0 => LevelFilter::WARN,
            1 => LevelFilter::INFO,
            2 => LevelFilter::DEBUG,
            _ => LevelFilter::TRACE,
        }
    }
}

struct MutedWrite<'a> {
    inner: &'a mut dyn Write,
    muted: bool,
}

impl Write for MutedWrite<'_> {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        if self.muted {
            Ok(buffer.len())
        } else {
            self.inner.write(buffer)
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

fn generate_completions(shell: Shell, output: &mut dyn Write) -> i32 {
    let mut command = Cli::command();
    let name = command.get_name().to_owned();
    generate(shell, &mut command, name, output);
    0
}

async fn completions_to_process_stdout(shell: Shell) -> i32 {
    match tokio::task::spawn_blocking(move || {
        let mut stdout = std::io::stdout().lock();
        generate_completions(shell, &mut stdout)
    })
    .await
    {
        Ok(code) => code,
        Err(error) => {
            eprintln!("zxcp: cannot generate completions: {error}");
            1
        }
    }
}

async fn completions_to_stream(shell: Shell, stdout: &mut dyn Write) -> i32 {
    let bytes = match tokio::task::spawn_blocking(move || {
        let mut buffer = Vec::new();
        generate_completions(shell, &mut buffer);
        buffer
    })
    .await
    {
        Ok(bytes) => bytes,
        Err(error) => {
            eprintln!("zxcp: cannot generate completions: {error}");
            return 1;
        }
    };
    match stdout.write_all(&bytes) {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("zxcp: cannot write completions: {error}");
            1
        }
    }
}

/// Runs the selected command and returns its process exit code.
///
/// Bridge failures are reported on stderr and mapped to exit code 5.
pub async fn run(cli: Cli) -> i32 {
    if let Command::Completions { shell } = &cli.command {
        return completions_to_process_stdout(*shell).await;
    }
    let json = cli.json;
    let quiet = cli.quiet;
    let requested_dir = match resolved_data_dir(&cli).await {
        Ok(directory) => directory,
        Err((code, error_code, message)) => {
            return report(&message, json, quiet, code, error_code);
        }
    };
    let data_dir = match tokio::task::spawn_blocking(move || prepare_data_dir(&requested_dir)).await
    {
        Ok(Ok(directory)) => directory,
        Ok(Err(error)) => return report(&error.to_string(), json, quiet, 1, "error"),
        Err(error) => return report(&error.to_string(), json, quiet, 1, "error"),
    };
    let mut cli = cli;
    cli.data_dir = Some(data_dir.clone());
    run_with(cli, jvm_factory(data_dir)).await
}

/// Runs the selected command against a bridge started through `factory`.
///
/// Bridge failures are reported on stderr and mapped to exit code 5.
pub async fn run_with(cli: Cli, factory: SpawnTransport) -> i32 {
    if let Command::Completions { shell } = &cli.command {
        return completions_to_process_stdout(*shell).await;
    }
    if matches!(
        &cli.command,
        Command::Handshake
            | Command::Manga { .. }
            | Command::Download { .. }
            | Command::Search { .. }
            | Command::Repo {
                action: RepoCommand::Update | RepoCommand::Remove { .. },
            }
            | Command::Ext {
                action: ExtCommand::Install { .. }
                    | ExtCommand::Info { .. }
                    | ExtCommand::Update { .. }
                    | ExtCommand::Remove { .. },
            }
    ) {
        let mut stdout = std::io::stdout().lock();
        let mut stderr = std::io::stderr().lock();
        return run_with_streams(
            cli,
            factory,
            &mut stdout,
            &mut stderr,
            terminal_confirmation(),
        )
        .await;
    }
    let mut stdout = std::io::sink();
    let mut stderr = std::io::sink();
    run_with_streams(
        cli,
        factory,
        &mut stdout,
        &mut stderr,
        terminal_confirmation(),
    )
    .await
}

/// Runs the selected command and writes its output to the supplied streams.
///
/// Repository, browse, and runtime commands run on a blocking worker because fetching and SQLite
/// access are synchronous. An install stages its artifact on a blocking worker and verifies it
/// through the bridge before publication.
pub async fn run_with_streams(
    cli: Cli,
    factory: SpawnTransport,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
    confirmation: Confirmation,
) -> i32 {
    let json = cli.json;
    let yes = cli.yes;
    let quiet = cli.quiet;
    let no_progress = cli.no_progress;
    if let Command::Completions { shell } = &cli.command {
        return completions_to_stream(*shell, stdout).await;
    }
    let mut muted_stderr = MutedWrite {
        inner: stderr,
        muted: quiet,
    };
    let stderr = &mut muted_stderr;
    let mut muted_stdout = MutedWrite {
        inner: stdout,
        muted: quiet && !json,
    };
    let stdout = &mut muted_stdout;
    let requested_dir = match resolved_data_dir(&cli).await {
        Ok(directory) => directory,
        Err((code, error_code, message)) => {
            return report_to(stdout, stderr, &message, json, code, error_code);
        }
    };
    let prepare_dir = requested_dir.clone();
    let data_dir = match tokio::task::spawn_blocking(move || prepare_data_dir(&prepare_dir)).await {
        Ok(Ok(directory)) => directory,
        Ok(Err(error)) => return report_to(stdout, stderr, &error.to_string(), json, 1, "error"),
        Err(error) => return report_to(stdout, stderr, &error.to_string(), json, 1, "error"),
    };
    let confirmation = if quiet && !yes {
        no_confirmation()
    } else {
        confirmation
    };
    let confirmation = Arc::new(confirmation);
    match cli.command {
        // Completions returned above, before any data directory work.
        Command::Completions { .. } => 0,
        Command::Handshake => run_handshake_with(factory, json, stdout, stderr).await,
        Command::Repo { action } => match action {
            RepoCommand::Update => {
                run_repo_update(json, yes, &data_dir, stdout, stderr, &confirmation).await
            }
            RepoCommand::Remove { name } => {
                run_repo_remove(&name, json, yes, &data_dir, stdout, stderr, &confirmation).await
            }
            other => {
                let outcome =
                    tokio::task::spawn_blocking(move || run_repo(other, json, quiet, &data_dir))
                        .await;
                match outcome {
                    Ok(code) => code,
                    Err(error) => report_to(stdout, stderr, &error.to_string(), json, 1, "error"),
                }
            }
        },
        Command::Ext { action } => match action {
            ExtCommand::Install { package } => {
                run_install(
                    &package,
                    InstallOptions { json, yes },
                    factory,
                    &data_dir,
                    stdout,
                    stderr,
                    &confirmation,
                )
                .await
            }
            ExtCommand::Info { package } => {
                run_ext_info(&package, json, factory, &data_dir, stdout, stderr).await
            }
            ExtCommand::Update { package, all } => {
                run_ext_update(
                    package.as_deref(),
                    all,
                    json,
                    factory,
                    &data_dir,
                    stdout,
                    stderr,
                )
                .await
            }
            ExtCommand::Remove { package } => {
                run_ext_remove(
                    &package,
                    json,
                    yes,
                    &data_dir,
                    stdout,
                    stderr,
                    &confirmation,
                )
                .await
            }
            other => {
                let outcome =
                    tokio::task::spawn_blocking(move || run_ext(&other, json, quiet, &data_dir))
                        .await;
                match outcome {
                    Ok(code) => code,
                    Err(error) => report_to(stdout, stderr, &error.to_string(), json, 1, "error"),
                }
            }
        },
        Command::Manga { url, source } => {
            run_manga(
                &url,
                source.as_deref(),
                json,
                factory,
                &data_dir,
                stdout,
                stderr,
            )
            .await
        }
        Command::Download {
            url,
            source,
            output,
            padding_width,
            retry_delays,
        } => {
            let current_dir = PathBuf::from(".");
            let output_dir = output.as_deref().unwrap_or(current_dir.as_path());
            run_download(
                DownloadOptions {
                    url: url.as_deref(),
                    selector: source.as_deref(),
                    output: output_dir,
                    padding_width,
                    retry_delays: &retry_delays,
                    data_dir: &data_dir,
                    factory,
                    json,
                    no_progress,
                },
                stdout,
                stderr,
            )
            .await
        }
        Command::Search {
            query,
            source,
            filters,
        } => {
            run_search(
                SearchOptions {
                    query: &query,
                    selector: source.as_deref(),
                    filter_args: &filters,
                },
                json,
                factory,
                &data_dir,
                stdout,
                stderr,
            )
            .await
        }
        Command::Jre { command } => {
            let outcome = tokio::task::spawn_blocking(move || {
                run_jre_with(&command, &data_dir, &HttpFetcher, json, quiet)
            })
            .await;
            match outcome {
                Ok(code) => code,
                Err(error) => report_to(stdout, stderr, &error.to_string(), json, 1, "error"),
            }
        }
    }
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
    quiet: bool,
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
            let (message, display_human) = if json {
                (data.to_string(), Some(human.as_str()))
            } else {
                (human, None)
            };
            emit_output(&message, display_human, json, quiet)
        }
        Err(message) => report(&message, json, quiet, 1, "error"),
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

async fn connect_client(
    factory: SpawnTransport,
    extension_lib: Option<&str>,
    sink: Option<mpsc::Sender<Notification>>,
) -> Result<BridgeClient, BridgeError> {
    let mut session = BridgeSession::new(factory);
    if let Some(sink) = sink {
        session.set_notification_sink(sink);
    }
    let (client, _handshake) = session.connect_with(extension_lib).await?;
    Ok(client)
}

async fn sources_for_installed(
    client: &BridgeClient,
    installed: &InstalledExtension,
) -> Result<Vec<SourceInfo>, BridgeError> {
    client.list_sources(Path::new(&installed.jar_path)).await
}

async fn run_ext_info(
    package: &str,
    json: bool,
    factory: SpawnTransport,
    data_dir: &Path,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> i32 {
    let database = data_dir.join(DATABASE_FILE);
    let store = match Store::open(&database) {
        Ok(store) => store,
        Err(error) => return report_to(stdout, stderr, &error.to_string(), json, 1, "error"),
    };
    let installed = match store.find_installed(package) {
        Ok(Some(row)) => row,
        Ok(None) => {
            return report_to(
                stdout,
                stderr,
                &format!("extension is not installed: {package}"),
                json,
                1,
                "error",
            );
        }
        Err(error) => return report_to(stdout, stderr, &error.to_string(), json, 1, "error"),
    };
    let declared = store
        .find_extension(package)
        .ok()
        .flatten()
        .map(|indexed| indexed.extension.extension_lib);
    let client = match connect_client(factory, declared.as_deref(), None).await {
        Ok(client) => client,
        Err(error) => {
            return report_to(
                stdout,
                stderr,
                &error.to_string(),
                json,
                EXIT_BRIDGE_UNAVAILABLE,
                "bridge_unavailable",
            );
        }
    };
    let sources = match sources_for_installed(&client, &installed).await {
        Ok(sources) => sources,
        Err(error) => {
            return report_to(
                stdout,
                stderr,
                &error.to_string(),
                json,
                EXIT_BRIDGE_UNAVAILABLE,
                "bridge_unavailable",
            );
        }
    };
    emit_sources(package, &sources, json, stdout, stderr)
}

fn emit_sources(
    package: &str,
    sources: &[SourceInfo],
    json: bool,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> i32 {
    let rows: Vec<_> = sources
        .iter()
        .map(|source| {
            json!({
                "id": source.id,
                "name": source.name,
                "language": source.language,
            })
        })
        .collect();
    let data = json!({
        "ok": true,
        "command": "ext info",
        "package": package,
        "sources": rows,
    });
    let lines: Vec<_> = sources
        .iter()
        .map(|source| {
            format!(
                "ID={} NAME={} LANGUAGE={}",
                source.id, source.name, source.language
            )
        })
        .collect();
    let human = if lines.is_empty() {
        "no sources found".to_owned()
    } else {
        lines.join("\n")
    };
    let written = if json {
        let _ = writeln!(stderr, "{human}");
        writeln!(stdout, "{data}")
    } else {
        writeln!(stdout, "{human}")
    };
    match written {
        Ok(()) => 0,
        Err(error) => report_to(stdout, stderr, &error.to_string(), json, 1, "error"),
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "source selection and the manga detail request form one command"
)]
async fn run_manga(
    url: &str,
    selector: Option<&str>,
    json: bool,
    factory: SpawnTransport,
    data_dir: &Path,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> i32 {
    let database = data_dir.join(DATABASE_FILE);
    let store = match Store::open(&database) {
        Ok(store) => store,
        Err(error) => return report_to(stdout, stderr, &error.to_string(), json, 1, "error"),
    };
    let installed = match store.list_installed() {
        Ok(rows) => rows,
        Err(error) => return report_to(stdout, stderr, &error.to_string(), json, 1, "error"),
    };
    let declared: Vec<String> = installed
        .iter()
        .filter_map(|row| {
            store
                .find_extension(&row.package)
                .ok()
                .flatten()
                .map(|indexed| indexed.extension.extension_lib)
        })
        .collect();
    if let Some(version) = declared
        .iter()
        .find(|version| !library_version_supported(version))
    {
        return report_to(
            stdout,
            stderr,
            &format!("extension library version {version} is not supported"),
            json,
            1,
            "error",
        );
    }
    let client = match connect_client(factory, declared.first().map(String::as_str), None).await {
        Ok(client) => client,
        Err(error) => {
            return report_to(
                stdout,
                stderr,
                &error.to_string(),
                json,
                EXIT_BRIDGE_UNAVAILABLE,
                "bridge_unavailable",
            );
        }
    };
    let mut matches: Vec<(String, SourceInfo)> = Vec::new();
    for record in &installed {
        let sources = match sources_for_installed(&client, record).await {
            Ok(sources) => sources,
            Err(error) => {
                let _ = writeln!(
                    stderr,
                    "warning: cannot list sources for {}: {error}",
                    record.package
                );
                let _ = stderr.flush();
                continue;
            }
        };
        for source in sources {
            let matches_selector = match selector {
                Some(value) => source.id == value || source.name.eq_ignore_ascii_case(value),
                None => true,
            };
            if matches_selector {
                matches.push((record.jar_path.clone(), source));
            }
        }
    }
    if matches.len() > 1 {
        let candidates: Vec<_> = matches
            .iter()
            .map(|(_, source)| format!("{} ({})", source.name, source.id))
            .collect();
        return report_to(
            stdout,
            stderr,
            &format!(
                "source is ambiguous; pass --source with one of: {}",
                candidates.join(", ")
            ),
            json,
            1,
            "error",
        );
    }
    let Some((jar_path, source)) = matches.into_iter().next() else {
        let message = match selector {
            Some(value) => format!("no source matches {value}"),
            None => "no source is available; install an extension first".to_owned(),
        };
        return report_to(stdout, stderr, &message, json, 1, "error");
    };
    let update = match client
        .get_manga_update(Path::new(&jar_path), &source.id, url)
        .await
    {
        Ok(update) => update,
        Err(error) => return report_to(stdout, stderr, &error.to_string(), json, 1, "error"),
    };
    emit_manga(&update, source.name.as_str(), json, stdout, stderr)
}

fn emit_manga(
    update: &zxcp_bridge::SeriesUpdate,
    source_name: &str,
    json: bool,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> i32 {
    let series = &update.manga;
    let chapters: Vec<_> = update
        .chapters
        .iter()
        .map(|chapter| {
            json!({
                "url": chapter.url,
                "name": chapter.name,
                "number": chapter.chapter_number,
                "scanlator": chapter.scanlator,
                "dateUpload": chapter.date_upload,
            })
        })
        .collect();
    let data = json!({
        "ok": true,
        "command": "manga",
        "source": source_name,
        "title": series.title,
        "author": series.author,
        "artist": series.artist,
        "status": status_label(series.status),
        "description": series.description,
        "genres": split_genres(&series.genre),
        "coverUrl": series.thumbnail_url,
        "chapters": chapters,
    });
    let mut lines = vec![
        format!("TITLE={}", series.title),
        format!("AUTHOR={}", series.author),
        format!("ARTIST={}", series.artist),
        format!("STATUS={}", status_label(series.status)),
        format!("DESCRIPTION={}", series.description),
        format!("GENRES={}", series.genre),
        format!("COVER={}", series.thumbnail_url),
    ];
    for chapter in &update.chapters {
        lines.push(format!(
            "CHAPTER {} {} date={}",
            chapter.chapter_number, chapter.name, chapter.date_upload
        ));
    }
    let human = lines.join("\n");
    let written = if json {
        let _ = writeln!(stderr, "{human}");
        writeln!(stdout, "{data}")
    } else {
        writeln!(stdout, "{human}")
    };
    match written {
        Ok(()) => 0,
        Err(error) => report_to(stdout, stderr, &error.to_string(), json, 1, "error"),
    }
}

fn status_label(status: i32) -> &'static str {
    match status {
        1 => "ongoing",
        2 => "completed",
        3 => "licensed",
        4 => "publishing finished",
        5 => "cancelled",
        6 => "on hiatus",
        _ => "unknown",
    }
}

fn split_genres(genre: &str) -> Vec<String> {
    genre
        .split(',')
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .collect()
}

/// One series returned by a source search.
#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct SearchResult {
    /// Series title reported by the source.
    title: String,
    /// Series URL that later commands can use.
    url: String,
    /// URL of the series cover image.
    thumbnail_url: String,
    /// Identifier of the source that returned the series.
    source_id: String,
    /// Human-readable name of the source that returned the series.
    source_name: String,
}

/// One source or extension failure kept beside the search results.
#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct SearchError {
    /// Identifier of the failed source, or the extension package when listing failed.
    source_id: String,
    /// Reason reported by the bridge or the source.
    message: String,
}

/// Failure details attached to a search result or error object.
#[derive(Debug, serde::Serialize)]
struct SearchDetails {
    /// Source and extension failures observed during this search.
    errors: Vec<SearchError>,
}

fn parse_filters(arguments: &[String]) -> Result<Vec<SearchFilter>, String> {
    arguments
        .iter()
        .map(|argument| {
            let (name, value) = argument
                .split_once('=')
                .ok_or_else(|| format!("invalid filter {argument}; expected NAME=VALUE"))?;
            if name.is_empty() {
                return Err("filter name must not be empty".to_owned());
            }
            Ok(SearchFilter {
                name: name.to_owned(),
                value: value.to_owned(),
            })
        })
        .collect()
}

/// Arguments supplied to one source search.
struct SearchOptions<'a> {
    /// Text to match in series titles.
    query: &'a str,
    /// Source id or name that limits the search.
    selector: Option<&'a str>,
    /// Filter arguments written as `NAME=VALUE`.
    filter_args: &'a [String],
}

#[expect(
    clippy::too_many_lines,
    reason = "source selection and isolated searches form one command"
)]
async fn run_search(
    options: SearchOptions<'_>,
    json: bool,
    factory: SpawnTransport,
    data_dir: &Path,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> i32 {
    let SearchOptions {
        query,
        selector,
        filter_args,
    } = options;
    let filters = match parse_filters(filter_args) {
        Ok(filters) => filters,
        Err(message) => return report_to(stdout, stderr, &message, json, EXIT_USAGE, "usage"),
    };
    let database = data_dir.join(DATABASE_FILE);
    let prepared = tokio::task::spawn_blocking(move || {
        let store = Store::open(&database)?;
        let installed = store.list_installed()?;
        let declared: Vec<String> = installed
            .iter()
            .filter_map(|row| {
                store
                    .find_extension(&row.package)
                    .ok()
                    .flatten()
                    .map(|indexed| indexed.extension.extension_lib)
            })
            .collect();
        Ok::<_, zxcp_ext::Error>((installed, declared))
    })
    .await;
    let (installed, declared) = match prepared {
        Ok(Ok(rows)) => rows,
        Ok(Err(error)) => return report_to(stdout, stderr, &error.to_string(), json, 1, "error"),
        Err(error) => return report_to(stdout, stderr, &error.to_string(), json, 1, "error"),
    };
    if installed.is_empty() {
        let message = "no source is available; install an extension first";
        return report_to(stdout, stderr, message, json, 1, "error");
    }
    if let Some(version) = declared
        .iter()
        .find(|version| !library_version_supported(version))
    {
        return report_to(
            stdout,
            stderr,
            &format!("extension library version {version} is not supported"),
            json,
            1,
            "error",
        );
    }
    let client = match connect_client(factory, declared.first().map(String::as_str), None).await {
        Ok(client) => client,
        Err(error) => {
            return report_to(
                stdout,
                stderr,
                &error.to_string(),
                json,
                EXIT_BRIDGE_UNAVAILABLE,
                "bridge_unavailable",
            );
        }
    };
    let mut errors: Vec<SearchError> = Vec::new();
    let mut matches: Vec<(String, SourceInfo)> = Vec::new();
    for record in &installed {
        let sources = match sources_for_installed(&client, record).await {
            Ok(sources) => sources,
            Err(error) => {
                let message = format!("cannot list sources for {}: {error}", record.package);
                let _ = writeln!(stderr, "warning: {message}");
                let _ = stderr.flush();
                errors.push(SearchError {
                    source_id: record.package.clone(),
                    message,
                });
                continue;
            }
        };
        for source in sources {
            let matches_selector = match selector {
                Some(value) => source.id == value || source.name.eq_ignore_ascii_case(value),
                None => true,
            };
            if matches_selector {
                matches.push((record.jar_path.clone(), source));
            }
        }
    }
    if matches.is_empty() {
        if !errors.is_empty() {
            let message = format!("cannot search: {}", errors[0].message);
            let details = json!({ "errors": &errors });
            return report_with_details(stdout, stderr, &message, json, 1, "error", &details);
        }
        let message = match selector {
            Some(value) => format!("no source matches {value}"),
            None => "no source is available; install an extension first".to_owned(),
        };
        let (code, error_code) = match selector {
            Some(_) => (EXIT_USAGE, "usage"),
            None => (1, "error"),
        };
        return report_to(stdout, stderr, &message, json, code, error_code);
    }
    if selector.is_some() && matches.len() > 1 {
        let candidates: Vec<_> = matches
            .iter()
            .map(|(_, source)| format!("{} ({})", source.name, source.id))
            .collect();
        let message = format!(
            "source is ambiguous; pass --source with one of: {}",
            candidates.join(", ")
        );
        return report_to(stdout, stderr, &message, json, 1, "error");
    }
    let mut results: Vec<SearchResult> = Vec::new();
    let mut succeeded = 0usize;
    for (jar_path, source) in &matches {
        match client
            .get_search_manga(Path::new(jar_path), &source.id, 1, query, &filters)
            .await
        {
            Ok(page) => {
                succeeded += 1;
                for manga in page.mangas {
                    results.push(SearchResult {
                        title: manga.title,
                        url: manga.url,
                        thumbnail_url: manga.thumbnail_url,
                        source_id: source.id.clone(),
                        source_name: source.name.clone(),
                    });
                }
            }
            Err(error) if matches!(error, BridgeError::Disconnected) || error.is_restartable() => {
                let _ = writeln!(stderr, "warning: bridge failed while searching: {error}");
                let _ = stderr.flush();
                let details = json!({ "errors": &errors });
                return report_with_details(
                    stdout,
                    stderr,
                    &error.to_string(),
                    json,
                    EXIT_BRIDGE_UNAVAILABLE,
                    "bridge_unavailable",
                    &details,
                );
            }
            Err(error) => {
                let _ = writeln!(stderr, "warning: source {} failed: {error}", source.id);
                let _ = stderr.flush();
                errors.push(SearchError {
                    source_id: source.id.clone(),
                    message: error.to_string(),
                });
            }
        }
    }
    if succeeded == 0 {
        let details = json!({ "errors": &errors });
        return report_with_details(
            stdout,
            stderr,
            "no source returned results",
            json,
            1,
            "error",
            &details,
        );
    }
    emit_search(
        query,
        &results,
        &SearchDetails { errors },
        json,
        stdout,
        stderr,
    )
}

fn emit_search(
    query: &str,
    results: &[SearchResult],
    details: &SearchDetails,
    json: bool,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> i32 {
    let data = json!({
        "ok": true,
        "command": "search",
        "query": query,
        "count": results.len(),
        "results": results,
        "details": details,
    });
    let mut lines = Vec::new();
    for result in results {
        lines.push(format!(
            "TITLE={} URL={} COVER={} SOURCE={}",
            result.title, result.url, result.thumbnail_url, result.source_name
        ));
    }
    if lines.is_empty() {
        lines.push("no series found".to_owned());
    }
    for error in &details.errors {
        lines.push(format!(
            "warning: source {} failed: {}",
            error.source_id, error.message
        ));
    }
    let human = lines.join("\n");
    let written = if json {
        let _ = writeln!(stderr, "{human}");
        writeln!(stdout, "{data}")
    } else {
        writeln!(stdout, "{human}")
    };
    match written {
        Ok(()) => 0,
        Err(error) => report_to(stdout, stderr, &error.to_string(), json, 1, "error"),
    }
}

/// Handle that writes job state from a blocking worker.
struct StoredJob {
    store: Arc<Mutex<Store>>,
    id: i64,
}

fn blocking_result<T>(
    result: Result<Result<T, String>, tokio::task::JoinError>,
) -> Result<T, String> {
    match result {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(message)) => Err(message),
        Err(error) => Err(error.to_string()),
    }
}

impl JobHandle for StoredJob {
    fn start(
        &self,
        staging: &Path,
    ) -> impl std::future::Future<Output = Result<(), String>> + Send {
        let store = Arc::clone(&self.store);
        let id = self.id;
        let staging = staging.to_string_lossy().into_owned();
        async move {
            blocking_result(
                tokio::task::spawn_blocking(move || {
                    let store = store.lock().map_err(|error| error.to_string())?;
                    store
                        .mark_job_downloading(id, &staging)
                        .map_err(|error| error.to_string())
                })
                .await,
            )
        }
    }

    fn finish(
        &self,
        staging: &Path,
        total: usize,
        downloaded: usize,
    ) -> impl std::future::Future<Output = Result<(), String>> + Send {
        let store = Arc::clone(&self.store);
        let id = self.id;
        let staging = staging.to_string_lossy().into_owned();
        async move {
            blocking_result(
                tokio::task::spawn_blocking(move || {
                    let store = store.lock().map_err(|error| error.to_string())?;
                    store
                        .finish_job(id, &staging, total as i64, downloaded as i64)
                        .map_err(|error| error.to_string())
                })
                .await,
            )
        }
    }

    fn fail(
        &self,
        staging: Option<&Path>,
        total: usize,
        downloaded: usize,
        error: &str,
    ) -> impl std::future::Future<Output = Result<(), String>> + Send {
        let store = Arc::clone(&self.store);
        let id = self.id;
        let staging = staging.map_or_else(String::new, |path| path.to_string_lossy().into_owned());
        let message = error.to_owned();
        async move {
            blocking_result(
                tokio::task::spawn_blocking(move || {
                    let store = store.lock().map_err(|error| error.to_string())?;
                    store
                        .fail_job(id, &staging, total as i64, downloaded as i64, &message)
                        .map_err(|error| error.to_string())
                })
                .await,
            )
        }
    }
}

fn prepare_download(database: &Path) -> Result<(Vec<InstalledExtension>, Vec<String>), String> {
    let store = Store::open(database).map_err(|error| error.to_string())?;
    let installed = store.list_installed().map_err(|error| error.to_string())?;
    let declared = installed
        .iter()
        .filter_map(|row| {
            store
                .find_extension(&row.package)
                .ok()
                .flatten()
                .map(|indexed| indexed.extension.extension_lib)
        })
        .collect();
    Ok((installed, declared))
}

fn enqueue_job(
    database: &Path,
    chapter_url: &str,
    manga_url: &str,
    candidate: &SourceCandidate,
) -> Result<i64, String> {
    let store = Store::open(database).map_err(|error| error.to_string())?;
    if let Some(job) = store
        .find_unfinished_job_for(chapter_url, &candidate.source.id, &candidate.jar_path)
        .map_err(|error| error.to_string())?
    {
        return Ok(job.id);
    }
    store
        .insert_job_with_source(
            chapter_url,
            manga_url,
            &candidate.source.name,
            Some(&candidate.source.id),
            Some(&candidate.jar_path),
        )
        .map_err(|error| error.to_string())
}

fn write_notification(notice: &Notification, stderr: &mut dyn Write, no_progress: bool) {
    if no_progress {
        return;
    }
    let line = json!({ "method": notice.method, "params": notice.params });
    let _ = writeln!(stderr, "{line}");
    let _ = stderr.flush();
}

fn drain_notifications(
    receiver: &mut mpsc::Receiver<Notification>,
    stderr: &mut dyn Write,
    no_progress: bool,
) {
    while let Ok(notice) = receiver.try_recv() {
        write_notification(&notice, stderr, no_progress);
    }
}

fn page_image_url(page: &Page) -> &str {
    page.image_url.as_deref().unwrap_or(&page.url)
}

fn series_url_candidate(chapter_url: &str) -> String {
    chapter_url
        .rsplit_once('/')
        .filter(|(prefix, _)| !prefix.is_empty())
        .map_or_else(|| chapter_url.to_owned(), |(prefix, _)| prefix.to_owned())
}

/// Parses a comma-separated list of positive whole-second page retry delays.
///
/// # Errors
///
/// Returns a description when the list is empty, malformed, or contains zero.
pub fn parse_retry_delays(input: &str) -> Result<Vec<Duration>, String> {
    let delays: Vec<Duration> = input
        .split(',')
        .map(|part| {
            let seconds: u64 = part
                .trim()
                .parse()
                .map_err(|_| format!("invalid retry delay: {part}"))?;
            if seconds == 0 {
                return Err("retry delays must be positive".to_owned());
            }
            Ok(Duration::from_secs(seconds))
        })
        .collect::<Result<_, String>>()?;
    if delays.is_empty() {
        return Err("at least one retry delay is required".to_owned());
    }
    Ok(delays)
}

#[derive(Clone)]
struct SourceCandidate {
    jar_path: String,
    source: SourceInfo,
}

struct ResolvedChapter {
    update: SeriesUpdate,
    chapter: Chapter,
    pages: Vec<Page>,
    cover_url: Option<String>,
    cover_fallback_url: Option<String>,
}

enum PrepFailure {
    Message(String),
    Bridge(BridgeError),
}

struct ChapterOutcome {
    job_id: i64,
    chapter_url: String,
    source: String,
    series: String,
    chapter_number: f32,
    result: Result<ChapterResult, ChapterFailure>,
}

#[derive(Clone)]
struct DownloadContext {
    client: Arc<BridgeClient>,
    fetcher: Arc<HttpFetcher>,
    database: PathBuf,
    output: PathBuf,
    padding_width: usize,
    source_permits: Arc<Semaphore>,
    page_permits: Arc<Semaphore>,
    retry: Retry,
}

async fn source_catalog(
    client: &BridgeClient,
    installed: &[InstalledExtension],
) -> Result<(Vec<SourceCandidate>, Vec<String>), BridgeError> {
    let mut candidates = Vec::new();
    let mut warnings = Vec::new();
    for record in installed {
        match sources_for_installed(client, record).await {
            Ok(sources) => {
                for source in sources {
                    candidates.push(SourceCandidate {
                        jar_path: record.jar_path.clone(),
                        source,
                    });
                }
            }
            Err(error) => warnings.push(format!(
                "cannot list sources for {}: {error}",
                record.package
            )),
        }
    }
    Ok((candidates, warnings))
}

async fn resolve_chapter(
    client: &BridgeClient,
    jar: &Path,
    source_id: &str,
    chapter_url: &str,
    manga_url: &str,
) -> Result<ResolvedChapter, PrepFailure> {
    let derived = series_url_candidate(chapter_url);
    let mut detail_urls = Vec::new();
    for candidate in [manga_url.to_owned(), derived, chapter_url.to_owned()] {
        if !candidate.trim().is_empty() && !detail_urls.contains(&candidate) {
            detail_urls.push(candidate);
        }
    }
    let mut resolved: Option<(SeriesUpdate, usize)> = None;
    let mut last_error: Option<BridgeError> = None;
    for detail_url in detail_urls {
        match client.get_manga_update(jar, source_id, &detail_url).await {
            Ok(update) => {
                if let Some(position) = update
                    .chapters
                    .iter()
                    .position(|chapter| chapter.url == chapter_url)
                {
                    resolved = Some((update, position));
                    break;
                }
            }
            Err(error) => last_error = Some(error),
        }
    }
    let (update, position) = match resolved {
        Some(resolved) => resolved,
        None => {
            return Err(match last_error {
                Some(error) => PrepFailure::Bridge(error),
                None => PrepFailure::Message(format!(
                    "no chapter with URL {chapter_url} in this series"
                )),
            });
        }
    };
    let chapter = update.chapters[position].clone();
    let pages = client
        .get_page_list(jar, source_id, &chapter.url)
        .await
        .map_err(PrepFailure::Bridge)?;
    if pages.is_empty() {
        return Err(PrepFailure::Message(format!(
            "chapter has no pages: {chapter_url}"
        )));
    }
    let cover_url =
        (!update.manga.thumbnail_url.trim().is_empty()).then(|| update.manga.thumbnail_url.clone());
    let cover_fallback_url = if cover_url.is_some() {
        pages.first().map(|page| page_image_url(page).to_owned())
    } else {
        match update.chapters.first() {
            Some(first) if first.url == chapter.url => {
                pages.first().map(|page| page_image_url(page).to_owned())
            }
            Some(first) => client
                .get_page_list(jar, source_id, &first.url)
                .await
                .map_err(PrepFailure::Bridge)?
                .first()
                .map(|page| page_image_url(page).to_owned()),
            None => None,
        }
    };
    if cover_url.is_none() && cover_fallback_url.is_none() {
        return Err(PrepFailure::Message(format!(
            "no cover is available for {chapter_url}"
        )));
    }
    Ok(ResolvedChapter {
        update,
        chapter,
        pages,
        cover_url,
        cover_fallback_url,
    })
}

fn failure_outcome(
    job: &DownloadJob,
    series: String,
    chapter_number: f32,
    failure: ChapterFailure,
) -> ChapterOutcome {
    ChapterOutcome {
        job_id: job.id,
        chapter_url: job.chapter_url.clone(),
        source: job.source.clone(),
        series,
        chapter_number,
        result: Err(failure),
    }
}

fn is_fatal_bridge(error: &BridgeError) -> bool {
    !matches!(
        error,
        BridgeError::Rejected { .. } | BridgeError::Cancelled { .. }
    )
}

async fn resume_directory(path: Option<&str>) -> Option<PathBuf> {
    let raw = path.filter(|value| !value.trim().is_empty())?;
    let candidate = PathBuf::from(raw);
    let check = candidate.clone();
    match tokio::task::spawn_blocking(move || check.is_dir()).await {
        Ok(true) => Some(candidate),
        _ => None,
    }
}

async fn run_source_group(
    jobs: Vec<DownloadJob>,
    candidate: SourceCandidate,
    context: DownloadContext,
) -> Result<Vec<ChapterOutcome>, BridgeError> {
    let Ok(_slot) = Arc::clone(&context.source_permits).acquire_owned().await else {
        return Ok(Vec::new());
    };
    let store = match tokio::task::spawn_blocking({
        let database = context.database.clone();
        move || Store::open(database)
    })
    .await
    {
        Ok(Ok(store)) => Arc::new(Mutex::new(store)),
        Ok(Err(error)) => {
            let failure = ChapterFailure {
                message: error.to_string(),
                staging: None,
                failed_pages: Vec::new(),
            };
            return Ok(jobs
                .iter()
                .map(|job| failure_outcome(job, String::new(), 0.0, failure.clone()))
                .collect());
        }
        Err(error) => {
            let failure = ChapterFailure {
                message: error.to_string(),
                staging: None,
                failed_pages: Vec::new(),
            };
            return Ok(jobs
                .iter()
                .map(|job| failure_outcome(job, String::new(), 0.0, failure.clone()))
                .collect());
        }
    };
    let mut outcomes = Vec::new();
    for job in jobs {
        let handle = StoredJob {
            store: Arc::clone(&store),
            id: job.id,
        };
        let mut resume = resume_directory(job.staging_path.as_deref()).await;
        if resume.is_none() {
            let chapter_url = job.chapter_url.clone();
            let source_id = job.source_id.clone();
            let jar_path = job.jar_path.clone();
            let prior = tokio::task::spawn_blocking({
                let database = context.database.clone();
                move || {
                    let store = Store::open(database).map_err(|error| error.to_string())?;
                    store
                        .find_latest_job_staging(
                            &chapter_url,
                            source_id.as_deref(),
                            jar_path.as_deref(),
                        )
                        .map_err(|error| error.to_string())
                }
            })
            .await;
            if let Ok(Ok(path)) = prior {
                resume = resume_directory(path.as_deref()).await;
            }
        }
        let resolved = match resolve_chapter(
            &context.client,
            Path::new(&candidate.jar_path),
            &candidate.source.id,
            &job.chapter_url,
            &job.manga_url,
        )
        .await
        {
            Ok(resolved) => resolved,
            Err(PrepFailure::Bridge(error)) if is_fatal_bridge(&error) => return Err(error),
            Err(PrepFailure::Bridge(error)) => {
                let message = error.to_string();
                let _ = handle.fail(resume.as_deref(), 0, 0, &message).await;
                outcomes.push(failure_outcome(
                    &job,
                    job.manga_url.clone(),
                    0.0,
                    ChapterFailure {
                        message,
                        staging: resume,
                        failed_pages: Vec::new(),
                    },
                ));
                continue;
            }
            Err(PrepFailure::Message(message)) => {
                let _ = handle.fail(resume.as_deref(), 0, 0, &message).await;
                outcomes.push(failure_outcome(
                    &job,
                    job.manga_url.clone(),
                    0.0,
                    ChapterFailure {
                        message,
                        staging: resume,
                        failed_pages: Vec::new(),
                    },
                ));
                continue;
            }
        };
        let request = ChapterRequest {
            output: context.output.clone(),
            chapter_url: job.chapter_url.clone(),
            source: job.source.clone(),
            series_title: resolved.update.manga.title.clone(),
            series_author: resolved.update.manga.author.clone(),
            series_artist: resolved.update.manga.artist.clone(),
            series_description: resolved.update.manga.description.clone(),
            series_genre: resolved.update.manga.genre.clone(),
            chapter_number: resolved.chapter.chapter_number,
            chapter_name: resolved.chapter.name.clone(),
            chapter_scanlator: resolved.chapter.scanlator.clone(),
            page_urls: resolved
                .pages
                .iter()
                .map(|page| page_image_url(page).to_owned())
                .collect(),
            cover_url: resolved.cover_url,
            cover_fallback_url: resolved.cover_fallback_url,
            resume_staging: resume,
        };
        let page_fetcher = Arc::clone(&context.fetcher);
        let fetch = move |url: String| {
            let fetcher = Arc::clone(&page_fetcher);
            async move {
                let limit_url = url.clone();
                let bytes = match tokio::task::spawn_blocking(move || {
                    fetcher.fetch(&url).map_err(|error| error.to_string())
                })
                .await
                {
                    Ok(Ok(bytes)) => bytes,
                    Ok(Err(message)) => return Err(message),
                    Err(error) => return Err(error.to_string()),
                };
                if bytes.len() > MAX_IMAGE_BYTES {
                    return Err(format!("image exceeds the size limit: {limit_url}"));
                }
                Ok(bytes)
            }
        };
        let result = download_chapter(
            request,
            context.padding_width,
            fetch,
            &handle,
            context.retry.clone(),
            Arc::clone(&context.page_permits),
        )
        .await;
        outcomes.push(ChapterOutcome {
            job_id: job.id,
            chapter_url: job.chapter_url.clone(),
            source: job.source.clone(),
            series: resolved.update.manga.title.clone(),
            chapter_number: resolved.chapter.chapter_number,
            result,
        });
    }
    Ok(outcomes)
}

fn chapter_json(outcome: &ChapterOutcome, result: &ChapterResult) -> Value {
    json!({
        "source": outcome.source,
        "series": outcome.series,
        "chapter": outcome.chapter_number,
        "chapterUrl": outcome.chapter_url,
        "path": result.path,
        "cover": result.cover,
        "pages": result.pages,
        "job": outcome.job_id,
    })
}

fn emit_download_summary(
    outcomes: Vec<ChapterOutcome>,
    json: bool,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> i32 {
    let succeeded: Vec<_> = outcomes
        .iter()
        .filter(|outcome| outcome.result.is_ok())
        .collect();
    let failed: Vec<_> = outcomes
        .iter()
        .filter(|outcome| outcome.result.is_err())
        .collect();
    let code = if failed.is_empty() {
        0
    } else if succeeded.is_empty() {
        1
    } else {
        EXIT_PARTIAL_DOWNLOAD
    };
    let mut human = Vec::new();
    for outcome in &succeeded {
        if let Ok(result) = &outcome.result {
            if let Some(warning) = &result.warning {
                human.push(format!("warning: {warning}"));
            }
            human.push(format!(
                "CHAPTER={} PATH={} COVER={} PAGES={}",
                outcome.chapter_number,
                result.path.display(),
                result.cover.display(),
                result.pages
            ));
        }
    }
    for outcome in &failed {
        if let Err(failure) = &outcome.result {
            human.push(format!(
                "FAILED={} MESSAGE={}",
                outcome.chapter_url, failure.message
            ));
        }
    }
    if human.is_empty() {
        human.push("no chapters to download".to_owned());
    }
    let data = if json {
        if failed.is_empty() {
            if succeeded.len() == 1 {
                let outcome = succeeded[0];
                if let Ok(result) = &outcome.result {
                    let mut object = chapter_json(outcome, result);
                    object["ok"] = json!(true);
                    object["command"] = json!("download");
                    object
                } else {
                    json!({ "ok": true, "command": "download", "chapters": [] })
                }
            } else {
                let chapters: Vec<_> = succeeded
                    .iter()
                    .filter_map(|outcome| {
                        outcome
                            .result
                            .as_ref()
                            .ok()
                            .map(|result| chapter_json(outcome, result))
                    })
                    .collect();
                json!({ "ok": true, "command": "download", "chapters": chapters })
            }
        } else {
            let failures: Vec<_> = failed
                .iter()
                .filter_map(|outcome| {
                    outcome.result.as_ref().err().map(|failure| {
                        let mut item = chapter_json(
                            outcome,
                            &ChapterResult {
                                path: PathBuf::new(),
                                cover: PathBuf::new(),
                                pages: 0,
                                warning: None,
                            },
                        );
                        item["message"] = json!(failure.message);
                        if let Some(staging) = &failure.staging {
                            item["staging"] = json!(staging);
                        }
                        item["failedPages"] = json!(failure.failed_pages);
                        item
                    })
                })
                .collect();
            let successes: Vec<_> = succeeded
                .iter()
                .filter_map(|outcome| {
                    outcome
                        .result
                        .as_ref()
                        .ok()
                        .map(|result| chapter_json(outcome, result))
                })
                .collect();
            let Some((first, first_failure)) = failed.iter().find_map(|outcome| {
                outcome
                    .result
                    .as_ref()
                    .err()
                    .map(|failure| (outcome, failure))
            }) else {
                return report_to(stdout, stderr, "no failed chapters", json, 1, "error");
            };
            let mut details = json!({
                "job": first.job_id,
                "chapterUrl": first.chapter_url,
                "failed": failures,
                "succeeded": successes,
            });
            if let Some(staging) = &first_failure.staging {
                details["staging"] = json!(staging);
            }
            if !first_failure.failed_pages.is_empty() {
                details["failedPages"] = json!(first_failure.failed_pages);
            }
            let message = if code == EXIT_PARTIAL_DOWNLOAD {
                "some chapters failed".to_owned()
            } else {
                first_failure.message.clone()
            };
            json!({
                "ok": false,
                "code": if code == EXIT_PARTIAL_DOWNLOAD { "partial_download" } else { "error" },
                "message": message,
                "details": details,
            })
        }
    } else {
        Value::Null
    };
    let written = if json {
        let _ = writeln!(stderr, "{}", human.join("\n"));
        writeln!(stdout, "{data}")
    } else {
        writeln!(stdout, "{}", human.join("\n"))
    };
    match written {
        Ok(()) => code,
        Err(error) => report_to(stdout, stderr, &error.to_string(), json, 1, "error"),
    }
}

/// Arguments supplied to the download queue.
struct DownloadOptions<'a> {
    /// Chapter URL requested by the caller, when one was supplied.
    url: Option<&'a str>,
    /// Source id or name that limits resolution.
    selector: Option<&'a str>,
    /// Output directory chosen by the caller.
    output: &'a Path,
    /// Minimum digit count of the integer part of the Chapter number.
    padding_width: usize,
    /// Comma-separated page retry delays in seconds.
    retry_delays: &'a str,
    /// Directory that holds metadata.
    data_dir: &'a Path,
    /// Factory used to start the bridge.
    factory: SpawnTransport,
    /// Whether stdout carries exactly one JSON object.
    json: bool,
    /// Whether to suppress NDJSON progress notices.
    no_progress: bool,
}

async fn run_download(
    options: DownloadOptions<'_>,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> i32 {
    let DownloadOptions {
        url,
        selector,
        output,
        padding_width,
        retry_delays,
        data_dir,
        factory,
        json,
        no_progress,
    } = options;
    if padding_width == 0 {
        return report_to(
            stdout,
            stderr,
            "padding width must be positive",
            json,
            EXIT_USAGE,
            "usage",
        );
    }
    let delays = match parse_retry_delays(retry_delays) {
        Ok(delays) => delays,
        Err(message) => return report_to(stdout, stderr, &message, json, EXIT_USAGE, "usage"),
    };
    let database = data_dir.join(DATABASE_FILE);
    let prepared = tokio::task::spawn_blocking({
        let database = database.clone();
        move || prepare_download(&database)
    })
    .await;
    let (installed, declared) = match prepared {
        Ok(Ok(rows)) => rows,
        Ok(Err(message)) => return report_to(stdout, stderr, &message, json, 1, "error"),
        Err(error) => return report_to(stdout, stderr, &error.to_string(), json, 1, "error"),
    };
    if let Some(version) = declared
        .iter()
        .find(|version| !library_version_supported(version))
    {
        return report_to(
            stdout,
            stderr,
            &format!("extension library version {version} is not supported"),
            json,
            1,
            "error",
        );
    }

    let (sink, mut receiver) = mpsc::channel(NOTIFICATION_QUEUE);
    let client =
        match connect_client(factory, declared.first().map(String::as_str), Some(sink)).await {
            Ok(client) => Arc::new(client),
            Err(error) => {
                drain_notifications(&mut receiver, stderr, no_progress);
                return report_to(
                    stdout,
                    stderr,
                    &error.to_string(),
                    json,
                    EXIT_BRIDGE_UNAVAILABLE,
                    "bridge_unavailable",
                );
            }
        };
    let mut closed = false;
    let catalog_result = {
        let catalog_task = source_catalog(&client, &installed);
        tokio::pin!(catalog_task);
        loop {
            tokio::select! {
                notice = receiver.recv(), if !closed => match notice {
                    Some(notice) => write_notification(&notice, stderr, no_progress),
                    None => closed = true,
                },
                result = &mut catalog_task => break result,
            }
        }
    };
    let (catalog, warnings) = match catalog_result {
        Ok(catalog) => catalog,
        Err(error) => {
            drain_notifications(&mut receiver, stderr, no_progress);
            return report_to(
                stdout,
                stderr,
                &error.to_string(),
                json,
                EXIT_BRIDGE_UNAVAILABLE,
                "bridge_unavailable",
            );
        }
    };
    for warning in warnings {
        let _ = writeln!(stderr, "warning: {warning}");
        let _ = stderr.flush();
    }

    if let Some(url) = url {
        let matches: Vec<_> = catalog
            .iter()
            .filter(|candidate| match selector {
                Some(value) => {
                    candidate.source.id == value
                        || candidate.source.name.eq_ignore_ascii_case(value)
                }
                None => true,
            })
            .cloned()
            .collect();
        if matches.len() > 1 {
            let candidates: Vec<_> = matches
                .iter()
                .map(|candidate| format!("{} ({})", candidate.source.name, candidate.source.id))
                .collect();
            drain_notifications(&mut receiver, stderr, no_progress);
            return report_to(
                stdout,
                stderr,
                &format!(
                    "source is ambiguous; pass --source with one of: {}",
                    candidates.join(", ")
                ),
                json,
                1,
                "error",
            );
        }
        let Some(candidate) = matches.into_iter().next() else {
            let message = match selector {
                Some(value) => format!("no source matches {value}"),
                None => "no source is available; install an extension first".to_owned(),
            };
            let (code, error_code) = match selector {
                Some(_) => (EXIT_USAGE, "usage"),
                None => (1, "error"),
            };
            drain_notifications(&mut receiver, stderr, no_progress);
            return report_to(stdout, stderr, &message, json, code, error_code);
        };
        let manga_url = series_url_candidate(url);
        let enqueued = tokio::task::spawn_blocking({
            let database = database.clone();
            let chapter_url = url.to_owned();
            let candidate = candidate.clone();
            move || enqueue_job(&database, &chapter_url, &manga_url, &candidate)
        })
        .await;
        match enqueued {
            Ok(Ok(_)) => {}
            Ok(Err(message)) => {
                drain_notifications(&mut receiver, stderr, no_progress);
                return report_to(stdout, stderr, &message, json, 1, "error");
            }
            Err(error) => {
                drain_notifications(&mut receiver, stderr, no_progress);
                return report_to(stdout, stderr, &error.to_string(), json, 1, "error");
            }
        }
    }

    let queued = tokio::task::spawn_blocking({
        let database = database.clone();
        move || {
            let store = Store::open(database).map_err(|error| error.to_string())?;
            store
                .find_unfinished_jobs()
                .map_err(|error| error.to_string())
        }
    })
    .await;
    let jobs = match queued {
        Ok(Ok(jobs)) => jobs,
        Ok(Err(message)) => return report_to(stdout, stderr, &message, json, 1, "error"),
        Err(error) => return report_to(stdout, stderr, &error.to_string(), json, 1, "error"),
    };
    let mut groups: HashMap<(String, String), (SourceCandidate, Vec<DownloadJob>)> = HashMap::new();
    let mut outcomes = Vec::new();
    for job in jobs {
        let candidate = match (&job.source_id, &job.jar_path) {
            (Some(id), Some(jar)) => catalog
                .iter()
                .find(|candidate| candidate.source.id == *id && candidate.jar_path == *jar),
            _ => {
                let matches: Vec<_> = catalog
                    .iter()
                    .filter(|candidate| candidate.source.name == job.source)
                    .collect();
                (matches.len() == 1).then_some(matches[0])
            }
        };
        match candidate {
            Some(candidate) => {
                let key = (
                    job.source_id
                        .clone()
                        .unwrap_or_else(|| candidate.source.id.clone()),
                    job.jar_path
                        .clone()
                        .unwrap_or_else(|| candidate.jar_path.clone()),
                );
                let group = groups
                    .entry(key)
                    .or_insert_with(|| (candidate.clone(), Vec::new()));
                group.1.push(job);
            }
            None => {
                let message = format!("no source is available for {}", job.source);
                let failure = ChapterFailure {
                    message: message.clone(),
                    staging: job.staging_path.as_ref().map(PathBuf::from),
                    failed_pages: Vec::new(),
                };
                let record = tokio::task::spawn_blocking({
                    let database = database.clone();
                    let id = job.id;
                    let staging = job.staging_path.clone().unwrap_or_default();
                    move || {
                        let store = Store::open(database).map_err(|error| error.to_string())?;
                        store
                            .fail_job(id, &staging, 0, 0, &message)
                            .map_err(|error| error.to_string())
                    }
                })
                .await;
                if let Ok(Err(message)) = record {
                    let _ = writeln!(stderr, "warning: {message}");
                }
                outcomes.push(failure_outcome(&job, job.manga_url.clone(), 0.0, failure));
            }
        }
    }

    let context = DownloadContext {
        client,
        fetcher: Arc::new(HttpFetcher),
        database,
        output: output.to_path_buf(),
        padding_width,
        source_permits: Arc::new(Semaphore::new(MAX_ACTIVE_SOURCES)),
        page_permits: Arc::new(Semaphore::new(PAGE_CONCURRENCY)),
        retry: Retry::new(delays),
    };
    let mut tasks = JoinSet::new();
    for (_name, (candidate, jobs)) in groups {
        tasks.spawn(run_source_group(jobs, candidate, context.clone()));
    }
    let mut fatal: Option<BridgeError> = None;
    while !tasks.is_empty() {
        tokio::select! {
            notice = receiver.recv(), if !closed => match notice {
                Some(notice) => write_notification(&notice, stderr, no_progress),
                None => closed = true,
            },
            result = tasks.join_next(), if !tasks.is_empty() => match result {
                Some(Ok(Ok(mut rows))) => outcomes.append(&mut rows),
                Some(Ok(Err(error))) => fatal = Some(error),
                Some(Err(error)) => fatal = Some(BridgeError::Protocol(error.to_string())),
                None => {}
            },
        }
    }
    drain_notifications(&mut receiver, stderr, no_progress);
    if let Some(error) = fatal {
        return report_to(
            stdout,
            stderr,
            &error.to_string(),
            json,
            EXIT_BRIDGE_UNAVAILABLE,
            "bridge_unavailable",
        );
    }
    emit_download_summary(outcomes, json, stdout, stderr)
}
fn run_repo(action: RepoCommand, json: bool, quiet: bool, data_dir: &Path) -> i32 {
    if let Err(error) = fs::create_dir_all(data_dir) {
        return report(&error.to_string(), json, quiet, 1, "error");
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
                emit_output(&message, None, json, quiet)
            }
            Err(error) => report_index_error(&error, json, quiet),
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
                    emit_output(&message, None, json, quiet)
                }
                Err(error) => report(&error.to_string(), json, quiet, 1, "error"),
            }
        }
        _ => report(
            "repository operation is not available here",
            json,
            quiet,
            1,
            "error",
        ),
    }
}

struct RepositoryDiff {
    name: String,
    index_url: String,
    added: Vec<String>,
    removed: Vec<String>,
    changed: Vec<String>,
    signing_key_accepted: bool,
}

fn index_diff(
    repository: &zxcp_ext::Repository,
    old: &[ExtensionRecord],
    new: &[ExtensionSummary],
    signing_key_accepted: bool,
) -> RepositoryDiff {
    let before: BTreeMap<String, ExtensionRecord> = old
        .iter()
        .cloned()
        .map(|row| (row.package.clone(), row))
        .collect();
    let after: BTreeMap<String, ExtensionRecord> = new
        .iter()
        .map(ExtensionRecord::from)
        .map(|row| (row.package.clone(), row))
        .collect();
    RepositoryDiff {
        name: repository.name.clone(),
        index_url: repository.index_url.clone(),
        added: after
            .keys()
            .filter(|package| !before.contains_key(*package))
            .cloned()
            .collect(),
        removed: before
            .keys()
            .filter(|package| !after.contains_key(*package))
            .cloned()
            .collect(),
        changed: after
            .iter()
            .filter(|(package, row)| before.get(*package).is_some_and(|old| old != *row))
            .map(|(package, _)| package.clone())
            .collect(),
        signing_key_accepted,
    }
}

enum RefreshResult {
    Updated(RepositoryDiff),
    KeyChanged {
        loaded: LoadedRepository,
        diff: RepositoryDiff,
    },
}

fn refresh_repository(
    database: &Path,
    repository: &zxcp_ext::Repository,
) -> Result<RefreshResult, zxcp_ext::Error> {
    let mut store = Store::open(database)?;
    let old = store.list_indexed_by_repository(&repository.index_url)?;
    let loaded = load_repository(&repository.index_url, None)?;
    let diff = index_diff(repository, &old, &loaded.extensions, false);
    if loaded.repository.signing_key != repository.signing_key {
        return Ok(RefreshResult::KeyChanged { loaded, diff });
    }
    let sources = loaded.sources();
    let records: Vec<ExtensionRecord> = loaded.extensions.iter().map(Into::into).collect();
    store.add_repository_with_extensions(&loaded.repository, &sources, &records)?;
    Ok(RefreshResult::Updated(diff))
}

fn accept_repository(
    database: &Path,
    loaded: &LoadedRepository,
    mut diff: RepositoryDiff,
) -> Result<RepositoryDiff, zxcp_ext::Error> {
    let mut store = Store::open(database)?;
    let sources = loaded.sources();
    let records: Vec<ExtensionRecord> = loaded.extensions.iter().map(Into::into).collect();
    diff.signing_key_accepted = true;
    store.confirm_key_and_store(
        &loaded.repository,
        &sources,
        &records,
        &loaded.repository.signing_key,
    )?;
    Ok(diff)
}

fn repository_diff_json(diff: &RepositoryDiff) -> Value {
    json!({
        "name": diff.name,
        "indexUrl": diff.index_url,
        "added": diff.added,
        "removed": diff.removed,
        "changed": diff.changed,
        "signingKeyAccepted": diff.signing_key_accepted,
    })
}

fn repository_diff_human(diff: &RepositoryDiff) -> String {
    format!(
        "{}: added {} removed {} changed {}",
        diff.name,
        diff.added.len(),
        diff.removed.len(),
        diff.changed.len()
    )
}

async fn run_repo_update(
    json: bool,
    yes: bool,
    data_dir: &Path,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
    confirmation: &Arc<Confirmation>,
) -> i32 {
    if let Err(error) = tokio::fs::create_dir_all(data_dir).await {
        return report_to(stdout, stderr, &error.to_string(), json, 1, "error");
    }
    let database = data_dir.join(DATABASE_FILE);
    let fetch_database = database.clone();
    let repositories = match tokio::task::spawn_blocking(move || {
        let store = Store::open(&fetch_database)?;
        store.list_repositories()
    })
    .await
    {
        Ok(Ok(repositories)) => repositories,
        Ok(Err(error)) => return report_to(stdout, stderr, &error.to_string(), json, 1, "error"),
        Err(error) => return report_to(stdout, stderr, &error.to_string(), json, 1, "error"),
    };

    let mut results = Vec::new();
    let mut human = Vec::new();
    let mut failure: Option<(String, &'static str, Value, i32)> = None;

    for repository in repositories {
        let refresh_database = database.clone();
        let refreshed_repository = repository.clone();
        let refreshed = tokio::task::spawn_blocking(move || {
            refresh_repository(&refresh_database, &refreshed_repository)
        })
        .await;
        match refreshed {
            Ok(Ok(RefreshResult::Updated(diff))) => {
                human.push(repository_diff_human(&diff));
                results.push(repository_diff_json(&diff));
            }
            Ok(Ok(RefreshResult::KeyChanged { loaded, diff })) => {
                let error = zxcp_ext::Error::FingerprintChanged {
                    pinned: repository.signing_key.clone(),
                    actual: loaded.repository.signing_key.clone(),
                };
                let details = trust_details(&error);
                let accepted = identity_confirmed(&error, yes, stderr, confirmation).await;
                if accepted {
                    let accept_database = database.clone();
                    match tokio::task::spawn_blocking(move || {
                        accept_repository(&accept_database, &loaded, diff)
                    })
                    .await
                    {
                        Ok(Ok(diff)) => {
                            human.push(repository_diff_human(&diff));
                            results.push(repository_diff_json(&diff));
                        }
                        Ok(Err(error)) => {
                            human.push(format!("{}: {error}", repository.name));
                            if failure.is_none() {
                                failure = Some((error.to_string(), "error", json!({}), 1));
                            }
                        }
                        Err(error) => {
                            human.push(format!("{}: {error}", repository.name));
                            if failure.is_none() {
                                failure = Some((error.to_string(), "error", json!({}), 1));
                            }
                        }
                    }
                } else {
                    let mut details = details;
                    if let Value::Object(map) = &mut details {
                        map.insert("repositories".to_owned(), json!(results));
                    }
                    failure = Some((
                        error.to_string(),
                        "trust_confirmation_required",
                        details,
                        EXIT_TRUST_CONFIRMATION_REQUIRED,
                    ));
                    human.push(format!("{}: confirmation required", repository.name));
                    break;
                }
            }
            Ok(Err(error)) => {
                human.push(format!("{}: {error}", repository.name));
                if failure.is_none() {
                    failure = Some((error.to_string(), "error", json!({}), 1));
                }
            }
            Err(error) => {
                human.push(format!("{}: {error}", repository.name));
                if failure.is_none() {
                    failure = Some((error.to_string(), "error", json!({}), 1));
                }
            }
        }
    }

    if let Some((message, code, mut details, exit_code)) = failure {
        if let Value::Object(map) = &mut details {
            map.entry("repositories".to_owned())
                .or_insert_with(|| json!(results));
        }
        for line in &human {
            let _ = writeln!(stderr, "{line}");
        }
        return report_with_details(stdout, stderr, &message, json, exit_code, code, &details);
    }

    let data = json!({
        "ok": true,
        "command": "repo update",
        "repositories": results,
    });
    let written = if json {
        for line in &human {
            let _ = writeln!(stderr, "{line}");
        }
        writeln!(stdout, "{data}")
    } else {
        for line in &human {
            let _ = writeln!(stdout, "{line}");
        }
        Ok(())
    };
    match written {
        Ok(()) => 0,
        Err(error) => report_to(stdout, stderr, &error.to_string(), json, 1, "error"),
    }
}

async fn run_repo_remove(
    name: &str,
    json: bool,
    yes: bool,
    data_dir: &Path,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
    confirmation: &Arc<Confirmation>,
) -> i32 {
    if let Err(error) = tokio::fs::create_dir_all(data_dir).await {
        return report_to(stdout, stderr, &error.to_string(), json, 1, "error");
    }
    let database = data_dir.join(DATABASE_FILE);
    let inspect_database = database.clone();
    let inspected_name = name.to_owned();
    let inspection = match tokio::task::spawn_blocking(move || {
        let store = Store::open(&inspect_database)?;
        let matches = store.repositories_by_name(&inspected_name)?;
        let count = store.installed_count_for_repository(&inspected_name)?;
        Ok::<_, zxcp_ext::Error>((matches, count))
    })
    .await
    {
        Ok(Ok(result)) => result,
        Ok(Err(error)) => return report_to(stdout, stderr, &error.to_string(), json, 1, "error"),
        Err(error) => return report_to(stdout, stderr, &error.to_string(), json, 1, "error"),
    };
    let (matches, installed_count) = inspection;
    if matches.is_empty() {
        let error = zxcp_ext::Error::RepositoryNotFound {
            url: name.to_owned(),
        };
        return report_to(stdout, stderr, &error.to_string(), json, 1, "error");
    }
    if matches.len() > 1 {
        let error = zxcp_ext::Error::AmbiguousRepositoryName {
            name: name.to_owned(),
        };
        return report_to(stdout, stderr, &error.to_string(), json, 1, "error");
    }
    if installed_count > 0 && !yes {
        let prompt = format!(
            "repository {name} has {installed_count} installed extension(s); remove it? [y/N]"
        );
        let accepted = confirm_prompt(&prompt, yes, stderr, confirmation).await;
        if !accepted {
            return report_with_details(
                stdout,
                stderr,
                "removal needs confirmation because installed extensions came from this repository",
                json,
                1,
                "error",
                &json!({ "installedExtensions": installed_count }),
            );
        }
    }
    let remove_database = database.clone();
    let removed_name = name.to_owned();
    match tokio::task::spawn_blocking(move || {
        let store = Store::open(&remove_database)?;
        store.remove_repository(&removed_name)
    })
    .await
    {
        Ok(Ok(())) => {}
        Ok(Err(error)) => return report_to(stdout, stderr, &error.to_string(), json, 1, "error"),
        Err(error) => return report_to(stdout, stderr, &error.to_string(), json, 1, "error"),
    }
    let data = json!({
        "ok": true,
        "command": "repo remove",
        "name": name,
        "removedInstalledExtensions": installed_count,
    });
    let human = format!(
        "removed repository {name} with {installed_count} installed extension(s) unchanged"
    );
    let written = if json {
        let _ = writeln!(stderr, "{human}");
        writeln!(stdout, "{data}")
    } else {
        writeln!(stdout, "{human}")
    };
    match written {
        Ok(()) => 0,
        Err(error) => report_to(stdout, stderr, &error.to_string(), json, 1, "error"),
    }
}

fn run_ext(action: &ExtCommand, json: bool, quiet: bool, data_dir: &Path) -> i32 {
    if let Err(error) = fs::create_dir_all(data_dir) {
        return report(&error.to_string(), json, quiet, 1, "error");
    }
    let database = data_dir.join(DATABASE_FILE);
    let outcome = Store::open(&database).and_then(|store| match action {
        ExtCommand::List => store.list_browse_extensions(None),
        ExtCommand::Search { query } => store.list_browse_extensions(Some(query)),
        _ => Err(zxcp_ext::Error::InvalidIndex {
            detail: "operation is not available here".to_owned(),
        }),
    });
    match outcome {
        Ok(rows) => {
            let (command, query) = match action {
                ExtCommand::List => ("ext list", None),
                ExtCommand::Search { query } => ("ext search", Some(query.as_str())),
                ExtCommand::Install { .. } => ("ext install", None),
                ExtCommand::Info { .. } => ("ext info", None),
                ExtCommand::Update { .. } => ("ext update", None),
                ExtCommand::Remove { .. } => ("ext remove", None),
            };
            let data = browse_json(command, query, &rows);
            let human = browse_human(&rows);
            emit_browse(&data, &human, json, quiet)
        }
        Err(error) => report(&error.to_string(), json, quiet, 1, "error"),
    }
}

struct InstallOptions {
    json: bool,
    yes: bool,
}

async fn run_install(
    package: &str,
    options: InstallOptions,
    factory: SpawnTransport,
    data_dir: &Path,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
    confirmation: &Arc<Confirmation>,
) -> i32 {
    let json = options.json;
    let yes = options.yes;
    if let Err(error) = tokio::fs::create_dir_all(data_dir).await {
        return report_to(stdout, stderr, &error.to_string(), json, 1, "error");
    }
    let database = data_dir.join(DATABASE_FILE);
    let prepare_dir = data_dir.to_path_buf();
    let prepare_database = database.clone();
    let prepare_package = package.to_owned();
    let prepared = tokio::task::spawn_blocking(move || {
        install::prepare(&prepare_dir, &prepare_database, &prepare_package)
    })
    .await;
    let pending = match prepared {
        Ok(Ok(install::Preparation::Install(pending))) => pending,
        Ok(Ok(install::Preparation::AlreadyInstalled(row))) => {
            return emit_install(&install::outcome(&row, true), json, stdout, stderr);
        }
        Ok(Err(error)) => return report_install_error(&error, json, stdout, stderr),
        Err(error) => return report_to(stdout, stderr, &error.to_string(), json, 1, "error"),
    };

    let verification = verify_artifact_with(factory, &pending.staging_path).await;
    let digests = match verification {
        Ok(digests) => digests,
        Err(error) => {
            discard_pending(pending).await;
            return match error {
                BridgeError::Rejected { message, .. } => {
                    report_to(stdout, stderr, &message, json, 1, "error")
                }
                other => report_to(
                    stdout,
                    stderr,
                    &other.to_string(),
                    json,
                    EXIT_BRIDGE_UNAVAILABLE,
                    "bridge_unavailable",
                ),
            };
        }
    };

    let fingerprint = match install::select_signer(&pending.repository.signing_key, &digests) {
        Ok(fingerprint) => fingerprint,
        Err(error) if is_trust_error(&error) => {
            let proposed = match &error {
                zxcp_ext::Error::FingerprintChanged { actual, .. } => actual.clone(),
                _ => digests.first().cloned().unwrap_or_default(),
            };
            if identity_confirmed(&error, yes, stderr, confirmation).await {
                proposed
            } else {
                discard_pending(pending).await;
                return report_install_error(&error, json, stdout, stderr);
            }
        }
        Err(error) => {
            discard_pending(pending).await;
            return report_install_error(&error, json, stdout, stderr);
        }
    };

    let cleanup = pending.clone();
    let outcome =
        tokio::task::spawn_blocking(move || install::finish(&database, pending, &fingerprint))
            .await;
    match outcome {
        Ok(Ok(installed)) => emit_install(&installed, json, stdout, stderr),
        Ok(Err(error)) => report_install_error(&error, json, stdout, stderr),
        Err(error) => {
            discard_pending(cleanup).await;
            report_to(stdout, stderr, &error.to_string(), json, 1, "error")
        }
    }
}

struct UpdateTarget {
    installed: InstalledExtension,
    indexed: Option<ExtensionRecord>,
}

struct UpdateOutcome {
    package: String,
    ok: bool,
    version_code: Option<i64>,
    version_name: Option<String>,
    signer_fingerprint: Option<String>,
    message: Option<String>,
}

impl UpdateOutcome {
    fn success(installed: &install::InstallOutcome) -> Self {
        Self {
            package: installed.package.clone(),
            ok: true,
            version_code: Some(installed.version_code),
            version_name: Some(installed.version_name.clone()),
            signer_fingerprint: Some(installed.signer_fingerprint.clone()),
            message: None,
        }
    }

    fn failure(package: &str, message: String) -> Self {
        Self {
            package: package.to_owned(),
            ok: false,
            version_code: None,
            version_name: None,
            signer_fingerprint: None,
            message: Some(message),
        }
    }

    fn json(&self) -> Value {
        json!({
            "package": self.package,
            "ok": self.ok,
            "versionCode": self.version_code,
            "versionName": self.version_name,
            "signerFingerprint": self.signer_fingerprint,
            "message": self.message,
        })
    }

    fn human(&self) -> String {
        match &self.message {
            Some(message) => format!("{}: {message}", self.package),
            None => format!(
                "{}: updated to version {} with signer fingerprint {}",
                self.package,
                self.version_name.as_deref().unwrap_or_default(),
                self.signer_fingerprint.as_deref().unwrap_or_default()
            ),
        }
    }
}

fn update_targets(
    database: &Path,
    package: Option<&str>,
    all: bool,
) -> Result<Vec<UpdateTarget>, zxcp_ext::Error> {
    let store = Store::open(database)?;
    let installed = if all {
        store.list_installed()?
    } else {
        let requested = package.unwrap_or_default();
        match store.find_installed(requested)? {
            Some(row) => vec![row],
            None => {
                return Err(zxcp_ext::Error::NotFound {
                    package: requested.to_owned(),
                });
            }
        }
    };
    installed
        .into_iter()
        .map(|row| {
            let indexed = store
                .find_extension(&row.package)?
                .map(|entry| entry.extension);
            Ok(UpdateTarget {
                installed: row,
                indexed,
            })
        })
        .collect()
}

struct PreparedUpdate {
    installed: InstalledExtension,
    database: PathBuf,
    pending: install::PendingInstall,
}

async fn prepare_update(
    target: UpdateTarget,
    database: PathBuf,
    data_dir: PathBuf,
) -> Result<PreparedUpdate, UpdateOutcome> {
    let package = target.installed.package.clone();
    let Some(indexed) = target.indexed else {
        return Err(UpdateOutcome::failure(
            &package,
            format!("no index entry for package {package}"),
        ));
    };
    match can_update(&target.installed, &indexed) {
        Ok(true) => {}
        Ok(false) => {
            return Err(UpdateOutcome::failure(
                &package,
                format!(
                    "no newer version is available for {package}: installed version code {}, published {}",
                    target.installed.version_code, indexed.version_code
                ),
            ));
        }
        Err(error) => return Err(UpdateOutcome::failure(&package, error.to_string())),
    }

    let prepare_database = database.clone();
    let prepare_dir = data_dir.clone();
    let prepare_package = package.clone();
    let prepared = tokio::task::spawn_blocking(move || {
        install::prepare(&prepare_dir, &prepare_database, &prepare_package)
    })
    .await;
    let pending = match prepared {
        Ok(Ok(install::Preparation::Install(pending))) => pending,
        Ok(Ok(install::Preparation::AlreadyInstalled(_))) => {
            return Err(UpdateOutcome::failure(
                &package,
                format!("no newer version is available for {package}"),
            ));
        }
        Ok(Err(error)) => return Err(UpdateOutcome::failure(&package, error.to_string())),
        Err(error) => return Err(UpdateOutcome::failure(&package, error.to_string())),
    };
    Ok(PreparedUpdate {
        installed: target.installed,
        database,
        pending,
    })
}

async fn finish_update(prepared: PreparedUpdate, client: &BridgeClient) -> UpdateOutcome {
    let package = prepared.installed.package.clone();
    let pending = prepared.pending;
    let digests = match client.verify_jar(&pending.staging_path).await {
        Ok(digests) => digests,
        Err(error) => {
            discard_pending(pending).await;
            return UpdateOutcome::failure(&package, error.to_string());
        }
    };
    let fingerprint = match install::select_signer(&prepared.installed.signer_fingerprint, &digests)
    {
        Ok(fingerprint) => fingerprint,
        Err(zxcp_ext::Error::FingerprintChanged { pinned, actual }) => {
            discard_pending(pending).await;
            return UpdateOutcome::failure(
                &package,
                format!("update refused for {package}: signer changed from {pinned} to {actual}"),
            );
        }
        Err(error) => {
            discard_pending(pending).await;
            return UpdateOutcome::failure(
                &package,
                format!("update refused for {package}: {error}"),
            );
        }
    };

    let database = prepared.database;
    let cleanup = pending.clone();
    match tokio::task::spawn_blocking(move || install::finish(&database, pending, &fingerprint))
        .await
    {
        Ok(Ok(installed)) => UpdateOutcome::success(&installed),
        Ok(Err(error)) => UpdateOutcome::failure(&package, error.to_string()),
        Err(error) => {
            discard_pending(cleanup).await;
            UpdateOutcome::failure(&package, error.to_string())
        }
    }
}

async fn run_ext_update(
    package: Option<&str>,
    all: bool,
    json: bool,
    factory: SpawnTransport,
    data_dir: &Path,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> i32 {
    if let Err(error) = tokio::fs::create_dir_all(data_dir).await {
        return report_to(stdout, stderr, &error.to_string(), json, 1, "error");
    }
    let database = data_dir.join(DATABASE_FILE);
    let targets_database = database.clone();
    let targets_package = package.map(str::to_owned);
    let targets = match tokio::task::spawn_blocking(move || {
        update_targets(&targets_database, targets_package.as_deref(), all)
    })
    .await
    {
        Ok(Ok(targets)) => targets,
        Ok(Err(error)) => return report_to(stdout, stderr, &error.to_string(), json, 1, "error"),
        Err(error) => return report_to(stdout, stderr, &error.to_string(), json, 1, "error"),
    };

    let mut outcomes: Vec<Option<UpdateOutcome>> = Vec::new();
    let mut ready: Vec<(usize, PreparedUpdate)> = Vec::new();
    for target in targets {
        let slot = outcomes.len();
        outcomes.push(None);
        match prepare_update(target, database.clone(), data_dir.to_path_buf()).await {
            Ok(prepared) => ready.push((slot, prepared)),
            Err(outcome) => outcomes[slot] = Some(outcome),
        }
    }
    if !ready.is_empty() {
        let mut session = BridgeSession::new(factory);
        let (client, _handshake) = match session.connect().await {
            Ok(connected) => connected,
            Err(error) => {
                for (_, prepared) in ready {
                    discard_pending(prepared.pending).await;
                }
                return report_to(
                    stdout,
                    stderr,
                    &error.to_string(),
                    json,
                    EXIT_BRIDGE_UNAVAILABLE,
                    "bridge_unavailable",
                );
            }
        };
        for (slot, prepared) in ready {
            outcomes[slot] = Some(finish_update(prepared, &client).await);
        }
    }
    let outcomes: Vec<UpdateOutcome> = outcomes.into_iter().flatten().collect();
    let all_succeeded = outcomes.iter().all(|outcome| outcome.ok);
    let rows: Vec<Value> = outcomes.iter().map(UpdateOutcome::json).collect();
    let human: Vec<String> = outcomes.iter().map(UpdateOutcome::human).collect();
    if json && !all_succeeded {
        for line in &human {
            let _ = writeln!(stderr, "{line}");
        }
        let failed = outcomes.iter().filter(|outcome| !outcome.ok).count();
        return report_with_details(
            stdout,
            stderr,
            &format!("{failed} extension update(s) failed"),
            json,
            1,
            "error",
            &json!({ "results": rows }),
        );
    }
    let data = json!({
        "ok": all_succeeded,
        "command": "ext update",
        "results": rows,
    });
    let written = if json {
        for line in &human {
            let _ = writeln!(stderr, "{line}");
        }
        writeln!(stdout, "{data}")
    } else {
        for line in &human {
            let _ = writeln!(stdout, "{line}");
        }
        Ok(())
    };
    match written {
        Ok(()) => i32::from(!all_succeeded),
        Err(error) => report_to(stdout, stderr, &error.to_string(), json, 1, "error"),
    }
}

fn jar_under_data_dir(data_dir: &Path, jar_path: &str) -> Option<PathBuf> {
    let root = fs::canonicalize(data_dir).ok()?;
    let path = Path::new(jar_path);
    let path = if path.is_absolute() {
        path.to_path_buf()
    } else {
        root.join(path)
    };
    let resolved = fs::canonicalize(path).ok()?;
    resolved.starts_with(&root).then_some(resolved)
}

async fn run_ext_remove(
    package: &str,
    json: bool,
    yes: bool,
    data_dir: &Path,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
    confirmation: &Arc<Confirmation>,
) -> i32 {
    if let Err(error) = tokio::fs::create_dir_all(data_dir).await {
        return report_to(stdout, stderr, &error.to_string(), json, 1, "error");
    }
    let database = data_dir.join(DATABASE_FILE);
    let remove_database = database.clone();
    let requested = package.to_owned();
    let installed = match tokio::task::spawn_blocking(move || {
        let store = Store::open(&remove_database)?;
        store
            .find_installed(&requested)?
            .ok_or_else(|| zxcp_ext::Error::NotFound {
                package: requested.clone(),
            })
    })
    .await
    {
        Ok(Ok(installed)) => installed,
        Ok(Err(error)) => return report_to(stdout, stderr, &error.to_string(), json, 1, "error"),
        Err(error) => return report_to(stdout, stderr, &error.to_string(), json, 1, "error"),
    };
    let prompt = format!("remove installed extension {package}? [y/N]");
    if !confirm_prompt(&prompt, yes, stderr, confirmation).await {
        return report_with_details(
            stdout,
            stderr,
            "removal needs confirmation",
            json,
            1,
            "error",
            &json!({ "package": package }),
        );
    }
    let remove_database = database.clone();
    let remove_dir = data_dir.to_path_buf();
    let requested = package.to_owned();
    let removed = tokio::task::spawn_blocking(move || {
        let store = Store::open(&remove_database)?;
        let jar = jar_under_data_dir(&remove_dir, &installed.jar_path).ok_or_else(|| {
            zxcp_ext::Error::InstallIo {
                detail: "JAR path is outside the data directory".to_owned(),
            }
        })?;
        if jar.exists() {
            fs::remove_file(&jar).map_err(|error| zxcp_ext::Error::InstallIo {
                detail: error.to_string(),
            })?;
        }
        store.remove_installed(&requested)?;
        Ok::<_, zxcp_ext::Error>(installed)
    })
    .await;
    let installed = match removed {
        Ok(Ok(installed)) => installed,
        Ok(Err(error)) => return report_to(stdout, stderr, &error.to_string(), json, 1, "error"),
        Err(error) => return report_to(stdout, stderr, &error.to_string(), json, 1, "error"),
    };
    let data = json!({
        "ok": true,
        "command": "ext remove",
        "package": installed.package,
    });
    let human = format!("removed extension {}", installed.package);
    let written = if json {
        let _ = writeln!(stderr, "{human}");
        writeln!(stdout, "{data}")
    } else {
        writeln!(stdout, "{human}")
    };
    match written {
        Ok(()) => 0,
        Err(error) => report_to(stdout, stderr, &error.to_string(), json, 1, "error"),
    }
}

/// Verifies the signers of a staged artifact through a bridge started by `factory`.
///
/// # Errors
///
/// Returns the startup, handshake, or verification error from the bridge.
pub async fn verify_artifact_with(
    factory: SpawnTransport,
    path: &Path,
) -> Result<Vec<String>, BridgeError> {
    let mut session = BridgeSession::new(factory);
    let (client, _handshake) = session.connect().await?;
    client.verify_jar(path).await
}

async fn discard_pending(pending: install::PendingInstall) {
    let _ = tokio::task::spawn_blocking(move || install::discard(&pending)).await;
}

async fn identity_confirmed(
    error: &zxcp_ext::Error,
    yes: bool,
    stderr: &mut dyn Write,
    confirmation: &Arc<Confirmation>,
) -> bool {
    confirm_prompt(&trust_prompt(error), yes, stderr, confirmation).await
}

async fn confirm_prompt(
    prompt: &str,
    yes: bool,
    stderr: &mut dyn Write,
    confirmation: &Arc<Confirmation>,
) -> bool {
    if yes {
        return true;
    }
    let prompt = prompt.to_owned();
    let _ = writeln!(stderr, "{prompt}");
    let _ = stderr.flush();
    let callback = Arc::clone(confirmation);
    tokio::task::spawn_blocking(move || callback(&prompt))
        .await
        .unwrap_or(false)
}

fn trust_prompt(error: &zxcp_ext::Error) -> String {
    let mut prompt = error.to_string();
    if let Some(fingerprint) = candidate_fingerprint(error) {
        let _ = write!(prompt, "\nsigner SHA-256 fingerprint: {fingerprint}");
    }
    prompt.push_str("\nconfirm the new signing identity? [y/N]");
    prompt
}

fn candidate_fingerprint(error: &zxcp_ext::Error) -> Option<&str> {
    match error {
        zxcp_ext::Error::FingerprintChanged { actual, .. } => Some(actual),
        zxcp_ext::Error::TrustConfirmationRequired {
            candidate: Some(fingerprint),
            ..
        } => Some(fingerprint),
        _ => None,
    }
}

fn is_trust_error(error: &zxcp_ext::Error) -> bool {
    matches!(
        error,
        zxcp_ext::Error::FingerprintChanged { .. }
            | zxcp_ext::Error::TrustConfirmationRequired { .. }
    )
}

fn trust_details(error: &zxcp_ext::Error) -> Value {
    let mut details = serde_json::Map::new();
    if let zxcp_ext::Error::FingerprintChanged { pinned, .. } = error {
        details.insert("pinnedFingerprint".to_owned(), json!(pinned));
    }
    if let Some(fingerprint) = candidate_fingerprint(error) {
        details.insert("candidateFingerprint".to_owned(), json!(fingerprint));
    }
    Value::Object(details)
}

fn emit_install(
    outcome: &install::InstallOutcome,
    json: bool,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> i32 {
    let data = json!({
        "ok": true,
        "command": "ext install",
        "package": outcome.package,
        "versionCode": outcome.version_code,
        "versionName": outcome.version_name,
        "jarPath": outcome.jar_path,
        "signerFingerprint": outcome.signer_fingerprint,
        "alreadyInstalled": outcome.already_installed,
    });
    let state = if outcome.already_installed {
        "already installed"
    } else {
        "installed"
    };
    let human = format!(
        "{state} {} {} with signer fingerprint {}",
        outcome.package, outcome.version_name, outcome.signer_fingerprint
    );
    let written = if json {
        let _ = writeln!(stderr, "{human}");
        writeln!(stdout, "{data}")
    } else {
        writeln!(stdout, "{human}")
    };
    match written {
        Ok(()) => 0,
        Err(error) => report_to(stdout, stderr, &error.to_string(), json, 1, "error"),
    }
}

fn report_install_error(
    error: &zxcp_ext::Error,
    json: bool,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> i32 {
    if is_trust_error(error) {
        report_with_details(
            stdout,
            stderr,
            &error.to_string(),
            json,
            EXIT_TRUST_CONFIRMATION_REQUIRED,
            "trust_confirmation_required",
            &trust_details(error),
        )
    } else {
        report_to(stdout, stderr, &error.to_string(), json, 1, "error")
    }
}

fn browse_json(command: &str, query: Option<&str>, rows: &[BrowseExtension]) -> Value {
    let extensions: Vec<_> = rows
        .iter()
        .map(|row| {
            let sources: Vec<_> = row
                .sources
                .iter()
                .map(|source| {
                    json!({
                        "id": source.source_id.to_string(),
                        "name": source.name,
                        "language": source.language,
                    })
                })
                .collect();
            json!({
                "repository": row.repository,
                "package": row.package,
                "name": row.name,
                "versionCode": row.version_code,
                "versionName": row.version_name,
                "language": row.language,
                "badge": row.badge,
                "sources": sources,
                "installed": row.installed,
                "supported": row.supported,
                "unsupportedReason": row.unsupported_reason,
            })
        })
        .collect();
    json!({
        "ok": true,
        "command": command,
        "query": query,
        "count": rows.len(),
        "extensions": extensions,
    })
}

fn browse_human(rows: &[BrowseExtension]) -> String {
    if rows.is_empty() {
        return "no extensions found".to_owned();
    }
    let mut lines = vec![format!("{} extensions found", rows.len())];
    for row in rows {
        let sources: Vec<_> = row
            .sources
            .iter()
            .map(|source| source.name.as_str())
            .collect();
        let installed = if row.installed { "yes" } else { "no" };
        lines.push(format!(
            "NAME={} PACKAGE={} CODE={} VERSION={} LANGUAGE={} BADGE={} INSTALLED={} SOURCES={}",
            row.name,
            row.package,
            row.version_code,
            row.version_name,
            row.language,
            row.badge,
            installed,
            sources.join(", ")
        ));
        if let Some(reason) = &row.unsupported_reason {
            lines.push(format!("warning: {}: {reason}", row.package));
        }
    }
    lines.join("\n")
}

fn emit_browse(data: &Value, human: &str, json: bool, quiet: bool) -> i32 {
    let mut stdout = std::io::stdout().lock();
    let mut stderr = std::io::stderr().lock();
    let written = if json {
        if !quiet {
            let _ = writeln!(stderr, "{human}");
        }
        writeln!(stdout, "{data}")
    } else if quiet {
        Ok(())
    } else {
        writeln!(stdout, "{human}")
    };
    match written {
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
    let extensions: Vec<ExtensionRecord> = loaded.extensions.iter().map(Into::into).collect();
    store.add_repository_with_extensions(&loaded.repository, &sources, &extensions)?;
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

fn report(message: &str, json: bool, quiet: bool, exit_code: i32, error_code: &str) -> i32 {
    let mut stdout = std::io::stdout().lock();
    let mut stderr = std::io::stderr().lock();
    if quiet && !json {
        return exit_code;
    }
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
    report_with_details(
        stdout,
        stderr,
        message,
        json,
        exit_code,
        error_code,
        &json!({}),
    )
}

fn report_with_details(
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
    message: &str,
    json: bool,
    exit_code: i32,
    error_code: &str,
    details: &Value,
) -> i32 {
    debug_assert!(
        FAILURE_CODES.contains(&error_code),
        "unpublished failure code: {error_code}"
    );
    if json {
        let _ = writeln!(
            stdout,
            "{}",
            json!({
                "ok": false,
                "code": error_code,
                "message": message,
                "details": details,
            })
        );
    } else {
        let _ = writeln!(stderr, "{message}");
    }
    exit_code
}

fn emit_output(message: &str, human: Option<&str>, json: bool, quiet: bool) -> i32 {
    if quiet && !json {
        return 0;
    }
    let mut stdout = std::io::stdout().lock();
    let mut stderr = std::io::stderr().lock();
    if json
        && !quiet
        && let Some(text) = human
    {
        let _ = writeln!(stderr, "{text}");
    }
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

fn report_index_error(error: &zxcp_ext::Error, json: bool, quiet: bool) -> i32 {
    if is_trust_error(error) {
        report(
            &error.to_string(),
            json,
            quiet,
            EXIT_TRUST_CONFIRMATION_REQUIRED,
            "trust_confirmation_required",
        )
    } else {
        report(&error.to_string(), json, quiet, 1, "error")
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

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{Notification, write_notification};

    #[test]
    fn progress_notices_are_written_only_when_enabled() {
        let notice = Notification {
            method: "progress".to_owned(),
            params: json!({ "percent": 10 }),
        };

        let mut shown = Vec::new();
        write_notification(&notice, &mut shown, false);
        assert!(
            String::from_utf8_lossy(&shown).contains("progress"),
            "notice was not written"
        );

        let mut hidden = Vec::new();
        write_notification(&notice, &mut hidden, true);
        assert!(hidden.is_empty(), "notice leaked with --no-progress");
    }

    #[test]
    fn every_published_failure_code_renders_as_a_conforming_object() {
        for code in super::FAILURE_CODES {
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            let exit = super::report_with_details(
                &mut stdout,
                &mut stderr,
                "a failure",
                true,
                1,
                code,
                &json!({}),
            );
            let value: serde_json::Value =
                serde_json::from_slice(&stdout).expect("stdout is one JSON object");
            assert_eq!(exit, 1);
            assert_eq!(value["ok"], false);
            assert_eq!(value["code"], *code);
            assert_eq!(value["message"], "a failure");
            assert_eq!(value["details"], json!({}));
        }
    }

    #[test]
    #[should_panic(expected = "unpublished failure code")]
    fn an_unpublished_failure_code_is_rejected() {
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        super::report_with_details(
            &mut stdout,
            &mut stderr,
            "a failure",
            true,
            1,
            "not_published",
            &json!({}),
        );
    }
}
