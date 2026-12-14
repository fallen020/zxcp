// SPDX-License-Identifier: GPL-3.0-or-later

//! Handshake, notifications, cancellation, and recovery over a fake bridge.

mod common;

use common::{Behavior, factory};
use std::{
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll},
};

use serde_json::{Value, json};
use tokio::{
    io::{
        AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader, DuplexStream, ReadBuf,
        duplex,
    },
    sync::{mpsc, oneshot},
};
use zxcp_bridge::{
    BRIDGE_REQUEST_TIMEOUT, BoxedTransport, BridgeClient, BridgeError, BridgeSession,
};

#[tokio::test]
async fn initialize_sends_the_zxcp_protocol_version() {
    let (requests, mut received) = mpsc::unbounded_channel();
    let mut session = BridgeSession::new(factory(vec![Behavior::Handshake {
        protocol_version: 1,
        bridge_version: "0.4.2".to_owned(),
        extension_lib_versions: vec![6],
        notify: false,
        requests: Some(requests),
    }]));

    let (_client, handshake) = session.connect().await.expect("handshake succeeds");
    let request = received.recv().await.expect("initialize was sent");

    assert_eq!(request["method"], json!("initialize"));
    assert_eq!(request["params"]["protocolVersion"], json!(1));
    assert_eq!(handshake.bridge_version, "0.4.2");
    assert_eq!(handshake.extension_lib_versions, vec![6]);
}

#[tokio::test]
async fn initialize_without_a_library_version_succeeds() {
    let (requests, mut received) = mpsc::unbounded_channel();
    let mut make_transport = factory(vec![Behavior::Handshake {
        protocol_version: 1,
        bridge_version: "0.4.2".to_owned(),
        extension_lib_versions: vec![6],
        notify: false,
        requests: Some(requests),
    }]);
    let transport = make_transport().await.expect("transport spawns");
    let mut client = BridgeClient::new(transport, None);

    let handshake = client.initialize().await.expect("initialize succeeds");

    assert_eq!(handshake.bridge_version, "0.4.2");
    assert_eq!(handshake.extension_lib_versions, vec![6]);
    let request = received.recv().await.expect("initialize was sent");
    assert_eq!(request["method"], json!("initialize"));
    assert!(request["params"]["extensionLib"].is_null());
}

#[tokio::test]
async fn protocol_version_mismatch_fails_the_handshake() {
    let mut session = BridgeSession::new(factory(vec![Behavior::handshake(99, vec![6])]));

    let error = session.connect().await.err().expect("mismatch is rejected");

    assert!(
        matches!(&error, BridgeError::Handshake(message) if message.contains("protocol version mismatch"))
    );
}

#[tokio::test]
async fn bridge_reported_handshake_error_does_not_consume_a_restart() {
    let mut session = BridgeSession::new(factory(vec![Behavior::RejectHandshake {
        code: -32000,
        message: "incompatible bridge".to_owned(),
    }]));

    let error = session
        .connect()
        .await
        .err()
        .expect("bridge error is returned");

    assert!(
        matches!(&error, BridgeError::Handshake(message) if message.contains("incompatible bridge"))
    );
    assert_eq!(session.restarts(), 0);
}

#[tokio::test]
async fn unsupported_extension_library_version_fails_the_handshake() {
    let mut session = BridgeSession::new(factory(vec![Behavior::handshake(1, vec![99])]));

    let error = session
        .connect()
        .await
        .err()
        .expect("unsupported version is rejected");

    assert!(
        matches!(&error, BridgeError::Handshake(message) if message.contains("unsupported extension library versions"))
    );
}

#[tokio::test]
async fn notifications_without_ids_carry_progress_and_logs() {
    let (sender, mut receiver) = mpsc::channel(8);
    let mut session = BridgeSession::new(factory(vec![Behavior::Handshake {
        protocol_version: 1,
        bridge_version: "0.1.0".to_owned(),
        extension_lib_versions: vec![6],
        notify: true,
        requests: None,
    }]));
    session.set_notification_sink(sender);

    let (_client, _handshake) = session.connect().await.expect("handshake succeeds");
    let methods = [
        receiver.recv().await.expect("progress notification").method,
        receiver.recv().await.expect("log notification").method,
    ];

    assert_eq!(methods, ["progress".to_owned(), "log".to_owned()]);
}

#[tokio::test]
async fn cancel_request_stops_an_in_flight_request() {
    let (requests, mut received) = mpsc::unbounded_channel();
    let mut session = BridgeSession::new(factory(vec![Behavior::CancellableRequest { requests }]));
    let (client, _handshake) = session.connect().await.expect("handshake succeeds");
    let id = client.next_id();

    let (result, ()) = tokio::join!(
        client.request_with_id(id, "slow.request", json!({})),
        async {
            received.recv().await.expect("request reached the bridge");
            client.cancel(id).await.expect("cancel was sent");
        }
    );

    assert!(matches!(result, Err(BridgeError::Cancelled { id: cancelled }) if cancelled == id));
}

#[tokio::test]
async fn oversized_frame_uses_the_single_allowed_restart() {
    let mut session =
        BridgeSession::new(factory(vec![Behavior::OversizedFrame, Behavior::healthy()]));

    let (_client, handshake) = session.connect().await.expect("restart succeeds");

    assert_eq!(session.restarts(), 1);
    assert_eq!(handshake.protocol_version, 1);
}

#[tokio::test]
async fn a_crashed_bridge_is_restarted_once() {
    let mut session = BridgeSession::new(factory(vec![Behavior::Crash, Behavior::healthy()]));

    let (_client, handshake) = session.connect().await.expect("restart succeeds");

    assert_eq!(session.restarts(), 1);
    assert_eq!(handshake.protocol_version, 1);
}

async fn client_returning_raw_frame(frame: &str) -> BridgeClient {
    let mut make_transport = factory(vec![Behavior::RawAfterHandshake {
        frame: frame.to_owned(),
    }]);
    let transport = make_transport().await.expect("transport spawns");
    let mut client = BridgeClient::new(transport, None);
    client.initialize().await.expect("handshake succeeds");
    client
}

async fn request_with_guard(
    client: &BridgeClient,
    id: u64,
) -> Result<serde_json::Value, BridgeError> {
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        client.request_with_id(id, "slow.request", json!({})),
    )
    .await
    .expect("request settled instead of hanging")
}

#[tokio::test]
async fn a_response_with_a_string_id_fails_the_pending_request() {
    let client = client_returning_raw_frame(r#"{"jsonrpc":"2.0","id":"7","result":{}}"#).await;

    let error = request_with_guard(&client, 7)
        .await
        .expect_err("pending request fails");

    assert!(
        matches!(error, BridgeError::Protocol(ref message) if message.contains("id")),
        "error: {error}"
    );
}

#[tokio::test]
async fn a_response_with_a_float_id_fails_the_pending_request() {
    let client = client_returning_raw_frame(r#"{"jsonrpc":"2.0","id":7.5,"result":{}}"#).await;

    let error = request_with_guard(&client, 7)
        .await
        .expect_err("pending request fails");

    assert!(matches!(error, BridgeError::Protocol(_)), "error: {error}");
}

#[tokio::test]
async fn an_id_less_error_frame_fails_the_pending_request_with_its_cause() {
    let client = client_returning_raw_frame(
        r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32700,"message":"parse error here"}}"#,
    )
    .await;

    let error = request_with_guard(&client, 7)
        .await
        .expect_err("pending request fails");

    assert!(
        matches!(error, BridgeError::Protocol(ref message) if message.contains("parse error here")),
        "error: {error}"
    );
}

#[tokio::test]
async fn a_frame_without_id_method_result_or_error_fails_the_pending_request() {
    let client = client_returning_raw_frame(r#"{"jsonrpc":"2.0"}"#).await;

    let error = request_with_guard(&client, 7)
        .await
        .expect_err("pending request fails");

    assert!(matches!(error, BridgeError::Protocol(_)), "error: {error}");
}

#[tokio::test]
async fn a_response_with_neither_result_nor_error_fails_the_pending_request() {
    let client = client_returning_raw_frame(r#"{"jsonrpc":"2.0","id":{id}}"#).await;

    let error = request_with_guard(&client, 7)
        .await
        .expect_err("pending request fails");

    assert!(
        matches!(error, BridgeError::Protocol(ref message) if message.contains("neither")),
        "error: {error}"
    );
}

#[tokio::test]
async fn requests_after_the_reader_terminates_are_rejected() {
    let mut make_transport = factory(vec![Behavior::Crash]);
    let transport = make_transport().await.expect("transport spawns");
    let mut client = BridgeClient::new(transport, None);
    let first = client
        .initialize()
        .await
        .expect_err("crashed bridge fails the handshake");
    assert!(first.is_bridge_failure(), "error: {first}");

    let error = request_with_guard(&client, 42)
        .await
        .expect_err("request after termination is rejected");

    assert!(error.is_bridge_failure(), "error: {error}");
}

#[tokio::test(start_paused = true)]
async fn a_hung_bridge_request_times_out_naming_the_operation() {
    use std::sync::Arc;

    let (requests, mut received) = mpsc::unbounded_channel();
    let mut session = BridgeSession::new(factory(vec![Behavior::Handshake {
        protocol_version: 1,
        bridge_version: "0.1.0".to_owned(),
        extension_lib_versions: vec![6],
        notify: false,
        requests: Some(requests),
    }]));
    let (client, _handshake) = session.connect().await.expect("handshake succeeds");
    let client = Arc::new(client);
    let pending_client = Arc::clone(&client);
    let request = tokio::spawn(async move {
        pending_client
            .request_with_id(77, "getPageList", json!({}))
            .await
    });
    let _initialize = received.recv().await.expect("initialize was sent");
    let sent = received.recv().await.expect("getPageList was sent");
    assert_eq!(sent["method"], json!("getPageList"));

    tokio::time::advance(BRIDGE_REQUEST_TIMEOUT + std::time::Duration::from_secs(1)).await;
    let error = request
        .await
        .expect("request task finishes")
        .expect_err("hung request times out");

    assert!(
        matches!(&error, BridgeError::Timeout { operation, .. } if operation == "page list"),
        "error: {error}"
    );
    let cancel = received
        .recv()
        .await
        .expect("a cancel notification was sent for the timed-out request");
    assert_eq!(cancel["method"], json!("$/cancelRequest"));
    assert_eq!(cancel["params"]["id"], json!(77));
    // A timed-out request leaves no pending entry, so a late response for
    // that id is dropped and the next request times out on the same bound.
    let next =
        tokio::spawn(async move { client.request_with_id(78, "getPageList", json!({})).await });
    tokio::time::advance(BRIDGE_REQUEST_TIMEOUT + std::time::Duration::from_secs(1)).await;
    let next_error = next
        .await
        .expect("second request task finishes")
        .expect_err("second hung request times out");
    assert!(
        matches!(next_error, BridgeError::Timeout { .. }),
        "error: {next_error}"
    );
}

#[tokio::test(start_paused = true)]
async fn a_hung_handshake_times_out_naming_initialize() {
    let mut session = BridgeSession::new(factory(vec![
        Behavior::Hang { requests: None },
        Behavior::Hang { requests: None },
    ]));

    let error = session
        .connect()
        .await
        .err()
        .expect("hung handshake times out");

    assert!(
        matches!(&error, BridgeError::Timeout { operation, .. } if operation == "handshake"),
        "error: {error}"
    );
    assert_eq!(session.restarts(), 1);
}

#[tokio::test]
async fn a_protocol_range_error_code_fails_as_a_protocol_error() {
    let client = client_returning_raw_frame(
        r#"{"jsonrpc":"2.0","id":{id},"error":{"code":-32601,"message":"method not found"}}"#,
    )
    .await;

    let error = request_with_guard(&client, 7)
        .await
        .expect_err("pending request fails");

    assert!(
        matches!(error, BridgeError::Protocol(ref message) if message.contains("method not found")),
        "error: {error}"
    );
}

#[tokio::test]
async fn a_duplicate_request_id_is_rejected_without_displacing_the_waiter() {
    // Scripted bridge: hold the original request's response until the test
    // releases it, then answer with the original's own distinct result.
    let (client_side, bridge_side) = duplex(64 * 1024);
    let (first_seen_tx, mut first_seen_rx) = mpsc::unbounded_channel::<()>();
    let (answer_tx, mut answer_rx) = mpsc::unbounded_channel::<()>();
    tokio::spawn(async move {
        let (read, mut write) = tokio::io::split(bridge_side);
        let mut lines = BufReader::new(read).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let Ok(message) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            let method = message["method"].as_str().unwrap_or_default().to_owned();
            let id = message.get("id").cloned().unwrap_or(Value::Null);
            if method == "initialize" {
                let frame = json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "protocolVersion": 1,
                        "bridgeVersion": "0.1.0",
                        "extensionLibVersions": [6],
                    },
                });
                let mut bytes = serde_json::to_vec(&frame).expect("serialize handshake");
                bytes.push(b'\n');
                let _ = write.write_all(&bytes).await;
                let _ = write.flush().await;
            } else if method == "slow.request" {
                let _ = first_seen_tx.send(());
                if answer_rx.recv().await.is_none() {
                    break;
                }
                let frame = json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": { "attempt": 1 },
                });
                let mut bytes = serde_json::to_vec(&frame).expect("serialize scripted response");
                bytes.push(b'\n');
                let _ = write.write_all(&bytes).await;
                let _ = write.flush().await;
            }
        }
    });

    let transport: BoxedTransport = Box::new(client_side) as BoxedTransport;
    let client = Arc::new(BridgeClient::new(transport, None));
    let first_client = Arc::clone(&client);
    let first = tokio::spawn(async move {
        first_client
            .request_with_id(9, "slow.request", json!({}))
            .await
    });
    first_seen_rx.recv().await.expect("first request was sent");

    let error = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        client.request_with_id(9, "slow.request", json!({})),
    )
    .await
    .expect("duplicate registration settles")
    .expect_err("duplicate id is rejected");

    assert!(
        matches!(error, BridgeError::Protocol(ref message) if message.contains("duplicate")),
        "error: {error}"
    );

    // The rejected duplicate must not displace the original waiter:
    // releasing the bridge response still completes it with its own result.
    let _ = answer_tx.send(());
    let result = tokio::time::timeout(std::time::Duration::from_secs(5), first)
        .await
        .expect("original waiter settled instead of hanging")
        .expect("original waiter task finishes")
        .expect("original waiter receives its response");
    assert_eq!(
        result,
        json!({ "attempt": 1 }),
        "original waiter got a response that is not its own"
    );
}

#[tokio::test]
async fn dropping_a_request_future_removes_its_pending_entry_and_cancels() {
    let (requests, mut received) = mpsc::unbounded_channel();
    let mut make_transport = factory(vec![Behavior::Handshake {
        protocol_version: 1,
        bridge_version: "0.1.0".to_owned(),
        extension_lib_versions: vec![6],
        notify: false,
        requests: Some(requests),
    }]);
    let transport = make_transport().await.expect("transport spawns");
    let client =
        BridgeClient::with_request_timeout(transport, None, std::time::Duration::from_millis(250));
    let request_client = std::sync::Arc::new(client);
    let first_client = std::sync::Arc::clone(&request_client);
    let first = tokio::spawn(async move {
        first_client
            .request_with_id(9, "slow.request", json!({}))
            .await
    });
    let sent = received.recv().await.expect("first request was sent");
    assert_eq!(sent["id"], json!(9));

    first.abort();
    // An aborted request settles as a cancelled task, not as a timed-out
    // request: a timeout would complete the task with that error instead.
    let join_error = first
        .await
        .expect_err("aborted request does not settle with a result");
    assert!(join_error.is_cancelled(), "error: {join_error}");

    let cancel = tokio::time::timeout(std::time::Duration::from_secs(5), received.recv())
        .await
        .expect("cancel notification arrived")
        .expect("cancel frame present");
    assert_eq!(cancel["method"], json!("$/cancelRequest"));
    assert_eq!(cancel["params"]["id"], json!(9));

    // The same id can be registered again: the dropped future left no entry
    // and did not retire the id the way a timeout does, so the retry frame
    // is sent instead of being held for a late response that never comes.
    let retry_client = std::sync::Arc::clone(&request_client);
    let retry = tokio::spawn(async move {
        retry_client
            .request_with_id(9, "slow.request", json!({}))
            .await
    });
    let retry_sent = tokio::time::timeout(std::time::Duration::from_secs(5), received.recv())
        .await
        .expect("retry frame was sent instead of hanging")
        .expect("retry frame present");
    assert_eq!(retry_sent["id"], json!(9));
    assert_eq!(retry_sent["method"], json!("slow.request"));

    let error = retry
        .await
        .expect("retry task finishes")
        .expect_err("the bridge never answers, so the retry times out");
    assert!(
        matches!(&error, BridgeError::Timeout { operation, timeout }
            if operation == "slow.request" && *timeout == std::time::Duration::from_millis(250)),
        "error: {error}"
    );
}

#[tokio::test(start_paused = true)]
async fn a_late_response_after_timeout_does_not_block_id_reuse() {
    use std::sync::Arc;

    use tokio::sync::Notify;

    let release = Arc::new(Notify::new());
    let (requests, mut received) = mpsc::unbounded_channel();
    let mut session = BridgeSession::new(factory(vec![Behavior::LateOnce {
        requests: Some(requests),
        release: Arc::clone(&release),
    }]));
    let (client, _handshake) = session.connect().await.expect("handshake succeeds");
    let client = Arc::new(client);
    let first_client = Arc::clone(&client);
    let first = tokio::spawn(async move {
        first_client
            .request_with_id(77, "slow.request", json!({}))
            .await
    });
    let _initialize = received.recv().await.expect("initialize was sent");
    let sent = received.recv().await.expect("first request was sent");
    assert_eq!(sent["id"], json!(77));

    tokio::time::advance(BRIDGE_REQUEST_TIMEOUT + std::time::Duration::from_secs(1)).await;
    let error = first
        .await
        .expect("first request task finishes")
        .expect_err("first request times out");
    assert!(
        matches!(error, BridgeError::Timeout { .. }),
        "error: {error}"
    );

    // Reuse the same id while the bridge still holds its late response. The
    // reuse waits for the late response to be dropped before its frame is
    // sent, so releasing it lets the reuse proceed and be answered with its
    // own result.
    let second_client = Arc::clone(&client);
    let second = tokio::spawn(async move {
        second_client
            .request_with_id(77, "slow.request", json!({}))
            .await
    });

    release.notify_waiters();
    let result = second
        .await
        .expect("second request task finishes")
        .expect("second request succeeds after the late response");
    assert_eq!(result, json!({ "ok": true }));
}

#[tokio::test(start_paused = true)]
async fn a_late_response_after_timeout_cannot_complete_a_reused_id() {
    use std::sync::Arc;

    // Scripted bridge: hold the first attempt's response until the test
    // releases it, then answer the retry with its own response. The retry's
    // response is never sent before the late one, so the retry cannot pass
    // by its own response merely beating the late response to the client.
    let (client_side, bridge_side) = duplex(64 * 1024);
    let (first_seen_tx, mut first_seen_rx) = mpsc::unbounded_channel();
    let (late_tx, mut late_rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        let (read, mut write) = tokio::io::split(bridge_side);
        let mut lines = BufReader::new(read).lines();
        let mut slow_requests = 0_u32;
        let mut awaiting_late = false;
        let mut late_sent = false;
        let mut pending_retry: Option<serde_json::Value> = None;
        loop {
            tokio::select! {
                line = lines.next_line() => {
                    let Ok(Some(line)) = line else { break };
                    let Ok(message) = serde_json::from_str::<serde_json::Value>(&line) else {
                        continue;
                    };
                    let method = message["method"].as_str().unwrap_or_default().to_owned();
                    let id = message.get("id").cloned().unwrap_or(serde_json::Value::Null);
                    if method == "initialize" {
                        let frame = json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "protocolVersion": 1,
                                "bridgeVersion": "0.1.0",
                                "extensionLibVersions": [6],
                            },
                        });
                        let mut bytes = serde_json::to_vec(&frame).expect("serialize handshake");
                        bytes.push(b'\n');
                        let _ = write.write_all(&bytes).await;
                        let _ = write.flush().await;
                    } else if method == "slow.request" {
                        slow_requests += 1;
                        if slow_requests == 1 {
                            awaiting_late = true;
                            let _ = first_seen_tx.send(());
                            continue;
                        }
                        if !late_sent {
                            pending_retry = Some(id);
                            continue;
                        }
                        let frame = json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": { "attempt": 2 },
                        });
                        let mut bytes =
                            serde_json::to_vec(&frame).expect("serialize scripted response");
                        bytes.push(b'\n');
                        let _ = write.write_all(&bytes).await;
                        let _ = write.flush().await;
                    }
                }
                released = late_rx.recv(), if awaiting_late => {
                    if released.is_none() {
                        break;
                    }
                    awaiting_late = false;
                    let frame = json!({
                        "jsonrpc": "2.0",
                        "id": 77,
                        "result": { "attempt": 1 },
                    });
                    let mut bytes =
                        serde_json::to_vec(&frame).expect("serialize scripted response");
                    bytes.push(b'\n');
                    let _ = write.write_all(&bytes).await;
                    let _ = write.flush().await;
                    late_sent = true;
                    if let Some(retry_id) = pending_retry.take() {
                        let frame = json!({
                            "jsonrpc": "2.0",
                            "id": retry_id,
                            "result": { "attempt": 2 },
                        });
                        let mut bytes =
                            serde_json::to_vec(&frame).expect("serialize scripted response");
                        bytes.push(b'\n');
                        let _ = write.write_all(&bytes).await;
                        let _ = write.flush().await;
                    }
                }
            }
        }
    });

    let transport: BoxedTransport = Box::new(client_side) as BoxedTransport;
    let mut client = BridgeClient::new(transport, None);
    client.initialize().await.expect("handshake succeeds");
    let client = Arc::new(client);

    let first_client = Arc::clone(&client);
    let first = tokio::spawn(async move {
        first_client
            .request_with_id(77, "slow.request", json!({}))
            .await
    });
    first_seen_rx
        .recv()
        .await
        .expect("first request reached the bridge");

    tokio::time::advance(BRIDGE_REQUEST_TIMEOUT + std::time::Duration::from_secs(1)).await;
    let error = first
        .await
        .expect("first request task finishes")
        .expect_err("first request times out");
    assert!(
        matches!(error, BridgeError::Timeout { .. }),
        "error: {error}"
    );

    // Retry with the same explicit id, then let the bridge send the first
    // attempt's late response (attempt 1). The retry must still receive its
    // own response (attempt 2).
    let second_client = Arc::clone(&client);
    let second = tokio::spawn(async move {
        second_client
            .request_with_id(77, "slow.request", json!({}))
            .await
    });
    let _ = late_tx.send(());
    let result = tokio::time::timeout(std::time::Duration::from_secs(30), second)
        .await
        .expect("retry settles instead of hanging")
        .expect("retry task finishes")
        .expect("retry succeeds with its own response");

    assert_eq!(
        result,
        json!({ "attempt": 2 }),
        "retry got the first attempt's late response instead of its own"
    );
}

#[tokio::test(start_paused = true)]
async fn a_retired_id_reuse_wakes_with_the_disconnect_error() {
    let (client_side, bridge_side) = duplex(64 * 1024);
    let (first_seen_tx, mut first_seen_rx) = mpsc::unbounded_channel::<()>();
    let (disconnect_tx, mut disconnect_rx) = mpsc::unbounded_channel::<()>();
    tokio::spawn(async move {
        let (read, mut write) = tokio::io::split(bridge_side);
        let mut lines = BufReader::new(read).lines();
        let mut held = false;
        loop {
            tokio::select! {
                line = lines.next_line() => {
                    let Ok(Some(line)) = line else { break };
                    let Ok(message) = serde_json::from_str::<Value>(&line) else {
                        continue;
                    };
                    let method = message["method"].as_str().unwrap_or_default();
                    let id = message.get("id").cloned().unwrap_or(Value::Null);
                    if method == "initialize" {
                        let frame = json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "protocolVersion": 1,
                                "bridgeVersion": "0.1.0",
                                "extensionLibVersions": [6],
                            },
                        });
                        let mut bytes =
                            serde_json::to_vec(&frame).expect("serialize handshake");
                        bytes.push(b'\n');
                        let _ = write.write_all(&bytes).await;
                        let _ = write.flush().await;
                    } else if method == "slow.request" && !held {
                        held = true;
                        let _ = first_seen_tx.send(());
                    }
                }
                released = disconnect_rx.recv() => {
                    if released.is_none() {
                        break;
                    }
                    break;
                }
            }
        }
    });

    let transport: BoxedTransport = Box::new(client_side) as BoxedTransport;
    let mut client = BridgeClient::new(transport, None);
    client.initialize().await.expect("handshake succeeds");
    let client = Arc::new(client);

    let first_client = Arc::clone(&client);
    let first = tokio::spawn(async move {
        first_client
            .request_with_id(77, "slow.request", json!({}))
            .await
    });
    first_seen_rx
        .recv()
        .await
        .expect("first request reached the bridge");

    tokio::time::advance(BRIDGE_REQUEST_TIMEOUT + std::time::Duration::from_secs(1)).await;
    let error = first
        .await
        .expect("first request task finishes")
        .expect_err("first request times out");
    assert!(
        matches!(error, BridgeError::Timeout { .. }),
        "error: {error}"
    );

    // Reuse the retired id: the reuse waits for the late response. Dropping
    // the bridge side must wake it with the disconnect error promptly, not
    // leave it waiting out its own deadline.
    let second_client = Arc::clone(&client);
    let second = tokio::spawn(async move {
        second_client
            .request_with_id(77, "slow.request", json!({}))
            .await
    });
    let _ = disconnect_tx.send(());
    let error = tokio::time::timeout(std::time::Duration::from_secs(5), second)
        .await
        .expect("reuse settles promptly instead of hanging to its deadline")
        .expect("reuse task finishes")
        .expect_err("reuse fails after the disconnect");
    assert!(matches!(error, BridgeError::Disconnected), "error: {error}");
}

/// Captured state for [`InterruptedWriteTransport`].
struct InterruptedWriteState {
    captured: Vec<u8>,
    armed: bool,
    stalled: bool,
    released: bool,
    waker: Option<std::task::Waker>,
    partial_tx: Option<oneshot::Sender<()>>,
}

/// A transport that, once armed, accepts only the first bytes of the next
/// write and then stays pending until released, leaving a partial frame in
/// the stream. Every accepted byte is captured for assertions.
struct InterruptedWriteTransport {
    inner: tokio::io::DuplexStream,
    state: Arc<Mutex<InterruptedWriteState>>,
}

fn release_stalled_write(state: &Arc<Mutex<InterruptedWriteState>>) {
    let waker = {
        let mut state = state.lock().expect("interrupted-write state poisoned");
        state.released = true;
        state.waker.take()
    };
    if let Some(waker) = waker {
        waker.wake();
    }
}

impl AsyncRead for InterruptedWriteTransport {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for InterruptedWriteTransport {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        let this = self.get_mut();
        let mut state = this.state.lock().expect("interrupted-write state poisoned");
        if state.armed && !state.stalled && !state.released {
            let take = 8.min(buf.len());
            return match Pin::new(&mut this.inner).poll_write(cx, &buf[..take]) {
                Poll::Ready(Ok(written)) => {
                    state.captured.extend_from_slice(&buf[..written]);
                    state.stalled = true;
                    if let Some(partial_tx) = state.partial_tx.take() {
                        let _ = partial_tx.send(());
                    }
                    Poll::Ready(Ok(written))
                }
                other => other,
            };
        }
        if state.stalled && !state.released {
            state.waker = Some(cx.waker().clone());
            return Poll::Pending;
        }
        match Pin::new(&mut this.inner).poll_write(cx, buf) {
            Poll::Ready(Ok(written)) => {
                state.captured.extend_from_slice(&buf[..written]);
                Poll::Ready(Ok(written))
            }
            other => other,
        }
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

#[tokio::test]
async fn dropping_a_request_during_its_frame_write_appends_no_cancellation() {
    let (client_side, bridge_side) = duplex(64 * 1024);
    let state = Arc::new(Mutex::new(InterruptedWriteState {
        captured: Vec::new(),
        armed: false,
        stalled: false,
        released: false,
        waker: None,
        partial_tx: None,
    }));
    let transport = InterruptedWriteTransport {
        inner: client_side,
        state: Arc::clone(&state),
    };
    let (other_seen_tx, mut other_seen_rx) = mpsc::unbounded_channel::<()>();
    tokio::spawn(async move {
        let (read, mut write) = tokio::io::split(bridge_side);
        let mut lines = BufReader::new(read).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let Ok(message) = serde_json::from_str::<serde_json::Value>(&line) else {
                let frame = json!({
                    "jsonrpc": "2.0",
                    "id": serde_json::Value::Null,
                    "error": {"code": -32700, "message": "parse error"},
                });
                let mut bytes = serde_json::to_vec(&frame).expect("serialize parse error");
                bytes.push(b'\n');
                let _ = write.write_all(&bytes).await;
                let _ = write.flush().await;
                continue;
            };
            if message.get("method").and_then(Value::as_str) == Some("initialize") {
                let frame = json!({
                    "jsonrpc": "2.0",
                    "id": message.get("id").cloned().unwrap_or(Value::Null),
                    "result": {
                        "protocolVersion": 1,
                        "bridgeVersion": "0.1.0",
                        "extensionLibVersions": [6],
                    },
                });
                let mut bytes = serde_json::to_vec(&frame).expect("serialize handshake");
                bytes.push(b'\n');
                let _ = write.write_all(&bytes).await;
                let _ = write.flush().await;
            } else if message.get("id").and_then(Value::as_u64) == Some(41) {
                let _ = other_seen_tx.send(());
            }
        }
    });

    let transport: BoxedTransport = Box::new(transport) as BoxedTransport;
    let mut client = BridgeClient::new(transport, None);
    client.initialize().await.expect("handshake succeeds");
    let client = Arc::new(client);

    // Another request whose frame completed and that waits for a response
    // the bridge never sends.
    let other_client = Arc::clone(&client);
    let other = tokio::spawn(async move {
        other_client
            .request_with_id(41, "other.request", json!({}))
            .await
    });
    other_seen_rx
        .recv()
        .await
        .expect("other request reached the bridge");
    let captured_after_other = state
        .lock()
        .expect("interrupted-write state poisoned")
        .captured
        .len();

    let expected_frame =
        json!({ "jsonrpc": "2.0", "id": 42, "method": "slow.request", "params": {} });
    let mut expected_bytes = serde_json::to_vec(&expected_frame).expect("serialize request");
    expected_bytes.push(b'\n');

    let (partial_tx, partial_rx) = oneshot::channel();
    {
        let mut state = state.lock().expect("interrupted-write state poisoned");
        state.armed = true;
        state.partial_tx = Some(partial_tx);
    }
    let interrupted_client = Arc::clone(&client);
    let interrupted = tokio::spawn(async move {
        interrupted_client
            .request_with_id(42, "slow.request", json!({}))
            .await
    });
    partial_rx.await.expect("partial frame was written");

    interrupted.abort();
    let _ = interrupted.await;
    release_stalled_write(&state);

    let other_error = tokio::time::timeout(std::time::Duration::from_secs(5), other)
        .await
        .expect("other request settled instead of hanging")
        .expect("other request task finishes")
        .expect_err("other request fails through the poisoned session");
    assert!(
        matches!(other_error, BridgeError::Disconnected),
        "error: {other_error}"
    );

    let captured = state
        .lock()
        .expect("interrupted-write state poisoned")
        .captured
        .clone();
    assert_eq!(
        &captured[captured_after_other..],
        &expected_bytes[..8],
        "no cancellation may be appended after the interrupted prefix"
    );
}

#[tokio::test]
async fn timed_out_cleanup_does_not_evict_a_reused_waiter() {
    // Scripted bridge: hold the first attempt's response, then on release
    // send it followed by a notification (the notification proves the
    // client reader already dispatched the late response). The retry with
    // the same id is answered with its own response.
    let (client_side, bridge_side) = duplex(64 * 1024);
    let (first_seen_tx, mut first_seen_rx) = mpsc::unbounded_channel::<()>();
    let (late_tx, mut late_rx) = mpsc::unbounded_channel::<()>();
    tokio::spawn(async move {
        let (read, mut write) = tokio::io::split(bridge_side);
        let mut lines = BufReader::new(read).lines();
        let mut slow_requests = 0_u32;
        let mut awaiting_late = false;
        let mut first_id = Value::Null;
        loop {
            tokio::select! {
                line = lines.next_line() => {
                    let Ok(Some(line)) = line else { break };
                    let Ok(message) = serde_json::from_str::<serde_json::Value>(&line) else {
                        continue;
                    };
                    let method = message["method"].as_str().unwrap_or_default().to_owned();
                    let id = message.get("id").cloned().unwrap_or(Value::Null);
                    if method == "initialize" {
                        let frame = json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "protocolVersion": 1,
                                "bridgeVersion": "0.1.0",
                                "extensionLibVersions": [6],
                            },
                        });
                        let mut bytes = serde_json::to_vec(&frame).expect("serialize handshake");
                        bytes.push(b'\n');
                        let _ = write.write_all(&bytes).await;
                        let _ = write.flush().await;
                    } else if method == "slow.request" {
                        slow_requests += 1;
                        if slow_requests == 1 {
                            first_id = id;
                            awaiting_late = true;
                            let _ = first_seen_tx.send(());
                            continue;
                        }
                        let frame = json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": { "attempt": 2 },
                        });
                        let mut bytes =
                            serde_json::to_vec(&frame).expect("serialize scripted response");
                        bytes.push(b'\n');
                        let _ = write.write_all(&bytes).await;
                        let _ = write.flush().await;
                    }
                }
                released = late_rx.recv(), if awaiting_late => {
                    if released.is_none() {
                        break;
                    }
                    awaiting_late = false;
                    let frame = json!({
                        "jsonrpc": "2.0",
                        "id": first_id,
                        "result": { "attempt": 1 },
                    });
                    let mut bytes =
                        serde_json::to_vec(&frame).expect("serialize scripted response");
                    bytes.push(b'\n');
                    let _ = write.write_all(&bytes).await;
                    let _ = write.flush().await;
                    let frame = json!({
                        "jsonrpc": "2.0",
                        "method": "progress",
                        "params": {},
                    });
                    let mut bytes = serde_json::to_vec(&frame).expect("serialize notification");
                    bytes.push(b'\n');
                    let _ = write.write_all(&bytes).await;
                    let _ = write.flush().await;
                }
            }
        }
    });

    let transport_state = Arc::new(Mutex::new(InterruptedWriteState {
        captured: Vec::new(),
        armed: false,
        stalled: false,
        released: false,
        waker: None,
        partial_tx: None,
    }));
    let transport = InterruptedWriteTransport {
        inner: client_side,
        state: Arc::clone(&transport_state),
    };
    let (sink_tx, mut sink_rx) = mpsc::channel(8);
    let transport: BoxedTransport = Box::new(transport) as BoxedTransport;
    let mut client = BridgeClient::with_request_timeout(
        transport,
        Some(sink_tx),
        std::time::Duration::from_secs(2),
    );
    client.initialize().await.expect("handshake succeeds");
    let client = Arc::new(client);

    let first_client = Arc::clone(&client);
    let first = tokio::spawn(async move {
        first_client
            .request_with_id(77, "slow.request", json!({}))
            .await
    });
    first_seen_rx
        .recv()
        .await
        .expect("first request reached the bridge");

    // Stall the first request's cancellation write: the timed-out request
    // is then parked in its cleanup with the writer lock held.
    let (partial_tx, partial_rx) = oneshot::channel();
    {
        let mut state = transport_state
            .lock()
            .expect("interrupted-write state poisoned");
        state.armed = true;
        state.partial_tx = Some(partial_tx);
    }
    partial_rx
        .await
        .expect("cancellation write stalled mid-frame");

    // The late response for the first attempt arrives while its cleanup is
    // stalled; dispatch removes the first waiter. The notification behind
    // it proves the reader has processed the late response.
    let _ = late_tx.send(());
    tokio::time::timeout(std::time::Duration::from_secs(5), sink_rx.recv())
        .await
        .expect("notification arrived instead of hanging")
        .expect("notification present");

    // Reuse the id. The signal is sent on the task's first poll, which runs
    // on without yielding until the waiter is registered and the frame
    // write blocks on the writer lock the first cleanup still holds.
    let (reuse_armed_tx, reuse_armed_rx) = oneshot::channel();
    let reuse_client = Arc::clone(&client);
    let reuse = tokio::spawn(async move {
        let _ = reuse_armed_tx.send(());
        reuse_client
            .request_with_id(77, "slow.request", json!({}))
            .await
    });
    reuse_armed_rx.await.expect("reuse registered its waiter");

    // Let the first request's cleanup finish. It must remove only its own
    // (already gone) waiter, leaving the reuse registered.
    release_stalled_write(&transport_state);
    let first_error = tokio::time::timeout(std::time::Duration::from_secs(5), first)
        .await
        .expect("first request settled instead of hanging")
        .expect("first request task finishes")
        .expect_err("first request times out");
    assert!(
        matches!(first_error, BridgeError::Timeout { .. }),
        "error: {first_error}"
    );

    let result = tokio::time::timeout(std::time::Duration::from_secs(5), reuse)
        .await
        .expect("reuse settled instead of hanging")
        .expect("reuse task finishes")
        .expect("reuse succeeds with its own response");
    assert_eq!(
        result,
        json!({ "attempt": 2 }),
        "reuse got a response that is not its own"
    );
}

/// Spawns a bridge answering only `initialize` and reporting `slow.request`
/// and `other.request` frames; it never answers them, and a line it cannot
/// parse gets the usual id-less parse error.
fn spawn_never_answering_bridge(
    bridge_side: DuplexStream,
) -> (mpsc::UnboundedReceiver<()>, mpsc::UnboundedReceiver<()>) {
    let (slow_seen_tx, slow_seen_rx) = mpsc::unbounded_channel::<()>();
    let (other_seen_tx, other_seen_rx) = mpsc::unbounded_channel::<()>();
    tokio::spawn(async move {
        let (read, mut write) = tokio::io::split(bridge_side);
        let mut lines = BufReader::new(read).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let Ok(message) = serde_json::from_str::<serde_json::Value>(&line) else {
                let frame = json!({
                    "jsonrpc": "2.0",
                    "id": serde_json::Value::Null,
                    "error": {"code": -32700, "message": "parse error"},
                });
                let mut bytes = serde_json::to_vec(&frame).expect("serialize parse error");
                bytes.push(b'\n');
                let _ = write.write_all(&bytes).await;
                let _ = write.flush().await;
                continue;
            };
            match message.get("method").and_then(Value::as_str) {
                Some("initialize") => {
                    let frame = json!({
                        "jsonrpc": "2.0",
                        "id": message.get("id").cloned().unwrap_or(Value::Null),
                        "result": {
                            "protocolVersion": 1,
                            "bridgeVersion": "0.1.0",
                            "extensionLibVersions": [6],
                        },
                    });
                    let mut bytes = serde_json::to_vec(&frame).expect("serialize handshake");
                    bytes.push(b'\n');
                    let _ = write.write_all(&bytes).await;
                    let _ = write.flush().await;
                }
                Some("slow.request") => {
                    let _ = slow_seen_tx.send(());
                }
                Some("other.request") => {
                    let _ = other_seen_tx.send(());
                }
                _ => {}
            }
        }
    });
    (slow_seen_rx, other_seen_rx)
}

fn interrupted_transport(
    client_side: DuplexStream,
) -> (BoxedTransport, Arc<Mutex<InterruptedWriteState>>) {
    let state = Arc::new(Mutex::new(InterruptedWriteState {
        captured: Vec::new(),
        armed: false,
        stalled: false,
        released: false,
        waker: None,
        partial_tx: None,
    }));
    let transport = InterruptedWriteTransport {
        inner: client_side,
        state: Arc::clone(&state),
    };
    (Box::new(transport) as BoxedTransport, state)
}

fn arm_stalled_write(state: &Arc<Mutex<InterruptedWriteState>>) -> oneshot::Receiver<()> {
    let (partial_tx, partial_rx) = oneshot::channel();
    let mut state = state.lock().expect("interrupted-write state poisoned");
    state.armed = true;
    state.partial_tx = Some(partial_tx);
    partial_rx
}

fn assert_cancel_timeout_poison(error: &BridgeError) {
    assert!(
        matches!(
            error,
            BridgeError::Timeout { operation, timeout }
                if operation == "$/cancelRequest"
                    && *timeout == std::time::Duration::from_secs(1)
        ),
        "error: {error}"
    );
}

#[tokio::test]
async fn a_timed_out_cancel_write_poisons_the_session() {
    let (client_side, bridge_side) = duplex(64 * 1024);
    let (mut slow_seen_rx, _other_seen_rx) = spawn_never_answering_bridge(bridge_side);
    let (transport, transport_state) = interrupted_transport(client_side);
    let mut client =
        BridgeClient::with_request_timeout(transport, None, std::time::Duration::from_secs(2));
    client.initialize().await.expect("handshake succeeds");
    let client = Arc::new(client);

    let first_client = Arc::clone(&client);
    let first = tokio::spawn(async move {
        first_client
            .request_with_id(42, "slow.request", json!({}))
            .await
    });
    slow_seen_rx
        .recv()
        .await
        .expect("first request reached the bridge");

    let partial_rx = arm_stalled_write(&transport_state);
    partial_rx
        .await
        .expect("cancellation write stalled mid-frame");

    // Another request registers while the cancellation write is stalled.
    // The signal is sent on the task's first poll, which runs on without
    // yielding until the waiter is registered and its frame write blocks
    // on the writer lock the stalled cancellation still holds.
    let (other_armed_tx, other_armed_rx) = oneshot::channel();
    let other_client = Arc::clone(&client);
    let other = tokio::spawn(async move {
        let _ = other_armed_tx.send(());
        other_client
            .request_with_id(41, "other.request", json!({}))
            .await
    });
    other_armed_rx.await.expect("other waiter registered");

    let first_error = tokio::time::timeout(std::time::Duration::from_secs(10), first)
        .await
        .expect("first request settled instead of hanging")
        .expect("first request task finishes")
        .expect_err("first request times out");
    assert!(
        matches!(first_error, BridgeError::Timeout { .. }),
        "error: {first_error}"
    );

    release_stalled_write(&transport_state);
    let other_error = tokio::time::timeout(std::time::Duration::from_secs(10), other)
        .await
        .expect("other request settled instead of hanging")
        .expect("other request task finishes")
        .expect_err("other request fails through the poisoned session");
    assert_cancel_timeout_poison(&other_error);

    let subsequent = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        client.request_with_id(43, "other.request", json!({})),
    )
    .await
    .expect("subsequent request settled instead of hanging");
    let subsequent_error =
        subsequent.expect_err("poisoned session rejects later requests without writing");
    assert_cancel_timeout_poison(&subsequent_error);
}

#[tokio::test]
async fn a_dropped_requests_timed_out_cancel_write_poisons_the_session() {
    let (client_side, bridge_side) = duplex(64 * 1024);
    let (mut slow_seen_rx, mut other_seen_rx) = spawn_never_answering_bridge(bridge_side);
    let (transport, transport_state) = interrupted_transport(client_side);
    let mut client =
        BridgeClient::with_request_timeout(transport, None, std::time::Duration::from_secs(2));
    client.initialize().await.expect("handshake succeeds");
    let client = Arc::new(client);

    let other_client = Arc::clone(&client);
    let other = tokio::spawn(async move {
        other_client
            .request_with_id(41, "other.request", json!({}))
            .await
    });
    other_seen_rx
        .recv()
        .await
        .expect("other request reached the bridge");

    let dropped_client = Arc::clone(&client);
    let dropped = tokio::spawn(async move {
        dropped_client
            .request_with_id(42, "slow.request", json!({}))
            .await
    });
    slow_seen_rx
        .recv()
        .await
        .expect("dropped request reached the bridge");
    let captured_before_cancel = transport_state
        .lock()
        .expect("interrupted-write state poisoned")
        .captured
        .len();

    let expected_cancel =
        json!({ "jsonrpc": "2.0", "method": "$/cancelRequest", "params": { "id": 42 } });
    let mut expected_bytes = serde_json::to_vec(&expected_cancel).expect("serialize cancel");
    expected_bytes.push(b'\n');

    let partial_rx = arm_stalled_write(&transport_state);
    dropped.abort();
    let _ = dropped.await;
    partial_rx
        .await
        .expect("cancellation write stalled mid-frame");

    let other_error = tokio::time::timeout(std::time::Duration::from_secs(10), other)
        .await
        .expect("other request settled instead of hanging")
        .expect("other request task finishes")
        .expect_err("other request fails through the poisoned session");
    assert_cancel_timeout_poison(&other_error);

    let subsequent = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        client.request_with_id(43, "other.request", json!({})),
    )
    .await
    .expect("subsequent request settled instead of hanging");
    let subsequent_error =
        subsequent.expect_err("poisoned session rejects later requests without writing");
    assert_cancel_timeout_poison(&subsequent_error);

    let captured = transport_state
        .lock()
        .expect("interrupted-write state poisoned")
        .captured
        .clone();
    assert_eq!(
        &captured[captured_before_cancel..],
        &expected_bytes[..8],
        "only the interrupted cancellation prefix was written"
    );
}

#[tokio::test(start_paused = true)]
async fn a_stalled_write_times_out_once_and_poisons_the_session() {
    use std::sync::Arc;

    use tokio::sync::Notify;

    let release = Arc::new(Notify::new());
    let mut make_transport = factory(vec![Behavior::StallAfterHandshake {
        release: Arc::clone(&release),
    }]);
    let transport = make_transport().await.expect("transport spawns");
    let mut client = BridgeClient::new(transport, None);
    client.initialize().await.expect("handshake succeeds");

    let blob = "x".repeat(384 * 1024);
    let started = tokio::time::Instant::now();
    let request_client = Arc::new(client);
    let pending_client = Arc::clone(&request_client);
    let (armed_tx, armed_rx) = tokio::sync::oneshot::channel();
    let request = tokio::spawn(async move {
        // The deadline is computed on the first poll of request_with_id,
        // which follows this send without yielding, so receiving the signal
        // proves the deadline was armed at the pre-advance clock reading.
        let _ = armed_tx.send(());
        pending_client
            .request_with_id(31, "getPageList", json!({ "blob": blob }))
            .await
    });
    armed_rx.await.expect("request task armed its deadline");
    tokio::time::advance(BRIDGE_REQUEST_TIMEOUT + std::time::Duration::from_secs(1)).await;
    let error = request
        .await
        .expect("stalled request task finishes")
        .expect_err("stalled write times out");
    let elapsed = started.elapsed();
    assert!(
        matches!(&error, BridgeError::Timeout { operation, .. } if operation == "page list"),
        "error: {error}"
    );
    assert!(
        elapsed <= BRIDGE_REQUEST_TIMEOUT + std::time::Duration::from_secs(1),
        "one request took {elapsed:?} of virtual time"
    );

    release.notify_waiters();
    let second_started = tokio::time::Instant::now();
    let second = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        request_client.request_with_id(32, "getPageList", json!({})),
    )
    .await
    .expect("second request settles instead of hanging");
    let second_error = second.expect_err("poisoned session rejects later requests");
    assert!(
        matches!(second_error, BridgeError::Timeout { .. }),
        "error: {second_error}"
    );
    assert!(
        second_started.elapsed() < std::time::Duration::from_secs(1),
        "second request took {:?} of virtual time",
        second_started.elapsed()
    );
}

#[tokio::test]
async fn second_oversized_frame_is_not_restarted() {
    let mut session = BridgeSession::new(factory(vec![
        Behavior::OversizedFrame,
        Behavior::OversizedFrame,
    ]));

    let error = session
        .connect()
        .await
        .err()
        .expect("second failure is returned");

    assert!(matches!(error, BridgeError::Protocol(_)));
    assert_eq!(session.restarts(), 1);
}
