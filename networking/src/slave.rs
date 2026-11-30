use std::sync::Arc;

use futures_util::{SinkExt, StreamExt};
use parking_lot::Mutex;
use tokio::sync::{mpsc, oneshot};
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::Message;

use palmsync_shared::crypto::{Pake, Role};
use palmsync_shared::validation::Validator;
use palmsync_shared::{DeviceReport, HandshakeResponse, RpcMessage, StateSnapshot};

use crate::handshake::{self, wrap_init, wrap_proof};
use crate::rate_limiter::MAX_PAYLOAD_SIZE;
use crate::rpc;

/// How often the slave pings the master while connected.
pub const HEARTBEAT_INTERVAL: std::time::Duration = std::time::Duration::from_secs(10);
/// No message from the master for this long = the link is dead.
pub const DEAD_AFTER: std::time::Duration = std::time::Duration::from_secs(30);
const CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
const DROP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// The DROP request waiting for its answer.
#[derive(Default)]
struct DropWait {
    /// Where the next answer goes.
    waiting: Option<oneshot::Sender<Option<StateSnapshot>>>,
    /// Requests that timed out on this connection: their answers may still
    /// arrive (in order) and must not be taken for a later request's.
    stale: u32,
}

#[derive(Clone)]
pub struct SlaveNode {
    node_id: String,
    master_url: String,
    password: Arc<str>,
    outbound_tx: Arc<Mutex<Option<mpsc::UnboundedSender<String>>>>,
    drop_wait: Arc<Mutex<DropWait>>,
    connected: Arc<Mutex<bool>>,
    shutdown: Arc<tokio::sync::Notify>,
}

impl SlaveNode {
    pub fn new(master_addr: &str, master_port: u16, password: &str) -> Self {
        Self {
            node_id: uuid::Uuid::new_v4().to_string(),
            master_url: format!("ws://{}:{}", master_addr, master_port),
            password: Arc::from(password),
            outbound_tx: Arc::new(Mutex::new(None)),
            drop_wait: Arc::new(Mutex::new(DropWait::default())),
            connected: Arc::new(Mutex::new(false)),
            shutdown: Arc::new(tokio::sync::Notify::new()),
        }
    }

    /// Close the connection: stops both background tasks so the
    /// underlying TCP stream is dropped and the master cleans up.
    pub fn disconnect(&self) {
        *self.outbound_tx.lock() = None; // ends the send task
                                         // notify_one stores a permit, so the inbound task shuts down even
                                         // if it has not reached its select await yet
        self.shutdown.notify_one();
        *self.connected.lock() = false;
    }

    pub fn node_id(&self) -> &str {
        &self.node_id
    }

    pub fn is_connected(&self) -> bool {
        *self.connected.lock()
    }

    pub async fn connect(&self) -> anyhow::Result<HandshakeResponse> {
        log::info!("Connecting to master at {}", self.master_url);

        let ws_config = WebSocketConfig {
            max_message_size: Some(MAX_PAYLOAD_SIZE),
            max_frame_size: Some(MAX_PAYLOAD_SIZE),
            ..Default::default()
        };
        let (ws_stream, _) = tokio::time::timeout(
            CONNECT_TIMEOUT,
            tokio_tungstenite::connect_async_with_config(&*self.master_url, Some(ws_config), false),
        )
        .await
        .map_err(|_| anyhow::anyhow!("connection to master timed out"))??;
        let (mut ws_tx, mut ws_rx) = ws_stream.split();

        // ── SPAKE2 handshake (see handshake.rs) ──

        // Step 1: identity + our SPAKE2 message (nothing guessable offline)
        let pake = Pake::start(Role::Slave, &self.password);
        ws_tx
            .send(Message::Text(wrap_init(&self.node_id, &pake.message)))
            .await?;

        // Step 2: the host's SPAKE2 message and its proof of the password
        let challenge = match next_handshake_message(&mut ws_rx).await? {
            RpcMessage::HandshakeChallenge(c) => c,
            RpcMessage::Error { message, .. } => {
                return Err(anyhow::anyhow!("handshake rejected: {}", message))
            }
            _ => return Err(anyhow::anyhow!("expected HandshakeChallenge")),
        };
        if challenge.pake.is_empty() {
            return Err(anyhow::anyhow!(
                "handshake rejected: {} (the host runs an older PalmSync)",
                handshake::OLD_VERSION_MESSAGE
            ));
        }
        let keys = pake.finish(&challenge.pake)?;
        if !keys.verify_peer(&challenge.confirm) {
            // Wrong password here — or this is not the computer we meant to
            // join. Either way nothing is sent to it.
            return Err(anyhow::anyhow!(
                "{} (the host could not prove the password: wrong password, or not the expected computer)",
                handshake::AUTH_FAILED_MESSAGE
            ));
        }

        // Step 3: our proof
        ws_tx
            .send(Message::Text(wrap_proof(&self.node_id, &keys.my_confirmation())))
            .await?;

        // Step 4: accept / reject
        let hs_resp = match next_handshake_message(&mut ws_rx).await? {
            RpcMessage::HandshakeResult(resp) => resp,
            _ => return Err(anyhow::anyhow!("unexpected response during handshake")),
        };

        if !hs_resp.accepted {
            return Err(anyhow::anyhow!("Handshake rejected: {}", hs_resp.message));
        }

        log::info!(
            "Authenticated with master {}",
            palmsync_shared::short(&hs_resp.master_node_id, 8)
        );
        let (mut sealer, mut opener) = keys.into_channel();
        // A new connection: answers owed on the old one will never come.
        *self.drop_wait.lock() = DropWait::default();
        *self.connected.lock() = true;

        // Outbound channel: plaintext JSON in, sealed on the wire
        let (tx, mut rx) = mpsc::unbounded_channel::<String>();
        let ping_tx = tx.clone();
        *self.outbound_tx.lock() = Some(tx);

        let send_task = tokio::spawn(async move {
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

        // Inbound: all post-handshake messages are encrypted envelopes
        let connected = self.connected.clone();
        let drop_wait = self.drop_wait.clone();
        let shutdown = self.shutdown.clone();

        tokio::spawn(async move {
            // A silently dropped link (Wi-Fi off, laptop asleep) never closes
            // the socket, so the read would wait forever and the reconnect
            // loop would never run. Ping regularly and give up when the master
            // has been silent for too long.
            let mut heartbeat = tokio::time::interval(HEARTBEAT_INTERVAL);
            let mut last_seen = tokio::time::Instant::now();
            loop {
                let msg = tokio::select! {
                    m = ws_rx.next() => match m {
                        Some(Ok(m)) => m,
                        _ => break,
                    },
                    _ = heartbeat.tick() => {
                        if last_seen.elapsed() > DEAD_AFTER {
                            log::warn!("Master silent for {}s — dropping the link", DEAD_AFTER.as_secs());
                            break;
                        }
                        let _ = ping_tx.send(rpc::make_ping());
                        continue;
                    }
                    _ = shutdown.notified() => break,
                };
                last_seen = tokio::time::Instant::now();
                match msg {
                    Message::Text(txt) => {
                        let txt_str: &str = &txt;
                        let plain = match opener.open(txt_str) {
                            Ok(p) => p,
                            Err(e) => {
                                // Replayed, reordered or forged: stop trusting
                                // this stream; the reconnect loop starts over.
                                log::warn!("Undecryptable message from master: {} — closing", e);
                                break;
                            }
                        };
                        if let Ok(rpc_msg) = rpc::parse_message(&plain) {
                            match rpc_msg {
                                RpcMessage::DropResponse(snap) => {
                                    // Validate before trusting network data
                                    let snap =
                                        snap.filter(|s| match Validator::validate_snapshot(s) {
                                            Ok(()) => true,
                                            Err(e) => {
                                                log::warn!("Rejected invalid drop snapshot: {}", e);
                                                false
                                            }
                                        });
                                    let mut wait = drop_wait.lock();
                                    if wait.stale > 0 {
                                        // The late answer of a request that
                                        // already timed out.
                                        wait.stale -= 1;
                                        log::debug!("Ignoring late DROP answer");
                                    } else if let Some(w) = wait.waiting.take() {
                                        let _ = w.send(snap);
                                    } else {
                                        log::warn!("Ignoring DROP answer nobody asked for");
                                    }
                                }
                                RpcMessage::Pong => {
                                    log::debug!("Pong received");
                                }
                                RpcMessage::NodeJoined { node_id } => {
                                    log::info!(
                                        "Node {} joined the network",
                                        palmsync_shared::short(&node_id, 8)
                                    );
                                }
                                RpcMessage::NodeLeft { node_id } => {
                                    log::info!(
                                        "Node {} left the network",
                                        palmsync_shared::short(&node_id, 8)
                                    );
                                }
                                _ => {}
                            }
                        }
                    }
                    Message::Close(_) => break,
                    _ => {}
                }
            }

            *connected.lock() = false;
            send_task.abort();
            log::warn!("Disconnected from master");
        });

        Ok(hs_resp)
    }

    pub fn send_grab(&self, snapshot: StateSnapshot) -> anyhow::Result<()> {
        Validator::validate_snapshot(&snapshot)?;
        let tx = self.outbound_tx.lock();
        let tx = tx
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("not connected"))?;
        tx.send(rpc::make_grab(snapshot))?;
        Ok(())
    }

    /// Send a problem report to the host (fire-and-forget, like GRAB).
    pub fn send_report(&self, report: DeviceReport) -> anyhow::Result<()> {
        let report = Validator::sanitize_report(&report)?;
        let tx = self.outbound_tx.lock();
        let tx = tx
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("not connected"))?;
        tx.send(serde_json::to_string(&RpcMessage::Report(report))?)?;
        Ok(())
    }

    /// Ask the host for its latest snapshot. Each request gets its own
    /// answer: a late answer to an earlier, timed-out request is never
    /// returned for this one.
    pub async fn request_drop(&self) -> anyhow::Result<Option<StateSnapshot>> {
        let (answer_tx, answer_rx) = oneshot::channel();
        {
            let tx = self.outbound_tx.lock();
            let tx = tx
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("not connected"))?;
            let mut wait = self.drop_wait.lock();
            if wait.waiting.take().is_some() {
                // An unanswered request is still out: its answer comes first.
                wait.stale += 1;
            }
            wait.waiting = Some(answer_tx);
            tx.send(rpc::make_drop_request())?;
        }

        match tokio::time::timeout(DROP_TIMEOUT, answer_rx).await {
            Ok(Ok(snapshot)) => Ok(snapshot),
            Ok(Err(_)) => Err(anyhow::anyhow!("connection closed before the DROP answer")),
            Err(_) => {
                let mut wait = self.drop_wait.lock();
                if wait.waiting.take().is_some() {
                    wait.stale += 1;
                }
                Err(anyhow::anyhow!("drop request timed out"))
            }
        }
    }

    pub fn send_ping(&self) -> anyhow::Result<()> {
        let tx = self.outbound_tx.lock();
        let tx = tx
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("not connected"))?;
        tx.send(rpc::make_ping())?;
        Ok(())
    }
}

/// Next handshake message, bounded in time and size (a host that stalls
/// cannot hang the reconnect loop).
async fn next_handshake_message<S>(rx: &mut S) -> anyhow::Result<RpcMessage>
where
    S: futures_util::Stream<Item = Result<Message, tokio_tungstenite::tungstenite::Error>> + Unpin,
{
    let msg = tokio::time::timeout(handshake::STEP_TIMEOUT, rx.next())
        .await
        .map_err(|_| anyhow::anyhow!("handshake timed out"))?
        .ok_or_else(|| anyhow::anyhow!("connection closed during handshake"))??;
    match msg {
        Message::Text(txt) if txt.len() <= handshake::MAX_HANDSHAKE_MESSAGE => {
            Ok(rpc::parse_message(&txt)?)
        }
        Message::Text(_) => Err(anyhow::anyhow!("handshake message too large")),
        _ => Err(anyhow::anyhow!("unexpected message type during handshake")),
    }
}
