// SPDX-License-Identifier: GPL-3.0-or-later

//! Bridge sessions, handshake and JRE commands, artifact verification, and progress notices.

use std::{
    io::Write,
    path::{Path, PathBuf},
};

use serde_json::{Value, json};
use tokio::sync::mpsc;
use zxcp_bridge::{
    AssetFetcher, BridgeClient, BridgeError, BridgeSession, CommandProbe, Handshake, JavaSources,
    Notification, SourceInfo, SpawnTransport, install_jre, list_jre, remove_jre, resolve_java,
    spawn_bridge,
};
use zxcp_core::EXIT_BRIDGE_UNAVAILABLE;
use zxcp_ext::store::InstalledExtension;

use crate::{
    cli::JreCommand,
    output::{emit_output_to, report_to},
};

/// Runs the handshake and writes its result to the supplied output streams.
///
/// This is the testable seam behind the `handshake` command. It returns the process exit code.
pub async fn run_handshake_with(
    factory: SpawnTransport,
    json: bool,
    stdout: &mut (dyn Write + Send),
    stderr: &mut (dyn Write + Send),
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
    stdout: &mut (dyn Write + Send),
    stderr: &mut (dyn Write + Send),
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
            emit_output_to(&message, display_human, json, quiet, stdout, stderr)
        }
        Err(message) => report_to(stdout, stderr, &message, json, 1, "error"),
    }
}

/// Performs the handshake against a bridge started through `factory`.
///
/// # Errors
///
/// Returns the startup or handshake error from [`BridgeSession::connect`].
pub async fn handshake_with(factory: SpawnTransport) -> Result<Handshake, BridgeError> {
    let mut session = BridgeSession::new(factory);
    let (mut client, handshake) = session.connect().await?;
    client.close().await;
    Ok(handshake)
}

pub(crate) async fn connect_client(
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

pub(crate) async fn sources_for_installed(
    client: &BridgeClient,
    installed: &InstalledExtension,
) -> Result<Vec<SourceInfo>, BridgeError> {
    client.list_sources(Path::new(&installed.jar_path)).await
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
    let (mut client, _handshake) = session.connect().await?;
    let result = client.verify_jar(path).await;
    client.close().await;
    result
}

pub(crate) fn jvm_factory(data_dir: PathBuf) -> SpawnTransport {
    Box::new(move || {
        let data_dir = data_dir.clone();
        Box::pin(async move {
            let sources = JavaSources::from_env(&data_dir);
            let java = resolve_java(&sources, &CommandProbe::default())
                .await
                .map_err(|error| BridgeError::Java(error.to_string()))?;
            spawn_bridge(&java).await
        })
    })
}

pub(crate) fn write_notification(
    notice: &Notification,
    stderr: &mut (dyn Write + Send),
    no_progress: bool,
) {
    if no_progress {
        return;
    }
    let line = json!({ "method": notice.method, "params": notice.params });
    let _ = writeln!(stderr, "{line}");
    let _ = stderr.flush();
}

pub(crate) fn drain_notifications(
    receiver: &mut mpsc::Receiver<Notification>,
    stderr: &mut (dyn Write + Send),
    no_progress: bool,
) {
    while let Ok(notice) = receiver.try_recv() {
        write_notification(&notice, stderr, no_progress);
    }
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
}
