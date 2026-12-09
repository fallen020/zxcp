// SPDX-License-Identifier: GPL-3.0-or-later

//! Handshake, notifications, cancellation, and recovery over a fake bridge.

mod common;

use common::{Behavior, factory};
use serde_json::json;
use tokio::sync::mpsc;
use zxcp_bridge::{BridgeClient, BridgeError, BridgeSession};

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
