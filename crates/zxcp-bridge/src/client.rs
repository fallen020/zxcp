// SPDX-License-Identifier: GPL-3.0-or-later

//! The strict JSON-RPC 2.0 subset spoken with the JVM bridge.

use std::{
    collections::HashMap,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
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
    source::{MangasPage, Page, PageList, SearchFilter, SeriesUpdate, SourceInfo},
};

/// Page list wire form. Older bridges return a bare array. Newer bridges
/// return an object carrying pages and headers.
#[derive(Deserialize)]
#[serde(untagged)]
enum PageListWire {
    WithHeaders(PageList),
    Pages(Vec<Page>),
}

type Pending = Arc<std::sync::Mutex<HashMap<u64, oneshot::Sender<Result<Value, BridgeError>>>>>;
type PendingGuard<'a> =
    std::sync::MutexGuard<'a, HashMap<u64, oneshot::Sender<Result<Value, BridgeError>>>>;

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
    writer: Mutex<Box<dyn AsyncWrite + Send + Unpin>>,
    reader: JoinHandle<Result<(), BridgeError>>,
}

impl BridgeClient {
    /// Creates a client on top of a transport, forwarding notifications to `sink` when given.
    #[must_use]
    pub fn new(transport: BoxedTransport, sink: Option<mpsc::Sender<Notification>>) -> Self {
        let (read, write) = tokio::io::split(transport);
        let pending: Pending = Arc::new(std::sync::Mutex::new(HashMap::new()));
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
            writer: Mutex::new(Box::new(write) as Box<dyn AsyncWrite + Send + Unpin>),
            reader,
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
    ///
    /// # Errors
    ///
    /// Returns a transport or protocol error when the host cannot load the Extension.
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

    /// Requests the first page of popular Series from one Source.
    ///
    /// # Errors
    ///
    /// Returns a transport or protocol error when the Source fails.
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

    /// Requests the first page of latest updates from one Source.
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
    ///
    /// # Errors
    ///
    /// Returns a transport or protocol error when the Source fails.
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
    ///
    /// # Errors
    ///
    /// Returns a transport or protocol error when the Source fails.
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

    /// Requests the Pages of one Chapter.
    ///
    /// # Errors
    ///
    /// Returns a transport or protocol error when the Source fails.
    pub async fn get_page_list(
        &self,
        path: &Path,
        source_id: &str,
        url: &str,
    ) -> Result<Vec<Page>, BridgeError> {
        Ok(self
            .get_page_list_with_headers(path, source_id, url)
            .await?
            .pages)
    }

    /// Requests the Pages of one Chapter with the source request headers.
    ///
    /// Bridges that return a bare page array yield empty headers.
    ///
    /// # Errors
    ///
    /// Returns a transport or protocol error when the Source fails.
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
        let (sender, receiver) = oneshot::channel();
        lock_pending(&self.pending)?.insert(id, sender);
        let frame = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        if let Err(error) = self.write_frame(&frame).await {
            if let Ok(mut pending) = lock_pending(&self.pending) {
                pending.remove(&id);
            }
            return Err(error);
        }
        match receiver.await {
            Ok(result) => result,
            Err(_) => Err(BridgeError::Disconnected),
        }
    }

    /// Sends a notification, which never receives a response.
    ///
    /// # Errors
    ///
    /// Returns a transport error if the frame cannot be written.
    pub async fn notify(&self, method: &str, params: Value) -> Result<(), BridgeError> {
        let frame = json!({ "jsonrpc": "2.0", "method": method, "params": params });
        self.write_frame(&frame).await
    }

    /// Asks the bridge to cancel an in-flight request.
    ///
    /// # Errors
    ///
    /// Returns a transport error if the notification cannot be written.
    pub async fn cancel(&self, id: u64) -> Result<(), BridgeError> {
        self.notify("$/cancelRequest", json!({ "id": id })).await
    }

    async fn write_frame(&self, frame: &Value) -> Result<(), BridgeError> {
        let mut bytes = serde_json::to_vec(frame).map_err(|error| {
            BridgeError::Protocol(format!("could not encode JSON-RPC frame: {error}"))
        })?;
        bytes.push(b'\n');
        let mut writer = self.writer.lock().await;
        writer
            .write_all(&bytes)
            .await
            .map_err(|error| write_failure(&error))?;
        writer.flush().await.map_err(|error| write_failure(&error))
    }
}

impl Drop for BridgeClient {
    fn drop(&mut self) {
        self.reader.abort();
    }
}

fn dispatch(
    message: &Value,
    pending: &Pending,
    sink: Option<&mpsc::Sender<Notification>>,
) -> Result<(), BridgeError> {
    let has_id = message.get("id").is_some();
    if has_id {
        let Some(id) = message.get("id").and_then(Value::as_u64) else {
            return Ok(());
        };
        let sender = lock_pending(pending)?.remove(&id);
        let Some(sender) = sender else {
            return Ok(());
        };
        let result = if let Some(error) = message.get("error") {
            let code = error.get("code").and_then(Value::as_i64).unwrap_or(0);
            let text = error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("unknown bridge error");
            if code == -32800 {
                Err(BridgeError::Cancelled { id })
            } else {
                Err(BridgeError::Rejected {
                    code,
                    message: text.to_owned(),
                })
            }
        } else {
            Ok(message.get("result").cloned().unwrap_or(Value::Null))
        };
        let _ = sender.send(result);
        return Ok(());
    }

    let Some(method) = message.get("method").and_then(Value::as_str) else {
        return Ok(());
    };
    let notification = Notification {
        method: method.to_owned(),
        params: message.get("params").cloned().unwrap_or(Value::Null),
    };
    tracing::debug!(method = %notification.method, "bridge notification");
    if let Some(sink) = sink
        && let Err(error) = sink.try_send(notification)
    {
        tracing::warn!(error = %error, "dropping bridge notification");
    }
    Ok(())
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
    let mut pending = match pending.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    for (_, sender) in pending.drain() {
        let _ = sender.send(Err(error.clone()));
    }
}
