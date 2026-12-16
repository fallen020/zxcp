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
        install::{
            InstallOptions, run_ext, run_ext_info, run_ext_remove, run_ext_source_detail,
            run_install,
        },
        manga::run_manga,
        repo::{run_repo, run_repo_add, run_repo_remove, run_repo_update},
        search::{SearchOptions, run_search},
        update::run_ext_update,
    },
    config::{prepare_data_dir, resolve_data_dir},
    confirmation::{Confirmation, no_confirmation, terminal_confirmation},
    output::Failure,
};

const DEFAULT_PADDING_WIDTH: usize = 3;

const DEFAULT_RETRY_DELAYS: &str = "2,4,8";

/// Top-level command line arguments.
#[expect(
    clippy::struct_excessive_bools,
    reason = "each boolean is a separate clap switch with its own flag"
)]
#[derive(Debug, Parser)]
#[command(
    name = "zxcp",
    version,
    about = "CLI downloader for comics",
    long_about = "CLI downloader for comics. Bridge requests time out after 120 seconds and Java version probes time out after 10 seconds. Exit codes: 0 success, 1 general error, 2 usage error, 3 partial download (mixed outcome), 4 confirmation required, 5 bridge unavailable or incompatible. Relative --config and --data-dir paths resolve against the current working directory."
)]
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

    /// Read settings from this JSON file; an explicit --data-dir overrides its data_dir and the file is still validated.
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
        /// Source id or name, or PACKAGE:SOURCE_ID, needed when the URL is ambiguous.
        #[arg(long)]
        source: Option<String>,
    },

    /// Download queued Chapters into CBZ archives.
    Download {
        /// Chapter URL published by a source; omit to resume unfinished jobs.
        url: Option<String>,
        /// Source id or name, or PACKAGE:SOURCE_ID, needed when the URL is ambiguous.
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
        /// Source id or name, or PACKAGE:SOURCE_ID, that limits the search.
        #[arg(long)]
        source: Option<String>,
        /// Filter as `NAME=VALUE`; repeat for several filters. A sort filter value is the index from `ext filters`, optionally suffixed with `:asc` or `:desc` for its direction.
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
        /// Name of the repository to remove; with --url it must match that repository.
        name: Option<String>,
        /// Index URL (or base URL) of one repository to remove.
        #[arg(long, value_name = "INDEX_URL")]
        url: Option<String>,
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
    /// Show the filter definitions published by one Source of an installed Extension.
    Filters {
        /// Package identifier of the installed Extension.
        package: String,
        /// Source id or name; required when the Extension publishes several Sources.
        #[arg(long)]
        source: Option<String>,
    },
    /// Show the preference screen defined by one Source of an installed Extension.
    Preferences {
        /// Package identifier of the installed Extension.
        package: String,
        /// Source id or name; required when the Extension publishes several Sources.
        #[arg(long)]
        source: Option<String>,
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
async fn resolved_data_dir(cli: &Cli) -> Result<PathBuf, (Failure, String)> {
    let explicit = cli.data_dir.clone();
    let config = cli.config.clone();
    match tokio::task::spawn_blocking(move || {
        resolve_data_dir(explicit.as_deref(), config.as_deref())
    })
    .await
    {
        Ok(Ok(directory)) => Ok(directory),
        Ok(Err(message)) => Err((Failure::Usage, message)),
        Err(error) => Err((Failure::Error, error.to_string())),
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

/// Quiet-mode stream wrapper. Muted writes are buffered (bounded) instead of
/// discarded so a failing command can still report its errors afterwards.
struct MutedWrite<'a> {
    inner: &'a mut (dyn Write + Send),
    muted: bool,
    buffer: Vec<u8>,
}

const MAX_QUIET_BUFFER_BYTES: usize = 64 * 1024;
const TRUNCATED_MARKER: &str = "...[truncated]\n";

impl<'a> MutedWrite<'a> {
    fn new(inner: &'a mut (dyn Write + Send), muted: bool) -> Self {
        Self {
            inner,
            muted,
            buffer: Vec::new(),
        }
    }
}

impl Write for MutedWrite<'_> {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        if self.muted {
            self.buffer.extend_from_slice(buffer);
            if self.buffer.len() > MAX_QUIET_BUFFER_BYTES {
                // Evict through the next newline so the retained tail starts
                // at a line boundary, and mark the loss at the buffer head.
                let excess = self.buffer.len() - MAX_QUIET_BUFFER_BYTES;
                let upto = self.buffer[excess..]
                    .iter()
                    .position(|&byte| byte == b'\n')
                    .map_or(excess, |offset| excess + offset + 1);
                self.buffer.drain(..upto);
                if !self.buffer.starts_with(TRUNCATED_MARKER.as_bytes()) {
                    self.buffer.splice(..0, TRUNCATED_MARKER.bytes());
                }
            }
            Ok(buffer.len())
        } else {
            self.inner.write(buffer)
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        if self.muted {
            Ok(())
        } else {
            self.inner.flush()
        }
    }
}

fn generate_completions(shell: Shell, output: &mut dyn Write) -> i32 {
    let mut command = Cli::command();
    let name = command.get_name().to_owned();
    generate(shell, &mut command, name, output);
    0
}

async fn completions_to_stream(
    shell: Shell,
    stdout: &mut (dyn Write + Send),
    stderr: &mut (dyn Write + Send),
) -> i32 {
    // Generate into memory first, because the generator writes directly to
    // its writer and a failing real stdout must never be its target.
    let bytes = match tokio::task::spawn_blocking(move || {
        let mut buffer = Vec::new();
        generate_completions(shell, &mut buffer);
        buffer
    })
    .await
    {
        Ok(bytes) => bytes,
        Err(error) => {
            let _ = writeln!(
                stderr,
                "zxcp: cannot generate completions: {}",
                join_failure_message(error)
            );
            return 1;
        }
    };
    match stdout.write_all(&bytes).and_then(|()| stdout.flush()) {
        Ok(()) => 0,
        Err(error) => {
            let _ = writeln!(stderr, "zxcp: cannot write completions: {error}");
            1
        }
    }
}

pub(crate) async fn run_impl(cli: Cli) -> i32 {
    if let Command::Completions { shell } = &cli.command {
        let mut stdout = std::io::stdout();
        let mut stderr = std::io::stderr();
        return completions_to_stream(*shell, &mut stdout, &mut stderr).await;
    }
    let json = cli.json;
    let mut stdout = std::io::stdout();
    let mut stderr = std::io::stderr();
    let requested_dir = match resolved_data_dir(&cli).await {
        Ok(directory) => directory,
        Err((failure, message)) => {
            return failure.report(&mut stdout, &mut stderr, &message, json);
        }
    };
    let data_dir = match tokio::task::spawn_blocking(move || prepare_data_dir(&requested_dir)).await
    {
        Ok(Ok(directory)) => directory,
        Ok(Err(error)) => {
            return Failure::Error.report(&mut stdout, &mut stderr, &error.to_string(), json);
        }
        Err(error) => {
            return Failure::Error.report(&mut stdout, &mut stderr, &error.to_string(), json);
        }
    };
    run_with_impl(cli, jvm_factory(data_dir.clone()), Some(data_dir)).await
}

pub(crate) async fn run_with_impl(
    cli: Cli,
    factory: SpawnTransport,
    resolved_dir: Option<PathBuf>,
) -> i32 {
    // The stdout and stderr handles are held across the command await, and
    // each handle locks internally only during a single write. Holding a
    // lock guard instead would block tracing writes from other worker
    // threads at high verbosity for the whole command.
    let mut stdout = std::io::stdout();
    let mut stderr = std::io::stderr();
    run_with_streams_impl(
        cli,
        factory,
        &mut stdout,
        &mut stderr,
        terminal_confirmation(),
        resolved_dir,
    )
    .await
}

/// Writes a blocking worker's buffered output to the caller's streams.
/// Blocking commands own their buffers because borrowed writers cannot move
/// into `spawn_blocking`; a failed flush of a successful result is an error.
fn flush_blocking(
    (code, stdout_bytes, stderr_bytes): (i32, Vec<u8>, Vec<u8>),
    stdout: &mut (dyn Write + Send),
    stderr: &mut (dyn Write + Send),
    json: bool,
) -> i32 {
    let stderr_failed = stderr.write_all(&stderr_bytes).is_err() || stderr.flush().is_err();
    match stdout.write_all(&stdout_bytes) {
        Ok(()) => match stdout.flush() {
            Ok(()) => {
                // In human mode stderr carries errors, so losing it fails a
                // successful result; in JSON mode it only carries the human
                // echo beside the stdout result.
                if code == 0 && stderr_failed && !json {
                    1
                } else {
                    code
                }
            }
            Err(error) => {
                if code == 0 {
                    Failure::Error.report_write_failure(stderr, &error.to_string(), json)
                } else {
                    let _ = stderr.write_all(&stdout_bytes);
                    let _ = stderr.flush();
                    code
                }
            }
        },
        Err(error) => {
            if code == 0 {
                Failure::Error.report_write_failure(stderr, &error.to_string(), json)
            } else {
                let _ = stderr.write_all(&stdout_bytes);
                let _ = stderr.flush();
                code
            }
        }
    }
}

/// Renders a failed blocking task, including the panic payload when the
/// worker panicked, so the cause is not lost with the buffered output.
fn join_failure_message(error: tokio::task::JoinError) -> String {
    if error.is_panic() {
        let payload = error.into_panic();
        if let Some(message) = payload.downcast_ref::<String>() {
            return message.clone();
        }
        if let Some(message) = payload.downcast_ref::<&'static str>() {
            return (*message).to_owned();
        }
        return "blocking worker panicked".to_owned();
    }
    error.to_string()
}

#[expect(
    clippy::too_many_lines,
    reason = "stream setup and dispatch to every command form one entry point"
)]
pub(crate) async fn run_with_streams_impl(
    cli: Cli,
    factory: SpawnTransport,
    stdout: &mut (dyn Write + Send),
    stderr: &mut (dyn Write + Send),
    confirmation: Confirmation,
    resolved_dir: Option<PathBuf>,
) -> i32 {
    let json = cli.json;
    let yes = cli.yes;
    let quiet = cli.quiet;
    let no_progress = cli.no_progress;
    if let Command::Completions { shell } = &cli.command {
        let code = completions_to_stream(*shell, stdout, stderr).await;
        let _ = stdout.flush();
        let _ = stderr.flush();
        return code;
    }
    // A caller that already resolved and prepared the directory (`run_impl`)
    // passes it in, so the config file is read and validated exactly once
    // per command. Direct callers pass `None` and resolve + prepare here.
    let data_dir = match resolved_dir {
        Some(directory) => directory,
        None => {
            let requested_dir = match resolved_data_dir(&cli).await {
                Ok(directory) => directory,
                Err((failure, message)) => {
                    let code = failure.report(stdout, stderr, &message, json);
                    let _ = stderr.flush();
                    return code;
                }
            };
            let prepare_dir = requested_dir.clone();
            match tokio::task::spawn_blocking(move || prepare_data_dir(&prepare_dir)).await {
                Ok(Ok(directory)) => directory,
                Ok(Err(error)) => {
                    let code = Failure::Error.report(stdout, stderr, &error.to_string(), json);
                    let _ = stderr.flush();
                    return code;
                }
                Err(error) => {
                    let code = Failure::Error.report(stdout, stderr, &error.to_string(), json);
                    let _ = stderr.flush();
                    return code;
                }
            }
        }
    };
    let confirmation = if quiet && !yes {
        no_confirmation()
    } else {
        confirmation
    };
    let confirmation = Arc::new(confirmation);
    let mut muted_stderr = MutedWrite::new(stderr, quiet);
    let mut muted_stdout = MutedWrite::new(stdout, quiet && !json);
    let mut code = {
        let stdout: &mut (dyn Write + Send) = &mut muted_stdout;
        let stderr: &mut (dyn Write + Send) = &mut muted_stderr;
        match cli.command {
            Command::Completions { .. } => 0,
            Command::Handshake => run_handshake_with(factory, json, stdout, stderr).await,
            Command::Repo { action } => match action {
                RepoCommand::Add { url } => {
                    run_repo_add(&url, json, yes, &data_dir, stdout, stderr, &confirmation).await
                }
                RepoCommand::Update => {
                    run_repo_update(json, yes, &data_dir, stdout, stderr, &confirmation).await
                }
                RepoCommand::Remove { name, url } => {
                    run_repo_remove(
                        name.as_deref(),
                        url.as_deref(),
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
                    let outcome = tokio::task::spawn_blocking(move || {
                        let mut buffered_stdout = Vec::new();
                        let mut buffered_stderr = Vec::new();
                        let code = run_repo(
                            other,
                            json,
                            quiet,
                            &data_dir,
                            &mut buffered_stdout,
                            &mut buffered_stderr,
                        );
                        (code, buffered_stdout, buffered_stderr)
                    })
                    .await;
                    match outcome {
                        Ok(result) => flush_blocking(result, stdout, stderr, json),
                        Err(error) => Failure::Error.report(
                            stdout,
                            stderr,
                            &join_failure_message(error),
                            json,
                        ),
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
                ExtCommand::Filters { package, source } => {
                    run_ext_source_detail(
                        &package,
                        crate::commands::install::SourceDetailOptions {
                            selector: source.as_deref(),
                            query: crate::commands::install::SourceDetailQuery::Filters,
                        },
                        json,
                        factory,
                        &data_dir,
                        stdout,
                        stderr,
                    )
                    .await
                }
                ExtCommand::Preferences { package, source } => {
                    run_ext_source_detail(
                        &package,
                        crate::commands::install::SourceDetailOptions {
                            selector: source.as_deref(),
                            query: crate::commands::install::SourceDetailQuery::Preferences,
                        },
                        json,
                        factory,
                        &data_dir,
                        stdout,
                        stderr,
                    )
                    .await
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
                    let outcome = tokio::task::spawn_blocking(move || {
                        let mut buffered_stdout = Vec::new();
                        let mut buffered_stderr = Vec::new();
                        let code = run_ext(
                            &other,
                            json,
                            quiet,
                            &data_dir,
                            &mut buffered_stdout,
                            &mut buffered_stderr,
                        );
                        (code, buffered_stdout, buffered_stderr)
                    })
                    .await;
                    match outcome {
                        Ok(result) => flush_blocking(result, stdout, stderr, json),
                        Err(error) => Failure::Error.report(
                            stdout,
                            stderr,
                            &join_failure_message(error),
                            json,
                        ),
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
                    let mut buffered_stdout = Vec::new();
                    let mut buffered_stderr = Vec::new();
                    let code = run_jre_with(
                        &command,
                        &data_dir,
                        &HttpFetcher,
                        json,
                        quiet,
                        &mut buffered_stdout,
                        &mut buffered_stderr,
                    );
                    (code, buffered_stdout, buffered_stderr)
                })
                .await;
                match outcome {
                    Ok(result) => flush_blocking(result, stdout, stderr, json),
                    Err(error) => {
                        Failure::Error.report(stdout, stderr, &join_failure_message(error), json)
                    }
                }
            }
        }
    };
    // Buffered streams must reach their targets before success is
    // returned; a stdout flush failure is reported on stderr only.
    // In JSON mode a lost stderr flush keeps the result, mirroring
    // the blocking-output path above.
    let stdout_flush = muted_stdout.flush();
    let stderr_flush_failed = muted_stderr.flush().is_err();
    if code == 0 {
        if let Err(error) = stdout_flush {
            code = Failure::Error.report_write_failure(&mut muted_stderr, &error.to_string(), json);
        } else if stderr_flush_failed && !json {
            code = 1;
        }
    }
    if quiet && code != 0 {
        // Context buffered on stdout first, then the stderr text that
        // usually ends with the failure itself. In JSON mode the stdout
        // buffer stays empty; the stderr buffer carries the fallback for
        // a result that could not reach stdout, so it must not be dropped.
        let stderr_buffer = std::mem::take(&mut muted_stderr.buffer);
        let stdout_buffer = std::mem::take(&mut muted_stdout.buffer);
        let _ = muted_stderr.inner.write_all(&stdout_buffer);
        let _ = muted_stderr.inner.write_all(&stderr_buffer);
    }
    // The stdout-failure diagnostic and the quiet replay above write after
    // the flush checks, so flush the retained stderr writer again to
    // deliver those terminal writes in order before returning.
    let _ = muted_stderr.inner.flush();
    code
}

#[cfg(test)]
mod tests {
    use std::{
        io::Write as _,
        sync::{Arc, Mutex},
        time::Duration,
    };

    use clap_complete::aot::Shell;
    use tokio::{
        io::{AsyncBufReadExt, AsyncWriteExt, BufReader, duplex},
        sync::oneshot,
    };
    use zxcp_bridge::{BoxedTransport, SpawnTransport};

    use super::{Cli, Command, JreCommand, run_impl, run_with_impl};

    fn handshake_cli() -> Cli {
        Cli {
            json: false,
            yes: false,
            data_dir: None,
            quiet: false,
            verbose: 2,
            no_color: false,
            no_progress: false,
            config: None,
            command: Command::Handshake,
        }
    }

    fn gated_factory(
        seen: Arc<Mutex<Option<oneshot::Sender<()>>>>,
        release: Arc<Mutex<Option<oneshot::Receiver<()>>>>,
    ) -> SpawnTransport {
        Box::new(move || {
            let seen = Arc::clone(&seen);
            let release = Arc::clone(&release);
            let (client_side, bridge_side) = duplex(64 * 1024);
            tokio::spawn(async move {
                let (read, mut write) = tokio::io::split(bridge_side);
                let mut lines = BufReader::new(read).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let Ok(message) = serde_json::from_str::<serde_json::Value>(&line) else {
                        continue;
                    };
                    if message.get("method").and_then(serde_json::Value::as_str)
                        != Some("initialize")
                    {
                        continue;
                    }
                    if let Some(sender) = seen.lock().expect("seen lock").take() {
                        let _ = sender.send(());
                    }
                    let waiter = release.lock().expect("release lock").take();
                    if let Some(waiter) = waiter {
                        let _ = waiter.await;
                    }
                    let id = message
                        .get("id")
                        .cloned()
                        .unwrap_or(serde_json::Value::Null);
                    let frame = serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "protocolVersion": 1,
                            "bridgeVersion": "0.1.0",
                            "extensionLibVersions": [6],
                        },
                    });
                    let mut bytes = serde_json::to_vec(&frame).expect("serialize response");
                    bytes.push(b'\n');
                    let _ = write.write_all(&bytes).await;
                    let _ = write.flush().await;
                }
            });
            Box::pin(async move { Ok(Box::new(client_side) as BoxedTransport) })
        })
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_tracing_style_write_is_not_blocked_while_a_command_runs() {
        let (seen_tx, mut seen_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel();
        let factory = gated_factory(
            Arc::new(Mutex::new(Some(seen_tx))),
            Arc::new(Mutex::new(Some(release_rx))),
        );
        let dir = tempfile::TempDir::new().expect("data directory");
        let mut cli = handshake_cli();
        cli.data_dir = Some(dir.path().to_path_buf());
        let command = run_with_impl(cli, factory, None);
        tokio::pin!(command);

        tokio::select! {
            code = &mut command => panic!("command finished before the bridge saw initialize: {code}"),
            seen = &mut seen_rx => {
                seen.expect("seen channel open");
            }
        }

        let (done_tx, done_rx) = oneshot::channel();
        std::thread::spawn(move || {
            let _ = std::io::stderr().write_all(b"tracing probe\n");
            let _ = std::io::stdout().write_all(b"tracing probe\n");
            let _ = done_tx.send(());
        });
        let writer_finished = tokio::select! {
            done = tokio::time::timeout(Duration::from_secs(5), done_rx) => Some(done),
            code = &mut command => {
                let _ = release_tx.send(());
                panic!("command finished while the writer thread was still blocked: {code}");
            }
        };

        let _ = release_tx.send(());
        let code = command.await;

        assert_eq!(code, 0);
        assert!(
            matches!(writer_finished, Some(Ok(Ok(())))),
            "a write from another thread blocked for the whole command (stdout/stderr lock held across await)"
        );
    }

    #[tokio::test]
    async fn run_impl_reads_and_validates_the_config_once() {
        use std::sync::atomic::Ordering;

        let config_dir = tempfile::TempDir::new().expect("config directory");
        let data_dir = tempfile::TempDir::new().expect("data directory");
        let config = config_dir.path().join("config.json");
        std::fs::write(
            &config,
            serde_json::json!({ "data_dir": data_dir.path() }).to_string(),
        )
        .expect("write config");
        crate::config::CONFIG_READS.store(0, Ordering::SeqCst);

        let mut cli = handshake_cli();
        cli.config = Some(config);
        cli.command = Command::Jre {
            command: JreCommand::List,
        };
        let code = tokio::time::timeout(Duration::from_secs(30), run_impl(cli))
            .await
            .expect("run_impl timed out");

        assert_eq!(code, 0);
        assert_eq!(
            crate::config::CONFIG_READS.load(Ordering::SeqCst),
            1,
            "the config file was not read exactly once for one command"
        );
    }

    struct FailingWriter;

    impl std::io::Write for FailingWriter {
        fn write(&mut self, _bytes: &[u8]) -> std::io::Result<usize> {
            Err(std::io::Error::other("stdout is closed"))
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Err(std::io::Error::other("stdout is closed"))
        }
    }

    struct FailFirstWriter {
        attempts: usize,
        written: Vec<u8>,
    }

    impl std::io::Write for FailFirstWriter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.attempts += 1;
            if self.attempts == 1 {
                return Err(std::io::Error::other("stdout is closed"));
            }
            self.written.extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// Accepts writes like a buffered stream, then fails when flushed.
    struct FlushFailingWriter {
        written: Vec<u8>,
    }

    impl std::io::Write for FlushFailingWriter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.written.extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Err(std::io::Error::other("flush failed"))
        }
    }

    #[test]
    fn muted_output_evicts_at_a_newline_and_marks_truncation() {
        let mut sink = Vec::new();
        let mut muted = super::MutedWrite::new(&mut sink, true);
        let head = "a".repeat(40 * 1024);
        let middle = "b".repeat(40 * 1024);

        muted
            .write_all(format!("{head}\n{middle}\ntail\n").as_bytes())
            .expect("muted write succeeds");

        let buffered = String::from_utf8_lossy(&muted.buffer).into_owned();
        assert!(
            buffered.starts_with(super::TRUNCATED_MARKER),
            "buffer head: {:?}",
            &buffered[..buffered.len().min(64)]
        );
        assert!(
            buffered.ends_with("b\ntail\n") || buffered.ends_with("tail\n"),
            "buffer tail missing"
        );
        assert!(buffered.len() <= super::MAX_QUIET_BUFFER_BYTES + super::TRUNCATED_MARKER.len());
    }

    #[tokio::test]
    async fn a_panicking_blocking_worker_reports_its_panic_message() {
        let error = tokio::task::spawn_blocking(|| panic!("worker boom"))
            .await
            .expect_err("worker panics");

        let message = super::join_failure_message(error);

        assert!(message.contains("worker boom"), "message: {message}");
    }

    #[test]
    fn a_blocking_stdout_failure_reports_on_stderr_without_a_second_stdout_write() {
        let mut stdout = FailFirstWriter {
            attempts: 0,
            written: Vec::new(),
        };
        let mut stderr = Vec::new();

        let code = super::flush_blocking(
            (0, b"{\"ok\":true}\n".to_vec(), Vec::new()),
            &mut stdout,
            &mut stderr,
            true,
        );

        assert_eq!(code, 1);
        assert_eq!(stdout.attempts, 1, "a second result was written to stdout");
        assert!(
            stdout.written.is_empty(),
            "stdout received the error after failing"
        );
        assert!(
            String::from_utf8_lossy(&stderr).contains("stdout is closed"),
            "stderr: {}",
            String::from_utf8_lossy(&stderr)
        );
    }

    #[tokio::test]
    async fn completions_to_a_failing_stdout_return_one_without_panicking() {
        let mut stderr = Vec::new();
        let code = super::completions_to_stream(Shell::Bash, &mut FailingWriter, &mut stderr).await;

        assert_eq!(code, 1);
        let errors = String::from_utf8_lossy(&stderr);
        assert!(
            errors.contains("cannot write completions"),
            "stderr: {errors}"
        );
    }

    #[tokio::test]
    async fn completions_flush_failure_returns_one() {
        let mut stdout = FlushFailingWriter {
            written: Vec::new(),
        };
        let mut stderr = Vec::new();
        let code = super::completions_to_stream(Shell::Bash, &mut stdout, &mut stderr).await;

        assert_eq!(code, 1);
        assert!(!stdout.written.is_empty(), "completions were buffered");
        let errors = String::from_utf8_lossy(&stderr);
        assert!(
            errors.contains("cannot write completions"),
            "stderr: {errors}"
        );
        assert!(errors.contains("flush failed"), "stderr: {errors}");
    }

    #[tokio::test]
    async fn completions_to_a_working_stdout_return_zero() {
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let code = super::completions_to_stream(Shell::Bash, &mut stdout, &mut stderr).await;

        assert_eq!(code, 0);
        assert!(!stdout.is_empty(), "completions were written");
    }

    #[test]
    fn blocking_output_flush_failure_turns_success_into_error() {
        let mut stdout = FlushFailingWriter {
            written: Vec::new(),
        };
        let mut stderr = Vec::new();
        let code = super::flush_blocking(
            (0, b"result\n".to_vec(), Vec::new()),
            &mut stdout,
            &mut stderr,
            false,
        );

        assert_eq!(code, 1);
        assert_eq!(stdout.written, b"result\n");
        let errors = String::from_utf8_lossy(&stderr);
        assert!(errors.contains("flush failed"), "stderr: {errors}");
    }

    #[test]
    fn a_json_failure_is_forwarded_to_stderr_when_stdout_write_fails() {
        let mut stdout = FailFirstWriter {
            attempts: 0,
            written: Vec::new(),
        };
        let mut stderr = Vec::new();
        let failure = b"{\"ok\":false,\"code\":\"error\"}\n".to_vec();

        let code = super::flush_blocking(
            (2, failure.clone(), Vec::new()),
            &mut stdout,
            &mut stderr,
            true,
        );

        assert_eq!(code, 2, "the original failure code is preserved");
        assert_eq!(stdout.attempts, 1, "stdout delivery was attempted once");
        assert_eq!(
            stderr, failure,
            "stderr receives the buffered JSON failure object"
        );
    }

    #[test]
    fn a_failure_is_forwarded_to_stderr_when_stdout_flush_fails() {
        let mut stdout = FlushFailingWriter {
            written: Vec::new(),
        };
        let mut stderr = Vec::new();

        let code = super::flush_blocking(
            (3, b"update failed\n".to_vec(), Vec::new()),
            &mut stdout,
            &mut stderr,
            false,
        );

        assert_eq!(code, 3, "the original failure code is preserved");
        assert_eq!(stderr, b"update failed\n");
    }

    #[test]
    fn blocking_stderr_flush_failure_turns_human_success_into_error() {
        let mut stdout = Vec::new();
        let mut stderr = FlushFailingWriter {
            written: Vec::new(),
        };
        let code = super::flush_blocking(
            (0, b"result\n".to_vec(), b"note\n".to_vec()),
            &mut stdout,
            &mut stderr,
            false,
        );

        assert_eq!(code, 1);
        assert_eq!(stdout, b"result\n");
    }

    #[test]
    fn successful_flush_keeps_blocking_output_successful() {
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let code = super::flush_blocking(
            (0, b"result\n".to_vec(), b"note\n".to_vec()),
            &mut stdout,
            &mut stderr,
            false,
        );

        assert_eq!(code, 0);
        assert_eq!(stdout, b"result\n");
        assert_eq!(stderr, b"note\n");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn handshake_output_flush_failure_turns_success_into_error() {
        let (seen_tx, _seen_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel();
        let factory = gated_factory(
            Arc::new(Mutex::new(Some(seen_tx))),
            Arc::new(Mutex::new(Some(release_rx))),
        );
        let _ = release_tx.send(());
        let dir = tempfile::TempDir::new().expect("data directory");
        let mut cli = handshake_cli();
        cli.data_dir = Some(dir.path().to_path_buf());
        let mut stdout = FlushFailingWriter {
            written: Vec::new(),
        };
        let mut stderr = Vec::new();

        let code = tokio::time::timeout(
            Duration::from_secs(10),
            super::run_with_streams_impl(
                cli,
                factory,
                &mut stdout,
                &mut stderr,
                crate::confirmation::no_confirmation(),
                None,
            ),
        )
        .await
        .expect("handshake completes");

        assert_eq!(code, 1);
        assert!(
            String::from_utf8_lossy(&stdout.written).contains("protocol version"),
            "stdout: {}",
            String::from_utf8_lossy(&stdout.written)
        );
        let errors = String::from_utf8_lossy(&stderr);
        assert!(errors.contains("flush failed"), "stderr: {errors}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn buffered_stderr_receives_the_stdout_flush_failure_diagnostic_before_return() {
        let (seen_tx, _seen_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel();
        let factory = gated_factory(
            Arc::new(Mutex::new(Some(seen_tx))),
            Arc::new(Mutex::new(Some(release_rx))),
        );
        let _ = release_tx.send(());
        let dir = tempfile::TempDir::new().expect("data directory");
        let mut cli = handshake_cli();
        cli.data_dir = Some(dir.path().to_path_buf());
        let mut stdout = FlushFailingWriter {
            written: Vec::new(),
        };
        // A retained buffered writer holds the diagnostic in its own buffer
        // until flushed; inspecting the inner Vec via get_ref observes what
        // was delivered before return without flushing or dropping it.
        let mut stderr = std::io::BufWriter::new(Vec::new());

        let code = tokio::time::timeout(
            Duration::from_secs(10),
            super::run_with_streams_impl(
                cli,
                factory,
                &mut stdout,
                &mut stderr,
                crate::confirmation::no_confirmation(),
                None,
            ),
        )
        .await
        .expect("handshake completes");

        assert_eq!(code, 1);
        let delivered = String::from_utf8_lossy(stderr.get_ref()).into_owned();
        assert!(
            delivered.contains("flush failed"),
            "buffered stderr had not received the diagnostic before return: {delivered:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn quiet_replay_to_a_buffered_stderr_is_flushed_before_return() {
        let factory: SpawnTransport =
            Box::new(|| Box::pin(async { Err(zxcp_bridge::BridgeError::JarNotEmbedded) }));
        let dir = tempfile::TempDir::new().expect("data directory");
        let mut cli = handshake_cli();
        cli.data_dir = Some(dir.path().to_path_buf());
        cli.quiet = true;
        let mut stdout = Vec::new();
        let mut stderr = std::io::BufWriter::new(Vec::new());

        let code = tokio::time::timeout(
            Duration::from_secs(10),
            super::run_with_streams_impl(
                cli,
                factory,
                &mut stdout,
                &mut stderr,
                crate::confirmation::no_confirmation(),
                None,
            ),
        )
        .await
        .expect("handshake attempt completes");

        assert_eq!(code, zxcp_core::EXIT_BRIDGE_UNAVAILABLE);
        let delivered = String::from_utf8_lossy(stderr.get_ref()).into_owned();
        assert!(
            delivered.contains("not embedded"),
            "quiet replay had not reached the buffered stderr before return: {delivered:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_data_dir_failure_is_flushed_to_retained_writers_before_return() {
        let factory: SpawnTransport =
            Box::new(|| Box::pin(async { Err(zxcp_bridge::BridgeError::JarNotEmbedded) }));
        let mut cli = handshake_cli();
        cli.data_dir = Some(std::path::PathBuf::from(""));
        cli.json = true;
        let mut stdout = std::io::BufWriter::new(Vec::new());
        let mut stderr = std::io::BufWriter::new(Vec::new());

        let code = tokio::time::timeout(
            Duration::from_secs(10),
            super::run_with_streams_impl(
                cli,
                factory,
                &mut stdout,
                &mut stderr,
                crate::confirmation::no_confirmation(),
                None,
            ),
        )
        .await
        .expect("data-dir failure returns");

        assert_eq!(code, zxcp_core::EXIT_USAGE);
        let delivered = String::from_utf8_lossy(stdout.get_ref()).into_owned();
        assert!(
            delivered.contains("\"usage\""),
            "usage result had not reached the buffered stdout before return: {delivered:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_data_dir_failure_falls_back_to_stderr_when_stdout_cannot_flush() {
        let factory: SpawnTransport =
            Box::new(|| Box::pin(async { Err(zxcp_bridge::BridgeError::JarNotEmbedded) }));
        let mut cli = handshake_cli();
        cli.data_dir = Some(std::path::PathBuf::from(""));
        cli.json = true;
        let mut stdout = FlushFailingWriter {
            written: Vec::new(),
        };
        let mut stderr = Vec::new();

        let code = tokio::time::timeout(
            Duration::from_secs(10),
            super::run_with_streams_impl(
                cli,
                factory,
                &mut stdout,
                &mut stderr,
                crate::confirmation::no_confirmation(),
                None,
            ),
        )
        .await
        .expect("data-dir failure returns");

        assert_eq!(code, zxcp_core::EXIT_USAGE);
        let attempted = String::from_utf8_lossy(&stdout.written).into_owned();
        assert_eq!(
            attempted.matches("\"ok\":false").count(),
            1,
            "stdout must not receive the failure twice: {attempted:?}"
        );
        let errors = String::from_utf8_lossy(&stderr).into_owned();
        assert!(
            errors.contains("\"code\":\"usage\""),
            "flush failure must fall back to stderr: {errors:?}"
        );
    }
}
