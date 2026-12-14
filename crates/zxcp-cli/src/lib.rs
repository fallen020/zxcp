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

mod bridge;
mod cli;
mod commands;
mod config;
mod confirmation;
mod output;

pub use bridge::{handshake_with, run_handshake_with, run_jre_with, verify_artifact_with};
pub use cli::{Cli, Command, ExtCommand, JreCommand, RepoCommand, tracing_level};
pub use commands::download::parse_retry_delays;
pub use config::default_data_dir;
pub use confirmation::{Confirmation, no_confirmation, terminal_confirmation};
pub use output::{EXIT_CODE_TABLE, FAILURE_CODES};

use std::io::Write;

use zxcp_bridge::SpawnTransport;

/// Runs the selected command and returns its process exit code.
///
/// Bridge failures are reported on stderr and mapped to exit code 5.
pub async fn run(cli: Cli) -> i32 {
    cli::run_impl(cli).await
}

/// Runs the selected command against a bridge started through `factory`.
///
/// Bridge failures are reported on stderr and mapped to exit code 5.
pub async fn run_with(cli: Cli, factory: SpawnTransport) -> i32 {
    cli::run_with_impl(cli, factory, None).await
}

/// Runs the selected command and writes its output to the supplied streams.
///
/// Repository, browse, and runtime commands run on a blocking worker because fetching and SQLite
/// access are synchronous. An install stages its artifact on a blocking worker and verifies it
/// through the bridge before publication.
pub async fn run_with_streams(
    cli: Cli,
    factory: SpawnTransport,
    stdout: &mut (dyn Write + Send),
    stderr: &mut (dyn Write + Send),
    confirmation: Confirmation,
) -> i32 {
    cli::run_with_streams_impl(cli, factory, stdout, stderr, confirmation, None).await
}
