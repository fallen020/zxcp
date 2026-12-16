// SPDX-License-Identifier: GPL-3.0-or-later

//! Bridge sessions, handshake and JRE commands, artifact verification, and progress notices.

use std::{
    collections::HashMap,
    future::Future,
    io::Write,
    path::{Path, PathBuf},
    pin::Pin,
    sync::Arc,
};

use serde_json::{Value, json};
use tokio::sync::{Semaphore, mpsc};
use zxcp_bridge::{
    AssetFetcher, BoxedTransport, BridgeClient, BridgeError, BridgeSession, CandidateKind,
    CommandProbe, Handshake, JavaCandidate, JavaSources, Notification, SourceInfo, SpawnTransport,
    install_jre, list_jre, remove_jre, resolve_java_candidate, spawn_bridge,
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
                let _ = writeln!(
                    stderr,
                    "protocol version: {}\nbridge version: {}",
                    handshake.protocol_version, handshake.bridge_version
                );
                writeln!(stdout, "{object}")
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
/// A task that panics is recorded at its own input slot with a protocol
/// error before the frontier advances past that slot, so an empty slot
/// never blocks a later bridge failure from aborting the fan-out.
/// Slots cancelled by an early abort carry a protocol error naming that
/// cause; callers scan in order and stop at the bridge failure, so
/// cancelled tail slots stay unreported.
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
    let mut index_by_task = HashMap::new();
    for (index, future) in futures.into_iter().enumerate() {
        let permits = Arc::clone(&permits);
        let handle = tasks.spawn(async move {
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
        index_by_task.insert(handle.id(), index);
    }
    let count = tasks.len();
    let mut slots: Vec<Option<Result<T, BridgeError>>> = Vec::new();
    slots.resize_with(count, || None);
    let mut join_error_slots = vec![false; count];
    let mut frontier = 0usize;
    let mut aborted = false;
    while let Some(joined) = tasks.join_next_with_id().await {
        match joined {
            Ok((_task_id, (index, output))) => slots[index] = Some(output),
            Err(error) => {
                if let Some(index) = index_by_task.get(&error.id()).copied() {
                    // Record the failure at the panicked task's own slot
                    // before the frontier advances below, so the empty
                    // slot never blocks a later bridge failure.
                    slots[index] = Some(Err(BridgeError::Protocol(
                        "bridge request task did not complete (panicked or was cancelled)"
                            .to_owned(),
                    )));
                    join_error_slots[index] = true;
                }
            }
        }
        while frontier < count {
            enum Step {
                Advance,
                Abort,
                Wait,
            }
            let step = if join_error_slots[frontier] {
                Step::Advance
            } else {
                match &slots[frontier] {
                    Some(Ok(_)) => Step::Advance,
                    Some(Err(error)) if error.is_bridge_failure() => Step::Abort,
                    Some(Err(_)) => Step::Advance,
                    None => Step::Wait,
                }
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
/// An exact source id match wins over a name match. A selector whose prefix
/// before the first colon names a known package is qualified: it restricts
/// the match to that package, where an exact id wins over a Unicode-folded
/// name, and it wins over a whole-selector name match in another package. A
/// colon prefix naming no known package is not a qualifier, so the whole
/// selector is matched as an id or a folded name, which keeps source names
/// containing a colon selectable. Package and id comparisons are
/// case-sensitive. Without a selector every distinct candidate is returned.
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
    let qualified = selector.split_once(':').filter(|(package, _)| {
        candidates
            .iter()
            .any(|candidate| candidate.package == *package)
    });
    if let Some((package, qualified)) = qualified {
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
        let folded = qualified.to_lowercase();
        return in_package
            .into_iter()
            .filter(|candidate| candidate.source.name.to_lowercase() == folded)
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
    let folded = selector.to_lowercase();
    candidates
        .into_iter()
        .filter(|candidate| candidate.source.name.to_lowercase() == folded)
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

type ResolveJavaFuture = Pin<Box<dyn Future<Output = Result<JavaCandidate, BridgeError>> + Send>>;
type ResolveJava = Box<dyn FnMut() -> ResolveJavaFuture + Send>;
type SpawnJavaFuture = Pin<Box<dyn Future<Output = Result<BoxedTransport, BridgeError>> + Send>>;
type SpawnJava = Box<dyn FnMut(PathBuf) -> SpawnJavaFuture + Send>;

/// Resolves a Java executable and spawns the bridge on it.
///
/// A managed runtime that passed its version probe can be retired by a
/// concurrent reinstall before the spawn, in which case the spawn fails
/// because the executable is gone. That failure is retried once, but only
/// when selection first chose a managed runtime and a fresh selection
/// chooses a different managed runtime. An explicit override or Java
/// home, an unchanged path, and failures that a new selection cannot
/// repair keep the original error.
async fn spawn_java_with_retry(
    mut resolve: ResolveJava,
    mut spawn: SpawnJava,
) -> Result<BoxedTransport, BridgeError> {
    let selected = resolve().await?;
    let selected_path = selected.path.clone();
    let error = match spawn(selected_path.clone()).await {
        Ok(transport) => return Ok(transport),
        Err(error) => error,
    };
    if selected.kind != CandidateKind::Managed || !matches!(error, BridgeError::Unavailable(_)) {
        return Err(error);
    }
    let reselected = match resolve().await {
        Ok(candidate) => candidate,
        Err(retry_error) => {
            tracing::warn!(error = %retry_error, "could not re-select a managed Java runtime after a spawn failure");
            return Err(error);
        }
    };
    if reselected.kind != CandidateKind::Managed || reselected.path == selected_path {
        return Err(error);
    }
    tracing::warn!(
        probed = %selected_path.display(),
        selected = %reselected.path.display(),
        "managed Java spawn failed; retrying with the newly selected runtime"
    );
    spawn(reselected.path).await
}

pub(crate) fn jvm_factory(data_dir: PathBuf) -> SpawnTransport {
    Box::new(move || {
        let data_dir = data_dir.clone();
        Box::pin(async move {
            let resolve_data_dir = data_dir.clone();
            let resolve: ResolveJava = Box::new(move || {
                let data_dir = resolve_data_dir.clone();
                Box::pin(async move {
                    let sources = JavaSources::from_env(&data_dir);
                    resolve_java_candidate(&sources, &CommandProbe::default())
                        .await
                        .map_err(|error| BridgeError::Java(error.to_string()))
                })
            });
            let spawn_data_dir = data_dir.clone();
            let spawn: SpawnJava = Box::new(move |java: PathBuf| {
                let data_dir = spawn_data_dir.clone();
                Box::pin(async move { spawn_bridge(&java, Some(&data_dir)).await })
            });
            spawn_java_with_retry(resolve, spawn).await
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
    use std::{
        collections::VecDeque,
        path::PathBuf,
        sync::{
            Arc, Mutex,
            atomic::{AtomicBool, AtomicUsize, Ordering},
        },
    };

    use serde_json::{Value, json};
    use tokio::{
        io::{AsyncBufReadExt, AsyncWriteExt, BufReader, duplex},
        sync::{Notify, mpsc},
    };
    use zxcp_bridge::{
        BoxedTransport, BridgeError, CandidateKind, JavaCandidate, SourceInfo, SpawnTransport,
    };
    use zxcp_ext::store::InstalledExtension;

    use super::{
        BRIDGE_FANOUT_LIMIT, BridgeClient, Notification, ResolveJava, SelectedSource, SpawnJava,
        fan_out_bounded, run_handshake_with, select_sources, sources_for_installed_all,
        spawn_java_with_retry, write_notification,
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
    fn a_source_whose_name_contains_a_colon_is_selectable_by_its_full_name() {
        let candidates = vec![
            candidate("dev.example.alpha", "alpha.jar", "123", "Alpha Source"),
            candidate("dev.example.beta", "beta.jar", "456", "Foo: Bar"),
        ];
        let selected = select_sources(candidates, Some("Foo: Bar"));
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].package, "dev.example.beta");
        assert_eq!(selected[0].source.id, "456");
    }

    #[test]
    fn a_qualified_selector_wins_over_a_whole_name_collision() {
        // The named package is present and holds id 123, so the qualified
        // reading wins over the gamma source named with the whole string.
        let selected = select_sources(sample(), Some("dev.example.alpha:123"));
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].package, "dev.example.alpha");
        assert_eq!(selected[0].source.id, "123");
        // Without the named package among the candidates, the prefix is not
        // a qualifier and the whole string is an exact source name.
        let candidates = vec![candidate(
            "dev.example.gamma",
            "gamma.jar",
            "789",
            "dev.example.alpha:123",
        )];
        let selected = select_sources(candidates, Some("dev.example.alpha:123"));
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].package, "dev.example.gamma");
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
    fn an_accented_uppercase_selector_matches_the_folded_source_name() {
        let candidates = vec![candidate(
            "dev.example.alpha",
            "alpha.jar",
            "123",
            "münchen",
        )];
        let selected = select_sources(candidates, Some("MÜNCHEN"));
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].source.id, "123");
    }

    #[test]
    fn a_qualified_selector_matches_a_folded_name_in_its_package() {
        let candidates = vec![candidate(
            "dev.example.alpha",
            "alpha.jar",
            "123",
            "münchen",
        )];
        let selected = select_sources(candidates, Some("dev.example.alpha:MÜNCHEN"));
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].source.id, "123");
    }

    #[test]
    fn an_ascii_case_insensitive_selector_still_matches_by_name() {
        let selected = select_sources(sample(), Some("alpha source"));
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].source.id, "123");
    }

    #[test]
    fn an_exact_source_id_wins_over_a_name_match() {
        let candidates = vec![
            candidate("dev.example.alpha", "alpha.jar", "42", "Other"),
            candidate("dev.example.beta", "beta.jar", "7", "42"),
        ];
        let selected = select_sources(candidates, Some("42"));
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].source.id, "42");
        assert_eq!(selected[0].source.name, "Other");
    }

    #[test]
    fn a_colon_containing_name_matches_by_its_folded_full_name() {
        let candidates = vec![
            candidate("dev.example.alpha", "alpha.jar", "123", "Alpha Source"),
            candidate("dev.example.beta", "beta.jar", "456", "München: Ost"),
        ];
        let selected = select_sources(candidates, Some("MÜNCHEN: OST"));
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].package, "dev.example.beta");
        assert_eq!(selected[0].source.id, "456");
    }

    fn handshake_factory() -> SpawnTransport {
        Box::new(|| {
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
                                "protocolVersion": 1,
                                "bridgeVersion": "0.2.0",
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

    struct FailingWriter;

    impl std::io::Write for FailingWriter {
        fn write(&mut self, _bytes: &[u8]) -> std::io::Result<usize> {
            Err(std::io::Error::other("stderr is closed"))
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Err(std::io::Error::other("stderr is closed"))
        }
    }

    #[tokio::test]
    async fn a_failed_diagnostic_write_does_not_suppress_the_json_handshake_result() {
        let mut stdout = Vec::new();
        let code =
            run_handshake_with(handshake_factory(), true, &mut stdout, &mut FailingWriter).await;

        assert_eq!(code, 0);
        let data: Value = serde_json::from_slice(&stdout).expect("stdout is one JSON object");
        assert_eq!(data["ok"], true);
        assert_eq!(data["command"], "handshake");
        assert_eq!(data["protocolVersion"], 1);
        assert_eq!(data["bridgeVersion"], "0.2.0");
        assert_eq!(data["extensionLibVersions"], json!([6]));
    }

    #[tokio::test]
    async fn a_working_diagnostic_write_still_emits_the_handshake_diagnostic() {
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let code = run_handshake_with(handshake_factory(), true, &mut stdout, &mut stderr).await;

        assert_eq!(code, 0);
        assert_eq!(
            String::from_utf8_lossy(&stderr),
            "protocol version: 1\nbridge version: 0.2.0\n"
        );
        let data: Value = serde_json::from_slice(&stdout).expect("stdout is one JSON object");
        assert_eq!(data["ok"], true);
        assert_eq!(data["command"], "handshake");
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
                origin_index_url: None,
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
                origin_index_url: None,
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

    #[tokio::test]
    async fn a_panicked_task_is_recorded_at_its_slot_so_a_later_bridge_failure_still_aborts() {
        use std::{future::Future, pin::Pin, time::Duration};

        type OutcomeFuture = Pin<Box<dyn Future<Output = Result<i32, BridgeError>> + Send>>;
        let futures: Vec<OutcomeFuture> = vec![
            Box::pin(async move { Ok(10) }),
            Box::pin(async move { panic!("fan-out task panicked") }),
            Box::pin(async move { Err(BridgeError::Protocol("bridge is down".to_owned())) }),
            Box::pin(async move { std::future::pending::<Result<i32, BridgeError>>().await }),
        ];
        let results = tokio::time::timeout(Duration::from_secs(5), fan_out_bounded(futures))
            .await
            .expect("fan-out completes within 5s");

        assert_eq!(results[0], Ok(10));
        let panicked = results[1]
            .as_ref()
            .expect_err("panicked slot records its failure");
        assert_eq!(
            panicked.to_string(),
            "bridge protocol error: bridge request task did not complete \
             (panicked or was cancelled)"
        );
        assert!(
            panicked.is_bridge_failure(),
            "panicked slot keeps the existing failure classification: {panicked}"
        );
        let bridge_failure = results[2]
            .as_ref()
            .expect_err("later bridge failure stays at its own slot");
        assert_eq!(
            bridge_failure.to_string(),
            "bridge protocol error: bridge is down"
        );
        let gated = results[3]
            .as_ref()
            .expect_err("gated tail is cancelled by the later bridge failure");
        assert_eq!(
            gated.to_string(),
            "bridge protocol error: bridge request cancelled after an earlier \
             bridge failure in this fan-out"
        );
    }

    fn java_candidate(kind: CandidateKind, path: &str) -> JavaCandidate {
        JavaCandidate {
            kind,
            path: PathBuf::from(path),
        }
    }

    fn dummy_transport() -> BoxedTransport {
        let (client_side, _bridge_side) = duplex(1024);
        Box::new(client_side) as BoxedTransport
    }

    fn retry_fixture(
        resolves: Vec<Result<JavaCandidate, BridgeError>>,
        spawns: Vec<Result<BoxedTransport, BridgeError>>,
    ) -> (
        ResolveJava,
        SpawnJava,
        Arc<Mutex<Vec<PathBuf>>>,
        Arc<AtomicUsize>,
    ) {
        let resolve_queue = Arc::new(Mutex::new(resolves.into_iter().collect::<VecDeque<_>>()));
        let resolve_calls = Arc::new(AtomicUsize::new(0));
        let resolve: ResolveJava = {
            let resolve_queue = Arc::clone(&resolve_queue);
            let resolve_calls = Arc::clone(&resolve_calls);
            Box::new(move || {
                let resolve_queue = Arc::clone(&resolve_queue);
                let resolve_calls = Arc::clone(&resolve_calls);
                Box::pin(async move {
                    resolve_calls.fetch_add(1, Ordering::SeqCst);
                    resolve_queue
                        .lock()
                        .expect("resolve queue")
                        .pop_front()
                        .expect("unexpected resolve")
                })
            })
        };
        let spawn_queue = Arc::new(Mutex::new(spawns.into_iter().collect::<VecDeque<_>>()));
        let spawn_calls = Arc::new(Mutex::new(Vec::new()));
        let spawn: SpawnJava = {
            let spawn_queue = Arc::clone(&spawn_queue);
            let spawn_calls = Arc::clone(&spawn_calls);
            Box::new(move |java: PathBuf| {
                let spawn_queue = Arc::clone(&spawn_queue);
                let spawn_calls = Arc::clone(&spawn_calls);
                Box::pin(async move {
                    spawn_calls.lock().expect("spawn history").push(java);
                    spawn_queue
                        .lock()
                        .expect("spawn queue")
                        .pop_front()
                        .expect("unexpected spawn")
                })
            })
        };
        (resolve, spawn, spawn_calls, resolve_calls)
    }

    #[tokio::test]
    async fn managed_launch_retries_once_with_the_newly_selected_runtime() {
        let old_path = "/data/jre/old/bin/java";
        let new_path = "/data/jre/new/bin/java";
        let (resolve, spawn, spawn_calls, resolve_calls) = retry_fixture(
            vec![
                Ok(java_candidate(CandidateKind::Managed, old_path)),
                Ok(java_candidate(CandidateKind::Managed, new_path)),
            ],
            vec![
                Err(BridgeError::Unavailable(format!(
                    "cannot start {old_path}: No such file or directory"
                ))),
                Ok(dummy_transport()),
            ],
        );

        let result = spawn_java_with_retry(resolve, spawn).await;

        match result {
            Ok(_) => {}
            Err(error) => panic!("retry with the new runtime failed: {error}"),
        }
        assert_eq!(resolve_calls.load(Ordering::SeqCst), 2);
        assert_eq!(
            *spawn_calls.lock().expect("spawn history"),
            vec![PathBuf::from(old_path), PathBuf::from(new_path)]
        );
    }

    #[tokio::test]
    async fn explicit_launch_never_retries_after_a_spawn_failure() {
        for kind in [CandidateKind::Override, CandidateKind::Home] {
            let path = "/explicit/bin/java";
            let failure = BridgeError::Unavailable(format!("cannot start {path}"));
            let (resolve, spawn, spawn_calls, resolve_calls) = retry_fixture(
                vec![
                    Ok(java_candidate(kind, path)),
                    Ok(java_candidate(kind, path)),
                ],
                vec![Err(failure.clone()), Ok(dummy_transport())],
            );

            let result = spawn_java_with_retry(resolve, spawn).await;

            match result {
                Err(error) => assert_eq!(error, failure, "kind {kind:?}"),
                Ok(_) => panic!("explicit {kind:?} launch retried"),
            }
            assert_eq!(resolve_calls.load(Ordering::SeqCst), 1, "kind {kind:?}");
            assert_eq!(
                *spawn_calls.lock().expect("spawn history"),
                vec![PathBuf::from(path)],
                "kind {kind:?}"
            );
        }
    }

    #[tokio::test]
    async fn unchanged_managed_path_never_retries_after_a_spawn_failure() {
        let path = "/data/jre/only/bin/java";
        let failure = BridgeError::Unavailable(format!("cannot start {path}"));
        let (resolve, spawn, spawn_calls, resolve_calls) = retry_fixture(
            vec![
                Ok(java_candidate(CandidateKind::Managed, path)),
                Ok(java_candidate(CandidateKind::Managed, path)),
            ],
            vec![Err(failure.clone()), Ok(dummy_transport())],
        );

        let result = spawn_java_with_retry(resolve, spawn).await;

        match result {
            Err(error) => assert_eq!(error, failure),
            Ok(_) => panic!("unchanged managed path retried"),
        }
        assert_eq!(resolve_calls.load(Ordering::SeqCst), 2);
        assert_eq!(
            *spawn_calls.lock().expect("spawn history"),
            vec![PathBuf::from(path)]
        );
    }

    #[tokio::test]
    async fn managed_launch_does_not_retry_when_the_bridge_jar_is_missing() {
        let path = "/data/jre/old/bin/java";
        let (resolve, spawn, spawn_calls, resolve_calls) = retry_fixture(
            vec![
                Ok(java_candidate(CandidateKind::Managed, path)),
                Ok(java_candidate(
                    CandidateKind::Managed,
                    "/data/jre/new/bin/java",
                )),
            ],
            vec![Err(BridgeError::JarNotEmbedded), Ok(dummy_transport())],
        );

        let result = spawn_java_with_retry(resolve, spawn).await;

        match result {
            Err(error) => assert_eq!(error, BridgeError::JarNotEmbedded),
            Ok(_) => panic!("missing bridge JAR retried"),
        }
        assert_eq!(resolve_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            *spawn_calls.lock().expect("spawn history"),
            vec![PathBuf::from(path)]
        );
    }

    #[tokio::test]
    async fn failed_reselection_keeps_the_original_spawn_error() {
        let old_path = "/data/jre/old/bin/java";
        let failure = BridgeError::Unavailable(format!("cannot start {old_path}"));
        let (resolve, spawn, spawn_calls, resolve_calls) = retry_fixture(
            vec![
                Ok(java_candidate(CandidateKind::Managed, old_path)),
                Err(BridgeError::Java("no suitable Java".to_owned())),
            ],
            vec![Err(failure.clone()), Ok(dummy_transport())],
        );

        let result = spawn_java_with_retry(resolve, spawn).await;

        match result {
            Err(error) => assert_eq!(error, failure),
            Ok(_) => panic!("failed re-selection spawned a bridge"),
        }
        assert_eq!(resolve_calls.load(Ordering::SeqCst), 2);
        assert_eq!(
            *spawn_calls.lock().expect("spawn history"),
            vec![PathBuf::from(old_path)]
        );
    }

    #[tokio::test]
    async fn non_managed_reselection_never_retries() {
        for kind in [CandidateKind::Path, CandidateKind::Override] {
            let old_path = "/data/jre/old/bin/java";
            let failure = BridgeError::Unavailable(format!("cannot start {old_path}"));
            let (resolve, spawn, spawn_calls, resolve_calls) = retry_fixture(
                vec![
                    Ok(java_candidate(CandidateKind::Managed, old_path)),
                    Ok(java_candidate(kind, "/data/jre/new/bin/java")),
                ],
                vec![Err(failure.clone()), Ok(dummy_transport())],
            );

            let result = spawn_java_with_retry(resolve, spawn).await;

            match result {
                Err(error) => assert_eq!(error, failure, "re-selected kind {kind:?}"),
                Ok(_) => panic!("non-managed re-selection {kind:?} retried"),
            }
            assert_eq!(resolve_calls.load(Ordering::SeqCst), 2, "kind {kind:?}");
            assert_eq!(
                *spawn_calls.lock().expect("spawn history"),
                vec![PathBuf::from(old_path)],
                "kind {kind:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_failed_second_spawn_is_final() {
        let old_path = "/data/jre/old/bin/java";
        let new_path = "/data/jre/new/bin/java";
        for second_failure in [
            BridgeError::JarNotEmbedded,
            BridgeError::Unavailable(format!("cannot start {new_path}")),
        ] {
            let (resolve, spawn, spawn_calls, resolve_calls) = retry_fixture(
                vec![
                    Ok(java_candidate(CandidateKind::Managed, old_path)),
                    Ok(java_candidate(CandidateKind::Managed, new_path)),
                ],
                vec![
                    Err(BridgeError::Unavailable(format!("cannot start {old_path}"))),
                    Err(second_failure.clone()),
                    Ok(dummy_transport()),
                ],
            );

            let result = spawn_java_with_retry(resolve, spawn).await;

            match result {
                Err(error) => assert_eq!(error, second_failure),
                Ok(_) => panic!("second spawn failure was retried"),
            }
            assert_eq!(resolve_calls.load(Ordering::SeqCst), 2);
            assert_eq!(
                *spawn_calls.lock().expect("spawn history"),
                vec![PathBuf::from(old_path), PathBuf::from(new_path)]
            );
        }
    }
}
