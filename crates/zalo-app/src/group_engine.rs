//! Bộ điều phối cuộc gọi nhóm đa luồng (Zavi SFU).
//!
//! - Đổ chuông: WS `group_request` → `GroupRing`.
//! - Nghe máy: gửi `12436 answer`, dựng `GroupCall`, mở media (GroupAudioEngine +
//!   video đa-SSRC), ping `12097` định kỳ.
//! - Gọi đi: `12433 requestcall` với danh sách uid dài, rồi vào phòng.
//! - Rời: `12438 endcall` + `12446 finish`; roster cập nhật qua
//!   `group_broadcast`/`group_add_user`/`group_answer`/`group_end_call`.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::sync::mpsc;

use zalo_core::call::events::parse_voip_events;
use zalo_core::call::signalling::Signalling;
use zalo_core::context::{Context, PC_API_TYPE, PC_API_VERSION};

use crate::call_video;
use crate::core::AppCore;
use crate::group_call::{
    GroupCall, GroupMember, GroupRing, ACTIVE_MEDIA_CALL_STATE, IN_ROOM_CALL_STATE,
};
use crate::group_media::{GroupMediaConfig, GroupMediaRunner, GroupVideoFrame, MediaEvent};

#[derive(Default)]
struct Inner {
    ring: Option<GroupRing>,
    call: Option<GroupCall>,
    media: Option<GroupMediaRunner>,
    muted: bool,
    speaker_off: bool,
    cam_on: bool,
    sharing_screen: bool,
    screen_share_pending: bool,
    cam_before_screen: bool,
    cam_capture_started: bool,
    cam_stop: Option<Arc<AtomicBool>>,
    screen_stop: Option<Arc<AtomicBool>>,
    screen_portal: Option<crate::screen_portal::PortalCastSession>,
    /// Cờ dừng vòng đời cuộc gọi cho luồng camera preview mở sớm (từ pha `calling` sang `connected`).
    call_stop: Option<Arc<AtomicBool>>,
    /// Kênh đẩy H.264 từ camera vào `GroupMediaRunner` (None lúc `calling`, gắn ngay khi SFU ready).
    video_sink: Arc<Mutex<Option<std::sync::mpsc::SyncSender<(Vec<u8>, bool, Option<u64>)>>>>,
    /// Kênh kích hoạt `12098 broadcast` chào lại (ngay + sau 2s) khi có thành viên mới nghe máy.
    greet_tx: Option<mpsc::UnboundedSender<()>>,
    started_ms: i64,
    phase: String,
    error: Option<String>,
    gen: u64,
}

#[derive(Default)]
pub struct GroupManager {
    inner: Mutex<Inner>,
    gen: AtomicU64,
}

impl GroupManager {
    fn lock(&self) -> Result<std::sync::MutexGuard<'_, Inner>, String> {
        self.inner.lock().map_err(|e| format!("group lock: {e}"))
    }

    fn next_gen(&self) -> u64 {
        self.gen.fetch_add(1, Ordering::SeqCst) + 1
    }

    fn current_gen(&self) -> u64 {
        self.gen.load(Ordering::SeqCst)
    }

    pub fn active(&self) -> bool {
        self.lock()
            .map(|s| s.call.is_some() || s.ring.is_some())
            .unwrap_or(false)
    }

    pub fn snapshot(&self) -> Option<Value> {
        let st = self.lock().ok()?;
        if let Some(call) = st.call.as_ref() {
            return Some(json!({
                "state": if st.phase.is_empty() { "connected" } else { st.phase.as_str() },
                "call_id": call.ring.call_id,
                "conv_id": call.ring.effective_group_id(),
                "group_id": call.ring.group_id,
                "host_id": call.ring.host,
                "name": call.ring.name,
                "avatar": call.ring.avatar,
                "video": call.ring.video,
                "muted": st.muted,
                "speaker_off": st.speaker_off,
                "cam_on": st.cam_on,
                "sharing_screen": st.sharing_screen,
                "started_ms": st.started_ms,
                "self_id": call.ring.receiver,
                "members": call.ui_members(),
                "has_media": st.media.is_some(),
                "error": st.error,
            }));
        }
        let ring = st.ring.as_ref()?;
        let state = if st.phase.is_empty() { "incoming" } else { st.phase.as_str() };
        let me = ring.receiver.as_str();
        let cam_on = if state == "calling" { st.cam_on } else { ring.video };
        let members: Vec<Value> = ring
            .partners
            .iter()
            .map(|m| {
                let mut v = m.ui_json();
                if !me.is_empty() && m.id == me {
                    v["self"] = json!(true);
                    if state == "calling" {
                        v["video"] = json!(cam_on);
                        v["muted"] = json!(st.muted);
                    }
                }
                v
            })
            .collect();
        Some(json!({
            "state": state,
            "count": ring.members,
            "call_id": ring.call_id,
            "conv_id": ring.effective_group_id(),
            "group_id": ring.group_id,
            "host_id": ring.host,
            "name": ring.name,
            "avatar": ring.avatar,
            "video": ring.video,
            "muted": st.muted,
            "speaker_off": st.speaker_off,
            "cam_on": cam_on,
            "sharing_screen": st.sharing_screen,
            "started_ms": st.started_ms,
            "self_id": ring.receiver,
            "members": members,
            "subtitle": ring.subtitle(),
            "error": st.error,
        }))
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn emit(core: &AppCore) {
    if let Some(v) = core.group.snapshot() {
        core.emit("group-call-state", v);
    }
}

fn emit_ended(core: &AppCore, call_id: &str, conv_id: &str) {
    core.emit(
        "group-call-ended",
        json!({"call_id": call_id, "conv_id": conv_id, "group_id": conv_id}),
    );
}

/// Lưu và phát ngay badge lịch sử cuộc gọi nhóm (`recommened.groupcall`) vào DB + UI
/// ngay khi cuộc gọi kết thúc/huỷ. Zalo server không đẩy `recommened.groupcall` realtime
/// qua WS PC nên không ghi lạc quan sẽ khiến khung chat trống badge sau khi gác máy;
/// nếu server đồng bộ lại sau đó, `Db::cache_message` sẽ tự gộp theo `(thread_id, callId)`.
fn record_group_call_badge(
    core: &AppCore,
    ring: &GroupRing,
    duration_secs: u64,
    fallback_dir: &str,
) {
    let thread_id = ring.effective_group_id().trim();
    let call_id = ring.call_id.trim();
    if thread_id.is_empty() || call_id.is_empty() {
        return;
    }
    let direction = if !ring.host.is_empty() && !ring.receiver.is_empty() {
        if ring.host == ring.receiver {
            "me"
        } else {
            "them"
        }
    } else {
        fallback_dir
    };
    let sender = if direction == "me" {
        ""
    } else {
        ring.host_name.as_str()
    };
    let label = if ring.video {
        "Cuộc gọi video nhóm"
    } else {
        "Cuộc gọi nhóm"
    };
    let call_id_v = call_id
        .parse::<u64>()
        .map(Value::from)
        .unwrap_or_else(|_| Value::String(call_id.to_string()));
    let group_id_v = ring
        .group_id
        .trim()
        .parse::<u64>()
        .map(Value::from)
        .unwrap_or_else(|_| Value::String(ring.group_id.clone()));
    let host_id_v = ring
        .host
        .trim()
        .parse::<u64>()
        .map(Value::from)
        .unwrap_or_else(|_| Value::String(ring.host.clone()));
    let params = json!({
        "callId": call_id_v,
        "groupId": group_id_v,
        "hostId": host_id_v,
        "type": if ring.video { 1 } else { 0 },
        "duration": duration_secs,
        "isEnableCallback": 1,
    })
    .to_string();
    let content = json!({
        "action": "recommened.groupcall",
        "title": "sendGroupCallMessage",
        "description": label,
        "params": params,
    })
    .to_string();
    let ts = now_ms();
    let cli_id = format!("grpcall-{call_id}");
    let inserted = core.db.cache_message(
        thread_id,
        direction,
        sender,
        label,
        ts,
        None,
        Some(&cli_id),
        "chat.recommended",
        &content,
    );
    if inserted {
        core.db.update_conversation_last(
            thread_id,
            "group",
            label,
            "chat.recommended",
            ts,
            "",
            &cli_id,
        );
        core.emit(
            "chat-event",
            json!({
                "type": "message",
                "thread_id": thread_id,
                "from": direction,
                "sender": sender,
                "text": label,
                "msg_type": "chat.recommended",
                "content": content,
                "msgId": "",
                "cliMsgId": cli_id,
                "ts": ts,
            }),
        );
    }
}

/// Log chẩn đoán nhóm (không ghi tên/avatar/session/khoá).
fn glog(core: &AppCore, msg: impl AsRef<str>) {
    use std::io::Write;
    let line = format!("[{}] {}\n", now_ms() % 1_000_000, msg.as_ref());
    eprint!("[group] {line}");
    let _ = std::fs::create_dir_all(&core.data_dir);
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(core.data_dir.join("group.log"))
    {
        let _ = f.write_all(line.as_bytes());
    }
}

// ---------------------------------------------------------------------------
// Sự kiện WS
// ---------------------------------------------------------------------------

pub fn handle_ws_event(core: &AppCore, v: &Value) {
    for ev in parse_voip_events(v) {
        if ev.act.starts_with("group_") {
            glog(core, format!("ws act={} call={:?}", ev.act, ev.call_id));
        }
        match ev.act.as_str() {
            "group_request" => on_group_request(core, &ev.data),
            "group_cancel" | "group_end_call" | "group_endcall" | "group_finish" | "group_end" => {
                on_group_end(core, &ev.data, ev.act.as_str())
            }
            "group_add_user" | "group_adduser" | "group_add_member" => {
                if let Ok(mut st) = core.group.lock() {
                    let changed = st
                        .call
                        .as_mut()
                        .map(|g| g.apply_roster_event(&ev.data))
                        .unwrap_or(false);
                    if changed {
                        sync_media_roster(&st);
                    }
                    drop(st);
                    if changed {
                        emit(core);
                    }
                }
            }
            "group_answer" => {
                if let Ok(mut st) = core.group.lock() {
                    if st
                        .ring
                        .as_ref()
                        .map(|r| r.answered_elsewhere(&ev.data))
                        .unwrap_or(false)
                    {
                        st.ring = None;
                        st.phase = "incoming-ended".into();
                    }
                    let changed = st
                        .call
                        .as_mut()
                        .map(|g| g.apply_member_answer(&ev.data))
                        .unwrap_or(false);
                    if changed {
                        sync_media_roster(&st);
                    }
                    // Đối chiếu ZWC `greet()`: thành viên mới nghe máy chưa biết trạng thái
                    // mic/camera (`videoState=0`) của ta → gửi `12098 broadcast` ngay và lặp lại sau 2s.
                    if st.call.is_some() {
                        if let Some(tx) = st.greet_tx.as_ref() {
                            let _ = tx.send(());
                        }
                    }
                    drop(st);
                    emit(core);
                }
            }
            "group_broadcast" => {
                if let Ok(mut st) = core.group.lock() {
                    let changed = st
                        .call
                        .as_mut()
                        .map(|g| g.apply_broadcast(&ev.data))
                        .unwrap_or(false);
                    if changed {
                        sync_media_roster(&st);
                    }
                    drop(st);
                    if changed {
                        emit(core);
                    }
                }
            }
            _ => {}
        }
    }
}

fn on_group_request(core: &AppCore, data: &Value) {
    if core.call.call_id().is_some() {
        glog(core, "ring bỏ qua: đang gọi 1-1");
        return;
    }
    let Some(mut ring) = GroupRing::from_event(data) else {
        glog(core, "ring bỏ qua: thiếu id");
        return;
    };
    glog(core, format!("RING call={} group={} members={} video={}", ring.call_id, ring.group_id, ring.members, ring.video));
    let mut st = match core.group.lock() {
        Ok(s) => s,
        Err(_) => return,
    };
    if st.call.is_some() {
        return;
    }
    if ring.receiver.is_empty() {
        if let Some(uid) = cached_short_uid(core) {
            ring.receiver = uid.to_string();
            ring.media.my_ssrc = uid;
        }
    }
    remember_group_map(core, &ring.group_id, &ring.group_noise_id);
    if st.ring.as_ref().map(|r| r.call_id.as_str()) == Some(ring.call_id.as_str()) {
        st.ring = Some(ring);
    } else {
        st.cam_on = ring.video;
        st.muted = false;
        st.speaker_off = false;
        st.sharing_screen = false;
        st.ring = Some(ring);
        st.phase = "incoming".into();
        st.error = None;
    }
    drop(st);
    emit(core);
}

fn on_group_end(core: &AppCore, data: &Value, act: &str) {
    let mut st = match core.group.lock() {
        Ok(s) => s,
        Err(_) => return,
    };
    // Một thành viên rời phòng (không phải chủ phòng): chỉ cập nhật roster.
    if matches!(act, "group_end_call" | "group_endcall") {
        let from = data
            .get("fromId")
            .or_else(|| data.get("userId"))
            .map(|v| match v {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            })
            .unwrap_or_default();
        if let Some(call) = st.call.as_mut() {
            if call.is_ended_by(data) && !from.is_empty() && from != call.ring.host {
                let changed = call.apply_member_left(data);
                if changed {
                    sync_media_roster(&st);
                }
                drop(st);
                if changed {
                    emit(core);
                }
                return;
            }
        }
    }
    let mut ended: Option<(String, String)> = None;
    let mut badge: Option<(GroupRing, u64, &'static str)> = None;
    if let Some(r) = st.ring.as_ref() {
        if r.matches_cancel(data) {
            ended = Some((r.call_id.clone(), r.effective_group_id().to_string()));
            badge = Some((r.clone(), 0, "them"));
            stop_media(&mut st);
            st.ring = None;
            st.phase = "incoming-ended".into();
        }
    }
    if let Some(g) = st.call.as_ref() {
        if g.is_ended_by(data) {
            let duration = if st.started_ms > 0 {
                (now_ms() - st.started_ms).max(0) as u64 / 1000
            } else {
                0
            };
            ended = Some((g.ring.call_id.clone(), g.ring.effective_group_id().to_string()));
            badge = Some((g.ring.clone(), duration, "them"));
            st.phase = "ended".into();
            stop_media(&mut st);
            st.call = None;
        }
    }
    drop(st);
    if let Some((ring, duration, dir)) = badge {
        record_group_call_badge(core, &ring, duration, dir);
    }
    if let Some((id, conv_id)) = ended {
        emit_ended(core, &id, &conv_id);
    } else {
        emit(core);
    }
}

fn stop_media(st: &mut Inner) {
    st.cam_capture_started = false;
    st.sharing_screen = false;
    st.screen_share_pending = false;
    st.cam_before_screen = false;
    st.greet_tx = None;
    if let Some(cs) = st.cam_stop.take() {
        cs.store(true, Ordering::Relaxed);
    }
    if let Some(ss) = st.screen_stop.take() {
        ss.store(true, Ordering::Relaxed);
    }
    if let Some(portal) = st.screen_portal.take() {
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            rt.spawn(async move {
                portal.close().await;
            });
        }
    }
    if let Some(cs) = st.call_stop.take() {
        cs.store(true, Ordering::Relaxed);
    }
    if let Ok(mut sink) = st.video_sink.lock() {
        *sink = None;
    }
    call_video::clear_live_frames_prefix("grp-");
    if let Some(mut m) = st.media.take() {
        m.stop();
    }
}

/// Dừng luồng chia sẻ màn hình đang hoạt động trong `Inner` (trả payload `12044` tắt chia sẻ +
/// phiên portal cần đóng ngoài lock) để đảm bảo webcam và chia sẻ màn hình không bao giờ cùng
/// đẩy H.264 vào `video_sink`.
fn stop_screen_share_in_state(
    st: &mut Inner,
) -> (Option<Value>, Option<crate::screen_portal::PortalCastSession>) {
    let was_sharing = st.sharing_screen;
    let had_any = was_sharing || st.screen_stop.is_some() || st.screen_portal.is_some();
    st.sharing_screen = false;
    st.cam_before_screen = false;
    if let Some(ss) = st.screen_stop.take() {
        ss.store(true, Ordering::Relaxed);
    }
    let old_portal = st.screen_portal.take();
    let ss_payload = if had_any && was_sharing {
        st.call
            .as_ref()
            .map(|gc| gc.ring.sharescreen_payload(false))
    } else {
        None
    };
    (ss_payload, old_portal)
}

/// Đồng bộ roster UID ngắn đang ở trong phòng xuống SFU (`0x0d` subscription) ngay khi đổi.
fn sync_media_roster(st: &Inner) {
    let (Some(media), Some(call)) = (st.media.as_ref(), st.call.as_ref()) else {
        return;
    };
    let uids: Vec<u32> = call
        .members
        .iter()
        .filter(|m| !matches!(m.call_state, Some(0) | Some(4)))
        .filter_map(|m| m.id.parse::<u32>().ok())
        .filter(|&u| u != 0)
        .collect();
    media.set_group_members(&uids);
}

/// Lưu ánh xạ `groupId (9 số) ↔ groupNoiseId (18 số)` vào SQLite settings để hỗ trợ rejoin.
fn remember_group_map(core: &AppCore, group_id: &str, noise_id: &str) {
    let g = group_id.trim();
    let n = noise_id.trim();
    if g.is_empty() || n.is_empty() || g == n {
        return;
    }
    let mut map: serde_json::Map<String, Value> = core
        .db
        .setting("group_call_map")
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    let mut dirty = false;
    if map.get(g).and_then(Value::as_str) != Some(n) {
        map.insert(g.to_string(), Value::String(n.to_string()));
        dirty = true;
    }
    if map.get(n).and_then(Value::as_str) != Some(g) {
        map.insert(n.to_string(), Value::String(g.to_string()));
        dirty = true;
    }
    if dirty {
        if let Ok(s) = serde_json::to_string(&Value::Object(map)) {
            core.db.set_setting("group_call_map", &s);
        }
    }
}

/// Trích UID ngắn (6..=10 chữ số) từ phản hồi `12433` (`toId`, `noise`, lồng trong `data`/`params`).
fn collect_short_uids_from_response(data: &Value) -> Vec<String> {
    fn from_obj(obj: &Value, out: &mut Vec<String>) {
        if let Some(arr) = obj.get("toId").and_then(Value::as_array) {
            for v in arr {
                let s = match v {
                    Value::String(s) => s.trim().to_string(),
                    Value::Number(n) => n.to_string(),
                    _ => continue,
                };
                if (6..=10).contains(&s.len()) && !out.contains(&s) {
                    out.push(s);
                }
            }
        }
        if let Some(map) = obj.get("noise").and_then(Value::as_object) {
            for v in map.values() {
                let s = match v {
                    Value::String(s) => s.trim().to_string(),
                    Value::Number(n) => n.to_string(),
                    _ => continue,
                };
                if (6..=10).contains(&s.len()) && !out.contains(&s) {
                    out.push(s);
                }
            }
        }
    }
    let mut out = Vec::new();
    for root in [Some(data), data.get("data"), data.get("params")] {
        let Some(v) = root else { continue };
        let obj = match v {
            Value::String(s) => serde_json::from_str::<Value>(s.trim()).unwrap_or(Value::Null),
            other => other.clone(),
        };
        if !obj.is_object() {
            continue;
        }
        from_obj(&obj, &mut out);
        for nested in ["params", "data"] {
            if let Some(inner) = obj.get(nested) {
                let inner_obj = match inner {
                    Value::String(s) => {
                        serde_json::from_str::<Value>(s.trim()).unwrap_or(Value::Null)
                    }
                    other => other.clone(),
                };
                if inner_obj.is_object() {
                    from_obj(&inner_obj, &mut out);
                }
            }
        }
    }
    out
}

fn find_u64_nested(v: &Value, keys: &[&str]) -> Option<u64> {
    for root in [Some(v), v.get("data"), v.get("params")] {
        let Some(x) = root else { continue };
        let obj = match x {
            Value::String(s) => serde_json::from_str::<Value>(s.trim()).unwrap_or(Value::Null),
            other => other.clone(),
        };
        if let Some(n) = top_u64(&obj, keys) {
            return Some(n);
        }
        for nested in ["params", "data"] {
            if let Some(inner) = obj.get(nested) {
                let inner_obj = match inner {
                    Value::String(s) => {
                        serde_json::from_str::<Value>(s.trim()).unwrap_or(Value::Null)
                    }
                    other => other.clone(),
                };
                if let Some(n) = top_u64(&inner_obj, keys) {
                    return Some(n);
                }
            }
        }
    }
    None
}

/// Chuẩn hoá tên trường HTTP của các endpoint nhóm (`12097`/`12098`/`12043`/`12044`):
/// Giao thức HTTP nhóm dùng khoá chữ thường `callstate`/`audiostate`/`videostate`.
fn normalize_group_http_payload(op: u32, payload: &Value) -> Value {
    if !matches!(op, 12097 | 12098 | 12043 | 12044) {
        return payload.clone();
    }
    let mut out = payload.clone();
    if let Some(obj) = out.as_object_mut() {
        for (camel, lower) in [
            ("callState", "callstate"),
            ("audioState", "audiostate"),
            ("videoState", "videostate"),
        ] {
            if let Some(val) = obj.remove(camel) {
                obj.entry(lower.to_string()).or_insert(val);
            }
        }
    }
    out
}


fn top_u64(v: &Value, keys: &[&str]) -> Option<u64> {
    for k in keys {
        if let Some(x) = v.get(*k) {
            if let Some(n) = x.as_u64() {
                return Some(n);
            }
            if let Some(n) = x.as_str().and_then(|s| s.parse::<u64>().ok()) {
                return Some(n);
            }
        }
    }
    None
}

fn group_failed(data: &Value, allow_status_5: bool) -> bool {
    if data.get("__error").is_some() {
        return true;
    }
    for root in [Some(data), data.get("data"), data.get("params")] {
        let Some(v) = root else { continue };
        let obj = match v {
            Value::String(s) => serde_json::from_str::<Value>(s).unwrap_or(Value::Null),
            other => other.clone(),
        };
        if !obj.is_object() {
            continue;
        }
        if let Some(err) = top_u64(&obj, &["error_code", "errorCode", "error"]) {
            if err != 0 {
                return true;
            }
        }
        if let Some(st) = top_u64(&obj, &["status"]) {
            if st != 0 && !(allow_status_5 && st == 5) {
                return true;
            }
        }
    }
    false
}


/// `12433` trả `noise: {uid dài: uid ngắn}`; đổi roster sang uid ngắn để media/ping dùng.
fn remap_partners_to_short(ring: &mut GroupRing) {
    if ring.noise_map.is_empty() {
        return;
    }
    let map: HashMap<String, String> = ring.noise_map.iter().cloned().collect();
    for m in ring.partners.iter_mut() {
        if let Some(short) = map.get(&m.id) {
            m.id = short.clone();
        }
    }
    ring.partner_ids = ring
        .partners
        .iter()
        .map(|m| m.id.clone())
        .filter(|id| !id.is_empty())
        .collect();
}

fn clear_pending(core: &AppCore, err: &str) {
    if let Ok(mut st) = core.group.lock() {
        stop_media(&mut st);
        st.ring = None;
        st.phase = "ended".into();
        st.error = Some(err.to_string());
    }
    emit(core);
}

// ---------------------------------------------------------------------------
// Bắt đầu / nghe / kết thúc
// ---------------------------------------------------------------------------

fn cached_short_uid(core: &AppCore) -> Option<u32> {
    core.db
        .setting("short_uid")
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|v| *v != 0)
        .map(|v| v as u32)
}

async fn own_short_uid(core: &Arc<AppCore>) -> u32 {
    crate::call_engine::resolve_own_short_uid(core).await
}

async fn group_http(core: &AppCore, op: u32, payload: &Value) -> Result<Value, String> {
    let path = match op {
        12043 => "/api/voicecall/group/join",
        12044 => "/api/voicecall/group/sharescreen",
        12097 => "/api/voicecall/group/ping",
        12098 => "/api/voicecall/group/broadcast",
        12433 => "/api/voicecall/group/requestcall",
        12434 => "/api/voicecall/group/request",
        12435 => "/api/voicecall/group/adduser",
        12436 => "/api/voicecall/group/answer",
        12437 => "/api/voicecall/group/cancel",
        12438 => "/api/voicecall/group/endcall",
        12439 => "/api/voicecall/group/ringring",
        12445 => "/api/voicecall/group/state",
        12446 => "/api/voicecall/group/finish",
        12447 => "/api/voicecall/group/notify",
        _ => return Err(format!("opcode nhóm không hỗ trợ: {op}")),
    };
    let wire_payload = normalize_group_http_payload(op, payload);
    let parts = core.session_parts()?;
    let mut ctx: Context = parts.ctx;
    ctx.api_type = PC_API_TYPE;
    ctx.api_version = PC_API_VERSION;
    let sig = Signalling::new(&core.service_map_value()).map_err(|e| e.to_string())?;
    zalo_core::api::pc_get_with_cookies(
        &ctx,
        &parts.secret,
        &sig.host,
        path,
        &wire_payload,
        Some(&parts.cookies),
    )
    .await
    .map_err(|e| e.to_string())
}

/// Bắt đầu cuộc gọi nhóm đi.
pub async fn start(
    core: &Arc<AppCore>,
    conv_id: &str,
    name: &str,
    avatar: &str,
    video: bool,
    members: &[(String, String, String)],
) -> Result<Value, String> {
    zalo_core::proxy::check_calls_allowed()?;
    glog(
        core,
        format!(
            "START_ENTRY conv={} video={} raw_members={}",
            conv_id.trim(),
            video,
            members.len()
        ),
    );
    if core.group.active() || core.call.call_id().is_some() {
        glog(core, "START_ABORT đang có cuộc gọi khác");
        return Err("đang có cuộc gọi".into());
    }
    let own = own_short_uid(core).await;
    let own_short_str = own.to_string();
    let own_long_str = core
        .session_parts()
        .ok()
        .and_then(|p| p.ctx.uid)
        .unwrap_or_default();
    let group_id_str = conv_id.trim().trim_start_matches('g');
    // callId theo chuẩn client thật (web/call-ui.js): 1_000_000_000..=0x7fffffff.
    // callId nhỏ kiểu now_ms%90M từng bị server trả `err=114` → thành viên không đổ chuông.
    let span = (0x7fffffffu64).saturating_sub(1_000_000_000);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64 ^ (d.as_secs() as u64) << 20)
        .unwrap_or(0);
    let call_id = 1_000_000_000 + nanos % span.max(1);
    let mut seen_ids: Vec<String> = Vec::new();
    let mut invited: Vec<GroupMember> = Vec::new();
    let mut self_profile: Option<(String, String)> = None;
    for (id, n, a) in members {
        let trimmed = id.trim();
        let id_clean = trimmed.strip_suffix("_0").unwrap_or(trimmed);
        if id_clean == own_short_str || (!own_long_str.is_empty() && id_clean == own_long_str) {
            if self_profile.is_none() && !n.trim().is_empty() {
                self_profile = Some((n.clone(), a.clone()));
            }
            continue;
        }
        // `12433`/`12434` yêu cầu Zalo userId dạng số (15–20 chữ số), tuyệt đối không chấp nhận globalId 32 ký tự chữ-số.
        let is_numeric_uid = id_clean.len() >= 6 && id_clean.chars().all(|c| c.is_ascii_digit());
        if id_clean.is_empty()
            || !is_numeric_uid
            || seen_ids.iter().any(|x| x == id_clean)
        {
            continue;
        }
        seen_ids.push(id_clean.to_string());
        invited.push(GroupMember {
            id: id_clean.to_string(),
            name: n.clone(),
            avatar: a.clone(),
            call_state: Some(1),
            audio: Some(1),
            // Thành viên đang đổ chuông chưa gửi hình → wire `videoState = 1` (tắt).
            video: Some(1),
            join_time: None,
        });
    }
    if invited.is_empty() {
        glog(
            core,
            format!(
                "START_ABORT không có thành viên hợp lệ (raw_members={}, own_short={}, own_long_len={})",
                members.len(),
                own,
                own_long_str.len()
            ),
        );
        return Err("Không lấy được thành viên nhóm để mời".into());
    }
    let mut ring = GroupRing::new_outgoing(
        call_id,
        group_id_str.to_string(),
        name.to_string(),
        avatar.to_string(),
        own,
        video,
        invited.clone(),
    );
    if let Some((sn, sa)) = self_profile {
        if let Some(me_m) = ring.partners.iter_mut().find(|m| m.id == ring.receiver) {
            me_m.name = sn;
            me_m.avatar = sa;
        }
    }
    ring.group_noise_id = group_id_str.to_string();
    // UID dài của các thành viên được mời (đã loại bản thân).
    ring.long_partners = seen_ids;

    // Đối chiếu ZWC `group.js`: 12433 luôn gửi `typeRequest: 1`, `data` + `partners` dạng jsonCpp.
    let payload = ring.requestcall_payload_long(1, group_id_str, &ring.long_partners);
    let (gen, early_preview) = {
        let mut st = core.group.lock()?;
        if let Ok(mut sink) = st.video_sink.lock() {
            *sink = None;
        }
        st.ring = Some(ring.clone());
        st.phase = "calling".into();
        st.muted = false;
        st.speaker_off = false;
        st.cam_on = video;
        st.sharing_screen = false;
        st.started_ms = now_ms();
        st.error = None;
        st.gen = core.group.next_gen();
        let preview = if video {
            let call_stop = Arc::new(AtomicBool::new(false));
            let cam_stop = Arc::new(AtomicBool::new(false));
            st.call_stop = Some(call_stop.clone());
            st.cam_stop = Some(cam_stop.clone());
            st.cam_capture_started = true;
            Some((ring.call_id.clone(), st.video_sink.clone(), call_stop, cam_stop))
        } else {
            st.cam_capture_started = false;
            None
        };
        (st.gen, preview)
    };
    emit(core);
    // Mở camera preview `grp-local` ngay lập tức ở pha `calling` (khớp ZWC `openMedia` & gọi 1-1),
    // sau khi SFU `GroupMediaRunner` sẵn sàng sẽ nối thẳng `video_sink` mà không mở lại V4L2.
    if let Some((cid, sink, call_stop, cam_stop)) = early_preview {
        call_video::start_capture_to_with_preview(
            core.clone(),
            cid,
            sink,
            call_stop,
            cam_stop,
            20,
        );
    }
    glog(
        core,
        format!(
            "START group={} video={} invite={} long_partners={}",
            group_id_str,
            video,
            invited.len(),
            ring.long_partners.len()
        ),
    );
    let resp = match group_http(core, 12433, &payload).await {
        Ok(v) => v,
        Err(e) => {
            clear_pending(core, &e);
            return Err(e);
        }
    };
    let ec12433 = resp.get("error_code").and_then(|x| x.as_i64()).unwrap_or(-1);
    let st12433 = find_u64_nested(&resp, &["status"]).unwrap_or(0);
    let emsg12433 = resp
        .get("error_message")
        .and_then(|x| x.as_str())
        .unwrap_or("");
    glog(
        core,
        format!("12433 resp err={ec12433} status={st12433} msg={emsg12433:?}"),
    );
    if group_failed(&resp, false) {
        let err = if !emsg12433.is_empty() {
            format!("Không tạo được cuộc gọi nhóm ({emsg12433})")
        } else {
            format!("Không tạo được cuộc gọi nhóm (err={ec12433}, status={st12433})")
        };
        clear_pending(core, &err);
        return Err(err);
    }
    ring.absorb_signal_response(&resp);
    remember_group_map(core, &ring.group_id, &ring.group_noise_id);
    if let Some(uid) = find_u64_nested(&resp, &["hostCall", "fromId", "hostUid"]) {
        if uid != 0 && uid <= u32::MAX as u64 {
            ring.receiver = uid.to_string();
            ring.host = uid.to_string();
            ring.media.my_ssrc = uid as u32;
            ring.media.host_ssrc = uid as u32;
            core.db.set_setting("short_uid", &uid.to_string());
        }
    }
    glog(
        core,
        format!(
            "12433 parsed call={} group_short={} host={} relays={} sess_len={} rtp={} v6={}",
            ring.call_id,
            ring.group_id,
            ring.host,
            ring.media.servers.len(),
            ring.media.session.len(),
            ring.media.rtp_addr_raw,
            !ring.media.rtp_addr_v6.is_empty(),
        ),
    );
    remap_partners_to_short(&mut ring);
    let shorts = collect_short_uids_from_response(&resp);
    if !shorts.is_empty() {
        let long_by_short: HashMap<String, String> = ring
            .noise_map
            .iter()
            .map(|(l, s)| (s.clone(), l.clone()))
            .collect();
        let known: HashMap<String, GroupMember> = ring
            .partners
            .iter()
            .map(|m| (m.id.clone(), m.clone()))
            .collect();
        ring.partner_ids = shorts.clone();
        let me = ring.receiver.clone();
        ring.partners
            .retain(|m| shorts.iter().any(|s| s == &m.id) || m.id == me);
        for s in &shorts {
            if !ring.partners.iter().any(|m| &m.id == s) {
                let src = long_by_short.get(s).and_then(|l| known.get(l));
                ring.partners.push(GroupMember {
                    id: s.clone(),
                    name: src.map(|m| m.name.clone()).unwrap_or_default(),
                    avatar: src.map(|m| m.avatar.clone()).unwrap_or_default(),
                    call_state: Some(1),
                    audio: Some(1),
                    video: Some(1),
                    join_time: None,
                });
            }
        }
    }
    // Đối chiếu ZWC `group.js`: sau `12433` → vào phòng & khởi tạo SFU media trước,
    // rồi gửi `12434 group/request` 1 lần duy nhất (không kèm `calleeId`, `groupId` là chuỗi 18–19 số).
    let mut partners_long = ring.long_partners.clone();
    if partners_long.is_empty() {
        partners_long = ring.noise_map.iter().map(|(l, _)| l.clone()).collect();
    }
    if partners_long.is_empty() {
        partners_long = ring
            .partner_ids
            .iter()
            .filter(|id| id.len() >= 15)
            .cloned()
            .collect();
    }
    let session_blob = ring.media.session.clone();
    let group_id_log = ring.group_noise_id.clone();
    let mut ring_for_req = ring.clone();
    if core.group.current_gen() != gen {
        return Ok(json!({"cancelled": true}));
    }
    {
        let mut st = core.group.lock()?;
        st.ring = Some(ring.clone());
    }
    enter_call(core, ring, Some(gen)).await;
    if !core.group.active() {
        return Ok(json!({"cancelled": true}));
    }
    // Chờ tối đa 3000ms (thoát ngay khi xong, thường ~100–300ms) để SFU media runner hoàn tất
    // handshake UDP & chọn relay tốt nhất trước khi bắn `12434` (khớp ZWC `prepare`+`start` -> `request`).
    let mut chosen_relay: Option<String> = None;
    for _ in 0..60 {
        let (ready, relay_s) = core
            .group
            .lock()
            .map(|st| {
                let r = st.media.as_ref().and_then(|m| m.relay_addr()).map(|a| a.to_string());
                (st.media.is_some() || st.call.is_none() || st.error.is_some(), r)
            })
            .unwrap_or((true, None));
        if ready {
            chosen_relay = relay_s;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    if !core.group.active() {
        return Ok(json!({"cancelled": true}));
    }
    if let Some(ref addr) = chosen_relay {
        if let Some(idx) = ring_for_req
            .media
            .servers
            .iter()
            .position(|s| s == addr)
        {
            ring_for_req.media.rtp_addr_raw = ring_for_req.media.servers[idx].clone();
            if let Some(rtcp) = ring_for_req.media.rtcp_servers.get(idx) {
                ring_for_req.media.rtcp_addr_raw = rtcp.clone();
            }
        }
    }
    let req_p = ring_for_req.request_call_payload(&partners_long, &session_blob);
    glog(
        core,
        format!(
            "12434 send long_partners={} group_noise_id={} call={} relay={:?}",
            partners_long.len(),
            group_id_log,
            call_id,
            chosen_relay,
        ),
    );
    match group_http(core, 12434, &req_p).await {
        Ok(r) => {
            let ec = r.get("error_code").and_then(|x| x.as_i64()).unwrap_or(0);
            let st = find_u64_nested(&r, &["status"]).unwrap_or(0);
            let msg = r.get("error_message").and_then(|x| x.as_str()).unwrap_or("");
            let to_ids = collect_short_uids_from_response(&r);
            glog(
                core,
                format!(
                    "12434 resp err={ec} status={st} msg={msg:?} to_ids={}",
                    to_ids.len()
                ),
            );
            if !group_failed(&r, false) {
                broadcast_media(core).await;
            }
        }
        Err(e) => {
            glog(core, format!("12434 failed: {e}"));
        }
    }
    Ok(json!({"call_id": call_id}))
}

/// Nghe máy cuộc gọi nhóm đang đổ chuông.
pub async fn accept(core: &Arc<AppCore>, call_id: &str) -> Result<Value, String> {
    zalo_core::proxy::check_calls_allowed()?;
    let (ring, gen) = {
        let mut st = core.group.lock()?;
        let Some(ring) = st.ring.take() else {
            return Err("cuộc gọi nhóm không còn đổ chuông".into());
        };
        if !call_id.is_empty() && ring.call_id != call_id {
            st.ring = Some(ring);
            return Err("call_id không khớp".into());
        }
        st.gen = core.group.next_gen();
        (ring, st.gen)
    };
    let mut ring = ring;
    if ring.receiver.is_empty() {
        let uid = own_short_uid(core).await;
        if uid != 0 {
            ring.receiver = uid.to_string();
            ring.media.my_ssrc = uid;
        }
    }
    glog(core, format!("ACCEPT call={} group={} my_ssrc={}", ring.call_id, ring.group_id, ring.media.my_ssrc));
    for (op, payload) in ring.setup_steps() {
        let resp = match group_http(core, op, &payload).await {
            Ok(v) => v,
            Err(e) => {
                clear_pending(core, &e);
                return Err(e);
            }
        };
        if group_failed(&resp, op == 12043) {
            let err = "Không vào được cuộc gọi nhóm".to_string();
            clear_pending(core, &err);
            return Err(err);
        }
        glog(core, format!("step {op} err={}", resp.get("error_code").and_then(|x| x.as_i64()).unwrap_or(-1)));
        ring.absorb_signal_response(&resp);
        if let Some(uid) = top_u64(&resp, &["hostCall", "fromId", "receiverId"]) {
            if uid != 0 {
                if ring.receiver.is_empty() {
                    ring.receiver = uid.to_string();
                }
                if ring.media.my_ssrc == 0 {
                    ring.media.my_ssrc = uid as u32;
                }
                core.db.set_setting("short_uid", &uid.to_string());
            }
        }
    }
    if core.group.current_gen() != gen {
        return Ok(json!({"cancelled": true}));
    }
    enter_call(core, ring, Some(gen)).await;
    Ok(json!({"ok": true}))
}

async fn enter_call(core: &Arc<AppCore>, ring: GroupRing, expect: Option<u64>) {
    let (gen, mut greet_rx) = {
        let mut st = match core.group.lock() {
            Ok(s) => s,
            Err(_) => return,
        };
        if let Some(g) = expect {
            if st.gen != g {
                return;
            }
        }
        let from_calling = st.phase == "calling";
        st.ring = None;
        if !from_calling {
            st.muted = false;
            st.speaker_off = false;
            st.cam_on = ring.video;
            st.sharing_screen = false;
            st.cam_capture_started = false;
        }
        let muted_now = st.muted;
        let cam_on_now = st.cam_on;
        st.started_ms = now_ms();
        st.phase = "connected".into();
        st.error = None;
        st.gen = core.group.next_gen();
        let mut gc = GroupCall::new(ring.clone(), now_ms() as u64);
        gc.set_self_media_state(muted_now, cam_on_now, IN_ROOM_CALL_STATE);
        let (greet_tx, greet_rx) = mpsc::unbounded_channel::<()>();
        st.greet_tx = Some(greet_tx);
        st.call = Some(gc);
        (st.gen, greet_rx)
    };
    glog(core, format!("ENTER call={} my_ssrc={} relays={} video={}", ring.call_id, ring.media.my_ssrc, ring.media.servers.len(), ring.video));
    emit(core);
    // Task chào lại thành viên mới vào phòng (khớp ZWC `greet()`: bắn 12098 ngay và sau 2 giây).
    let core_greet = core.clone();
    tokio::spawn(async move {
        while greet_rx.recv().await.is_some() {
            while greet_rx.try_recv().is_ok() {}
            if core_greet.group.current_gen() != gen {
                break;
            }
            broadcast_media(&core_greet).await;
            let core_again = core_greet.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs(2)).await;
                if core_again.group.current_gen() == gen {
                    broadcast_media(&core_again).await;
                }
            });
        }
    });
    start_media(core.clone(), ring, gen);
    spawn_ping(core.clone(), gen);
}

fn media_config(ring: &GroupRing) -> Option<GroupMediaConfig> {
    if !ring.media.has_viable_session() || ring.media.my_ssrc == 0 {
        return None;
    }
    let relays: Vec<std::net::SocketAddr> = ring
        .media
        .servers
        .iter()
        .filter_map(|s| parse_relay(s))
        .collect();
    if relays.is_empty() {
        return None;
    }
    Some(GroupMediaConfig {
        relays,
        rtcp_relays: ring
            .media
            .rtcp_servers
            .iter()
            .filter_map(|s| parse_relay(s))
            .collect(),
        session: ring.media.session.clone(),
        srtp_key: ring.media.srtp_key.clone(),
        call_id: ring.media.call_id_u32,
        own_short: ring.media.my_ssrc,
        host_short: ring.media.host_ssrc,
        video: ring.video,
        peers: ring
            .partners
            .iter()
            .filter_map(|m| m.id.parse::<u32>().ok())
            .collect(),
        data_dir: None,
    })
}

fn parse_relay(s: &str) -> Option<std::net::SocketAddr> {
    let t = s.trim().trim_start_matches("udp://");
    t.parse().ok().or_else(|| {
        let (ip, port) = t.split_once('|')?;
        format!("{ip}:{port}").parse().ok()
    })
}

fn start_media(core: Arc<AppCore>, ring: GroupRing, gen: u64) {
    let Some(mut cfg) = media_config(&ring) else {
        glog(&core, format!("MEDIA thiếu relay/session my_ssrc={} relays={} session_len={}", ring.media.my_ssrc, ring.media.servers.len(), ring.media.session.len()));
        if let Ok(mut st) = core.group.lock() {
            st.error = Some("Thiếu relay/session của phòng nhóm".into());
        }
        emit(&core);
        return;
    };
    cfg.data_dir = Some(core.data_dir.clone());
    let call_id = ring.call_id.clone();
    let video_enabled = ring.video;
    let (video_tx, mut video_rx) = mpsc::channel::<GroupVideoFrame>(16);
    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel::<MediaEvent>();
    let core_events = core.clone();
    let rt_handle = tokio::runtime::Handle::try_current().ok();
    std::thread::spawn(move || match GroupMediaRunner::start(cfg, video_tx, ev_tx) {
        Ok(runner) => {
            glog(&core, "MEDIA ready (audio/video runner started)");
            let stop = runner.stop_flag();
            let vsend = runner.video_sender();
            let core2 = core.clone();
            let mut spawn_cap = None;
            if let Ok(mut st) = core.group.lock() {
                if st.gen != gen {
                    return;
                }
                if st.muted {
                    runner.set_muted(true);
                }
                if st.speaker_off {
                    runner.set_speaker_off(true);
                }
                runner.set_camera_on(st.cam_on);
                // Gắn kênh SFU vào `video_sink`: nếu preview `grp-local` đã mở từ pha `calling`,
                // khung H.264 lập tức chảy vào SFU không cần đóng/mở lại camera V4L2.
                if let Ok(mut sink) = st.video_sink.lock() {
                    *sink = Some(vsend);
                }
                if st.cam_on && !st.cam_capture_started {
                    let call_stop = st
                        .call_stop
                        .get_or_insert_with(|| Arc::new(AtomicBool::new(false)))
                        .clone();
                    let cam_stop = Arc::new(AtomicBool::new(false));
                    st.cam_capture_started = true;
                    st.cam_stop = Some(cam_stop.clone());
                    spawn_cap = Some((st.video_sink.clone(), call_stop, cam_stop));
                }
                let muted_now = st.muted;
                let cam_on_now = st.cam_on;
                if let Some(gc) = st.call.as_mut() {
                    gc.set_self_media_state(muted_now, cam_on_now, ACTIVE_MEDIA_CALL_STATE);
                }
                st.media = Some(runner);
                st.error = None;
                sync_media_roster(&st);
            }
            let _ = video_enabled;
            emit(&core2);
            // Gửi 12098 broadcast ngay khi media sẵn sàng để các thành viên thấy callstate=3 & cam/mic thật.
            let core_bc = core2.clone();
            if let Some(handle) = rt_handle {
                handle.spawn(async move {
                    broadcast_media(&core_bc).await;
                });
            }
            // Video nhận: mỗi SSRC một bộ giải mã độ trễ 0-frame (`LiveVideoDecoder` H.264/HEVC) → JPEG kèm (w, h).
            let core3 = core2.clone();
            let cid = call_id.clone();
            let stop_v = stop.clone();
            std::thread::spawn(move || {
                let mut pipes: HashMap<u32, std::sync::mpsc::SyncSender<(Vec<u8>, bool)>> =
                    HashMap::new();
                while let Some(frame) = video_rx.blocking_recv() {
                    if stop_v.load(Ordering::Relaxed) {
                        break;
                    }
                    match frame {
                        GroupVideoFrame::Compressed(f) => {
                            let ssrc = f.ssrc;
                            {
                                static GFRAME_LOG: std::sync::atomic::AtomicU32 =
                                    std::sync::atomic::AtomicU32::new(0);
                                let n = GFRAME_LOG.fetch_add(1, Ordering::Relaxed);
                                if n < 5 {
                                    eprintln!(
                                        "[grp-frame] n={n} ssrc={ssrc} slot=grp-{ssrc} len={} hevc={}",
                                        f.annexb.len(),
                                        f.hevc
                                    );
                                }
                            }
                            if !pipes.contains_key(&ssrc) {
                                if pipes.len() >= 8 {
                                    continue;
                                }
                                if let Some(tx) = call_video::start_video_pipe_ssrc(
                                    core3.clone(),
                                    cid.clone(),
                                    ssrc,
                                    stop_v.clone(),
                                ) {
                                    pipes.insert(ssrc, tx);
                                }
                            }
                            // Đối chiếu ZWC `onMemberVideo`: hễ nhận được frame video thật của SSRC,
                            // giữ thành viên đó ở trạng thái đang trong phòng (`call_state = 3`, `video = 0`)
                            // để không bao giờ bị ping/broadcast báo nhầm làm ẩn ô hình.
                            let promoted = core3
                                .group
                                .lock()
                                .ok()
                                .and_then(|mut st| {
                                    let gc = st.call.as_mut()?;
                                    let ssrc_str = ssrc.to_string();
                                    if ssrc_str == gc.ring.receiver {
                                        return Some(false);
                                    }
                                    if let Some(m) = gc.members.iter_mut().find(|m| m.id == ssrc_str) {
                                        let need = matches!(m.call_state, None | Some(0) | Some(1) | Some(4))
                                            || m.video != Some(0);
                                        if need {
                                            m.call_state = Some(ACTIVE_MEDIA_CALL_STATE);
                                            m.video = Some(0);
                                            return Some(true);
                                        }
                                        return Some(false);
                                    }
                                    gc.members.push(GroupMember {
                                        id: ssrc_str,
                                        name: String::new(),
                                        avatar: String::new(),
                                        call_state: Some(ACTIVE_MEDIA_CALL_STATE),
                                        audio: Some(0),
                                        video: Some(0),
                                        join_time: None,
                                    });
                                    Some(true)
                                })
                                .unwrap_or(false);
                            if promoted {
                                emit(&core3);
                            }
                            if let Some(tx) = pipes.get(&ssrc) {
                                let _ = tx.try_send((f.annexb, f.hevc));
                            }
                        }
                    }
                }
            });
            if let Some((sink, call_stop, cam_stop)) = spawn_cap {
                call_video::start_capture_to_with_preview(core2, call_id, sink, call_stop, cam_stop, 20);
            }
        }
        Err(e) => {
            glog(&core, format!("MEDIA start lỗi: {e}"));
            let core2 = core.clone();
            if let Ok(mut st) = core2.group.lock() {
                if st.gen == gen {
                    st.error = Some(format!("Âm thanh nhóm: {e}"));
                }
            }
            emit(&core2);
        }
    });
    // Sự kiện active speaker / mic level → UI.
    let core4 = core_events;
    tokio::spawn(async move {
        while let Some(ev) = ev_rx.recv().await {
            match ev {
                MediaEvent::GroupSpeaking { ssrc, on } => core4.emit(
                    "group-call-speaking",
                    json!({"ssrc": ssrc, "on": on}),
                ),
                MediaEvent::MicLevel(level) => core4.emit("group-call-level", json!({"level": level})),
                MediaEvent::PeerEnded => {
                    let _ = hangup(&core4).await;
                    break;
                }
                _ => {}
            }
        }
    });
}

fn spawn_ping(core: Arc<AppCore>, gen: u64) {
    tokio::spawn(async move {
        loop {
            let (interval, payload, call_state) = {
                let Ok(st) = core.group.lock() else {
                    return;
                };
                if st.gen != gen {
                    return;
                }
                let Some(call) = st.call.as_ref() else {
                    return;
                };
                let cs = if st.media.is_some() {
                    ACTIVE_MEDIA_CALL_STATE
                } else {
                    IN_ROOM_CALL_STATE
                };
                let payload = call.ring.ping_payload_with(cs, st.muted, st.cam_on);
                (call.ring.ping_interval_secs.max(3), payload, cs)
            };
            tokio::time::sleep(Duration::from_secs(interval)).await;
            if core.group.current_gen() != gen {
                return;
            }
            match group_http(&core, 12097, &payload).await {
                Ok(resp) => {
                    let mut changed = false;
                    let mut failures = 0;
                    if let Ok(mut st) = core.group.lock() {
                        let muted = st.muted;
                        let cam_on = st.cam_on;
                        if let Some(call) = st.call.as_mut() {
                            changed = call.apply_ping(&resp);
                            failures = call.ping_failures;
                            call.set_self_media_state(muted, cam_on, call_state);
                        }
                        if changed {
                            sync_media_roster(&st);
                        }
                    }
                    if changed {
                        glog(
                            &core,
                            format!(
                                "12097 ping roster changed (failures={failures})"
                            ),
                        );
                        emit(&core);
                    }
                    if failures >= 5 {
                        let _ = hangup(&core).await;
                        return;
                    }
                }
                Err(e) => {
                    let mut end = false;
                    if let Ok(mut st) = core.group.lock() {
                        if let Some(call) = st.call.as_mut() {
                            call.ping_failures = call.ping_failures.saturating_add(1);
                            if call.ping_failures >= 5 {
                                st.error = Some(e);
                                end = true;
                            }
                        }
                    }
                    if end {
                        let _ = hangup(&core).await;
                        return;
                    }
                }
            }
        }
    });
}

async fn broadcast_media(core: &AppCore) {
    let payload = {
        let Ok(st) = core.group.lock() else { return };
        let Some(call) = st.call.as_ref() else { return };
        let cs = if st.media.is_some() {
            ACTIVE_MEDIA_CALL_STATE
        } else {
            IN_ROOM_CALL_STATE
        };
        call.ring.broadcast_payload(cs, st.muted, st.cam_on)
    };
    let _ = group_http(core, 12098, &payload).await;
}

/// Dừng ngay khi đăng xuất / xoá dữ liệu.
pub fn force_stop(core: &AppCore) {
    let mut ended: Option<(String, String)> = None;
    if let Ok(mut st) = core.group.lock() {
        if let Some(call) = st.call.take() {
            ended = Some((call.ring.call_id.clone(), call.ring.effective_group_id().to_string()));
        }
        if let Some(ring) = st.ring.take() {
            let conv_id = ring.effective_group_id().to_string();
            ended = Some((ring.call_id, conv_id));
        }
        stop_media(&mut st);
        st.phase = "ended".into();
        st.gen = core.group.next_gen();
    }
    if let Some((id, conv_id)) = ended {
        emit_ended(core, &id, &conv_id);
    }
}

/// Rời/kết thúc cuộc gọi nhóm hiện tại.
pub async fn hangup(core: &Arc<AppCore>) -> Result<Value, String> {
    enum Out {
        Cancel(GroupRing),
        End(GroupRing, u64, Option<Value>),
        None,
    }
    let out = {
        let mut st = core.group.lock()?;
        if let Some(call) = st.call.take() {
            stop_media(&mut st);
            st.phase = "ended".into();
            st.gen = core.group.next_gen();
            let duration = if st.started_ms > 0 {
                (now_ms() - st.started_ms).max(0) as u64 / 1000
            } else {
                0
            };
            Out::End(call.ring.clone(), duration, Some(call.finish_payload(duration)))
        } else if let Some(ring) = st.ring.take() {
            let cancel = st.phase == "calling";
            stop_media(&mut st);
            st.phase = "ended".into();
            st.gen = core.group.next_gen();
            if cancel {
                Out::Cancel(ring)
            } else {
                Out::End(ring, 0, None)
            }
        } else {
            st.phase = "ended".into();
            st.gen = core.group.next_gen();
            Out::None
        }
    };
    match out {
        Out::Cancel(ring) => {
            glog(core, format!("HANGUP (calling) call={}", ring.call_id));
            record_group_call_badge(core, &ring, 0, "me");
            emit_ended(core, &ring.call_id, &ring.effective_group_id());
            let _ = group_http(core, 12437, &ring.cancel_payload()).await;
            Ok(json!({"ok": true}))
        }
        Out::End(ring, duration, finish) => {
            glog(core, format!("HANGUP call={} has_media={}", ring.call_id, finish.is_some()));
            if finish.is_some() {
                record_group_call_badge(core, &ring, duration, "me");
            }
            emit_ended(core, &ring.call_id, &ring.effective_group_id());
            if let Some(finish) = finish {
                let _ = group_http(core, 12438, &ring.endcall_payload()).await;
                let _ = group_http(core, 12446, &finish).await;
            }
            Ok(json!({"ok": true}))
        }
        Out::None => {
            emit(core);
            Ok(json!({"ok": false}))
        }
    }
}

/// Từ chối chuông gọi nhóm (chỉ dừng đổ chuông trên thiết bị hiện tại, không gửi `12446 finish`
/// làm ảnh hưởng phòng của người khác).
pub async fn decline(core: &Arc<AppCore>, call_id: &str) -> Result<Value, String> {
    let ring = {
        let mut st = core.group.lock()?;
        let Some(ring) = st.ring.take() else {
            return Ok(json!({"ok": false}));
        };
        if !call_id.is_empty() && ring.call_id != call_id {
            st.ring = Some(ring);
            return Ok(json!({"ok": false}));
        }
        st.phase = "incoming-ended".into();
        ring
    };
    glog(core, format!("DECLINE (local dismiss) call={}", ring.call_id));
    emit_ended(core, &ring.call_id, &ring.effective_group_id());
    Ok(json!({"ok": true}))
}

pub async fn set_muted(core: &Arc<AppCore>, muted: bool) -> Result<Value, String> {
    {
        let mut st = core.group.lock()?;
        st.muted = muted;
        let cs = if st.media.is_some() {
            ACTIVE_MEDIA_CALL_STATE
        } else {
            IN_ROOM_CALL_STATE
        };
        let cam_on = st.cam_on;
        if let Some(gc) = st.call.as_mut() {
            gc.set_self_media_state(muted, cam_on, cs);
        }
        if let Some(media) = st.media.as_ref() {
            media.set_muted(muted);
        }
    }
    emit(core);
    broadcast_media(core).await;
    Ok(json!({"ok": true}))
}

pub async fn set_speaker_off(core: &Arc<AppCore>, off: bool) -> Result<Value, String> {
    {
        let mut st = core.group.lock()?;
        st.speaker_off = off;
        if let Some(media) = st.media.as_ref() {
            media.set_speaker_off(off);
        }
    }
    emit(core);
    Ok(json!({"ok": true}))
}

pub async fn set_audio_device(
    core: &Arc<AppCore>,
    input: Option<String>,
    output: Option<String>,
) -> Result<Value, String> {
    crate::call_engine::save_audio_device_pref(
        &core.data_dir,
        input.as_deref(),
        output.as_deref(),
    );
    if let Ok(st) = core.group.lock() {
        if let Some(media) = st.media.as_ref() {
            if let Some(dev) = input.as_deref() {
                media.set_audio_device("mic", dev);
            }
            if let Some(dev) = output.as_deref() {
                media.set_audio_device("speaker", dev);
            }
        }
    }
    Ok(json!({"ok": true}))
}

pub async fn set_camera(core: &Arc<AppCore>, on: bool) -> Result<Value, String> {
    let mut spawn_cap = None;
    let (ss_off_payload, old_portal) = {
        let mut st = core.group.lock()?;
        // Luôn dừng chia sẻ màn hình trước khi bật/tắt webcam để 2 nguồn H.264 không bao giờ
        // đẩy song song vào `st.video_sink`.
        let (ss_off, portal) = stop_screen_share_in_state(&mut st);
        st.cam_on = on;
        let cs = if st.media.is_some() {
            ACTIVE_MEDIA_CALL_STATE
        } else {
            IN_ROOM_CALL_STATE
        };
        let muted = st.muted;
        let cid = st
            .call
            .as_ref()
            .map(|c| c.ring.call_id.clone())
            .or_else(|| st.ring.as_ref().map(|r| r.call_id.clone()))
            .unwrap_or_default();
        if let Some(gc) = st.call.as_mut() {
            if on {
                gc.ring.video = true;
            }
            gc.set_self_media_state(muted, on, cs);
        }
        if let Some(ring) = st.ring.as_mut() {
            if on {
                ring.video = true;
            }
            ring.my_video_state = Some(if on { 0 } else { 1 });
            let me = ring.receiver.clone();
            if let Some(m) = ring.partners.iter_mut().find(|m| !me.is_empty() && m.id == me) {
                m.video = Some(if on { 0 } else { 1 });
            }
        }
        if !on {
            // Tắt camera → dừng ngay tiến trình ffmpeg/V4L2 để nhả /dev/video0 lập tức.
            if let Some(old) = st.cam_stop.take() {
                old.store(true, Ordering::Relaxed);
            }
            st.cam_capture_started = false;
            call_video::clear_live_frame("grp-local");
            if let Some(media) = st.media.as_ref() {
                media.set_camera_on(false);
                media.relay_video_control("");
            }
        } else {
            let need_start = !st.cam_capture_started;
            let active_call = st.media.is_some() || st.ring.is_some() || st.call.is_some();
            if let Some(media) = st.media.as_ref() {
                media.set_camera_on(true);
                media.relay_video_control("");
                if let Ok(mut sink) = st.video_sink.lock() {
                    *sink = Some(media.video_sender());
                }
            }
            if need_start && active_call {
                let call_stop = st
                    .call_stop
                    .get_or_insert_with(|| Arc::new(AtomicBool::new(false)))
                    .clone();
                let cam_stop = Arc::new(AtomicBool::new(false));
                spawn_cap = Some((cid, st.video_sink.clone(), call_stop, cam_stop.clone()));
                st.cam_stop = Some(cam_stop);
                st.cam_capture_started = true;
            }
        }
        (ss_off, portal)
    };
    if let Some(p) = old_portal {
        p.close().await;
    }
    let _ = ss_off_payload;
    if let Some((cid, sink, call_stop, cam_stop)) = spawn_cap {
        call_video::start_capture_to_with_preview(core.clone(), cid, sink, call_stop, cam_stop, 20);
    }
    emit(core);
    broadcast_media(core).await;
    Ok(json!({"ok": true}))
}

/// Khởi động lại camera nhóm trên thiết bị mới (khi người dùng đổi Camera trong lúc gọi nhóm).
pub async fn restart_camera_if_on(core: &Arc<AppCore>) -> Result<Value, String> {
    let was_on = {
        let st = core.group.lock()?;
        st.cam_on && (st.media.is_some() || st.ring.is_some() || st.call.is_some())
    };
    if !was_on {
        return Ok(json!({"ok": true}));
    }
    {
        let mut st = core.group.lock()?;
        if let Some(old) = st.cam_stop.take() {
            old.store(true, Ordering::Relaxed);
        }
        st.cam_capture_started = false;
    }
    tokio::time::sleep(Duration::from_millis(120)).await;
    set_camera(core, true).await
}

/// Bật/tắt chia sẻ màn hình thật trong cuộc gọi nhóm (`12044 group/sharescreen` + `12098`):
/// - Bật: mở hộp chọn màn hình/cửa sổ qua xdg-desktop-portal ScreenCast (`zbus` + PipeWire/GStreamer,
///   fallback `ffmpeg x11grab` trên X11), tạm dừng webcam, đẩy luồng H.264 màn hình vào `video_sink`.
/// - Tắt: dừng capture màn hình, đóng phiên portal, khôi phục webcam nếu trước đó đang bật.
pub async fn set_screen_share(core: &Arc<AppCore>, on: bool) -> Result<Value, String> {
    struct PendingGuard {
        core: Arc<AppCore>,
        armed: bool,
    }
    impl Drop for PendingGuard {
        fn drop(&mut self) {
            if self.armed {
                if let Ok(mut st) = self.core.group.lock() {
                    st.screen_share_pending = false;
                }
            }
        }
    }

    if on {
        let gen = {
            let mut st = core.group.lock()?;
            if st.sharing_screen {
                return Ok(json!({"ok": true}));
            }
            if st.screen_share_pending {
                drop(st);
                emit(core);
                return Err("Đang mở hộp chọn chia sẻ màn hình".into());
            }
            let active_call = st.media.is_some() || st.ring.is_some() || st.call.is_some();
            if !active_call {
                drop(st);
                emit(core);
                return Err("Cuộc gọi nhóm đã kết thúc".into());
            }
            st.screen_share_pending = true;
            st.gen
        };
        let mut pending_guard = PendingGuard {
            core: core.clone(),
            armed: true,
        };

        // Mở nguồn màn hình TRƯỚC khi đổi trạng thái phòng để nếu người dùng bấm Huỷ
        // trên hộp chọn hệ thống thì cuộc gọi & camera không hề bị gián đoạn.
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
                    match zalo_media::video::VideoCapture::start_screen_pipewire(fd, node_id, 1024, 15) {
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

        {
            let (capture, portal_opt) = match open_result {
                Ok(pair) => pair,
                Err(e) => {
                    drop(pending_guard);
                    emit(core);
                    return Err(e);
                }
            };
            let (ss_payload, spawn_info, replaced_portal) = {
                let mut st = core.group.lock()?;
                st.screen_share_pending = false;
                pending_guard.armed = false;
                let active_call = st.media.is_some() || st.ring.is_some() || st.call.is_some();
                if st.gen != gen || !active_call {
                    drop(st);
                    capture.stop();
                    if let Some(p) = portal_opt {
                        p.close().await;
                    }
                    emit(core);
                    return Err("Cuộc gọi nhóm đã kết thúc".into());
                }
                st.cam_before_screen = st.cam_on;
                // Tạm dừng webcam để giải phóng video_sink cho luồng màn hình.
                if let Some(old_cam) = st.cam_stop.take() {
                    old_cam.store(true, Ordering::Relaxed);
                }
                st.cam_capture_started = false;
                if let Some(old_scr) = st.screen_stop.take() {
                    old_scr.store(true, Ordering::Relaxed);
                }
                let replaced_portal = std::mem::replace(&mut st.screen_portal, portal_opt);
                st.sharing_screen = true;
                st.cam_on = true;
                let cs = if st.media.is_some() {
                    ACTIVE_MEDIA_CALL_STATE
                } else {
                    IN_ROOM_CALL_STATE
                };
                let muted = st.muted;
                let cid = st
                    .call
                    .as_ref()
                    .map(|c| c.ring.call_id.clone())
                    .or_else(|| st.ring.as_ref().map(|r| r.call_id.clone()))
                    .unwrap_or_default();
                if let Some(media) = st.media.as_ref() {
                    media.set_camera_on(true);
                    media.relay_video_control("");
                    if let Ok(mut sink) = st.video_sink.lock() {
                        *sink = Some(media.video_sender());
                    }
                }
                let call_stop = st
                    .call_stop
                    .get_or_insert_with(|| Arc::new(AtomicBool::new(false)))
                    .clone();
                let scr_stop = Arc::new(AtomicBool::new(false));
                st.screen_stop = Some(scr_stop.clone());
                let ss = if let Some(gc) = st.call.as_mut() {
                    gc.ring.video = true;
                    gc.set_self_media_state(muted, true, cs);
                    Some(gc.ring.sharescreen_payload(true))
                } else {
                    None
                };
                (
                    ss,
                    (cid, st.video_sink.clone(), call_stop, scr_stop),
                    replaced_portal,
                )
            };
            if let Some(old_portal) = replaced_portal {
                old_portal.close().await;
            }
            let (cid, sink, call_stop, scr_stop) = spawn_info;
            call_video::start_screen_capture_to_with_preview(
                core.clone(),
                cid,
                capture,
                sink,
                call_stop,
                scr_stop,
                15,
            );
            let _ = ss_payload;
            emit(core);
            broadcast_media(core).await;
            // Lưu ý kiến trúc ZRTC 1-SSRC: Zalux thay luồng màn hình trực tiếp lên track video chính
            // (`my_ssrc`). Không gửi `12044 group/sharescreen` vì SFU Zalo sẽ tạo thêm 1 thành viên
            // share-screen ảo (SSRC riêng không có gói nào gửi vào) khiến đầu nhận thấy màn hình đen
            // và khung gọi nhóm hiện dư 1 ô trống từ `12097 ping`.
            return Ok(json!({"ok": true}));
        }
    }

    // Tắt chia sẻ màn hình
    let (ss_payload, restore_cam, old_portal) = {
        let mut st = core.group.lock()?;
        st.sharing_screen = false;
        st.screen_share_pending = false;
        let restore_cam = st.cam_before_screen;
        st.cam_before_screen = false;
        if let Some(ss) = st.screen_stop.take() {
            ss.store(true, Ordering::Relaxed);
        }
        let old_portal = st.screen_portal.take();
        if !restore_cam {
            st.cam_on = false;
            call_video::clear_live_frame("grp-local");
            if let Some(media) = st.media.as_ref() {
                media.set_camera_on(false);
                media.relay_video_control("");
            }
        }
        let cs = if st.media.is_some() {
            ACTIVE_MEDIA_CALL_STATE
        } else {
            IN_ROOM_CALL_STATE
        };
        let muted = st.muted;
        let cam_on = st.cam_on;
        let ss = if let Some(gc) = st.call.as_mut() {
            gc.set_self_media_state(muted, cam_on, cs);
            Some(gc.ring.sharescreen_payload(false))
        } else {
            None
        };
        (ss, restore_cam, old_portal)
    };
    if let Some(p) = old_portal {
        p.close().await;
    }
    let _ = ss_payload;
    emit(core);
    broadcast_media(core).await;
    if restore_cam {
        tokio::time::sleep(Duration::from_millis(120)).await;
        let _ = set_camera(core, true).await;
    }
    Ok(json!({"ok": true}))
}

/// Mời thêm thành viên vào cuộc gọi nhóm đang diễn ra (`12435 group/adduser`).
/// `user_ids`: danh sách UID dài (19 chữ số dạng chuỗi).
pub async fn invite_members(core: &Arc<AppCore>, user_ids: &[String]) -> Result<Value, String> {
    let prepared: Vec<Value> = {
        let st = core.group.lock()?;
        let Some(gc) = st.call.as_ref() else {
            return Err("không có cuộc gọi nhóm đang diễn ra".into());
        };
        let session = gc.ring.media.session.clone();
        let long_of = |short: &str| -> Option<String> {
            gc.ring
                .noise_map
                .iter()
                .find(|(_, s)| s == short)
                .map(|(l, _)| l.clone())
        };
        let mut partners: Vec<String> = gc
            .members
            .iter()
            .filter(|m| !matches!(m.call_state, Some(0) | Some(4)))
            .filter_map(|m| long_of(&m.id))
            .collect();
        if let Some(me) = long_of(&gc.ring.receiver) {
            partners.push(me);
        }
        if !gc.ring.host_uid64.is_empty() {
            partners.push(gc.ring.host_uid64.clone());
        }
        partners.sort();
        partners.dedup();
        let mut list = Vec::new();
        for long in user_ids {
            let trimmed = long.trim();
            if trimmed.is_empty() {
                continue;
            }
            if !partners.iter().any(|p| p == trimmed) {
                partners.push(trimmed.to_string());
            }
            list.push(gc.ring.add_user_payload(trimmed, &partners, &session));
        }
        list
    };
    let mut invited = 0usize;
    let mut roster_changed = false;
    for payload in prepared {
        match group_http(core, 12435, &payload).await {
            Ok(resp) => {
                if !group_failed(&resp, false) {
                    invited += 1;
                    if let Ok(mut st) = core.group.lock() {
                        let ch = st
                            .call
                            .as_mut()
                            .map(|g| g.apply_roster_event(&resp))
                            .unwrap_or(false);
                        if ch {
                            sync_media_roster(&st);
                            roster_changed = true;
                        }
                    }
                } else {
                    glog(core, format!("12435 adduser trả lỗi: {resp}"));
                }
            }
            Err(e) => glog(core, format!("12435 adduser lỗi mạng: {e}")),
        }
    }
    if roster_changed {
        emit(core);
    }
    Ok(json!({"ok": invited > 0, "invited": invited}))
}

/// Tham gia lại (rejoin) một cuộc gọi nhóm đang diễn ra từ thẻ chat / header (`12043 group/join`).
pub async fn rejoin(
    core: &Arc<AppCore>,
    call_id: &str,
    group_id: &str,
    host_id: &str,
    name: &str,
    avatar: &str,
    video: bool,
) -> Result<Value, String> {
    zalo_core::proxy::check_calls_allowed()?;
    if core.group.active() || core.call.call_id().is_some() {
        return Err("đang có cuộc gọi".into());
    }
    let cid = call_id.trim();
    if cid.is_empty() {
        return Err("thiếu call_id để tham gia lại".into());
    }
    let own = own_short_uid(core).await;
    let synthetic = json!({
        "id": cid,
        "groupId": group_id.trim(),
        "groupNoiseId": group_id.trim(),
        "groupName": name,
        "groupAvatar": avatar,
        "hostCall": host_id.trim(),
        "receiverId": if own != 0 { own.to_string() } else { String::new() },
        "callType": if video { 3 } else { 1 },
    });
    let mut ring = GroupRing::from_event(&synthetic)
        .ok_or_else(|| "không dựng được thông tin phòng gọi nhóm".to_string())?;
    let gen = {
        let mut st = core.group.lock()?;
        st.ring = Some(ring.clone());
        st.phase = "connecting".into();
        st.error = None;
        st.gen = core.group.next_gen();
        st.gen
    };
    emit(core);
    let join_p = ring.join_payload_with(1, false, video);
    let resp = match group_http(core, 12043, &join_p).await {
        Ok(v) => v,
        Err(e) => {
            clear_pending(core, &e);
            return Err(e);
        }
    };
    if group_failed(&resp, true) {
        let err = "Cuộc gọi nhóm đã kết thúc".to_string();
        clear_pending(core, &err);
        return Err(err);
    }
    ring.absorb_signal_response(&resp);
    if let Some(uid) = find_u64_nested(&resp, &["receiverId", "userId"]) {
        if uid != 0 && ring.media.my_ssrc == 0 && uid <= u32::MAX as u64 {
            ring.receiver = uid.to_string();
            ring.media.my_ssrc = uid as u32;
        }
    }
    if core.group.current_gen() != gen {
        return Ok(json!({"cancelled": true}));
    }
    enter_call(core, ring, Some(gen)).await;
    Ok(json!({"ok": true, "call_id": cid}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_group_http_payload_lowercases_wire_state_fields() {
        let ping = json!({
            "callId": 123,
            "hostCall": 456,
            "userId": 789,
            "callState": 3,
            "audioState": 0,
            "videoState": 1,
            "params": ""
        });
        for op in [12097u32, 12098, 12043, 12044] {
            let norm = normalize_group_http_payload(op, &ping);
            assert_eq!(norm["callstate"], 3, "op {op} phải dùng callstate chữ thường");
            assert_eq!(norm["audiostate"], 0, "op {op} phải dùng audiostate chữ thường");
            assert_eq!(norm["videostate"], 1, "op {op} phải dùng videostate chữ thường");
            assert!(norm.get("callState").is_none());
            assert!(norm.get("audioState").is_none());
            assert!(norm.get("videoState").is_none());
        }
        // Các opcode khác giữ nguyên camelCase.
        let unchanged = normalize_group_http_payload(12433, &ping);
        assert_eq!(unchanged["callState"], 3);
    }

    #[test]
    fn collect_short_uids_extracts_nested_params_noise_and_to_id() {
        let resp = json!({
            "error_code": 0,
            "data": {
                "params": json!({
                    "toId": [100589984u64, "200689985"],
                    "noise": {
                        "1000000000000000001": 100589984u64,
                        "2299030532497728608": 300789986u64
                    }
                }).to_string()
            }
        });
        let shorts = collect_short_uids_from_response(&resp);
        assert_eq!(shorts, vec!["100589984", "200689985", "300789986"]);
    }

    #[tokio::test]
    #[ignore]
    async fn live_probe_group_call_requestcall() {
        let dir = crate::default_data_dir().expect("data_dir");
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let core = Arc::new(AppCore::new(dir, tx).expect("core"));
        let sess = core.session_status().await;
        println!("session logged_in={} uid={:?}", sess["logged_in"], sess["uid"]);
        let own_long = core
            .session_parts()
            .ok()
            .and_then(|p| p.ctx.uid)
            .unwrap_or_default();
        let own_short = own_short_uid(&core).await;
        println!("own_long={own_long:?} own_short={own_short}");
        let threads = core.threads().await.expect("threads");
        let grp = threads
            .iter()
            .find(|t| t["group"].as_bool() == Some(true))
            .expect("no group thread");
        let gid = grp["id"].as_str().unwrap_or("");
        println!("group thread id={gid:?} name={:?}", grp["name"]);
        let gi = core.group_info(gid).await.expect("group_info");
        println!("group_info id={:?} global={:?} total={:?}", gi["id"], gi["global"], gi["total"]);
        let mut partner_uids = Vec::new();
        for m in gi["members"].as_array().into_iter().flatten() {
            let uid = m["uid"].as_str().unwrap_or("");
            let glob = m["global"].as_str().unwrap_or("");
            let is_num = !uid.is_empty() && uid.chars().all(|c| c.is_ascii_digit());
            println!("  member uid={uid:?} (len={}, numeric={is_num}) global_len={}", uid.len(), glob.len());
            if is_num && uid != own_long && uid != own_short.to_string() {
                partner_uids.push(uid.to_string());
            }
        }
        println!("filtered numeric partners={partner_uids:?}");
        let ring = GroupRing::new_outgoing(
            1_500_123_456,
            gid.to_string(),
            gi["name"].as_str().unwrap_or("").to_string(),
            gi["avatar"].as_str().unwrap_or("").to_string(),
            own_short,
            true,
            partner_uids
                .iter()
                .map(|id| GroupMember {
                    id: id.clone(),
                    name: String::new(),
                    avatar: String::new(),
                    call_state: Some(1),
                    audio: Some(1),
                    video: Some(1),
                    join_time: None,
                })
                .collect(),
        );
        let p = ring.requestcall_payload_long(1, gid, &partner_uids);
        println!("12433 payload={p}");
        let resp = group_http(&core, 12433, &p).await.expect("12433 http");
        let ec = resp.get("error_code").and_then(|x| x.as_i64()).unwrap_or(-1);
        let st = find_u64_nested(&resp, &["status"]).unwrap_or(999);
        let emsg = resp.get("error_message").and_then(|x| x.as_str()).unwrap_or("");
        println!("12433 status: error_code={ec} status={st} msg={emsg:?}");
        let mut ring2 = ring.clone();
        ring2.absorb_signal_response(&resp);
        println!(
            "parsed: call_id={} group_id={} host={} servers={:?} rtp_raw={} v6={} sess_len={} srtp_len={} noise_map={:?}",
            ring2.call_id,
            ring2.group_id,
            ring2.host,
            ring2.media.servers,
            ring2.media.rtp_addr_raw,
            ring2.media.rtp_addr_v6,
            ring2.media.session.len(),
            ring2.media.srtp_key.len(),
            ring2.noise_map,
        );
        assert_eq!(ec, 0, "12433 phải trả error_code=0");
        assert_eq!(st, 0, "12433 phải trả status=0");
        assert!(!ring2.media.servers.is_empty(), "12433 phải trả danh sách relay SFU");
        assert!(!ring2.media.session.is_empty(), "12433 phải trả session SFU");
    }

    #[test]
    fn snapshot_during_calling_marks_self_and_cam_on() {
        let mgr = GroupManager::default();
        let ring = GroupRing::new_outgoing(
            1_500_000_001,
            "559422071561687871".to_string(),
            "Dép lào".to_string(),
            String::new(),
            466795960,
            true,
            vec![GroupMember {
                id: "1199030532497728607".to_string(),
                name: "Minh Anh".to_string(),
                avatar: String::new(),
                call_state: Some(1),
                audio: Some(1),
                video: Some(1),
                join_time: None,
            }],
        );
        {
            let mut st = mgr.lock().unwrap();
            st.ring = Some(ring);
            st.phase = "calling".into();
            st.cam_on = true;
            st.started_ms = 12345;
        }
        let snap = mgr.snapshot().expect("snapshot in calling");
        assert_eq!(snap["state"], "calling");
        assert_eq!(snap["cam_on"], true);
        assert_eq!(snap["started_ms"], 12345);
        let members = snap["members"].as_array().expect("members array");
        let me = members
            .iter()
            .find(|m| m["self"] == true)
            .expect("self member must have self=true during calling for grp-local preview");
        assert_eq!(me["id"], 466795960u64);
        assert_eq!(me["video"], true);
        let peer = members
            .iter()
            .find(|m| m["self"] != true)
            .expect("invited peer");
        assert_eq!(peer["video"], false);
    }

    #[test]
    fn stop_media_clears_early_preview_flags_and_sink() {
        let mut st = Inner::default();
        let cam_stop = Arc::new(AtomicBool::new(false));
        let call_stop = Arc::new(AtomicBool::new(false));
        let (tx, _rx) = std::sync::mpsc::sync_channel(1);
        *st.video_sink.lock().unwrap() = Some(tx);
        st.cam_stop = Some(cam_stop.clone());
        st.call_stop = Some(call_stop.clone());
        st.cam_capture_started = true;
        st.sharing_screen = true;
        st.screen_share_pending = true;
        st.cam_before_screen = true;
        let screen_stop = Arc::new(AtomicBool::new(false));
        st.screen_stop = Some(screen_stop.clone());
        stop_media(&mut st);
        assert!(cam_stop.load(Ordering::Relaxed));
        assert!(screen_stop.load(Ordering::Relaxed));
        assert!(call_stop.load(Ordering::Relaxed));
        assert!(!st.cam_capture_started);
        assert!(!st.sharing_screen);
        assert!(!st.screen_share_pending);
        assert!(!st.cam_before_screen);
        assert!(st.video_sink.lock().unwrap().is_none());
    }

    #[test]
    fn stop_screen_share_in_state_disables_screen_and_builds_off_payload() {
        let mut st = Inner::default();
        let ring = GroupRing::new_outgoing(
            1_234_567_890,
            "511554024108118419".to_string(),
            "Nhóm test".to_string(),
            String::new(),
            466795960,
            true,
            vec![],
        );
        st.call = Some(GroupCall::new(ring, 1000));
        st.sharing_screen = true;
        st.cam_before_screen = true;
        let scr_stop = Arc::new(AtomicBool::new(false));
        st.screen_stop = Some(scr_stop.clone());

        let (ss_payload, portal) = stop_screen_share_in_state(&mut st);
        assert!(portal.is_none());
        assert!(scr_stop.load(Ordering::Relaxed), "screen_stop phải được báo dừng");
        assert!(!st.sharing_screen);
        assert!(!st.cam_before_screen);
        assert!(st.screen_stop.is_none());
        let ss = ss_payload.expect("phải sinh payload sharescreen(false)");
        assert_eq!(ss["status"], 0);
    }

    #[tokio::test]
    async fn set_camera_stops_active_screen_share_and_rejects_concurrent_portal() {
        let dir = std::env::temp_dir().join(format!(
            "zalo-app-grp-screen-mutex-{}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&dir);
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let core = Arc::new(AppCore::new(dir.clone(), tx).expect("core"));

        let ring = GroupRing::new_outgoing(
            9_876_543_210,
            "511554024108118419".to_string(),
            "Nhóm test".to_string(),
            String::new(),
            466795960,
            true,
            vec![],
        );
        let scr_stop = Arc::new(AtomicBool::new(false));
        {
            let mut st = core.group.lock().unwrap();
            st.call = Some(GroupCall::new(ring, 1000));
            st.sharing_screen = true;
            st.cam_on = true;
            st.cam_before_screen = true;
            st.screen_stop = Some(scr_stop.clone());
            st.gen = core.group.next_gen();
        }

        // Tắt camera khi đang chia sẻ màn hình -> phải dừng chia sẻ màn hình trước (mutual exclusion).
        set_camera(&core, false).await.expect("set_camera(false)");
        assert!(scr_stop.load(Ordering::Relaxed), "set_camera phải dừng screen_stop");
        {
            let st = core.group.lock().unwrap();
            assert!(!st.sharing_screen);
            assert!(!st.cam_on);
            assert!(!st.cam_before_screen);
            assert!(st.screen_stop.is_none());
        }

        // Chặn gọi đồng thời `set_screen_share(true)` khi đang có portal dialog chờ người dùng chọn.
        {
            let mut st = core.group.lock().unwrap();
            st.screen_share_pending = true;
        }
        let err = set_screen_share(&core, true)
            .await
            .expect_err("phải từ chối khi screen_share_pending=true");
        assert!(err.contains("Đang mở"), "unexpected err: {err}");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
