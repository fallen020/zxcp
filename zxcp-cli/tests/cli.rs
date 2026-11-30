// SPDX-License-Identifier: GPL-3.0-or-later

//! CLI behavior seen by a subprocess, plus the handshake command against a fake bridge.

use std::process::Command as StdCommand;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, duplex};
use zxcp_bridge::{BoxedTransport, BridgeError, SpawnTransport};
use zxcp_cli::{Cli, Command};

const FAKE_BRIDGE_VERSION: &str = "0.2.0";

fn cli() -> StdCommand {
    StdCommand::new(env!("CARGO_BIN_EXE_zxcp"))
}

#[test]
fn help_works_without_a_bridge_jar() {
    let output = cli().arg("--help").output().expect("run zxcp --help");

    assert!(output.status.success());
    assert!(String::from_utf8_lossy(&output.stdout).contains("handshake"));
}

#[test]
fn version_works_without_a_bridge_jar() {
    let output = cli().arg("--version").output().expect("run zxcp --version");

    assert!(output.status.success());
    assert!(String::from_utf8_lossy(&output.stdout).contains(env!("CARGO_PKG_VERSION")));
}

fn missing_jar_factory() -> SpawnTransport {
    Box::new(|| Box::pin(async { Err(BridgeError::JarNotEmbedded) }))
}

#[tokio::test]
async fn missing_bridge_jar_exits_five() {
    let cli = Cli {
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
        command: Command::Handshake,
    };

    assert_eq!(
        zxcp_cli::run_with(cli, crashing_factory()).await,
        zxcp_core::EXIT_BRIDGE_UNAVAILABLE
    );
}
