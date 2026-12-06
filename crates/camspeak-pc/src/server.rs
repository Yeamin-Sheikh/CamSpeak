//! Encrypted TCP streaming server (accepts both Wi-Fi LAN and USB ADB-reversed connections)
//! plus lightweight UDP LAN discovery responder.
//!
//! Guardrails built into this module:
//! - Mutual X25519 + HKDF-SHA256 + HMAC-SHA256 handshake before accepting ANY video/audio frames.
//! - Per-IP brute-force rate limiting (15s lockout after 5 consecutive bad PIN attempts).
//! - ChaCha20-Poly1305 AEAD verification + monotonic sequence anti-replay on every frame.
//! - 6-second link watchdog that immediately blanks the virtual camera to standby on drop.
//! - Dedicated decode thread so Media Foundation H.264 decoding never blocks network audio I/O.

use crate::decoder::{H264Decoder, rotate_nv12};
use crate::qr::discover_lan_ipv4s;
use crate::state::{AppState, H264PreviewFrame, PreviewFrame};
use crate::vcam_host::VcamHost;
use camspeak_core::crypto::{
    HandshakeState, Role, SessionCipher, decode_nonce_hex, generate_session_id, verify_mac_hex,
};
use camspeak_core::error::{CamSpeakError, Result};
use camspeak_core::protocol::{
    AudioFrameMeta, AuthResultPayload, AuthVerifyPayload, ClientHelloPayload, ControlAckPayload,
    ControlCommand, DeviceCapabilitiesPayload, GoodbyePayload, HEADER_SIZE, MessageType,
    PROTOCOL_VERSION, PacketHeader, ServerHelloPayload, VideoConfigMeta,
};
use camspeak_core::stats::ConnectionState;
use camspeak_core::vcam_shm::{blit_nv12_aspect_fit, flip_nv12_horizontal, nv12_to_rgb24};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicU16, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::mpsc;

pub const DISCOVERY_UDP_PORT: u16 = 47822;
const HEARTBEAT_TIMEOUT_SECS: u64 = 6;
const MAX_AUTH_FAILURES: u32 = 5;
const AUTH_LOCKOUT_SECS: u64 = 15;

struct RateLimiter {
    entries: HashMap<IpAddr, (u32, Instant)>,
}

impl RateLimiter {
    fn new() -> Self {
        Self {
            entries: HashMap::new(),
        }
    }

    fn is_blocked(&mut self, ip: IpAddr) -> bool {
        if let Some((fails, until)) = self.entries.get(&ip) {
            if *fails >= MAX_AUTH_FAILURES {
                if Instant::now() < *until {
                    return true;
                }
                self.entries.remove(&ip);
            }
        }
        false
    }

    fn record_failure(&mut self, ip: IpAddr) {
        let entry = self
            .entries
            .entry(ip)
            .or_insert((0, Instant::now() + Duration::from_secs(AUTH_LOCKOUT_SECS)));
        entry.0 += 1;
        entry.1 = Instant::now() + Duration::from_secs(AUTH_LOCKOUT_SECS);
    }

    fn clear(&mut self, ip: IpAddr) {
        self.entries.remove(&ip);
    }
}

enum DecodeMsg {
    Config {
        meta: VideoConfigMeta,
        sps_pps: Vec<u8>,
    },
    Frame {
        annex_b: Vec<u8>,
        pts_us: u64,
    },
    Shutdown,
}

/// Spawns the UDP LAN discovery responder + periodic presence beacon + Wake-on-Meeting watcher.
///
/// How zero-friction meeting auto-connect works:
/// 1. Every 3 seconds while listening, broadcasts a tiny `CAMSPEAK_ANNOUNCE_V1` packet on UDP 47822
///    so an open Android app on the same Wi-Fi learns this PC's current IP immediately.
/// 2. Every 500 ms, checks `vcam.active_clients()`. The instant Google Meet, Zoom, Discord, or OBS
///    opens `CamSpeak Camera` while no phone is streaming yet, wakes any attached USB phone via ADB
///    AND broadcasts `CAMSPEAK_WAKE_V1` over Wi-Fi so the phone auto-connects in under a second.
pub fn spawn_discovery_responder(state: Arc<AppState>, vcam: Arc<VcamHost>) {
    tokio::spawn(async move {
        let bind_addr = format!("0.0.0.0:{DISCOVERY_UDP_PORT}");
        let sock = match UdpSocket::bind(&bind_addr).await {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!("UDP LAN discovery disabled (could not bind {bind_addr}): {e}");
                return;
            }
        };
        let _ = sock.set_broadcast(true);
        let sock = Arc::new(sock);

        // Background presence + meeting-wake broadcaster
        let b_sock = sock.clone();
        let b_state = state.clone();
        let b_vcam = vcam.clone();
        tokio::spawn(async move {
            let mut last_announce = Instant::now() - Duration::from_secs(10);
            let mut last_usb_wake = Instant::now() - Duration::from_secs(30);
            let mut prev_clients: u32 = 0;

            loop {
                tokio::time::sleep(Duration::from_millis(500)).await;
                let clients = b_vcam.active_clients();
                let is_streaming = b_state.telemetry.lock().state == ConnectionState::Streaming;
                let (enabled_disc, auto_wake, host_name, port, pin) = {
                    let cfg = b_state.config.lock();
                    (
                        cfg.enable_mdns_discovery,
                        cfg.auto_wake_on_meeting,
                        cfg.host_name.clone(),
                        cfg.stream_port,
                        cfg.pairing_pin.clone(),
                    )
                };

                let meeting_opened = clients > 0 && !is_streaming;
                let fresh_meeting = clients > 0 && prev_clients == 0;
                prev_clients = clients;

                // Wake attached USB phone automatically when a meeting app opens CamSpeak Camera.
                if meeting_opened && auto_wake && (fresh_meeting || last_usb_wake.elapsed() > Duration::from_secs(12)) {
                    let usb_serial = b_state
                        .telemetry
                        .lock()
                        .adb_devices
                        .iter()
                        .find(|d| d.state == "device" && d.tunnel_active)
                        .map(|d| d.serial.clone());
                    if let Some(serial) = usb_serial {
                        last_usb_wake = Instant::now();
                        let pin_c = pin.clone();
                        tokio::task::spawn_blocking(move || {
                            let _ = crate::adb::launch_phone_app_over_usb(&serial, port, &pin_c);
                        });
                    }
                }

                // Broadcast LAN announce/wake packet for Wi-Fi auto-connect phones.
                let interval = if meeting_opened {
                    Duration::from_millis(1200)
                } else {
                    Duration::from_secs(3)
                };
                if enabled_disc && !is_streaming && last_announce.elapsed() >= interval {
                    last_announce = Instant::now();
                    let ips = discover_lan_ipv4s();
                    let primary_ip = ips.first().cloned().unwrap_or_else(|| "127.0.0.1".into());
                    let msg = serde_json::json!({
                        "service": "camspeak",
                        "kind": if meeting_opened { "wake" } else { "announce" },
                        "version": PROTOCOL_VERSION,
                        "host_name": host_name,
                        "ip": primary_ip,
                        "ips": ips,
                        "port": port,
                        "clients": clients,
                    });
                    let _ = b_sock
                        .send_to(msg.to_string().as_bytes(), ("255.255.255.255", DISCOVERY_UDP_PORT))
                        .await;
                }
            }
        });

        let mut buf = [0u8; 512];
        loop {
            let Ok((len, peer)) = sock.recv_from(&mut buf).await else {
                tokio::time::sleep(Duration::from_millis(250)).await;
                continue;
            };
            if !state.config.lock().enable_mdns_discovery {
                continue;
            }
            let msg = std::str::from_utf8(&buf[..len]).unwrap_or("");
            if msg.trim() == "CAMSPEAK_DISCOVER_V1" {
                let (host_name, port) = {
                    let cfg = state.config.lock();
                    (cfg.host_name.clone(), cfg.stream_port)
                };
                let ips = discover_lan_ipv4s();
                let primary_ip = ips.first().cloned().unwrap_or_else(|| "127.0.0.1".into());
                let reply = serde_json::json!({
                    "service": "camspeak",
                    "kind": "reply",
                    "version": PROTOCOL_VERSION,
                    "host_name": host_name,
                    "ip": primary_ip,
                    "ips": ips,
                    "port": port,
                });
                let _ = sock.send_to(reply.to_string().as_bytes(), peer).await;
            }
        }
    });
}

/// Spawns the encrypted TCP listener accepting both Wi-Fi LAN and USB ADB-reversed connections.
pub fn spawn_stream_server(state: Arc<AppState>, vcam: Arc<VcamHost>) {
    tokio::spawn(async move {
        let port = state.config.lock().stream_port;
        let bind_addr = format!("0.0.0.0:{port}");
        let listener = match TcpListener::bind(&bind_addr).await {
            Ok(l) => {
                tracing::info!("CamSpeak encrypted listener active on {bind_addr}");
                l
            }
            Err(e) => {
                state.push_error(CamSpeakError::bind_failed(port, &e.to_string()));
                state.telemetry.lock().state = ConnectionState::Error;
                return;
            }
        };

        let limiter = Arc::new(Mutex::new(RateLimiter::new()));
        let active_generation = Arc::new(AtomicU64::new(0));

        // Periodically refresh local LAN IPs in telemetry.
        let ip_state = state.clone();
        tokio::spawn(async move {
            loop {
                let ips = discover_lan_ipv4s();
                ip_state.telemetry.lock().local_ips = ips;
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
        });

        loop {
            let (stream, peer) = match listener.accept().await {
                Ok(pair) => pair,
                Err(e) => {
                    tracing::warn!("TCP accept error: {e}");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
            };

            let _ = stream.set_nodelay(true);
            if limiter.lock().is_blocked(peer.ip()) {
                state.push_error(CamSpeakError::rate_limited(&peer.ip().to_string()));
                drop(stream);
                continue;
            }

            let st = state.clone();
            let vc = vcam.clone();
            let lim = limiter.clone();
            let gen_ref = active_generation.clone();

            tokio::spawn(async move {
                // Ignore zero-byte TCP reachability probes (used by Android Auto-Connect) so they
                // never bump `active_generation`, drop a live stream, or log bogus CS-NET-103 errors.
                let mut peek_buf = [0u8; 4];
                match tokio::time::timeout(Duration::from_secs(3), stream.peek(&mut peek_buf)).await {
                    Ok(Ok(n)) if n >= 4 => {}
                    _ => return,
                }

                let gen_id = gen_ref.fetch_add(1, Ordering::AcqRel) + 1;
                if let Err(err) = handle_client(stream, peer, st.clone(), vc.clone(), lim, gen_ref.clone(), gen_id).await {
                    if gen_ref.load(Ordering::Acquire) == gen_id {
                        st.push_error(err);
                    }
                }
                if gen_ref.load(Ordering::Acquire) == gen_id {
                    vc.set_standby();
                    st.set_disconnected();
                }
            });
        }
    });
}

async fn read_packet(stream: &mut TcpStream) -> Result<(PacketHeader, [u8; HEADER_SIZE], Vec<u8>)> {
    let mut raw_hdr = [0u8; HEADER_SIZE];
    stream
        .read_exact(&mut raw_hdr)
        .await
        .map_err(|e| CamSpeakError::connection_lost(&e.to_string()))?;
    let hdr = PacketHeader::decode(&raw_hdr)?;
    let mut payload = vec![0u8; hdr.payload_len as usize];
    if !payload.is_empty() {
        stream
            .read_exact(&mut payload)
            .await
            .map_err(|e| CamSpeakError::connection_lost(&e.to_string()))?;
    }
    Ok((hdr, raw_hdr, payload))
}

async fn write_plain_packet(
    stream: &mut TcpStream,
    msg_type: MessageType,
    seq: u32,
    payload: &[u8],
) -> Result<()> {
    let hdr = PacketHeader {
        version: PROTOCOL_VERSION,
        msg_type,
        flags: 0,
        seq,
        pts_us: 0,
        payload_len: payload.len() as u32,
    };
    let raw = hdr.encode();
    stream
        .write_all(&raw)
        .await
        .map_err(|e| CamSpeakError::connection_lost(&e.to_string()))?;
    if !payload.is_empty() {
        stream
            .write_all(payload)
            .await
            .map_err(|e| CamSpeakError::connection_lost(&e.to_string()))?;
    }
    Ok(())
}

async fn write_encrypted_packet(
    stream: &mut TcpStream,
    cipher: &mut SessionCipher,
    msg_type: MessageType,
    pts_us: u64,
    plaintext: &[u8],
) -> Result<()> {
    let mut hdr = PacketHeader {
        version: PROTOCOL_VERSION,
        msg_type,
        flags: 0,
        seq: 0,
        pts_us,
        payload_len: 0,
    };
    let (raw_hdr, ct) = cipher.encrypt_packet(&mut hdr, plaintext)?;
    stream
        .write_all(&raw_hdr)
        .await
        .map_err(|e| CamSpeakError::connection_lost(&e.to_string()))?;
    stream
        .write_all(&ct)
        .await
        .map_err(|e| CamSpeakError::connection_lost(&e.to_string()))?;
    Ok(())
}

async fn handle_client(
    mut stream: TcpStream,
    peer: SocketAddr,
    state: Arc<AppState>,
    vcam: Arc<VcamHost>,
    limiter: Arc<Mutex<RateLimiter>>,
    active_gen: Arc<AtomicU64>,
    my_gen: u64,
) -> Result<()> {
    tracing::info!("Incoming CamSpeak connection from {peer}");
    state.telemetry.lock().state = ConnectionState::Pairing;

    // 1. Read ClientHello (5s handshake timeout)
    let (hdr, _, payload) = tokio::time::timeout(Duration::from_secs(5), read_packet(&mut stream))
        .await
        .map_err(|_| CamSpeakError::heartbeat_timeout(5000))??;
    if hdr.msg_type != MessageType::ClientHello {
        return Err(CamSpeakError::protocol_invalid(
            "expected ClientHello as first packet",
        ));
    }
    let hello: ClientHelloPayload = serde_json::from_slice(&payload).map_err(|e| {
        CamSpeakError::protocol_invalid(&format!("invalid ClientHello JSON: {e}"))
    })?;

    let (pin, host_name) = {
        let cfg = state.config.lock();
        (cfg.pairing_pin.clone(), cfg.host_name.clone())
    };
    let client_nonce = decode_nonce_hex(&hello.client_nonce_hex)?;
    let server_hs = HandshakeState::new();
    let server_nonce = server_hs.nonce_bytes();

    let (mut cipher, server_mac, expected_client_mac) = server_hs.finish(
        Role::Server,
        &pin,
        &hello.client_pubkey_hex,
        &client_nonce,
        &server_nonce,
    )?;

    // 2. Send ServerHello with server's mutual authentication proof
    let srv_hello = ServerHelloPayload {
        host_name,
        app_version: env!("CARGO_PKG_VERSION").to_string(),
        server_pubkey_hex: server_hs.pubkey_hex(),
        server_nonce_hex: server_hs.nonce_hex(),
        server_auth_mac_hex: hex::encode(server_mac),
    };
    let srv_bytes = serde_json::to_vec(&srv_hello)
        .map_err(|e| CamSpeakError::protocol_invalid(&e.to_string()))?;
    write_plain_packet(&mut stream, MessageType::ServerHello, 0, &srv_bytes).await?;

    // 3. Read AuthVerify and verify client's proof of the pairing PIN
    let (auth_hdr, _, auth_payload) =
        tokio::time::timeout(Duration::from_secs(5), read_packet(&mut stream))
            .await
            .map_err(|_| CamSpeakError::heartbeat_timeout(5000))??;
    if auth_hdr.msg_type != MessageType::AuthVerify {
        return Err(CamSpeakError::protocol_invalid(
            "expected AuthVerify after ServerHello",
        ));
    }
    let verify: AuthVerifyPayload = serde_json::from_slice(&auth_payload).map_err(|e| {
        CamSpeakError::protocol_invalid(&format!("invalid AuthVerify JSON: {e}"))
    })?;

    if let Err(auth_err) = verify_mac_hex(&expected_client_mac, &verify.client_auth_mac_hex) {
        limiter.lock().record_failure(peer.ip());
        let res_payload = AuthResultPayload {
            accepted: false,
            session_id: String::new(),
            error: Some(auth_err.clone()),
        };
        if let Ok(bytes) = serde_json::to_vec(&res_payload) {
            let _ = write_plain_packet(&mut stream, MessageType::AuthResult, 1, &bytes).await;
        }
        return Err(auth_err);
    }

    limiter.lock().clear(peer.ip());
    let session_id = generate_session_id();
    let ok_payload = AuthResultPayload {
        accepted: true,
        session_id: session_id.clone(),
        error: None,
    };
    let ok_bytes = serde_json::to_vec(&ok_payload)
        .map_err(|e| CamSpeakError::protocol_invalid(&e.to_string()))?;
    write_plain_packet(&mut stream, MessageType::AuthResult, 1, &ok_bytes).await?;

    let transport = if peer.ip().is_loopback() {
        "usb".to_string()
    } else if !hello.transport.is_empty() {
        hello.transport.clone()
    } else {
        "wifi".to_string()
    };

    tracing::info!(
        "Authenticated {} ({}) via {} [session {}]",
        hello.device_name,
        hello.model,
        transport,
        session_id
    );

    // Shared lock-free active rotation angle so rotation updates from ClientHello,
    // VideoConfig, DeviceCapabilities, ControlAck, or PC UI can NEVER be dropped when
    // the 4-frame decode queue is busy.
    let active_rotation = Arc::new(AtomicU16::new(0));

    // Register active control sender & telemetry
    let (ctrl_tx, mut ctrl_rx) = mpsc::unbounded_channel::<ControlCommand>();
    *state.control_tx.lock() = Some(ctrl_tx);
    {
        let mut tel = state.telemetry.lock();
        tel.state = ConnectionState::Streaming;
        tel.transport = transport;
        tel.peer_addr = peer.to_string();
        tel.phone_name = hello.device_name.clone();
        tel.phone_model = hello.model.clone();
        tel.session_id = session_id;
        tel.encrypted = true;
        tel.frames_decoded = 0;
        tel.frames_dropped = 0;
        if let Some(caps) = hello.capabilities.clone() {
            let rot = (caps.rotation_deg / 90) * 90 % 360;
            active_rotation.store(rot, Ordering::Release);
            state.config.lock().mirror_output = caps.mirror_video;
            *state.local_video_paused.lock() = caps.video_paused;
            tel.video_width = caps.active_width;
            tel.video_height = caps.active_height;
            tel.video_paused = caps.video_paused;
            tel.capabilities = Some(caps);
        }
    }
    state.speaker_loopback.set_streaming(true);

    // Spawn dedicated OS decode thread (bounded channel of 4 frames -> drops stale frames cleanly under load).
    let (dec_tx, dec_rx) = std::sync::mpsc::sync_channel::<DecodeMsg>(4);
    let dec_state = state.clone();
    let dec_vcam = vcam.clone();
    let dec_rot = active_rotation.clone();
    std::thread::Builder::new()
        .name("camspeak-h264-decode".into())
        .spawn(move || {
            run_decode_worker(dec_rx, dec_state, dec_vcam, dec_rot);
        })
        .expect("spawn decode worker");

    let mut stats_window_start = Instant::now();
    let mut window_bytes: u64 = 0;
    let mut last_rx = Instant::now();
    let mut ping_interval = tokio::time::interval(Duration::from_secs(2));
    let mut raw_hdr = [0u8; HEADER_SIZE];
    let mut reconnect_rx = state.reconnect_tx.subscribe();

    let loop_result: Result<()> = loop {
        // If a newer connection superseded this one, exit cleanly.
        if active_gen.load(Ordering::Acquire) != my_gen {
            break Ok(());
        }

        tokio::select! {
            // User triggered Reconnect: send encrypted Reconnect + Goodbye and reset stream cleanly.
            Ok(()) = reconnect_rx.recv() => {
                tracing::info!("User triggered session reconnect; closing current session cleanly");
                if let Ok(bytes) = serde_json::to_vec(&ControlCommand::Reconnect) {
                    let _ = write_encrypted_packet(
                        &mut stream,
                        &mut cipher,
                        MessageType::ControlCommand,
                        0,
                        &bytes,
                    ).await;
                }
                if let Ok(bye) = serde_json::to_vec(&GoodbyePayload {
                    reason: "Reconnect requested from PC".to_string(),
                }) {
                    let _ = write_encrypted_packet(
                        &mut stream,
                        &mut cipher,
                        MessageType::Goodbye,
                        0,
                        &bye,
                    ).await;
                }
                break Ok(());
            }

            // Read next framed packet from phone
            read_res = stream.read_exact(&mut raw_hdr) => {
                if let Err(e) = read_res {
                    break Err(CamSpeakError::connection_lost(&e.to_string()));
                }
                let hdr = match PacketHeader::decode(&raw_hdr) {
                    Ok(h) => h,
                    Err(e) => break Err(e),
                };
                let mut enc_payload = vec![0u8; hdr.payload_len as usize];
                if !enc_payload.is_empty() {
                    if let Err(e) = stream.read_exact(&mut enc_payload).await {
                        break Err(CamSpeakError::connection_lost(&e.to_string()));
                    }
                }

                let plaintext = match cipher.decrypt_packet(&hdr, &raw_hdr, &enc_payload) {
                    Ok(p) => p,
                    Err(e) => break Err(e),
                };
                last_rx = Instant::now();
                window_bytes += (HEADER_SIZE + enc_payload.len()) as u64;

                match hdr.msg_type {
                    MessageType::VideoConfig => {
                        if let Ok(meta) = VideoConfigMeta::decode(&plaintext) {
                            let rot = (meta.rotation_deg / 90) * 90 % 360;
                            active_rotation.store(rot, Ordering::Release);
                            let sps_pps = plaintext[VideoConfigMeta::SIZE..].to_vec();
                            let _ = dec_tx.send(DecodeMsg::Config { meta, sps_pps });
                        }
                    }
                    MessageType::VideoFrame => {
                        // Drop non-keyframes gracefully if decoder queue is temporarily full (bounds latency).
                        match dec_tx.try_send(DecodeMsg::Frame {
                            annex_b: plaintext,
                            pts_us: hdr.pts_us,
                        }) {
                            Ok(()) => {}
                            Err(std::sync::mpsc::TrySendError::Full(_)) => {
                                state.telemetry.lock().frames_dropped += 1;
                            }
                            Err(std::sync::mpsc::TrySendError::Disconnected(_)) => {
                                break Err(CamSpeakError::video_decoder_error("decode worker exited"));
                            }
                        }
                    }
                    MessageType::AudioFrame => {
                        if let Ok(meta) = AudioFrameMeta::decode(&plaintext) {
                            let pcm = &plaintext[AudioFrameMeta::SIZE..];
                            state.audio_buf.push_pcm16_le(pcm, meta.sample_rate, meta.channels);
                        }
                    }
                    MessageType::ControlAck => {
                        if let Ok(ack) = serde_json::from_slice::<ControlAckPayload>(&plaintext) {
                            if let Some(caps) = ack.capabilities {
                                let rot = (caps.rotation_deg / 90) * 90 % 360;
                                active_rotation.store(rot, Ordering::Release);
                                state.config.lock().mirror_output = caps.mirror_video;
                                state.set_capabilities(caps);
                            }
                            if let Some(err) = ack.error {
                                state.push_error(err);
                            }
                        }
                    }
                    MessageType::DeviceCapabilities => {
                        if let Ok(caps) = serde_json::from_slice::<DeviceCapabilitiesPayload>(&plaintext) {
                            let rot = (caps.rotation_deg / 90) * 90 % 360;
                            active_rotation.store(rot, Ordering::Release);
                            state.config.lock().mirror_output = caps.mirror_video;
                            *state.local_video_paused.lock() = caps.video_paused;
                            if caps.video_paused {
                                vcam.set_paused();
                            }
                            state.set_capabilities(caps);
                        }
                    }
                    MessageType::Ping => {
                        let _ = write_encrypted_packet(
                            &mut stream,
                            &mut cipher,
                            MessageType::Pong,
                            hdr.pts_us,
                            &[],
                        ).await;
                    }
                    MessageType::Pong => {
                        let now_ms = SystemTime::now()
                            .duration_since(UNIX_EPOCH)
                            .map(|d| d.as_millis() as u64)
                            .unwrap_or(0);
                        let rtt = now_ms.saturating_sub(hdr.pts_us).min(9999) as u32;
                        state.telemetry.lock().rtt_ms = rtt;
                    }
                    MessageType::Goodbye => {
                        let reason = serde_json::from_slice::<GoodbyePayload>(&plaintext)
                            .map(|g| g.reason)
                            .unwrap_or_else(|_| "stopped on phone".to_string());
                        tracing::info!("Phone ended session cleanly: {reason}");
                        break Ok(());
                    }
                    _ => {}
                }
            }

            // Outbound encrypted control commands triggered by PC UI or CLI
            Some(cmd) = ctrl_rx.recv() => {
                if let ControlCommand::SetRotation { degrees } = cmd {
                    let rot = (degrees / 90) * 90 % 360;
                    active_rotation.store(rot, Ordering::Release);
                }
                if let ControlCommand::SetVideoPaused { paused } = cmd {
                    *state.local_video_paused.lock() = paused;
                    if paused {
                        vcam.set_paused();
                    }
                }
                if let Ok(bytes) = serde_json::to_vec(&cmd) {
                    if let Err(e) = write_encrypted_packet(
                        &mut stream,
                        &mut cipher,
                        MessageType::ControlCommand,
                        0,
                        &bytes,
                    ).await {
                        break Err(e);
                    }
                }
            }

            // Periodic heartbeat & bitrate calculation
            _ = ping_interval.tick() => {
                if last_rx.elapsed() > Duration::from_secs(HEARTBEAT_TIMEOUT_SECS) {
                    break Err(CamSpeakError::heartbeat_timeout(HEARTBEAT_TIMEOUT_SECS * 1000));
                }
                let elapsed_s = stats_window_start.elapsed().as_secs_f64().max(0.25);
                let kbps = ((window_bytes as f64 * 8.0) / 1000.0 / elapsed_s) as u32;
                state.telemetry.lock().bitrate_kbps = kbps;
                window_bytes = 0;
                stats_window_start = Instant::now();

                let now_ms = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|d| d.as_millis() as u64)
                    .unwrap_or(0);
                if let Err(e) = write_encrypted_packet(
                    &mut stream,
                    &mut cipher,
                    MessageType::Ping,
                    now_ms,
                    &[],
                ).await {
                    break Err(e);
                }
            }
        }
    };

    let _ = dec_tx.try_send(DecodeMsg::Shutdown);
    loop_result
}

fn run_decode_worker(
    rx: std::sync::mpsc::Receiver<DecodeMsg>,
    state: Arc<AppState>,
    vcam: Arc<VcamHost>,
    active_rotation: Arc<AtomicU16>,
) {
    use windows::Win32::Media::MediaFoundation::{MF_VERSION, MFShutdown, MFStartup, MFSTARTUP_FULL};
    use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};

    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let _ = MFStartup(MF_VERSION, MFSTARTUP_FULL);
    }

    let mut decoder: Option<H264Decoder> = None;
    let mut webcodecs_params = camspeak_core::video::H264ParameterCache::default();
    let mut coded_w: u16 = 1280;
    let mut coded_h: u16 = 720;
    let mut active_fps: u32 = 30;
    let mut fps_counter: u32 = 0;
    let mut fps_window = Instant::now();
    let mut last_preview_push = Instant::now() - Duration::from_secs(1);
    let mut preview_nv12 = vec![0u8; 1280 * 720 * 3 / 2];
    let mut preview_rgb = vec![0u8; 1280 * 720 * 3];

    while let Ok(msg) = rx.recv() {
        match msg {
            DecodeMsg::Shutdown => break,
            DecodeMsg::Config { meta, sps_pps } => {
                active_fps = (meta.fps as u32).clamp(15, 60);
                coded_w = meta.width.clamp(160, 3840) as u16;
                coded_h = meta.height.clamp(120, 2160) as u16;
                active_rotation.store((meta.rotation_deg / 90) * 90 % 360, Ordering::Release);
                if !sps_pps.is_empty() {
                    webcodecs_params.ingest(&sps_pps);
                }
                *state.latest_h264_keyframe.lock() = None;
                if decoder.is_none() {
                    match H264Decoder::new(meta.width, meta.height, active_fps) {
                        Ok(mut d) => {
                            let _ = d.update_config(meta.width, meta.height, active_fps, &sps_pps);
                            decoder = Some(d);
                        }
                        Err(err) => {
                            state.push_error(err);
                        }
                    }
                } else if let Some(ref mut d) = decoder {
                    if let Err(err) = d.update_config(meta.width, meta.height, active_fps, &sps_pps)
                    {
                        state.push_error(err);
                    }
                }
            }
            DecodeMsg::Frame { annex_b, pts_us } => {
                if *state.local_video_paused.lock() {
                    vcam.set_paused();
                    continue;
                }
                // Zero-CPU GPU preview passthrough: forward Annex-B H.264 straight to WebCodecs
                // canvases (main window + Pop-out Screen Viewer) without any CPU RGB/JPEG encode.
                webcodecs_params.ingest(&annex_b);
                let is_idr = camspeak_core::video::contains_idr_nal(&annex_b);
                if is_idr || state.h264_preview_tx.receiver_count() > 0 {
                    let payload = if is_idr {
                        webcodecs_params.ensure_idr_prefixed(&annex_b)
                    } else {
                        annex_b.clone()
                    };
                    let rot_now = active_rotation.load(Ordering::Acquire);
                    let mir_now = state.config.lock().mirror_output;
                    let flags: u8 = (if is_idr { 1 } else { 0 }) | (if mir_now { 2 } else { 0 });
                    let mut pkt = Vec::with_capacity(16 + payload.len());
                    pkt.push(0x01u8);
                    pkt.push(flags);
                    pkt.extend_from_slice(&coded_w.to_le_bytes());
                    pkt.extend_from_slice(&coded_h.to_le_bytes());
                    pkt.extend_from_slice(&rot_now.to_le_bytes());
                    pkt.extend_from_slice(&pts_us.to_le_bytes());
                    pkt.extend_from_slice(&payload);
                    let pkt_arc = Arc::new(pkt);
                    if is_idr {
                        *state.latest_h264_keyframe.lock() = Some(pkt_arc.clone());
                    }
                    if state.h264_preview_tx.receiver_count() > 0 {
                        let _ = state.h264_preview_tx.send(H264PreviewFrame {
                            packet: pkt_arc,
                            is_key: is_idr,
                        });
                    }
                }
                if decoder.is_none() {
                    match H264Decoder::new(1280, 720, active_fps) {
                        Ok(d) => decoder = Some(d),
                        Err(err) => {
                            state.push_error(err);
                            continue;
                        }
                    }
                }
                if let Some(ref mut dec) = decoder {
                    match dec.decode_annex_b(&annex_b, pts_us) {
                        Ok(frames) => {
                            let rotation_deg = active_rotation.load(Ordering::Acquire);
                            for frame in frames {
                                let (fw, fh, mut nv12_ready) = if rotation_deg != 0 {
                                    rotate_nv12(&frame.nv12, frame.width, frame.height, rotation_deg)
                                } else {
                                    (frame.width, frame.height, frame.nv12)
                                };

                                // Apply horizontal mirror flip directly to virtual camera output when enabled.
                                if state.config.lock().mirror_output {
                                    flip_nv12_horizontal(&mut nv12_ready, fw, fh);
                                }

                                // 1. Publish directly into Windows 11 Virtual Camera shared memory.
                                vcam.publish_frame(&nv12_ready, fw, fh, active_fps);

                                fps_counter += 1;
                                {
                                    let mut tel = state.telemetry.lock();
                                    tel.video_width = fw as u32;
                                    tel.video_height = fh as u32;
                                    tel.frames_decoded += 1;
                                    if fps_window.elapsed() >= Duration::from_secs(1) {
                                        tel.video_fps = (fps_counter as f32)
                                            / fps_window.elapsed().as_secs_f32();
                                        fps_counter = 0;
                                        fps_window = Instant::now();
                                    }
                                }

                                // 2. Fallback JPEG preview ONLY runs if a non-WebCodecs client is subscribed (0% CPU normally).
                                if state.preview_tx.receiver_count() > 0
                                    && last_preview_push.elapsed() >= Duration::from_millis(40)
                                {
                                    last_preview_push = Instant::now();
                                    // Crisp 1280x720 bilinear fallback JPEG for environments without WebCodecs.
                                    let (pw, ph) = if fw >= fh {
                                        let h = ((1280 * fh) / fw.max(1)) & !1;
                                        (1280usize.min(fw), h.clamp(180, 720))
                                    } else {
                                        let w = ((720 * fw) / fh.max(1)) & !1;
                                        (w.clamp(180, 1280), 720usize.min(fh))
                                    };
                                    let nv_need = pw * ph * 3 / 2;
                                    if preview_nv12.len() < nv_need {
                                        preview_nv12.resize(nv_need, 0);
                                    }
                                    blit_nv12_aspect_fit(
                                        &nv12_ready,
                                        fw,
                                        fh,
                                        &mut preview_nv12[..nv_need],
                                        pw,
                                        ph,
                                    );
                                    let rgb_need = pw * ph * 3;
                                    if preview_rgb.len() < rgb_need {
                                        preview_rgb.resize(rgb_need, 0);
                                    }
                                    nv12_to_rgb24(
                                        &preview_nv12[..nv_need],
                                        pw,
                                        ph,
                                        &mut preview_rgb[..rgb_need],
                                    );

                                    let mut jpeg_out = Vec::with_capacity(96 * 1024);
                                    let enc = jpeg_encoder::Encoder::new(&mut jpeg_out, 86);
                                    if enc
                                        .encode(
                                            &preview_rgb[..rgb_need],
                                            pw as u16,
                                            ph as u16,
                                            jpeg_encoder::ColorType::Rgb,
                                        )
                                        .is_ok()
                                    {
                                        let _ = state.preview_tx.send(PreviewFrame {
                                            jpeg_bytes: Arc::new(jpeg_out),
                                        });
                                    }
                                }
                            }
                        }
                        Err(err) => {
                            state.push_error(err);
                            state.send_control(ControlCommand::RequestKeyframe);
                        }
                    }
                }
            }
        }
    }

    unsafe {
        let _ = MFShutdown();
        CoUninitialize();
    }
}
