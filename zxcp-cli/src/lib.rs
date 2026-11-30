// SPDX-License-Identifier: GPL-3.0-or-later

//! CLI wiring for ZXCP.
//!
//! `main.rs` owns the terminal and process exit code. This module holds the command dispatch so
//! integration tests can exercise it with an injected fake bridge.

#![deny(missing_docs)]

use std::{io::Write, path::PathBuf};

use clap::{Parser, Subcommand};
use zxcp_bridge::{BridgeError, BridgeSession, Handshake, SpawnTransport, spawn_bridge};

/// Top-level command line arguments.
#[derive(Debug, Parser)]
#[command(name = "zxcp", version, about = "CLI downloader for comics")]
pub struct Cli {
    /// The command to run.
    #[command(subcommand)]
    pub command: Command,
}

/// Commands available in this build.
#[derive(Debug, Subcommand)]
pub enum Command {
    /// Initialize the JVM bridge and print the negotiated protocol version.
    Handshake,
}

/// Runs the selected command and returns its process exit code.
///
/// Bridge failures are reported on stderr and mapped to exit code 5.
pub async fn run(cli: Cli) -> i32 {
    run_with(cli, jvm_factory()).await
}

/// Runs the selected command against a bridge started through `factory`.
///
/// Bridge failures are reported on stderr and mapped to exit code 5.
pub async fn run_with(cli: Cli, factory: SpawnTransport) -> i32 {
    match cli.command {
        Command::Handshake => match handshake_with(factory).await {
            Ok(handshake) => {
                let mut stdout = std::io::stdout().lock();
                let written = writeln!(stdout, "protocol version: {}", handshake.protocol_version)
                    .and_then(|()| {
                        writeln!(stdout, "bridge version: {}", handshake.bridge_version)
                    });
                match written {
                    Ok(()) => 0,
                    Err(error) => {
                        eprintln!("cannot write command output: {error}");
                        1
                    }
                }
            }
            Err(error) => {
                eprintln!("{error}");
                zxcp_core::EXIT_BRIDGE_UNAVAILABLE
            }
        },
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

fn jvm_factory() -> SpawnTransport {
    Box::new(|| {
        let java = std::env::var_os("ZXCP_JAVA")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("java"));
        Box::pin(async move { spawn_bridge(&java).await })
    })
}
