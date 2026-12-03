// SPDX-License-Identifier: GPL-3.0-or-later

//! A small fake responder for source and verification RPCs over a byte transport.

use std::sync::Arc;

use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, duplex},
    sync::mpsc,
};
use zxcp_bridge::{BoxedTransport, SpawnTransport};

/// One canned answer from the fake bridge.
#[derive(Clone)]
pub enum Reply {
    /// A JSON-RPC result.
    Result(Value),
    /// A JSON-RPC error with the given code and message.
    Error { code: i64, message: String },
}

/// Chooses an answer from a request, or returns `None` to leave it unanswered.
pub type ReplyHandler = Arc<dyn Fn(&str, &Value) -> Option<Reply> + Send + Sync>;

/// Builds a transport that answers `initialize` and delegates other methods to `handler`.
pub fn responding_with(
    handler: ReplyHandler,
    requests: Option<mpsc::UnboundedSender<Value>>,
) -> SpawnTransport {
    Box::new(move || {
        let handler = Arc::clone(&handler);
        let requests = requests.clone();
        let (client_side, bridge_side) = duplex(64 * 1024);
        tokio::spawn(async move {
            let (read, mut write) = tokio::io::split(bridge_side);
            let mut lines = BufReader::new(read).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let Ok(message) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                if message.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
                    continue;
                }
                if let Some(sender) = &requests {
                    let _ = sender.send(message.clone());
                }
                let Some(id) = message.get("id").cloned() else {
                    continue;
                };
                let method = message
                    .get("method")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let reply = if method == "initialize" {
                    handler(method, &message).unwrap_or(Reply::Result(json!({
                        "protocolVersion": 1,
                        "bridgeVersion": "0.1.0",
                        "extensionLibVersions": [6],
                    })))
                } else {
                    let Some(reply) = handler(method, &message) else {
                        continue;
                    };
                    reply
                };
                let frame = match reply {
                    Reply::Result(result) => {
                        json!({"jsonrpc": "2.0", "id": id, "result": result})
                    }
                    Reply::Error { code, message } => json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": {"code": code, "message": message},
                    }),
                };
                let mut bytes = serde_json::to_vec(&frame).expect("serialize response");
                bytes.push(b'\n');
                let _ = write.write_all(&bytes).await;
                let _ = write.flush().await;
            }
        });
        Box::pin(async move { Ok(Box::new(client_side) as BoxedTransport) })
    })
}

/// Builds a transport that answers each listed method with a fixed reply.
pub fn responding_factory(
    responses: Vec<(&'static str, Reply)>,
    requests: Option<mpsc::UnboundedSender<Value>>,
) -> SpawnTransport {
    responding_with(
        Arc::new(move |method, _message| {
            responses
                .iter()
                .rev()
                .find(|(name, _)| *name == method)
                .map(|(_, reply)| reply.clone())
        }),
        requests,
    )
}
