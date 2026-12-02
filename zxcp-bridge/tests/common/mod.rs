// SPDX-License-Identifier: GPL-3.0-or-later

//! A fake JSON-RPC bridge that speaks the protocol over a byte stream, with no JVM involved.

use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
};

use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, duplex},
    sync::mpsc,
};
use zxcp_bridge::{BoxedTransport, MAX_FRAME_BYTES, SpawnTransport};

/// How one fake bridge instance should behave.
#[derive(Debug, Clone)]
pub enum Behavior {
    /// Answer `initialize`, optionally sending notifications first.
    Handshake {
        /// Protocol Version reported back to the client.
        protocol_version: u32,
        /// Bridge version reported back to the client.
        bridge_version: String,
        /// Extension Library Versions reported back to the client.
        extension_lib_versions: Vec<u32>,
        /// Whether to send progress and log notifications before the response.
        notify: bool,
        /// Receives every request frame for assertions.
        requests: Option<mpsc::UnboundedSender<Value>>,
    },
    /// Answer `initialize` with a JSON-RPC error response.
    RejectHandshake {
        /// The JSON-RPC error code to report.
        code: i64,
        /// The JSON-RPC error message to report.
        message: String,
    },
    /// Wait for `$/cancelRequest` before answering an in-flight request.
    CancellableRequest {
        /// Receives the id of the request that started.
        requests: mpsc::UnboundedSender<u64>,
    },
    /// Answer `verifyJar` with the given signer digests.
    VerifyJar {
        /// SHA-256 digests returned for the requested JAR.
        digests: Vec<String>,
        /// Receives every request frame for assertions.
        requests: Option<mpsc::UnboundedSender<Value>>,
    },
    /// Answer `verifyJar` with a result that has no digest array.
    VerifyJarMalformed,
    /// Write one frame larger than the cap and close.
    OversizedFrame,
    /// Close without writing anything.
    Crash,
}

impl Behavior {
    /// A healthy bridge advertising the current protocol and the 1.6 library version.
    pub fn healthy() -> Self {
        Self::Handshake {
            protocol_version: 1,
            bridge_version: "0.1.0".to_owned(),
            extension_lib_versions: vec![6],
            notify: false,
            requests: None,
        }
    }

    /// A handshake reply with the given protocol and Extension Library Versions.
    pub fn handshake(protocol_version: u32, extension_lib_versions: Vec<u32>) -> Self {
        Self::Handshake {
            protocol_version,
            bridge_version: "0.1.0".to_owned(),
            extension_lib_versions,
            notify: false,
            requests: None,
        }
    }
}

/// Builds a factory that serves the given behaviors in order, repeating the last one afterwards.
pub fn factory(behaviors: Vec<Behavior>) -> SpawnTransport {
    let remaining = Arc::new(Mutex::new(VecDeque::from(behaviors)));
    Box::new(move || {
        let behavior = remaining
            .lock()
            .expect("fake bridge state poisoned")
            .pop_front()
            .unwrap_or_else(Behavior::healthy);
        let (client_side, bridge_side) = duplex(256 * 1024);
        tokio::spawn(serve(Box::new(bridge_side), behavior));
        Box::pin(async move { Ok(Box::new(client_side) as BoxedTransport) })
    })
}

async fn send<W>(writer: &mut W, frame: &Value)
where
    W: AsyncWriteExt + Unpin,
{
    let mut bytes = serde_json::to_vec(frame).expect("serialize fake frame");
    bytes.push(b'\n');
    let _ = writer.write_all(&bytes).await;
    let _ = writer.flush().await;
}

fn handshake_result(
    protocol_version: u32,
    bridge_version: &str,
    extension_lib_versions: &[u32],
) -> Value {
    json!({
        "jsonrpc": "2.0",
        "result": {
            "protocolVersion": protocol_version,
            "bridgeVersion": bridge_version,
            "extensionLibVersions": extension_lib_versions,
        },
    })
}

async fn serve(transport: BoxedTransport, behavior: Behavior) {
    let (read, mut write) = tokio::io::split(transport);
    let mut lines = BufReader::new(read).lines();
    match behavior {
        Behavior::OversizedFrame => {
            let _ = write.write_all(&vec![b'x'; MAX_FRAME_BYTES + 1]).await;
        }
        Behavior::Crash => {}
        Behavior::RejectHandshake { code, message } => {
            while let Ok(Some(line)) = lines.next_line().await {
                let Ok(request) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                if request.get("method").and_then(Value::as_str) == Some("initialize") {
                    let id = request.get("id").cloned().unwrap_or(Value::Null);
                    send(
                        &mut write,
                        &json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "error": {"code": code, "message": message},
                        }),
                    )
                    .await;
                }
            }
        }
        Behavior::Handshake {
            protocol_version,
            bridge_version,
            extension_lib_versions,
            notify,
            requests,
        } => {
            while let Ok(Some(line)) = lines.next_line().await {
                let Ok(message) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                if let Some(sender) = &requests {
                    let _ = sender.send(message.clone());
                }
                if message.get("method").and_then(Value::as_str) == Some("initialize") {
                    if notify {
                        send(
                            &mut write,
                            &json!({"jsonrpc": "2.0", "method": "progress", "params": {"percent": 50}}),
                        )
                        .await;
                        send(
                            &mut write,
                            &json!({"jsonrpc": "2.0", "method": "log", "params": {"level": "info"}}),
                        )
                        .await;
                    }
                    let mut response = handshake_result(
                        protocol_version,
                        &bridge_version,
                        &extension_lib_versions,
                    );
                    if let Some(id) = message.get("id") {
                        response
                            .as_object_mut()
                            .expect("response object")
                            .insert("id".to_owned(), id.clone());
                    }
                    send(&mut write, &response).await;
                }
            }
        }
        Behavior::VerifyJar { digests, requests } => {
            while let Ok(Some(line)) = lines.next_line().await {
                let Ok(message) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                if let Some(sender) = &requests {
                    let _ = sender.send(message.clone());
                }
                let Some(id) = message.get("id").cloned() else {
                    continue;
                };
                let result = match message.get("method").and_then(Value::as_str) {
                    Some("initialize") => handshake_result(1, "0.1.0", &[6]),
                    Some("verifyJar") => json!({"result": {"signerDigests": digests}}),
                    _ => continue,
                };
                let mut response = result;
                response
                    .as_object_mut()
                    .expect("response object")
                    .insert("id".to_owned(), id);
                send(&mut write, &response).await;
            }
        }
        Behavior::VerifyJarMalformed => {
            while let Ok(Some(line)) = lines.next_line().await {
                let Ok(message) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                let Some(id) = message.get("id").cloned() else {
                    continue;
                };
                let result = match message.get("method").and_then(Value::as_str) {
                    Some("initialize") => handshake_result(1, "0.1.0", &[6]),
                    Some("verifyJar") => json!({"result": {"signers": []}}),
                    _ => continue,
                };
                let mut response = result;
                response
                    .as_object_mut()
                    .expect("response object")
                    .insert("id".to_owned(), id);
                send(&mut write, &response).await;
            }
        }
        Behavior::CancellableRequest { requests } => {
            while let Ok(Some(line)) = lines.next_line().await {
                let Ok(message) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                if message.get("method").and_then(Value::as_str) == Some("initialize") {
                    let mut response = handshake_result(1, "0.1.0", &[6]);
                    if let Some(id) = message.get("id") {
                        response
                            .as_object_mut()
                            .expect("response object")
                            .insert("id".to_owned(), id.clone());
                    }
                    send(&mut write, &response).await;
                    continue;
                }
                if message.get("method").and_then(Value::as_str) == Some("slow.request") {
                    let Some(id) = message.get("id").and_then(Value::as_u64) else {
                        continue;
                    };
                    let _ = requests.send(id);
                    while let Ok(Some(next)) = lines.next_line().await {
                        let Ok(notification) = serde_json::from_str::<Value>(&next) else {
                            continue;
                        };
                        let cancelled = notification.get("method").and_then(Value::as_str)
                            == Some("$/cancelRequest")
                            && notification
                                .get("params")
                                .and_then(|params| params.get("id"))
                                .and_then(Value::as_u64)
                                == Some(id);
                        if cancelled {
                            send(
                                &mut write,
                                &json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "error": {"code": -32800, "message": "Request cancelled"},
                                }),
                            )
                            .await;
                            break;
                        }
                    }
                }
            }
        }
    }
}
