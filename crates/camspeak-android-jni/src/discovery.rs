//! UDP LAN broadcast discovery for finding CamSpeak PC hosts on the same Wi-Fi network.

use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::net::UdpSocket;
use std::time::{Duration, Instant};

const DISCOVERY_PORT: u16 = 47822;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscoveredHost {
    pub host_name: String,
    pub ip: String,
    pub port: u16,
}

#[derive(Debug, Deserialize)]
struct DiscoveryReply {
    service: Option<String>,
    host_name: Option<String>,
    ip: Option<String>,
    port: Option<u16>,
}

pub fn discover_lan_hosts(timeout_ms: u64) -> Vec<DiscoveredHost> {
    let mut found = Vec::new();
    let mut seen = HashSet::new();

    let sock = match UdpSocket::bind("0.0.0.0:0") {
        Ok(s) => s,
        Err(_) => return found,
    };
    let _ = sock.set_broadcast(true);
    let _ = sock.set_read_timeout(Some(Duration::from_millis(120)));

    let probe = b"CAMSPEAK_DISCOVER_V1";
    let _ = sock.send_to(probe, ("255.255.255.255", DISCOVERY_PORT));

    let deadline = Instant::now() + Duration::from_millis(timeout_ms.clamp(250, 3000));
    let mut buf = [0u8; 1024];

    while Instant::now() < deadline {
        match sock.recv_from(&mut buf) {
            Ok((len, src)) => {
                if let Ok(reply) = serde_json::from_slice::<DiscoveryReply>(&buf[..len]) {
                    if reply.service.as_deref() == Some("camspeak") {
                        let ip = reply.ip.unwrap_or_else(|| src.ip().to_string());
                        let port = reply.port.unwrap_or(47820);
                        let key = format!("{ip}:{port}");
                        if seen.insert(key) {
                            found.push(DiscoveredHost {
                                host_name: reply.host_name.unwrap_or_else(|| ip.clone()),
                                ip,
                                port,
                            });
                        }
                    }
                }
            }
            Err(_) => {
                // Re-send one extra broadcast halfway through to overcome Wi-Fi multicast loss.
                let _ = sock.send_to(probe, ("255.255.255.255", DISCOVERY_PORT));
            }
        }
    }

    found
}
