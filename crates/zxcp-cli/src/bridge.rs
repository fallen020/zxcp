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
use zxcp_ext::store::InstalledExtension;

use crate::{
    cli::JreCommand,
    output::{Failure, emit_output_to},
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
                Err(error) => Failure::Error.report_write_failure(stderr, &error.to_string(), json),
            }
        }
        Err(error) => Failure::BridgeUnavailable.report(stdout, stderr, &error.to_string(), json),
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
        Err(message) => Failure::Error.report(stdout, stderr, &message, json),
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

/// One source together with its package and artifact.
#[derive(Clone, Debug)]
pub(crate) struct SelectedSource {
    /// Package identifier.
    pub(crate) package: String,
    /// Path of the package artifact.
    pub(crate) jar_path: String,
    /// Source as listed by the bridge.
    pub(crate) source: SourceInfo,
}

/// Label that distinguishes same-name sources by package.
pub(crate) fn source_candidate_label(candidate: &SelectedSource) -> String {
    format!(
        "{} ({}) from {} (--source {}:{})",
        candidate.source.name,
        candidate.source.id,
        candidate.package,
        candidate.package,
        candidate.source.id
    )
}

/// Selects sources for an optional selector.
///
/// Candidates listed twice for one package and artifact are counted once.
/// An exact source id match wins over a name match. Any selector containing
/// a colon is qualified: it restricts the match to the named package, where
/// an exact id wins over a case-insensitive name, and an unknown package
/// matches nothing. Package and id comparisons are case-sensitive. Without
/// a selector every distinct candidate is returned.
pub(crate) fn select_sources(
    candidates: Vec<SelectedSource>,
    selector: Option<&str>,
) -> Vec<SelectedSource> {
    let mut seen = std::collections::HashSet::new();
    let candidates: Vec<SelectedSource> = candidates
        .into_iter()
        .filter(|candidate| {
            seen.insert((
                candidate.package.clone(),
                candidate.jar_path.clone(),
                candidate.source.id.clone(),
            ))
        })
        .collect();
    let Some(selector) = selector else {
        return candidates;
    };
    if let Some((package, qualified)) = selector.split_once(':') {
        let in_package: Vec<SelectedSource> = candidates
            .into_iter()
            .filter(|candidate| candidate.package == package)
            .collect();
        let by_id: Vec<SelectedSource> = in_package
            .iter()
            .filter(|candidate| candidate.source.id == qualified)
            .cloned()
            .collect();
        if !by_id.is_empty() {
            return by_id;
        }
        return in_package
            .into_iter()
            .filter(|candidate| candidate.source.name.eq_ignore_ascii_case(qualified))
            .collect();
    }
    let by_id: Vec<SelectedSource> = candidates
        .iter()
        .filter(|candidate| candidate.source.id == selector)
        .cloned()
        .collect();
    if !by_id.is_empty() {
        return by_id;
    }
    candidates
        .into_iter()
        .filter(|candidate| candidate.source.name.eq_ignore_ascii_case(selector))
        .collect()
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
            spawn_bridge(&java, Some(&data_dir)).await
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
    use zxcp_bridge::SourceInfo;

    use super::{Notification, SelectedSource, select_sources, write_notification};

    fn candidate(package: &str, jar_path: &str, id: &str, name: &str) -> SelectedSource {
        SelectedSource {
            package: package.to_owned(),
            jar_path: jar_path.to_owned(),
            source: SourceInfo {
                id: id.to_owned(),
                name: name.to_owned(),
                language: "en".to_owned(),
            },
        }
    }

    fn sample() -> Vec<SelectedSource> {
        vec![
            candidate("dev.example.alpha", "alpha.jar", "123", "Alpha Source"),
            candidate("dev.example.beta", "beta.jar", "456", "Beta Source"),
            // A name that looks like a qualified selector in another package.
            candidate(
                "dev.example.gamma",
                "gamma.jar",
                "789",
                "dev.example.alpha:123",
            ),
        ]
    }

    #[test]
    fn a_qualified_selector_with_an_unknown_package_matches_nothing() {
        assert!(select_sources(sample(), Some("dev.example.missing:123")).is_empty());
        assert!(select_sources(sample(), Some(":123")).is_empty());
        assert!(select_sources(sample(), Some("dev.example.alpha:")).is_empty());
    }

    #[test]
    fn a_qualified_selector_does_not_fall_through_to_a_name_match() {
        // Only a source whose name equals the qualified string exists. The
        // named package is absent, so nothing may be selected.
        let candidates = vec![candidate(
            "dev.example.gamma",
            "gamma.jar",
            "789",
            "dev.example.alpha:123",
        )];
        assert!(select_sources(candidates, Some("dev.example.alpha:123")).is_empty());
        let selected = select_sources(sample(), Some("dev.example.alpha:123"));
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].package, "dev.example.alpha");
    }

    #[test]
    fn duplicate_listings_of_one_source_select_once() {
        let mut candidates = sample();
        candidates.push(candidate(
            "dev.example.alpha",
            "alpha.jar",
            "123",
            "Alpha Source",
        ));
        let selected = select_sources(candidates, Some("123"));
        assert_eq!(selected.len(), 1);
        let all = select_sources(
            vec![
                candidate("dev.example.alpha", "alpha.jar", "123", "Alpha Source"),
                candidate("dev.example.alpha", "alpha.jar", "123", "Alpha Source"),
            ],
            None,
        );
        assert_eq!(all.len(), 1);
    }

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
