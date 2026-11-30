//! Wire-level security tests: attacks a real Master over WebSocket (and a
//! real Slave from a fake host) and verifies the hardening holds.

use std::time::Duration;

use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{SinkExt, StreamExt};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

use palmsync_networking::handshake::{wrap_challenge, wrap_init, wrap_proof};
use palmsync_networking::{MasterNode, RateLimiter, SlaveNode};
use palmsync_shared::crypto::{paired_keys, Opener, Pake, Role, Sealer};
use palmsync_shared::{RpcMessage, StateSnapshot};

type WsTx = SplitSink<WebSocketStream<MaybeTlsStream<TcpStream>>, Message>;
type WsRx = SplitStream<WebSocketStream<MaybeTlsStream<TcpStream>>>;

fn snapshot(line: u32) -> StateSnapshot {
    StateSnapshot {
        project_path: "C:\\Users\\dev\\project".into(),
        file_name: "main.rs".into(),
        cursor_line: line,
        clipboard_content: "attack test".into(),
        timestamp: 1,
        source_node_id: "sec-test-node".into(),
        browser_url: String::new(),
        file_content: String::new(),
        file_rel_path: String::new(),
        ..Default::default()
    }
}

async fn start_master(port: u16, password: &str) -> MasterNode {
    let master = MasterNode::new(&format!("127.0.0.1:{}", port), password);
    let m = master.clone();
    tokio::spawn(async move {
        let _ = m.start().await;
    });
    tokio::time::sleep(Duration::from_millis(150)).await;
    master
}

async fn raw_connect(port: u16) -> (WsTx, WsRx) {
    let (ws, _) = tokio_tungstenite::connect_async(format!("ws://127.0.0.1:{}", port))
        .await
        .unwrap();
    ws.split()
}

async fn next_rpc(rx: &mut WsRx) -> Option<RpcMessage> {
    match tokio::time::timeout(Duration::from_secs(3), rx.next()).await {
        Ok(Some(Ok(Message::Text(txt)))) => serde_json::from_str(&txt).ok(),
        _ => None,
    }
}

/// Complete the SPAKE2 handshake on a raw split socket. Returns the
/// connection's channel halves when the master accepted.
async fn authenticate(
    tx: &mut WsTx,
    rx: &mut WsRx,
    node_id: &str,
    password: &str,
) -> Option<(Sealer, Opener)> {
    let pake = Pake::start(Role::Slave, password);
    tx.send(Message::Text(wrap_init(node_id, &pake.message))).await.unwrap();
    let challenge = match next_rpc(rx).await? {
        RpcMessage::HandshakeChallenge(c) => c,
        _ => return None,
    };
    let keys = pake.finish(&challenge.pake).ok()?;
    tx.send(Message::Text(wrap_proof(node_id, &keys.my_confirmation())))
        .await
        .unwrap();
    match next_rpc(rx).await? {
        RpcMessage::HandshakeResult(r) if r.accepted => Some(keys.into_channel()),
        _ => None,
    }
}

fn grab(line: u32) -> String {
    serde_json::to_string(&RpcMessage::Grab(snapshot(line))).unwrap()
}

/// An authenticated attacker sending PLAINTEXT (unencrypted) RPC messages
/// must not be able to modify master state — post-handshake traffic
/// must be sealed with the session key.
#[tokio::test]
async fn plaintext_injection_after_handshake_ignored() {
    let master = start_master(29101, "sec_pass").await;
    let (mut tx, mut rx) = raw_connect(29101).await;
    assert!(authenticate(&mut tx, &mut rx, "evil-node-1", "sec_pass").await.is_some());

    tx.send(Message::Text(grab(666))).await.unwrap();

    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        master.get_state().is_none(),
        "plaintext injection must not update master state"
    );
}

/// Messages sealed with another session's key (another connection, or the
/// same password on a different handshake) are rejected.
#[tokio::test]
async fn other_session_ciphertext_rejected() {
    let master = start_master(29102, "correct_horse").await;
    let (mut tx, mut rx) = raw_connect(29102).await;
    assert!(authenticate(&mut tx, &mut rx, "evil-node-2", "correct_horse").await.is_some());

    let (other, _) = paired_keys("correct_horse", "correct_horse").unwrap();
    let (mut other_sealer, _) = other.into_channel();
    tx.send(Message::Text(other_sealer.seal(&grab(777)).unwrap()))
        .await
        .unwrap();

    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(master.get_state().is_none());
}

/// A tampered (bit-flipped) but otherwise valid envelope must fail
/// the AES-GCM tag check and be discarded.
#[tokio::test]
async fn tampered_envelope_rejected() {
    let master = start_master(29103, "sec_pass").await;
    let (mut tx, mut rx) = raw_connect(29103).await;
    let (mut sealer, _) = authenticate(&mut tx, &mut rx, "evil-node-3", "sec_pass")
        .await
        .unwrap();

    let sealed = sealer.seal(&grab(888)).unwrap();
    let tampered = if sealed.contains("\"ciphertext\":\"a") {
        sealed.replacen("\"ciphertext\":\"a", "\"ciphertext\":\"b", 1)
    } else {
        sealed.replacen("\"ciphertext\":\"", "\"ciphertext\":\"a", 1)
    };
    tx.send(Message::Text(tampered)).await.unwrap();

    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(master.get_state().is_none());
}

/// A recorded message replayed on the same connection is rejected, and the
/// connection is closed.
#[tokio::test]
async fn replayed_message_rejected() {
    let master = start_master(29109, "sec_pass").await;
    let (mut tx, mut rx) = raw_connect(29109).await;
    let (mut sealer, _) = authenticate(&mut tx, &mut rx, "replay-node", "sec_pass")
        .await
        .unwrap();

    let first = sealer.seal(&grab(1)).unwrap();
    tx.send(Message::Text(first.clone())).await.unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(master.get_state().unwrap().cursor_line, 1);

    // Replay "first" (an attacker re-sending an old GRAB)...
    tx.send(Message::Text(first)).await.unwrap();
    // ...then a genuine next message: the connection is already closed.
    let _ = tx.send(Message::Text(sealer.seal(&grab(2)).unwrap())).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(master.get_state().unwrap().cursor_line, 1);
}

/// Snapshots with path traversal or network paths must be rejected
/// server-side even when correctly encrypted by an authenticated node.
#[tokio::test]
async fn malicious_snapshot_rejected_by_master() {
    let master = start_master(29104, "sec_pass").await;
    let (mut tx, mut rx) = raw_connect(29104).await;
    let (mut sealer, _) = authenticate(&mut tx, &mut rx, "evil-node-4", "sec_pass")
        .await
        .unwrap();

    let mut evil = snapshot(1);
    evil.project_path = "C:\\ok\\..\\..\\Windows\\System32".into();
    let inner = serde_json::to_string(&RpcMessage::Grab(evil)).unwrap();
    tx.send(Message::Text(sealer.seal(&inner).unwrap())).await.unwrap();

    let mut unc = snapshot(2);
    unc.app.folder_path = r"\\attacker\share".into();
    let inner = serde_json::to_string(&RpcMessage::Grab(unc)).unwrap();
    tx.send(Message::Text(sealer.seal(&inner).unwrap())).await.unwrap();

    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        master.get_state().is_none(),
        "traversal / network-path snapshots must be rejected"
    );
}

/// Node IDs with shell metacharacters are rejected at handshake.
#[tokio::test]
async fn invalid_node_id_connection_dropped() {
    let _master = start_master(29105, "sec_pass").await;
    let (mut tx, mut rx) = raw_connect(29105).await;

    let pake = Pake::start(Role::Slave, "sec_pass");
    tx.send(Message::Text(wrap_init("evil;rm -rf /", &pake.message)))
        .await
        .unwrap();

    // Master drops the connection without answering: silence, a Close
    // frame or a reset are fine — anything except a Text reply.
    let got = tokio::time::timeout(Duration::from_secs(2), rx.next()).await;
    if let Ok(Some(Ok(Message::Text(txt)))) = got {
        panic!("expected drop, got response: {}", txt);
    }
}

/// Connection flooding from one IP is throttled by the connection limiter.
#[tokio::test]
async fn connection_flood_throttled() {
    // Tight limit: 3 connections per minute
    let master = MasterNode::new_with_limits(
        "127.0.0.1:29106",
        "sec_pass",
        RateLimiter::new(3, 60),
        RateLimiter::for_messages(),
    );
    let m = master.clone();
    tokio::spawn(async move {
        let _ = m.start().await;
    });
    tokio::time::sleep(Duration::from_millis(150)).await;

    let mut successes = 0;
    let mut failures = 0;
    for _ in 0..6 {
        let slave = SlaveNode::new("127.0.0.1", 29106, "sec_pass");
        match tokio::time::timeout(Duration::from_secs(2), slave.connect()).await {
            Ok(Ok(_)) => successes += 1,
            _ => failures += 1,
        }
    }

    assert!(successes <= 3, "limiter must cap connections (got {})", successes);
    assert!(failures >= 3, "flood connections must fail (got {})", failures);
}

/// Sanity: the legitimate encrypted path still works end to end.
#[tokio::test]
async fn legitimate_encrypted_flow_still_works() {
    let master = start_master(29107, "sec_pass").await;

    let slave = SlaveNode::new("127.0.0.1", 29107, "sec_pass");
    slave.connect().await.unwrap();
    slave.send_grab(snapshot(42)).unwrap();

    tokio::time::sleep(Duration::from_millis(300)).await;
    let state = master.get_state().expect("legit grab must be stored");
    assert_eq!(state.cursor_line, 42);
}

/// A recorded handshake replayed on a new connection fails: the host's
/// SPAKE2 message is fresh every time, so the old proof no longer fits.
#[tokio::test]
async fn replayed_handshake_rejected() {
    let _master = start_master(29108, "sec_pass").await;

    // Session A: a legitimate handshake, recorded.
    let (mut tx_a, mut rx_a) = raw_connect(29108).await;
    let pake = Pake::start(Role::Slave, "sec_pass");
    let init_a = pake.message.clone();
    tx_a.send(Message::Text(wrap_init("replayer", &init_a))).await.unwrap();
    let challenge_a = match next_rpc(&mut rx_a).await.unwrap() {
        RpcMessage::HandshakeChallenge(c) => c,
        other => panic!("expected challenge, got {:?}", other),
    };
    let keys_a = pake.finish(&challenge_a.pake).unwrap();
    let proof_a = keys_a.my_confirmation();

    // Session B: replay init + proof without knowing the password.
    let (mut tx_b, mut rx_b) = raw_connect(29108).await;
    tx_b.send(Message::Text(wrap_init("replayer", &init_a))).await.unwrap();
    let challenge_b = match next_rpc(&mut rx_b).await.unwrap() {
        RpcMessage::HandshakeChallenge(c) => c,
        other => panic!("expected challenge, got {:?}", other),
    };
    assert_ne!(challenge_a.pake, challenge_b.pake);
    tx_b.send(Message::Text(wrap_proof("replayer", &proof_a))).await.unwrap();
    let accepted = matches!(next_rpc(&mut rx_b).await, Some(RpcMessage::HandshakeResult(r)) if r.accepted);
    assert!(!accepted, "replayed handshake must be rejected");
}

/// A joiner with the wrong password is refused, and finds out itself.
#[tokio::test]
async fn wrong_password_is_refused() {
    let master = start_master(29110, "right_pass").await;
    let slave = SlaveNode::new("127.0.0.1", 29110, "wrong_pass");
    let err = slave.connect().await.unwrap_err().to_string();
    assert!(err.contains("Authentication failed"), "{}", err);
    assert_eq!(master.connected_slave_count(), 0);
}

/// A computer that only pretends to be the host (it answers, but does not
/// know the password) is detected before anything is sent to it.
#[tokio::test]
async fn fake_host_is_detected_by_the_joiner() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:29111").await.unwrap();
    let fake = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let ws = tokio_tungstenite::accept_async(stream).await.unwrap();
        let (mut tx, mut rx) = ws.split();
        let _init = rx.next().await;
        // Plays SPAKE2 with a guessed password and claims success.
        let pake = Pake::start(Role::Master, "guess");
        tx.send(Message::Text(wrap_challenge("fake-host", &pake.message, &"00".repeat(32))))
            .await
            .unwrap();
        // Anything the joiner sends next would arrive here.
        tokio::time::timeout(Duration::from_secs(2), rx.next()).await.ok().flatten()
    });

    let slave = SlaveNode::new("127.0.0.1", 29111, "real_pass");
    let err = slave.connect().await.unwrap_err().to_string();
    assert!(err.contains("Authentication failed"), "{}", err);
    assert!(!slave.is_connected());
    // The joiner never sent its proof to the fake host.
    let next = fake.await.unwrap();
    assert!(
        !matches!(next, Some(Ok(Message::Text(ref t))) if t.contains("HandshakeProof")),
        "joiner must not answer a host that did not prove the password"
    );
}

/// A joiner from before the protocol change gets a clear "update" error.
#[tokio::test]
async fn old_protocol_gets_an_update_message() {
    let _master = start_master(29112, "sec_pass").await;
    let (mut tx, mut rx) = raw_connect(29112).await;
    let old = r#"{"HandshakeInit":{"node_id":"old-node","node_type":"Slave","version":"1.0.1"}}"#;
    tx.send(Message::Text(old.into())).await.unwrap();
    match next_rpc(&mut rx).await {
        Some(RpcMessage::Error { code, message }) => {
            assert_eq!(code, 426);
            assert!(message.contains("update"), "{}", message);
        }
        other => panic!("expected version error, got {:?}", other),
    }
}

/// A client that opens the WebSocket and then says nothing is dropped
/// instead of holding a connection forever.
#[tokio::test]
async fn silent_client_is_dropped() {
    let _master = start_master(29113, "sec_pass").await;
    let (_tx, mut rx) = raw_connect(29113).await;
    let got = tokio::time::timeout(Duration::from_secs(15), rx.next()).await;
    match got {
        Ok(None) | Ok(Some(Err(_))) | Ok(Some(Ok(Message::Close(_)))) => {}
        Err(_) => panic!("master kept a silent connection open"),
        Ok(Some(Ok(m))) => panic!("unexpected message {:?}", m),
    }
}

/// Oversized messages before authentication are refused by the
/// WebSocket layer instead of being buffered.
#[tokio::test]
async fn oversized_handshake_is_refused() {
    let _master = start_master(29114, "sec_pass").await;
    let (mut tx, mut rx) = raw_connect(29114).await;
    let big = format!(
        r#"{{"HandshakeInit":{{"node_id":"n","node_type":"Slave","version":"x","protocol":2,"pake":"{}"}}}}"#,
        "a".repeat(64 * 1024)
    );
    let _ = tx.send(Message::Text(big)).await;
    let got = tokio::time::timeout(Duration::from_secs(3), rx.next()).await;
    if let Ok(Some(Ok(Message::Text(txt)))) = got {
        assert!(!txt.contains("HandshakeChallenge"), "oversized init was answered");
    }
}
