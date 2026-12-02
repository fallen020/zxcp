// SPDX-License-Identifier: GPL-3.0-or-later

//! Handshake, signer verification, notifications, cancellation, and recovery over a fake bridge.

mod common;

use std::{
    fs,
    path::PathBuf,
    process::Command,
    sync::atomic::{AtomicUsize, Ordering},
};

use common::{Behavior, factory};
use serde_json::json;
use tokio::sync::mpsc;
use zxcp_bridge::{BridgeError, BridgeSession};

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
    let (sender, mut receiver) = mpsc::unbounded_channel();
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
async fn verify_jar_returns_one_digest_for_a_signed_artifact() {
    let (jar, fingerprint) = signed_jar("one-signer");
    let (requests, mut received) = mpsc::unbounded_channel();
    let factory = factory(vec![Behavior::VerifyJar {
        digests: vec![fingerprint.clone()],
        requests: Some(requests),
    }]);
    let mut session = BridgeSession::new(factory);
    let (client, _handshake) = session.connect().await.expect("handshake succeeds");

    let digests = client.verify_jar(&jar).await.expect("signer is verified");

    assert_eq!(digests, vec![fingerprint]);
    let initialize = received.recv().await.expect("initialize was sent");
    assert_eq!(initialize["method"], json!("initialize"));
    let request = received.recv().await.expect("verifyJar was sent");
    assert_eq!(request["method"], json!("verifyJar"));
    assert_eq!(
        request["params"]["jarPath"],
        json!(jar.to_string_lossy().as_ref())
    );
}

#[tokio::test]
async fn verify_jar_returns_no_digest_for_an_unsigned_artifact() {
    let jar = unsigned_jar("unsigned");
    let mut session = BridgeSession::new(factory(vec![Behavior::VerifyJar {
        digests: Vec::new(),
        requests: None,
    }]));
    let (client, _handshake) = session.connect().await.expect("handshake succeeds");

    let digests = client
        .verify_jar(&jar)
        .await
        .expect("unsigned jar is reported");

    assert!(digests.is_empty());
}

#[tokio::test]
async fn verify_jar_rejects_a_response_without_a_digest_array() {
    let jar = unsigned_jar("malformed");
    let mut session = BridgeSession::new(factory(vec![Behavior::VerifyJarMalformed]));
    let (client, _handshake) = session.connect().await.expect("handshake succeeds");

    let error = client
        .verify_jar(&jar)
        .await
        .expect_err("malformed response is rejected");

    assert!(matches!(error, BridgeError::Protocol(_)), "{error:?}");
}

fn tool(program: &str, arguments: &[&str]) -> String {
    let output = Command::new(program)
        .args(arguments)
        .output()
        .unwrap_or_else(|error| panic!("run {program}: {error}"));
    assert!(
        output.status.success(),
        "{program} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("tool output is UTF-8")
}

fn test_dir(name: &str) -> PathBuf {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("zxcp-verify-{}-{id}-{name}", std::process::id()));
    fs::create_dir_all(&dir).expect("create JAR fixture directory");
    dir
}

fn signed_jar(name: &str) -> (PathBuf, String) {
    let dir = test_dir(name);
    let store = dir.join("signing.p12");
    let store = store.to_str().expect("keystore path");
    tool(
        "keytool",
        &[
            "-genkeypair",
            "-alias",
            "signer",
            "-keyalg",
            "RSA",
            "-keysize",
            "2048",
            "-validity",
            "1",
            "-dname",
            "CN=Signer",
            "-keystore",
            store,
            "-storetype",
            "PKCS12",
            "-storepass",
            "changeit",
            "-keypass",
            "changeit",
            "-noprompt",
        ],
    );
    let jar = unsigned_jar(name);
    tool(
        "jarsigner",
        &[
            "-keystore",
            store,
            "-storepass",
            "changeit",
            jar.to_str().expect("JAR path"),
            "signer",
        ],
    );
    let listing = tool(
        "keytool",
        &["-list", "-v", "-keystore", store, "-storepass", "changeit"],
    );
    (jar, certificate_fingerprint(&listing))
}

fn unsigned_jar(name: &str) -> PathBuf {
    let dir = test_dir(name);
    let classes = dir.join("classes");
    fs::create_dir_all(&classes).expect("create classes directory");
    fs::write(classes.join("data.txt"), b"fixture\n").expect("write class content");
    let jar = dir.join("extension.jar");
    tool(
        "jar",
        &[
            "--create",
            "--file",
            jar.to_str().expect("JAR path"),
            "-C",
            classes.to_str().expect("classes path"),
            "data.txt",
        ],
    );
    jar
}

fn certificate_fingerprint(listing: &str) -> String {
    let digest = listing
        .lines()
        .find_map(|line| line.trim().strip_prefix("SHA256:").map(str::trim))
        .expect("certificate has a SHA-256 fingerprint")
        .replace(':', "")
        .to_lowercase();
    assert_eq!(digest.len(), 64, "fingerprint has 64 hex characters");
    digest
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
