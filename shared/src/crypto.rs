//! Session security.
//!
//! **Handshake — SPAKE2 (a PAKE).** Both computers prove they know the
//! shared password without sending anything derived from it that could be
//! tested offline: someone who records the handshake (or every message of a
//! session) cannot try password guesses against it, and an active attacker
//! gets exactly one guess per connection attempt. Each side also proves it
//! derived the same key (key confirmation), so the joining computer knows
//! it reached a host that really has the password — not a look-alike that
//! only answered on the network.
//!
//! **Transport — per-connection AES-256-GCM.** Every connection gets fresh
//! keys, one per direction. Nonces are message counters, so a recorded
//! message cannot be replayed, reordered, or reflected back to its sender.

use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes256Gcm, Key, Nonce};
use hkdf::Hkdf;
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use spake2::{Ed25519Group, Identity, Password, Spake2};

/// Handshake protocol version. Version 1 (SHA-256 challenge-response with a
/// password-derived static key) is no longer accepted.
pub const PROTOCOL_VERSION: u32 = 2;

const ID_SLAVE: &[u8] = b"palmsync-v2-joiner";
const ID_MASTER: &[u8] = b"palmsync-v2-host";

/// Encrypted wire envelope. AES-256-GCM is authenticated encryption:
/// the GCM tag (appended to ciphertext) provides both confidentiality
/// and integrity, so no separate HMAC is needed.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EncryptedMessage {
    /// 12-byte nonce (4 zero bytes + 64-bit big-endian message counter), hex
    pub nonce: String,
    /// ciphertext + GCM tag, hex encoded
    pub ciphertext: String,
}

/// Which end of the connection this is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    /// The joining computer (WebSocket client).
    Slave,
    /// The hosting computer (WebSocket server).
    Master,
}

/// One side of a SPAKE2 exchange in progress.
pub struct Pake {
    role: Role,
    state: Spake2<Ed25519Group>,
    /// Our SPAKE2 message for the other side, hex encoded.
    pub message: String,
}

impl Pake {
    pub fn start(role: Role, password: &str) -> Self {
        let pw = Password::new(password.as_bytes());
        let (a, b) = (Identity::new(ID_SLAVE), Identity::new(ID_MASTER));
        let (state, msg) = match role {
            Role::Slave => Spake2::<Ed25519Group>::start_a(&pw, &a, &b),
            Role::Master => Spake2::<Ed25519Group>::start_b(&pw, &a, &b),
        };
        Self {
            role,
            state,
            message: hex::encode(msg),
        }
    }

    /// Combine with the other side's message. Succeeds whatever the password
    /// was — whether both sides share it is only known after the
    /// confirmation tags are compared ([`SessionKeys::verify_peer`]).
    pub fn finish(self, peer_message: &str) -> anyhow::Result<SessionKeys> {
        let peer = hex::decode(peer_message).map_err(|_| anyhow::anyhow!("malformed handshake message"))?;
        let shared = self
            .state
            .finish(&peer)
            .map_err(|e| anyhow::anyhow!("handshake failed: {:?}", e))?;
        Ok(SessionKeys::derive(self.role, &shared))
    }
}

/// Keys of one authenticated connection.
pub struct SessionKeys {
    role: Role,
    slave_confirm: [u8; 32],
    master_confirm: [u8; 32],
    slave_to_master: [u8; 32],
    master_to_slave: [u8; 32],
}

type HmacSha256 = Hmac<Sha256>;

impl SessionKeys {
    fn derive(role: Role, shared: &[u8]) -> Self {
        let hk = Hkdf::<Sha256>::new(Some(b"palmsync-v2"), shared);
        let okm = |label: &[u8]| {
            let mut k = [0u8; 32];
            hk.expand(label, &mut k).expect("32 bytes is a valid HKDF length");
            k
        };
        Self {
            role,
            slave_confirm: okm(b"confirm joiner"),
            master_confirm: okm(b"confirm host"),
            slave_to_master: okm(b"key joiner->host"),
            master_to_slave: okm(b"key host->joiner"),
        }
    }

    fn tag(key: &[u8; 32]) -> HmacSha256 {
        let mut mac = <HmacSha256 as Mac>::new_from_slice(key).expect("HMAC takes any key length");
        mac.update(b"palmsync-v2 key confirmation");
        mac
    }

    /// Our key-confirmation tag, hex encoded, for the other side.
    pub fn my_confirmation(&self) -> String {
        let key = match self.role {
            Role::Slave => &self.slave_confirm,
            Role::Master => &self.master_confirm,
        };
        hex::encode(Self::tag(key).finalize().into_bytes())
    }

    /// Did the other side derive the same key, i.e. does it know the
    /// password? Constant-time comparison.
    pub fn verify_peer(&self, confirmation: &str) -> bool {
        let key = match self.role {
            Role::Slave => &self.master_confirm,
            Role::Master => &self.slave_confirm,
        };
        match hex::decode(confirmation) {
            Ok(bytes) => Self::tag(key).verify_slice(&bytes).is_ok(),
            Err(_) => false,
        }
    }

    /// Split into the sealing (outgoing) and opening (incoming) halves.
    pub fn into_channel(self) -> (Sealer, Opener) {
        let (send, recv) = match self.role {
            Role::Slave => (self.slave_to_master, self.master_to_slave),
            Role::Master => (self.master_to_slave, self.slave_to_master),
        };
        (Sealer::new(&send), Opener::new(&recv))
    }
}

fn nonce_for(counter: u64) -> [u8; 12] {
    let mut n = [0u8; 12];
    n[4..].copy_from_slice(&counter.to_be_bytes());
    n
}

/// Encrypts outgoing messages of one connection, in order.
pub struct Sealer {
    cipher: Aes256Gcm,
    counter: u64,
}

impl Sealer {
    fn new(key: &[u8; 32]) -> Self {
        Self {
            cipher: Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(key)),
            counter: 0,
        }
    }

    pub fn encrypt(&mut self, plaintext: &[u8]) -> anyhow::Result<EncryptedMessage> {
        let nonce = nonce_for(self.counter);
        self.counter = self
            .counter
            .checked_add(1)
            .ok_or_else(|| anyhow::anyhow!("message counter exhausted"))?;
        let ciphertext = self
            .cipher
            .encrypt(Nonce::from_slice(&nonce), plaintext)
            .map_err(|e| anyhow::anyhow!("encryption failed: {}", e))?;
        Ok(EncryptedMessage {
            nonce: hex::encode(nonce),
            ciphertext: hex::encode(ciphertext),
        })
    }

    /// Encrypt a JSON RPC string into a wire-ready envelope JSON.
    pub fn seal(&mut self, plaintext_json: &str) -> anyhow::Result<String> {
        let env = self.encrypt(plaintext_json.as_bytes())?;
        Ok(serde_json::to_string(&env)?)
    }
}

/// Decrypts incoming messages of one connection. Only the next message in
/// sequence is accepted: replayed, reordered, dropped-then-injected or
/// reflected messages fail.
pub struct Opener {
    cipher: Aes256Gcm,
    next: u64,
}

impl Opener {
    fn new(key: &[u8; 32]) -> Self {
        Self {
            cipher: Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(key)),
            next: 0,
        }
    }

    pub fn decrypt(&mut self, msg: &EncryptedMessage) -> anyhow::Result<Vec<u8>> {
        let nonce = hex::decode(&msg.nonce)?;
        if nonce.as_slice() != nonce_for(self.next) {
            anyhow::bail!("unexpected message sequence number (replayed or reordered)");
        }
        let ciphertext = hex::decode(&msg.ciphertext)?;
        let plain = self
            .cipher
            .decrypt(Nonce::from_slice(&nonce), ciphertext.as_ref())
            .map_err(|_| anyhow::anyhow!("decryption failed: bad key or tampered message"))?;
        self.next += 1;
        Ok(plain)
    }

    /// Decrypt a wire envelope JSON back into the inner JSON string.
    pub fn open(&mut self, envelope_json: &str) -> anyhow::Result<String> {
        let env: EncryptedMessage = serde_json::from_str(envelope_json)?;
        let plain = self.decrypt(&env)?;
        Ok(String::from_utf8(plain)?)
    }
}

/// Run both sides of a handshake in memory (tests, benchmarks).
pub fn paired_keys(slave_password: &str, master_password: &str) -> anyhow::Result<(SessionKeys, SessionKeys)> {
    let s = Pake::start(Role::Slave, slave_password);
    let m = Pake::start(Role::Master, master_password);
    let (s_msg, m_msg) = (s.message.clone(), m.message.clone());
    Ok((s.finish(&m_msg)?, m.finish(&s_msg)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_password_confirms_both_ways() {
        let (s, m) = paired_keys("K7QM2ZPA", "K7QM2ZPA").unwrap();
        assert!(m.verify_peer(&s.my_confirmation()));
        assert!(s.verify_peer(&m.my_confirmation()));
    }

    #[test]
    fn wrong_password_fails_confirmation_both_ways() {
        let (s, m) = paired_keys("right", "wrong").unwrap();
        assert!(!m.verify_peer(&s.my_confirmation()));
        assert!(!s.verify_peer(&m.my_confirmation()));
    }

    #[test]
    fn a_side_cannot_confirm_with_its_own_tag() {
        // Reflecting the host's tag back must not authenticate the joiner.
        let (s, m) = paired_keys("pw", "pw").unwrap();
        assert!(!m.verify_peer(&m.my_confirmation()));
        assert!(!s.verify_peer(&s.my_confirmation()));
    }

    #[test]
    fn messages_flow_both_ways() {
        let (s, m) = paired_keys("pw", "pw").unwrap();
        let (mut s_seal, mut s_open) = s.into_channel();
        let (mut m_seal, mut m_open) = m.into_channel();
        let wire = s_seal.seal(r#"{"Ping":null}"#).unwrap();
        assert!(!wire.contains("Ping"));
        assert_eq!(m_open.open(&wire).unwrap(), r#"{"Ping":null}"#);
        let back = m_seal.seal("pong").unwrap();
        assert_eq!(s_open.open(&back).unwrap(), "pong");
    }

    #[test]
    fn replay_reorder_and_reflection_are_rejected() {
        let (s, m) = paired_keys("pw", "pw").unwrap();
        let (mut s_seal, mut s_open) = s.into_channel();
        let (_m_seal, mut m_open) = m.into_channel();
        let first = s_seal.seal("one").unwrap();
        let second = s_seal.seal("two").unwrap();
        // Reordered
        assert!(m_open.open(&second).is_err());
        assert_eq!(m_open.open(&first).unwrap(), "one");
        // Replayed
        assert!(m_open.open(&first).is_err());
        assert_eq!(m_open.open(&second).unwrap(), "two");
        // Reflected back to its sender (other direction key)
        let third = s_seal.seal("three").unwrap();
        assert!(s_open.open(&third).is_err());
    }

    #[test]
    fn connections_get_independent_keys() {
        let (s1, m1) = paired_keys("pw", "pw").unwrap();
        let (_s2, m2) = paired_keys("pw", "pw").unwrap();
        let (mut seal1, _) = s1.into_channel();
        let (_, mut open2) = m2.into_channel();
        let wire = seal1.seal("secret").unwrap();
        // A message from one session is useless in another.
        assert!(open2.open(&wire).is_err());
        let (_, mut open1) = m1.into_channel();
        assert_eq!(open1.open(&wire).unwrap(), "secret");
    }

    #[test]
    fn tampered_ciphertext_fails() {
        let (s, m) = paired_keys("pw", "pw").unwrap();
        let (mut seal, _) = s.into_channel();
        let (_, mut open) = m.into_channel();
        let mut env = seal.encrypt(b"authentic").unwrap();
        let mut chars: Vec<char> = env.ciphertext.chars().collect();
        chars[0] = if chars[0] == 'a' { 'b' } else { 'a' };
        env.ciphertext = chars.into_iter().collect();
        assert!(open.decrypt(&env).is_err());
    }

    #[test]
    fn transcript_reveals_nothing_reusable() {
        // The handshake messages differ every time, even for one password.
        let a = Pake::start(Role::Slave, "pw").message;
        let b = Pake::start(Role::Slave, "pw").message;
        assert_ne!(a, b);
        assert!(Pake::start(Role::Master, "pw").finish("zz").is_err());
    }
}
