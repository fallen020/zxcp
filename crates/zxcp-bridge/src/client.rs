// SPDX-License-Identifier: GPL-3.0-or-later

//! The strict JSON-RPC 2.0 subset spoken with the JVM bridge.

use std::{
    collections::{HashMap, VecDeque},
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tokio::{
    io::{AsyncWrite, AsyncWriteExt},
    sync::{Mutex, mpsc, oneshot},
    task::JoinHandle,
};
use zxcp_core::{PROTOCOL_VERSION, SUPPORTED_EXTENSION_LIB_VERSIONS};

use serde::Deserialize;

use crate::{
    error::BridgeError,
    frame::FrameReader,
    process::BoxedTransport,
    source::{
        FilterDefinition, MangasPage, Page, PageList, PreferenceScreenInfo, SearchFilter,
        SeriesUpdate, SourceInfo,
    },
};

/// Page list wire form. Older bridges return a bare array. Newer bridges
/// return an object carrying pages and headers.
#[derive(Deserialize)]
#[serde(untagged)]
enum PageListWire {
    WithHeaders(PageList),
    Pages(Vec<Page>),
}

type PendingSender = oneshot::Sender<Result<Value, BridgeError>>;

/// Waiting requests plus the terminal error once the reader has stopped.
/// Both are checked and updated under one lock so a request can never be
/// inserted after the reader has drained the waiters.
struct PendingState {
    /// Waiters by request id, each with the token of the request that
    /// registered it, so cleanup removes only its own waiter.
    waiting: HashMap<u64, (u64, PendingSender)>,
    /// Timed-out ids holding one expected late response each. The late
    /// response is dropped, and a reuse of the id waits until it has been
    /// dropped before its frame is sent, so the late response can never
    /// complete the reuse. Entries leave when the late response arrives;
    /// exceeding [`MAX_RETIRED_RESPONSES`] invalidates the session instead
    /// of forgetting an outstanding reply (see `evict_excess_retired`).
    retired: HashMap<u64, usize>,
    /// Guard-drop cancellations for retired ids whose cancel frame has
    /// not finished writing yet. A reuse waits for these too, so a queued
    /// cancellation cannot overtake its frame and cancel the reuse.
    cancel_pending: HashMap<u64, usize>,
    /// Retired ids whose late response arrived while a guard-drop
    /// cancellation was still queued; the queued cancellation is then
    /// skipped. Only counts while a cancellation is pending, so the
    /// map stays bounded by them.
    retired_replied: HashMap<u64, usize>,
    retired_order: VecDeque<u64>,
    /// Reuse attempts waiting for a retired id to clear, by id and token.
    retired_cleared: HashMap<u64, Vec<(u64, oneshot::Sender<()>)>>,
    terminal: Option<BridgeError>,
}

/// Bound on expected late responses for timed-out ids, so a bridge that
/// never answers cannot grow the quarantine without limit. Exceeding it
/// invalidates the session rather than forgetting an outstanding reply.
const MAX_RETIRED_RESPONSES: usize = 128;

type Pending = Arc<std::sync::Mutex<PendingState>>;
type PendingGuard<'a> = std::sync::MutexGuard<'a, PendingState>;

type ClientWriter = Arc<Mutex<Box<dyn AsyncWrite + Send + Unpin>>>;

/// How long any single bridge request may take, including writing its frame.
pub const BRIDGE_REQUEST_TIMEOUT: Duration = Duration::from_secs(120);

/// Best-effort budget for a cancellation write after a timeout or drop.
const CANCEL_WRITE_TIMEOUT: Duration = Duration::from_secs(1);

/// Plain labels for timeout messages, keyed by wire method name.
fn operation_label(method: &str) -> String {
    match method {
        "initialize" => "handshake",
        "verifyJar" => "verify JAR",
        "source.list" => "list sources",
        "getPopularManga" => "popular manga",
        "getLatestUpdates" => "latest updates",
        "getSearchManga" => "search",
        "getMangaUpdate" => "series details",
        "getPageList" => "page list",
        "getFilterList" => "filter definitions",
        "getImageUrl" => "image URL",
        "getPreferenceScreen" => "preference screen",
        "getPreferences" => "preference values",
        "setPreference" => "store preference",
        other => other,
    }
    .to_owned()
}

/// Backstop for [`write_bytes`]: drops first, while the writer lock is
/// held, so a mid-frame drop poisons before a queued writer appends.
struct WriteFinishGuard<'a> {
    pending: &'a Pending,
    failure: BridgeError,
    active: bool,
}

impl Drop for WriteFinishGuard<'_> {
    fn drop(&mut self) {
        if self.active {
            fail_pending(self.pending, &self.failure);
        }
    }
}

/// Backstop for the detached guard-drop cancellation task (`JoinHandle`
/// discarded): if dropped while queued, complete the reservation or it leaks.
struct CancelFinishGuard<'a> {
    pending: &'a Pending,
    id: u64,
    write_started: &'a AtomicBool,
    active: bool,
}

impl Drop for CancelFinishGuard<'_> {
    fn drop(&mut self) {
        if self.active {
            let wake = !self.write_started.load(Ordering::SeqCst);
            for sender in complete_guard_cancel(self.pending, self.id, wake) {
                let _ = sender.send(());
            }
        }
    }
}

async fn write_bytes(
    writer: &ClientWriter,
    pending: &Pending,
    bytes: &[u8],
    write_started: Option<&AtomicBool>,
    guard_cancel_id: Option<u64>,
    started_failure: BridgeError,
) -> Result<(), BridgeError> {
    let mut writer = writer.lock().await;
    // Recheck terminal state under the write lock: a writer queued behind
    // a failed frame must never append its own frame onto the partial
    // prefix once the lock frees.
    {
        let mut state = match lock_pending(pending) {
            Ok(state) => state,
            Err(error) => {
                // Nothing written; record it so later writers fail alike.
                fail_pending(pending, &error);
                return Err(error);
            }
        };
        if let Some(terminal) = &state.terminal {
            return Err(terminal.clone());
        }
        // A queued guard-drop cancellation whose attempt has since replied
        // is skipped here, under the lock, consuming its replied marker.
        if let Some(id) = guard_cancel_id
            && let Some(count) = state.retired_replied.get_mut(&id)
        {
            *count = count.saturating_sub(1);
            if *count == 0 {
                state.retired_replied.remove(&id);
            }
            return Ok(());
        }
    }
    if let Some(write_started) = write_started {
        write_started.store(true, Ordering::SeqCst);
    }
    // A started write records its failure here, or via the guard on drop,
    // before the lock frees; a queued abort wrote nothing, poisons nothing.
    let mut finish = WriteFinishGuard {
        pending,
        failure: started_failure,
        active: true,
    };
    if let Err(error) = writer.write_all(bytes).await {
        let error = write_failure(&error);
        finish.active = false;
        fail_pending(pending, &error);
        return Err(error);
    }
    if let Err(error) = writer.flush().await {
        let error = write_failure(&error);
        finish.active = false;
        fail_pending(pending, &error);
        return Err(error);
    }
    finish.active = false;
    Ok(())
}

/// Removes a pending entry when the owning request future is dropped, and
/// asks the bridge to cancel the request while it may still be running.
/// Disarmed on every handled completion path. Cancellation is written only
/// once the request frame has been written in full; a drop mid-write may
/// leave a partial frame in the stream, so the session is poisoned instead
/// of appending a cancellation onto the orphaned prefix. A drop before the
/// write started (still waiting for the writer lock) wrote nothing, so it
/// fails only its own waiter.
struct RequestGuard {
    pending: Pending,
    writer: ClientWriter,
    id: u64,
    waiter_token: u64,
    armed: bool,
    frame_completed: bool,
    /// Set by the write path once the writer lock is held and writing is
    /// about to begin; distinguishes a queued abort from a partial write.
    write_started: AtomicBool,
    /// Set while the timeout arm's own cancellation write is in flight;
    /// interrupting it once started must poison: that arm never resumes.
    cancel_write_in_progress: bool,
    /// Set when the timeout arm's cancellation write starts; distinguishes
    /// a queued abort (release reservation) from a mid-frame drop (poison).
    cancel_write_started: AtomicBool,
}

impl RequestGuard {
    fn disarm(&mut self) {
        self.armed = false;
    }
}

/// What a dropped [`RequestGuard`] must do after releasing the lock.
enum GuardDropAction {
    Nothing,
    PoisonPartialFrame,
    PoisonCancelWrite,
    ReleaseQueuedCancel,
    RetireAndCancel(Vec<oneshot::Sender<()>>),
}

impl Drop for RequestGuard {
    fn drop(&mut self) {
        // Removing the waiter and recording a retirement must be atomic
        // under one lock: a late response dispatched in between would
        // otherwise be dropped as waiter-less and the retirement would
        // then wait for a second reply that never comes.
        let action = {
            let mut state = match self.pending.lock() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
            let removed = remove_own_waiter(&mut state, self.id, self.waiter_token);
            if !self.armed {
                GuardDropAction::Nothing
            } else if !self.frame_completed {
                if self.write_started.load(Ordering::SeqCst) {
                    GuardDropAction::PoisonPartialFrame
                } else {
                    GuardDropAction::Nothing
                }
            } else if self.cancel_write_in_progress {
                if self.cancel_write_started.load(Ordering::SeqCst) {
                    GuardDropAction::PoisonCancelWrite
                } else {
                    // Queued abort wrote nothing, so release the
                    // reservation instead of poisoning the session.
                    GuardDropAction::ReleaseQueuedCancel
                }
            } else if !removed {
                // The reply already reached the waiter (or the session
                // already failed): nothing is outstanding to cancel or
                // retire, and a late cancellation could only poison a
                // later reuse of this id.
                GuardDropAction::Nothing
            } else {
                *state.retired.entry(self.id).or_insert(0) += 1;
                state.retired_order.push_back(self.id);
                state.retired_replied.remove(&self.id);
                *state.cancel_pending.entry(self.id).or_insert(0) += 1;
                let cleared = evict_excess_retired(&mut state);
                GuardDropAction::RetireAndCancel(cleared)
            }
        };
        match action {
            GuardDropAction::Nothing => {}
            GuardDropAction::PoisonPartialFrame => {
                fail_pending(&self.pending, &BridgeError::Disconnected);
            }
            GuardDropAction::PoisonCancelWrite => {
                fail_pending(
                    &self.pending,
                    &BridgeError::Timeout {
                        operation: operation_label("$/cancelRequest"),
                        timeout: CANCEL_WRITE_TIMEOUT,
                    },
                );
            }
            GuardDropAction::ReleaseQueuedCancel => {
                for sender in complete_guard_cancel(&self.pending, self.id, true) {
                    let _ = sender.send(());
                }
            }
            GuardDropAction::RetireAndCancel(cleared) => {
                for sender in cleared {
                    let _ = sender.send(());
                }
                let Ok(handle) = tokio::runtime::Handle::try_current() else {
                    // Nothing written, no terminal: wake or the reuse
                    // waiter for this clear id strands until its deadline.
                    for sender in complete_guard_cancel(&self.pending, self.id, true) {
                        let _ = sender.send(());
                    }
                    return;
                };
                let writer = Arc::clone(&self.writer);
                let pending = Arc::clone(&self.pending);
                let id = self.id;
                let frame = json!({ "jsonrpc": "2.0", "method": "$/cancelRequest", "params": { "id": id } });
                if let Ok(mut bytes) = serde_json::to_vec(&frame) {
                    bytes.push(b'\n');
                    handle.spawn(async move {
                        let write_started = AtomicBool::new(false);
                        let mut finish = CancelFinishGuard {
                            pending: &pending,
                            id,
                            write_started: &write_started,
                            active: true,
                        };
                        let failure = BridgeError::Timeout {
                            operation: operation_label("$/cancelRequest"),
                            timeout: CANCEL_WRITE_TIMEOUT,
                        };
                        let outcome = tokio::time::timeout(
                            CANCEL_WRITE_TIMEOUT,
                            write_bytes(
                                &writer,
                                &pending,
                                &bytes,
                                Some(&write_started),
                                Some(id),
                                failure,
                            ),
                        )
                        .await;
                        finish.active = false;
                        // A started write records its own terminal failure;
                        // a queued deadline wrote nothing: release only.
                        // The retired reply quarantine stays in place.
                        let wake = match &outcome {
                            Ok(Ok(())) => true,
                            _ => !write_started.load(Ordering::SeqCst),
                        };
                        for sender in complete_guard_cancel(&pending, id, wake) {
                            let _ = sender.send(());
                        }
                    });
                } else {
                    for sender in complete_guard_cancel(&self.pending, self.id, true) {
                        let _ = sender.send(());
                    }
                }
            }
        }
    }
}

/// The result of a successful `initialize` exchange.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Handshake {
    /// The ZXCP Protocol Version both sides agreed on.
    pub protocol_version: u32,
    /// The version reported by the bridge.
    pub bridge_version: String,
    /// Extension Library Versions the bridge says it supports.
    pub extension_lib_versions: Vec<u32>,
}

/// A JSON-RPC notification, which has no id and expects no response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notification {
    /// The notification method, such as `progress` or `log`.
    pub method: String,
    /// The notification parameters.
    pub params: Value,
}

/// A client talking JSON-RPC frames over a byte transport.
pub struct BridgeClient {
    next_id: AtomicU64,
    pending: Pending,
    writer: Option<ClientWriter>,
    reader: Option<JoinHandle<Result<(), BridgeError>>>,
    request_timeout: Duration,
}

impl BridgeClient {
    /// Creates a client on top of a transport, forwarding notifications to `sink` when given.
    ///
    /// Every request is bounded by [`BRIDGE_REQUEST_TIMEOUT`].
    #[must_use]
    pub fn new(transport: BoxedTransport, sink: Option<mpsc::Sender<Notification>>) -> Self {
        Self::with_request_timeout(transport, sink, BRIDGE_REQUEST_TIMEOUT)
    }

    /// Creates a client with a shorter request budget than the default, for
    /// tests and embedders proving timeout behavior.
    #[must_use]
    pub fn with_request_timeout(
        transport: BoxedTransport,
        sink: Option<mpsc::Sender<Notification>>,
        request_timeout: Duration,
    ) -> Self {
        let (read, write) = tokio::io::split(transport);
        let pending: Pending = Arc::new(std::sync::Mutex::new(PendingState {
            waiting: HashMap::new(),
            retired: HashMap::new(),
            cancel_pending: HashMap::new(),
            retired_replied: HashMap::new(),
            retired_order: VecDeque::new(),
            retired_cleared: HashMap::new(),
            terminal: None,
        }));
        let reader_pending = Arc::clone(&pending);
        let reader = tokio::spawn(async move {
            let mut frames = FrameReader::new(read);
            loop {
                let frame = match frames.next_frame().await {
                    Ok(frame) => frame,
                    Err(error) => {
                        fail_pending(&reader_pending, &error);
                        return Err(error);
                    }
                };
                let message: Value = match serde_json::from_slice(&frame) {
                    Ok(message) => message,
                    Err(error) => {
                        let error =
                            BridgeError::Protocol(format!("invalid JSON-RPC frame: {error}"));
                        fail_pending(&reader_pending, &error);
                        return Err(error);
                    }
                };
                if let Err(error) = dispatch(&message, &reader_pending, sink.as_ref()) {
                    fail_pending(&reader_pending, &error);
                    return Err(error);
                }
            }
        });

        Self {
            next_id: AtomicU64::new(1),
            pending,
            writer: Some(Arc::new(Mutex::new(
                Box::new(write) as Box<dyn AsyncWrite + Send + Unpin>
            ))),
            reader: Some(reader),
            request_timeout,
        }
    }

    /// Reserves and returns the next request id.
    pub fn next_id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::Relaxed)
    }

    /// Negotiates the protocol version and supported Extension Library Versions.
    ///
    /// # Errors
    ///
    /// Returns a handshake error on a version mismatch or a transport error on a failed request.
    pub async fn initialize(&mut self) -> Result<Handshake, BridgeError> {
        self.initialize_with(None).await
    }

    /// Negotiates the protocol version and checks `extension_lib` when one is declared.
    ///
    /// # Errors
    ///
    /// Returns a handshake error when the bridge rejects the declared library version.
    pub async fn initialize_with(
        &mut self,
        extension_lib: Option<&str>,
    ) -> Result<Handshake, BridgeError> {
        let id = self.next_id();
        let params = json!({
            "protocolVersion": PROTOCOL_VERSION,
            "clientVersion": env!("CARGO_PKG_VERSION"),
            "extensionLib": extension_lib,
        });
        let response = self
            .request_with_id(id, "initialize", params)
            .await
            .map_err(|error| match error {
                BridgeError::Rejected { code, message } => BridgeError::Handshake(format!(
                    "bridge rejected initialize with error {code}: {message}"
                )),
                other => other,
            })?;
        let result = response.as_object().ok_or_else(|| {
            BridgeError::Handshake("initialize response has no result object".to_owned())
        })?;

        let reported = result
            .get("protocolVersion")
            .and_then(Value::as_u64)
            .and_then(|value| u32::try_from(value).ok())
            .ok_or_else(|| {
                BridgeError::Handshake("initialize response has no protocolVersion".to_owned())
            })?;
        let bridge_version = result
            .get("bridgeVersion")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                BridgeError::Handshake("initialize response has no bridgeVersion".to_owned())
            })?
            .to_owned();
        let extension_lib_versions = result
            .get("extensionLibVersions")
            .and_then(Value::as_array)
            .ok_or_else(|| {
                BridgeError::Handshake("initialize response has no extensionLibVersions".to_owned())
            })?
            .iter()
            .map(|value| {
                value
                    .as_u64()
                    .and_then(|number| u32::try_from(number).ok())
                    .ok_or_else(|| {
                        BridgeError::Handshake("invalid extensionLibVersions entry".to_owned())
                    })
            })
            .collect::<Result<Vec<_>, _>>()?;

        if reported != PROTOCOL_VERSION {
            return Err(BridgeError::Handshake(format!(
                "protocol version mismatch: CLI uses {PROTOCOL_VERSION}, bridge reports {reported}"
            )));
        }
        if !extension_lib_versions
            .iter()
            .any(|version| SUPPORTED_EXTENSION_LIB_VERSIONS.contains(version))
        {
            return Err(BridgeError::Handshake(format!(
                "unsupported extension library versions: bridge supports {extension_lib_versions:?}, \
                 CLI supports {SUPPORTED_EXTENSION_LIB_VERSIONS:?}"
            )));
        }

        Ok(Handshake {
            protocol_version: reported,
            bridge_version,
            extension_lib_versions,
        })
    }

    /// Asks the bridge to verify every signer of the JAR at `path`.
    ///
    /// The response carries one SHA-256 signer fingerprint per verified signer. An unsigned JAR
    /// has an empty list.
    ///
    /// # Errors
    ///
    /// Returns a transport error or a protocol error when the response has no digest array.
    pub async fn verify_jar(&self, path: &Path) -> Result<Vec<String>, BridgeError> {
        let response = self
            .request_with_id(
                self.next_id(),
                "verifyJar",
                json!({ "jarPath": path.to_string_lossy() }),
            )
            .await?;
        let result = response.as_object().ok_or_else(|| {
            BridgeError::Protocol("verifyJar response has no result object".to_owned())
        })?;
        let digests = result
            .get("signerDigests")
            .and_then(Value::as_array)
            .ok_or_else(|| {
                BridgeError::Protocol("verifyJar response has no signerDigests array".to_owned())
            })?;
        digests
            .iter()
            .map(|digest| {
                digest.as_str().map(str::to_owned).ok_or_else(|| {
                    BridgeError::Protocol(
                        "verifyJar response has a non-string signer digest".to_owned(),
                    )
                })
            })
            .collect()
    }

    /// Lists the Sources provided by the Extension at `path`.
    pub async fn list_sources(&self, path: &Path) -> Result<Vec<SourceInfo>, BridgeError> {
        #[derive(serde::Deserialize)]
        struct SourcesResult {
            sources: Vec<SourceInfo>,
        }
        let result: SourcesResult = self
            .request_typed("source.list", json!({ "jarPath": path.to_string_lossy() }))
            .await?;
        Ok(result.sources)
    }

    /// Requests a page of popular Series from one Source.
    pub async fn get_popular_manga(
        &self,
        path: &Path,
        source_id: &str,
        page: i32,
    ) -> Result<MangasPage, BridgeError> {
        self.request_typed(
            "getPopularManga",
            json!({
                "jarPath": path.to_string_lossy(),
                "sourceId": source_id,
                "page": page,
            }),
        )
        .await
    }

    /// Requests a page of latest updates from one Source.
    ///
    /// # Errors
    ///
    /// Returns the host's error when the Source does not support latest updates.
    pub async fn get_latest_updates(
        &self,
        path: &Path,
        source_id: &str,
        page: i32,
    ) -> Result<MangasPage, BridgeError> {
        self.request_typed(
            "getLatestUpdates",
            json!({
                "jarPath": path.to_string_lossy(),
                "sourceId": source_id,
                "page": page,
            }),
        )
        .await
    }

    /// Searches one Source for Series matching `query` with the given filter values.
    pub async fn get_search_manga(
        &self,
        path: &Path,
        source_id: &str,
        page: i32,
        query: &str,
        filters: &[SearchFilter],
    ) -> Result<MangasPage, BridgeError> {
        self.request_typed(
            "getSearchManga",
            json!({
                "jarPath": path.to_string_lossy(),
                "sourceId": source_id,
                "page": page,
                "query": query,
                "filters": filters,
            }),
        )
        .await
    }

    /// Requests Series details and Chapters in one call.
    pub async fn get_manga_update(
        &self,
        path: &Path,
        source_id: &str,
        url: &str,
    ) -> Result<SeriesUpdate, BridgeError> {
        self.request_typed(
            "getMangaUpdate",
            json!({
                "jarPath": path.to_string_lossy(),
                "sourceId": source_id,
                "url": url,
            }),
        )
        .await
    }

    /// Requests the Pages of one Chapter with the source request headers.
    ///
    /// Bridges that return a bare page array yield empty headers.
    pub async fn get_page_list_with_headers(
        &self,
        path: &Path,
        source_id: &str,
        url: &str,
    ) -> Result<PageList, BridgeError> {
        let wire: PageListWire = self
            .request_typed(
                "getPageList",
                json!({
                    "jarPath": path.to_string_lossy(),
                    "sourceId": source_id,
                    "url": url,
                }),
            )
            .await?;
        Ok(match wire {
            PageListWire::WithHeaders(list) => list,
            PageListWire::Pages(pages) => PageList {
                pages,
                headers: std::collections::BTreeMap::new(),
            },
        })
    }

    /// Requests the filter definitions published by one Source.
    pub async fn get_filter_list(
        &self,
        path: &Path,
        source_id: &str,
    ) -> Result<Vec<FilterDefinition>, BridgeError> {
        #[derive(serde::Deserialize)]
        struct FiltersResult {
            filters: Vec<FilterDefinition>,
        }
        let result: FiltersResult = self
            .request_typed(
                "getFilterList",
                json!({
                    "jarPath": path.to_string_lossy(),
                    "sourceId": source_id,
                }),
            )
            .await?;
        Ok(result.filters)
    }

    /// Asks one Source to resolve the image URL of one Page.
    ///
    /// Returns an empty string when the extension supplies no override.
    pub async fn get_image_url(
        &self,
        path: &Path,
        source_id: &str,
        page: &Page,
    ) -> Result<String, BridgeError> {
        #[derive(serde::Deserialize)]
        struct ImageUrlResult {
            #[serde(rename = "imageUrl")]
            image_url: String,
        }
        let result: ImageUrlResult = self
            .request_typed(
                "getImageUrl",
                json!({
                    "jarPath": path.to_string_lossy(),
                    "sourceId": source_id,
                    "url": page.url,
                    "index": page.index,
                    "imageUrl": page.image_url,
                }),
            )
            .await?;
        Ok(result.image_url)
    }

    /// Requests the recorded preference screen of one Source.
    pub async fn get_preference_screen(
        &self,
        path: &Path,
        source_id: &str,
    ) -> Result<PreferenceScreenInfo, BridgeError> {
        self.request_typed(
            "getPreferenceScreen",
            json!({
                "jarPath": path.to_string_lossy(),
                "sourceId": source_id,
            }),
        )
        .await
    }

    /// Returns the stored preference values of one Source package.
    ///
    /// # Errors
    ///
    /// Returns a transport or protocol error when the host fails.
    pub async fn get_preferences(
        &self,
        path: &Path,
        source_id: &str,
    ) -> Result<std::collections::BTreeMap<String, Value>, BridgeError> {
        #[derive(serde::Deserialize)]
        struct PreferencesResult {
            values: std::collections::BTreeMap<String, Value>,
        }
        let result: PreferencesResult = self
            .request_typed(
                "getPreferences",
                json!({
                    "jarPath": path.to_string_lossy(),
                    "sourceId": source_id,
                }),
            )
            .await?;
        Ok(result.values)
    }

    /// Stores one preference value for one Source package.
    ///
    /// # Errors
    ///
    /// Returns a transport or protocol error when the host fails.
    pub async fn set_preference(
        &self,
        path: &Path,
        source_id: &str,
        key: &str,
        value: &Value,
    ) -> Result<(), BridgeError> {
        let _result: Value = self
            .request_typed(
                "setPreference",
                json!({
                    "jarPath": path.to_string_lossy(),
                    "sourceId": source_id,
                    "key": key,
                    "value": value,
                }),
            )
            .await?;
        Ok(())
    }

    async fn request_typed<T: DeserializeOwned>(
        &self,
        method: &str,
        params: Value,
    ) -> Result<T, BridgeError> {
        let response = self.request_with_id(self.next_id(), method, params).await?;
        serde_json::from_value(response)
            .map_err(|error| BridgeError::Protocol(format!("invalid {method} result: {error}")))
    }

    /// Sends a request with a caller-chosen id and waits for its response.
    ///
    /// # Errors
    ///
    /// Returns the bridge's error response, a protocol error, or a disconnection.
    pub async fn request_with_id(
        &self,
        id: u64,
        method: &str,
        params: Value,
    ) -> Result<Value, BridgeError> {
        let frame = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        let mut bytes = serde_json::to_vec(&frame).map_err(|error| {
            BridgeError::Protocol(format!("could not encode JSON-RPC frame: {error}"))
        })?;
        bytes.push(b'\n');
        let writer = self.writer.clone().ok_or(BridgeError::Disconnected)?;
        // One deadline covers writing the frame and waiting for its response.
        let deadline = tokio::time::Instant::now() + self.request_timeout;
        let (sender, receiver) = oneshot::channel();
        let mut sender = Some(sender);
        // A retired id may still have its late response in flight, and that
        // response is indistinguishable from this request's own. Wait until
        // it has been dropped before registering and sending, bounded by
        // this request's deadline.
        let waiter_token = self.next_id();
        loop {
            let mut cleared_receiver: Option<oneshot::Receiver<()>> = None;
            let inserted = {
                let mut state = lock_pending(&self.pending)?;
                if let Some(terminal) = &state.terminal {
                    return Err(terminal.clone());
                }
                if state.waiting.contains_key(&id) {
                    return Err(BridgeError::Protocol(format!(
                        "duplicate request id {id} is already in use"
                    )));
                }
                if state.retired.get(&id).copied().unwrap_or(0) == 0
                    && state.cancel_pending.get(&id).copied().unwrap_or(0) == 0
                {
                    let sender = sender.take().ok_or_else(|| {
                        BridgeError::Protocol("waiter not yet inserted".to_owned())
                    })?;
                    state.waiting.insert(id, (waiter_token, sender));
                    true
                } else {
                    let (cleared_sender, receiver) = oneshot::channel();
                    state
                        .retired_cleared
                        .entry(id)
                        .or_default()
                        .push((waiter_token, cleared_sender));
                    cleared_receiver = Some(receiver);
                    false
                }
            };
            if inserted {
                break;
            }
            // Dropping this future while it waits must release the
            // subscription; the guard removes it unless the wait settled.
            let mut subscription = ClearedWaiterGuard {
                pending: Arc::clone(&self.pending),
                id,
                waiter_token,
                armed: true,
            };
            let cleared_receiver = cleared_receiver
                .as_mut()
                .ok_or_else(|| BridgeError::Protocol("waiter registered".to_owned()))?;
            match tokio::time::timeout_at(deadline, cleared_receiver).await {
                Ok(_) => {
                    subscription.disarm();
                }
                Err(_) => {
                    // The guard removes the subscription on drop as this
                    // returns; no manual removal or disarm here.
                    return Err(BridgeError::Timeout {
                        operation: operation_label(method),
                        timeout: self.request_timeout,
                    });
                }
            }
        }
        let mut guard = RequestGuard {
            pending: Arc::clone(&self.pending),
            writer: Arc::clone(&writer),
            id,
            waiter_token,
            armed: true,
            frame_completed: false,
            write_started: AtomicBool::new(false),
            cancel_write_in_progress: false,
            cancel_write_started: AtomicBool::new(false),
        };
        // A partial frame must poison before the lock frees, so no queued
        // writer appends onto it; `write_bytes` owns that transition.
        match tokio::time::timeout_at(
            deadline,
            write_bytes(
                &writer,
                &self.pending,
                &bytes,
                Some(&guard.write_started),
                None,
                // Interrupted started frame leaves a partial prefix: report
                // Disconnected; the caller returns its own error below.
                BridgeError::Disconnected,
            ),
        )
        .await
        {
            Ok(Ok(())) => {
                guard.frame_completed = true;
            }
            Ok(Err(error)) => {
                guard.disarm();
                return Err(error);
            }
            Err(_) => {
                if !guard.write_started.load(Ordering::SeqCst)
                    && let Ok(mut state) = lock_pending(&self.pending)
                {
                    // Deadline while queued: nothing written, no late
                    // response expected, so the session stays usable.
                    remove_own_waiter(&mut state, id, waiter_token);
                }
                guard.disarm();
                return Err(BridgeError::Timeout {
                    operation: operation_label(method),
                    timeout: self.request_timeout,
                });
            }
        }
        match tokio::time::timeout_at(deadline, receiver).await {
            Ok(Ok(result)) => {
                guard.disarm();
                result
            }
            Ok(Err(_)) => {
                guard.disarm();
                Err(BridgeError::Disconnected)
            }
            Err(_) => {
                // Reserve before writing: blocks same-id reuse until the
                // cancel finishes, so it cannot cancel a reused retry.
                // An abort never resumes here: the guard poisons only if
                // the write started; a queued deadline wrote nothing.
                guard.cancel_write_in_progress = true;
                if let Some(cleared) = reserve_timeout_cancellation(&self.pending, id, waiter_token)
                {
                    for sender in cleared {
                        let _ = sender.send(());
                    }
                    let cancel_outcome = tokio::time::timeout(
                        CANCEL_WRITE_TIMEOUT,
                        self.write_frame(
                            &json!({ "jsonrpc": "2.0", "method": "$/cancelRequest", "params": { "id": id } }),
                            "$/cancelRequest",
                            CANCEL_WRITE_TIMEOUT,
                            Some(&guard.cancel_write_started),
                            Some(id),
                        ),
                    )
                    .await;
                    let wake = match &cancel_outcome {
                        Ok(Ok(())) => true,
                        _ => !guard.cancel_write_started.load(Ordering::SeqCst),
                    };
                    for sender in complete_guard_cancel(&self.pending, id, wake) {
                        let _ = sender.send(());
                    }
                }
                guard.cancel_write_in_progress = false;
                guard.disarm();
                Err(BridgeError::Timeout {
                    operation: operation_label(method),
                    timeout: self.request_timeout,
                })
            }
        }
    }

    fn terminal_error(&self) -> Result<(), BridgeError> {
        let state = lock_pending(&self.pending)?;
        match &state.terminal {
            Some(error) => Err(error.clone()),
            None => Ok(()),
        }
    }

    /// Sends a notification, which never receives a response.
    ///
    /// # Errors
    ///
    /// Returns a transport error if the frame cannot be written.
    async fn notify(&self, method: &str, params: Value) -> Result<(), BridgeError> {
        self.terminal_error()?;
        let frame = json!({ "jsonrpc": "2.0", "method": method, "params": params });
        self.write_frame(&frame, method, self.request_timeout, None, None)
            .await
    }

    /// Ends the session: fails every waiter, closes the transport write side
    /// so the peer sees end of input, stops the reader task, drops both
    /// transport halves, and awaits any child reaping that registers.
    pub async fn close(&mut self) {
        fail_pending(&self.pending, &BridgeError::Disconnected);
        if let Some(writer) = self.writer.take() {
            {
                let mut writer = writer.lock().await;
                let _ = writer.shutdown().await;
            }
            drop(writer);
        }
        if let Some(reader) = self.reader.take() {
            reader.abort();
            let _ = reader.await;
        }
        crate::process::wait_for_reaps().await;
    }

    /// Asks the bridge to cancel an in-flight request.
    pub async fn cancel(&self, id: u64) -> Result<(), BridgeError> {
        self.notify("$/cancelRequest", json!({ "id": id })).await
    }

    async fn write_frame(
        &self,
        frame: &Value,
        operation: &str,
        budget: Duration,
        write_started: Option<&AtomicBool>,
        guard_cancel_id: Option<u64>,
    ) -> Result<(), BridgeError> {
        let mut bytes = serde_json::to_vec(frame).map_err(|error| {
            BridgeError::Protocol(format!("could not encode JSON-RPC frame: {error}"))
        })?;
        bytes.push(b'\n');
        let writer = self.writer.clone().ok_or(BridgeError::Disconnected)?;
        // `write_bytes` records a started write's failure before freeing
        // the lock; a queued deadline wrote nothing and does not poison.
        let failure = BridgeError::Timeout {
            operation: operation_label(operation),
            timeout: budget,
        };
        match tokio::time::timeout(
            budget,
            write_bytes(
                &writer,
                &self.pending,
                &bytes,
                write_started,
                guard_cancel_id,
                failure,
            ),
        )
        .await
        {
            Ok(result) => result,
            Err(_) => Err(BridgeError::Timeout {
                operation: operation_label(operation),
                timeout: budget,
            }),
        }
    }
}

impl Drop for BridgeClient {
    fn drop(&mut self) {
        if let Some(reader) = self.reader.take() {
            reader.abort();
        }
    }
}

fn dispatch(
    message: &Value,
    pending: &Pending,
    sink: Option<&mpsc::Sender<Notification>>,
) -> Result<(), BridgeError> {
    let Some(object) = message.as_object() else {
        return Err(BridgeError::Protocol(
            "bridge frame is not a JSON object".to_owned(),
        ));
    };
    if let Some(id_value) = object.get("id") {
        if id_value.is_null() {
            return Err(id_less_error(object));
        }
        let Some(id) = id_value.as_u64() else {
            return Err(BridgeError::Protocol(format!(
                "bridge response id is not an unsigned integer: {id_value}"
            )));
        };
        if object.contains_key("method") {
            return Err(BridgeError::Protocol(format!(
                "bridge sent a request with id {id} instead of a response"
            )));
        }
        let (retired, cleared, sender) = {
            let mut state = lock_pending(pending)?;
            let (retired, cleared) = drop_one_retired(&mut state, id, true);
            let sender = if retired {
                None
            } else {
                state.waiting.remove(&id).map(|(_, sender)| sender)
            };
            (retired, cleared, sender)
        };
        for sender in cleared {
            let _ = sender.send(());
        }
        if retired {
            tracing::debug!(id, "dropping late response for a timed-out request");
            return Ok(());
        }
        let Some(sender) = sender else {
            tracing::debug!(id, "dropping bridge response with no waiting request");
            return Ok(());
        };
        let result = response_result(object, id);
        let _ = sender.send(result);
        return Ok(());
    }

    if object.contains_key("error") {
        return Err(id_less_error(object));
    }
    let Some(method) = object.get("method").and_then(Value::as_str) else {
        return Err(BridgeError::Protocol(
            "bridge frame has no id, method, result, or error".to_owned(),
        ));
    };
    let notification = Notification {
        method: method.to_owned(),
        params: object.get("params").cloned().unwrap_or(Value::Null),
    };
    tracing::debug!(method = %notification.method, "bridge notification");
    if let Some(sink) = sink
        && let Err(error) = sink.try_send(notification)
    {
        tracing::warn!(error = %error, "dropping bridge notification");
    }
    Ok(())
}

fn id_less_error(object: &serde_json::Map<String, Value>) -> BridgeError {
    match object.get("error") {
        Some(error) => {
            let code = error.get("code").and_then(Value::as_i64);
            let text = error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("unknown bridge error");
            match code {
                Some(code) => BridgeError::Protocol(format!(
                    "bridge reported an error without a request id (code {code}): {text}"
                )),
                None => BridgeError::Protocol(format!(
                    "bridge reported an error without a request id: {text}"
                )),
            }
        }
        None => BridgeError::Protocol("bridge frame has a null id and no error".to_owned()),
    }
}

fn response_result(object: &serde_json::Map<String, Value>, id: u64) -> Result<Value, BridgeError> {
    if let Some(error) = object.get("error") {
        let Some(code) = error.get("code").and_then(Value::as_i64) else {
            return Err(BridgeError::Protocol(
                "bridge error object has no integer code".to_owned(),
            ));
        };
        let Some(text) = error.get("message").and_then(Value::as_str) else {
            return Err(BridgeError::Protocol(
                "bridge error object has no message string".to_owned(),
            ));
        };
        return if code == -32800 {
            Err(BridgeError::Cancelled { id })
        } else if matches!(code, -32700 | -32600 | -32601 | -32602 | -32603) {
            // Standard protocol codes mean the peer itself broke the
            // protocol; the generic -32000 request error stays a rejection.
            Err(BridgeError::Protocol(format!(
                "bridge reported error {code}: {text}"
            )))
        } else {
            Err(BridgeError::Rejected {
                code,
                message: text.to_owned(),
            })
        };
    }
    match object.get("result") {
        Some(result) => Ok(result.clone()),
        None => Err(BridgeError::Protocol(format!(
            "bridge response for request {id} has neither result nor error"
        ))),
    }
}

/// Consumes one expected late response for `id`, if any. Returns true when
/// one was consumed, and removes the oldest order entry for the id with
/// it, so a spent entry can never evict a later re-retirement of the same
/// id.
fn drop_one_retired(
    state: &mut PendingState,
    id: u64,
    reply_consumed: bool,
) -> (bool, Vec<oneshot::Sender<()>>) {
    let Some(count) = state.retired.get_mut(&id).filter(|count| **count > 0) else {
        // Already spent (outstanding entries are never forgotten). No
        // reuse can be pending, so this genuine reply is the cancelled
        // attempt's: mark replied so its queued cancellation is skipped.
        if reply_consumed && state.cancel_pending.get(&id).copied().unwrap_or(0) > 0 {
            *state.retired_replied.entry(id).or_insert(0) += 1;
        }
        return (false, Vec::new());
    };
    *count -= 1;
    if *count == 0 {
        state.retired.remove(&id);
    }
    if let Some(position) = state.retired_order.iter().position(|entry| *entry == id) {
        state.retired_order.remove(position);
    }
    if reply_consumed && state.cancel_pending.get(&id).copied().unwrap_or(0) > 0 {
        *state.retired_replied.entry(id).or_insert(0) += 1;
    }
    let cleared = wake_retired_waiters_if_clear(state, id);
    (true, cleared)
}

/// Brings the order within [`MAX_RETIRED_RESPONSES`], returning senders
/// to wake. Stale entries are dropped; an outstanding one invalidates
/// the session instead of being forgotten and handing its reply to a reuse.
fn evict_excess_retired(state: &mut PendingState) -> Vec<oneshot::Sender<()>> {
    let mut cleared = Vec::new();
    while state.retired_order.len() > MAX_RETIRED_RESPONSES {
        let Some(evicted) = state.retired_order.front().copied() else {
            break;
        };
        if state.retired.get(&evicted).copied().unwrap_or(0) > 0 {
            cleared.extend(invalidate_pending_locked(
                state,
                BridgeError::Protocol(
                    "bridge has too many timed-out requests awaiting late responses".to_owned(),
                ),
            ));
            break;
        }
        state.retired_order.pop_front();
    }
    cleared
}

/// Mirrors [`fail_pending`] for callers holding the lock: record the
/// terminal error, fail waiters, and return reuse senders to wake.
fn invalidate_pending_locked(
    state: &mut PendingState,
    error: BridgeError,
) -> Vec<oneshot::Sender<()>> {
    if state.terminal.is_none() {
        state.terminal = Some(error);
    }
    let Some(terminal) = state.terminal.clone() else {
        return Vec::new();
    };
    for (_, (_, sender)) in state.waiting.drain() {
        let _ = sender.send(Err(terminal.clone()));
    }
    state
        .retired_cleared
        .drain()
        .flat_map(|(_, waiters)| waiters.into_iter().map(|(_, sender)| sender))
        .collect()
}

/// Drains the reuse waiters for `id` when nothing for the id is outstanding
/// any more (no expected late response and no unwritten cancellation).
fn wake_retired_waiters_if_clear(state: &mut PendingState, id: u64) -> Vec<oneshot::Sender<()>> {
    if state.retired.get(&id).copied().unwrap_or(0) > 0
        || state.cancel_pending.get(&id).copied().unwrap_or(0) > 0
    {
        return Vec::new();
    }
    state
        .retired_cleared
        .remove(&id)
        .map(|waiters| waiters.into_iter().map(|(_, sender)| sender).collect())
        .unwrap_or_default()
}

/// Reserves the timeout cancellation under the lock before it is written:
/// if the attempt still owns its waiter, retire the id and block reuse
/// until the cancel finishes, returning bound-exceeded wakeups. If the
/// waiter is already gone, nothing is outstanding: reserve nothing.
fn reserve_timeout_cancellation(
    pending: &Pending,
    id: u64,
    waiter_token: u64,
) -> Option<Vec<oneshot::Sender<()>>> {
    let mut state = match pending.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    if !remove_own_waiter(&mut state, id, waiter_token) {
        return None;
    }
    *state.retired.entry(id).or_insert(0) += 1;
    state.retired_order.push_back(id);
    state.retired_replied.remove(&id);
    *state.cancel_pending.entry(id).or_insert(0) += 1;
    Some(evict_excess_retired(&mut state))
}

/// Marks one guard-drop cancellation write for `id` as finished and, when
/// `wake` and nothing else is outstanding, returns the reuse waiters to
/// wake. Failed writes pass `false` so the terminal error wakes waiters
/// only after it has been recorded.
fn complete_guard_cancel(pending: &Pending, id: u64, wake: bool) -> Vec<oneshot::Sender<()>> {
    let mut state = match pending.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    if let Some(count) = state.cancel_pending.get_mut(&id) {
        *count = count.saturating_sub(1);
        if *count == 0 {
            state.cancel_pending.remove(&id);
        }
    }
    // Consume only this attempt's marker: decrementing one count keeps
    // completing one cancellation from erasing markers other attempts
    // still rely on, instead of assuming at most one is ever outstanding.
    if let Some(count) = state.retired_replied.get_mut(&id) {
        *count = count.saturating_sub(1);
        if *count == 0 {
            state.retired_replied.remove(&id);
        }
    }
    if wake {
        wake_retired_waiters_if_clear(&mut state, id)
    } else {
        Vec::new()
    }
}

/// Removes the waiter for `id` only when it is the one registered with
/// `token`. Returns false when the waiter is already gone or belongs to a
/// newer request that reused the id, leaving that waiter registered.
fn remove_own_waiter(state: &mut PendingState, id: u64, token: u64) -> bool {
    match state.waiting.get(&id) {
        Some((registered, _)) if *registered == token => {
            state.waiting.remove(&id);
            true
        }
        _ => false,
    }
}

fn remove_cleared_waiter(state: &mut PendingState, id: u64, token: u64) {
    let Some(waiters) = state.retired_cleared.get_mut(&id) else {
        return;
    };
    waiters.retain(|(registered, _)| *registered != token);
    if waiters.is_empty() {
        state.retired_cleared.remove(&id);
    }
}

/// Holds one reuse subscription in `retired_cleared` for the duration of a
/// single wait. Dropping the waiting future drops this guard and removes
/// the subscription, instead of leaking it until the id clears.
struct ClearedWaiterGuard {
    pending: Pending,
    id: u64,
    waiter_token: u64,
    armed: bool,
}

impl ClearedWaiterGuard {
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for ClearedWaiterGuard {
    fn drop(&mut self) {
        if self.armed {
            let mut state = match self.pending.lock() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
            remove_cleared_waiter(&mut state, self.id, self.waiter_token);
        }
    }
}

fn lock_pending(pending: &Pending) -> Result<PendingGuard<'_>, BridgeError> {
    pending
        .lock()
        .map_err(|_| BridgeError::State("pending request state poisoned".to_owned()))
}

fn write_failure(error: &std::io::Error) -> BridgeError {
    tracing::debug!(%error, "could not write a bridge frame");
    BridgeError::Disconnected
}

fn fail_pending(pending: &Pending, error: &BridgeError) {
    let mut state = match pending.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    if state.terminal.is_none() {
        state.terminal = Some(error.clone());
    }
    if let Some(terminal) = state.terminal.clone() {
        for (_, (_, sender)) in state.waiting.drain() {
            let _ = sender.send(Err(terminal.clone()));
        }
        // Reuse attempts waiting for a retired id to clear must wake too:
        // their wait loop rechecks the terminal error and returns it.
        for (_, waiters) in state.retired_cleared.drain() {
            for (_, sender) in waiters {
                let _ = sender.send(());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{future::Future, pin::Pin, task::Poll};

    use super::*;

    /// Three-byte prefix then fail, unless preset to capture writes in full.
    struct PrefixThenFailWriter {
        captured: Arc<std::sync::Mutex<Vec<u8>>>,
        failed: bool,
    }

    impl AsyncWrite for PrefixThenFailWriter {
        fn poll_write(
            self: Pin<&mut Self>,
            _context: &mut std::task::Context<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            let this = self.get_mut();
            let mut captured = this.captured.lock().expect("capture state poisoned");
            if !this.failed {
                this.failed = true;
                captured.extend_from_slice(&buf[..3.min(buf.len())]);
                return Poll::Ready(Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "injected write failure",
                )));
            }
            captured.extend_from_slice(buf);
            Poll::Ready(Ok(buf.len()))
        }

        fn poll_flush(
            self: Pin<&mut Self>,
            _context: &mut std::task::Context<'_>,
        ) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(
            self: Pin<&mut Self>,
            _context: &mut std::task::Context<'_>,
        ) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    fn empty_pending() -> Pending {
        Arc::new(std::sync::Mutex::new(PendingState {
            waiting: HashMap::new(),
            retired: HashMap::new(),
            cancel_pending: HashMap::new(),
            retired_replied: HashMap::new(),
            retired_order: VecDeque::new(),
            retired_cleared: HashMap::new(),
            terminal: None,
        }))
    }

    /// Accepts a three-byte prefix, then stays pending until dropped.
    struct StallingWriter {
        captured: Arc<std::sync::Mutex<Vec<u8>>>,
        stalled: bool,
    }

    impl AsyncWrite for StallingWriter {
        fn poll_write(
            self: Pin<&mut Self>,
            _context: &mut std::task::Context<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            let this = self.get_mut();
            let mut captured = this.captured.lock().expect("capture state poisoned");
            if !this.stalled {
                this.stalled = true;
                captured.extend_from_slice(&buf[..3.min(buf.len())]);
                return Poll::Pending;
            }
            captured.extend_from_slice(buf);
            Poll::Ready(Ok(buf.len()))
        }

        fn poll_flush(
            self: Pin<&mut Self>,
            _context: &mut std::task::Context<'_>,
        ) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(
            self: Pin<&mut Self>,
            _context: &mut std::task::Context<'_>,
        ) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    fn writer_of<W>(writer: W) -> ClientWriter
    where
        W: AsyncWrite + Send + Unpin + 'static,
    {
        Arc::new(Mutex::new(
            Box::new(writer) as Box<dyn AsyncWrite + Send + Unpin>
        ))
    }

    async fn write_bridge_line<W>(write: &mut W, frame: Value)
    where
        W: AsyncWrite + Unpin,
    {
        let mut bytes = serde_json::to_vec(&frame).expect("serialize bridge frame");
        bytes.push(b'\n');
        write.write_all(&bytes).await.expect("bridge frame written");
        write.flush().await.expect("bridge frame flushed");
    }

    #[tokio::test]
    async fn dropping_a_retry_waiting_for_a_retired_id_releases_its_subscription() {
        let (client_side, _bridge_side) = tokio::io::duplex(64 * 1024);
        let transport: BoxedTransport = Box::new(client_side) as BoxedTransport;
        let client = Arc::new(BridgeClient::with_request_timeout(
            transport,
            None,
            Duration::from_secs(30),
        ));
        {
            let mut state = client.pending.lock().expect("pending state poisoned");
            state.retired.insert(77, 1);
            state.retired_order.push_back(77);
        }

        for _ in 0..3 {
            let (armed_tx, armed_rx) = oneshot::channel();
            let retry_client = Arc::clone(&client);
            let retry = tokio::spawn(async move {
                let _ = armed_tx.send(());
                retry_client
                    .request_with_id(77, "slow.request", json!({}))
                    .await
            });
            armed_rx.await.expect("retry armed its wait");
            // Abort only once the subscription is observably registered, so
            // the abort cannot land before the wait starts and pass vacuously.
            let mut polls = 0;
            loop {
                let registered = {
                    let state = client.pending.lock().expect("pending state poisoned");
                    state
                        .retired_cleared
                        .get(&77)
                        .is_some_and(|waiters| !waiters.is_empty())
                };
                if registered {
                    break;
                }
                polls += 1;
                assert!(polls <= 1000, "retry never registered its subscription");
                tokio::task::yield_now().await;
            }

            retry.abort();
            let _ = retry.await;

            let state = client.pending.lock().expect("pending state poisoned");
            assert!(
                state
                    .retired_cleared
                    .get(&77)
                    .is_none_or(|waiters| waiters.is_empty()),
                "dropped retry left a retirement subscription behind: {:?}",
                state.retired_cleared.get(&77).map(Vec::len)
            );
        }
    }

    #[tokio::test]
    async fn a_queued_writer_never_appends_after_a_failed_prefix_write() {
        let captured = Arc::new(std::sync::Mutex::new(Vec::new()));
        let writer = writer_of(PrefixThenFailWriter {
            captured: Arc::clone(&captured),
            failed: false,
        });
        let pending = empty_pending();
        // One poll each against the held lock: a pending poll proves FIFO
        // enqueue order, so the failing writer is ahead. No spawn/yield races.
        let held = writer.lock().await;
        let waker = std::task::Waker::noop();
        let mut context = std::task::Context::from_waker(waker);
        let mut first = Box::pin(write_bytes(
            &writer,
            &pending,
            b"abcdef\n",
            None,
            None,
            BridgeError::Disconnected,
        ));
        assert!(
            first.as_mut().poll(&mut context).is_pending(),
            "first writer did not queue on the held lock"
        );
        let mut second = Box::pin(write_bytes(
            &writer,
            &pending,
            b"SECOND\n",
            None,
            None,
            BridgeError::Disconnected,
        ));
        assert!(
            second.as_mut().poll(&mut context).is_pending(),
            "second writer did not queue behind the first"
        );

        drop(held);

        let first_error = first.await.expect_err("prefix write fails");
        let second_error = second
            .await
            .expect_err("queued writer must fail instead of appending to the prefix");
        assert_eq!(
            captured.lock().expect("capture state poisoned").as_slice(),
            b"abc",
            "only the failed prefix may reach the stream"
        );
        let state = pending.lock().expect("pending state poisoned");
        assert!(
            state.terminal.is_some(),
            "failed prefix left no terminal state: first: {first_error}, second: {second_error}"
        );
    }

    #[tokio::test]
    async fn a_successful_write_releases_the_lock_without_poisoning() {
        let captured = Arc::new(std::sync::Mutex::new(Vec::new()));
        let writer = writer_of(PrefixThenFailWriter {
            captured: Arc::clone(&captured),
            failed: true,
        });
        let pending = empty_pending();

        write_bytes(
            &writer,
            &pending,
            b"first\n",
            None,
            None,
            BridgeError::Disconnected,
        )
        .await
        .expect("first write succeeds");
        write_bytes(
            &writer,
            &pending,
            b"second\n",
            None,
            None,
            BridgeError::Disconnected,
        )
        .await
        .expect("second write succeeds after a clean first write");

        assert_eq!(
            captured.lock().expect("capture state poisoned").as_slice(),
            b"first\nsecond\n"
        );
        let state = pending.lock().expect("pending state poisoned");
        assert!(
            state.terminal.is_none(),
            "clean writes poisoned the session"
        );
    }

    #[tokio::test]
    async fn dropping_a_write_future_mid_frame_poisons_before_a_queued_writer_runs() {
        let captured = Arc::new(std::sync::Mutex::new(Vec::new()));
        let writer = writer_of(StallingWriter {
            captured: Arc::clone(&captured),
            stalled: false,
        });
        let pending = empty_pending();
        let waker = std::task::Waker::noop();
        let mut context = std::task::Context::from_waker(waker);

        // First poll parks mid-frame: only `WriteFinishGuard` protects
        // this path (a bare write future has no `RequestGuard`).
        let mut first = Box::pin(write_bytes(
            &writer,
            &pending,
            b"abcdef\n",
            None,
            None,
            BridgeError::Disconnected,
        ));
        assert!(
            first.as_mut().poll(&mut context).is_pending(),
            "first writer did not park mid-frame"
        );
        assert_eq!(
            captured.lock().expect("capture state poisoned").as_slice(),
            b"abc",
            "prefix was not accepted before the drop"
        );

        let mut second = Box::pin(write_bytes(
            &writer,
            &pending,
            b"SECOND\n",
            None,
            None,
            BridgeError::Disconnected,
        ));
        assert!(
            second.as_mut().poll(&mut context).is_pending(),
            "second writer did not queue behind the first"
        );

        // Dropping mid-frame must record terminal failure before lock frees.
        drop(first);
        let second_error = second
            .await
            .expect_err("queued writer must fail instead of appending to the prefix");
        assert_eq!(
            captured.lock().expect("capture state poisoned").as_slice(),
            b"abc",
            "queued writer appended to the dropped frame's prefix"
        );
        let state = pending.lock().expect("pending state poisoned");
        assert!(
            matches!(state.terminal.as_ref(), Some(BridgeError::Disconnected)),
            "dropped mid-frame write left no terminal state: {second_error}"
        );
    }

    #[tokio::test]
    async fn aborting_with_a_queued_timeout_cancel_releases_the_reservation_without_poisoning() {
        use tokio::io::{AsyncBufReadExt, BufReader};

        let (client_side, bridge_side) = tokio::io::duplex(64 * 1024);
        let transport: BoxedTransport = Box::new(client_side) as BoxedTransport;
        let client = Arc::new(BridgeClient::with_request_timeout(
            transport,
            None,
            Duration::from_secs(2),
        ));
        let (bridge_read, mut bridge_write) = tokio::io::split(bridge_side);
        let mut lines = BufReader::new(bridge_read).lines();

        let first_client = Arc::clone(&client);
        let first = tokio::spawn(async move {
            first_client
                .request_with_id(42, "slow.request", json!({}))
                .await
        });
        let frame = tokio::time::timeout(Duration::from_secs(10), lines.next_line())
            .await
            .expect("request 42 first frame settled instead of hanging")
            .expect("request 42 first frame read")
            .expect("request 42 first frame present");
        assert_eq!(
            serde_json::from_str::<Value>(&frame).expect("first frame json")["id"],
            json!(42)
        );

        // Hold the lock so the timeout cancel queues behind this test.
        let held_writer = client.writer.clone().expect("writer present");
        let held = held_writer.lock().await;

        // Bounded poll for the reservation after the request deadline
        // fires and the cancel write queues on the held lock.
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            let reserved = {
                let state = client.pending.lock().expect("pending state poisoned");
                state.cancel_pending.get(&42).copied().unwrap_or(0) == 1
            };
            if reserved {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timeout cancellation was never reserved"
            );
            tokio::task::yield_now().await;
        }

        first.abort();
        let join_error = first
            .await
            .expect_err("aborted request does not settle with a result");
        assert!(join_error.is_cancelled(), "error: {join_error}");

        {
            let state = client.pending.lock().expect("pending state poisoned");
            assert!(
                state.terminal.is_none(),
                "queued-cancel abort poisoned the session"
            );
            assert_eq!(
                state.cancel_pending.get(&42).copied().unwrap_or(0),
                0,
                "cancellation reservation leaked"
            );
            assert_eq!(
                state.retired.get(&42).copied().unwrap_or(0),
                1,
                "retired reply quarantine was cleared"
            );
        }
        drop(held);

        // Late response wakes the reuse, which sends its own frame.
        let reuse_client = Arc::clone(&client);
        let reuse = tokio::spawn(async move {
            reuse_client
                .request_with_id(42, "slow.request", json!({}))
                .await
        });
        write_bridge_line(
            &mut bridge_write,
            json!({"jsonrpc": "2.0", "id": 42, "result": {"attempt": 1}}),
        )
        .await;
        let frame = tokio::time::timeout(Duration::from_secs(10), lines.next_line())
            .await
            .expect("reuse frame settled instead of hanging")
            .expect("reuse frame read")
            .expect("reuse frame present");
        let sent: Value = serde_json::from_str(&frame).expect("reuse frame json");
        assert_eq!(
            sent["method"],
            json!("slow.request"),
            "a cancellation preceded the reuse frame: {sent}"
        );
        assert_eq!(sent["id"], json!(42));
        write_bridge_line(
            &mut bridge_write,
            json!({"jsonrpc": "2.0", "id": 42, "result": {"attempt": 2}}),
        )
        .await;
        let result = tokio::time::timeout(Duration::from_secs(10), reuse)
            .await
            .expect("reuse settled instead of hanging")
            .expect("reuse task finishes")
            .expect("reuse succeeds with its own response");
        assert_eq!(result, json!({"attempt": 2}));
    }
}
