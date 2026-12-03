//! Encrypted Android streaming session engine running inside `libcamspeak_jni.so`.
//!
//! Architecture:
//! - Performs X25519 + HKDF-SHA256 + mutual HMAC-SHA256 handshake with the PC server.
//! - Splits encrypted outbound media into prioritized audio + bounded video queues so voice
//!   never stutters behind large IDR keyframes, and stale video frames drop cleanly under congestion.
//! - Emits structured JSON events (state transitions, remote PC control commands, RTT/kbps stats,
//!   and actionable `CamSpeakError` diagnostics) for Kotlin Compose UI to render cleanly.

use camspeak_core::crypto::{HandshakeState, Role, SessionCipher, decode_nonce_hex, verify_mac_hex};
use camspeak_core::error::{CamSpeakError, Result};
use camspeak_core::protocol::{
    AudioFrameMeta, AuthResultPayload, AuthVerifyPayload, ClientHelloPayload, ControlAckPayload,
    ControlCommand, DeviceCapabilitiesPayload, FLAG_KEYFRAME, GoodbyePayload, HEADER_SIZE,
    MessageType, PROTOCOL_VERSION, PacketHeader, ServerHelloPayload, VideoConfigMeta,
};
use parking_lot::{Condvar, Mutex};
use serde::Serialize;
use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const MAX_VIDEO_QUEUE: usize = 4;
const MAX_AUDIO_QUEUE: usize = 24;
const MAX_EVENTS: usize = 64;

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum NativeEvent {
    State {
        state: String,
        host_name: String,
        transport: String,
        session_id: String,
    },
    Stats {
        rtt_ms: u32,
        bitrate_kbps: u32,
        frames_sent: u64,
        frames_dropped: u64,
    },
    Control {
        command: ControlCommand,
    },
    Error {
        error: CamSpeakError,
    },
}

enum OutboundItem {
    Control {
        msg_type: MessageType,
        pts_us: u64,
        payload: Vec<u8>,
    },
    Audio {
        pts_us: u64,
        payload: Vec<u8>,
    },
    VideoConfig {
        payload: Vec<u8>,
    },
    VideoFrame {
        pts_us: u64,
        is_keyframe: bool,
        payload: Vec<u8>,
    },
    Goodbye {
        reason: String,
    },
}

struct OutboundQueues {
    control: VecDeque<OutboundItem>,
    audio: VecDeque<OutboundItem>,
    video: VecDeque<OutboundItem>,
    closed: bool,
}

pub struct AndroidSessionManager {
    /// Holds the active session's dedicated stop flag so a superseded session thread can never
    /// observe or interfere with a newer session's stop state during rapid reconnects.
    stop_flag: Mutex<Arc<AtomicBool>>,
    connected: Arc<AtomicBool>,
    queues: Arc<(Mutex<OutboundQueues>, Condvar)>,
    events: Arc<Mutex<VecDeque<NativeEvent>>>,
    frames_sent: Arc<AtomicU64>,
    frames_dropped: Arc<AtomicU64>,
    generation: Arc<AtomicU64>,
}

impl AndroidSessionManager {
    pub fn new() -> Self {
        Self {
            stop_flag: Mutex::new(Arc::new(AtomicBool::new(true))),
            connected: Arc::new(AtomicBool::new(false)),
            queues: Arc::new((
                Mutex::new(OutboundQueues {
                    control: VecDeque::new(),
                    audio: VecDeque::new(),
                    video: VecDeque::new(),
                    closed: true,
                }),
                Condvar::new(),
            )),
            events: Arc::new(Mutex::new(VecDeque::with_capacity(MAX_EVENTS))),
            frames_sent: Arc::new(AtomicU64::new(0)),
            frames_dropped: Arc::new(AtomicU64::new(0)),
            generation: Arc::new(AtomicU64::new(0)),
        }
    }

    pub fn poll_event_json(&self) -> Option<String> {
        let ev = self.events.lock().pop_front()?;
        serde_json::to_string(&ev).ok()
    }

    pub fn is_connected(&self) -> bool {
        self.connected.load(Ordering::Acquire)
    }

    pub fn disconnect(&self, reason: &str) {
        self.generation.fetch_add(1, Ordering::AcqRel);
        let was_connected = self.connected.swap(false, Ordering::AcqRel);
        if was_connected {
            let (lock, cv) = &*self.queues;
            let mut q = lock.lock();
            q.control.push_back(OutboundItem::Goodbye {
                reason: reason.to_string(),
            });
            q.closed = true;
            cv.notify_all();
        }
        self.stop_flag.lock().store(true, Ordering::Release);
        if was_connected && reason != "starting new connection" {
            let mut eq = self.events.lock();
            if eq.len() >= MAX_EVENTS {
                eq.pop_front();
            }
            eq.push_back(NativeEvent::State {
                state: "disconnected".to_string(),
                host_name: String::new(),
                transport: String::new(),
                session_id: String::new(),
            });
        }
    }

    pub fn start_connect(
        &self,
        host: String,
        port: u16,
        pin: String,
        transport: String,
        device_name: String,
        model: String,
        caps_json: String,
    ) {
        self.disconnect("starting new connection");
        let my_gen = self.generation.fetch_add(1, Ordering::AcqRel) + 1;
        let session_stop = Arc::new(AtomicBool::new(false));
        *self.stop_flag.lock() = session_stop.clone();
        self.frames_sent.store(0, Ordering::Release);
        self.frames_dropped.store(0, Ordering::Release);

        {
            let (lock, cv) = &*self.queues;
            let mut q = lock.lock();
            q.control.clear();
            q.audio.clear();
            q.video.clear();
            q.closed = false;
            cv.notify_all();
        }

        let stop = session_stop;
        let connected = self.connected.clone();
        let queues = self.queues.clone();
        let events = self.events.clone();
        let frames_sent = self.frames_sent.clone();
        let frames_dropped = self.frames_dropped.clone();
        let generation = self.generation.clone();

        std::thread::Builder::new()
            .name(format!("camspeak-session-{my_gen}"))
            .spawn(move || {
                let push = |ev: NativeEvent| {
                    let mut q = events.lock();
                    if q.len() >= MAX_EVENTS {
                        q.pop_front();
                    }
                    q.push_back(ev);
                };

                push(NativeEvent::State {
                    state: "connecting".to_string(),
                    host_name: host.clone(),
                    transport: transport.clone(),
                    session_id: String::new(),
                });

                let res = run_session(
                    &host,
                    port,
                    &pin,
                    &transport,
                    &device_name,
                    &model,
                    &caps_json,
                    stop.clone(),
                    connected.clone(),
                    queues.clone(),
                    events.clone(),
                    frames_sent.clone(),
                    frames_dropped.clone(),
                );

                // Only tear down shared queues and emit "disconnected" if no newer generation
                // has already superseded this session (prevents stale threads from killing Reconnect).
                if generation.load(Ordering::Acquire) == my_gen {
                    connected.store(false, Ordering::Release);
                    {
                        let (lock, cv) = &*queues;
                        lock.lock().closed = true;
                        cv.notify_all();
                    }

                    if let Err(err) = res {
                        if !stop.load(Ordering::Acquire) {
                            push(NativeEvent::Error { error: err });
                        }
                    }

                    push(NativeEvent::State {
                        state: "disconnected".to_string(),
                        host_name: String::new(),
                        transport: String::new(),
                        session_id: String::new(),
                    });
                }
            })
            .ok();
    }

    pub fn push_video_config(&self, width: u32, height: u32, fps: u16, rotation_deg: u16, sps_pps: &[u8]) {
        if !self.connected.load(Ordering::Acquire) {
            return;
        }
        let meta = VideoConfigMeta {
            width,
            height,
            fps,
            rotation_deg,
            codec: 0,
        };
        let mut payload = Vec::with_capacity(VideoConfigMeta::SIZE + sps_pps.len());
        payload.extend_from_slice(&meta.encode());
        payload.extend_from_slice(sps_pps);

        let (lock, cv) = &*self.queues;
        let mut q = lock.lock();
        if !q.closed {
            q.control.push_back(OutboundItem::VideoConfig { payload });
            cv.notify_one();
        }
    }

    pub fn push_video_frame(&self, annex_b: &[u8], pts_us: u64, is_keyframe: bool) {
        if !self.connected.load(Ordering::Acquire) || annex_b.is_empty() {
            return;
        }
        let (lock, cv) = &*self.queues;
        let mut q = lock.lock();
        if q.closed {
            return;
        }
        if q.video.len() >= MAX_VIDEO_QUEUE {
            // Drop oldest queued frame to keep glass-to-glass latency low.
            q.video.pop_front();
            self.frames_dropped.fetch_add(1, Ordering::Relaxed);
        }
        q.video.push_back(OutboundItem::VideoFrame {
            pts_us,
            is_keyframe,
            payload: annex_b.to_vec(),
        });
        cv.notify_one();
    }

    pub fn push_audio_frame(&self, pcm16_le: &[u8], sample_rate: u32, channels: u8, pts_us: u64) {
        if !self.connected.load(Ordering::Acquire) || pcm16_le.is_empty() {
            return;
        }
        let frame_bytes = (channels.max(1) as usize) * 2;
        let sample_frames = (pcm16_le.len() / frame_bytes) as u16;
        let meta = AudioFrameMeta {
            sample_rate,
            channels: channels.max(1),
            codec: 0,
            sample_frames,
        };
        let mut payload = Vec::with_capacity(AudioFrameMeta::SIZE + pcm16_le.len());
        payload.extend_from_slice(&meta.encode());
        payload.extend_from_slice(pcm16_le);

        let (lock, cv) = &*self.queues;
        let mut q = lock.lock();
        if q.closed {
            return;
        }
        if q.audio.len() >= MAX_AUDIO_QUEUE {
            q.audio.pop_front();
        }
        q.audio.push_back(OutboundItem::Audio { pts_us, payload });
        cv.notify_one();
    }

    pub fn send_capabilities(&self, caps_json: &str) {
        if !self.connected.load(Ordering::Acquire) {
            return;
        }
        let (lock, cv) = &*self.queues;
        let mut q = lock.lock();
        if !q.closed {
            q.control.push_back(OutboundItem::Control {
                msg_type: MessageType::DeviceCapabilities,
                pts_us: 0,
                payload: caps_json.as_bytes().to_vec(),
            });
            cv.notify_one();
        }
    }

    pub fn send_control_ack(&self, ok: bool, message: &str, caps_json: Option<&str>) {
        if !self.connected.load(Ordering::Acquire) {
            return;
        }
        let caps = caps_json.and_then(|j| serde_json::from_str::<DeviceCapabilitiesPayload>(j).ok());
        let ack = ControlAckPayload {
            ok,
            message: message.to_string(),
            error: None,
            capabilities: caps,
        };
        if let Ok(bytes) = serde_json::to_vec(&ack) {
            let (lock, cv) = &*self.queues;
            let mut q = lock.lock();
            if !q.closed {
                q.control.push_back(OutboundItem::Control {
                    msg_type: MessageType::ControlAck,
                    pts_us: 0,
                    payload: bytes,
                });
                cv.notify_one();
            }
        }
    }
}

fn read_packet_sync(stream: &mut TcpStream) -> Result<(PacketHeader, [u8; HEADER_SIZE], Vec<u8>)> {
    let mut raw_hdr = [0u8; HEADER_SIZE];
    stream
        .read_exact(&mut raw_hdr)
        .map_err(|e| CamSpeakError::connection_lost(&e.to_string()))?;
    let hdr = PacketHeader::decode(&raw_hdr)?;
    let mut payload = vec![0u8; hdr.payload_len as usize];
    if !payload.is_empty() {
        stream
            .read_exact(&mut payload)
            .map_err(|e| CamSpeakError::connection_lost(&e.to_string()))?;
    }
    Ok((hdr, raw_hdr, payload))
}

fn write_plain_sync(stream: &mut TcpStream, msg_type: MessageType, seq: u32, payload: &[u8]) -> Result<()> {
    let hdr = PacketHeader {
        version: PROTOCOL_VERSION,
        msg_type,
        flags: 0,
        seq,
        pts_us: 0,
        payload_len: payload.len() as u32,
    };
    stream
        .write_all(&hdr.encode())
        .map_err(|e| CamSpeakError::connection_lost(&e.to_string()))?;
    if !payload.is_empty() {
        stream
            .write_all(payload)
            .map_err(|e| CamSpeakError::connection_lost(&e.to_string()))?;
    }
    Ok(())
}

fn write_encrypted_sync(
    stream: &mut TcpStream,
    cipher: &mut SessionCipher,
    msg_type: MessageType,
    extra_flags: u16,
    pts_us: u64,
    plaintext: &[u8],
) -> Result<usize> {
    let mut hdr = PacketHeader {
        version: PROTOCOL_VERSION,
        msg_type,
        flags: extra_flags,
        seq: 0,
        pts_us,
        payload_len: 0,
    };
    let (raw_hdr, ct) = cipher.encrypt_packet(&mut hdr, plaintext)?;
    stream
        .write_all(&raw_hdr)
        .map_err(|e| CamSpeakError::connection_lost(&e.to_string()))?;
    stream
        .write_all(&ct)
        .map_err(|e| CamSpeakError::connection_lost(&e.to_string()))?;
    Ok(HEADER_SIZE + ct.len())
}

#[allow(clippy::too_many_arguments)]
fn run_session(
    host: &str,
    port: u16,
    pin: &str,
    transport: &str,
    device_name: &str,
    model: &str,
    caps_json: &str,
    stop: Arc<AtomicBool>,
    connected: Arc<AtomicBool>,
    queues: Arc<(Mutex<OutboundQueues>, Condvar)>,
    events: Arc<Mutex<VecDeque<NativeEvent>>>,
    frames_sent: Arc<AtomicU64>,
    frames_dropped: Arc<AtomicU64>,
) -> Result<()> {
    let target = format!("{host}:{port}");
    let addr = target
        .to_socket_addrs()
        .map_err(|e| CamSpeakError::connect_failed(&target, &e.to_string()))?
        .next()
        .ok_or_else(|| CamSpeakError::connect_failed(&target, "DNS/address resolution returned empty"))?;

    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(4))
        .map_err(|e| CamSpeakError::connect_failed(&target, &e.to_string()))?;
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(4)));

    // 1. Send ClientHello with ephemeral X25519 public key + random nonce
    let client_hs = HandshakeState::new();
    let capabilities = serde_json::from_str::<DeviceCapabilitiesPayload>(caps_json).ok();
    let hello = ClientHelloPayload {
        device_id: format!("{model}-{device_name}"),
        device_name: device_name.to_string(),
        model: model.to_string(),
        app_version: env!("CARGO_PKG_VERSION").to_string(),
        transport: transport.to_string(),
        client_pubkey_hex: client_hs.pubkey_hex(),
        client_nonce_hex: client_hs.nonce_hex(),
        capabilities,
    };
    let hello_bytes = serde_json::to_vec(&hello)
        .map_err(|e| CamSpeakError::protocol_invalid(&e.to_string()))?;
    write_plain_sync(&mut stream, MessageType::ClientHello, 0, &hello_bytes)?;

    // 2. Receive ServerHello and verify PC's mutual HMAC proof of the pairing PIN
    let (sh_hdr, _, sh_payload) = read_packet_sync(&mut stream)?;
    if sh_hdr.msg_type != MessageType::ServerHello {
        return Err(CamSpeakError::protocol_invalid("expected ServerHello"));
    }
    let srv: ServerHelloPayload = serde_json::from_slice(&sh_payload)
        .map_err(|e| CamSpeakError::protocol_invalid(&format!("bad ServerHello JSON: {e}")))?;

    let server_nonce = decode_nonce_hex(&srv.server_nonce_hex)?;
    let (cipher, expected_server_mac, client_mac) = client_hs.finish(
        Role::Client,
        pin,
        &srv.server_pubkey_hex,
        &client_hs.nonce_bytes(),
        &server_nonce,
    )?;

    verify_mac_hex(&expected_server_mac, &srv.server_auth_mac_hex)?;

    // 3. Send AuthVerify and await AuthResult
    let verify = AuthVerifyPayload {
        client_auth_mac_hex: hex::encode(client_mac),
    };
    let verify_bytes = serde_json::to_vec(&verify)
        .map_err(|e| CamSpeakError::protocol_invalid(&e.to_string()))?;
    write_plain_sync(&mut stream, MessageType::AuthVerify, 1, &verify_bytes)?;

    let (ar_hdr, _, ar_payload) = read_packet_sync(&mut stream)?;
    if ar_hdr.msg_type != MessageType::AuthResult {
        return Err(CamSpeakError::protocol_invalid("expected AuthResult"));
    }
    let auth_res: AuthResultPayload = serde_json::from_slice(&ar_payload)
        .map_err(|e| CamSpeakError::protocol_invalid(&format!("bad AuthResult JSON: {e}")))?;
    if !auth_res.accepted {
        return Err(auth_res
            .error
            .unwrap_or_else(|| CamSpeakError::auth_rejected("server rejected pairing")));
    }

    // Authenticated! Split socket into independent RX and TX handles sharing directional cipher locks.
    let mut rx_stream = stream
        .try_clone()
        .map_err(|e| CamSpeakError::connection_lost(&e.to_string()))?;
    let _ = rx_stream.set_read_timeout(Some(Duration::from_secs(7)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(3)));

    connected.store(true, Ordering::Release);
    {
        let mut q = events.lock();
        if q.len() >= MAX_EVENTS {
            q.pop_front();
        }
        q.push_back(NativeEvent::State {
            state: "streaming".to_string(),
            host_name: srv.host_name.clone(),
            transport: transport.to_string(),
            session_id: auth_res.session_id.clone(),
        });
    }

    let cipher = Arc::new(Mutex::new(cipher));
    let rx_cipher = cipher.clone();
    let rx_stop = stop.clone();
    let rx_queues = queues.clone();
    let rx_events = events.clone();
    let latest_rtt = Arc::new(AtomicU64::new(0));
    let rx_rtt = latest_rtt.clone();

    let rx_handle = std::thread::Builder::new()
        .name("camspeak-android-rx".into())
        .spawn(move || -> Result<()> {
            while !rx_stop.load(Ordering::Acquire) {
                let (hdr, raw_hdr, enc_payload) = read_packet_sync(&mut rx_stream)?;
                let plaintext = rx_cipher.lock().decrypt_packet(&hdr, &raw_hdr, &enc_payload)?;
                match hdr.msg_type {
                    MessageType::Ping => {
                        let (lock, cv) = &*rx_queues;
                        let mut q = lock.lock();
                        if !q.closed {
                            q.control.push_back(OutboundItem::Control {
                                msg_type: MessageType::Pong,
                                pts_us: hdr.pts_us,
                                payload: Vec::new(),
                            });
                            cv.notify_one();
                        }
                    }
                    MessageType::Pong => {
                        let now_ms = SystemTime::now()
                            .duration_since(UNIX_EPOCH)
                            .map(|d| d.as_millis() as u64)
                            .unwrap_or(0);
                        rx_rtt.store(now_ms.saturating_sub(hdr.pts_us).min(9999), Ordering::Relaxed);
                    }
                    MessageType::ControlCommand => {
                        if let Ok(cmd) = serde_json::from_slice::<ControlCommand>(&plaintext) {
                            let mut eq = rx_events.lock();
                            if eq.len() >= MAX_EVENTS {
                                eq.pop_front();
                            }
                            eq.push_back(NativeEvent::Control { command: cmd });
                        }
                    }
                    MessageType::Goodbye => {
                        break;
                    }
                    _ => {}
                }
            }
            rx_stop.store(true, Ordering::Release);
            let (_, cv) = &*rx_queues;
            cv.notify_all();
            Ok(())
        })
        .map_err(|e| CamSpeakError::connection_lost(&format!("spawn rx thread failed: {e}")))?;

    // TX loop prioritizes Control -> Audio -> Video so voice never blocks behind big keyframes.
    let mut window_start = Instant::now();
    let mut window_bytes: u64 = 0;
    let mut tx_result: Result<()> = Ok(());

    while !stop.load(Ordering::Acquire) {
        let next_item = {
            let (lock, cv) = &*queues;
            let mut q = lock.lock();
            if q.control.is_empty() && q.audio.is_empty() && q.video.is_empty() && !q.closed {
                cv.wait_for(&mut q, Duration::from_millis(200));
            }
            q.control
                .pop_front()
                .or_else(|| q.audio.pop_front())
                .or_else(|| q.video.pop_front())
        };

        if let Some(item) = next_item {
            let sent_res = match item {
                OutboundItem::Control {
                    msg_type,
                    pts_us,
                    payload,
                } => write_encrypted_sync(&mut stream, &mut cipher.lock(), msg_type, 0, pts_us, &payload),
                OutboundItem::Audio { pts_us, payload } => write_encrypted_sync(
                    &mut stream,
                    &mut cipher.lock(),
                    MessageType::AudioFrame,
                    0,
                    pts_us,
                    &payload,
                ),
                OutboundItem::VideoConfig { payload } => write_encrypted_sync(
                    &mut stream,
                    &mut cipher.lock(),
                    MessageType::VideoConfig,
                    0,
                    0,
                    &payload,
                ),
                OutboundItem::VideoFrame {
                    pts_us,
                    is_keyframe,
                    payload,
                } => {
                    let flags = if is_keyframe { FLAG_KEYFRAME } else { 0 };
                    let r = write_encrypted_sync(
                        &mut stream,
                        &mut cipher.lock(),
                        MessageType::VideoFrame,
                        flags,
                        pts_us,
                        &payload,
                    );
                    if r.is_ok() {
                        frames_sent.fetch_add(1, Ordering::Relaxed);
                    }
                    r
                }
                OutboundItem::Goodbye { reason } => {
                    let body = serde_json::to_vec(&GoodbyePayload { reason }).unwrap_or_default();
                    let _ = write_encrypted_sync(
                        &mut stream,
                        &mut cipher.lock(),
                        MessageType::Goodbye,
                        0,
                        0,
                        &body,
                    );
                    break;
                }
            };

            match sent_res {
                Ok(n) => window_bytes += n as u64,
                Err(err) => {
                    tx_result = Err(err);
                    break;
                }
            }
        }

        if window_start.elapsed() >= Duration::from_secs(1) {
            let secs = window_start.elapsed().as_secs_f64().max(0.25);
            let kbps = ((window_bytes as f64 * 8.0) / 1000.0 / secs) as u32;
            window_bytes = 0;
            window_start = Instant::now();

            let mut eq = events.lock();
            if eq.len() >= MAX_EVENTS {
                eq.pop_front();
            }
            eq.push_back(NativeEvent::Stats {
                rtt_ms: latest_rtt.load(Ordering::Relaxed) as u32,
                bitrate_kbps: kbps,
                frames_sent: frames_sent.load(Ordering::Relaxed),
                frames_dropped: frames_dropped.load(Ordering::Relaxed),
            });
        }
    }

    stop.store(true, Ordering::Release);
    let _ = stream.shutdown(std::net::Shutdown::Both);
    let rx_res = rx_handle.join().unwrap_or(Ok(()));
    tx_result.and(rx_res)
}
