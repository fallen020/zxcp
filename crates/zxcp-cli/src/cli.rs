// SPDX-License-Identifier: GPL-3.0-or-later

//! Command-line types and dispatch.

use std::{io::Write, path::PathBuf, sync::Arc};

use clap::{CommandFactory, Parser, Subcommand};
use clap_complete::aot::{Shell, generate};
use tracing::level_filters::LevelFilter;
use zxcp_bridge::{HttpFetcher, SpawnTransport};

use crate::{
    bridge::{jvm_factory, run_handshake_with, run_jre_with},
    commands::{
        download::{DownloadOptions, run_download},
        install::{InstallOptions, run_ext, run_ext_info, run_ext_remove, run_install},
        manga::run_manga,
        repo::{run_repo, run_repo_remove, run_repo_update},
        search::{SearchOptions, run_search},
        update::run_ext_update,
    },
    config::{prepare_data_dir, resolve_data_dir},
    confirmation::{Confirmation, no_confirmation, terminal_confirmation},
    output::{EXIT_USAGE, report, report_to},
};

const DEFAULT_PADDING_WIDTH: usize = 3;

const DEFAULT_RETRY_DELAYS: &str = "2,4,8";

/// Top-level command line arguments.
#[expect(
    clippy::struct_excessive_bools,
    reason = "each boolean is a separate clap switch with its own flag"
)]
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

pub(crate) async fn run_impl(cli: Cli) -> i32 {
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
    run_with_impl(cli, jvm_factory(data_dir)).await
}

pub(crate) async fn run_with_impl(cli: Cli, factory: SpawnTransport) -> i32 {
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
        return run_with_streams_impl(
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
    run_with_streams_impl(
        cli,
        factory,
        &mut stdout,
        &mut stderr,
        terminal_confirmation(),
    )
    .await
}

#[expect(
    clippy::too_many_lines,
    reason = "stream setup and dispatch to every command form one entry point"
)]
pub(crate) async fn run_with_streams_impl(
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
