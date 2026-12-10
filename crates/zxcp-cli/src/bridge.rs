// SPDX-License-Identifier: GPL-3.0-or-later

//! Bridge sessions, handshake and JRE commands, artifact verification, and progress notices.

use std::{
    future::Future,
    io::Write,
    path::{Path, PathBuf},
    sync::Arc,
};

use serde_json::{Value, json};
use tokio::sync::{Semaphore, mpsc};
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

/// At most eight bridge requests run together in one fan-out. The client
/// dispatches responses by request id and the bridge handles each request
/// on its own job, so independent calls can overlap.
pub(crate) const BRIDGE_FANOUT_LIMIT: usize = 8;

/// Runs independent bridge requests together, at most
/// [`BRIDGE_FANOUT_LIMIT`] at a time, and returns one result per input in
/// input order.
///
/// Fail-fast matches the sequential order: as soon as the earliest
/// not-yet-returned slot holds a bridge failure, the remaining tasks are
/// cancelled, awaited to their drop, and that failure is returned without
/// waiting for sibling work to finish. Awaiting the drop matters: the
/// cancelled futures hold the caller's client clones, and callers close
/// the client immediately after this returns.
/// Non-bridge failures (per-source rejections) never abort siblings.
/// Slots cancelled by an early abort, and slots whose task panicked,
/// carry a protocol error naming that cause; callers scan in order and
/// stop at the bridge failure, so cancelled tail slots stay unreported.
///
/// Callers must pass read-only requests only: cancelling a request
/// mid-flight is safe for list and search calls, and must not be assumed
/// for anything with side effects.
pub(crate) async fn fan_out_bounded<T, Fut>(futures: Vec<Fut>) -> Vec<Result<T, BridgeError>>
where
    Fut: Future<Output = Result<T, BridgeError>> + Send + 'static,
    T: Send + 'static,
{
    let permits = Arc::new(Semaphore::new(BRIDGE_FANOUT_LIMIT.max(1)));
    let mut tasks = tokio::task::JoinSet::new();
    for (index, future) in futures.into_iter().enumerate() {
        let permits = Arc::clone(&permits);
        tasks.spawn(async move {
            let Ok(_permit) = permits.acquire_owned().await else {
                return (
                    index,
                    Err(BridgeError::Protocol(
                        "bridge request cancelled: the shared request limit closed while waiting"
                            .to_owned(),
                    )),
                );
            };
            (index, future.await)
        });
    }
    let count = tasks.len();
    let mut slots: Vec<Option<Result<T, BridgeError>>> = Vec::new();
    slots.resize_with(count, || None);
    let mut frontier = 0usize;
    let mut aborted = false;
    while let Some(joined) = tasks.join_next().await {
        if let Ok((index, output)) = joined {
            slots[index] = Some(output);
        }
        // A join error (panic or cancellation) leaves its slot empty; the
        // empty slot is filled with its cause when results are returned.
        while frontier < count {
            enum Step {
                Advance,
                Abort,
                Wait,
            }
            let step = match &slots[frontier] {
                Some(Ok(_)) => Step::Advance,
                Some(Err(error)) if error.is_bridge_failure() => Step::Abort,
                Some(Err(_)) => Step::Advance,
                None => Step::Wait,
            };
            match step {
                Step::Advance => frontier += 1,
                Step::Abort => {
                    aborted = true;
                    break;
                }
                Step::Wait => break,
            }
        }
        if aborted {
            tasks.abort_all();
            // Drain so aborted tasks drop their futures (and any client
            // clones they hold) before returning. Aborted bridge requests
            // are parked on the response await, so this waits only for
            // cancellation unwind, never for sibling work to finish.
            while tasks.join_next().await.is_some() {}
            break;
        }
    }
    slots
        .into_iter()
        .map(|slot| match slot {
            Some(result) => result,
            None if aborted => Err(BridgeError::Protocol(
                "bridge request cancelled after an earlier bridge failure in this fan-out"
                    .to_owned(),
            )),
            None => Err(BridgeError::Protocol(
                "bridge request task did not complete (panicked or was cancelled)".to_owned(),
            )),
        })
        .collect()
}

/// Lists the sources of every installed extension concurrently within
/// [`BRIDGE_FANOUT_LIMIT`], preserving installed order in the results.
pub(crate) async fn sources_for_installed_all(
    client: Arc<BridgeClient>,
    installed: &[InstalledExtension],
) -> Vec<Result<Vec<SourceInfo>, BridgeError>> {
    let futures = installed
        .iter()
        .map(|record| {
            let client = Arc::clone(&client);
            let jar_path = record.jar_path.clone();
            async move { client.list_sources(Path::new(&jar_path)).await }
        })
        .collect();
    fan_out_bounded(futures).await
}

/// Closes a shared bridge client when this `Arc` is the only clone. When
/// other clones remain it does nothing: the last drop aborts the reader
/// task without the full close handshake, and the skip is logged.
/// `fan_out_bounded` drains aborted tasks before returning, so after a
/// fan-out no clones from its tasks survive; a skip therefore means a
/// caller-held clone outside the fan-out.
pub(crate) async fn close_arc_client(client: Arc<BridgeClient>) {
    match Arc::try_unwrap(client) {
        Ok(mut owned) => owned.close().await,
        Err(_surviving) => {
            tracing::warn!(
                "bridge client close skipped: another clone still holds the client; \
                 its drop will abort the reader without the full close handshake"
            );
        }
    }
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
    use std::sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    };

    use serde_json::json;
    use tokio::{
        io::{AsyncBufReadExt, AsyncWriteExt, BufReader, duplex},
        sync::{Notify, mpsc},
    };
    use zxcp_bridge::SourceInfo;
    use zxcp_ext::store::InstalledExtension;

    use super::{
        BRIDGE_FANOUT_LIMIT, BridgeClient, Notification, SelectedSource, select_sources,
        sources_for_installed_all, write_notification,
    };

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

    #[tokio::test]
    async fn source_listing_fans_out_within_the_bound_and_keeps_order() {
        use std::time::Duration;

        use tokio::sync::Mutex;

        let installed: Vec<InstalledExtension> = (0..BRIDGE_FANOUT_LIMIT + 1)
            .map(|index| InstalledExtension {
                package: format!("dev.example.source{index}"),
                version_code: 1,
                version_name: "1.0".to_owned(),
                jar_path: format!("ext-{index}.jar"),
                signer_fingerprint: String::new(),
                extension_lib: "1.6".to_owned(),
            })
            .collect();
        let (client_side, bridge_side) = duplex(64 * 1024);
        let client = Arc::new(BridgeClient::new(
            Box::new(client_side) as zxcp_bridge::BoxedTransport,
            None,
        ));
        let (arrived_tx, mut arrived_rx) = mpsc::unbounded_channel::<usize>();
        let released = Arc::new(AtomicBool::new(false));
        let release = Arc::new(Notify::new());
        let active = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let (released_bridge, release_bridge, active_bridge, peak_bridge) = (
            Arc::clone(&released),
            Arc::clone(&release),
            Arc::clone(&active),
            Arc::clone(&peak),
        );
        tokio::spawn(async move {
            let (released, release, active, peak) =
                (released_bridge, release_bridge, active_bridge, peak_bridge);
            let (read, write) = tokio::io::split(bridge_side);
            let writer = Arc::new(Mutex::new(write));
            let mut lines = BufReader::new(read).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let Ok(message) = serde_json::from_str::<serde_json::Value>(&line) else {
                    continue;
                };
                let Some(id) = message.get("id").cloned() else {
                    continue;
                };
                let arrived_tx = arrived_tx.clone();
                let released = Arc::clone(&released);
                let release = Arc::clone(&release);
                let active = Arc::clone(&active);
                let peak = Arc::clone(&peak);
                let writer = Arc::clone(&writer);
                tokio::spawn(async move {
                    let jar = message["params"]["jarPath"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned();
                    let index: usize = jar
                        .trim_start_matches("ext-")
                        .trim_end_matches(".jar")
                        .parse()
                        .unwrap_or(usize::MAX);
                    let current = active.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(current, Ordering::SeqCst);
                    let _ = arrived_tx.send(index);
                    let notified = release.notified();
                    tokio::pin!(notified);
                    let _ = notified.as_mut().enable();
                    if !released.load(Ordering::SeqCst) {
                        notified.await;
                    }
                    active.fetch_sub(1, Ordering::SeqCst);
                    let frame = json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {"sources": [{
                            "id": format!("10{index}"),
                            "name": format!("Source {index}"),
                            "language": "en"
                        }]},
                    });
                    let mut bytes = serde_json::to_vec(&frame).expect("serialize frame");
                    bytes.push(b'\n');
                    let mut w = writer.lock().await;
                    let _ = w.write_all(&bytes).await;
                    let _ = w.flush().await;
                });
            }
        });

        let task = tokio::spawn({
            let client = Arc::clone(&client);
            async move { sources_for_installed_all(client, &installed).await }
        });
        let mut seen = Vec::new();
        for _ in 0..BRIDGE_FANOUT_LIMIT {
            seen.push(
                tokio::time::timeout(Duration::from_secs(5), arrived_rx.recv())
                    .await
                    .expect("fan-out arrivals within 5s")
                    .expect("source request arrives"),
            );
        }
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        assert_eq!(seen.len(), BRIDGE_FANOUT_LIMIT);
        assert!(
            arrived_rx.try_recv().is_err(),
            "a further request started past the fan-out bound: {seen:?}"
        );

        released.store(true, Ordering::SeqCst);
        release.notify_waiters();
        let results = tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("fan-out completes within 5s")
            .expect("fan-out task succeeds");
        let ids: Vec<String> = results
            .into_iter()
            .map(|result| {
                result
                    .expect("source listing succeeds")
                    .into_iter()
                    .next()
                    .expect("one source")
                    .id
            })
            .collect();
        let expected: Vec<String> = (0..BRIDGE_FANOUT_LIMIT + 1)
            .map(|index| format!("10{index}"))
            .collect();
        assert_eq!(ids, expected);
        assert_eq!(
            peak.load(Ordering::SeqCst),
            BRIDGE_FANOUT_LIMIT,
            "concurrent in-flight requests at the fake bridge"
        );
    }

    #[derive(Clone, Copy)]
    enum FrontOutcome {
        BridgeFailure,
        Rejected,
    }

    fn installed_fixture(count: usize) -> Vec<InstalledExtension> {
        (0..count)
            .map(|index| InstalledExtension {
                package: format!("dev.example.source{index}"),
                version_code: 1,
                version_name: "1.0".to_owned(),
                jar_path: format!("ext-{index}.jar"),
                signer_fingerprint: String::new(),
                extension_lib: "1.6".to_owned(),
            })
            .collect()
    }

    fn gated_front_bridge(
        front: FrontOutcome,
    ) -> (
        Arc<BridgeClient>,
        Arc<AtomicBool>,
        Arc<Notify>,
        mpsc::UnboundedReceiver<usize>,
    ) {
        use tokio::sync::Mutex;

        let (client_side, bridge_side) = duplex(64 * 1024);
        let client = Arc::new(BridgeClient::new(
            Box::new(client_side) as zxcp_bridge::BoxedTransport,
            None,
        ));
        let (arrived_tx, arrived_rx) = mpsc::unbounded_channel::<usize>();
        let released = Arc::new(AtomicBool::new(false));
        let release = Arc::new(Notify::new());
        let (released_bridge, release_bridge) = (Arc::clone(&released), Arc::clone(&release));
        tokio::spawn(async move {
            let (released, release) = (released_bridge, release_bridge);
            let (read, write) = tokio::io::split(bridge_side);
            let writer = Arc::new(Mutex::new(write));
            let mut lines = BufReader::new(read).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let Ok(message) = serde_json::from_str::<serde_json::Value>(&line) else {
                    continue;
                };
                let Some(id) = message.get("id").cloned() else {
                    continue;
                };
                let arrived_tx = arrived_tx.clone();
                let released = Arc::clone(&released);
                let release = Arc::clone(&release);
                let writer = Arc::clone(&writer);
                tokio::spawn(async move {
                    let jar = message["params"]["jarPath"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned();
                    let index: usize = jar
                        .trim_start_matches("ext-")
                        .trim_end_matches(".jar")
                        .parse()
                        .unwrap_or(usize::MAX);
                    let _ = arrived_tx.send(index);
                    let frame = if index == 0 {
                        match front {
                            FrontOutcome::BridgeFailure => json!({
                                "jsonrpc": "2.0", "id": id,
                                "result": {"sources": "broken"},
                            }),
                            FrontOutcome::Rejected => json!({
                                "jsonrpc": "2.0", "id": id,
                                "error": {"code": -32000, "message": "source rejected it"},
                            }),
                        }
                    } else {
                        let notified = release.notified();
                        tokio::pin!(notified);
                        let _ = notified.as_mut().enable();
                        if !released.load(Ordering::SeqCst) {
                            notified.await;
                        }
                        json!({
                            "jsonrpc": "2.0", "id": id,
                            "result": {"sources": [{
                                "id": format!("10{index}"),
                                "name": format!("Source {index}"),
                                "language": "en"
                            }]},
                        })
                    };
                    let mut bytes = serde_json::to_vec(&frame).expect("serialize frame");
                    bytes.push(b'\n');
                    let mut w = writer.lock().await;
                    let _ = w.write_all(&bytes).await;
                    let _ = w.flush().await;
                });
            }
        });
        (client, released, release, arrived_rx)
    }

    #[tokio::test]
    async fn a_bridge_failure_at_the_front_aborts_the_fan_out_early() {
        use std::time::Duration;

        let installed = installed_fixture(5);
        let (client, released, release, _arrived_rx) =
            gated_front_bridge(FrontOutcome::BridgeFailure);
        let started = tokio::time::Instant::now();
        let results = tokio::time::timeout(
            Duration::from_secs(5),
            sources_for_installed_all(client, &installed),
        )
        .await
        .expect("fan-out returns promptly after a front bridge failure");
        let elapsed = started.elapsed();
        release.notify_waiters();
        assert!(
            elapsed < Duration::from_secs(2),
            "fan-out waited {elapsed:?} for gated siblings behind a bridge failure"
        );
        assert!(
            !released.load(Ordering::SeqCst),
            "siblings were still gated when the fan-out returned"
        );
        let front = results[0]
            .as_ref()
            .expect_err("front slot is the bridge failure");
        assert!(
            front.is_bridge_failure(),
            "front error classifies as a bridge failure: {front}"
        );
    }

    #[tokio::test]
    async fn a_rejected_front_result_does_not_abort_the_fan_out() {
        use std::time::Duration;

        let installed = installed_fixture(5);
        let (client, released, release, mut arrived_rx) =
            gated_front_bridge(FrontOutcome::Rejected);
        let task = tokio::spawn({
            let client = Arc::clone(&client);
            async move { sources_for_installed_all(client, &installed).await }
        });
        for _ in 0..4 {
            tokio::time::timeout(Duration::from_secs(5), arrived_rx.recv())
                .await
                .expect("sibling arrives within 5s")
                .expect("sibling request arrives");
        }
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        assert!(
            !task.is_finished(),
            "a non-bridge front failure must not abort gated siblings"
        );

        released.store(true, Ordering::SeqCst);
        release.notify_waiters();
        let results = tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("fan-out completes within 5s")
            .expect("fan-out task succeeds");
        let front = results[0]
            .as_ref()
            .expect_err("front slot is the rejection");
        assert!(
            !front.is_bridge_failure(),
            "front error stays a per-source rejection: {front}"
        );
        let ids: Vec<String> = results[1..]
            .iter()
            .map(|result| {
                result
                    .as_ref()
                    .expect("sibling listing succeeds")
                    .first()
                    .expect("one source")
                    .id
                    .clone()
            })
            .collect();
        assert_eq!(ids, ["101", "102", "103", "104"]);
    }

    #[tokio::test]
    async fn a_fail_fast_abort_releases_client_clones_before_returning() {
        use std::time::Duration;

        let installed = installed_fixture(5);
        let (client, released, release, _arrived_rx) =
            gated_front_bridge(FrontOutcome::BridgeFailure);
        let retained = Arc::clone(&client);
        let started = tokio::time::Instant::now();
        let results = tokio::time::timeout(
            Duration::from_secs(5),
            sources_for_installed_all(client, &installed),
        )
        .await
        .expect("fan-out returns promptly after a front bridge failure");
        let elapsed = started.elapsed();
        release.notify_waiters();
        assert!(
            elapsed < Duration::from_secs(2),
            "fan-out waited {elapsed:?} for gated siblings behind a bridge failure"
        );
        assert!(
            !released.load(Ordering::SeqCst),
            "siblings were still gated when the fan-out returned"
        );
        assert!(
            results[0]
                .as_ref()
                .expect_err("front slot")
                .is_bridge_failure(),
            "front error classifies as a bridge failure"
        );
        assert!(
            Arc::try_unwrap(retained).is_ok(),
            "aborted sibling tasks still hold client clones after the fan-out returned"
        );
    }
}
