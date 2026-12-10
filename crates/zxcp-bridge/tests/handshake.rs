// SPDX-License-Identifier: GPL-3.0-or-later

//! Handshake, notifications, cancellation, and recovery over a fake bridge.

mod common;

use common::{Behavior, factory};
use serde_json::json;
use tokio::sync::mpsc;
use zxcp_bridge::{BRIDGE_REQUEST_TIMEOUT, BridgeClient, BridgeError, BridgeSession};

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
    let (requests, mut received) = mpsc::unbounded_channel();
    let mut make_transport = factory(vec![Behavior::Handshake {
        protocol_version: 1,
        bridge_version: "0.1.0".to_owned(),
        extension_lib_versions: vec![6],
        notify: false,
        requests: Some(requests),
    }]);
    let transport = make_transport().await.expect("transport spawns");
    let client = std::sync::Arc::new(BridgeClient::new(transport, None));
    let first_client = std::sync::Arc::clone(&client);
    let first = tokio::spawn(async move {
        first_client
            .request_with_id(9, "slow.request", json!({}))
            .await
    });
    let sent = received.recv().await.expect("first request was sent");
    assert_eq!(sent["id"], json!(9));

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
    first.abort();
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
    let _ = first.await;

    let cancel = tokio::time::timeout(std::time::Duration::from_secs(5), received.recv())
        .await
        .expect("cancel notification arrived")
        .expect("cancel frame present");
    assert_eq!(cancel["method"], json!("$/cancelRequest"));
    assert_eq!(cancel["params"]["id"], json!(9));

    // The same id can be registered again: the dropped future left no entry.
    let error = request_client
        .request_with_id(9, "slow.request", json!({}))
        .await
        .expect_err("the bridge never answers, so the retry times out");
    assert!(
        matches!(error, BridgeError::Timeout { .. }),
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
    // reuse is only possible if the timed-out entry was removed; the bridge
    // reports seeing the reused request before its late response is sent.
    let second_client = Arc::clone(&client);
    let second = tokio::spawn(async move {
        second_client
            .request_with_id(77, "slow.request", json!({}))
            .await
    });
    // The timeout arm's cancel notification reaches the channel first;
    // skip it and wait for the reused request itself.
    let reused = loop {
        let frame = tokio::time::timeout(std::time::Duration::from_secs(30), received.recv())
            .await
            .expect("reused request reached the bridge")
            .expect("reused request frame present");
        if frame["method"] == json!("slow.request") {
            break frame;
        }
    };
    assert_eq!(reused["id"], json!(77));

    release.notify_waiters();
    let result = second
        .await
        .expect("second request task finishes")
        .expect("second request succeeds after the late response");
    assert!(result.is_object(), "result: {result}");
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
