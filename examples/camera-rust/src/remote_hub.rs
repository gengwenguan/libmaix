use crate::config::{AppConfig, RuntimeConfig};
use crate::native::NativeEngine;
use crate::netinfo;
use crate::snapshot::SnapshotService;
use crate::tls::{CertificateUpdate, TlsService};
use anyhow::{bail, Context, Result};
use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use bytes::Bytes;
use serde::Serialize;
use serde_json::json;
use sha1::{Digest, Sha1};
use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::{Ipv6Addr, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::sync::mpsc::{self, Sender, SyncSender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const HTTP_TIMEOUT: Duration = Duration::from_secs(5);
const FRAME_QUEUE_ITEMS: usize = 96;
const FRAME_QUEUE_BYTES: usize = 1024 * 1024;

const FRAME_H264: u8 = 1;
const FRAME_AAC: u8 = 2;
const FRAME_PHOTO: u8 = 0x81;

#[derive(Clone, Debug, Serialize)]
pub struct RemoteHubStatus {
    pub enabled: bool,
    pub connected: bool,
    pub configured_url: String,
    pub resolved_url: String,
    pub uploaded_frames: u64,
    pub dropped_frames: u64,
    pub synced_photos: u64,
    pub last_error: String,
}

impl Default for RemoteHubStatus {
    fn default() -> Self {
        Self {
            enabled: false,
            connected: false,
            configured_url: String::new(),
            resolved_url: String::new(),
            uploaded_frames: 0,
            dropped_frames: 0,
            synced_photos: 0,
            last_error: String::new(),
        }
    }
}

struct MediaQueueState {
    frames: VecDeque<FramePacket>,
    frame_bytes: usize,
    dropped_frames: u64,
}

struct FramePacket {
    kind: u8,
    flags: u16,
    pts_us: i64,
    capture_epoch_us: i64,
    data: Bytes,
}

pub struct HubMediaInput {
    config: Arc<RuntimeConfig>,
    connected: AtomicBool,
    state: Mutex<MediaQueueState>,
    ready: Condvar,
}

impl HubMediaInput {
    pub fn new(config: Arc<RuntimeConfig>) -> Arc<Self> {
        Arc::new(Self {
            config,
            connected: AtomicBool::new(false),
            state: Mutex::new(MediaQueueState {
                frames: VecDeque::with_capacity(FRAME_QUEUE_ITEMS),
                frame_bytes: 0,
                dropped_frames: 0,
            }),
            ready: Condvar::new(),
        })
    }

    pub fn is_requested(&self) -> bool {
        remote_media_requested(&self.config.current())
    }

    pub fn is_connected(&self) -> bool {
        self.connected.load(Ordering::Acquire)
    }

    fn set_connected(&self, connected: bool) {
        self.connected.store(connected, Ordering::Release);
        if !connected {
            self.clear();
        }
    }

    fn clear(&self) {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        state.frames.clear();
        state.frame_bytes = 0;
        self.ready.notify_all();
    }

    pub fn push_h264(&self, data: &[u8], pts_us: i64, is_key: bool) {
        if !self.is_requested() || data.is_empty() {
            return;
        }
        self.push_h264_bytes(Bytes::copy_from_slice(data), pts_us, is_key);
    }

    pub fn push_h264_bytes(&self, data: Bytes, pts_us: i64, is_key: bool) {
        self.push_encoded_bytes(FRAME_H264, u16::from(is_key), pts_us, data);
    }

    pub fn push_aac(&self, data: &[u8], pts_us: i64) {
        if !self.is_requested() || data.is_empty() {
            return;
        }
        self.push_aac_bytes(Bytes::copy_from_slice(data), pts_us);
    }

    pub fn push_aac_bytes(&self, data: Bytes, pts_us: i64) {
        self.push_encoded_bytes(FRAME_AAC, 0, pts_us, data);
    }

    fn push_encoded_bytes(&self, kind: u8, flags: u16, pts_us: i64, data: Bytes) {
        if !self.is_requested() || !self.is_connected() || data.is_empty() {
            return;
        }
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        push_frame_locked(
            &mut state,
            FramePacket {
                kind,
                flags,
                pts_us,
                capture_epoch_us: epoch_us(),
                data,
            },
        );
        self.ready.notify_one();
    }

    fn pop_frame(&self, timeout: Duration) -> Option<FramePacket> {
        let state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        let mut state = self
            .ready
            .wait_timeout_while(state, timeout, |state| state.frames.is_empty())
            .unwrap_or_else(|error| error.into_inner())
            .0;
        let frame = state.frames.pop_front();
        if let Some(frame) = &frame {
            state.frame_bytes = state.frame_bytes.saturating_sub(frame.data.len());
        }
        frame
    }

    fn dropped_frames(&self) -> u64 {
        self.state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .dropped_frames
    }
}

fn push_frame_locked(state: &mut MediaQueueState, packet: FramePacket) {
    while !state.frames.is_empty()
        && (state.frames.len() >= FRAME_QUEUE_ITEMS
            || state.frame_bytes.saturating_add(packet.data.len()) > FRAME_QUEUE_BYTES)
    {
        if let Some(dropped) = state.frames.pop_front() {
            state.frame_bytes = state.frame_bytes.saturating_sub(dropped.data.len());
            state.dropped_frames = state.dropped_frames.saturating_add(1);
        }
    }
    state.frame_bytes = state.frame_bytes.saturating_add(packet.data.len());
    state.frames.push_back(packet);
}

pub struct RemoteHub {
    engine: Arc<NativeEngine>,
    status: Arc<Mutex<RemoteHubStatus>>,
    stop: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
}

struct CertificateJob {
    update: CertificateUpdate,
    reply: Sender<String>,
}

impl RemoteHub {
    pub fn start(
        config: Arc<RuntimeConfig>,
        media: Arc<HubMediaInput>,
        engine: Arc<NativeEngine>,
        snapshot: Arc<SnapshotService>,
        tls: Arc<TlsService>,
    ) -> Result<Self> {
        let status = Arc::new(Mutex::new(RemoteHubStatus::default()));
        let stop = Arc::new(AtomicBool::new(false));
        let (certificate_sender, certificate_receiver) = mpsc::sync_channel::<CertificateJob>(1);
        let certificate_thread = {
            let tls = tls.clone();
            let stop = stop.clone();
            thread::Builder::new().name("camera-tls-install".to_owned())
                .stack_size(256 * 1024).spawn(move || {
                    while !stop.load(Ordering::Acquire) {
                        match certificate_receiver.recv_timeout(Duration::from_millis(200)) {
                            Ok(job) => { let _ = job.reply.send(tls.acknowledge(&job.update)); }
                            Err(mpsc::RecvTimeoutError::Timeout) => {}
                            Err(mpsc::RecvTimeoutError::Disconnected) => break,
                        }
                    }
                })?
        };
        let frame_thread = {
            let config = config.clone();
            let media = media.clone();
            let status = status.clone();
            let stop = stop.clone();
            let engine = engine.clone();
            let frame_snapshot = snapshot.clone();
            thread::Builder::new()
                .name("camera-hub-frame-link".to_owned())
                .stack_size(384 * 1024)
                .spawn(move || {
                    frame_link_loop(config, media, engine, frame_snapshot, status, stop, tls, certificate_sender)
                })?
        };
        Ok(Self {
            engine,
            status,
            stop,
            threads: vec![frame_thread, certificate_thread],
        })
    }

    pub fn status(&self) -> RemoteHubStatus {
        self.status
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    pub fn apply_config(&self, config: &AppConfig) -> Result<()> {
        self.engine.set_config(config)
    }
}

impl Drop for RemoteHub {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn frame_link_loop(
    config: Arc<RuntimeConfig>,
    media: Arc<HubMediaInput>,
    engine: Arc<NativeEngine>,
    snapshot: Arc<SnapshotService>,
    status: Arc<Mutex<RemoteHubStatus>>,
    stop: Arc<AtomicBool>,
    tls: Arc<TlsService>,
    certificate_sender: SyncSender<CertificateJob>,
) {
    while !stop.load(Ordering::Acquire) {
        let current = config.current();
        if !remote_media_requested(&current) {
            engine.set_remote_video_active(false);
            set_frame_link_status(&status, &media, &current, "", false, None);
            sleep_interruptible(&stop, Duration::from_secs(1));
            continue;
        }
        let result = resolved_endpoint(&current).and_then(|endpoint| {
            let resolved_url = endpoint.url();
            let mut websocket = FrameWebSocket::connect(
                &endpoint,
                &current.camera_hub_device_id,
                &current.camera_hub_link_token,
            )?;
            let (reply_sender, replies) = mpsc::channel::<String>();
            engine.set_remote_video_active(true);
            media.set_connected(true);
            let mut sequence = 1u32;
            let mut waiting_for_keyframe = true;
            let mut last_hello: Option<Instant> = None;
            let mut last_status_update = Instant::now();
            set_frame_link_status(&status, &media, &current, &resolved_url, true, None);
            loop {
                if stop.load(Ordering::Acquire) {
                    return Ok(());
                }
                let latest = config.current();
                if !remote_media_requested(&latest)
                    || latest.camera_hub_url != current.camera_hub_url
                    || latest.camera_hub_follow_board_prefix
                        != current.camera_hub_follow_board_prefix
                    || latest.camera_hub_device_id != current.camera_hub_device_id
                    || latest.camera_hub_link_token != current.camera_hub_link_token
                {
                    return Ok(());
                }
                if last_hello.is_none_or(|at| at.elapsed() >= Duration::from_secs(10)) {
                    let mut hello = json!({
                        "type": "hello",
                        "firmware": env!("CARGO_PKG_VERSION"),
                        "ipv6": netinfo::global_ipv6(&latest.mqtt_iface),
                        "last_photo": snapshot.latest_camera_hub_source_name(),
                        "certificate": { "protocol": 1, "bundle_sha256": tls.hash() },
                    });
                    if tls.modern() {
                        hello.as_object_mut().unwrap().remove("certificate");
                    }
                    websocket.send_text(&hello.to_string())?;
                    last_hello = Some(Instant::now());
                }
                while let Ok(reply) = replies.try_recv() {
                    websocket.send_text(&reply)?;
                }
                if let Some(packet) = media.pop_frame(Duration::from_millis(5)) {
                    if packet.kind == FRAME_H264 {
                        if waiting_for_keyframe {
                            if packet.flags == 0 {
                                continue;
                            }
                            waiting_for_keyframe = false;
                        }
                    }
                    websocket.send_binary(&encode_link_packet(sequence, &packet))?;
                    sequence = sequence.wrapping_add(1);
                    let mut value = status.lock().unwrap_or_else(|error| error.into_inner());
                    value.uploaded_frames = value.uploaded_frames.saturating_add(1);
                }
                while let Some((opcode, payload)) = websocket.read_message()? {
                    match opcode {
                        0x1 => {
                            if let Some(response) = clock_sync_response(&payload) {
                                websocket.send_text(&response)?;
                            } else if let Ok(value) = serde_json::from_slice::<serde_json::Value>(&payload) {
                                if value["type"].as_str() == Some("certificate_update") {
                                    let hash = value["bundle_sha256"].as_str().unwrap_or_default().to_owned();
                                    let job = serde_json::from_value::<CertificateUpdate>(value)
                                        .map_err(anyhow::Error::from).and_then(|update| {
                                            certificate_sender.try_send(CertificateJob { update, reply: reply_sender.clone() })
                                                .map_err(|_| anyhow::anyhow!("certificate worker busy"))
                                        });
                                    if let Err(error) = job {
                                        websocket.send_text(&json!({
                                            "type": "certificate_ack", "bundle_sha256": hash,
                                            "ok": false, "reloaded": false, "error": error.to_string(),
                                        }).to_string())?;
                                    }
                                }
                            }
                        }
                        0x2 => handle_link_binary(&payload, &snapshot, &status),
                        0x9 => {
                            let _ = websocket.send_control(0xA, &payload);
                        }
                        0x8 => bail!("camera-hub closed frame link"),
                        _ => {}
                    }
                }
                if last_status_update.elapsed() >= Duration::from_secs(2) {
                    set_frame_link_status(&status, &media, &latest, &resolved_url, true, None);
                    last_status_update = Instant::now();
                }
            }
        });
        media.set_connected(false);
        engine.set_remote_video_active(false);
        let resolved_url = resolved_endpoint(&current)
            .map(|endpoint| endpoint.url())
            .unwrap_or_default();
        set_frame_link_status(
            &status,
            &media,
            &current,
            &resolved_url,
            false,
            result.err().map(|error| format!("frame link: {error:#}")),
        );
        sleep_interruptible(&stop, Duration::from_secs(1));
    }
}

fn set_frame_link_status(
    status: &Mutex<RemoteHubStatus>,
    media: &HubMediaInput,
    config: &AppConfig,
    resolved_url: &str,
    connected: bool,
    error: Option<String>,
) {
    let mut value = status.lock().unwrap_or_else(|error| error.into_inner());
    value.enabled = remote_media_requested(config);
    value.configured_url.clone_from(&config.camera_hub_url);
    value.resolved_url = resolved_url.to_owned();
    value.connected = connected;
    if connected {
        value.last_error.clear();
    }
    value.dropped_frames = media.dropped_frames();
    if let Some(error) = error {
        value.last_error = error;
    }
}

fn clock_sync_response(data: &[u8]) -> Option<String> {
    let source_receive_epoch_us = epoch_us();
    let value = serde_json::from_slice::<serde_json::Value>(data).ok()?;
    if value.get("type")?.as_str()? != "clock_sync_request" {
        return None;
    }
    let server_send_epoch_us = value.get("server_send_epoch_us")?.as_i64()?;
    Some(
        json!({
            "type": "clock_sync_response",
            "server_send_epoch_us": server_send_epoch_us,
            "source_receive_epoch_us": source_receive_epoch_us,
            "source_send_epoch_us": epoch_us(),
        })
        .to_string(),
    )
}

fn handle_link_binary(data: &[u8], snapshot: &SnapshotService, status: &Mutex<RemoteHubStatus>) {
    let Ok((kind, _, _, _, payload)) = decode_link_packet(data) else {
        return;
    };
    if kind != FRAME_PHOTO || payload.len() < 2 {
        return;
    }
    let name_len = u16::from_be_bytes([payload[0], payload[1]]) as usize;
    if payload.len() < 2 + name_len {
        return;
    }
    let Ok(name) = std::str::from_utf8(&payload[2..2 + name_len]) else {
        return;
    };
    if snapshot
        .import_camera_hub_jpeg(name, &payload[2 + name_len..])
        .is_ok()
    {
        let mut value = status.lock().unwrap_or_else(|error| error.into_inner());
        value.synced_photos = value.synced_photos.saturating_add(1);
    }
}

fn encode_link_packet(sequence: u32, packet: &FramePacket) -> Vec<u8> {
    let mut output = Vec::with_capacity(32 + packet.data.len());
    output.extend_from_slice(b"CHP1");
    output.push(packet.kind);
    output.push(2);
    output.extend_from_slice(&packet.flags.to_be_bytes());
    output.extend_from_slice(&sequence.to_be_bytes());
    output.extend_from_slice(&packet.pts_us.to_be_bytes());
    output.extend_from_slice(&(packet.data.len() as u32).to_be_bytes());
    output.extend_from_slice(&packet.capture_epoch_us.to_be_bytes());
    output.extend_from_slice(&packet.data);
    output
}

fn epoch_us() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|value| i64::try_from(value.as_micros()).unwrap_or(i64::MAX))
        .unwrap_or_default()
}

fn decode_link_packet(data: &[u8]) -> Result<(u8, u16, u32, i64, &[u8])> {
    if data.len() < 24 || &data[..4] != b"CHP1" || data[5] != 1 {
        bail!("invalid frame link packet");
    }
    let flags = u16::from_be_bytes([data[6], data[7]]);
    let sequence = u32::from_be_bytes(data[8..12].try_into()?);
    let pts_us = i64::from_be_bytes(data[12..20].try_into()?);
    let length = u32::from_be_bytes(data[20..24].try_into()?) as usize;
    if data.len() != 24 + length {
        bail!("invalid frame link payload length");
    }
    Ok((data[4], flags, sequence, pts_us, &data[24..]))
}

struct FrameWebSocket {
    stream: TcpStream,
    received: Vec<u8>,
    mask_sequence: u32,
}

fn split_handshake_response(response: &[u8]) -> Result<(&str, &[u8])> {
    let header_end = response
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .context("missing HTTP header terminator")?;
    let header = std::str::from_utf8(&response[..header_end])?;
    Ok((header, &response[header_end + 4..]))
}

fn write_all_timeout(stream: &mut TcpStream, data: &[u8], timeout: Duration) -> Result<()> {
    use std::os::unix::io::AsRawFd;
    let deadline = Instant::now() + timeout;
    let mut offset = 0usize;
    while offset < data.len() {
        match stream.write(&data[offset..]) {
            Ok(0) => bail!("frame link closed during write"),
            Ok(written) => offset += written,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    bail!("frame link write timeout");
                }
                let mut pollfd = libc::pollfd {
                    fd: stream.as_raw_fd(),
                    events: libc::POLLOUT,
                    revents: 0,
                };
                let timeout_ms = remaining.as_millis().clamp(1, i32::MAX as u128) as i32;
                let rc = unsafe { libc::poll(&mut pollfd, 1, timeout_ms) };
                if rc < 0 {
                    let err = std::io::Error::last_os_error();
                    if err.kind() == std::io::ErrorKind::Interrupted {
                        continue;
                    }
                    return Err(err.into());
                }
                if rc == 0 {
                    bail!("frame link write timeout");
                }
            }
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

impl FrameWebSocket {
    fn connect(endpoint: &Endpoint, device_id: &str, link_token: &str) -> Result<Self> {
        let mut stream = endpoint.connect()?;
        stream.set_read_timeout(Some(HTTP_TIMEOUT))?;
        stream.set_write_timeout(Some(HTTP_TIMEOUT))?;
        let nonce = Instant::now().elapsed().as_nanos() as u64
            ^ u64::from(std::process::id())
            ^ (device_id.len() as u64).rotate_left(17);
        let key = STANDARD.encode(nonce.to_be_bytes());
        let host = if endpoint.host.contains(':') {
            format!("[{}]:{}", endpoint.host, endpoint.port)
        } else {
            format!("{}:{}", endpoint.host, endpoint.port)
        };
        let path = format!(
            "{}/api/v1/devices/{}/link",
            endpoint.base_path.trim_end_matches('/'),
            device_id
        );
        let auth_header = if link_token.is_empty() {
            String::new()
        } else {
            format!("Authorization: Bearer {link_token}\r\n")
        };
        let request = format!(
            "GET {path} HTTP/1.1\r\nHost: {host}\r\nUpgrade: websocket\r\n\
             Connection: Upgrade\r\nSec-WebSocket-Version: 13\r\n\
             Sec-WebSocket-Key: {key}\r\n{auth_header}\r\n"
        );
        stream.write_all(request.as_bytes())?;
        let mut response = Vec::new();
        loop {
            if response.windows(4).any(|window| window == b"\r\n\r\n") {
                break;
            }
            let mut buffer = [0u8; 1024];
            let size = stream.read(&mut buffer)?;
            if size == 0 || response.len() + size > 16 * 1024 {
                bail!("invalid frame link handshake");
            }
            response.extend_from_slice(&buffer[..size]);
        }
        let (header, trailing) = split_handshake_response(&response)?;
        if !header.starts_with("HTTP/1.1 101 ") {
            bail!("frame link upgrade failed");
        }
        let expected = websocket_accept(&key);
        if !header.lines().any(|line| {
            line.split_once(':').is_some_and(|(name, value)| {
                name.eq_ignore_ascii_case("Sec-WebSocket-Accept") && value.trim() == expected
            })
        }) {
            bail!("frame link accept key mismatch");
        }
        stream.set_nonblocking(true)?;
        let mut received = Vec::with_capacity(64 * 1024);
        received.extend_from_slice(trailing);
        Ok(Self {
            stream,
            received,
            mask_sequence: 1,
        })
    }

    fn send_text(&mut self, text: &str) -> Result<()> {
        self.send_control(0x1, text.as_bytes())
    }

    fn send_binary(&mut self, data: &[u8]) -> Result<()> {
        self.send_control(0x2, data)
    }

    fn send_control(&mut self, opcode: u8, data: &[u8]) -> Result<()> {
        let mask = self.mask_sequence.to_be_bytes();
        self.mask_sequence = self.mask_sequence.wrapping_add(1);
        let mut frame = Vec::with_capacity(data.len() + 14);
        frame.push(0x80 | opcode);
        if data.len() < 126 {
            frame.push(0x80 | data.len() as u8);
        } else if data.len() <= u16::MAX as usize {
            frame.push(0x80 | 126);
            frame.extend_from_slice(&(data.len() as u16).to_be_bytes());
        } else {
            frame.push(0x80 | 127);
            frame.extend_from_slice(&(data.len() as u64).to_be_bytes());
        }
        frame.extend_from_slice(&mask);
        frame.extend(
            data.iter()
                .enumerate()
                .map(|(index, byte)| byte ^ mask[index % 4]),
        );
        write_all_timeout(&mut self.stream, &frame, HTTP_TIMEOUT)?;
        Ok(())
    }

    fn read_message(&mut self) -> Result<Option<(u8, Vec<u8>)>> {
        let mut buffer = [0u8; 8192];
        loop {
            match self.stream.read(&mut buffer) {
                Ok(0) => bail!("frame link closed"),
                Ok(size) => self.received.extend_from_slice(&buffer[..size]),
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    break;
                }
                Err(error) => return Err(error.into()),
            }
        }
        let Some((opcode, payload, consumed)) = parse_server_frame(&self.received)? else {
            return Ok(None);
        };
        self.received.drain(..consumed);
        Ok(Some((opcode, payload)))
    }
}

fn parse_server_frame(data: &[u8]) -> Result<Option<(u8, Vec<u8>, usize)>> {
    if data.len() < 2 {
        return Ok(None);
    }
    let opcode = data[0] & 0x0f;
    let masked = data[1] & 0x80 != 0;
    let mut offset = 2usize;
    let mut length = usize::from(data[1] & 0x7f);
    if length == 126 {
        if data.len() < 4 {
            return Ok(None);
        }
        length = u16::from_be_bytes([data[2], data[3]]) as usize;
        offset = 4;
    } else if length == 127 {
        if data.len() < 10 {
            return Ok(None);
        }
        length = u64::from_be_bytes(data[2..10].try_into()?) as usize;
        offset = 10;
    }
    if length > 2 * 1024 * 1024 {
        bail!("frame link message too large");
    }
    let mask = if masked {
        if data.len() < offset + 4 {
            return Ok(None);
        }
        let mask = [
            data[offset],
            data[offset + 1],
            data[offset + 2],
            data[offset + 3],
        ];
        offset += 4;
        Some(mask)
    } else {
        None
    };
    if data.len() < offset + length {
        return Ok(None);
    }
    let mut payload = data[offset..offset + length].to_vec();
    if let Some(mask) = mask {
        for (index, byte) in payload.iter_mut().enumerate() {
            *byte ^= mask[index % 4];
        }
    }
    Ok(Some((opcode, payload, offset + length)))
}

fn websocket_accept(key: &str) -> String {
    let mut digest = Sha1::new();
    digest.update(key.as_bytes());
    digest.update(b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11");
    STANDARD.encode(digest.finalize())
}

fn remote_media_requested(config: &AppConfig) -> bool {
    !config.camera_hub_url.trim().is_empty()
}

fn sleep_interruptible(stop: &AtomicBool, duration: Duration) {
    let mut remaining = duration;
    while !stop.load(Ordering::Acquire) && !remaining.is_zero() {
        let slice = remaining.min(Duration::from_millis(250));
        thread::sleep(slice);
        remaining = remaining.saturating_sub(slice);
    }
}

struct Endpoint {
    host: String,
    port: u16,
    base_path: String,
}

impl Endpoint {
    fn url(&self) -> String {
        let host = if self.host.contains(':') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        format!("http://{host}:{}{}", self.port, self.base_path)
    }

    fn connect(&self) -> Result<TcpStream> {
        let stream = (self.host.as_str(), self.port)
            .to_socket_addrs()?
            .find_map(|address| TcpStream::connect_timeout(&address, HTTP_TIMEOUT).ok())
            .context("connect camera-hub")?;
        stream.set_nodelay(true)?;
        Ok(stream)
    }
}

fn resolved_endpoint(config: &crate::config::AppConfig) -> Result<Endpoint> {
    let mut endpoint = parse_http_url(&config.camera_hub_url)?;
    if config.camera_hub_follow_board_prefix {
        let board = netinfo::global_ipv6(&config.mqtt_iface);
        if let (Ok(board), Ok(target)) =
            (board.parse::<Ipv6Addr>(), endpoint.host.parse::<Ipv6Addr>())
        {
            endpoint.host = follow_prefix(board, target).to_string();
        }
    }
    Ok(endpoint)
}

fn follow_prefix(board: Ipv6Addr, target: Ipv6Addr) -> Ipv6Addr {
    let board = board.segments();
    let target = target.segments();
    Ipv6Addr::new(
        board[0], board[1], board[2], board[3], target[4], target[5], target[6], target[7],
    )
}

fn parse_http_url(url: &str) -> Result<Endpoint> {
    let remainder = url
        .trim()
        .strip_prefix("http://")
        .context("camera-hub URL must start with http://")?;
    let (authority, path) = remainder
        .split_once('/')
        .map_or((remainder, String::new()), |(authority, path)| {
            (authority, format!("/{path}"))
        });
    let (host, port) = if let Some(ipv6) = authority.strip_prefix('[') {
        let end = ipv6.find(']').context("invalid bracketed IPv6 URL")?;
        let host = ipv6[..end].to_owned();
        let suffix = &ipv6[end + 1..];
        let port = suffix
            .strip_prefix(':')
            .unwrap_or("80")
            .parse::<u16>()
            .context("invalid camera-hub port")?;
        (host, port)
    } else if let Some((host, port)) = authority.rsplit_once(':') {
        if host.contains(':') {
            bail!("camera-hub IPv6 address must use brackets");
        }
        (host.to_owned(), port.parse::<u16>()?)
    } else {
        (authority.to_owned(), 80)
    };
    if host.is_empty() {
        bail!("camera-hub URL is missing host");
    }
    Ok(Endpoint {
        host,
        port,
        base_path: path,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn follows_board_slash_64_prefix() {
        let board = "2409:8a1e:7a52:abcd:a22c:36ff:febd:4feb".parse().unwrap();
        let target = "2409:8a1e:7a52:c9b0:528f:4cff:feef:dd90".parse().unwrap();
        assert_eq!(
            follow_prefix(board, target).to_string(),
            "2409:8a1e:7a52:abcd:528f:4cff:feef:dd90"
        );
    }

    #[test]
    fn parses_bracketed_ipv6_url() {
        let endpoint =
            parse_http_url("http://[2409:8a1e:7a52:c9b0:528f:4cff:feef:dd90]/base").unwrap();
        assert_eq!(endpoint.port, 80);
        assert_eq!(endpoint.base_path, "/base");
    }

    #[test]
    fn configured_url_controls_upload() {
        let mut config = AppConfig::default();
        assert!(remote_media_requested(&config));
        config.camera_hub_url.clear();
        assert!(!remote_media_requested(&config));
    }

    #[test]
    fn encodes_media_with_chp1_v2_capture_clock() {
        let packet = FramePacket {
            kind: FRAME_H264,
            flags: 1,
            pts_us: 123_456,
            capture_epoch_us: 1_765_000_000_123_456,
            data: Bytes::from_static(&[1, 2, 3]),
        };
        let encoded = encode_link_packet(7, &packet);
        assert_eq!(&encoded[..4], b"CHP1");
        assert_eq!(encoded[5], 2);
        assert_eq!(u32::from_be_bytes(encoded[8..12].try_into().unwrap()), 7);
        assert_eq!(
            i64::from_be_bytes(encoded[24..32].try_into().unwrap()),
            packet.capture_epoch_us
        );
        assert_eq!(&encoded[32..], &packet.data[..]);
    }

    #[test]
    fn encodes_chp1_v2_cross_repo_golden_vector() {
        let packet = FramePacket {
            kind: FRAME_H264,
            flags: 1,
            pts_us: 123_456,
            capture_epoch_us: 1_765_000_000_123_456,
            data: Bytes::from_static(&[0x00, 0x00, 0x00, 0x01, 0x65, 0x88]),
        };
        let encoded = encode_link_packet(7, &packet);
        let hex: String = encoded.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(
            hex,
            "434850310102000100000007000000000001e240000000060006454216093240000000016588"
        );
    }

    #[test]
    fn push_h264_bytes_preserves_shared_allocation() {
        let path = std::env::temp_dir().join(format!("camera-hub-zero-copy-{}.json", std::process::id()));
        let config = Arc::new(RuntimeConfig::load(path.clone()).unwrap());
        let media = HubMediaInput::new(config);
        media.set_connected(true);
        let shared = Bytes::from_static(&[0, 0, 0, 1, 0x65, 0x88]);
        let ptr = shared.as_ptr();
        media.push_h264_bytes(shared, 42, true);
        let popped = media.pop_frame(Duration::ZERO).unwrap();
        assert_eq!(popped.data.as_ptr(), ptr);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn answers_clock_sync_request_with_source_timestamps() {
        let response =
            clock_sync_response(br#"{"type":"clock_sync_request","server_send_epoch_us":123456}"#)
                .unwrap();
        let value: serde_json::Value = serde_json::from_str(&response).unwrap();
        assert_eq!(value["type"], "clock_sync_response");
        assert_eq!(value["server_send_epoch_us"], 123456);
        assert!(value["source_receive_epoch_us"].as_i64().unwrap() > 0);
        assert!(
            value["source_send_epoch_us"].as_i64().unwrap()
                >= value["source_receive_epoch_us"].as_i64().unwrap()
        );
    }

    #[test]
    fn splits_coalesced_handshake_and_binary_ws_frame() {
        let mut raw = b"HTTP/1.1 101 Switching Protocols\r\nSec-WebSocket-Accept: abc\r\n\r\n".to_vec();
        let trailing = [0x81u8, 0x02, 0xff, 0xfe];
        raw.extend_from_slice(&trailing);
        let (header, rest) = split_handshake_response(&raw).unwrap();
        assert!(header.starts_with("HTTP/1.1 101 "));
        assert_eq!(rest, &trailing);
    }
}
