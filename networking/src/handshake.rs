//! Handshake messages (protocol 2, SPAKE2 — see `palmsync_shared::crypto`).
//!
//! ```text
//! joiner -> host : Init      { node_id, protocol, pake: A }
//! host -> joiner : Challenge { master_node_id, pake: B, confirm: host tag }
//!                  joiner checks the host tag (host knows the password)
//! joiner -> host : Proof     { node_id, proof: joiner tag }
//!                  host checks the joiner tag
//! host -> joiner : Result    { accepted }
//! ```

use palmsync_shared::crypto::PROTOCOL_VERSION;
use palmsync_shared::{
    HandshakeChallenge, HandshakeInit, HandshakeProof, HandshakeResponse, NodeType, RpcMessage,
};

/// Bound on every handshake step, so a peer that connects and then says
/// nothing cannot hold a connection (and its task) open.
pub const STEP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Largest handshake message accepted (they are a few hundred bytes).
pub const MAX_HANDSHAKE_MESSAGE: usize = 4 * 1024;

/// What the host says when the joiner speaks an older protocol.
pub const OLD_VERSION_MESSAGE: &str =
    "PalmSync version mismatch: update PalmSync on both computers";

/// Error text when key confirmation fails. The tray app recognises it.
pub const AUTH_FAILED_MESSAGE: &str = "Authentication failed: invalid proof";

pub fn wrap_init(node_id: &str, pake: &str) -> String {
    serde_json::to_string(&RpcMessage::HandshakeInit(HandshakeInit {
        node_id: node_id.to_string(),
        node_type: NodeType::Slave,
        version: env!("PALMSYNC_VERSION").to_string(),
        protocol: PROTOCOL_VERSION,
        pake: pake.to_string(),
    }))
    .unwrap()
}

pub fn wrap_challenge(master_node_id: &str, pake: &str, confirm: &str) -> String {
    serde_json::to_string(&RpcMessage::HandshakeChallenge(HandshakeChallenge {
        nonce: String::new(),
        master_node_id: master_node_id.to_string(),
        pake: pake.to_string(),
        confirm: confirm.to_string(),
    }))
    .unwrap()
}

pub fn wrap_proof(node_id: &str, proof: &str) -> String {
    serde_json::to_string(&RpcMessage::HandshakeProof(HandshakeProof {
        node_id: node_id.to_string(),
        proof: proof.to_string(),
    }))
    .unwrap()
}

pub fn make_result(accepted: bool, message: &str, master_node_id: &str) -> String {
    serde_json::to_string(&RpcMessage::HandshakeResult(HandshakeResponse {
        accepted,
        message: message.to_string(),
        master_node_id: master_node_id.to_string(),
    }))
    .unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn init_carries_the_protocol_version_and_no_password_material() {
        let json = wrap_init("node-1", "abcd");
        match serde_json::from_str::<RpcMessage>(&json).unwrap() {
            RpcMessage::HandshakeInit(i) => {
                assert_eq!(i.protocol, PROTOCOL_VERSION);
                assert_eq!(i.pake, "abcd");
            }
            _ => panic!("expected init"),
        }
    }

    #[test]
    fn old_init_without_protocol_parses_as_version_zero() {
        let old = r#"{"HandshakeInit":{"node_id":"n","node_type":"Slave","version":"1.0.1"}}"#;
        match serde_json::from_str::<RpcMessage>(old).unwrap() {
            RpcMessage::HandshakeInit(i) => assert_eq!(i.protocol, 0),
            _ => panic!("expected init"),
        }
    }
}
