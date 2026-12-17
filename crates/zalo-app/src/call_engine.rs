//! Bộ điều phối cuộc gọi 1-1 (ZRTC + SRTP).
//!
//! - Gọi đi: `requestcall` → relay handshake → offer → chờ answer → media.
//! - Gọi đến: WS event `request` → dựng `IncomingCall` → nghe máy → answer → media.
//! - Event đẩy UI qua `AppCore::emit("call-state", ..)`.
//!
//! Không log session/secret. Media dùng `zalo_media::audio::AudioEngine`.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::sync::mpsc;

use zalo_core::api;
use zalo_core::call::events::parse_voip_events;
use zalo_core::call::relay::{InitParams, RelayClient};
use zalo_core::call::rtp::{PT_H264, PT_H264_PARAM, PT_HEVC, PT_HEVC_PARAM, PT_OPUS};
use zalo_core::call::session::parse_request_call_response;
use zalo_core::call::signalling::Signalling;
use zalo_core::call::transport::MediaTransport;
use zalo_core::context::{create_pc_context, PC_USER_AGENT};
use zalo_media::audio::AudioEngine;

use crate::call_video::{self, H264Assembler};
use crate::core::AppCore;

const CODEC_OPUS: &str =
    r#"[{"dynamicFptime":0,"frmPtime":20,"name":"opus/16000/1","payload":112}]"#;

/// Ảnh chụp phiên đăng nhập để task gọi không cần giữ lock.
#[derive(Clone)]
pub struct SessionSnapshot {
    pub uid: String,
    pub secret_key: String,
    pub imei: String,
    pub cookies: String,
    pub service_map: Value,
    pub zpw_ws: Vec<String>,
}

enum Cmd {
    Hangup,
    Mute(bool),
    SpeakerOff(bool),
    Camera(bool),
    ScreenShareStart {
        capture: zalo_media::video::VideoCapture,
        portal: Option<crate::screen_portal::PortalCastSession>,
    },
    ScreenShareStop,
    SetDevice {
        input: Option<String>,
        output: Option<String>,
    },
}

pub struct ActiveCall {
    pub call_id: u64,
    pub peer_uid: String,
    cmd: mpsc::UnboundedSender<Cmd>,
    muted: Arc<AtomicBool>,
}

/// Cuộc gọi đến đang đổ chuông (chờ người dùng bấm nghe/từ chối).
#[derive(Clone)]
pub struct IncomingCall {
    pub call_id: u64,
    pub peer_uid: String,
    pub peer_short: u32,
    pub our_short: u32,
    pub video: bool,
    pub servers: Vec<String>,
    pub p2p: Vec<std::net::SocketAddr>,
    pub session: String,
    pub srtp_key: String,
    pub peer_srtp_mode: i64,
}

#[derive(Default)]
pub struct CallManager {
    pub(crate) current: Mutex<Option<ActiveCall>>,
    incoming: Mutex<Option<IncomingCall>>,
    /// Kênh sự kiện WS hiện tại (cuộc gọi đang chạy nghe từ đây).
    event_tx: Mutex<Option<mpsc::UnboundedSender<Value>>>,
    /// Ngăn mở 2 hộp thoại ScreenCast portal cùng lúc trong cuộc gọi 1:1.
    screen_share_pending: AtomicBool,
}

impl CallManager {
    pub fn call_id(&self) -> Option<u64> {
        self.current
            .lock()
            .ok()
            .and_then(|c| c.as_ref().map(|c| c.call_id))
    }

    pub fn peer_of(&self, call_id: u64) -> Option<String> {
        let cur = self.current.lock().ok()?;
        cur.as_ref()
            .filter(|c| c.call_id == call_id)
            .map(|c| c.peer_uid.clone())
    }

    pub fn hangup(&self) -> bool {
        let Ok(cur) = self.current.lock() else {
            return false;
        };
        if let Some(call) = cur.as_ref() {
            let _ = call.cmd.send(Cmd::Hangup);
            true
        } else {
            false
        }
    }

    pub fn set_mute(&self, muted: bool) -> bool {
        let Ok(cur) = self.current.lock() else {
            return false;
        };
        if let Some(call) = cur.as_ref() {
            call.muted.store(muted, Ordering::Relaxed);
            let _ = call.cmd.send(Cmd::Mute(muted));
            true
        } else {
            false
        }
    }

    pub fn set_speaker_off(&self, off: bool) -> bool {
        let Ok(cur) = self.current.lock() else {
            return false;
        };
        if let Some(call) = cur.as_ref() {
            let _ = call.cmd.send(Cmd::SpeakerOff(off));
            true
        } else {
            false
        }
    }

    pub fn set_camera(&self, on: bool) -> bool {
        let Ok(cur) = self.current.lock() else {
            return false;
        };
        if let Some(call) = cur.as_ref() {
            let _ = call.cmd.send(Cmd::Camera(on));
            true
        } else {
            false
        }
    }

    pub fn stop_screen_share(&self) -> bool {
        let Ok(cur) = self.current.lock() else {
            return false;
        };
        if let Some(call) = cur.as_ref() {
            let _ = call.cmd.send(Cmd::ScreenShareStop);
            true
        } else {
            false
        }
    }

    fn start_screen_share_cmd(
        &self,
        expected_call_id: u64,
        capture: zalo_media::video::VideoCapture,
        portal: Option<crate::screen_portal::PortalCastSession>,
    ) -> Result<(), (zalo_media::video::VideoCapture, Option<crate::screen_portal::PortalCastSession>)> {
        let Ok(cur) = self.current.lock() else {
            return Err((capture, portal));
        };
        let Some(call) = cur.as_ref().filter(|c| c.call_id == expected_call_id) else {
            return Err((capture, portal));
        };
        if let Err(mpsc::error::SendError(Cmd::ScreenShareStart { capture, portal })) =
            call.cmd.send(Cmd::ScreenShareStart { capture, portal })
        {
            return Err((capture, portal));
        }
        Ok(())
    }

    pub fn set_audio_device(&self, input: Option<String>, output: Option<String>) -> bool {
        let Ok(cur) = self.current.lock() else {
            return false;
        };
        if let Some(call) = cur.as_ref() {
            let _ = call.cmd.send(Cmd::SetDevice { input, output });
            true
        } else {
            false
        }
    }

    pub fn incoming(&self) -> Option<IncomingCall> {
        self.incoming.lock().ok().and_then(|i| i.clone())
    }

    pub fn incoming_json(&self) -> Option<Value> {
        self.incoming().map(|i| {
            json!({
                "state": "incoming",
                "call_id": i.call_id,
                "peer_uid": i.peer_uid,
                "video": i.video,
            })
        })
    }

    fn take_incoming(&self, call_id: u64) -> Option<IncomingCall> {
        let mut inc = self.incoming.lock().ok()?;
        if inc.as_ref().map(|i| i.call_id) == Some(call_id) {
            inc.take()
        } else {
            None
        }
    }

    fn clear_incoming(&self, call_id: u64) {
        if let Ok(mut inc) = self.incoming.lock() {
            if inc.as_ref().map(|i| i.call_id) == Some(call_id) {
                *inc = None;
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Phiên + log
// ---------------------------------------------------------------------------

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub(crate) fn snapshot(core: &AppCore) -> Result<SessionSnapshot, String> {
    let parts = core.session_parts()?;
    let service_map = core.service_map_value();
    let zpw_ws = AppCore::lock(&core.zpw_ws)?.clone();
    Ok(SessionSnapshot {
        uid: parts.ctx.uid.clone().unwrap_or_default(),
        secret_key: parts.secret,
        imei: parts.imei,
        cookies: parts.cookies,
        service_map,
        zpw_ws,
    })
}

/// Tóm tắt key/session để debug mà không lộ secret: `len=152 pre=Ab3X9...`.
fn short_key(s: &str) -> String {
    let pre: String = s.chars().take(6).collect();
    format!("len={} pre={}..", s.len(), pre)
}

/// Hình dạng chuỗi (giữ ký tự phân tách, che chữ/số thành lớp) để đoán encoding
/// mà không lộ secret: `A`=HOA, `a`=thường, `9`=số, còn lại giữ nguyên.
fn shape_of(s: &str) -> String {
    let mut out = String::with_capacity(s.len().min(160));
    for c in s.chars().take(160) {
        if c.is_ascii_uppercase() {
            out.push('A');
        } else if c.is_ascii_lowercase() {
            out.push('a');
        } else if c.is_ascii_digit() {
            out.push('9');
        } else {
            out.push(c);
        }
    }
    // Nén dãy lặp để log gọn: `aaaa` -> `a*4`.
    let mut compact = String::with_capacity(out.len());
    let mut prev = '\0';
    let mut run = 0usize;
    let flush = |p: char, r: usize, dst: &mut String| {
        if r == 1 {
            dst.push(p);
        } else if r > 1 {
            dst.push(p);
            dst.push('*');
            dst.push_str(&r.to_string());
        }
    };
    for c in out.chars() {
        if c == prev {
            run += 1;
        } else {
            flush(prev, run, &mut compact);
            prev = c;
            run = 1;
        }
    }
    flush(prev, run, &mut compact);
    format!("len={} shape={}", s.len(), compact)
}

/// Che mọi chuỗi dài trong JSON debug (giữ 6 ký tự đầu + shape) để lộ cấu trúc
/// response mà không lộ secret: `len=154 pre=Ab3X9R.. shape=...`.
pub fn redact_long_strings(v: &mut Value) {
    match v {
        Value::Object(m) => {
            for val in m.values_mut() {
                redact_long_strings(val);
            }
        }
        Value::Array(a) => {
            for x in a.iter_mut() {
                redact_long_strings(x);
            }
        }
        Value::String(s) => {
            if s.trim_start().starts_with('{') || s.trim_start().starts_with('[') {
                if let Ok(mut p) = serde_json::from_str::<Value>(s) {
                    redact_long_strings(&mut p);
                    *s = p.to_string();
                    return;
                }
            }
            if s.len() > 40 {
                *s = format!("{} {}", short_key(s), shape_of(s));
            }
        }
        _ => {}
    }
}

/// Che các field secret trong JSON answer trước khi ghi log debug.
pub fn call_engine_redact(v: &mut Value) {
    const KEYS: [&str; 6] = ["sessId", "session", "session_id", "srtpKey", "srtp_key", "mediaKey"];
    match v {
        Value::Object(m) => {
            for (k, val) in m.iter_mut() {
                if KEYS.contains(&k.as_str()) {
                    if let Some(s) = val.as_str() {
                        *val = Value::String(short_key(s));
                    }
                } else {
                    call_engine_redact(val);
                }
            }
        }
        Value::Array(a) => {
            for x in a.iter_mut() {
                call_engine_redact(x);
            }
        }
        Value::String(s) => {
            if s.trim_start().starts_with('{') || s.trim_start().starts_with('[') {
                if let Ok(mut p) = serde_json::from_str::<Value>(s) {
                    call_engine_redact(&mut p);
                    *s = p.to_string();
                }
            }
        }
        _ => {}
    }
}

pub(crate) fn log_call(core: &AppCore, msg: impl AsRef<str>) {
    log(core, msg);
}

fn log(core: &AppCore, msg: impl AsRef<str>) {
    use std::io::Write;
    let line = format!("[{}] {}\n", now_ms() % 1_000_000, msg.as_ref());
    eprint!("{line}");
    let dir = core.data_dir.clone();
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join("call.log");
    if let Ok(md) = std::fs::metadata(&path) {
        if md.len() > 5 * 1024 * 1024 {
            let _ = std::fs::rename(&path, dir.join("call.log.1"));
        }
    }
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        let _ = f.write_all(line.as_bytes());
    }
}

fn emit(core: &AppCore, v: Value) {
    core.emit("call-state", v);
}

fn cached_short_uid(core: &AppCore) -> Option<u32> {
    core.db
        .setting("short_uid")
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|&v| v > 0 && v <= u32::MAX as u64)
        .map(|v| v as u32)
}

fn save_short_uid(core: &AppCore, uid: u32) {
    if uid == 0 || cached_short_uid(core) == Some(uid) {
        return;
    }
    core.db.set_setting("short_uid", &uid.to_string());
}

/// Tìm UID ngắn (32-bit VoIP SSRC) theo danh sách key ưu tiên (chấp nhận cả số nguyên lẫn chuỗi,
/// quét cả ở tầng gốc lẫn bên trong chuỗi JSON `params`).
pub(crate) fn extract_short_uid_recursive(v: &Value, keys: &[&str]) -> u32 {
    fn parse_u32_val(x: &Value) -> Option<u32> {
        let n = x
            .as_u64()
            .or_else(|| x.as_str().and_then(|s| s.trim().parse::<u64>().ok()))?;
        if n > 0 && n <= u32::MAX as u64 {
            Some(n as u32)
        } else {
            None
        }
    }
    for k in keys {
        if let Some(id) = v.get(*k).and_then(parse_u32_val) {
            return id;
        }
    }
    if let Some(p) = v.get("params") {
        if p.is_object() {
            let id = extract_short_uid_recursive(p, keys);
            if id != 0 {
                return id;
            }
        } else if let Some(s) = p.as_str() {
            if let Ok(parsed) = serde_json::from_str::<Value>(s) {
                let id = extract_short_uid_recursive(&parsed, keys);
                if id != 0 {
                    return id;
                }
            }
        }
    }
    0
}

fn extract_str_field(v: &Value, keys: &[&str]) -> String {
    for k in keys {
        if let Some(s) = v.get(*k).and_then(Value::as_str) {
            let t = s.trim();
            if !t.is_empty() {
                return t.to_string();
            }
        }
    }
    if let Some(p) = v.get("params") {
        if p.is_object() {
            return extract_str_field(p, keys);
        } else if let Some(s) = p.as_str() {
            if let Ok(parsed) = serde_json::from_str::<Value>(s) {
                return extract_str_field(&parsed, keys);
            }
        }
    }
    String::new()
}

/// Lấy `short_uid` (32-bit VoIP SSRC của tài khoản hiện tại) từ DB cache hoặc gọi
/// `/api/social/profile/me-v2` nếu chưa có (tránh tuyệt đối `our_short == 0` gây lỗi `-106`).
pub async fn resolve_own_short_uid(core: &AppCore) -> u32 {
    if let Some(uid) = cached_short_uid(core) {
        return uid;
    }
    let Ok(parts) = core.session_parts() else {
        return 0;
    };
    let mut ctx = parts.ctx.clone();
    ctx.api_type = zalo_core::context::PC_API_TYPE;
    ctx.api_version = zalo_core::context::PC_API_VERSION;
    let host = api::resolve_host(&core.service_map_value(), &["profile"])
        .unwrap_or_else(|| "https://tt-profile-wpa.chat.zalo.me".to_string());
    let Ok(v) = api::pc_get_with_cookies(
        &ctx,
        &parts.secret,
        &host,
        "/api/social/profile/me-v2",
        &json!({ "avatar_size": 120, "imei": parts.imei }),
        Some(&parts.cookies),
    )
    .await
    else {
        return 0;
    };
    let uid = v
        .pointer("/data/profile/userId")
        .or_else(|| v.pointer("/profile/userId"))
        .and_then(|x| {
            x.as_u64()
                .or_else(|| x.as_str().and_then(|s| s.trim().parse::<u64>().ok()))
        })
        .filter(|&n| n > 0 && n <= u32::MAX as u64)
        .unwrap_or(0) as u32;
    if uid != 0 {
        save_short_uid(core, uid);
    }
    uid
}

/// Bóc `error_code` của response `answer` sau khi `pc_decode_envelope` đã xác thực lớp ngoài
/// (nếu `data` giải mã không lặp trường `error_code`, coi là `0` — thành công).
pub(crate) fn answer_response_error_code(resp: &Value) -> i64 {
    resp.get("error_code")
        .and_then(|v| v.as_i64())
        .unwrap_or(0)
}

/// Giải mã chuỗi JSON lồng (Zalo WS `voip` hay bọc `extraData` / `extendData` làm String).
fn embedded_json(s: &str) -> Option<Value> {
    let t = s.trim();
    if t.starts_with('{') || t.starts_with('[') {
        serde_json::from_str(t).ok()
    } else {
        None
    }
}

fn find_u64_rec(v: &Value, keys: &[&str]) -> Option<u64> {
    match v {
        Value::Object(map) => {
            for key in keys {
                if let Some(x) = map.get(*key) {
                    if let Some(n) = x.as_u64() {
                        return Some(n);
                    }
                    if let Some(n) = x.as_str().and_then(|s| s.trim().parse::<u64>().ok()) {
                        return Some(n);
                    }
                }
            }
            map.values().find_map(|x| find_u64_rec(x, keys))
        }
        Value::Array(arr) => arr.iter().find_map(|x| find_u64_rec(x, keys)),
        Value::String(s) => embedded_json(s).and_then(|v| find_u64_rec(&v, keys)),
        _ => None,
    }
}

fn find_bool_rec(v: &Value, keys: &[&str]) -> Option<bool> {
    match v {
        Value::Object(map) => {
            for key in keys {
                if let Some(b) = map.get(*key).and_then(Value::as_bool) {
                    return Some(b);
                }
            }
            map.values().find_map(|x| find_bool_rec(x, keys))
        }
        Value::Array(arr) => arr.iter().find_map(|x| find_bool_rec(x, keys)),
        Value::String(s) => embedded_json(s).and_then(|v| find_bool_rec(&v, keys)),
        _ => None,
    }
}

pub(crate) fn parse_relay_str(s: &str) -> Option<std::net::SocketAddr> {
    let s = s.trim();
    if let Ok(addr) = s.parse::<std::net::SocketAddr>() {
        return Some(addr);
    }
    if let Some((ip, port)) = s.split_once('|') {
        return format!("{}:{}", ip.trim(), port.trim()).parse().ok();
    }
    None
}

/// Thu thập danh sách địa chỉ máy chủ relay theo thứ tự ưu tiên:
/// `serverAddr` → `serverResult` → `rtpSerIp` → `rtpIP` → `rtpAddress` → `rtcpAddress` → `rtp` → `rtcp`,
/// tự động đệ quy gỡ bọc chuỗi JSON `extraData` / `extendData`.
pub(crate) fn collect_relays(v: &Value) -> Vec<std::net::SocketAddr> {
    const MAX_RELAY_CANDIDATES: usize = 16;
    const PRIORITY: [&str; 10] = [
        "serverAddr",
        "serverResult",
        "rtpaddr",
        "rtpSerIp",
        "rtpSerIP",
        "rtpIP",
        "rtpAddress",
        "rtcpAddress",
        "rtp",
        "rtcp",
    ];
    fn push(out: &mut Vec<std::net::SocketAddr>, s: &str) {
        if out.len() >= MAX_RELAY_CANDIDATES {
            return;
        }
        if let Some(addr) = parse_relay_str(s) {
            if !out.contains(&addr) {
                out.push(addr);
            }
        }
    }
    fn walk(v: &Value, out: &mut Vec<std::net::SocketAddr>) {
        if out.len() >= MAX_RELAY_CANDIDATES {
            return;
        }
        match v {
            Value::String(s) => {
                push(out, s);
                if let Some(parsed) = embedded_json(s) {
                    walk(&parsed, out);
                }
            }
            Value::Array(arr) => {
                for item in arr {
                    if out.len() >= MAX_RELAY_CANDIDATES {
                        break;
                    }
                    walk(item, out);
                }
            }
            Value::Object(map) => {
                for key in PRIORITY {
                    if let Some(found) = map.get(key) {
                        walk(found, out);
                    }
                }
                for (key, value) in map {
                    if !PRIORITY.contains(&key.as_str()) {
                        walk(value, out);
                    }
                }
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    walk(v, &mut out);
    out
}

pub(crate) fn collect_p2p_candidates(v: &Value) -> Vec<std::net::SocketAddr> {
    fn walk(v: &Value, out: &mut Vec<std::net::SocketAddr>) {
        match v {
            Value::Object(map) => {
                if let Some(Value::Array(arr)) = map.get("p2p") {
                    for item in arr {
                        let ip = item.get("ip").and_then(Value::as_str).unwrap_or("");
                        let port = item
                            .get("port")
                            .and_then(|x| x.as_u64().or_else(|| x.as_str()?.trim().parse().ok()))
                            .unwrap_or(0) as u16;
                        if port != 0 {
                            if let Ok(addr) = format!("{ip}:{port}").parse::<std::net::SocketAddr>() {
                                if !out.contains(&addr) {
                                    out.push(addr);
                                }
                            }
                        }
                    }
                }
                for child in map.values() {
                    walk(child, out);
                }
            }
            Value::Array(arr) => {
                for item in arr {
                    walk(item, out);
                }
            }
            Value::String(s) => {
                if let Some(parsed) = embedded_json(s) {
                    walk(&parsed, out);
                }
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    walk(v, &mut out);
    out
}

pub(crate) fn event_is_video(d: &Value) -> bool {
    if let Some(n) = find_u64_rec(d, &["callType", "videoCallType"]) {
        return n != 0;
    }
    find_bool_rec(d, &["video", "videoCall"]).unwrap_or(false)
}

/// Tìm chuỗi không rỗng theo tập khóa đệ quy qua cả object lồng và chuỗi JSON (`extendData`/`extraData`).
fn find_str_rec(root: &Value, keys: &[&str]) -> String {
    fn walk(v: &Value, keys: &[&str]) -> Option<String> {
        match v {
            Value::Object(m) => {
                for k in keys {
                    if let Some(s) = m
                        .get(*k)
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        return Some(s.to_string());
                    }
                }
                m.values().find_map(|c| walk(c, keys))
            }
            Value::Array(arr) => arr.iter().find_map(|c| walk(c, keys)),
            Value::String(s) => embedded_json(s).and_then(|p| walk(&p, keys)),
            _ => None,
        }
    }
    walk(root, keys).unwrap_or_default()
}

/// Phát lệnh `12006 /api/voicecall/conf` đồng bộ trạng thái bật/tắt micro và camera.
async fn send_call_conf(
    sig: &Signalling,
    ctx: &zalo_core::context::Context,
    snap: &SessionSnapshot,
    peer_long: &str,
    call_id: u64,
    muted: bool,
    cam_on: bool,
) {
    let payload = json!({
        "callId": call_id,
        "calleeId": peer_long,
        "isOnCam": if cam_on { 1 } else { 0 },
        "isOnMic": if muted { 1 } else { 0 },
        "data": "",
        "imei": snap.imei,
    });
    let _ = api::pc_get_with_cookies(
        ctx,
        &snap.secret_key,
        &sig.host,
        "/api/voicecall/conf",
        &payload,
        Some(&snap.cookies),
    )
    .await;
}

/// Phát `12056 /api/voicecall/requestaudio2video` để chuyển nhanh từ cuộc gọi thoại sang video giữa chừng.
async fn send_request_audio2video(
    core: &AppCore,
    sig: &Signalling,
    ctx: &zalo_core::context::Context,
    snap: &SessionSnapshot,
    peer_long: &str,
    call_id: u64,
    status: i32,
) {
    let payload = json!({
        "callId": call_id,
        "calleeId": peer_long,
        "toId": peer_long,
        "uidTo": peer_long,
        "status": status,
        "imei": snap.imei,
    });
    let res = api::pc_get_with_cookies(
        ctx,
        &snap.secret_key,
        &sig.host,
        "/api/voicecall/requestaudio2video",
        &payload,
        Some(&snap.cookies),
    )
    .await;
    log(
        core,
        format!(
            "requestaudio2video cid={call_id} status={status} -> {:?}",
            res.as_ref().map(|v| v.get("error_code"))
        ),
    );
}

/// Thông báo bật/tắt chia sẻ màn hình 1:1 (`/api/voicecall/sharescreen`) cho Zalo đối phương.
async fn send_share_screen(
    core: &AppCore,
    sig: &Signalling,
    ctx: &zalo_core::context::Context,
    snap: &SessionSnapshot,
    peer_long: &str,
    call_id: u64,
    sharing: bool,
) {
    let status = if sharing { 1 } else { 0 };
    let payload = json!({
        "callId": call_id,
        "calleeId": peer_long,
        "toId": peer_long,
        "uidTo": peer_long,
        "status": status,
        "imei": snap.imei,
    });
    let res = api::pc_get_with_cookies(
        ctx,
        &snap.secret_key,
        &sig.host,
        "/api/voicecall/sharescreen",
        &payload,
        Some(&snap.cookies),
    )
    .await;
    log(
        core,
        format!(
            "sharescreen cid={call_id} status={status} -> {:?}",
            res.as_ref().map(|v| v.get("error_code"))
        ),
    );
}

// ---------------------------------------------------------------------------
// Sự kiện WS
// ---------------------------------------------------------------------------

/// Gọi từ listener realtime cho mỗi event: chuyển tiếp cho cuộc đang chạy,
/// và dựng `IncomingCall` khi có `request`/`ring_ring`.
pub fn handle_ws_event(core: &AppCore, v: &Value) {
    let mgr = core.call.clone();
    if let Some(tx) = mgr.event_tx.lock().ok().and_then(|g| g.clone()) {
        let _ = tx.send(v.clone());
    }
    let Some(snap) = snapshot(core).ok() else {
        return;
    };
    for ev in parse_voip_events(v) {
        log(
            core,
            format!(
                "ws voip act={} call={:?} from={} n={}",
                ev.act, ev.call_id, ev.uid_from, ev.uid_n
            ),
        );
        let recv_id = extract_short_uid_recursive(
            &ev.data,
            &["uidTo", "receiverId", "calleeId", "toId"],
        );
        if recv_id != 0 {
            save_short_uid(core, recv_id);
        }
        let Some(cid) = ev.call_id.as_deref().and_then(|s| s.parse::<u64>().ok()) else {
            continue;
        };
        if mgr.call_id() == Some(cid) {
            continue;
        }
        match ev.act.as_str() {
            "end_call" | "cancel" => {
                if mgr.incoming().map(|i| i.call_id) == Some(cid) {
                    mgr.clear_incoming(cid);
                    emit(core, json!({"state": "incoming-ended", "call_id": cid}));
                }
            }
            "answer" => {
                if mgr.incoming().map(|i| i.call_id) == Some(cid) && mgr.call_id() != Some(cid) {
                    mgr.clear_incoming(cid);
                    emit(
                        core,
                        json!({"state": "incoming-ended", "call_id": cid, "reason": "answered_elsewhere"}),
                    );
                }
            }
            "request" | "ring_ring" => {
                let already = mgr.incoming().filter(|i| i.call_id == cid);
                let was_ringing = already.is_some();
                let video = event_is_video(&ev.params) || event_is_video(&ev.data)
                    || already.as_ref().map(|i| i.video).unwrap_or(false);
                let mut servers: Vec<String> = Vec::new();
                let mut add = |ip: &str| {
                    if !ip.is_empty() && !servers.iter().any(|s| s == ip) {
                        servers.push(ip.to_string());
                    }
                };
                // Ưu tiên relay trong `extendData.serverAddr` / `serverResult` (giải đệ quy chuỗi JSON).
                for a in collect_relays(&ev.params)
                    .into_iter()
                    .chain(collect_relays(&ev.data))
                {
                    add(&a.to_string());
                }
                if let Some(prev) = &already {
                    for s in &prev.servers {
                        add(s);
                    }
                }
                if let Ok(extra) = std::env::var("ZALUX_FALLBACK_RELAYS") {
                    for ip in extra.split(',').map(str::trim) {
                        add(ip);
                    }
                }
                let mut p2p: Vec<std::net::SocketAddr> = already
                    .as_ref()
                    .map(|i| i.p2p.clone())
                    .unwrap_or_default();
                for a in collect_p2p_candidates(&ev.params)
                    .into_iter()
                    .chain(collect_p2p_candidates(&ev.data))
                {
                    if !p2p.contains(&a) {
                        p2p.push(a);
                    }
                }
                let peer_short = ev.uid_from.parse::<u32>().unwrap_or_else(|_| {
                    extract_short_uid_recursive(&ev.data, &["uidFrom", "callerId", "fromId"])
                });
                let peer_short = if peer_short != 0 {
                    peer_short
                } else {
                    already.as_ref().map(|i| i.peer_short).unwrap_or(0)
                };
                let mut our_short = extract_short_uid_recursive(
                    &ev.data,
                    &["uidTo", "receiverId", "calleeId", "toId"],
                );
                if our_short == 0 {
                    our_short = already
                        .as_ref()
                        .map(|i| i.our_short)
                        .filter(|&v| v != 0)
                        .or_else(|| cached_short_uid(core))
                        .unwrap_or(0);
                }
                let caller_name = extract_str_field(&ev.data, &["Dname", "dName", "callerName", "displayName"]);
                let caller_avatar = extract_str_field(&ev.data, &["avatar", "callerAvatar", "avt"]);
                let new_session = ev
                    .data
                    .get("session")
                    .and_then(|v| v.as_str())
                    .or_else(|| ev.str_param("session"))
                    .or_else(|| ev.str_param("sessId"))
                    .unwrap_or_default()
                    .to_string();
                let session = match already.as_ref() {
                    Some(prev) if prev.session.len() > new_session.len() => prev.session.clone(),
                    _ => new_session,
                };
                let find_str_deep = |root: &Value, keys: &[&str]| -> String {
                    fn walk(v: &Value, keys: &[&str]) -> Option<String> {
                        match v {
                            Value::Object(m) => {
                                for k in keys {
                                    if let Some(s) = m.get(*k).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
                                        return Some(s.to_string());
                                    }
                                }
                                m.values().find_map(|c| walk(c, keys))
                            }
                            Value::Array(arr) => arr.iter().find_map(|c| walk(c, keys)),
                            Value::String(s) => embedded_json(s).and_then(|p| walk(&p, keys)),
                            _ => None,
                        }
                    }
                    walk(root, keys).unwrap_or_default()
                };
                let new_srtp_key = {
                    let k1 = find_str_deep(&ev.params, &["srtpKey", "srtp_key", "mediaKey"]);
                    if !k1.is_empty() {
                        k1
                    } else {
                        find_str_deep(&ev.data, &["srtpKey", "srtp_key", "mediaKey"])
                    }
                };
                let srtp_key = if !new_srtp_key.is_empty() {
                    new_srtp_key
                } else {
                    already.as_ref().map(|i| i.srtp_key.clone()).unwrap_or_default()
                };
                let peer_srtp_mode = find_u64_rec(&ev.params, &["srtpMode"])
                    .or_else(|| find_u64_rec(&ev.data, &["srtpMode"]))
                    .map(|n| n as i64)
                    .unwrap_or_else(|| already.as_ref().map(|i| i.peer_srtp_mode).unwrap_or(-1));
                let peer_srtcp = find_u64_rec(&ev.params, &["srtcp"])
                    .or_else(|| find_u64_rec(&ev.data, &["srtcp"]))
                    .map(|n| n as i64)
                    .unwrap_or(-1);
                let peer_pkt_mode = find_u64_rec(&ev.params, &["packetMode"])
                    .or_else(|| find_u64_rec(&ev.data, &["packetMode"]))
                    .map(|n| n as i64)
                    .unwrap_or(-1);
                let sess_param_len = ev
                    .str_param("sessId")
                    .or_else(|| ev.str_param("session"))
                    .map(|s| s.len())
                    .unwrap_or(0);
                let sess_param_diff = ev
                    .str_param("sessId")
                    .or_else(|| ev.str_param("session"))
                    .is_some_and(|s| !s.is_empty() && s != session);
                let preview_relays: Vec<&str> = servers.iter().take(3).map(String::as_str).collect();
                log(
                    core,
                    format!(
                        "callee incoming cid={cid} our_short={our_short} peer_short={peer_short} video={video} session={} srtp={} {} sess_param_len={} sess_diff={} srtp_mode={peer_srtp_mode} srtcp={peer_srtcp} pkt_mode={peer_pkt_mode} relays={preview_relays:?} p2p={}",
                        short_key(&session),
                        short_key(&srtp_key),
                        shape_of(&session),
                        sess_param_len,
                        sess_param_diff,
                        p2p.len()
                    ),
                );
                let peer_uid = if !ev.uid_n.is_empty() {
                    ev.uid_n.clone()
                } else if let Some(prev) = already.as_ref().filter(|p| !p.peer_uid.is_empty()) {
                    prev.peer_uid.clone()
                } else {
                    ev.uid_from.clone()
                };
                let inc = IncomingCall {
                    call_id: cid,
                    peer_uid,
                    peer_short,
                    our_short,
                    video,
                    servers,
                    p2p,
                    session,
                    srtp_key,
                    peer_srtp_mode,
                };
                if let Ok(mut slot) = mgr.incoming.lock() {
                    *slot = Some(inc.clone());
                }
                if !was_ringing {
                    let snap = snap.clone();
                    let caller_long = inc.peer_uid.clone();
                    let core2 = core.clone();
                    tokio::spawn(async move {
                        // Làm ấm `short_uid` ngay trong lúc đổ chuông để khi bấm Nghe máy không bị `our_short == 0`.
                        let resolved = resolve_own_short_uid(&core2).await;
                        if resolved != 0 {
                            if let Ok(mut slot) = core2.call.incoming.lock() {
                                if let Some(ref mut cur) = *slot {
                                    if cur.call_id == cid && cur.our_short == 0 {
                                        cur.our_short = resolved;
                                    }
                                }
                            }
                        }
                        let mut ctx = create_pc_context(None);
                        ctx.uid = Some(snap.uid.clone());
                        ctx.secret_key = Some(snap.secret_key.clone());
                        ctx.imei = Some(snap.imei.clone());
                        ctx.user_agent = Some(PC_USER_AGENT.into());
                        match Signalling::new(&snap.service_map) {
                            Ok(sig) => {
                                let r = sig
                                    .ring_ring(
                                        &ctx,
                                        &snap.secret_key,
                                        &snap.cookies,
                                        &caller_long,
                                        cid,
                                    )
                                    .await;
                                log(
                                    &core2,
                                    format!(
                                        "callee ringring {cid} -> {:?}",
                                        r.map(|v| v
                                            .get("error_code")
                                            .cloned()
                                            .unwrap_or(Value::Null))
                                    ),
                                );
                            }
                            Err(e) => log(&core2, format!("callee ringring lỗi: {e}")),
                        }
                    });
                }
                if !was_ringing {
                    emit(
                        core,
                        json!({
                            "state": "incoming",
                            "call_id": cid,
                            "peer_uid": inc.peer_uid,
                            "video": inc.video,
                            "name": caller_name,
                            "avatar": caller_avatar,
                        }),
                    );
                } else {
                    log(
                        core,
                        format!("callee cập nhật session cho cuộc {cid} (ring_ring → request)"),
                    );
                }
            }
            _ => {}
        }
    }
}

// ---------------------------------------------------------------------------
// Bắt đầu / nghe / từ chối / cúp
// ---------------------------------------------------------------------------

/// Bắt đầu cuộc gọi đi. Trả `call_id`; phần còn lại chạy nền và báo qua event.
pub fn invite(core: &Arc<AppCore>, peer_uid: &str, video: bool) -> Result<u64, String> {
    zalo_core::proxy::check_calls_allowed()?;
    let mgr = core.call.clone();
    if core.group.active() {
        return Err("đang có cuộc gọi khác".into());
    }
    let call_id = 1_000_000_000 + (now_ms() % 1_000_000_000);
    let (tx, rx) = mpsc::unbounded_channel::<Cmd>();
    let muted = Arc::new(AtomicBool::new(false));
    {
        let mut cur = mgr.current.lock().map_err(|e| e.to_string())?;
        if cur.is_some() {
            return Err("đang có cuộc gọi khác".into());
        }
        *cur = Some(ActiveCall {
            call_id,
            peer_uid: peer_uid.to_string(),
            cmd: tx,
            muted: muted.clone(),
        });
    }
    let snap = match snapshot(core) {
        Ok(s) => s,
        Err(e) => {
            if let Ok(mut cur) = mgr.current.lock() {
                *cur = None;
            }
            return Err(e);
        }
    };
    let (wtx, wrx) = mpsc::unbounded_channel::<Value>();
    if let Ok(mut slot) = mgr.event_tx.lock() {
        *slot = Some(wtx);
    }
    let core2 = core.clone();
    let peer = peer_uid.to_string();
    let mgr2 = mgr.clone();
    tokio::spawn(async move {
        let res = run(
            core2.clone(),
            snap,
            peer.clone(),
            call_id,
            video,
            rx,
            muted,
            wrx,
        )
        .await;
        let mut ours = false;
        if let Ok(mut cur) = mgr2.current.lock() {
            if cur.as_ref().map(|c| c.call_id) == Some(call_id) {
                *cur = None;
                ours = true;
            }
        }
        if ours {
            if let Ok(mut slot) = mgr2.event_tx.lock() {
                *slot = None;
            }
        }
        emit(
            &core2,
            json!({
                "state": "ended",
                "call_id": call_id,
                "peer_uid": peer,
                "error": res.err().map(|e| e.to_string()),
            }),
        );
    });
    Ok(call_id)
}

/// Nghe máy cuộc gọi đến (mặc định bật camera nếu là gọi video).
pub fn accept(core: &Arc<AppCore>, call_id: u64) -> Result<(), String> {
    zalo_core::proxy::check_calls_allowed()?;
    accept_with_options(core, call_id, false)
}

/// Nghe máy cuộc gọi đến, tuỳ chọn tắt sẵn camera (`cam_start_off = true`).
pub fn accept_with_options(
    core: &Arc<AppCore>,
    call_id: u64,
    cam_start_off: bool,
) -> Result<(), String> {
    zalo_core::proxy::check_calls_allowed()?;
    let mgr = core.call.clone();
    if core.group.active() {
        return Err("đang có cuộc gọi khác".into());
    }
    let inc = mgr
        .take_incoming(call_id)
        .ok_or("cuộc gọi không còn đổ chuông")?;
    let snap = match snapshot(core) {
        Ok(s) => s,
        Err(e) => {
            if let Ok(mut slot) = mgr.incoming.lock() {
                *slot = Some(inc);
            }
            return Err(e);
        }
    };
    let (tx, rx) = mpsc::unbounded_channel::<Cmd>();
    let muted = Arc::new(AtomicBool::new(false));
    {
        let mut cur = mgr.current.lock().map_err(|e| e.to_string())?;
        if cur.is_some() {
            if let Ok(mut slot) = mgr.incoming.lock() {
                *slot = Some(inc);
            }
            return Err("đang có cuộc gọi khác".into());
        }
        *cur = Some(ActiveCall {
            call_id,
            peer_uid: inc.peer_uid.clone(),
            cmd: tx,
            muted: muted.clone(),
        });
    }
    let (wtx, wrx) = mpsc::unbounded_channel::<Value>();
    if let Ok(mut slot) = mgr.event_tx.lock() {
        *slot = Some(wtx);
    }
    let core2 = core.clone();
    let mgr2 = mgr.clone();
    tokio::spawn(async move {
        let peer = inc.peer_uid.clone();
        let res = run_callee(core2.clone(), snap, inc, rx, muted, wrx, cam_start_off).await;
        let mut ours = false;
        if let Ok(mut cur) = mgr2.current.lock() {
            if cur.as_ref().map(|c| c.call_id) == Some(call_id) {
                *cur = None;
                ours = true;
            }
        }
        if ours {
            if let Ok(mut slot) = mgr2.event_tx.lock() {
                *slot = None;
            }
        }
        emit(
            &core2,
            json!({
                "state": "ended",
                "call_id": call_id,
                "peer_uid": peer,
                "error": res.err().map(|e| e.to_string()),
            }),
        );
    });
    Ok(())
}

/// Từ chối cuộc gọi đến (`402 answer` với `status = 3` kèm `logendcall` `status = 160`).
pub fn decline(core: &Arc<AppCore>, call_id: u64) {
    let mgr = core.call.clone();
    let inc = mgr.incoming();
    mgr.clear_incoming(call_id);
    let Ok(snap) = snapshot(core) else {
        return;
    };
    let sig = match Signalling::new(&snap.service_map) {
        Ok(s) => s,
        Err(_) => return,
    };
    let mut ctx = create_pc_context(None);
    ctx.uid = Some(snap.uid.clone());
    ctx.secret_key = Some(snap.secret_key.clone());
    ctx.imei = Some(snap.imei.clone());
    ctx.user_agent = Some(PC_USER_AGENT.into());
    let snap2 = snap.clone();
    let core2 = core.clone();
    tokio::spawn(async move {
        let peer_long = inc.as_ref().map(|i| i.peer_uid.clone()).unwrap_or_default();
        let peer_short = inc.as_ref().map(|i| i.peer_short).unwrap_or(0);
        let session = inc.as_ref().map(|i| i.session.clone()).unwrap_or_default();
        if !peer_long.is_empty() {
            let r_ans = sig
                .answer(
                    &ctx,
                    &snap2.secret_key,
                    &snap2.cookies,
                    &peer_long,
                    peer_short,
                    call_id,
                    3,
                    CODEC_OPUS,
                    "",
                    "",
                    &session,
                    None,
                )
                .await;
            log(&core2, format!("callee decline 402(status=3) -> {:?}", r_ans.is_ok()));
            let _ = sig
                .log_end_call(
                    &ctx,
                    &snap2.secret_key,
                    &snap2.cookies,
                    call_id,
                    &peer_long,
                    160,
                    "{}",
                    0,
                    0,
                )
                .await;
        }
        emit(
            &core2,
            json!({"state": "incoming-ended", "call_id": call_id}),
        );
    });
}

/// Cúp máy cuộc đang chạy.
pub fn hangup(core: &AppCore) -> bool {
    core.call.hangup()
}

/// Bật/tắt micro.
pub fn mute(core: &AppCore, _call_id: u64, muted: bool) -> bool {
    core.call.set_mute(muted)
}

pub fn set_speaker_off(core: &AppCore, off: bool) -> bool {
    core.call.set_speaker_off(off)
}

pub fn set_camera(core: &AppCore, on: bool) -> bool {
    core.call.set_camera(on)
}

/// Bật/tắt chia sẻ màn hình trong cuộc gọi 1:1:
/// - Bật: mở hộp chọn màn hình/cửa sổ qua xdg-desktop-portal ScreenCast (`zbus` + PipeWire/GStreamer,
///   fallback `ffmpeg x11grab` trên X11), tạm dừng webcam (nhớ trạng thái cũ), tự nâng cấp cuộc gọi
///   thoại lên video nếu cần và đẩy H.264 màn hình 1280px @15fps qua cùng kênh SRTP + preview `1v1-local`.
/// - Tắt: dừng chia sẻ màn hình, đóng phiên portal và khôi phục webcam nếu trước đó đang bật.
pub async fn set_screen_share(core: &Arc<AppCore>, on: bool) -> Result<Value, String> {
    struct PendingGuard {
        core: Arc<AppCore>,
        armed: bool,
    }
    impl Drop for PendingGuard {
        fn drop(&mut self) {
            if self.armed {
                self.core
                    .call
                    .screen_share_pending
                    .store(false, Ordering::SeqCst);
            }
        }
    }

    if !on {
        if core.call.stop_screen_share() {
            return Ok(json!({"ok": true, "sharing_screen": false}));
        }
        return Err("Không có cuộc gọi 1:1 nào đang hoạt động".into());
    }

    let Some(call_id) = core.call.call_id() else {
        return Err("Không có cuộc gọi 1:1 nào đang hoạt động".into());
    };
    if core
        .call
        .screen_share_pending
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return Err("Đang mở hộp chọn chia sẻ màn hình".into());
    }
    let mut guard = PendingGuard {
        core: core.clone(),
        armed: true,
    };

    #[cfg(target_os = "linux")]
    let open_result: Result<
        (
            zalo_media::video::VideoCapture,
            Option<crate::screen_portal::PortalCastSession>,
        ),
        String,
    > = match crate::screen_portal::open_portal_stream().await {
        Ok(mut sess) => match sess.take_fd() {
            Some(fd) => {
                let node_id = sess.node_id;
                match zalo_media::video::VideoCapture::start_screen_pipewire(
                    fd, node_id, 1280, 15,
                ) {
                    Ok(cap) => Ok((cap, Some(sess))),
                    Err(e) => {
                        sess.close().await;
                        Err(format!("Không khởi chạy được luồng chia sẻ màn hình: {e}"))
                    }
                }
            }
            None => {
                sess.close().await;
                Err("portal không cấp PipeWire fd".to_string())
            }
        },
        Err(portal_err) => {
            if portal_err.contains("huỷ") || portal_err.contains("Huỷ") {
                Err(portal_err)
            } else if std::env::var_os("WAYLAND_DISPLAY").is_none()
                && std::env::var_os("DISPLAY").is_some()
            {
                zalo_media::video::VideoCapture::start_screen_x11(1280, 15)
                    .map(|cap| (cap, None))
                    .map_err(|e| format!("Portal lỗi ({portal_err}); X11 lỗi: {e}"))
            } else {
                Err(portal_err)
            }
        }
    };

    #[cfg(target_os = "windows")]
    let open_result: Result<
        (
            zalo_media::video::VideoCapture,
            Option<crate::screen_portal::PortalCastSession>,
        ),
        String,
    > = zalo_media::video::VideoCapture::start_screen_windows(1280, 15)
        .map(|cap| (cap, None))
        .map_err(|e| format!("Không khởi chạy được chia sẻ màn hình Windows: {e}"));

    #[cfg(target_os = "macos")]
    let open_result: Result<
        (
            zalo_media::video::VideoCapture,
            Option<crate::screen_portal::PortalCastSession>,
        ),
        String,
    > = zalo_media::video::VideoCapture::start_screen_macos(1280, 15)
        .map(|cap| (cap, None))
        .map_err(|e| format!("Không khởi chạy được chia sẻ màn hình macOS: {e}"));

    #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
    let open_result: Result<
        (
            zalo_media::video::VideoCapture,
            Option<crate::screen_portal::PortalCastSession>,
        ),
        String,
    > = Err("Hệ điều hành này chưa hỗ trợ chia sẻ màn hình".into());

    let (capture, portal_opt) = open_result?;
    guard.armed = false;
    core.call
        .screen_share_pending
        .store(false, Ordering::SeqCst);

    match core
        .call
        .start_screen_share_cmd(call_id, capture, portal_opt)
    {
        Ok(()) => Ok(json!({"ok": true, "sharing_screen": true})),
        Err((cap, portal)) => {
            cap.stop();
            if let Some(p) = portal {
                p.close().await;
            }
            Err("Cuộc gọi 1:1 đã kết thúc".into())
        }
    }
}

pub fn set_audio_device(
    core: &AppCore,
    input: Option<String>,
    output: Option<String>,
) -> bool {
    save_audio_device_pref(&core.data_dir, input.as_deref(), output.as_deref());
    core.call.set_audio_device(input, output)
}

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
struct DevicePrefs {
    #[serde(default)]
    mic: String,
    #[serde(default)]
    speaker: String,
    #[serde(default)]
    camera: String,
}

fn device_prefs_path(data_dir: &std::path::Path) -> std::path::PathBuf {
    data_dir.join("zcall-devices.json")
}

fn load_device_prefs(data_dir: &std::path::Path) -> DevicePrefs {
    let Ok(raw) = std::fs::read_to_string(device_prefs_path(data_dir)) else {
        return DevicePrefs::default();
    };
    serde_json::from_str::<DevicePrefs>(&raw).unwrap_or_default()
}

pub fn save_camera_device_pref(data_dir: &std::path::Path, camera: &str) {
    let mut prefs = load_device_prefs(data_dir);
    prefs.camera = camera.trim().to_string();
    let path = device_prefs_path(data_dir);
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(s) = serde_json::to_string_pretty(&prefs) {
        let _ = std::fs::write(path, s);
    }
}

pub fn saved_audio_device_prefs(data_dir: &std::path::Path) -> (String, String) {
    let prefs = load_device_prefs(data_dir);
    (prefs.mic, prefs.speaker)
}

pub fn saved_camera_device_pref(data_dir: &std::path::Path) -> String {
    load_device_prefs(data_dir).camera
}

pub fn preferred_camera_device(data_dir: &std::path::Path) -> String {
    if let Ok(env_cam) = std::env::var("ZALUX_CAMERA") {
        if !env_cam.trim().is_empty() {
            return env_cam;
        }
    }
    let prefs = load_device_prefs(data_dir);
    if !prefs.camera.trim().is_empty() && std::path::Path::new(prefs.camera.trim()).exists() {
        return prefs.camera.trim().to_string();
    }
    crate::call_video::camera_device()
}

pub fn save_audio_device_pref(
    data_dir: &std::path::Path,
    input: Option<&str>,
    output: Option<&str>,
) {
    let mut prefs = load_device_prefs(data_dir);
    if let Some(i) = input {
        prefs.mic = i.trim().to_string();
    }
    if let Some(o) = output {
        prefs.speaker = o.trim().to_string();
    }
    let path = device_prefs_path(data_dir);
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(s) = serde_json::to_string_pretty(&prefs) {
        let _ = std::fs::write(path, s);
    }
}

#[cfg(target_os = "linux")]
fn pactl_default_device(arg: &str) -> Option<String> {
    let out = std::process::Command::new("pactl").arg(arg).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let name = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let low = name.to_ascii_lowercase();
    if name.is_empty()
        || low.contains(".monitor")
        || low.contains("echo-cancel")
        || low.contains("null")
        || low.contains("dummy")
    {
        None
    } else {
        Some(name)
    }
}

#[cfg(not(target_os = "linux"))]
fn pactl_default_device(_arg: &str) -> Option<String> {
    None
}

/// Lấy cặp `(mic, speaker)` mặc định hệ thống (ưu tiên `pactl get-default-source/sink`, fallback `"default"`).
pub fn system_default_audio_devices() -> (String, String) {
    let mic = pactl_default_device("get-default-source").unwrap_or_else(|| "default".to_string());
    let spk = pactl_default_device("get-default-sink").unwrap_or_else(|| "default".to_string());
    (mic, spk)
}

/// Lấy cặp `(mic, speaker)` ưu tiên: cấu hình người dùng đã chọn trong `zcall-devices.json`,
/// nếu chưa đặt (hoặc `"default"`) thì tự nhận thiết bị mặc định hệ thống qua PipeWire/PulseAudio.
pub fn preferred_audio_devices(data_dir: &std::path::Path) -> (String, String) {
    let prefs = load_device_prefs(data_dir);
    let (sys_mic, sys_spk) = system_default_audio_devices();
    let mic = if !prefs.mic.trim().is_empty() && prefs.mic.trim() != "default" {
        prefs.mic.trim().to_string()
    } else {
        sys_mic
    };
    let spk = if !prefs.speaker.trim().is_empty() && prefs.speaker.trim() != "default" {
        prefs.speaker.trim().to_string()
    } else {
        sys_spk
    };
    (mic, spk)
}

/// Liệt kê micro & loa thật (lọc thiết bị ảo `.monitor` / `echo-cancel` qua `pactl`,
/// fallback `zalo_media::audio::list_devices()`). Trả `(inputs, outputs)` dạng `(id, label)`.
pub fn list_audio_devices() -> (Vec<(String, String)>, Vec<(String, String)>) {
    #[cfg(target_os = "linux")]
    fn parse_pactl(kind: &str) -> Vec<(String, String)> {
        let Ok(out) = std::process::Command::new("pactl")
            .args(["list", kind])
            .output()
        else {
            return Vec::new();
        };
        if !out.status.success() {
            return Vec::new();
        }
        let text = String::from_utf8_lossy(&out.stdout);
        let mut res = Vec::new();
        let mut cur_name = String::new();
        let mut cur_desc = String::new();
        let flush = |name: &mut String, desc: &mut String, out: &mut Vec<(String, String)>| {
            if !name.is_empty() {
                let low = name.to_ascii_lowercase();
                let is_virtual = low.contains(".monitor")
                    || low.contains("echo-cancel")
                    || low.contains("null")
                    || low.contains("dummy");
                if !is_virtual {
                    let label = if desc.is_empty() {
                        name.clone()
                    } else {
                        desc.clone()
                    };
                    out.push((name.clone(), label));
                }
            }
            name.clear();
            desc.clear();
        };
        for line in text.lines() {
            let trimmed = line.trim();
            if trimmed.starts_with("Source #") || trimmed.starts_with("Sink #") {
                flush(&mut cur_name, &mut cur_desc, &mut res);
            } else if let Some(v) = trimmed.strip_prefix("Name:") {
                cur_name = v.trim().to_string();
            } else if let Some(v) = trimmed.strip_prefix("Description:") {
                cur_desc = v.trim().to_string();
            }
        }
        flush(&mut cur_name, &mut cur_desc, &mut res);
        res
    }

    #[cfg(not(target_os = "linux"))]
    fn parse_pactl(_kind: &str) -> Vec<(String, String)> {
        Vec::new()
    }

    let mut inputs = parse_pactl("sources");
    let mut outputs = parse_pactl("sinks");
    if inputs.is_empty() && outputs.is_empty() {
        if let Ok(devs) = zalo_media::audio::list_devices() {
            for d in devs {
                if d.is_input {
                    inputs.push((d.name.clone(), d.name));
                } else {
                    outputs.push((d.name.clone(), d.name));
                }
            }
        }
    }
    (inputs, outputs)
}

/// Cuộc gọi đến đang đổ chuông (nếu có) dưới dạng JSON cho UI.
pub fn incoming(core: &AppCore) -> Option<Value> {
    core.call.incoming_json()
}

// ---------------------------------------------------------------------------
// Kết thúc cuộc gọi
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
async fn end_call_dur(
    sig: &Signalling,
    ctx: &zalo_core::context::Context,
    snap: &SessionSnapshot,
    call_id: u64,
    peer_long: &str,
    peer_short: &str,
    duration: i64,
    role: i32,
) {
    let target_end = if !peer_long.is_empty() {
        peer_long
    } else {
        peer_short
    };
    let r1 = sig
        .end_call(ctx, &snap.secret_key, &snap.cookies, target_end, call_id)
        .await;
    eprintln!(
        "[call] endcall -> {:?}",
        r1.map(|v| v.get("error_code").cloned().unwrap_or(Value::Null))
    );
    if duration == 0 && role == 1 {
        let r2 = sig
            .cancel(ctx, &snap.secret_key, &snap.cookies, peer_long, call_id, 1)
            .await;
        eprintln!(
            "[call] cancel -> {:?}",
            r2.map(|v| v.get("error_code").cloned().unwrap_or(Value::Null))
        );
    }
    let r3 = sig
        .log_end_call(
            ctx,
            &snap.secret_key,
            &snap.cookies,
            call_id,
            peer_long,
            50,
            "{}",
            duration,
            role,
        )
        .await;
    eprintln!(
        "[call] logendcall -> {:?}",
        r3.map(|v| v.get("error_code").cloned().unwrap_or(Value::Null))
    );
}

fn extend_data(
    servers: &[Value],
    local_ip: &str,
    local_port: u16,
    public: Option<std::net::SocketAddr>,
    video: bool,
) -> String {
    let server_addr: Vec<Value> = servers
        .iter()
        .map(|s| {
            let get = |k: &str| s.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string();
            json!({
                "bonus": 0.0,
                "rtp": get("rtpaddr"),
                "rtcp": get("rtcpaddr"),
                "rtpIPv6": get("rtpIPv6"),
                "rtcpIPv6": get("rtcpIPv6"),
                "tpType": 0
            })
        })
        .collect();
    let server_result: Vec<Value> = servers
        .iter()
        .map(|s| {
            let get = |k: &str| s.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string();
            json!({
                "bonus": 0.0, "recv": 14, "rtt": 50,
                "rtp": get("rtpaddr"), "rtcp": get("rtcpaddr"),
                "rtpIPv6": get("rtpIPv6"), "rtcpIPv6": get("rtcpIPv6"),
                "spTcp": 1, "tpType": 0
            })
        })
        .collect();
    let mut p2p = vec![json!({"ip": local_ip, "port": local_port, "type": 0})];
    if let Some(p) = public {
        p2p.push(json!({"ip": p.ip().to_string(), "port": p.port(), "type": 1}));
    }
    json!({
        "callType": if video { 1 } else { 0 },
        "fecTP": 0,
        "gccAudio": 1,
        "gccEarlyCall": 0,
        "gccMode": 1,
        "gccSVLR": 1,
        "maxFT": 60,
        "newZrtc": 1,
        "numServers": 0,
        "packetMode": 2,
        "platform": 2,
        "p2p": p2p,
        "sP2P": 1,
        "select2side": 1,
        "spTcp": 1,
        "srtcp": 0,
        "srtpMode": 1,
        "supportCallBusy": 0,
        "supportHevcDecode": 0,
        "negoVidQual": 1,
        "tpType": 0,
        "serverAddr": server_addr,
        "serverResult": server_result,
        "video": {"codec": [{"name": "h264", "payload": 97}]}
    })
    .to_string()
}

fn local_ip_for(addr: std::net::SocketAddr) -> String {
    std::net::UdpSocket::bind("0.0.0.0:0")
        .and_then(|s| {
            s.connect(addr)?;
            s.local_addr()
        })
        .map(|a| a.ip().to_string())
        .unwrap_or_else(|_| "0.0.0.0".into())
}

/// Sinh `srtpKey` 30 byte ASCII in được (16 master key + 14 salt theo wire
/// giao thức SRTP) — giữ lại làm hàm tiện ích tham khảo: bản tin `requestcall`
/// hiện nhận khoá phiên trực tiếp từ trường `session` do máy chủ cấp.
#[allow(dead_code)]
fn random_srtp_key() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let mut seed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0x9e37_79b9_7f4a_7c15);
    let mut next = move || {
        // xorshift64*
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed.wrapping_mul(0x2545_f491_4f6c_dd1d)
    };
    let mut out = String::with_capacity(30);
    while out.len() < 30 {
        // 0x21..=0x7e: byte in được, tránh quote/backslash để payload JSON sạch.
        let b = (next() % 94) + 33;
        if b == 34 || b == 92 {
            continue;
        }
        out.push(b as u8 as char);
    }
    out
}

/// Tìm chuỗi lồng sâu, tự unwrap JSON-string nhiều lớp (event WS relay về
/// dạng params chuỗi escape). Hỗ trợ cả tên khoá `mediaKey` của mobile.
fn find_str_deep_val(root: &Value, keys: &[&str]) -> String {
    fn walk(v: &Value, keys: &[&str]) -> Option<String> {
        match v {
            Value::Object(m) => {
                for k in keys {
                    if let Some(Value::String(s)) = m.get(*k) {
                        if !s.is_empty() {
                            return Some(s.clone());
                        }
                    }
                }
                m.values().find_map(|c| walk(c, keys))
            }
            Value::Array(a) => a.iter().find_map(|c| walk(c, keys)),
            Value::String(s) => embedded_json(s).and_then(|p| walk(&p, keys)),
            _ => None,
        }
    }
    walk(root, keys).unwrap_or_default()
}

// ---------------------------------------------------------------------------
// Luồng gọi đi
// ---------------------------------------------------------------------------

async fn run(
    core: Arc<AppCore>,
    snap: SessionSnapshot,
    peer: String,
    call_id: u64,
    video: bool,
    mut rx: mpsc::UnboundedReceiver<Cmd>,
    muted: Arc<AtomicBool>,
    mut ws_rx: mpsc::UnboundedReceiver<Value>,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut ctx = create_pc_context(None);
    ctx.uid = Some(snap.uid.clone());
    ctx.secret_key = Some(snap.secret_key.clone());
    ctx.imei = Some(snap.imei.clone());
    ctx.user_agent = Some(PC_USER_AGENT.into());

    call_video::clear_live_frames_prefix("1v1-");
    emit(
        &core,
        json!({"state": "calling", "call_id": call_id, "peer_uid": peer, "video": video}),
    );

    let sig = Signalling::new(&snap.service_map)?;
    // Bản tin `requestcall` không tự đính kèm khoá — khoá media của bên gọi
    // chính là `session` server cấp trong response (dùng cho cả TX/RX).
    let resp = sig
        .request_call(
            &ctx,
            &snap.secret_key,
            &snap.cookies,
            &peer,
            call_id,
            "[]",
            if video { 3 } else { 1 },
        )
        .await?;
    let data = parse_request_call_response(&resp);
    let session = data.session.clone().ok_or("response thiếu sessId")?;
    let rtp = data.rtp.clone().ok_or("response thiếu rtpIP")?;
    // `zrtc_config.srtpKey` — server cấp key media cho caller (callee nhận cùng
    // key qua event `request` của nó). Đây là key mã hoá CẢ HAI chiều.
    let server_key = data.srtp_key.clone();
    log(
        &core,
        format!(
            "caller media key from zrtc_config: {}",
            server_key
                .as_deref()
                .map(short_key)
                .unwrap_or_else(|| "KHÔNG CÓ".into()),
        ),
    );
    if crate::call_debug::load(&core.data_dir).verbose_answer {
        let mut rv = resp.clone();
        redact_long_strings(&mut rv);
        let cut: String = rv.to_string().chars().take(8000).collect();
        log(&core, format!("caller requestcall resp(redacted 8000c)={cut}"));
    }
    let short_peer = data.to_id.clone().unwrap_or_else(|| peer.clone());
    let own_short: u32 = data
        .from_id
        .as_deref()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    save_short_uid(&core, own_short);
    let peer_short: u32 = data
        .to_id
        .as_deref()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);

    let relay_addr: std::net::SocketAddr = rtp.parse()?;
    let mut addrs: Vec<std::net::SocketAddr> =
        data.servers.iter().filter_map(|s| parse_relay_str(s)).collect();
    if let Some(pos) = addrs.iter().position(|a| a == &relay_addr) {
        addrs.remove(pos);
    }
    addrs.insert(0, relay_addr);
    log(
        &core,
        format!(
            "caller requestcall cid={call_id} own_short={own_short} peer_short={peer_short} video={video} addrs={addrs:?} sess={} rtp={rtp} {}",
            short_key(&session),
            shape_of(&session),
        ),
    );
    // Pre-offer handshake chạy trên spawn_blocking để không chặn nút Cúp máy.
    let addrs_bg = addrs.clone();
    let sess_bg = session.clone();
    let prep_task = tokio::task::spawn_blocking(move || -> Result<(RelayClient, Result<zalo_core::call::zrtc::RelayHandshake, String>, Option<std::net::SocketAddr>), String> {
        let mut relay = RelayClient::bind().map_err(|e| e.to_string())?;
        let primary_mode = if video { 2 } else { 1 };
        let init = InitParams {
            ssrc: own_short,
            call_id: call_id as u32,
            caller: peer_short,
            session: &sess_bg,
            mode: primary_mode,
            byte18: 0x0b,
        };
        let mut hs = relay
            .handshake(&addrs_bg, &init, Duration::from_millis(3000))
            .map_err(|e| e.to_string());
        if hs.is_err() && !video {
            let init_alt = InitParams {
                ssrc: own_short,
                call_id: call_id as u32,
                caller: peer_short,
                session: &sess_bg,
                mode: 2,
                byte18: 0x0b,
            };
            hs = relay
                .handshake(&addrs_bg, &init_alt, Duration::from_millis(3000))
                .map_err(|e| e.to_string());
        }
        let public = relay.peer().or_else(|| relay.public_endpoint().ok());
        Ok((relay, hs, public))
    });
    let (mut relay, mut hs, public) = tokio::select! {
        cmd = rx.recv() => {
            if matches!(cmd, Some(Cmd::Hangup) | None) {
                end_call_dur(&sig, &ctx, &snap, call_id, &peer, &short_peer, 0, 1).await;
                return Ok(());
            }
            return Ok(());
        }
        res = prep_task => {
            res.map_err(|e| format!("pre-offer task lỗi: {e}"))??
        }
    };

    let selected = relay.server().unwrap_or(relay_addr);
    log(
        &core,
        format!(
            "caller pre-offer selected={selected} hs_ok={} public={public:?}",
            hs.is_ok()
        ),
    );
    let servers_json = vec![json!({
        "rtpaddr": selected.to_string(),
        "rtcpaddr": selected.to_string(),
        "rtpIPv6": "",
        "rtcpIPv6": "",
    })];
    let ext = extend_data(
        &servers_json,
        &local_ip_for(selected),
        relay.local_port()?,
        public,
        video,
    );
    let send_resp = sig.send_request(
        &ctx,
        &snap.secret_key,
        &snap.cookies,
        &peer,
        call_id,
        &selected.to_string(),
        &selected.to_string(),
        CODEC_OPUS,
        &session,
        Some(&ext),
    )
    .await?;
    if crate::call_debug::load(&core.data_dir).verbose_answer {
        let mut sv = send_resp.clone();
        redact_long_strings(&mut sv);
        let cut: String = sv.to_string().chars().take(3000).collect();
        log(&core, format!("caller send_request resp(redacted 3000c)={cut}"));
    }
    emit(
        &core,
        json!({"state": "ringing", "call_id": call_id, "peer_uid": peer, "video": video}),
    );

    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    let mut remote_session: Option<String> = None;
    let mut answer_srtp: Option<String> = None;
    let mut ans_relays: Vec<std::net::SocketAddr> = Vec::new();
    let mut ans_p2p: Vec<std::net::SocketAddr> = Vec::new();
    // Debug gọi đi: đọc mỗi cuộc nên đổi trên UI/file là test ngay, không build lại.
    let dbg_cfg = crate::call_debug::load(&core.data_dir);
    log(
        &core,
        format!(
            "caller dbg mode={} custom={} verbose={} ours={}",
            dbg_cfg.key_mode,
            short_key(&dbg_cfg.custom_key),
            dbg_cfg.verbose_answer,
            short_key(&session),
        ),
    );
    while remote_session.is_none() {
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        if left.is_zero() {
            end_call_dur(&sig, &ctx, &snap, call_id, &peer, &short_peer, 0, 1).await;
            return Err("hết thời gian chờ bắt máy".into());
        }
        tokio::select! {
            cmd = rx.recv() => {
                if let Some(Cmd::Hangup) = cmd {
                    end_call_dur(&sig, &ctx, &snap, call_id, &peer, &short_peer, 0, 1).await;
                    return Ok(());
                }
            }
            v = tokio::time::timeout(left, ws_rx.recv()) => {
                let Some(v) = (match v { Ok(Some(v)) => Some(v), _ => None }) else {
                    end_call_dur(&sig, &ctx, &snap, call_id, &peer, &short_peer, 0, 1).await;
                    return Err("mất kết nối realtime".into());
                };
                let cid = call_id.to_string();
                for ev in parse_voip_events(&v) {
                    if ev.call_id.as_deref() != Some(cid.as_str()) {
                        continue;
                    }
                    // Dò key đến sớm/muộn trong mọi event (không chỉ answer).
                    let early = {
                        let l = find_str_deep_val(&ev.params, &["srtpKey", "srtp_key", "mediaKey"]);
                        if !l.is_empty() {
                            l
                        } else {
                            find_str_deep_val(&ev.data, &["srtpKey", "srtp_key", "mediaKey"])
                        }
                    };
                    if early.len() >= 30 && Some(early.clone()) != answer_srtp {
                        log(
                            &core,
                            format!(
                                "early key candidate act={} key={}",
                                ev.act,
                                short_key(&early),
                            ),
                        );
                        if answer_srtp.is_none() {
                            answer_srtp = Some(early);
                        }
                    }
                    if ev.act == "answer" {
                        let status = ev.u64_param("status").unwrap_or(0);
                        if status != 0 {
                            log(&core, format!("caller bị từ chối/bận status={status}"));
                            return Err(if status == 3 { "Đối phương từ chối cuộc gọi" } else { "Đối phương đang bận" }.into());
                        }
                        for a in collect_relays(&ev.params)
                            .into_iter()
                            .chain(collect_relays(&ev.data))
                        {
                            if !ans_relays.contains(&a) {
                                ans_relays.push(a);
                            }
                        }
                        for a in collect_p2p_candidates(&ev.params)
                            .into_iter()
                            .chain(collect_p2p_candidates(&ev.data))
                        {
                            if !ans_p2p.contains(&a) {
                                ans_p2p.push(a);
                            }
                        }
                        let deep_srtp = {
                            let s1 = find_str_rec(&ev.params, &["srtpKey", "srtp_key"]);
                            if !s1.is_empty() {
                                s1
                            } else {
                                find_str_rec(&ev.data, &["srtpKey", "srtp_key"])
                            }
                        };
                        // Answer của callee có thể nhét key sâu trong chuỗi
                        // JSON escape — unwrap rồi mới soi (kể cả `mediaKey`).
                        let deep_srtp = if deep_srtp.is_empty() {
                            let s = find_str_deep_val(&ev.params, &["srtpKey", "srtp_key", "mediaKey"]);
                            if s.is_empty() {
                                find_str_deep_val(&ev.data, &["srtpKey", "srtp_key", "mediaKey"])
                            } else {
                                s
                            }
                        } else {
                            deep_srtp
                        };
                        let deep_sess = {
                            let s1 = find_str_rec(&ev.params, &["sessId", "session", "session_id"]);
                            if !s1.is_empty() {
                                s1
                            } else {
                                find_str_rec(&ev.data, &["sessId", "session", "session_id"])
                            }
                        };
                        log(
                            &core,
                            format!(
                                "caller answer status={status} ans_relays={ans_relays:?} ans_p2p={ans_p2p:?} selected={selected} srtp={} sess={} sess_diff={}",
                                short_key(&deep_srtp),
                                short_key(&deep_sess),
                                !deep_sess.is_empty() && deep_sess != session,
                            ),
                        );
                        if dbg_cfg.verbose_answer {
                            // Dump cấu trúc answer đã che secret — thấy ngay key nằm ở field nào.
                            let mut pv = ev.params.clone();
                            let mut dv = ev.data.clone();
                            crate::call_engine::call_engine_redact(&mut pv);
                            crate::call_engine::call_engine_redact(&mut dv);
                            let raw = serde_json::json!({"params": pv, "data": dv}).to_string();
                            let cut: String = raw.chars().take(1500).collect();
                            log(&core, format!("caller answer raw(redacted 1500c)={cut}"));
                        }
                        remote_session = if !deep_sess.is_empty() {
                            Some(deep_sess)
                        } else {
                            Some(session.clone())
                        };
                        // `answer_srtp`: key media mà callee công bố trong answer
                        // (nếu có) — ưu tiên hơn key mình sinh.
                        answer_srtp = if deep_srtp.len() >= 30 {
                            Some(deep_srtp)
                        } else {
                            None
                        };
                    }
                    if matches!(ev.act.as_str(), "end_call" | "cancel" | "reject" | "busy") {
                        return Ok(());
                    }
                }
            }
        }
    }
    let remote_session_str = remote_session.ok_or("answer thiếu sessId")?;
    // Key media cuộc gọi đi theo `key_mode` trong call-debug.json (đổi trên UI là
    // test ngay). Mặc định `auto`: TX = `session` response; RX ưu tiên answer
    // `srtpKey` rồi tới `sessId` answer nếu khác ours, fallback ours.
    let peer_sess_opt = if remote_session_str.len() >= zalo_core::call::srtp::SESSION_KEY_LEN
        && remote_session_str != session
    {
        Some(remote_session_str.clone())
    } else {
        None
    };
    let custom_opt = if dbg_cfg.custom_key.len() >= zalo_core::call::srtp::SESSION_KEY_LEN {
        Some(dbg_cfg.custom_key.clone())
    } else {
        None
    };
    let remote_alt: Option<String> = match dbg_cfg.key_mode.as_str() {
        "force_ours" => None,
        "force_peer_sess" => peer_sess_opt.clone(),
        "force_answer_srtp" => answer_srtp.clone(),
        "force_custom" => custom_opt.clone(),
        "try_all" => answer_srtp.clone().or(peer_sess_opt.clone()).or(custom_opt.clone()),
        _ => answer_srtp.clone().or(peer_sess_opt.clone()),
    };
    // `try_all`: nhồi custom_key vào candidates kể cả khi không phải primary.
    let extra_candidate: Option<String> = if dbg_cfg.key_mode == "try_all" {
        custom_opt.clone()
    } else {
        None
    };
    log(
        &core,
        format!(
            "caller key decision mode={} ours={} peer_sess={} answer_srtp={} custom={} chosen_alt={} extra_cand={}",
            dbg_cfg.key_mode,
            short_key(&session),
            short_key(&remote_session_str),
            answer_srtp.as_deref().map(short_key).unwrap_or_else(|| "none".into()),
            short_key(&dbg_cfg.custom_key),
            remote_alt.as_deref().map(short_key).unwrap_or_else(|| "none".into()),
            extra_candidate.as_deref().map(short_key).unwrap_or_else(|| "none".into()),
        ),
    );

    let _ = api::pc_get_with_cookies(
        &ctx,
        &snap.secret_key,
        &sig.host,
        "/api/voicecall/answerack",
        &json!({"calleeId": peer, "callId": call_id, "status": 0, "imei": snap.imei}),
        Some(&snap.cookies),
    )
    .await;

    // Nếu đối phương chọn máy chủ relay khác với `selected`, thực hiện bắt tay đầy đủ sang relay đó.
    if let Some(&target_relay) = ans_relays.first() {
        if relay.server() != Some(target_relay) {
            log(&core, format!("caller chuyển sang relay của callee: {target_relay} (pool={ans_relays:?})"));
            let sess2 = session.clone();
            let pool = ans_relays.clone();
            let p2p_fb = ans_p2p.clone();
            let core_log = core.clone();
            if let Ok(Ok((new_relay, new_hs))) = tokio::task::spawn_blocking(move || -> Result<(RelayClient, Result<zalo_core::call::zrtc::RelayHandshake, String>), String> {
                let mut r2 = RelayClient::bind().map_err(|e| e.to_string())?;
                let primary = InitParams {
                    ssrc: own_short,
                    call_id: call_id as u32,
                    caller: peer_short,
                    session: &sess2,
                    mode: if video { 2 } else { 1 },
                    byte18: 0x0b,
                };
                let mut h2 = r2.handshake(&pool[..1], &primary, Duration::from_secs(4)).map_err(|e| e.to_string());
                if h2.is_err() {
                    let variants = [
                        (peer_short, own_short, 2u8),
                        (own_short, peer_short, 2u8),
                        (own_short, peer_short, 1u8),
                        (peer_short, own_short, 1u8),
                    ];
                    let inits: Vec<InitParams<'_>> = variants
                        .iter()
                        .map(|(ssrc, caller, mode)| InitParams {
                            ssrc: *ssrc,
                            call_id: call_id as u32,
                            caller: *caller,
                            session: &sess2,
                            mode: *mode,
                            byte18: 0x0b,
                        })
                        .collect();
                    h2 = r2.handshake_multi(&pool[..1], &inits, Duration::from_secs(3)).map_err(|e| e.to_string());
                    if h2.is_err() && pool.len() > 1 {
                        h2 = r2.handshake_multi(&pool, &inits, Duration::from_secs(4)).map_err(|e| e.to_string());
                    }
                }
                if h2.is_err() {
                    if let Some(lan) = p2p_fb
                        .iter()
                        .find(|a| matches!(a.ip(), std::net::IpAddr::V4(v4) if v4.is_private()))
                        .copied()
                        .or_else(|| p2p_fb.first().copied())
                    {
                        log(&core_log, format!("caller relay-switch fallback P2P peer={lan}"));
                        r2.set_stream_id([0, 0, 0, 0]);
                        r2.set_server(target_relay);
                        r2.set_own_ssrc(own_short);
                        r2.set_p2p_peer(lan);
                        h2 = Ok(zalo_core::call::zrtc::RelayHandshake {
                            ssrc: own_short,
                            call_id: call_id as u32,
                            stream_id: [0, 0, 0, 0],
                            peer: None,
                            mode: [0x0b, 0x00, 2],
                        });
                    }
                }
                Ok((r2, h2))
            }).await {
                match &new_hs {
                    Ok(h) => {
                        log(&core, format!("caller switched relay OK stream={:02x?} server={:?}", h.stream_id, new_relay.server()));
                        relay = new_relay;
                        hs = new_hs;
                    }
                    Err(e) => {
                        log(&core, format!("caller switched relay FAIL ({e}), giữ relay cũ {:?}", relay.server()));
                    }
                }
            }
        }
    }
    if !ans_p2p.is_empty() {
        relay.set_p2p_candidates(ans_p2p);
    }
    if hs.is_err() {
        let sess3 = session.clone();
        let mut addrs3 = ans_relays;
        for a in addrs {
            if !addrs3.contains(&a) {
                addrs3.push(a);
            }
        }
        let (r3, h3) = tokio::task::spawn_blocking(move || {
            let variants = [
                (own_short, peer_short, if video { 2u8 } else { 1u8 }),
                (own_short, peer_short, 2u8),
                (peer_short, own_short, 2u8),
                (peer_short, own_short, 1u8),
            ];
            let inits: Vec<InitParams<'_>> = variants
                .iter()
                .map(|(ssrc, caller, mode)| InitParams {
                    ssrc: *ssrc,
                    call_id: call_id as u32,
                    caller: *caller,
                    session: &sess3,
                    mode: *mode,
                    byte18: 0x0b,
                })
                .collect();
            let h = relay.handshake_multi(&addrs3, &inits, Duration::from_secs(5)).map_err(|e| e.to_string());
            (relay, h)
        })
        .await
        .map_err(|e| format!("handshake retry lỗi: {e}"))?;
        relay = r3;
        hs = h3;
    }
    let hs = match hs {
        Ok(h) => h,
        Err(e) => {
            end_call_dur(&sig, &ctx, &snap, call_id, &peer, &short_peer, 0, 1).await;
            return Err(e.into());
        }
    };
    media_loop(
        core, sig, ctx, snap, call_id, peer, short_peer, relay, hs, session, remote_alt, server_key,
        extra_candidate, peer_short, own_short, rx, muted, ws_rx, true, video, false,
    )
    .await
}

// ---------------------------------------------------------------------------
// Luồng gọi đến
// ---------------------------------------------------------------------------

async fn run_callee(
    core: Arc<AppCore>,
    snap: SessionSnapshot,
    mut inc: IncomingCall,
    mut rx: mpsc::UnboundedReceiver<Cmd>,
    muted: Arc<AtomicBool>,
    mut ws_rx: mpsc::UnboundedReceiver<Value>,
    cam_start_off: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let call_id = inc.call_id;
    let peer = inc.peer_uid.clone();
    call_video::clear_live_frames_prefix("1v1-");
    let mut ctx = create_pc_context(None);
    ctx.uid = Some(snap.uid.clone());
    ctx.secret_key = Some(snap.secret_key.clone());
    ctx.imei = Some(snap.imei.clone());
    ctx.user_agent = Some(PC_USER_AGENT.into());

    emit(
        &core,
        json!({"state": "connecting", "call_id": call_id, "peer_uid": peer}),
    );

    // Đảm bảo `our_short != 0` trước khi handshake ZRTC (nếu WS không chứa `uidTo`/`receiverId`,
    // gọi `/api/social/profile/me-v2` lấy short UID 32-bit để relay không từ chối `-106`).
    if inc.our_short == 0 {
        inc.our_short = resolve_own_short_uid(&core).await;
    }
    let session = if inc.session.len() >= 100 {
        inc.session.clone()
    } else {
        log(
            &core,
            "callee thiếu session từ phía gọi → tự sinh (relay có thể từ chối)",
        );
        zalo_core::call::session::random_session(152)
    };
    let addrs: Vec<std::net::SocketAddr> =
        inc.servers.iter().filter_map(|s| s.parse().ok()).collect();
    if addrs.is_empty() {
        return Err("thiếu relay server của phía gọi".into());
    }
    log(
        &core,
        format!(
            "callee call={} our_short={} peer_short={} servers={:?}",
            call_id, inc.our_short, inc.peer_short, inc.servers
        ),
    );
    let sig = Signalling::new(&snap.service_map)?;

    // Bắt tay relay chạy trên `spawn_blocking` với các mốc thời gian chờ hợp lý
    // (2.5s / 1.8s / 2.5s), đồng thời lắng nghe `rx` (Hangup) & `ws_rx` (`cancel`) để huỷ ngay.
    let addrs_bg = addrs.clone();
    let p2p_bg = inc.p2p.clone();
    let sess_bg = session.clone();
    let own_short = inc.our_short;
    let peer_short = inc.peer_short;
    let core_log = core.clone();
    let prep_task = tokio::task::spawn_blocking(move || -> Result<(RelayClient, zalo_core::call::zrtc::RelayHandshake, Option<std::net::SocketAddr>), String> {
        let mut relay = RelayClient::bind().map_err(|e| e.to_string())?;
        relay.set_p2p_side(1);
        if !p2p_bg.is_empty() {
            relay.set_p2p_candidates(p2p_bg.clone());
        }
        let caller_relay = addrs_bg[0];
        let hs = if own_short != 0 && peer_short != 0 && sess_bg.len() >= 100 {
            let primary = InitParams {
                ssrc: own_short,
                call_id: call_id as u32,
                caller: peer_short,
                session: &sess_bg,
                mode: 2,
                byte18: 0x0c,
            };
            match relay.handshake(&[caller_relay], &primary, Duration::from_millis(2500)) {
                Ok(h) => {
                    log(&core_log, format!("callee handshake ok stream={:02x?} server={:?}", h.stream_id, relay.server()));
                    Ok(h)
                }
                Err(e) => {
                    log(&core_log, format!("callee handshake chính FAIL {e}; thử hoán vị"));
                    let variants = [
                        (peer_short, own_short, 2u8),
                        (own_short, peer_short, 1u8),
                        (peer_short, own_short, 1u8),
                    ];
                    let inits: Vec<InitParams<'_>> = variants
                        .iter()
                        .map(|(ssrc, caller, mode)| InitParams {
                            ssrc: *ssrc,
                            call_id: call_id as u32,
                            caller: *caller,
                            session: &sess_bg,
                            mode: *mode,
                            byte18: 0x0b,
                        })
                        .collect();
                    let mut alt = relay.handshake_multi(&[caller_relay], &inits, Duration::from_millis(1800));
                    if alt.is_err() && addrs_bg.len() > 1 {
                        alt = relay.handshake_multi(&addrs_bg, &inits, Duration::from_millis(2500));
                    }
                    alt.map_err(|e2| e2.to_string())
                }
            }
        } else {
            Err(format!("thiếu short_uid hợp lệ (own={own_short}, peer={peer_short})"))
        };
        let hs = match hs {
            Ok(h) => h,
            Err(e2) => {
                log(&core_log, format!("callee handshake FAIL {e2}; thử P2P trực tiếp"));
                let lan = p2p_bg
                    .iter()
                    .find(|a| matches!(a.ip(), std::net::IpAddr::V4(v4) if v4.is_private()))
                    .copied()
                    .or_else(|| p2p_bg.first().copied());
                let Some(peer_addr) = lan else {
                    return Err(e2);
                };
                log(&core_log, format!("callee P2P fallback peer={peer_addr}"));
                relay.set_stream_id([0, 0, 0, 0]);
                relay.set_server(caller_relay);
                relay.set_own_ssrc(own_short);
                relay.set_p2p_peer(peer_addr);
                relay.set_p2p_side(1);
                zalo_core::call::zrtc::RelayHandshake {
                    ssrc: own_short,
                    call_id: call_id as u32,
                    stream_id: [0, 0, 0, 0],
                    peer: None,
                    mode: [0x0b, 0x00, 2],
                }
            }
        };
        let public = relay.peer().or_else(|| relay.public_endpoint().ok());
        Ok((relay, hs, public))
    });

    let (relay, hs, public) = {
        tokio::pin!(prep_task);
        loop {
            tokio::select! {
                cmd = rx.recv() => {
                    if matches!(cmd, Some(Cmd::Hangup) | None) {
                        let sp = inc.peer_short.to_string();
                        end_call_dur(&sig, &ctx, &snap, call_id, &peer, &sp, 0, 0).await;
                        return Ok(());
                    }
                }
                v = ws_rx.recv() => {
                    if let Some(v) = v {
                        let cid = call_id.to_string();
                        if parse_voip_events(&v).iter().any(|ev| {
                            ev.call_id.as_deref() == Some(cid.as_str())
                                && matches!(ev.act.as_str(), "cancel" | "end_call")
                        }) {
                            return Ok(());
                        }
                    }
                }
                res = &mut prep_task => {
                    match res {
                        Ok(Ok(tuple)) => break tuple,
                        Ok(Err(e)) => {
                            let sp = inc.peer_short.to_string();
                            end_call_dur(&sig, &ctx, &snap, call_id, &peer, &sp, 0, 0).await;
                            return Err(e.into());
                        }
                        Err(e) => return Err(format!("callee prep panic: {e}").into()),
                    }
                }
            }
        }
    };

    let selected = relay.server().unwrap_or(addrs[0]);
    log(&core, format!("callee answer -> relay {selected} public={public:?}"));
    let ext = extend_data(
        &[json!({
            "rtpaddr": selected.to_string(),
            "rtcpaddr": selected.to_string(),
            "rtpIPv6": "",
            "rtcpIPv6": "",
        })],
        &local_ip_for(selected),
        relay.local_port()?,
        public,
        inc.video,
    );
    let resp = sig
        .answer(
            &ctx,
            &snap.secret_key,
            &snap.cookies,
            &peer,
            inc.peer_short,
            call_id,
            0,
            CODEC_OPUS,
            &selected.to_string(),
            &selected.to_string(),
            &session,
            Some(&ext),
        )
        .await?;
    let code = answer_response_error_code(&resp);
    log(
        &core,
        format!(
            "callee answer sent sess={} code={code} resp={}",
            short_key(&session),
            &resp.to_string().chars().take(200).collect::<String>()
        ),
    );
    if code != 0 {
        let sp = inc.peer_short.to_string();
        end_call_dur(&sig, &ctx, &snap, call_id, &peer, &sp, 0, 0).await;
        return Err(format!("answer lỗi {code}").into());
    }

    let callee_extra_key = (!inc.srtp_key.is_empty()).then_some(inc.srtp_key.clone());
    media_loop(
        core,
        sig,
        ctx,
        snap,
        call_id,
        peer,
        inc.peer_uid.clone(),
        relay,
        hs,
        session,
        callee_extra_key,
        None,
        None,
        inc.peer_short,
        inc.our_short,
        rx,
        muted,
        ws_rx,
        false,
        inc.video,
        cam_start_off,
    )
    .await
}

// ---------------------------------------------------------------------------
// Vòng media
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
async fn media_loop(
    core: Arc<AppCore>,
    sig: Signalling,
    ctx: zalo_core::context::Context,
    snap: SessionSnapshot,
    call_id: u64,
    peer: String,
    short_peer: String,
    mut relay: RelayClient,
    _hs: zalo_core::call::zrtc::RelayHandshake,
    session: String,
    remote_alt: Option<String>,
    own_srtp: Option<String>,
    extra_cand: Option<String>,
    peer_short: u32,
    local_ssrc: u32,
    mut rx: mpsc::UnboundedReceiver<Cmd>,
    muted: Arc<AtomicBool>,
    mut ws_rx: mpsc::UnboundedReceiver<Value>,
    is_caller: bool,
    video: bool,
    cam_start_off: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let media_addr = relay.server().ok_or("relay chưa handshake")?;
    relay.set_own_ssrc(local_ssrc);
    if !is_caller {
        relay.set_register_ssrc(local_ssrc);
    }
    let relay = Arc::new(relay);
    if relay.stream_id() != Some([0, 0, 0, 0]) {
        let _ = relay.send_stream_register(&session);
    }

    let ssrc_relay = if is_caller {
        relay.register_ssrc()
    } else {
        local_ssrc
    };
    // Key media (đã xác minh từ ZCall Web + log thật): server cấp `srtpKey`
    // trong `zrtc_config` — caller nhận qua HTTP response, callee nhận qua event
    // `request`. Cả hai bên mã hoá bằng key này. Caller: `own_srtp` = key server.
    // callee: `own_srtp` = key trong event của phone (đã hoạt động đúng).
    // Thứ tự ưu tiên: remote_alt (key peer công bố trong answer, nếu có) >
    // own_srtp (key server) > session (fallback — đây là bản đoán sai cũ, chỉ
    // dùng khi không có key nào).
    let (primary_srtp, fallback_srtp) = if let Some(k) = remote_alt
        .as_deref()
        .filter(|k| k.len() >= zalo_core::call::srtp::SESSION_KEY_LEN && *k != session.as_str())
    {
        (k, Some(session.as_str()))
    } else if let Some(k) = own_srtp
        .as_deref()
        .filter(|k| k.len() >= zalo_core::call::srtp::SESSION_KEY_LEN && *k != session.as_str())
    {
        (k, Some(session.as_str()))
    } else {
        (session.as_str(), None)
    };
    let transport = Arc::new(MediaTransport::new(
        relay.clone(),
        media_addr,
        primary_srtp,
        local_ssrc,
        ssrc_relay,
    )?);
    transport.set_remote(primary_srtp, peer_short)?;
    if let Some(fb) = fallback_srtp {
        transport.set_remote_alt(fb);
        log(
            &core,
            format!(
                "media start is_caller={is_caller} video={video} primary={} fallback={} peer_short={peer_short} local_ssrc={local_ssrc}",
                short_key(primary_srtp),
                short_key(fb),
            ),
        );
    } else {
        log(
            &core,
            format!(
                "media start is_caller={is_caller} video={video} primary={} fallback=none peer_short={peer_short} local_ssrc={local_ssrc}",
                short_key(primary_srtp),
            ),
        );
    }
    transport.register_session_candidates(&session, remote_alt.as_deref());
    if let Some(ex) = extra_cand.as_deref().filter(|s| s.len() >= zalo_core::call::srtp::SESSION_KEY_LEN) {
        transport.register_session_candidates(ex, None);
        log(&core, format!("media extra candidate registered {}", short_key(ex)));
    }

    // Mở audio TRƯỚC khi spawn thread: ưu tiên thiết bị đã lưu / mặc định hệ thống PipeWire,
    // tự fallback về `"default"` nếu thiết bị cũ bị rút ra.
    let (mic_dev, spk_dev) = preferred_audio_devices(&core.data_dir);
    let mut audio = match AudioEngine::start(&mic_dev, &spk_dev) {
        Ok(a) => {
            log(&core, format!("audio started mic={mic_dev} spk={spk_dev}"));
            a
        }
        Err(e) if mic_dev != "default" || spk_dev != "default" => {
            log(
                &core,
                format!("audio fallback default (mic={mic_dev} spk={spk_dev} err={e})"),
            );
            AudioEngine::start("default", "default")?
        }
        Err(e) => return Err(e.into()),
    };
    let audio_muted = audio.muted_flag();
    audio_muted.store(muted.load(Ordering::Relaxed), Ordering::Relaxed);
    let captured = audio.take_captured().ok_or("không mở được micro")?;
    let sent = Arc::new(AtomicU64::new(0));
    let recvd = Arc::new(AtomicU64::new(0));

    let stop = Arc::new(AtomicBool::new(false));
    let video_active = Arc::new(AtomicBool::new(video));
    let peer_video_expected = Arc::new(AtomicBool::new(video));
    let reset_video_asm = Arc::new(AtomicBool::new(false));
    let cam_on_flag = Arc::new(AtomicBool::new(video && !cam_start_off));
    // Vòng lặp bảo trì kết nối ZRTC + báo cáo RTCP định kỳ (mỗi nhịp 100ms):
    // - ticks >= 2 (1 lần): `send_req_forward_camera(cam_on, 0)` (không tự tắt cam khi video call!)
    // - ticks % 2 == 0 (200ms): `send_twcc()` — phản hồi GCC dày và đều để đối phương không khoá video
    // - ticks % 2 == 0 (200ms, khi video đang bật hoặc vừa nâng cấp): `send_video_rtcp()`
    // - ticks % 25 == 0 (2.5s): tự gửi PLI khôi phục nếu hình đối phương bị đứng > 2.5s
    // - ticks % 10 == 0 (1s): `send_req_forward_status` + `send_rtcp_reports()`
    // - ticks % 20 == 0 (2s): `send_keepalive`
    // - ticks % 60 == 0 (6s): `send_stream_register`
    {
        let relay = relay.clone();
        let transport = transport.clone();
        let stop = stop.clone();
        let cam_flag = cam_on_flag.clone();
        let vid_flag = video_active.clone();
        let peer_vid_flag = peer_video_expected.clone();
        let session_ctl = session.clone();
        let t0 = std::time::Instant::now();
        std::thread::spawn(move || {
            let mut ticks: u64 = 0;
            let mut fwd_seq: u32 = 1;
            let mut fwd_inited = false;
            while !stop.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(100));
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                ticks += 1;
                let has_relay = relay.stream_id() != Some([0, 0, 0, 0]);
                let is_vid = vid_flag.load(Ordering::Relaxed);
                if has_relay && !fwd_inited && ticks >= 2 {
                    let _ = relay.send_req_forward_camera(cam_flag.load(Ordering::Relaxed), 0);
                    fwd_inited = true;
                }
                if is_vid && !transport.has_rx_video() && matches!(ticks, 3 | 10 | 20 | 35 | 55) {
                    transport.send_pli();
                }
                if ticks % 2 == 0 {
                    transport.send_twcc();
                }
                if is_vid && ticks % 2 == 0 {
                    transport.send_video_rtcp();
                }
                if is_vid && ticks % 25 == 0 && peer_vid_flag.load(Ordering::Relaxed) {
                    if transport
                        .rx_video_idle_for()
                        .is_some_and(|idle| idle >= Duration::from_millis(2500))
                    {
                        transport.send_pli();
                    }
                }
                if ticks % 10 == 0 {
                    if has_relay {
                        let rx_sec = transport.take_rx_audio_second();
                        let _ = relay.send_req_forward_status(fwd_seq, rx_sec);
                        fwd_seq = fwd_seq.wrapping_add(1);
                    }
                    transport.send_rtcp_reports();
                }
                if has_relay && ticks % 20 == 0 {
                    let _ = relay.send_keepalive(t0.elapsed().as_millis() as u32);
                }
                if has_relay && ticks % 60 == 0 {
                    let _ = relay.send_stream_register(&session_ctl);
                }
            }
        });
    }
    // Luồng P2P riêng (backoff 100→1600ms, announce media + Ping 100ms).
    {
        let relay = relay.clone();
        let stop = stop.clone();
        let t0 = std::time::Instant::now();
        std::thread::spawn(move || {
            let mut announced = false;
            let mut hello_delay = Duration::from_millis(100);
            let mut hellos_left = 6u32;
            let mut hello_at = std::time::Instant::now();
            while !stop.load(Ordering::Relaxed) {
                if hellos_left > 0 && hello_at.elapsed() >= hello_delay && relay.p2p_pending() {
                    let _ = relay.send_p2p_hello_round();
                    hellos_left -= 1;
                    hello_delay = std::cmp::min(hello_delay * 2, Duration::from_millis(1600));
                    hello_at = std::time::Instant::now();
                }
                if !announced && relay.p2p_peer().is_some() {
                    let _ = relay.announce_p2p_media();
                    announced = true;
                }
                let _ = relay.send_p2p_keepalive((t0.elapsed().as_millis() % 10_000) as u16);
                std::thread::sleep(Duration::from_millis(100));
            }
        });
    }

    // Luồng gửi Opus: khi tắt micro, `AudioEngine` tự chèn Opus silence 20ms qua `audio_muted`
    // nên TX vẫn duy trì đều 50 pkt/s (không bị điện thoại báo "Kết nối chập chờn").
    {
        let transport = transport.clone();
        let stop = stop.clone();
        let sent = sent.clone();
        std::thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                if let Ok(pkt) = captured.recv_timeout(Duration::from_millis(200)) {
                    if transport.send_audio(&pkt).is_ok() {
                        sent.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
        });
    }
    let peer_ended = Arc::new(AtomicBool::new(false));
    let mut cam_on = video && !cam_start_off;
    let mut speaker_off = false;
    let mut cam_stop: Option<Arc<AtomicBool>> = None;
    if video {
        if cam_start_off {
            send_call_conf(&sig, &ctx, &snap, &peer, call_id, false, false).await;
        }
        if cam_on {
            let cs = Arc::new(AtomicBool::new(false));
            call_video::start_capture_with_preview(
                core.clone(),
                call_id,
                transport.clone(),
                cs.clone(),
                20,
            );
            cam_stop = Some(cs);
            // Điện thoại chỉ mở ô video khi nhận 12006 conf `isOnCam=1` ngay khi
            // vào cuộc gọi (khi nhận cuộc gọi video với camera bật sẵn cần
            // phát conf isOnCam=1) — thiếu nó là chiều gọi đi không lên hình.
            send_call_conf(&sig, &ctx, &snap, &peer, call_id, false, true).await;
        }
    }
    // Luôn khởi tạo sẵn `video_out` (idle 0% CPU khi chưa có gói video) để nếu người dùng hoặc
    // đối phương nâng cấp từ cuộc gọi thoại → video giữa chừng thì giải mã & hiện hình ngay tức thì.
    let video_out = call_video::start_video_pipe(core.clone(), call_id, stop.clone());
    let vid_rx_pkts = Arc::new(AtomicU64::new(0));
    let vid_rx_frames = Arc::new(AtomicU64::new(0));
    let vid_rx_keys = Arc::new(AtomicU64::new(0));
    if video {
        log(&core, format!("video: pipe bật (cam_on={cam_on})"));
    }
    {
        let transport = transport.clone();
        let stop = stop.clone();
        let incoming = audio.incoming.clone();
        let recvd = recvd.clone();
        let vid_rx_pkts = vid_rx_pkts.clone();
        let vid_rx_frames = vid_rx_frames.clone();
        let vid_rx_keys = vid_rx_keys.clone();
        let relay_in = relay.clone();
        let peer_ended = peer_ended.clone();
        let core_rx = core.clone();
        let peer_vid_rx = peer_video_expected.clone();
        let reset_asm_rx = reset_video_asm.clone();
        let mut asm = H264Assembler::default();
        let mut logged_first_vid_pkt = false;
        let mut logged_first_vid_frame = false;
        std::thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                if relay_in.take_peer_ended() {
                    peer_ended.store(true, Ordering::Relaxed);
                    break;
                }
                if let Some(peer_cam) = relay_in.take_peer_camera_state() {
                    peer_vid_rx.store(peer_cam, Ordering::Relaxed);
                    core_rx.emit(
                        "call-peer-cam",
                        json!({"call_id": call_id, "on": peer_cam, "cam_on": peer_cam}),
                    );
                }
                if relay_in.take_keyframe_request() {
                    transport.send_pli();
                }
                if reset_asm_rx.swap(false, Ordering::Relaxed) {
                    asm.reset();
                }
                // `RelayClient` đã có `SO_RCVTIMEO = 200ms`; không sleep 2ms khi gặp RTCP/P2P (`Ok(None)`).
                let Ok(Some((pkt, roc))) = transport.try_recv_packet_with_roc() else {
                    for skipped in transport.take_video_skipped_seqs() {
                        asm.note_skipped_seq(skipped);
                    }
                    continue;
                };
                for skipped in transport.take_video_skipped_seqs() {
                    asm.note_skipped_seq(skipped);
                }
                recvd.fetch_add(1, Ordering::Relaxed);
                match pkt.payload_type {
                    PT_OPUS | 61 | 109 => {
                        let ext_seq = ((roc as u64) << 16) | (pkt.seq as u64);
                        let _ = incoming.try_send((ext_seq, pkt.payload));
                    }
                    PT_H264 | PT_H264_PARAM | PT_HEVC | PT_HEVC_PARAM => {
                        let pt = pkt.payload_type;
                        let pkt_len = pkt.payload.len();
                        vid_rx_pkts.fetch_add(1, Ordering::Relaxed);
                        if !logged_first_vid_pkt {
                            logged_first_vid_pkt = true;
                            log(
                                &core_rx,
                                format!("video rx: first RTP pkt pt={pt} len={pkt_len}"),
                            );
                        }
                        let (frames, gap) = asm.push(pkt, roc);
                        if gap {
                            transport.send_pli();
                        }
                        if let Some(tx) = &video_out {
                            for f in frames {
                                vid_rx_frames.fetch_add(1, Ordering::Relaxed);
                                if f.key {
                                    vid_rx_keys.fetch_add(1, Ordering::Relaxed);
                                }
                                if !logged_first_vid_frame {
                                    logged_first_vid_frame = true;
                                    log(
                                        &core_rx,
                                        format!(
                                            "video rx: first AU codec={} bytes={} key={}",
                                            if f.hevc { "hevc" } else { "h264" },
                                            f.annexb.len(),
                                            f.key
                                        ),
                                    );
                                }
                                if tx.try_send((f.annexb, f.hevc)).is_err() {
                                    // Kênh decode đầy làm rơi delta frame → xin ngay keyframe IDR mới.
                                    transport.send_pli();
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
        });
    }

    emit(
        &core,
        json!({"state": "connected", "call_id": call_id, "peer_uid": peer, "video": video, "cam_on": cam_on}),
    );

    let started = std::time::Instant::now();
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    let mut is_muted = muted.load(Ordering::Relaxed);
    let mut sharing_screen = false;
    let mut cam_before_screen = false;
    let mut screen_stop: Option<Arc<AtomicBool>> = None;
    let mut screen_portal: Option<crate::screen_portal::PortalCastSession> = None;
    let mut last_peer_rx = 0u64;
    let mut silent_secs = 0u32;
    loop {
        tokio::select! {
            _ = tick.tick() => {
                if peer_ended.load(Ordering::Relaxed) {
                    break;
                }
                // Watchdog: nếu mất tín hiệu liên tục 12s (sau khi đã nhận) hoặc 16s từ đầu vẫn 0 gói → tự ngắt.
                let cur_rx = relay.peer_rx_packets() + recvd.load(Ordering::Relaxed);
                if cur_rx == last_peer_rx {
                    silent_secs = silent_secs.saturating_add(1);
                    let limit = if cur_rx > 0 { 12 } else { 16 };
                    if silent_secs >= limit {
                        log(
                            &core,
                            format!(
                                "watchdog {silent_secs}s: mất tín hiệu từ đối phương (sent={} recv={} peer_rx={}) → ngắt cuộc gọi",
                                sent.load(Ordering::Relaxed),
                                recvd.load(Ordering::Relaxed),
                                relay.peer_rx_packets()
                            ),
                        );
                        break;
                    }
                } else {
                    last_peer_rx = cur_rx;
                    silent_secs = 0;
                }
                let secs = started.elapsed().as_secs();
                if secs % 5 == 0 {
                    log(
                        &core,
                        format!(
                            "media {}s sent={} recv={} peer_rx={} vid_rx={}/{}/{} p2p={:?} {} {}",
                            secs,
                            sent.load(Ordering::Relaxed),
                            recvd.load(Ordering::Relaxed),
                            relay.peer_rx_packets(),
                            vid_rx_pkts.load(Ordering::Relaxed),
                            vid_rx_frames.load(Ordering::Relaxed),
                            vid_rx_keys.load(Ordering::Relaxed),
                            relay.p2p_peer(),
                            relay.rx_kind_summary(),
                            transport.rx_diag_summary(),
                        ),
                    );
                }
                emit(&core, json!({
                    "state": "connected",
                    "call_id": call_id,
                    "peer_uid": peer,
                    "seconds": started.elapsed().as_secs(),
                    "sent": sent.load(Ordering::Relaxed),
                    "recv": recvd.load(Ordering::Relaxed),
                    "muted": is_muted,
                    "cam_on": cam_on,
                    "sharing_screen": sharing_screen,
                    "speaker_off": speaker_off,
                }));
            }
            cmd = rx.recv() => {
                match cmd {
                    Some(Cmd::Hangup) | None => break,
                    Some(Cmd::Mute(m)) => {
                        is_muted = m;
                        audio_muted.store(m, Ordering::Relaxed);
                        audio.set_muted(m);
                        send_call_conf(&sig, &ctx, &snap, &peer, call_id, is_muted, cam_on).await;
                        emit(&core, json!({
                            "state": "connected",
                            "call_id": call_id,
                            "peer_uid": peer,
                            "muted": m,
                            "cam_on": cam_on,
                            "speaker_off": speaker_off,
                        }));
                    }
                    Some(Cmd::SpeakerOff(off)) => {
                        speaker_off = off;
                        audio.set_speaker_off(off);
                        emit(&core, json!({
                            "state": "connected",
                            "call_id": call_id,
                            "peer_uid": peer,
                            "muted": is_muted,
                            "cam_on": cam_on,
                            "speaker_off": speaker_off,
                        }));
                    }
                    Some(Cmd::Camera(on)) => {
                        if sharing_screen {
                            if let Some(ss) = screen_stop.take() {
                                ss.store(true, Ordering::Relaxed);
                            }
                            if let Some(p) = screen_portal.take() {
                                p.close().await;
                            }
                            sharing_screen = false;
                            cam_before_screen = false;
                            cam_on = false;
                            send_share_screen(&core, &sig, &ctx, &snap, &peer, call_id, false).await;
                        }
                        let upgrading_from_voice = on && !video_active.load(Ordering::Relaxed);
                        if on && !cam_on {
                            let cs = Arc::new(AtomicBool::new(false));
                            call_video::start_capture_with_preview(
                                core.clone(),
                                call_id,
                                transport.clone(),
                                cs.clone(),
                                20,
                            );
                            cam_stop = Some(cs);
                            cam_on = true;
                        } else if !on && cam_on {
                            if let Some(cs) = cam_stop.take() {
                                cs.store(true, Ordering::Relaxed);
                            }
                            cam_on = false;
                        }
                        if upgrading_from_voice {
                            video_active.store(true, Ordering::Relaxed);
                            send_request_audio2video(&core, &sig, &ctx, &snap, &peer, call_id, 1).await;
                            transport.send_pli();
                        }
                        cam_on_flag.store(cam_on, Ordering::Relaxed);
                        let _ = relay.send_req_forward_camera(cam_on, 0);
                        send_call_conf(&sig, &ctx, &snap, &peer, call_id, is_muted, cam_on).await;
                        emit(&core, json!({
                            "state": "connected",
                            "call_id": call_id,
                            "peer_uid": peer,
                            "video": video_active.load(Ordering::Relaxed),
                            "muted": is_muted,
                            "cam_on": cam_on,
                            "sharing_screen": sharing_screen,
                            "speaker_off": speaker_off,
                        }));
                    }
                    Some(Cmd::ScreenShareStart { capture, portal }) => {
                        if !sharing_screen {
                            cam_before_screen = cam_on;
                        }
                        if let Some(cs) = cam_stop.take() {
                            cs.store(true, Ordering::Relaxed);
                        }
                        if let Some(ss) = screen_stop.take() {
                            ss.store(true, Ordering::Relaxed);
                        }
                        if let Some(old_p) = std::mem::replace(&mut screen_portal, portal) {
                            old_p.close().await;
                        }
                        let upgrading_from_voice = !video_active.load(Ordering::Relaxed);
                        if upgrading_from_voice {
                            video_active.store(true, Ordering::Relaxed);
                            send_request_audio2video(&core, &sig, &ctx, &snap, &peer, call_id, 1).await;
                            transport.send_pli();
                        }
                        let ss = Arc::new(AtomicBool::new(false));
                        call_video::start_stream_with_preview(
                            core.clone(),
                            call_id,
                            transport.clone(),
                            ss.clone(),
                            15,
                            capture,
                            "screen",
                        );
                        screen_stop = Some(ss);
                        sharing_screen = true;
                        cam_on = true;
                        cam_on_flag.store(true, Ordering::Relaxed);
                        let _ = relay.send_req_forward_camera(true, 0);
                        send_call_conf(&sig, &ctx, &snap, &peer, call_id, is_muted, true).await;
                        send_share_screen(&core, &sig, &ctx, &snap, &peer, call_id, true).await;
                        emit(&core, json!({
                            "state": "connected",
                            "call_id": call_id,
                            "peer_uid": peer,
                            "video": true,
                            "muted": is_muted,
                            "cam_on": cam_on,
                            "sharing_screen": true,
                            "speaker_off": speaker_off,
                        }));
                    }
                    Some(Cmd::ScreenShareStop) => {
                        if sharing_screen {
                            if let Some(ss) = screen_stop.take() {
                                ss.store(true, Ordering::Relaxed);
                            }
                            if let Some(p) = screen_portal.take() {
                                p.close().await;
                            }
                            sharing_screen = false;
                            send_share_screen(&core, &sig, &ctx, &snap, &peer, call_id, false).await;
                            if cam_before_screen {
                                cam_before_screen = false;
                                let cs = Arc::new(AtomicBool::new(false));
                                call_video::start_capture_with_preview(
                                    core.clone(),
                                    call_id,
                                    transport.clone(),
                                    cs.clone(),
                                    20,
                                );
                                cam_stop = Some(cs);
                                cam_on = true;
                            } else {
                                cam_on = false;
                            }
                            cam_on_flag.store(cam_on, Ordering::Relaxed);
                            let _ = relay.send_req_forward_camera(cam_on, 0);
                            send_call_conf(&sig, &ctx, &snap, &peer, call_id, is_muted, cam_on).await;
                            emit(&core, json!({
                                "state": "connected",
                                "call_id": call_id,
                                "peer_uid": peer,
                                "video": video_active.load(Ordering::Relaxed),
                                "muted": is_muted,
                                "cam_on": cam_on,
                                "sharing_screen": false,
                                "speaker_off": speaker_off,
                            }));
                        }
                    }
                    Some(Cmd::SetDevice { input, output }) => {
                        if let Some(inp) = input {
                            audio.set_input_device(&inp);
                        }
                        if let Some(outp) = output {
                            audio.set_output_device(&outp);
                        }
                    }
                }
            }
            v = ws_rx.recv() => {
                let Some(v) = v else { break };
                let cid = call_id.to_string();
                for ev in parse_voip_events(&v) {
                    let Some(ev_id) = ev.call_id.as_deref() else { continue };
                    if ev_id != cid {
                        continue;
                    }
                    // Dò key đến muộn: phone có thể gửi srtpKey/mediaKey trong
                    // event SAU answer (mute/onoff_camera/...). Thấy key lạ
                    // (>=30, khác session hiện tại) → nạp ngay vào candidates
                    // để transport tự lock (SRTP_LOCKED) mà không cần cúp gọi.
                    let late = {
                        let l = find_str_deep_val(&ev.params, &["srtpKey", "srtp_key", "mediaKey"]);
                        if !l.is_empty() {
                            l
                        } else {
                            find_str_deep_val(&ev.data, &["srtpKey", "srtp_key", "mediaKey"])
                        }
                    };
                    if late.len() >= zalo_core::call::srtp::SESSION_KEY_LEN && late != session {
                        log(
                            &core,
                            format!(
                                "late key candidate act={} key={} (đã nạp vào candidates)",
                                ev.act,
                                short_key(&late),
                            ),
                        );
                        transport.register_session_candidates(&session, Some(&late));
                    }
                    if matches!(ev.act.as_str(), "end_call" | "cancel") {
                        stop.store(true, Ordering::Relaxed);
                        if let Some(cs) = cam_stop.take() {
                            cs.store(true, Ordering::Relaxed);
                        }
                        if let Some(ss) = screen_stop.take() {
                            ss.store(true, Ordering::Relaxed);
                        }
                        if let Some(p) = screen_portal.take() {
                            p.close().await;
                        }
                        call_video::clear_live_frames_prefix("1v1-");
                        transport.send_bye();
                        audio.stop();
                        emit(&core, json!({
                            "state": "ended",
                            "call_id": call_id,
                            "peer_uid": peer,
                        }));
                        return Ok(());
                    }
                    if ev.act == "mute_audio" {
                        // Sự kiện trạng thái micro đối phương: `type == 1` biểu thị đối phương tắt micro.
                        let peer_muted = find_u64_rec(&ev.params, &["type", "status", "isOnMic", "audioState"])
                            .or_else(|| find_u64_rec(&ev.data, &["type", "status", "isOnMic", "audioState"]))
                            .map(|t| t == 1);
                        if let Some(m) = peer_muted {
                            core.emit(
                                "call-peer-mute",
                                json!({"call_id": call_id, "muted": m}),
                            );
                        }
                    } else if matches!(ev.act.as_str(), "onoff_camera" | "mute_video") {
                        // `type == 0` là đối phương tắt camera; `type != 0` là bật camera.
                        let peer_cam_on = find_u64_rec(&ev.params, &["type", "status", "isOnCam", "videoState"])
                            .or_else(|| find_u64_rec(&ev.data, &["type", "status", "isOnCam", "videoState"]))
                            .map(|t| t != 0);
                        if let Some(on) = peer_cam_on {
                            peer_video_expected.store(on, Ordering::Relaxed);
                            if on && !video_active.load(Ordering::Relaxed) {
                                video_active.store(true, Ordering::Relaxed);
                                transport.send_pli();
                                emit(&core, json!({
                                    "state": "connected",
                                    "call_id": call_id,
                                    "peer_uid": peer,
                                    "video": true,
                                    "muted": is_muted,
                                    "cam_on": cam_on,
                                    "speaker_off": speaker_off,
                                }));
                            }
                            core.emit(
                                "call-peer-cam",
                                json!({"call_id": call_id, "on": on, "cam_on": on}),
                            );
                        }
                    } else if ev.act == "share_screen" {
                        let sharing = find_u64_rec(&ev.params, &["status", "type", "state"])
                            .or_else(|| find_u64_rec(&ev.data, &["status", "type", "state"]))
                            .map(|t| t != 0)
                            .unwrap_or(true);
                        log(
                            &core,
                            format!("peer share_screen status={sharing} params={}", ev.params),
                        );
                        peer_video_expected.store(sharing, Ordering::Relaxed);
                        reset_video_asm.store(true, Ordering::Relaxed);
                        if sharing {
                            if !video_active.load(Ordering::Relaxed) {
                                video_active.store(true, Ordering::Relaxed);
                                emit(&core, json!({
                                    "state": "connected",
                                    "call_id": call_id,
                                    "peer_uid": peer,
                                    "video": true,
                                    "muted": is_muted,
                                    "cam_on": cam_on,
                                    "speaker_off": speaker_off,
                                }));
                            }
                            transport.send_pli();
                            core.emit(
                                "call-peer-cam",
                                json!({"call_id": call_id, "on": true, "cam_on": true, "screen_share": true}),
                            );
                        } else {
                            // Đối phương dừng chia sẻ màn hình (có thể chuyển lại về camera hoặc tắt hình):
                            // xin keyframe mới để chuyển luồng mượt không bị đơ khung cuối.
                            transport.send_pli();
                        }
                    } else if matches!(
                        ev.act.as_str(),
                        "requestaudio2video"
                            | "audio2video"
                            | "req_audio2video"
                            | "accept_audio2video"
                            | "resp_audio2video"
                            | "switch_video"
                            | "change_call_type"
                    ) {
                        let is_request = matches!(
                            ev.act.as_str(),
                            "requestaudio2video"
                                | "req_audio2video"
                                | "audio2video"
                                | "switch_video"
                                | "change_call_type"
                        );
                        log(&core, format!("peer audio2video act={} params={}", ev.act, ev.params));
                        if is_request {
                            // Điện thoại/Zalo bấm "chuyển sang video" giữa cuộc
                            // gọi thoại: PHẢI trả lời accept (status=1) ngay,
                            // nếu không peer hết chờ và báo "phiên bản Zalo
                            // chưa hỗ trợ". Camera mình KHÔNG tự bật — người
                            // dùng bấm nút camera khi muốn (Cmd::Camera tự gửi
                            // requestaudio2video của mình).
                            send_request_audio2video(&core, &sig, &ctx, &snap, &peer, call_id, 1).await;
                        }
                        video_active.store(true, Ordering::Relaxed);
                        peer_video_expected.store(true, Ordering::Relaxed);
                        transport.send_pli();
                        emit(&core, json!({
                            "state": "connected",
                            "call_id": call_id,
                            "peer_uid": peer,
                            "video": true,
                            "muted": is_muted,
                            "cam_on": cam_on,
                            "speaker_off": speaker_off,
                        }));
                        core.emit(
                            "call-peer-cam",
                            json!({"call_id": call_id, "on": true, "cam_on": true}),
                        );
                    } else {
                        log(&core, format!("ws active-call other act={} params={}", ev.act, ev.params));
                    }
                }
            }
        }
    }

    stop.store(true, Ordering::Relaxed);
    if let Some(cs) = cam_stop.take() {
        cs.store(true, Ordering::Relaxed);
    }
    if let Some(ss) = screen_stop.take() {
        ss.store(true, Ordering::Relaxed);
    }
    if let Some(p) = screen_portal.take() {
        p.close().await;
    }
    call_video::clear_live_frames_prefix("1v1-");
    transport.send_bye();
    let _ = relay.send_end_call(call_id as u32);
    audio.stop();
    let secs = started.elapsed().as_secs() as i64;
    log(
        &core,
        format!(
            "kết thúc cuộc gọi {call_id} sau {secs}s (sent={} recv={})",
            sent.load(Ordering::Relaxed),
            recvd.load(Ordering::Relaxed)
        ),
    );
    end_call_dur(
        &sig,
        &ctx,
        &snap,
        call_id,
        &peer,
        &short_peer,
        secs,
        if is_caller { 1 } else { 0 },
    )
    .await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_short_uid_handles_string_and_nested_params() {
        let v1 = json!({ "uidTo": "100589984" });
        assert_eq!(extract_short_uid_recursive(&v1, &["uidTo", "receiverId"]), 100589984);

        let v2 = json!({ "params": "{\"receiverId\":\"200456789\"}" });
        assert_eq!(extract_short_uid_recursive(&v2, &["uidTo", "receiverId"]), 200456789);

        let v3 = json!({ "params": { "calleeId": 300111222u64 } });
        assert_eq!(extract_short_uid_recursive(&v3, &["uidTo", "receiverId", "calleeId"]), 300111222);

        // Long 19-digit UID must NOT truncate into a bogus u32 short UID
        let v4 = json!({ "uidTo": "1000000000000000002" });
        assert_eq!(extract_short_uid_recursive(&v4, &["uidTo"]), 0);
    }

    #[test]
    fn answer_response_unwrapped_data_defaults_to_ok() {
        assert_eq!(answer_response_error_code(&json!({})), 0);
        assert_eq!(answer_response_error_code(&json!({"status": 0})), 0);
        assert_eq!(answer_response_error_code(&json!({"error_code": 0})), 0);
        assert_eq!(answer_response_error_code(&json!({"error_code": 112})), 112);
    }

    #[test]
    fn extend_data_disables_hevc_and_sets_call_type() {
        let ext = extend_data(&[], "192.168.1.5", 45000, None, true);
        let v: Value = serde_json::from_str(&ext).expect("valid json");
        assert_eq!(v["callType"], 1);
        assert_eq!(v["supportHevcDecode"], 0);
        assert_eq!(v["negoVidQual"], 1);
    }

    #[test]
    fn collect_relays_and_p2p_unwrap_nested_json_strings_and_pipe_ports() {
        let params = json!({
            "rtpSerIp": "203.0.113.7:4200",
            "extraData": "{\"extendData\":\"{\\\"callType\\\":1,\\\"serverAddr\\\":[{\\\"rtp\\\":\\\"198.51.100.1|4200\\\"}],\\\"p2p\\\":[{\\\"ip\\\":\\\"192.168.1.25\\\",\\\"port\\\":51234}]}\"}"
        });
        let relays = collect_relays(&params);
        assert_eq!(
            relays.first().map(|a| a.to_string()).as_deref(),
            Some("203.0.113.7:4200")
        );
        assert!(relays.iter().any(|a| a.to_string() == "198.51.100.1:4200"));
        let nested_only = json!({
            "extendData": "{\"serverAddr\":[{\"rtp\":\"198.51.100.1|4200\"}],\"rtpAddress\":\"203.0.113.7:4200\",\"p2p\":[{\"ip\":\"192.168.1.25\",\"port\":\"51234\"}]}"
        });
        let r2 = collect_relays(&nested_only);
        assert_eq!(r2[0].to_string(), "198.51.100.1:4200");
        assert_eq!(r2[1].to_string(), "203.0.113.7:4200");
        let p2p = collect_p2p_candidates(&params);
        assert_eq!(p2p.len(), 1);
        assert_eq!(p2p[0].to_string(), "192.168.1.25:51234");
        assert!(event_is_video(&params));
    }

    #[tokio::test]
    async fn set_screen_share_rejects_when_no_call_or_pending_portal() {
        let dir = std::env::temp_dir().join(format!(
            "zalo-app-call-ss-test-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let (tx, _rx) = mpsc::unbounded_channel();
        let core = Arc::new(AppCore::new(dir.clone(), tx).expect("AppCore::new"));

        let err_idle = set_screen_share(&core, true).await.expect_err("không có cuộc gọi phải Err");
        assert!(err_idle.contains("cuộc gọi"));

        let err_stop = set_screen_share(&core, false).await.expect_err("tắt khi idle phải Err");
        assert!(err_stop.contains("cuộc gọi"));

        let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel();
        {
            let mut cur = core.call.current.lock().unwrap();
            *cur = Some(ActiveCall {
                call_id: 4242,
                peer_uid: "u1".into(),
                cmd: cmd_tx,
                muted: Arc::new(AtomicBool::new(false)),
            });
        }
        core.call.screen_share_pending.store(true, Ordering::SeqCst);
        let err_pending = set_screen_share(&core, true)
            .await
            .expect_err("đang mở portal phải chặn trùng");
        assert!(err_pending.contains("hộp chọn"));
        core.call.screen_share_pending.store(false, Ordering::SeqCst);

        let ok_stop = set_screen_share(&core, false).await.expect("stop khi có call phải Ok");
        assert_eq!(ok_stop["sharing_screen"], false);
        assert!(matches!(cmd_rx.try_recv(), Ok(Cmd::ScreenShareStop)));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
