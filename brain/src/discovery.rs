//! LAN discovery: while hosting, answer "who is hosting?" broadcasts from the
//! joining UI so it can list nearby hosts and connect with one click instead
//! of typing the session code. The answer carries no secret — the password is
//! still checked by the normal challenge-response handshake.

use tokio::net::UdpSocket;

/// What the joining UI broadcasts (UDP, same port number as the TCP listener).
pub const QUERY: &[u8] = b"PALMSYNC_DISCOVER_V1";

/// The reply for a discovery packet, or `None` for anything else (the port
/// is open to the LAN, so stray packets are ignored silently).
pub fn reply_for(packet: &[u8], node_id: &str, name: &str, port: u16) -> Option<String> {
    if packet != QUERY {
        return None;
    }
    Some(
        serde_json::json!({
            "palmsync": "host",
            "node_id": node_id,
            "name": name,
            "port": port,
            "version": env!("PALMSYNC_VERSION"),
        })
        .to_string(),
    )
}

/// Private, link-local, loopback or CGNAT (Tailscale) address.
pub fn is_lan(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => {
            let o = v4.octets();
            v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || (o[0] == 100 && (64..=127).contains(&o[1]))
        }
        std::net::IpAddr::V6(v6) => {
            let seg = v6.segments()[0];
            v6.is_loopback() || (seg & 0xfe00) == 0xfc00 || (seg & 0xffc0) == 0xfe80
        }
    }
}

/// Display name of this computer (what the joiner sees in the list).
pub fn computer_name() -> String {
    std::env::var("COMPUTERNAME")
        .ok()
        .filter(|n| !n.trim().is_empty())
        .unwrap_or_else(|| "PalmSync".into())
}

/// Answer discovery queries on `0.0.0.0:<port>` until the daemon exits.
/// Discovery is a convenience: if the port can't be bound, hosting goes on.
pub fn spawn_responder(port: u16, node_id: String) {
    tokio::spawn(async move {
        let socket = match UdpSocket::bind(("0.0.0.0", port)).await {
            Ok(s) => s,
            Err(e) => {
                log::warn!("Discovery disabled — cannot bind UDP {}: {}", port, e);
                return;
            }
        };
        log::info!("Discovery responder on UDP {}", port);
        let name = computer_name();
        let mut buf = [0u8; 64];
        loop {
            match socket.recv_from(&mut buf).await {
                Ok((n, from)) => {
                    // Only answer the local network: never tell the wider
                    // internet this computer's name (or reflect traffic to
                    // a spoofed public address).
                    if !is_lan(from.ip()) {
                        continue;
                    }
                    if let Some(reply) = reply_for(&buf[..n], &node_id, &name, port) {
                        log::debug!("Discovery query from {}", from);
                        let _ = socket.send_to(reply.as_bytes(), from).await;
                    }
                }
                // Windows reports an ICMP "port unreachable" for an earlier
                // reply as an error on the next recv; just keep serving.
                Err(e) => {
                    log::debug!("Discovery recv error: {}", e);
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_exact_query_gets_an_answer() {
        assert!(reply_for(b"hello", "id", "PC", 9001).is_none());
        assert!(reply_for(b"PALMSYNC_DISCOVER_V1\n", "id", "PC", 9001).is_none());

        let reply = reply_for(QUERY, "OFIS-PC-4abc", "OFIS-PC", 9001).unwrap();
        let v: serde_json::Value = serde_json::from_str(&reply).unwrap();
        assert_eq!(v["palmsync"], "host");
        assert_eq!(v["node_id"], "OFIS-PC-4abc");
        assert_eq!(v["name"], "OFIS-PC");
        assert_eq!(v["port"], 9001);
        assert!(!reply.contains("password"));
    }

    #[test]
    fn only_local_networks_are_answered() {
        for ip in ["192.168.1.5", "10.0.0.2", "172.20.1.1", "127.0.0.1", "169.254.3.4", "100.101.1.1", "fe80::1"] {
            assert!(is_lan(ip.parse().unwrap()), "{}", ip);
        }
        for ip in ["8.8.8.8", "100.200.1.1", "2001:4860::8888"] {
            assert!(!is_lan(ip.parse().unwrap()), "{}", ip);
        }
    }

    #[tokio::test]
    async fn responder_answers_over_udp() {
        spawn_responder(29399, "node-x".into());
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;

        let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        client.send_to(QUERY, "127.0.0.1:29399").await.unwrap();
        let mut buf = [0u8; 512];
        let (n, _) = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            client.recv_from(&mut buf),
        )
        .await
        .expect("no discovery reply")
        .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&buf[..n]).unwrap();
        assert_eq!(v["node_id"], "node-x");
    }
}
