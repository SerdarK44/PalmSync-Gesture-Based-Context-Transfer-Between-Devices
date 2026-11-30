use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;

use futures_util::{SinkExt, StreamExt};
use parking_lot::Mutex;
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::tungstenite::Message;

use palmsync_shared::audit;
use palmsync_shared::crypto::{Pake, Role, PROTOCOL_VERSION};
use palmsync_shared::validation::Validator;
use palmsync_shared::{DeviceReport, RpcMessage, StateSnapshot};

/// Log target for device reports. The daemon's logger routes this target to
/// its own file (`cihaz-raporlari.log`) on the host, so problems from every
/// machine in the session are collected in one place.
pub const DEVICE_REPORT_TARGET: &str = "palmsync_report";

/// Write a (sanitized) device report into the host's device-report log.
pub fn log_device_report(r: &DeviceReport) {
    let level = match r.level.as_str() {
        "error" => log::Level::Error,
        "warn" => log::Level::Warn,
        _ => log::Level::Info,
    };
    log::log!(target: DEVICE_REPORT_TARGET, level, "[{}] {}: {}", r.machine, r.source, r.message);
}

use crate::handshake;
use crate::rate_limiter::{RateLimiter, MAX_PAYLOAD_SIZE};
use crate::rpc;

/// A slave that sends nothing (not even its heartbeat ping) for this long is
/// treated as gone. Slaves ping every `slave::HEARTBEAT_INTERVAL`.
pub const SLAVE_IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(45);

#[derive(Clone)]
struct SlaveEntry {
    tx: tokio::sync::mpsc::UnboundedSender<String>,
    /// Which connection owns this entry: a node that reconnects replaces its
    /// old entry, and the old connection's cleanup must not remove the new one.
    conn: u64,
}

static NEXT_CONN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

#[derive(Clone)]
pub struct MasterNode {
    node_id: String,
    password: Arc<str>,
    slaves: Arc<Mutex<HashMap<String, SlaveEntry>>>,
    state: Arc<Mutex<Option<StateSnapshot>>>,
    listen_addr: String,
    conn_limiter: RateLimiter,
    msg_limiter: RateLimiter,
}

impl MasterNode {
    pub fn new(listen_addr: &str, password: &str) -> Self {
        Self::new_with_limits(
            listen_addr,
            password,
            RateLimiter::for_connections(),
            RateLimiter::for_messages(),
        )
    }

    /// Custom rate limits — used by load tests and high-density deployments
    /// (many nodes behind one NAT IP).
    pub fn new_with_limits(
        listen_addr: &str,
        password: &str,
        conn_limiter: RateLimiter,
        msg_limiter: RateLimiter,
    ) -> Self {
        Self {
            node_id: uuid::Uuid::new_v4().to_string(),
            password: Arc::from(password),
            slaves: Arc::new(Mutex::new(HashMap::new())),
            state: Arc::new(Mutex::new(None)),
            listen_addr: listen_addr.to_string(),
            conn_limiter,
            msg_limiter,
        }
    }

    pub fn node_id(&self) -> &str {
        &self.node_id
    }

    pub fn connected_slave_count(&self) -> usize {
        self.slaves.lock().len()
    }

    pub fn get_state(&self) -> Option<StateSnapshot> {
        self.state.lock().clone()
    }

    pub fn set_state(&self, snapshot: StateSnapshot) {
        *self.state.lock() = Some(snapshot);
    }

    pub async fn start(&self) -> anyhow::Result<()> {
        let listener = self.bind_with_retry().await?;
        log::info!(
            "Master {} listening on {}",
            palmsync_shared::short(&self.node_id, 8),
            self.listen_addr
        );

        loop {
            // A failed accept (connection reset before accept, out of
            // handles...) concerns one client only — never stop hosting.
            let (stream, addr) = match listener.accept().await {
                Ok(conn) => conn,
                Err(e) => {
                    log::warn!("Accept failed: {} — still listening", e);
                    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                    continue;
                }
            };

            // Per-IP connection rate limiting (DoS protection)
            if let Err(e) = self.conn_limiter.check(&addr.ip().to_string()) {
                audit::log_security("conn_rate_limit", &addr.to_string());
                log::warn!("Connection from {} rejected: {}", addr, e);
                continue;
            }

            log::info!("Incoming connection from {}", addr);

            let master = self.clone();
            tokio::spawn(async move {
                if let Err(e) = master.handle_connection(stream, addr).await {
                    log::error!("Connection {} error: {}", addr, e);
                }
            });
        }
    }

    /// The port can stay taken for a moment after a previous daemon was
    /// killed (UI restart, update), so retry briefly before giving up.
    async fn bind_with_retry(&self) -> anyhow::Result<TcpListener> {
        let mut attempt = 0;
        loop {
            match TcpListener::bind(&self.listen_addr).await {
                Ok(listener) => return Ok(listener),
                Err(e) if attempt < 10 => {
                    attempt += 1;
                    log::warn!("Cannot bind {} yet: {} — retrying", self.listen_addr, e);
                    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                }
                Err(e) => return Err(e.into()),
            }
        }
    }

    async fn handle_connection(&self, stream: TcpStream, addr: SocketAddr) -> anyhow::Result<()> {
        // Bounded so a client that connects and sends nothing can't pin a task,
        // and capped so nobody can make us buffer more than one snapshot.
        let ws_config = tokio_tungstenite::tungstenite::protocol::WebSocketConfig {
            max_message_size: Some(MAX_PAYLOAD_SIZE),
            max_frame_size: Some(MAX_PAYLOAD_SIZE),
            ..Default::default()
        };
        let upgrade = tokio::time::timeout(
            handshake::STEP_TIMEOUT,
            tokio_tungstenite::accept_async_with_config(stream, Some(ws_config)),
        )
        .await;
        let ws_stream = match upgrade {
            Ok(Ok(ws)) => ws,
            Ok(Err(e)) => {
                // The joining UI's reachability probe connects and closes
                // right away — not an error worth showing on the host.
                log::debug!("Connection {} closed before WebSocket handshake: {}", addr, e);
                return Ok(());
            }
            Err(_) => {
                audit::log_security("handshake_timeout", &addr.to_string());
                return Ok(());
            }
        };
        let (mut ws_tx, mut ws_rx) = ws_stream.split();

        // ── SPAKE2 handshake (see handshake.rs) ──
        // Every step is bounded in time and size: before authentication
        // nobody gets to hold a task or a large buffer.

        // Step 1: HandshakeInit with the joiner's SPAKE2 message
        let Some(first) = handshake_text(&mut ws_rx).await else {
            audit::log_security("handshake_timeout", &addr.to_string());
            return Ok(());
        };
        let init = match rpc::parse_message(&first) {
            Ok(RpcMessage::HandshakeInit(init)) => init,
            _ => {
                let err = rpc::make_error(401, "expected HandshakeInit");
                ws_tx.send(Message::Text(err)).await?;
                return Ok(());
            }
        };

        if Validator::validate_node_id(&init.node_id).is_err() {
            audit::log_security("invalid_node_id", &addr.to_string());
            return Ok(());
        }
        if init.protocol != PROTOCOL_VERSION || init.pake.is_empty() {
            log::warn!(
                "Connection {} uses PalmSync {} (handshake {}), this computer needs handshake {}",
                addr,
                init.version,
                init.protocol,
                PROTOCOL_VERSION
            );
            let err = rpc::make_error(426, handshake::OLD_VERSION_MESSAGE);
            ws_tx.send(Message::Text(err)).await?;
            return Ok(());
        }

        // Step 2: our SPAKE2 message + proof that we know the password
        let pake = Pake::start(Role::Master, &self.password);
        let our_message = pake.message.clone();
        let keys = match pake.finish(&init.pake) {
            Ok(k) => k,
            Err(_) => {
                audit::log_auth(&init.node_id, &addr.to_string(), false);
                return Ok(());
            }
        };
        ws_tx
            .send(Message::Text(handshake::wrap_challenge(
                &self.node_id,
                &our_message,
                &keys.my_confirmation(),
            )))
            .await?;

        // Step 3: the joiner's proof
        let proof_msg = match handshake_text(&mut ws_rx).await.map(|t| rpc::parse_message(&t)) {
            Some(Ok(RpcMessage::HandshakeProof(p))) => p,
            Some(_) => {
                audit::log_auth(&init.node_id, &addr.to_string(), false);
                return Ok(());
            }
            None => {
                // The joiner saw that we did not prove ITS password (it has
                // another one) and hung up, or it timed out.
                audit::log_auth(&init.node_id, &addr.to_string(), false);
                log::warn!(
                    "Rejected handshake from {} ({}): not completed (wrong password?)",
                    init.node_id,
                    addr
                );
                return Ok(());
            }
        };

        // Step 4: verify and answer
        let accepted = proof_msg.node_id == init.node_id && keys.verify_peer(&proof_msg.proof);

        let msg = if accepted {
            format!("Welcome node {}", init.node_id)
        } else {
            handshake::AUTH_FAILED_MESSAGE.to_string()
        };
        ws_tx
            .send(Message::Text(handshake::make_result(
                accepted,
                &msg,
                &self.node_id,
            )))
            .await?;

        audit::log_auth(&init.node_id, &addr.to_string(), accepted);

        if !accepted {
            log::warn!("Rejected handshake from {} ({})", init.node_id, addr);
            return Ok(());
        }

        let slave_node_id = init.node_id.clone();
        log::info!(
            "Slave {} authenticated from {}",
            palmsync_shared::short(&slave_node_id, 8),
            addr
        );
        let (mut sealer, mut opener) = keys.into_channel();

        // Channel for sending messages back to this slave.
        // Payloads are plaintext JSON here; sealed just before the wire.
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        let conn = NEXT_CONN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);

        self.slaves
            .lock()
            .insert(slave_node_id.clone(), SlaveEntry { tx, conn });

        self.broadcast_except(
            &slave_node_id,
            &serde_json::to_string(&RpcMessage::NodeJoined {
                node_id: slave_node_id.clone(),
            })?,
        );

        // Outbound: seal each message with AES-256-GCM before sending
        let fwd_task = tokio::spawn(async move {
            while let Some(msg) = rx.recv().await {
                let sealed = match sealer.seal(&msg) {
                    Ok(s) => s,
                    Err(e) => {
                        log::error!("Outbound seal failed: {}", e);
                        continue;
                    }
                };
                if ws_tx.send(Message::Text(sealed)).await.is_err() {
                    break;
                }
            }
        });

        // Inbound: all post-handshake messages are encrypted envelopes.
        // Slaves ping every few seconds, so a long silence means the link
        // died without a close (Wi-Fi off, sleep) — free the slot.
        loop {
            let msg = match tokio::time::timeout(SLAVE_IDLE_TIMEOUT, ws_rx.next()).await {
                Ok(Some(Ok(msg))) => msg,
                Ok(_) => break,
                Err(_) => {
                    log::warn!(
                        "Slave {} silent for {}s — closing",
                        palmsync_shared::short(&slave_node_id, 8),
                        SLAVE_IDLE_TIMEOUT.as_secs()
                    );
                    break;
                }
            };
            match msg {
                Message::Text(txt) => {
                    if txt.len() > MAX_PAYLOAD_SIZE {
                        audit::log_security("oversized_payload", &slave_node_id);
                        log::warn!(
                            "Dropping oversized payload from {}",
                            palmsync_shared::short(&slave_node_id, 8)
                        );
                        continue;
                    }
                    if self.msg_limiter.check(&slave_node_id).is_err() {
                        audit::log_security("msg_rate_limit", &slave_node_id);
                        log::warn!(
                            "Rate limit hit by {}",
                            palmsync_shared::short(&slave_node_id, 8)
                        );
                        continue;
                    }

                    let txt_str: &str = &txt;
                    match opener.open(txt_str) {
                        Ok(plain) => {
                            if let Ok(rpc_msg) = rpc::parse_message(&plain) {
                                self.handle_rpc(&slave_node_id, rpc_msg);
                            }
                        }
                        Err(e) => {
                            // Replayed, reordered or forged: the stream can
                            // no longer be trusted — end the connection.
                            audit::log_security("decrypt_failed", &slave_node_id);
                            log::warn!(
                                "Undecryptable message from {}: {} — closing",
                                palmsync_shared::short(&slave_node_id, 8),
                                e
                            );
                            break;
                        }
                    }
                }
                Message::Close(_) => break,
                _ => {}
            }
        }

        // Cleanup
        fwd_task.abort();
        {
            let mut slaves = self.slaves.lock();
            if slaves.get(&slave_node_id).is_some_and(|e| e.conn == conn) {
                slaves.remove(&slave_node_id);
            }
        }
        log::info!(
            "Slave {} disconnected",
            palmsync_shared::short(&slave_node_id, 8)
        );

        self.broadcast_except(
            &slave_node_id,
            &serde_json::to_string(&RpcMessage::NodeLeft {
                node_id: slave_node_id.clone(),
            })?,
        );

        Ok(())
    }

    fn handle_rpc(&self, sender_id: &str, msg: RpcMessage) {
        match msg {
            RpcMessage::Grab(snapshot) => {
                if let Err(e) = Validator::validate_snapshot(&snapshot) {
                    audit::log_security("invalid_snapshot", sender_id);
                    log::warn!(
                        "Rejected invalid snapshot from {}: {}",
                        palmsync_shared::short(sender_id, 8),
                        e
                    );
                    return;
                }
                log::info!(
                    "GRAB from {} — {}:{} line {}",
                    palmsync_shared::short(sender_id, 8),
                    snapshot.project_path,
                    snapshot.file_name,
                    snapshot.cursor_line,
                );
                audit::log_sync(sender_id, "grab", &snapshot.file_name);
                *self.state.lock() = Some(snapshot);
            }
            RpcMessage::RequestDrop => {
                log::info!("DROP requested by {}", palmsync_shared::short(sender_id, 8));
                audit::log_sync(sender_id, "drop_request", "");
                let snapshot = self.state.lock().clone();
                let resp = rpc::make_drop_response(snapshot);
                if let Some(slave) = self.slaves.lock().get(sender_id) {
                    let _ = slave.tx.send(resp);
                }
            }
            RpcMessage::Report(report) => match Validator::sanitize_report(&report) {
                Ok(r) => log_device_report(&r),
                Err(e) => {
                    log::warn!(
                        "Rejected device report from {}: {}",
                        palmsync_shared::short(sender_id, 8),
                        e
                    );
                }
            },
            RpcMessage::Ping => {
                if let Some(slave) = self.slaves.lock().get(sender_id) {
                    let _ = slave.tx.send(rpc::make_pong());
                }
            }
            _ => {}
        }
    }

    fn broadcast_except(&self, exclude_id: &str, msg: &str) {
        let slaves = self.slaves.lock();
        for (id, entry) in slaves.iter() {
            if id != exclude_id {
                let _ = entry.tx.send(msg.to_string());
            }
        }
    }
}

/// Next handshake message: text, small, and within the step timeout.
async fn handshake_text<S>(rx: &mut S) -> Option<String>
where
    S: futures_util::Stream<Item = Result<Message, tokio_tungstenite::tungstenite::Error>> + Unpin,
{
    match tokio::time::timeout(handshake::STEP_TIMEOUT, rx.next()).await {
        Ok(Some(Ok(Message::Text(t)))) if t.len() <= handshake::MAX_HANDSHAKE_MESSAGE => Some(t.to_string()),
        _ => None,
    }
}
