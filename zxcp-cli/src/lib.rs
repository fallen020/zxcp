// SPDX-License-Identifier: GPL-3.0-or-later

//! CLI wiring for ZXCP.
//!
//! `main.rs` owns the terminal and process exit code. This module holds the command dispatch so
//! integration tests can exercise it with an injected fake bridge or a fake asset fetcher.

#![deny(missing_docs)]

use std::{
    io::Write,
    path::{Path, PathBuf},
};

use clap::{Parser, Subcommand};
use zxcp_bridge::{
    AssetFetcher, BridgeError, BridgeSession, CommandProbe, Handshake, HttpFetcher, JavaSources,
    SpawnTransport, install_jre, list_jre, remove_jre, resolve_java, spawn_bridge,
};

/// Top-level command line arguments.
#[derive(Debug, Parser)]
#[command(name = "zxcp", version, about = "CLI downloader for comics")]
pub struct Cli {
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

    /// Manage a runtime installed by the CLI.
    Jre {
        /// The management action to perform.
        #[command(subcommand)]
        command: JreCommand,
    },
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
/// Bridge failures are reported on stderr and mapped to exit code 5.
pub async fn run_with(cli: Cli, factory: SpawnTransport) -> i32 {
    let data_dir = cli.data_dir.clone().unwrap_or_else(default_data_dir);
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
        Command::Jre { command } => {
            let command = command.clone();
            match tokio::task::spawn_blocking(move || {
                run_jre_with(&command, &data_dir, &HttpFetcher)
            })
            .await
            {
                Ok(code) => code,
                Err(error) => {
                    eprintln!("runtime command failed: {error}");
                    1
                }
            }
        }
    }
}

/// Runs a runtime management command against `fetcher`.
///
/// Failures are reported on stderr and return exit code 1.
pub fn run_jre_with(command: &JreCommand, data_dir: &Path, fetcher: &dyn AssetFetcher) -> i32 {
    let outcome = match command {
        JreCommand::Install => install_jre(data_dir, fetcher).map(|installed| {
            println!("installed runtime {}", installed.version);
        }),
        JreCommand::List => list_jre(data_dir).map(|record| match record {
            Some(installed) => println!(
                "{} ({}, {})",
                installed.version, installed.os, installed.arch
            ),
            None => println!("no managed runtime installed"),
        }),
        JreCommand::Remove => remove_jre(data_dir).map(|removed| {
            if removed {
                println!("removed managed runtime");
            } else {
                println!("no managed runtime installed");
            }
        }),
    };
    match outcome {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("{error}");
            1
        }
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
