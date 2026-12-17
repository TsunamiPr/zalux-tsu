//! Bộ lắng nghe sự kiện WebSocket thời gian thực cho tin nhắn, biên nhận và trạng thái gõ.
//!
//! Các sự kiện phát lên tầng ứng dụng:
//! - `chat-event` `{type:"message",thread_id,from,text,sender,ts,msg_type,content}`
//!   chỉ phát cho tin **không phải của mình** (mine vẫn lưu DB nhưng không emit).
//! - `chat-event` `{type:"delivered"|"seen",thread_id,ts}`
//! - `chat-event` `{type:"typing",thread_id}`
//! - `session-expired` `{}` (chỉ khi WS trả `error_code == 600`).
//!
//! Listener idempotent theo `AppCore`; logout/login mới tăng generation để vòng
//! lặp cũ tự dừng. Mất kết nối → reconnect backoff 5s tăng dần, cap 30s.

use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use zalo_core::context::{PC_API_TYPE, PC_API_VERSION, PC_USER_AGENT};
use zalo_core::ws::{WsConnection, WsPoll};

use crate::chat::{
    decode_action_text, deleted_ids_from_content, media_label, parse_jsonish,
    recalled_ids_from_content, should_decode_text,
};
use crate::core::AppCore;

const MIN_BACKOFF_SECS: u64 = 2;
const MAX_BACKOFF_SECS: u64 = 30;
/// Kiểm tra generation & watchdog liveness định kỳ để dừng/reconnect ngay kể cả khi WS im lặng.
const GEN_POLL: Duration = Duration::from_millis(500);
/// Chu kỳ gửi gói keepalive ứng dụng Zalo (`cmd=2, sub=1`, `{"eventId": ts_ms}`) để push router
/// không đánh dấu phiên WebSocket là nhàn rỗi và ngừng đẩy tin realtime (chu kỳ ~2–3 phút).
const ZALO_HEARTBEAT_SECS: u64 = 90;
/// Nếu không nhận bất kỳ frame nào trong 30s, chủ động gửi WebSocket Ping kiểm chứng đường truyền.
const WS_PING_IDLE_SECS: u64 = 30;
/// Nếu im lặng hoàn toàn (kể cả không có Pong) quá 75s -> coi như socket half-open/chết, ngắt nối lại.
const WS_DEAD_TIMEOUT_SECS: u64 = 75;
/// Bước nhảy đồng hồ thực (`SystemTime`) vượt quá `CLOCK_MONOTONIC` > 15s = máy vừa thức dậy từ Linux S3 sleep.
const SLEEP_WAKE_JUMP_SECS: u64 = 15;
/// Số lần kết nối/handshake WS thất bại liên tiếp trước khi gọi `validate_session()` kiểm tra cookie hết hạn (401/403/600).
const MAX_CONSECUTIVE_WS_FAILURES_BEFORE_VALIDATE: u32 = 3;
/// Mã lỗi phiên hết hạn (giống API HTTP; WS event cũng có `error_code` top-level).
const SESSION_EXPIRED_CODE: i64 = 600;

/// Bắt đầu listener WS realtime (idempotent). Gọi sau khi login/khôi phục phiên.
pub fn start(core: Arc<AppCore>) {
    let Some(generation) = core.begin_live() else {
        return;
    };
    let handle = match tokio::runtime::Handle::try_current() {
        Ok(handle) => handle,
        Err(_) => {
            // Không có tokio runtime (vd. test sync) — nhả cờ để lần sau start lại.
            core.end_live(generation);
            return;
        }
    };
    handle.spawn(async move {
        run(core.clone(), generation).await;
        core.end_live(generation);
    });
}

struct LiveSession {
    uid: String,
    cookies: String,
    zpw_ws: Vec<String>,
}

/// Chụp phiên mỗi vòng reconnect (RAM có thể đổi sau login/logout).
fn session_snapshot(core: &AppCore) -> Option<LiveSession> {
    let parts = core.session_parts().ok()?;
    if parts.cookies.is_empty() {
        return None;
    }
    let zpw_ws = AppCore::lock(&core.zpw_ws).ok()?.clone();
    if zpw_ws.is_empty() {
        return None;
    }
    Some(LiveSession {
        uid: parts.ctx.uid.unwrap_or_default(),
        cookies: parts.cookies,
        zpw_ws,
    })
}

/// Dựng URL kết nối WebSocket kèm tham số phiên: `<base>/?zpw_ver=&zpw_type=&t=`.
fn build_urls(zpw_ws: &[String]) -> Vec<String> {
    let t = now_ms();
    zpw_ws
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(|s| {
            format!(
                "{}/?zpw_ver={}&zpw_type={}&t={}",
                s.trim_end_matches('/'),
                PC_API_VERSION,
                PC_API_TYPE,
                t
            )
        })
        .collect()
}

async fn run(core: Arc<AppCore>, generation: u64) {
    let mut backoff = MIN_BACKOFF_SECS;
    let mut had_prior_disconnect = false;
    let mut consecutive_failures: u32 = 0;
    loop {
        if core.current_live_generation() != generation {
            return;
        }
        let Some(session) = session_snapshot(&core) else {
            eprintln!("[live] chưa có phiên/cookies/zpw_ws; dừng listener");
            return;
        };
        let urls = build_urls(&session.zpw_ws);
        if urls.is_empty() {
            return;
        }

        let mut connected_in_round = false;
        for url in urls {
            if core.current_live_generation() != generation {
                return;
            }
            match WsConnection::connect(&url, &session.cookies, PC_USER_AGENT).await {
                Ok(mut conn) => {
                    connected_in_round = true;
                    eprintln!("[live] WS đã kết nối");
                    // Làm ấm `short_uid` sớm để cuộc gọi 1-1 / nhóm đầu tiên không bao giờ bị our_short=0.
                    let core_uid = core.clone();
                    tokio::spawn(async move {
                        let _ = crate::call_engine::resolve_own_short_uid(&core_uid).await;
                    });
                    let is_reconnect = had_prior_disconnect || consecutive_failures > 0;
                    let outcome = session_loop(
                        &core,
                        &mut conn,
                        &session.uid,
                        generation,
                        is_reconnect,
                    )
                    .await;
                    match outcome {
                        Outcome::Stopped | Outcome::Expired => return,
                        Outcome::Closed { received } => {
                            had_prior_disconnect = true;
                            // Chỉ reset backoff & bộ đếm lỗi khi connection thực sự nhận event,
                            // tránh lặp vô hạn khi server/proxy từ chối hoặc đóng ngay sau handshake.
                            if received {
                                backoff = MIN_BACKOFF_SECS;
                                consecutive_failures = 0;
                            } else {
                                consecutive_failures = consecutive_failures.saturating_add(1);
                            }
                        }
                    }
                    break;
                }
                Err(e) => {
                    eprintln!("[live] WS kết nối lỗi: {e}");
                }
            }
        }
        if !connected_in_round {
            had_prior_disconnect = true;
            consecutive_failures = consecutive_failures.saturating_add(1);
        }

        if consecutive_failures >= MAX_CONSECUTIVE_WS_FAILURES_BEFORE_VALIDATE {
            if core.current_live_generation() != generation {
                return;
            }
            if matches!(core.validate_session().await, Some(false)) {
                eprintln!(
                    "[live] phiên đã hết hạn (401/403/600) sau {consecutive_failures} lần lỗi WS -> force_logout"
                );
                core.force_logout();
                return;
            }
            consecutive_failures = 0;
        }

        if !sleep_backoff(&core, generation, backoff).await {
            return;
        }
        backoff = (backoff * 2).min(MAX_BACKOFF_SECS);
    }
}

enum Outcome {
    Stopped,
    Expired,
    Closed { received: bool },
}

fn wall_clock_jumped_from_sleep(
    prev_wall: SystemTime,
    now_wall: SystemTime,
    mono_elapsed: Duration,
) -> bool {
    now_wall
        .duration_since(prev_wall)
        .ok()
        .is_some_and(|wall_elapsed| {
            wall_elapsed > mono_elapsed + Duration::from_secs(SLEEP_WAKE_JUMP_SECS)
        })
}

async fn session_loop(
    core: &AppCore,
    conn: &mut WsConnection,
    me_uid: &str,
    generation: u64,
    is_reconnect: bool,
) -> Outcome {
    let mut opened = false;
    let mut nreq = 0u32;
    let mut pending_queues: std::collections::HashMap<String, QueueReq> =
        std::collections::HashMap::new();
    let mut received = false;
    let mut cmd_open = true;
    let mut last_rx = Instant::now();
    let mut last_hb_sent = Instant::now();
    let mut last_ping_sent: Option<Instant> = None;
    let mut last_wall = SystemTime::now();
    let mut last_tick = Instant::now();
    let mut hb_interval = Duration::from_secs(ZALO_HEARTBEAT_SECS);
    let (cmd_tx, mut cmd_rx) = tokio::sync::mpsc::unbounded_channel();
    core.set_ws_out(cmd_tx);
    let outcome = loop {
        let gen_poll = tokio::time::sleep(GEN_POLL);
        tokio::pin!(gen_poll);
        tokio::select! {
            _ = &mut gen_poll => {
                if core.current_live_generation() != generation {
                    break Outcome::Stopped;
                }
                let now_wall = SystemTime::now();
                let now_tick = Instant::now();
                let mono_elapsed = now_tick.saturating_duration_since(last_tick);
                let woke_from_sleep =
                    wall_clock_jumped_from_sleep(last_wall, now_wall, mono_elapsed);
                last_wall = now_wall;
                last_tick = now_tick;
                if woke_from_sleep {
                    eprintln!(
                        "[live] phát hiện bước nhảy đồng hồ thực > {}s (thức dậy từ S3 sleep) -> tự kết nối lại ngay",
                        SLEEP_WAKE_JUMP_SECS
                    );
                    break Outcome::Closed { received };
                }
                let idle = last_rx.elapsed();
                if idle >= Duration::from_secs(WS_DEAD_TIMEOUT_SECS) {
                    eprintln!(
                        "[live] WS quá {}s không có phản hồi (socket treo/half-open) -> tự kết nối lại",
                        idle.as_secs()
                    );
                    break Outcome::Closed { received };
                }
                // Heartbeat ứng dụng Zalo (`cmd=2, sub=1`) giữ phiên hoạt động trên push router.
                if opened && last_hb_sent.elapsed() >= hb_interval {
                    let hb_body = json!({ "eventId": now_ms() }).to_string();
                    if let Err(e) = conn.send_cmd(2, 1, &hb_body).await {
                        eprintln!("[live] gửi heartbeat cmd=2 sub=1 lỗi: {e} -> tự kết nối lại");
                        break Outcome::Closed { received };
                    }
                    last_hb_sent = Instant::now();
                }
                // WebSocket Ping khi im lặng >= 30s để buộc phát hiện đứt mạng / NAT timeout sớm.
                if idle >= Duration::from_secs(WS_PING_IDLE_SECS)
                    && last_ping_sent
                        .is_none_or(|t| t.elapsed() >= Duration::from_secs(WS_PING_IDLE_SECS))
                {
                    if let Err(e) = conn.send_ping().await {
                        eprintln!("[live] gửi WS Ping lỗi: {e} -> tự kết nối lại");
                        break Outcome::Closed { received };
                    }
                    last_ping_sent = Some(Instant::now());
                }
            }
            cmd = cmd_rx.recv(), if cmd_open => {
                match cmd {
                    Some((cmd, sub, body)) => {
                        // Lệnh từ UI (vd. requestOldReactions, requestOldMessages): nếu là lệnh
                        // queue có `reqId` thì đăng ký vào `pending_queues` để tự kéo trang tiếp
                        // khi server trả `more: 1`. Nếu cùng `(cmd, sub)` đang phân trang dở thì
                        // bỏ qua gói `first: true` trùng để không ghi đè cursor `_q_{cmd}_{sub}`.
                        if !register_pending_queue(&mut pending_queues, cmd, sub, &body) {
                            continue;
                        }
                        if let Err(e) = conn.send_cmd(cmd, sub, &body).await {
                            eprintln!("[live] gửi lệnh cmd={cmd} sub={sub} lỗi: {e}");
                            break Outcome::Closed { received };
                        }
                    }
                    None => cmd_open = false,
                }
            }
            next = conn.next_poll() => {
                last_wall = SystemTime::now();
                last_tick = Instant::now();
                match next {
                    Ok(WsPoll::Alive) => {
                        last_rx = Instant::now();
                        last_ping_sent = None;
                    }
                    Ok(WsPoll::Event(v)) => {
                        last_rx = Instant::now();
                        last_ping_sent = None;
                        received = true;
                        if is_session_expired(&v) {
                            eprintln!("[live] WS báo phiên hết hạn");
                            core.force_logout();
                            break Outcome::Expired;
                        }
                        if !opened && v.pointer("/data/qCmds").is_some() {
                            opened = true;
                            if let Some(secs) = server_heartbeat_secs(&v) {
                                hb_interval = Duration::from_secs(secs);
                            }
                            last_hb_sent = Instant::now();
                            open_queues(core, conn, &v, &mut nreq, &mut pending_queues).await;
                            if is_reconnect {
                                core.emit("chat-event", json!({ "type": "ws_reconnected" }));
                            }
                        }
                        if let Some((qcmd, qsub, qbody)) =
                            next_queue_page(&mut pending_queues, &v, &mut nreq)
                        {
                            if let Err(e) = conn.send_cmd(qcmd, qsub, &qbody).await {
                                eprintln!(
                                    "[live] kéo trang tiếp queue cmd={qcmd} sub={qsub} lỗi: {e}"
                                );
                            }
                        }
                        dispatch_chat(core, me_uid, &v);
                        crate::sync::handle_ws_event(core, &v);
                        crate::call_engine::handle_ws_event(core, &v);
                        crate::group_engine::handle_ws_event(core, &v);
                    }
                    Ok(WsPoll::Closed) => {
                        eprintln!("[live] WS đóng kết nối -> sẽ tự kết nối lại");
                        break Outcome::Closed { received };
                    }
                    Err(e) => {
                        eprintln!("[live] WS đọc lỗi: {e} -> sẽ tự kết nối lại");
                        break Outcome::Closed { received };
                    }
                }
            }
        }
    };
    if core.current_live_generation() == generation {
        core.clear_ws_out();
    }
    outcome
}

/// Đọc chu kỳ heartbeat server gợi ý (nếu có trong handshake `qCmds`), chuẩn hoá về `30..=150s`.
fn server_heartbeat_secs(v: &Value) -> Option<u64> {
    let raw = v
        .pointer("/data/pingInterval")
        .or_else(|| v.pointer("/data/keepAlive"))
        .or_else(|| v.pointer("/data/ping_interval"))
        .and_then(|x| x.as_u64())?;
    let secs = if raw >= 1000 { raw / 1000 } else { raw };
    if secs == 0 {
        return None;
    }
    Some(secs.clamp(30, 150))
}

fn seen_reaction_actions() -> &'static std::sync::Mutex<std::collections::HashSet<String>> {
    use std::collections::HashSet;
    use std::sync::{Mutex, OnceLock};
    static SEEN: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    SEEN.get_or_init(|| Mutex::new(HashSet::new()))
}

/// Xoá tập `actionId` reaction đã thấy trong RAM khi đăng xuất / đổi tài khoản.
pub(crate) fn clear_seen_reaction_actions() {
    if let Ok(mut set) = seen_reaction_actions().lock() {
        set.clear();
    }
}

/// Ghi nhận `actionId` reaction đã xử lý trong phiên (`true` = mới, `false` = đã xử lý).
fn mark_reaction_action_seen(action_id: &str) -> bool {
    let Ok(mut set) = seen_reaction_actions().lock() else {
        return true;
    };
    if set.len() > 8192 {
        set.clear();
    }
    set.insert(action_id.to_string())
}

/// Chỉ coi là hết hạn khi WS trả đúng mã 600 (không đoán từ lỗi mạng/đóng socket).
fn is_session_expired(v: &Value) -> bool {
    v.get("error_code").and_then(|x| x.as_i64()) == Some(SESSION_EXPIRED_CODE)
}

/// Trạng thái phân trang của một queue WS (`qCmds`/`ctrl_qCmds`) khi server trả `more: 1`.
#[derive(Clone, Debug)]
struct QueueReq {
    cmd: u16,
    sub: u8,
    page: u32,
    last_id: String,
    updated_at: Instant,
}

const MAX_QUEUE_PAGES: u32 = 25;
/// Queue tin nhắn offline 1-1 (`510`), nhóm (`511`) và OA (`512..=529`):
/// sau khi tắt máy qua đêm ở tài khoản nhiều nhóm đông người có thể vượt xa 25 trang
/// (~250–500 tin), nên cần trần phân trang rộng tương đương queue cảm xúc để không cắt sớm.
const MAX_MSG_QUEUE_PAGES: u32 = 150;
/// Queue cảm xúc lịch sử (`cmd 610` 1-1 / `cmd 611` nhóm) chứa nhiều lượt thả cảm xúc nhỏ trên
/// mọi nhóm/hội thoại nên cần trần phân trang rộng hơn để không bị cắt sớm sau khi đồng bộ mới.
const MAX_REACTION_QUEUE_PAGES: u32 = 150;
/// Cửa sổ chống gửi trùng `first: true` khi cùng `(cmd, sub)` đang phân trang dở.
const QUEUE_INFLIGHT_DEDUP_SECS: u64 = 15;

/// Đăng ký một lệnh queue gửi qua `ws_out` (500..=599 cho tin nhắn/OA, 610/611 cho reaction)
/// vào `pending_queues` để `next_queue_page` tự phân trang nếu server trả `more: 1`.
/// Trả về `false` nếu cùng `(cmd, sub)` đang phân trang dở trong cửa sổ dedup để tránh gửi trùng
/// làm ghi đè cursor `_q_{cmd}_{sub}`.
fn register_pending_queue(
    pending: &mut std::collections::HashMap<String, QueueReq>,
    cmd: u16,
    sub: u8,
    body: &str,
) -> bool {
    if !((500..=599).contains(&cmd) || matches!(cmd, 610 | 611)) {
        return true;
    }
    let Ok(v) = serde_json::from_str::<Value>(body) else {
        return true;
    };
    let req_id = id_str(
        v.get("req_id")
            .or_else(|| v.get("reqId"))
            .or_else(|| v.pointer("/data/req_id"))
            .or_else(|| v.pointer("/data/reqId")),
    );
    if req_id.is_empty() {
        return true;
    }
    let qkey = format!("_q_{cmd}_{sub}");
    let is_first = v
        .get("first")
        .or_else(|| v.pointer("/data/first"))
        .and_then(|x| x.as_bool())
        .unwrap_or(false);
    if is_first {
        if let Some(active) = pending.get(&qkey) {
            if active.updated_at.elapsed() < Duration::from_secs(QUEUE_INFLIGHT_DEDUP_SECS) {
                return false;
            }
        }
    }
    let last_id = {
        let lid = id_str(v.get("lastId").or_else(|| v.pointer("/data/lastId")));
        if lid.is_empty() || lid == "null" {
            "1".to_string()
        } else {
            lid
        }
    };
    let req = QueueReq {
        cmd,
        sub,
        page: 0,
        last_id,
        updated_at: Instant::now(),
    };
    pending.insert(qkey, req.clone());
    pending.insert(req_id, req);
    true
}

/// Mở các queue server yêu cầu (`qCmds`/`ctrl_qCmds`) để nhận push realtime.
async fn open_queues(
    core: &AppCore,
    conn: &mut WsConnection,
    v: &Value,
    nreq: &mut u32,
    pending: &mut std::collections::HashMap<String, QueueReq>,
) {
    let mut list: Vec<(u16, u8, String)> = Vec::new();
    let mut oa_queues: Vec<(u16, u8)> = Vec::new();
    for key in ["/data/qCmds", "/data/ctrl_qCmds"] {
        if let Some(arr) = v.pointer(key).and_then(|x| x.as_array()) {
            for q in arr {
                let cmd = q.get("cmd").and_then(|x| x.as_u64()).unwrap_or(0) as u16;
                let sub = q.get("subCmd").and_then(|x| x.as_u64()).unwrap_or(0) as u8;
                let name = q
                    .get("queueName")
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .to_string();
                if cmd != 0 {
                    list.push((cmd, sub, name));
                    if (512..=529).contains(&cmd) && !oa_queues.contains(&(cmd, sub)) {
                        oa_queues.push((cmd, sub));
                    }
                }
            }
        }
    }
    core.set_oa_ws_queues(oa_queues);
    // Đảm bảo luôn chủ động mở hàng đợi cảm xúc lịch sử 1-1 (610) & nhóm (611)
    // kể cả khi handshake `qCmds` bỏ sót, đồng thời ghép lại sổ cái `reaction_actions`
    // sang `messages.reactions` trên luồng nền cho các DB đã đồng bộ sẵn trước đó.
    if !list.iter().any(|(c, _, _)| *c == 610) {
        list.push((610, 1, "old_react_1on1".to_string()));
    }
    if !list.iter().any(|(c, _, _)| *c == 611) {
        list.push((611, 1, "old_react_group".to_string()));
    }
    {
        let core_bf = core.clone();
        let guard_bf = core.session_guard();
        tokio::spawn(async move {
            let db_bf = core_bf.db.clone();
            let fixed = tokio::task::spawn_blocking(move || db_bf.backfill_reactions_from_ledger())
                .await
                .unwrap_or(0);
            if fixed > 0 && core_bf.check_session_guard(&guard_bf) {
                eprintln!("[live] hồi phục cảm xúc từ sổ cái cho {fixed} tin nhắn");
                core_bf.emit("sync-postprocess-done", json!({}));
            }
        });
    }
    for (cmd, sub, name) in list {
        let req_id = format!("req_{}", *nreq);
        *nreq += 1;
        // Lần kéo đầu tiên của các hàng đợi offline (510/511, 513/516/518...) dùng `lastId: 1`;
        // riêng hàng đợi cảm xúc lịch sử `610/611` dùng `lastId: null` để lấy
        // đủ loạt cảm xúc gần nhất rồi phân trang lùi về.
        let last_id_init = if matches!(cmd, 610 | 611) {
            Value::Null
        } else {
            json!(1)
        };
        let body = json!({
            "first": true,
            "reqId": req_id,
            "lastId": last_id_init,
            "preIds": [],
        });
        // Phân trang mọi queue tin nhắn/OA (500..=599) lẫn queue reaction cũ (610/611)
        // để đồng bộ đủ tin OA/ZNS (`pageMsgs`/`oaMsgs`) và cảm xúc (không dừng ở trang 1).
        if (500..=599).contains(&cmd) || matches!(cmd, 610 | 611) {
            let req = QueueReq {
                cmd,
                sub,
                page: 0,
                last_id: "1".to_string(),
                updated_at: Instant::now(),
            };
            pending.insert(format!("_q_{cmd}_{sub}"), req.clone());
            pending.insert(req_id, req);
        }
        match conn.send_cmd(cmd, sub, &body.to_string()).await {
            Ok(()) => {
                if (510..=529).contains(&cmd) {
                    core.note_old_msg_requested(cmd);
                }
                eprintln!("[live] mở queue {name} cmd={cmd} sub={sub}");
            }
            Err(e) => eprintln!("[live] mở queue {name} lỗi: {e}"),
        }
    }
    // Giải phóng ngay các `syncId` mồ côi còn sót từ lần bị kill/crash trước đó (không chặn Tokio worker).
    let core_orphan = core.clone();
    drop(tokio::task::spawn_blocking(move || {
        crate::sync::release_orphaned_sync_ids(&core_orphan);
    }));
}

/// Kiểm tra phản hồi queue WS có `more: 1/true` + `lastActionId` mới hay không; nếu có,
/// dựng lệnh kéo trang kế tiếp (`first: false`) để không bỏ sót tin OA (`pageMsgs`),
/// tin nhóm (`groupMsgs`) hay tin 1-1 nằm sau trang 1.
fn next_queue_page(
    pending: &mut std::collections::HashMap<String, QueueReq>,
    v: &Value,
    nreq: &mut u32,
) -> Option<(u16, u8, String)> {
    let data = v.get("data")?;
    let has_more = match data.get("more") {
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_i64().unwrap_or(0) != 0,
        Some(Value::String(s)) => matches!(s.trim(), "1" | "true"),
        _ => false,
    };
    let req_id = id_str(
        data.get("req_id")
            .or_else(|| data.get("reqId"))
            .or_else(|| v.get("req_id"))
            .or_else(|| v.get("reqId")),
    );
    let hdr_cmd = v.get("cmd").and_then(|x| x.as_u64()).unwrap_or(0) as u16;
    let hdr_sub = v.get("subCmd").and_then(|x| x.as_u64()).unwrap_or(0) as u8;
    let q_fallback_key = format!("_q_{hdr_cmd}_{hdr_sub}");

    let prev = if !req_id.is_empty() {
        let p = pending.remove(&req_id);
        if p.is_some() {
            pending.remove(&q_fallback_key);
        }
        p.or_else(|| pending.remove(&q_fallback_key))
    } else if (500..=599).contains(&hdr_cmd) || matches!(hdr_cmd, 610 | 611) {
        pending.remove(&q_fallback_key).or_else(|| {
            has_more.then(|| QueueReq {
                cmd: hdr_cmd,
                sub: hdr_sub,
                page: 0,
                last_id: "1".to_string(),
                updated_at: Instant::now(),
            })
        })
    } else {
        None
    }?;
    let max_pages = if matches!(prev.cmd, 610 | 611) {
        MAX_REACTION_QUEUE_PAGES
    } else if (510..=529).contains(&prev.cmd) {
        MAX_MSG_QUEUE_PAGES
    } else {
        MAX_QUEUE_PAGES
    };
    if !has_more || prev.page >= max_pages {
        return None;
    }
    let qkey = format!("{}_{}", prev.cmd, prev.sub);
    let last_id_val = data
        .get("lastActionId")
        .filter(|val| {
            let s = id_str(Some(val));
            !s.is_empty() && s != "0"
        })
        .or_else(|| {
            data.pointer(&format!("/queueStatus/{qkey}/lastId")).filter(|val| {
                let s = id_str(Some(val));
                !s.is_empty() && s != "0"
            })
        })
        .or_else(|| {
            data.get("lastId").filter(|val| {
                let s = id_str(Some(val));
                !s.is_empty() && s != "0"
            })
        })
        .cloned()
        .or_else(|| {
            for key in [
                "msgs",
                "groupMsgs",
                "pageMsgs",
                "oaMsgs",
                "znsMsgs",
                "officialMsgs",
                "reacts",
                "reactGroups",
            ] {
                if let Some(last_item) = data
                    .get(key)
                    .and_then(|x| x.as_array())
                    .and_then(|a| a.last())
                {
                    if let Some(val) = last_item
                        .get("actionId")
                        .or_else(|| last_item.get("msgId"))
                        .filter(|val| {
                            let s = id_str(Some(val));
                            !s.is_empty() && s != "0"
                        })
                    {
                        return Some(val.clone());
                    }
                }
            }
            None
        })?;
    let last_action_id = id_str(Some(&last_id_val));
    if last_action_id.is_empty() || last_action_id == "0" || last_action_id == prev.last_id {
        return None;
    }
    let next_req_id = format!("req_{}", *nreq);
    *nreq += 1;
    let pre_ids_val: Value = data
        .pointer(&format!("/queueStatus/{qkey}/ids"))
        .filter(|val| val.is_array())
        .cloned()
        .unwrap_or_else(|| {
            if prev.last_id.is_empty() || prev.last_id == "0" || prev.last_id == "1" {
                json!([])
            } else {
                json!([prev.last_id])
            }
        });
    let body = json!({
        "first": false,
        "reqId": next_req_id,
        "lastId": last_id_val,
        "preIds": pre_ids_val,
    })
    .to_string();
    let next_req = QueueReq {
        cmd: prev.cmd,
        sub: prev.sub,
        page: prev.page + 1,
        last_id: last_action_id,
        updated_at: Instant::now(),
    };
    pending.insert(format!("_q_{}_{}", prev.cmd, prev.sub), next_req.clone());
    pending.insert(next_req_id, next_req);
    Some((prev.cmd, prev.sub, body))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MsgBucket {
    Normal,
    Group,
    Page,
}

/// Chuyển push WS thành sự kiện chat (tin mới, đã giao, đã xem, đang nhập).
fn dispatch_chat(core: &AppCore, me_uid: &str, v: &Value) {
    // Debug push thô: ZALUX_WS_DEBUG=1 → in shape event (cmd, keys, số lượng)
    // để soi vì sao push nhóm/khác không tới.
    if std::env::var_os("ZALUX_WS_DEBUG").is_some_and(|v| v == "1") {
        let data = v.get("data");
        let mut keys: Vec<String> = data
            .and_then(|d| d.as_object())
            .map(|m| m.keys().cloned().collect())
            .unwrap_or_default();
        keys.sort();
        let cmd = v.get("cmd").and_then(|x| x.as_u64()).unwrap_or(0);
        let sub = v.get("subCmd").and_then(|x| x.as_u64()).unwrap_or(0);
        let msgs = data
            .and_then(|d| d.get("msgs"))
            .and_then(|m| m.as_array())
            .map(|a| a.len())
            .unwrap_or(0);
        let group_msgs = data
            .and_then(|d| d.get("groupMsgs"))
            .and_then(|m| m.as_array())
            .map(|a| a.len())
            .unwrap_or(0);
        let page_msgs = data
            .and_then(|d| d.get("pageMsgs"))
            .and_then(|m| m.as_array())
            .map(|a| a.len())
            .unwrap_or(0);
        let more = data
            .and_then(|d| d.get("more"))
            .map(|x| x.to_string())
            .unwrap_or_default();
        let shape: String = data
            .and_then(|d| {
                d.get("msgs")
                    .and_then(|m| m.as_array())
                    .filter(|a| !a.is_empty())
                    .or_else(|| d.get("groupMsgs").and_then(|m| m.as_array()).filter(|a| !a.is_empty()))
                    .or_else(|| d.get("pageMsgs").and_then(|m| m.as_array()).filter(|a| !a.is_empty()))
            })
            .and_then(|a| a.first())
            .map(|m| {
                let from = m.get("uidFrom").map(|x| x.to_string()).unwrap_or_default();
                let to = m.get("idTo").map(|x| x.to_string()).unwrap_or_default();
                let mk = m.get("msgKey").map(|x| x.to_string()).unwrap_or_default();
                let mt = m.get("msgType").map(|x| x.to_string()).unwrap_or_default();
                format!("first[uidFrom={from} idTo={to} msgKey={mk} msgType={mt}]")
            })
            .unwrap_or_default();
        eprintln!(
            "[wsdbg] cmd={cmd} sub={sub} keys={keys:?} msgs={msgs} groupMsgs={group_msgs} pageMsgs={page_msgs} more={more} {shape}"
        );
        if matches!(cmd, 601 | 603)
            || data.and_then(|d| d.get("controls")).is_some()
            || data.and_then(|d| d.get("groupEvents")).is_some()
        {
            let preview: String = data
                .map(|d| d.to_string())
                .unwrap_or_default()
                .chars()
                .take(420)
                .collect();
            eprintln!("[wsdbg-detail] cmd={cmd} sub={sub} data={preview}");
        }
    }
    let Some(data) = v.get("data") else {
        return;
    };
    let effective_me_uid: String = if !me_uid.trim().is_empty() {
        me_uid.trim().to_string()
    } else {
        AppCore::lock(&core.ctx)
            .ok()
            .and_then(|c| c.uid.clone())
            .unwrap_or_default()
    };
    if core.db.current_owner_uid().is_some()
        && !effective_me_uid.is_empty()
        && !core.db.matches_owner(&effective_me_uid)
    {
        return;
    }
    let me_global = core.db.setting("me_global").unwrap_or_default();
    let is_me = |uid: &str| -> bool {
        uid == "0"
            || (!effective_me_uid.is_empty() && uid == effective_me_uid)
            || (!me_global.is_empty() && uid == me_global)
    };

    // Sự kiện thay đổi bạn bè realtime qua WS (cmd 617 / controls friend_add / friend_accept / friend_remove).
    let ws_cmd = v.get("cmd").and_then(|x| x.as_u64()).unwrap_or(0);
    if ws_cmd == 617 {
        core.emit("friends-changed", json!({ "source": "ws_617" }));
    }
    // Sự kiện nhóm realtime qua WS (cmd 601 & 603: thêm/xóa thành viên, rời nhóm, đổi tên/mô tả/ảnh nhóm, cài đặt nhóm).
    if matches!(ws_cmd, 601 | 603) {
        if let Some(ev) = parse_group_event(data) {
            dispatch_group_event(core, &effective_me_uid, &ev, if ws_cmd == 601 { "ws_601" } else { "ws_603" });
        }
    }
    if let Some(arr) = data.get("groupEvents").and_then(Value::as_array) {
        for item in arr {
            if let Some(ev) = parse_group_event(item) {
                dispatch_group_event(core, &effective_me_uid, &ev, "group_events");
            }
        }
    }
    // Sự kiện đồng bộ Cloud / My Documents realtime qua WS (cmd 620 `CLOUD.PUSH`: add/remove/del_thread/temp).
    if ws_cmd == 620 {
        let mut cloud_tid = id_str(
            data.get("threadId")
                .or_else(|| data.get("destId"))
                .or_else(|| data.get("idTo")),
        );
        if cloud_tid.is_empty() || cloud_tid == "0" {
            if let Some(c) = core
                .db
                .conversations()
                .into_iter()
                .find(|c| c.conv_type == "cloud")
            {
                cloud_tid = c.id;
            }
        }
        if !cloud_tid.is_empty() {
            core.emit(
                "chat-event",
                json!({
                    "type": "cloud_sync",
                    "thread_id": cloud_tid,
                    "action": data.get("action").cloned().unwrap_or(Value::Null),
                }),
            );
        }
    }

    // Upload asyncfile xong: server đẩy `file_done` (url) qua controls.
    // Đồng bộ realtime đổi tên gợi nhớ (alias) / kết bạn từ điện thoại hoặc thiết bị khác.
    if let Some(controls) = data.get("controls").and_then(|x| x.as_array()) {
        for c in controls {
            let content_owned = match c.get("content") {
                Some(Value::String(s)) => parse_jsonish(s).unwrap_or(Value::Null),
                Some(v) => v.clone(),
                None => continue,
            };
            let content = &content_owned;
            let act_type = content
                .get("act_type")
                .or_else(|| content.get("act"))
                .and_then(|x| x.as_str())
                .unwrap_or("");
            if let Some((uid, alias, needs_refresh)) = extract_alias_control(content) {
                if !uid.is_empty() {
                    core.update_alias_cache_entry(&uid, &alias);
                }
                core.emit(
                    "alias-changed",
                    json!({
                        "uid": uid,
                        "alias": alias,
                        "refresh": needs_refresh,
                        "source": act_type,
                    }),
                );
                continue;
            }
            if let Some(ev) = parse_group_event(content) {
                dispatch_group_event(core, &effective_me_uid, &ev, act_type);
                continue;
            }
            if act_type.contains("friend")
                || act_type == "add_friend"
                || act_type == "accept_friend"
                || act_type == "remove_friend"
                || act_type == "new_friend"
            {
                core.emit("friends-changed", json!({ "source": act_type }));
                continue;
            }
            if act_type == "online_status" {
                let d = content
                    .get("data")
                    .and_then(|x| {
                        x.as_str()
                            .and_then(|s| serde_json::from_str::<Value>(s).ok())
                            .or_else(|| Some(x.clone()))
                    })
                    .unwrap_or(Value::Null);
                let uid = id_str(d.get("uid").or_else(|| d.get("userId")));
                let last = d
                    .get("lastOnline")
                    .or_else(|| d.get("lastActionTime"))
                    .and_then(|x| x.as_i64().or_else(|| x.as_str()?.parse().ok()))
                    .unwrap_or(0);
                if !uid.is_empty() {
                    core.emit(
                        "chat-event",
                        json!({"type": "presence", "thread_id": uid, "last_online": last}),
                    );
                }
                continue;
            }
            if act_type != "file_done" {
                if std::env::var("ZALUX_WS_DEBUG").as_deref() == Ok("1") && !act_type.is_empty() {
                    eprintln!("[ws-control] unhandled act_type={act_type} content={content}");
                }
                continue;
            }
            let Some((file_id, url)) = extract_file_done_fields(content) else {
                continue;
            };
            core.resolve_upload_file_done(&file_id, url.clone());
            core.emit("upload-attachment", json!({"fileId": file_id, "url": url}));
        }
    }

    // Reaction push (cmd 612): `reacts`/`reactGroups`, `content` là chuỗi JSON
    // `{rIcon, rType, rMsg:[{gMsgID, cMsgID}]}`; `rIcon` rỗng = gỡ cảm xúc.
    // LƯU Ý: `react.msgId` là id của chính action, KHÔNG phải tin được thả.
    for key in ["reacts", "reactGroups"] {
        let Some(arr) = data.get(key).and_then(|x| x.as_array()) else {
            continue;
        };
        let is_group = key == "reactGroups";
        let mut applied_in_batch: usize = 0;
        if std::env::var("ZALO_SIDECAR_DEBUG").is_ok() {
            eprintln!("[react] {key} count={} first={}", arr.len(), arr.first().cloned().unwrap_or(Value::Null));
        }
        for r in arr {
            // `content` có thể là chuỗi JSON hoặc object (server đổi shape);
            // `uidFrom/idTo` có thể là number.
            let c = match r.get("content") {
                Some(Value::String(s)) => parse_jsonish(s).unwrap_or(Value::Null),
                Some(other) => other.clone(),
                None => Value::Null,
            };
            let mut icon = c
                .get("rIcon")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string();
            let r_type = c
                .get("rType")
                .and_then(|x| x.as_i64().or_else(|| x.as_str()?.trim().parse::<i64>().ok()))
                .unwrap_or(-1);
            // Chuẩn giao thức: `rType == -1` là gỡ cảm xúc; `rType == 0` là HAHA (`:>`),
            // `rType == 20` là ANGRY (`:-h`), `rType == 4` là DISLIKE (`/-weak`), `rType == 1` là SAD (`--b`).
            if icon.is_empty() && r_type >= 0 {
                icon = r_type_to_icon(r_type).to_string();
            }
            let r_msgs: Vec<(String, String)> = if let Some(arr_m) =
                c.get("rMsg").and_then(|x| x.as_array()).filter(|a| !a.is_empty())
            {
                arr_m
                    .iter()
                    .map(|item| {
                        let t = item
                            .get("gMsgID")
                            .or_else(|| item.get("msgId"))
                            .map(|x| match x {
                                Value::String(s) => s.clone(),
                                other => other.to_string(),
                            })
                            .unwrap_or_default();
                        let ct = item
                            .get("cMsgID")
                            .or_else(|| item.get("cliMsgId"))
                            .map(|x| match x {
                                Value::String(s) => s.clone(),
                                other => other.to_string(),
                            })
                            .unwrap_or_default();
                        (t, ct)
                    })
                    .filter(|(t, ct)| !t.is_empty() || !ct.is_empty())
                    .collect()
            } else {
                Vec::new()
            };
            if r_msgs.is_empty() {
                continue;
            }
            let from = id_str(r.get("uidFrom"));
            let to = id_str(r.get("idTo"));
            let from_is_me = is_me(&from);
            let thread = if is_group {
                to.trim_start_matches('g').to_string()
            } else if to.is_empty() || to == "0" {
                from.clone()
            } else if from_is_me {
                to.clone()
            } else {
                from.clone()
            };
            let uid = if from_is_me {
                effective_me_uid.clone()
            } else {
                from.clone()
            };
            // Lưu tên người thả (dName có thể nằm ngoài event hoặc trong content).
            let name = {
                let top = id_str(r.get("dName"));
                if top.is_empty() {
                    id_str(c.get("dName"))
                } else {
                    top
                }
            };
            if !name.is_empty() && !uid.is_empty() {
                core.db.remember_user(&uid, &name);
            }
            let remove = r_type == -1 || icon.is_empty();
            // Ưu tiên `msgId` (ID chuẩn thống nhất giữa live push 612 và queue 610/611);
            // chỉ fallback `actionId` nếu `msgId` rỗng hoặc "0" để tránh đếm kép cùng 1 lượt thả cảm xúc.
            let base_action_id = {
                let m = id_str(r.get("msgId"));
                if !m.is_empty() && m != "0" {
                    m
                } else {
                    id_str(r.get("actionId"))
                }
            };
            for (mi, (target, cli_target)) in r_msgs.into_iter().enumerate() {
                let action_id = if base_action_id.is_empty() || mi == 0 {
                    base_action_id.clone()
                } else {
                    format!("{base_action_id}_{mi}")
                };
                if !action_id.is_empty() && !mark_reaction_action_seen(&action_id) {
                    continue;
                }
                let applied = core.db.apply_reaction_ids_action(
                    &target,
                    &cli_target,
                    &action_id,
                    &icon,
                    &uid,
                    remove,
                );
                if !applied && !action_id.is_empty() {
                    // Đã từng lưu action_id này vào SQLite ở phiên trước -> không phát lại tránh đếm kép trên UI.
                    continue;
                }
                applied_in_batch += 1;
                let target_mine = core.db.is_self_message(&target, &cli_target);
                let is_historical = matches!(ws_cmd, 610 | 611);
                core.emit(
                    "chat-event",
                    json!({
                        "type": "reaction",
                        "thread_id": thread,
                        "msg_id": target,
                        "cli_msg_id": cli_target,
                        "action_id": action_id,
                        "icon": icon,
                        "uid": uid,
                        "sender_name": name,
                        "historical": is_historical,
                        "removed": remove,
                        "target_mine": target_mine,
                    }),
                );
            }
        }
        if matches!(ws_cmd, 610 | 611) || applied_in_batch > 0 {
            let more_flag = data
                .get("more")
                .map(|x| x.to_string())
                .unwrap_or_else(|| "0".to_string());
            eprintln!(
                "[live] reaction queue cmd={ws_cmd} key={key} batch={} applied={applied_in_batch} more={more_flag}",
                arr.len()
            );
            if matches!(ws_cmd, 610 | 611) && applied_in_batch > 0 && matches!(more_flag.as_str(), "0" | "false") {
                core.emit("sync-postprocess-done", json!({}));
            }
        }
    }

    // Tin mới: `msgs` (1-1 + nhóm), **`groupMsgs`** (tin nhóm đẩy riêng) và
    // **`pageMsgs`/`oaMsgs`/`znsMsgs`/`officialMsgs`** (tin từ Official Account / ZNS / Zalo Page).
    {
        let u1: Vec<&Value> = data
            .get("msgs")
            .and_then(|x| x.as_array())
            .map(|a| a.iter().collect())
            .unwrap_or_default();
        let u2: Vec<&Value> = data
            .get("groupMsgs")
            .and_then(|x| x.as_array())
            .map(|a| a.iter().collect())
            .unwrap_or_default();
        let mut u3: Vec<&Value> = Vec::new();
        for oa_key in ["pageMsgs", "oaMsgs", "znsMsgs", "officialMsgs"] {
            if let Some(arr) = data.get(oa_key).and_then(|x| x.as_array()) {
                u3.extend(arr.iter());
            }
        }
        for (m, bucket) in u1
            .into_iter()
            .map(|m| (m, MsgBucket::Normal))
            .chain(u2.into_iter().map(|m| (m, MsgBucket::Group)))
            .chain(u3.into_iter().map(|m| (m, MsgBucket::Page)))
        {
            let force_group = bucket == MsgBucket::Group;
            let force_oa = bucket == MsgBucket::Page;
            let s = |k: &str| id_str(m.get(k));
            let from = {
                let f = s("uidFrom");
                if !f.is_empty() {
                    f
                } else if force_oa {
                    let oa = s("oaId");
                    if !oa.is_empty() { oa } else { s("pageId") }
                } else {
                    String::new()
                }
            };
            let to = s("idTo");
            let msg_type = s("msgType");
            let mentions_val = crate::chat::extract_mentions_from_msg(m);
            let content_json = crate::chat::embed_oa_extras_in_content(
                crate::chat::embed_meta_in_content(
                    m.get("content"),
                    m.get("quote"),
                    m.get("propertyExt"),
                    mentions_val.as_ref(),
                ),
                m,
            );
            if msg_type == "chat.reaction" {
                let c = match m.get("content") {
                    Some(Value::String(s)) => parse_jsonish(s).unwrap_or(Value::Null),
                    Some(other) => other.clone(),
                    None => Value::Null,
                };
                let mut icon = c
                    .get("rIcon")
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .to_string();
                let r_type = c
                    .get("rType")
                    .and_then(|x| x.as_i64().or_else(|| x.as_str()?.trim().parse::<i64>().ok()))
                    .unwrap_or(-1);
                if icon.is_empty() && r_type >= 0 {
                    icon = r_type_to_icon(r_type).to_string();
                }
                let r_msgs: Vec<(String, String)> = c
                    .get("rMsg")
                    .and_then(|x| x.as_array())
                    .map(|arr_m| {
                        arr_m
                            .iter()
                            .map(|item| {
                                (
                                    id_str(item.get("gMsgID").or_else(|| item.get("msgId"))),
                                    id_str(item.get("cMsgID").or_else(|| item.get("cliMsgId"))),
                                )
                            })
                            .filter(|(t, ct)| !t.is_empty() || !ct.is_empty())
                            .collect()
                    })
                    .unwrap_or_default();
                if !r_msgs.is_empty() {
                    let from_is_me = is_me(&from);
                    let r_key = s("msgKey");
                    let is_grp_r = force_group
                        || r_key.starts_with("group/")
                        || (!to.is_empty() && core.is_group(&to));
                    let r_thread = if is_grp_r {
                        crate::chat::normalize_group_id(if r_key.is_empty() { &to } else { &r_key })
                    } else if to.is_empty() || to == "0" {
                        from.clone()
                    } else if from_is_me {
                        to.clone()
                    } else {
                        from.clone()
                    };
                    let r_uid = if from_is_me {
                        effective_me_uid.clone()
                    } else {
                        from.clone()
                    };
                    let r_name = {
                        let top = s("dName");
                        if top.is_empty() { id_str(c.get("dName")) } else { top }
                    };
                    if !r_name.is_empty() && !r_uid.is_empty() {
                        core.db.remember_user(&r_uid, &r_name);
                    }
                    let remove = r_type == -1 || icon.is_empty();
                    let base_aid = {
                        let mid_s = s("msgId");
                        if !mid_s.is_empty() && mid_s != "0" {
                            mid_s
                        } else {
                            s("actionId")
                        }
                    };
                    for (mi, (target, cli_target)) in r_msgs.into_iter().enumerate() {
                        let aid = if base_aid.is_empty() || mi == 0 {
                            base_aid.clone()
                        } else {
                            format!("{base_aid}_{mi}")
                        };
                        if !aid.is_empty() && !mark_reaction_action_seen(&aid) {
                            continue;
                        }
                        let applied = core.db.apply_reaction_ids_action(
                            &target,
                            &cli_target,
                            &aid,
                            &icon,
                            &r_uid,
                            remove,
                        );
                        if !applied && !aid.is_empty() {
                            continue;
                        }
                        let target_mine = core.db.is_self_message(&target, &cli_target);
                        core.emit(
                            "chat-event",
                            json!({
                                "type": "reaction",
                                "thread_id": r_thread,
                                "msg_id": target,
                                "cli_msg_id": cli_target,
                                "action_id": aid,
                                "icon": icon,
                                "uid": r_uid,
                                "sender_name": r_name,
                                "historical": false,
                                "removed": remove,
                                "target_mine": target_mine,
                            }),
                        );
                    }
                }
                continue;
            }
            // `chat.delete` = hoạt động xoá: xoá target trong DB local và
            // không lưu/không hiện dòng notice như một bubble. Xử lý trước
            // kiểm tra uid vì id target nằm trong `content`.
            if msg_type == "chat.delete" {
                let ids = deleted_ids_from_content(&content_json);
                if !ids.is_empty() {
                    let (_, mut target_threads) = core.db.delete_messages_by_ids_with_threads(&ids);
                    // Nhóm: msgKey `group/<gid>`, bucket Group, hoặc idTo thuộc registry -> idTo = gid.
                    // 1-1 / Cloud: khi chính mình xoá từ thiết bị khác (uidFrom=="0" hoặc uidFrom==me_uid)
                    // thì thread đích là `idTo` (hoặc `destId`/`uidTo` trong payload `chat.delete`).
                    let del_key = s("msgKey");
                    let from_is_me = is_me(&from);
                    let mut delete_thread = if bucket == MsgBucket::Group
                        || del_key.starts_with("group/")
                        || (!to.is_empty() && core.is_group(&to))
                    {
                        crate::chat::normalize_group_id(if del_key.is_empty() {
                            &to
                        } else {
                            &del_key
                        })
                    } else if from_is_me {
                        to.clone()
                    } else {
                        from.clone()
                    };
                    if delete_thread.is_empty()
                        || delete_thread == "0"
                        || (!effective_me_uid.is_empty() && delete_thread == effective_me_uid)
                    {
                        if let Some(dest) =
                            delete_target_thread_from_content(&content_json, &effective_me_uid)
                        {
                            delete_thread = dest;
                        }
                    }
                    if !delete_thread.is_empty()
                        && delete_thread != "0"
                        && (effective_me_uid.is_empty() || delete_thread != effective_me_uid)
                        && !target_threads.iter().any(|t| t == &delete_thread)
                    {
                        target_threads.push(delete_thread);
                    }
                    for dtid in target_threads {
                        core.db.refresh_conversation_last(&dtid);
                        core.emit(
                            "chat-event",
                            json!({
                                "type": "delete",
                                "thread_id": dtid,
                                "ids": ids,
                            }),
                        );
                    }
                }
                continue;
            }
            // `chat.undo` = thu hồi tin nhắn: cập nhật tin gốc thành "Tin nhắn đã được thu hồi"
            // và phát sự kiện `recall` cho UI (không lưu dòng notice `[Tin nhắn]` rác).
            if msg_type == "chat.undo" {
                let ids = recalled_ids_from_content(&content_json);
                let undo_key = s("msgKey");
                let recall_thread =
                    if undo_key.starts_with("group/") || (!to.is_empty() && core.is_group(&to)) {
                        crate::chat::normalize_group_id(if undo_key.is_empty() {
                            &to
                        } else {
                            &undo_key
                        })
                    } else if is_me(&from) {
                        to.clone()
                    } else {
                        from.clone()
                    };
                if !ids.is_empty() {
                    let updated = core.db.recall_messages_by_ids(&ids);
                    if updated == 0 && !recall_thread.is_empty() && recall_thread != "0" {
                        let ts = s("ts").parse::<i64>().unwrap_or(0);
                        let mine = is_me(&from);
                        let sender = s("dName");
                        let sender_uid = if mine {
                            effective_me_uid.clone()
                        } else {
                            from.clone()
                        };
                        core.db.cache_message_with_uid(
                            &recall_thread,
                            mine,
                            &sender,
                            &sender_uid,
                            "Tin nhắn đã được thu hồi",
                            ts,
                            ids.first().map(String::as_str),
                            ids.get(1).map(String::as_str),
                            "chat.undo",
                            r#"{"recalled":true}"#,
                        );
                    }
                    if !recall_thread.is_empty() && recall_thread != "0" {
                        let is_latest = core
                            .db
                            .latest_previews_batch(&[recall_thread.clone()])
                            .get(&recall_thread)
                            .is_some_and(|(mt, _, _, _, _)| mt == "chat.undo");
                        core.emit(
                            "chat-event",
                            json!({
                                "type": "recall",
                                "thread_id": recall_thread,
                                "ids": ids,
                                "is_latest": is_latest,
                            }),
                        );
                    }
                }
                continue;
            }
            if from.is_empty() && to.is_empty() {
                continue;
            }
            let mine = is_me(&from);
            // Nhận diện push nhóm: msgKey `group/<gid>` (shape entry kiểu key),
            // idTo đã vào registry nhóm, hoặc đến từ array `groupMsgs`
            // (tin nhóm đẩy riêng — luôn là nhóm). KHÔNG đoán bằng độ dài id số —
            // uid Zalo cũng có thể 18–19 chữ số (probe-results.md), đoán sẽ
            // cache nhầm tin 1-1 sang thread người gửi/người nhận.
            let msg_key = s("msgKey");
            let is_group_push = !force_oa
                && (force_group
                    || msg_key.starts_with("group/")
                    || (!to.is_empty() && core.is_group(&to)));
            let thread = if is_group_push {
                crate::chat::normalize_group_id(if msg_key.is_empty() { &to } else { &msg_key })
            } else if force_oa {
                if let Some(stripped) = msg_key
                    .strip_prefix("oa/")
                    .or_else(|| msg_key.strip_prefix("page/"))
                    .or_else(|| msg_key.strip_prefix("oneone/"))
                {
                    stripped.trim().to_string()
                } else if mine {
                    to.clone()
                } else if !from.is_empty() && from != "0" {
                    from.clone()
                } else {
                    to.clone()
                }
            } else if mine {
                to.clone()
            } else {
                from.clone()
            };
            if thread.is_empty() || thread == "0" {
                continue;
            }
            if is_group_push {
                // Registry: loại hội thoại + id nhóm → is_group/endpoint đúng
                // cho các lượt gửi tiếp và threads() biết đây là nhóm.
                core.db.remember_conversation(&thread, "", "", "group");
                core.db.merge_group_ids(std::slice::from_ref(&thread));
            }
            let mut text = crate::chat::content_value_text(m.get("content"), &msg_type);
            if text.is_empty() {
                text = media_label(&msg_type).to_string();
            }
            if should_decode_text(&msg_type, &content_json, &text) {
                if let Some(decoded) = decode_action_text(&msg_type, &content_json, &text) {
                    if !decoded.trim().is_empty() {
                        text = decoded;
                    }
                }
            }
            if text.trim().is_empty() {
                text = media_label(&msg_type).to_string();
            }
            let ts = s("ts").parse::<i64>().unwrap_or(0);
            let msg_id = s("msgId");
            let cli_msg_id = s("cliMsgId");
            let raw_dname = s("dName");
            // Nhớ tên người gửi: uidFrom "0" / me_global = MÌNH (`effective_me_uid`), không phải idTo.
            let person = if mine { effective_me_uid.clone() } else { from.clone() };
            if !raw_dname.is_empty() && !person.is_empty() && person != "0" {
                core.db.remember_user(&person, &raw_dname);
            }
            // Tuyệt đối không đánh mất `uidFrom` khi push nhóm không kèm `dName`:
            // ưu tiên tên đã biết trong DB, fallback về chính `from` để `resolve_unknown_senders`
            // giải mã sang tên + avatar thật thay vì kẹt `? Thành viên`.
            let sender = if mine {
                raw_dname
            } else if !raw_dname.is_empty() {
                raw_dname
            } else if !from.is_empty() && from != "0" {
                core.db
                    .user_names()
                    .get(&from)
                    .filter(|n| !n.trim().is_empty())
                    .cloned()
                    .unwrap_or_else(|| from.clone())
            } else {
                String::new()
            };
            let lower_text = text.to_lowercase();
            if lower_text.contains("đã trở thành bạn bè")
                || lower_text.contains("đồng ý kết bạn")
                || lower_text.contains("đã kết bạn")
                || msg_type.contains("friend")
            {
                core.emit("friends-changed", json!({ "source": "msg", "thread_id": thread }));
            }
            let pin_action = content_json.contains("msginfo.actionlist") && {
                lower_text.contains("ghim") || lower_text.contains("pin")
            };
            let mid_opt = if msg_id.is_empty() { None } else { Some(msg_id.as_str()) };
            let cid_opt = if cli_msg_id.is_empty() { None } else { Some(cli_msg_id.as_str()) };
            let sender_uid = if mine {
                effective_me_uid.clone()
            } else {
                from.clone()
            };
            let inserted = core.db.cache_message_with_uid(
                &thread,
                mine,
                &sender,
                &sender_uid,
                &text,
                ts,
                mid_opt,
                cid_opt,
                &msg_type,
                &content_json,
            );
            let retimed = !matches!(msg_type.as_str(), "chat.delete" | "chat.undo" | "recall")
                && core.db.adopt_server_ts(&thread, mid_opt, ts);
            if retimed && !inserted {
                core.emit(
                    "chat-event",
                    json!({"type": "retime", "thread_id": thread, "msgId": msg_id, "cliMsgId": cli_msg_id, "ts": ts}),
                );
            }
            // Registry hội thoại cập nhật theo tin realtime (thread lạ/OA chưa
            // từng sync cũng có mặt trong `threads()`); notice xoá tin hoặc tin
            // đã bị xoá/ẩn/thu hồi trước đó tuyệt đối không được ghi đè văn bản gốc lên preview.
            if msg_type != "chat.delete"
                && !core.db.is_message_deleted(&thread, mid_opt, cid_opt, ts)
                && !core.db.is_message_trashed_or_hidden(&thread, mid_opt, cid_opt, ts)
            {
                let already_recalled = !inserted
                    && crate::chat::is_message_recalled_in_db(&core.db, &thread, mid_opt, cid_opt);
                let (eff_label, eff_type): (String, &str) = if already_recalled {
                    ("Tin nhắn đã được thu hồi".to_string(), "chat.undo")
                } else {
                    (text.chars().take(120).collect(), msg_type.as_str())
                };
                core.db.update_conversation_last(
                    &thread,
                    "",
                    &eff_label,
                    eff_type,
                    ts,
                    &msg_id,
                    &cli_msg_id,
                );
                if force_oa || crate::chat::content_hints_oa(&msg_type, &content_json) {
                    core.db.hint_oa_if_unknown(&thread);
                }
            }
            if mine {
                // Tin trả lời đồng bộ từ thiết bị khác của chính mình: TUYỆT ĐỐI không tăng unread,
                // nhưng chỉ xoá số chưa đọc cục bộ khi tin này là tin mới nhất (`ts >= last_ts`),
                // tránh replay `cmd 510/511` đẩy lại tin cũ của mình làm xoá unread của tin mới hơn.
                core.db.mark_thread_read_if_latest(&thread, ts);
            }
            if !inserted {
                continue;
            }
            if !mine {
                // Tin chưa đọc cục bộ: tăng bộ đếm registry (tin sau mốc đọc
                // mới tính — `bump_unread` tự guard theo `last_seen_ts`), để
                // số đếm sống qua restart kể cả UI không nạp threads.
                core.db.bump_unread(&thread, ts);
            }
            // Phát `chat-event` cho MỌI tin mới chèn vào DB (kể cả `mine == true` gửi từ
            // điện thoại vào My Documents / 1-1 / nhóm, thẻ cuộc gọi, bình chọn…) để đồng bộ
            // đa thiết bị tức thì và xoá cache RAM hội thoại (`handle_chat_event` đã chống trùng).
            core.emit(
                "chat-event",
                json!({
                    "type": "message",
                    "thread_id": thread.clone(),
                    "from": if mine { "me" } else { "them" },
                    "text": text,
                    "sender": sender,
                    "senderUid": if mine { effective_me_uid.clone() } else { from.clone() },
                    "ts": ts,
                    "msg_type": msg_type,
                    "content": content_json,
                    "msgId": msg_id,
                    "cliMsgId": cli_msg_id,
                    "is_group": is_group_push,
                }),
            );
            if pin_action {
                core.emit(
                    "chat-event",
                    json!({"type": "pin", "thread_id": thread}),
                );
            }
        }
    }

    // Trạng thái Đã nhận / Đã xem realtime (WS cmd 502 1-1 / cmd 522 nhóm; subCmd=2 là Seen):
    // - `delivereds[]`, `groupSeens[]`, `seens[]`, `seenMsgs[]`, `seenInfos[]`, hoặc trực tiếp trên `data`
    //   khi `cmd == 502 | 522` (Zalo 1-1 thường đẩy object thẳng trên `data`, dùng `realMsgId`, hoặc
    //   trả `idTo = me_uid` & `uidFrom = <partner>` khiến logic cũ bắt nhầm thread là chính mình!).
    let hdr_cmd = v.get("cmd").and_then(|x| x.as_u64()).unwrap_or(0) as u16;
    let hdr_sub = v.get("subCmd").and_then(|x| x.as_u64()).unwrap_or(0) as u8;
    let ws_debug = std::env::var_os("ZALUX_WS_DEBUG").is_some_and(|v| v == "1");
    let frame_is_seen = matches!((hdr_cmd, hdr_sub), (502, 2 | 3) | (522, 2 | 3) | (503, _));
    let frame_is_receipt = matches!(hdr_cmd, 502 | 503 | 522 | 523);

    // Đồng bộ trạng thái đã đọc từ thiết bị khác (`cmd 504 / 524` — `clearUnreads[]`):
    // khi người dùng đọc hội thoại trên điện thoại, server đẩy `clearUnreads` để PC xoá badge chưa đọc ngay.
    if let Some(arr) = data.get("clearUnreads").and_then(|x| x.as_array()) {
        for cu in arr {
            let tid = [
                cu.get("groupId"),
                cu.get("grid"),
                cu.get("threadId"),
                cu.get("idTo"),
            ]
            .into_iter()
            .map(id_str)
            .find(|s| !s.is_empty() && s != "0" && !is_me(s))
            .unwrap_or_default();
            if tid.is_empty() {
                continue;
            }
            let last_msg_id = id_str(cu.get("lastMsgId").or_else(|| cu.get("msgId")));
            if core.db.apply_read_watermark(&tid, &last_msg_id) {
                core.emit(
                    "chat-event",
                    json!({
                        "type": "clear_unread",
                        "thread_id": tid,
                        "last_msg_id": last_msg_id,
                    }),
                );
            }
        }
    }
    let now_ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);

    let parse_i64_pos = |val: Option<&Value>| -> i64 {
        val.and_then(|x| {
            x.as_i64()
                .or_else(|| x.as_str().and_then(|s| s.trim().parse::<i64>().ok()))
        })
        .filter(|&n| n > 0)
        .unwrap_or(0)
    };
    let unpack_item = |raw: &Value| -> Vec<Value> {
        let obj = match raw {
            Value::String(s) => serde_json::from_str::<Value>(s.trim()).unwrap_or(Value::Null),
            other => other.clone(),
        };
        if let Some(mi) = obj.get("msgInfos") {
            let parsed_mi = match mi {
                Value::String(s) => serde_json::from_str::<Value>(s.trim()).unwrap_or(Value::Null),
                other => other.clone(),
            };
            if let Some(arr) = parsed_mi
                .get("data")
                .and_then(Value::as_array)
                .or_else(|| parsed_mi.as_array())
            {
                if !arr.is_empty() {
                    let mut out = Vec::with_capacity(arr.len());
                    for sub in arr {
                        let mut merged = obj.clone();
                        if let (Some(dst), Some(src)) = (merged.as_object_mut(), sub.as_object()) {
                            for (k, v) in src {
                                dst.insert(k.clone(), v.clone());
                            }
                        }
                        out.push(merged);
                    }
                    return out;
                }
            }
        }
        if obj.is_object() {
            vec![obj]
        } else {
            Vec::new()
        }
    };

    let mut receipt_items: Vec<(Value, bool)> = Vec::new();
    for (key, key_seen) in [
        ("delivereds", false),
        ("groupSeens", true),
        ("seens", true),
        ("seenMsgs", true),
        ("seenInfos", true),
        ("seen", true),
    ] {
        if let Some(arr) = data.get(key).and_then(|x| x.as_array()) {
            for raw in arr {
                for item in unpack_item(raw) {
                    receipt_items.push((item, key_seen || frame_is_seen));
                }
            }
        }
    }
    // Nếu `cmd == 502/503/522/523` đẩy trực tiếp object biên nhận trên `data` (không bọc mảng `seens[]`):
    if receipt_items.is_empty() && frame_is_receipt && data.is_object() {
        for item in unpack_item(data) {
            receipt_items.push((item, frame_is_seen));
        }
    }
    if ws_debug && frame_is_receipt {
        let keys: Vec<&str> = data
            .as_object()
            .map(|m| m.keys().map(String::as_str).collect())
            .unwrap_or_default();
        eprintln!(
            "[live] receipt frame cmd={hdr_cmd} sub={hdr_sub} items={} keys={keys:?}",
            receipt_items.len()
        );
    }

    for (d, default_seen) in receipt_items {
        let is_seen = default_seen
            || d.get("seen")
                .and_then(|x| {
                    x.as_i64()
                        .or_else(|| x.as_bool().map(|b| if b { 1 } else { 0 }))
                        .or_else(|| x.as_str().and_then(|s| s.trim().parse::<i64>().ok()))
                })
                .unwrap_or(0)
                != 0
            || d.get("seenUids")
                .and_then(|x| x.as_array())
                .is_some_and(|a| !a.is_empty());
        // Chọn ID dương đầu tiên — tránh bug cũ `.get("msgId")` dính `"0"` bỏ qua `realMsgId`!
        let msg_id_num = [
            "realMsgId",
            "gMsgId",
            "msgId",
            "lastSeenMsgId",
            "seenMsgId",
            "lastMsgId",
            "deliverMsgId",
        ]
        .iter()
        .map(|k| parse_i64_pos(d.get(*k)))
        .find(|&n| n > 0)
        .unwrap_or(0);
        let cli_msg_id = id_str(d.get("cliMsgId").or_else(|| d.get("cMsgId")));
        let ts = ["ts", "mSTs", "actionTs", "seenTs", "time", "timestamp"]
            .iter()
            .map(|k| parse_i64_pos(d.get(*k)))
            .find(|&n| n > 0)
            .unwrap_or(0);
        let seen_uids: Vec<String> = d
            .get("seenUids")
            .and_then(|x| x.as_array())
            .map(|a| {
                a.iter()
                    .map(|v| id_str(Some(v)))
                    .filter(|s| !s.is_empty() && s != "0" && !is_me(s))
                    .collect()
            })
            .unwrap_or_default();
        let deliv_uids: Vec<String> = d
            .get("deliveredUids")
            .and_then(|x| x.as_array())
            .map(|a| {
                a.iter()
                    .map(|v| id_str(Some(v)))
                    .filter(|s| !s.is_empty() && s != "0" && !is_me(s))
                    .collect()
            })
            .unwrap_or_default();

        // Xác định đúng `thread_id`: ưu tiên groupId/grid; với 1-1 TUYỆT ĐỐI bỏ qua `me_uid` / `"0"`
        // để khi Zalo gửi `{uidFrom: <partner>, idTo: <me_uid>}` không bị bắt nhầm thread là chính mình!
        let pick_non_me = |keys: &[&str]| -> Option<String> {
            for k in keys {
                let s = id_str(d.get(*k));
                if !s.is_empty() && s != "0" && !is_me(&s) {
                    return Some(s);
                }
            }
            None
        };
        let thread = {
            let g = id_str(d.get("groupId").or_else(|| d.get("grid")));
            if !g.is_empty() && g != "0" {
                g
            } else if let Some(t) = pick_non_me(&["threadId", "tId", "idTo", "uidFrom", "fromUid", "uid"]) {
                t
            } else if let Some(u) = seen_uids.first().or_else(|| deliv_uids.first()) {
                u.clone()
            } else {
                String::new()
            }
        };
        if thread.is_empty() {
            continue;
        }
        let stamp = if ts > 0 { ts } else { now_ts };
        // Nếu gói 1-1 Seen không gửi kèm `msgId` lẫn `ts` (hoặc chỉ gửi `idTo`/`uidFrom`),
        // phát `ts = now_ts` để UI cập nhật ngay các tin đã gửi trước thời điểm đối phương đọc.
        let emit_ts = if ts > 0 {
            ts
        } else if msg_id_num == 0 && cli_msg_id.is_empty() {
            now_ts
        } else {
            0
        };
        if msg_id_num > 0 {
            if !seen_uids.is_empty() || !deliv_uids.is_empty() {
                for u in &seen_uids {
                    core.db.upsert_msg_status(&thread, u, msg_id_num, msg_id_num, stamp);
                }
                for u in &deliv_uids {
                    core.db.upsert_msg_status(&thread, u, 0, msg_id_num, stamp);
                }
            } else if !core.is_group(&thread) {
                core.db.upsert_msg_status(
                    &thread,
                    &thread,
                    if is_seen { msg_id_num } else { 0 },
                    msg_id_num,
                    stamp,
                );
            }
        }
        if ws_debug && frame_is_receipt {
            eprintln!(
                "[live] receipt item cmd={hdr_cmd} sub={hdr_sub} seen={is_seen} thread={thread} msg_id={msg_id_num} ts={emit_ts} raw={}",
                d.to_string().chars().take(240).collect::<String>()
            );
        }
        core.emit(
            "chat-event",
            json!({
                "type": if is_seen { "seen" } else { "delivered" },
                "thread_id": thread,
                "ts": emit_ts,
                "msg_id": msg_id_num,
                "cli_id": cli_msg_id,
                "seen_uids": seen_uids,
                "delivered_uids": deliv_uids,
            }),
        );
    }

    // `{"data":{"actions":[{"act_type":"typing"|"online_status","data":...}]}}`
    if let Some(arr) = data.get("actions").and_then(|x| x.as_array()) {
        for a in arr {
            let act_type = a.get("act_type").and_then(|x| x.as_str()).unwrap_or("");
            match act_type {
                "typing" => {
                    let raw = a.get("data").and_then(|x| x.as_str()).unwrap_or("");
                    if let Some(uid) = extract_quoted(raw, "uid") {
                        core.emit("chat-event", json!({"type": "typing", "thread_id": uid}));
                    }
                }
                "online_status" => {
                    let parsed = a
                        .get("data")
                        .and_then(|x| x.as_str().and_then(|s| serde_json::from_str::<Value>(s).ok()).or_else(|| Some(x.clone())))
                        .unwrap_or(Value::Null);
                    let uid = id_str(parsed.get("uid").or_else(|| parsed.get("userId")));
                    let last = parsed
                        .get("lastOnline")
                        .or_else(|| parsed.get("lastActionTime"))
                        .and_then(|x| x.as_i64().or_else(|| x.as_str()?.parse().ok()))
                        .unwrap_or(0);
                    if !uid.is_empty() {
                        core.emit(
                            "chat-event",
                            json!({"type": "presence", "thread_id": uid, "last_online": last}),
                        );
                    }
                }
                _ => {
                    if let Some((uid, alias, needs_refresh)) = extract_alias_control(a) {
                        if !uid.is_empty() {
                            core.update_alias_cache_entry(&uid, &alias);
                        }
                        core.emit(
                            "alias-changed",
                            json!({
                                "uid": uid,
                                "alias": alias,
                                "refresh": needs_refresh,
                                "source": act_type,
                            }),
                        );
                    } else if let Some(ev) = parse_group_event(a) {
                        dispatch_group_event(core, &effective_me_uid, &ev, act_type);
                    }
                }
            }
        }
    }
}

#[derive(Debug, Clone)]
struct ParsedGroupEvent {
    group_id: String,
    act: String,
    name: String,
    desc: String,
    avatar: String,
    total_member: i64,
    source_id: String,
    update_members: Vec<(String, String)>,
    ts: i64,
}

/// Nhận diện sự kiện nhóm realtime (cmd 603, `groupEvents[]`, `controls[]`: thêm/xóa thành viên,
/// rời nhóm, đổi tên, đổi mô tả `desc`, đổi ảnh đại diện, bổ nhiệm phó nhóm, cài đặt nhóm…).
fn parse_group_event(node: &Value) -> Option<ParsedGroupEvent> {
    let outer_act = node
        .get("act_type")
        .or_else(|| node.get("act"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let parsed_data = node
        .get("data")
        .and_then(|x| {
            x.as_str()
                .and_then(|s| serde_json::from_str::<Value>(s).ok())
                .or_else(|| Some(x.clone()))
        })
        .unwrap_or(Value::Null);
    let inner_act = parsed_data
        .get("act")
        .or_else(|| parsed_data.get("act_type"))
        .or_else(|| parsed_data.get("type"))
        .and_then(|v| match v {
            Value::String(s) => Some(s.trim().to_ascii_lowercase()),
            Value::Number(n) => Some(n.to_string()),
            _ => None,
        })
        .unwrap_or_default();
    let act = if !inner_act.is_empty() && inner_act != "group_event" {
        inner_act
    } else if !outer_act.is_empty() {
        outer_act
    } else {
        String::new()
    };

    let raw_gid = {
        let a = id_str(
            parsed_data
                .get("groupId")
                .or_else(|| parsed_data.get("grid"))
                .or_else(|| parsed_data.get("group_id")),
        );
        if !a.is_empty() {
            a
        } else {
            id_str(
                node.get("groupId")
                    .or_else(|| node.get("grid"))
                    .or_else(|| node.get("group_id")),
            )
        }
    };
    let gid = crate::chat::normalize_group_id(&raw_gid);
    if gid.is_empty() || gid == "0" {
        return None;
    }

    let mut update_members: Vec<(String, String)> = Vec::new();
    'member_keys: for key in ["updateMembers", "members", "memList", "memberIds"] {
        for src in [&parsed_data, node] {
            if let Some(arr) = src.get(key).and_then(Value::as_array) {
                for m in arr {
                    let (uid, dname) = match m {
                        Value::String(s) => (s.trim().to_string(), String::new()),
                        Value::Number(n) => (n.to_string(), String::new()),
                        _ => (
                            id_str(
                                m.get("id")
                                    .or_else(|| m.get("uid"))
                                    .or_else(|| m.get("userId")),
                            ),
                            m.get("dName")
                                .or_else(|| m.get("displayName"))
                                .or_else(|| m.get("zaloName"))
                                .or_else(|| m.get("name"))
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .trim()
                                .to_string(),
                        ),
                    };
                    if !uid.is_empty() || !dname.is_empty() {
                        if !update_members.iter().any(|(u, _)| !uid.is_empty() && u == &uid) {
                            update_members.push((uid, dname));
                        }
                    }
                }
            }
        }
        // Dừng ngay sau khoá ưu tiên cao nhất có dữ liệu (`updateMembers`) để không cộng dồn
        // toàn bộ danh sách `memberIds` hiện có của nhóm vào danh sách thành viên bị tác động.
        if !update_members.is_empty() {
            break 'member_keys;
        }
    }

    let is_known_group_act = matches!(
        act.as_str(),
        "group_event"
            | "update_group"
            | "join"
            | "join_appr"
            | "add_member"
            | "remove_member"
            | "leave"
            | "update"
            | "update_avatar"
            | "update_settings"
            | "add_admin"
            | "remove_admin"
            | "change_owner"
            | "new_link"
            | "block_member"
            | "unblock_member"
            | "destroy"
    ) || act.contains("group")
        || act.contains("member")
        || act.contains("admin");

    let has_group_meta = parsed_data.get("groupName").is_some()
        || parsed_data.get("gname").is_some()
        || parsed_data.get("desc").is_some()
        || parsed_data.get("gdesc").is_some()
        || parsed_data.get("avt").is_some()
        || parsed_data.get("fullAvt").is_some()
        || parsed_data.get("totalMember").is_some()
        || node.get("groupName").is_some()
        || node.get("desc").is_some()
        || !update_members.is_empty()
        || is_known_group_act;
    if !has_group_meta {
        return None;
    }

    let name = parsed_data
        .get("groupName")
        .or_else(|| parsed_data.get("gname"))
        .or_else(|| parsed_data.get("name"))
        .or_else(|| node.get("groupName"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let desc = parsed_data
        .get("desc")
        .or_else(|| parsed_data.get("gdesc"))
        .or_else(|| parsed_data.get("description"))
        .or_else(|| node.get("desc"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.eq_ignore_ascii_case("null"))
        .unwrap_or("")
        .to_string();
    let avatar = {
        let raw_av = parsed_data
            .get("fullAvt")
            .or_else(|| parsed_data.get("avt"))
            .or_else(|| parsed_data.get("avatar"))
            .or_else(|| node.get("avt"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        crate::chat::clean_media_url(raw_av)
    };
    let total_member = parsed_data
        .get("totalMember")
        .or_else(|| parsed_data.get("total"))
        .or_else(|| node.get("totalMember"))
        .and_then(|x| x.as_i64().or_else(|| x.as_str()?.parse().ok()))
        .unwrap_or(0);
    let source_id = {
        let a = id_str(
            parsed_data
                .get("sourceId")
                .or_else(|| parsed_data.get("creatorId"))
                .or_else(|| parsed_data.get("actorId")),
        );
        if !a.is_empty() {
            a
        } else {
            id_str(node.get("sourceId").or_else(|| node.get("creatorId")))
        }
    };
    let ts = parsed_data
        .get("time")
        .or_else(|| parsed_data.get("ts"))
        .or_else(|| node.get("time"))
        .or_else(|| node.get("ts"))
        .and_then(|x| x.as_i64().or_else(|| x.as_str()?.parse().ok()))
        .filter(|&v| v > 0)
        .unwrap_or_else(|| now_ms() as i64);

    Some(ParsedGroupEvent {
        group_id: gid,
        act,
        name,
        desc,
        avatar,
        total_member,
        source_id,
        update_members,
        ts,
    })
}

fn dispatch_group_event(
    core: &AppCore,
    effective_me_uid: &str,
    ev: &ParsedGroupEvent,
    source: &str,
) {
    let prev_name = core
        .db
        .conversation_name(&ev.group_id)
        .unwrap_or_default()
        .trim()
        .to_string();
    if !ev.name.is_empty() || !ev.avatar.is_empty() || ev.total_member > 0 {
        core.db
            .remember_group(&ev.group_id, &ev.name, &ev.avatar, ev.total_member);
        if ev.total_member > 0 {
            core.db.set_group_member_count(&ev.group_id, ev.total_member);
        }
    }
    core.db.merge_group_ids(std::slice::from_ref(&ev.group_id));

    let names_map = core.db.user_names();
    let is_me_actor = !ev.source_id.is_empty()
        && (ev.source_id == "0"
            || (!effective_me_uid.is_empty() && ev.source_id == effective_me_uid));
    let actor = if is_me_actor {
        "bạn".to_string()
    } else if !ev.source_id.is_empty() {
        names_map
            .get(&ev.source_id)
            .filter(|s| !s.trim().is_empty())
            .cloned()
            .unwrap_or_else(|| "Quản trị viên".to_string())
    } else {
        "Quản trị viên".to_string()
    };
    let actor_cap = if is_me_actor {
        "Bạn".to_string()
    } else {
        actor.clone()
    };
    let member_list = ev
        .update_members
        .iter()
        .filter_map(|(uid, dn)| {
            if !dn.trim().is_empty() {
                Some(dn.trim().to_string())
            } else if !uid.is_empty() {
                if !effective_me_uid.is_empty() && uid == effective_me_uid {
                    Some("Bạn".to_string())
                } else {
                    names_map
                        .get(uid)
                        .filter(|s| !s.trim().is_empty())
                        .cloned()
                }
            } else {
                None
            }
        })
        .collect::<Vec<_>>()
        .join(", ");

    let notice_text: Option<String> = match ev.act.as_str() {
        "remove_member" => Some(if member_list.is_empty() {
            format!("{actor_cap} đã xóa một thành viên khỏi nhóm.")
        } else {
            format!("{member_list} được {actor} xóa khỏi nhóm.")
        }),
        "leave" => Some(if member_list.is_empty() {
            format!("{actor_cap} đã rời khỏi nhóm.")
        } else {
            format!("{member_list} đã rời khỏi nhóm.")
        }),
        "join" | "add_member" | "join_appr" => Some(if member_list.is_empty() {
            format!("{actor_cap} vừa thêm thành viên vào nhóm.")
        } else if !ev.source_id.is_empty()
            && !ev.update_members.iter().any(|(u, _)| u == &ev.source_id)
        {
            format!("{member_list} được {actor} thêm vào nhóm.")
        } else {
            format!("{member_list} đã tham gia nhóm.")
        }),
        "add_admin" => Some(if member_list.is_empty() {
            format!("{actor_cap} đã bổ nhiệm phó nhóm.")
        } else {
            format!("{actor_cap} đã bổ nhiệm {member_list} làm phó nhóm.")
        }),
        "remove_admin" => Some(if member_list.is_empty() {
            format!("{actor_cap} đã gỡ quyền phó nhóm.")
        } else {
            format!("{actor_cap} đã gỡ quyền phó nhóm của {member_list}.")
        }),
        "change_owner" => Some(if member_list.is_empty() {
            "Nhóm đã thay đổi trưởng nhóm.".to_string()
        } else {
            format!("{member_list} đã trở thành trưởng nhóm mới.")
        }),
        "update_avatar" => Some(format!("{actor_cap} đã đổi ảnh đại diện nhóm.")),
        "update" | "update_group" => {
            let name_changed =
                !ev.name.is_empty() && (prev_name.is_empty() || prev_name != ev.name);
            if name_changed {
                Some(format!("{actor_cap} đã đổi tên nhóm thành \"{}\".", ev.name))
            } else if !ev.desc.is_empty() {
                Some(format!("{actor_cap} đã cập nhật mô tả nhóm."))
            } else if !ev.avatar.is_empty() {
                Some(format!("{actor_cap} đã đổi ảnh đại diện nhóm."))
            } else {
                None
            }
        }
        "new_link" => Some(format!("{actor_cap} đã cập nhật link tham gia nhóm.")),
        "update_settings" => Some(format!("{actor_cap} đã cập nhật cài đặt nhóm.")),
        "block_member" => Some(if member_list.is_empty() {
            format!("{actor_cap} đã chặn một thành viên khỏi nhóm.")
        } else {
            format!("{member_list} đã bị {actor} chặn khỏi nhóm.")
        }),
        "destroy" => Some("Nhóm đã bị giải tán.".to_string()),
        _ => None,
    };

    if let Some(txt) = notice_text {
        let mid = format!("ge-{}-{}-{}", ev.group_id, ev.act, ev.ts);
        let content_json = json!({
            "act": ev.act,
            "groupId": ev.group_id,
            "groupName": ev.name,
            "desc": ev.desc,
            "avatar": ev.avatar,
            "sourceId": ev.source_id,
            "totalMember": ev.total_member,
        })
        .to_string();
        let inserted = core.db.cache_message_with_uid(
            &ev.group_id,
            is_me_actor,
            &actor_cap,
            &ev.source_id,
            &txt,
            ev.ts,
            Some(&mid),
            Some(&mid),
            "group.event",
            &content_json,
        );
        if inserted {
            core.db.update_conversation_last(
                &ev.group_id,
                "group",
                &txt,
                "group.event",
                ev.ts,
                &mid,
                &mid,
            );
            core.emit(
                "chat-event",
                json!({
                    "type": "message",
                    "thread_id": ev.group_id,
                    "from": if is_me_actor { "me" } else { "them" },
                    "text": txt,
                    "sender": actor_cap,
                    "senderUid": ev.source_id,
                    "ts": ev.ts,
                    "msg_type": "group.event",
                    "content": content_json,
                    "msgId": mid,
                    "cliMsgId": mid,
                    "is_group": true,
                }),
            );
        }
    }

    core.emit(
        "group-changed",
        json!({
            "group_id": ev.group_id,
            "name": ev.name,
            "desc": ev.desc,
            "avatar": ev.avatar,
            "total": ev.total_member,
            "act": ev.act,
            "source": source,
        }),
    );
}

/// Nhận diện gói điều khiển đổi/xoá tên gợi nhớ (`alias`) từ điện thoại hoặc thiết bị khác.
/// Trả về `(uid, alias_moi, needs_refresh)` nếu gói là sự kiện alias.
fn extract_alias_control(content: &Value) -> Option<(String, String, bool)> {
    let act = content
        .get("act_type")
        .or_else(|| content.get("act"))
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let parsed_data = content
        .get("data")
        .and_then(|x| {
            x.as_str()
                .and_then(|s| serde_json::from_str::<Value>(s).ok())
                .or_else(|| Some(x.clone()))
        })
        .unwrap_or(Value::Null);
    let has_alias_field = content.get("alias").is_some() || parsed_data.get("alias").is_some();
    let is_alias_act = act.contains("alias") || act == "change_alias" || act == "remove_alias";
    if !is_alias_act && !has_alias_field {
        return None;
    }
    let uid = {
        let a = id_str(
            parsed_data
                .get("friendId")
                .or_else(|| parsed_data.get("userId"))
                .or_else(|| parsed_data.get("uid"))
                .or_else(|| parsed_data.get("id")),
        );
        if !a.is_empty() {
            a
        } else {
            id_str(
                content
                    .get("friendId")
                    .or_else(|| content.get("userId"))
                    .or_else(|| content.get("uid")),
            )
        }
    };
    let alias = if act.contains("remove") || act.contains("delete") {
        String::new()
    } else {
        parsed_data
            .get("alias")
            .or_else(|| content.get("alias"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string()
    };
    let needs_refresh = uid.is_empty() || (alias.is_empty() && !act.contains("remove") && !act.contains("delete"));
    Some((uid, alias, needs_refresh))
}

/// Id Zalo có thể là chuỗi hoặc number (`uidFrom/idTo/msgId`) → chuỗi.
fn id_str(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.trim().to_string(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

/// Rút `destId` / `uidTo` / `uidFrom` (bỏ qua chính mình `me_uid`) từ mảng hoặc object JSON
/// của sự kiện `chat.delete` (vd. xoá tin từ điện thoại trên hội thoại 1-1, nhóm hoặc Cloud).
fn delete_target_thread_from_content(content: &str, me_uid: &str) -> Option<String> {
    let root = parse_jsonish(content)?;
    let items: Vec<&Value> = if let Some(arr) = root.as_array() {
        arr.iter().collect()
    } else if root.is_object() {
        vec![&root]
    } else {
        return None;
    };
    for item in items {
        for key in ["groupId", "grid", "destId", "uidTo", "uidFrom", "ownerId"] {
            let s = id_str(item.get(key));
            if !s.is_empty() && s != "0" && (me_uid.is_empty() || s != me_uid) {
                return Some(s);
            }
        }
    }
    None
}

/// Map chuẩn `rType` số từ máy chủ sang mã `rIcon` hiển thị.
fn r_type_to_icon(r_type: i64) -> &'static str {
    match r_type {
        0 => ":>",
        1 => "--b",
        2 => ":-(( ",
        3 => "/-strong",
        4 => "/-weak",
        5 => "/-heart",
        6 | 32 => ":o",
        7 => ":')",
        8 => ":-*",
        16 => ":((",
        20 => ":-h",
        21 => "x-)",
        22 => "8-)",
        23 => ";-d",
        26 => "b-)",
        29 => ";xx",
        30 => ":--|",
        35 => "p-(",
        36 => ":-bye",
        38 => "|-)",
        39 => ":wipe",
        42 => ":-dig",
        44 => "&-(",
        45 => ";-)",
        46 => ":handclap",
        47 => ">-|",
        51 => ";-/",
        52 => ";-x",
        53 => ":-o",
        54 => ";-s",
        60 => ";-a",
        61 => ":-<",
        62 => ":))",
        63 => "$-)",
        65 => "/-break",
        66 => "/-shit",
        67 => "/-li",
        68 => "/-ok",
        69 => "/-v",
        70 => "/-thanks",
        71 => "/-punch",
        72 => "/-share",
        73 => "_()_",
        98 => "/-coffee",
        99 => "/-beer",
        120 => "/-rose",
        121 => "/-fade",
        126 => "/-bd",
        127 => "/-bome",
        131 => "/-no",
        132 => "/-bad",
        133 => "/-loveu",
        _ => "",
    }
}

/// Lấy giá trị sau `"key":"…"` trong một chuỗi JSON không hoàn chỉnh.
fn extract_quoted(raw: &str, key: &str) -> Option<String> {
    let pat = format!("\"{key}\":\"");
    let i = raw.find(&pat)? + pat.len();
    let rest = &raw[i..];
    let end = rest.find('"')?;
    Some(rest[..end].to_string())
}

/// Ngủ backoff nhưng dừng sớm khi generation đổi (logout/login mới).
async fn sleep_backoff(core: &AppCore, generation: u64, secs: u64) -> bool {
    let deadline = Instant::now() + Duration::from_secs(secs);
    loop {
        if core.current_live_generation() != generation {
            return false;
        }
        let now = Instant::now();
        if now >= deadline {
            return true;
        }
        let step = (deadline - now).min(GEN_POLL);
        tokio::time::sleep(step).await;
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Trích `(fileId, fileUrl)` từ gói control `act_type = "file_done"`.
/// Hỗ trợ cả `data` dạng JSON object lẫn chuỗi JSON lồng nhau, và khoá `url`/`fileUrl`.
pub(crate) fn extract_file_done_fields(content: &Value) -> Option<(String, String)> {
    let data_owned: Value;
    let data = match content.get("data") {
        Some(Value::String(s)) => {
            data_owned = parse_jsonish(s).unwrap_or(Value::Null);
            &data_owned
        }
        Some(v) => v,
        None => &Value::Null,
    };
    let file_id = content
        .get("fileId")
        .or_else(|| data.get("fileId"))
        .map(|x| match x {
            Value::String(s) => s.trim().to_string(),
            Value::Number(n) => n.to_string(),
            _ => String::new(),
        })
        .unwrap_or_default();
    let url = data
        .get("url")
        .or_else(|| data.get("fileUrl"))
        .or_else(|| content.get("url"))
        .or_else(|| content.get("fileUrl"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_string();
    if file_id.is_empty() || url.is_empty() {
        return None;
    }
    Some((file_id, url))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let seq = SEQ.fetch_add(1, Ordering::SeqCst);
            let path = std::env::temp_dir().join(format!(
                "zalo-app-live-{tag}-{}-{seq}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).expect("temp dir");
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn core_with_events() -> (
        AppCore,
        tokio::sync::mpsc::UnboundedReceiver<(String, Value)>,
        TempDir,
    ) {
        let dir = TempDir::new("core");
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let core = AppCore::new(dir.0.clone(), tx).expect("AppCore::new");
        core.ctx.lock().unwrap().uid = Some("me1".into());
        (core, rx, dir)
    }

    #[test]
    fn build_urls_uses_pc_version_and_filters_empty() {
        let urls = build_urls(&[
            "wss://a.example/".to_string(),
            "  ".to_string(),
            " wss://b.example ".to_string(),
        ]);
        assert_eq!(urls.len(), 2);
        assert!(
            urls[0].starts_with("wss://a.example/?zpw_ver=690&zpw_type=23&t="),
            "url0={}",
            urls[0]
        );
        assert!(
            urls[1].starts_with("wss://b.example/?zpw_ver=690&zpw_type=23&t="),
            "url1={}",
            urls[1]
        );
    }

    #[test]
    fn extract_quoted_finds_uid() {
        let raw = r#""uid":"1000000000000000004", "ts": "1793240667250", "isPC":0"#;
        assert_eq!(
            extract_quoted(raw, "uid").as_deref(),
            Some("1000000000000000004")
        );
        assert!(extract_quoted("không có", "uid").is_none());
    }

    #[test]
    fn incoming_message_is_cached_and_emitted() {
        let (core, mut rx, _dir) = core_with_events();
        let v = json!({"data": {"msgs": [{
            "uidFrom": "friend1",
            "idTo": "0",
            "msgType": "webchat",
            "content": "xin chào",
            "ts": "1700000000000",
            "msgId": "m1",
            "dName": "An",
        }]}});
        dispatch_chat(&core, "me1", &v);

        let (event, payload) = rx.try_recv().expect("phải emit chat-event");
        assert_eq!(event, "chat-event");
        assert_eq!(payload["type"], "message");
        assert_eq!(payload["thread_id"], "friend1");
        assert_eq!(payload["from"], "them");
        assert_eq!(payload["text"], "xin chào");
        assert_eq!(payload["sender"], "An");
        assert_eq!(payload["ts"], 1_700_000_000_000i64);
        assert_eq!(payload["msg_type"], "webchat");
        assert_eq!(payload["content"], "xin chào");

        let page = core.db.history("friend1", None, None, 10).expect("history");
        assert_eq!(page.len(), 1);
        assert_eq!(page[0]["from"], "them");
        assert_eq!(page[0]["text"], "xin chào");

        // Tin đến khi thread không mở: registry tăng số chưa đọc để sống qua
        // refresh/restart. Tin của mình thì không.
        let row = core
            .db
            .conversations()
            .into_iter()
            .find(|r| r.id == "friend1")
            .expect("registry phải có dòng");
        assert_eq!(row.unread, 1, "tin `them` phải bump unread registry");
    }

    #[test]
    fn own_message_is_cached_and_emitted_without_bumping_unread() {
        let (core, mut rx, _dir) = core_with_events();
        let v = json!({"data": {"msgs": [{
            "uidFrom": "0",
            "idTo": "friend1",
            "msgType": "webchat",
            "content": "tôi gửi từ điện thoại",
            "ts": "1700000001000",
            "msgId": "m2",
            "dName": "Tôi",
        }]}});
        dispatch_chat(&core, "me1", &v);

        let (ev, payload) = rx
            .try_recv()
            .expect("tin gửi từ thiết bị khác phải emit để đồng bộ UI + cache");
        assert_eq!(ev, "chat-event");
        assert_eq!(payload["thread_id"], "friend1");
        assert_eq!(payload["from"], "me");
        assert_eq!(payload["text"], "tôi gửi từ điện thoại");
        let page = core.db.history("friend1", None, None, 10).expect("history");
        assert_eq!(page.len(), 1);
        assert_eq!(page[0]["from"], "me");
        assert_eq!(page[0]["text"], "tôi gửi từ điện thoại");
        let row = core
            .db
            .conversations()
            .into_iter()
            .find(|r| r.id == "friend1")
            .expect("registry phải có dòng");
        assert_eq!(row.unread, 0, "tin của mình không tính chưa đọc");
    }

    #[test]
    fn group_push_is_cached_under_group_thread_not_sender() {
        // Trước đây thread = uidFrom (người gửi) khi mình không phải người
        // gửi → tin nhóm bị cache nhầm sang thread người dùng, group thread
        // trống + tên không bao giờ có dName tin cuối. msgKey `group/<gid>`
        // là nguồn nhận diện chính của app PC.
        let (core, mut rx, _dir) = core_with_events();
        let v = json!({"data": {"msgs": [{
            "uidFrom": "1000000000000000001",
            "idTo": "2000000000000000001",
            "msgKey": "group/2000000000000000001",
            "msgType": "webchat",
            "content": "họp lúc 9h",
            "ts": "1700000002000",
            "msgId": "m3",
            "cliMsgId": "c3",
            "dName": "Bình",
        }]}});
        dispatch_chat(&core, "me1", &v);

        let (event, payload) = rx.try_recv().expect("phải emit chat-event");
        assert_eq!(event, "chat-event");
        assert_eq!(payload["thread_id"], "2000000000000000001");
        assert_eq!(payload["from"], "them");
        assert_eq!(payload["sender"], "Bình");

        let page = core
            .db
            .history("2000000000000000001", None, None, 10)
            .expect("history");
        assert_eq!(page.len(), 1, "tin nhóm phải nằm trong thread nhóm");
        assert_eq!(page[0]["sender"], "Bình");
        // Thread người gửi không được có tin (không cache nhầm).
        assert!(core.db.history("1000000000000000001", None, None, 10).unwrap().is_empty());
        // Registry: loại hội thoại + id nhóm để `is_group` nhận đúng id số.
        let row = core
            .db
            .conversations()
            .into_iter()
            .find(|r| r.id == "2000000000000000001")
            .expect("registry phải có dòng nhóm");
        assert_eq!(row.conv_type, "group");
        assert!(core.db.group_ids().contains("2000000000000000001"));
    }

    #[test]
    fn group_push_known_registry_routes_by_idto_without_msgkey() {
        // Nhóm đã vào registry (getlg/preload/sync): idTo là gid đủ để định
        // tuyến, kể cả push không có msgKey.
        let (core, mut rx, _dir) = core_with_events();
        core.db.merge_group_ids(&["2000000000000000001".to_string()]);
        let v = json!({"data": {"msgs": [{
            "uidFrom": "0",
            "idTo": "2000000000000000001",
            "msgType": "webchat",
            "content": "mình gửi vào nhóm",
            "ts": "1700000003000",
            "msgId": "m4",
        }]}});
        dispatch_chat(&core, "me1", &v);
        let (_, payload) = rx
            .try_recv()
            .expect("tin của mình trong nhóm phải emit để đồng bộ đa thiết bị");
        assert_eq!(payload["thread_id"], "2000000000000000001");
        assert_eq!(payload["from"], "me");
        assert_eq!(
            core.db.history("2000000000000000001", None, None, 10).unwrap().len(),
            1,
            "tin của mình trong nhóm phải cache đúng thread nhóm"
        );
    }

    #[test]
    fn onetoone_push_with_long_numeric_uid_not_misrouted() {
        // uid Zalo có thể 18–19 chữ số (probe-results.md) — KHÔNG được đoán
        // nhóm theo độ dài id: tin 1-1 vẫn phải về thread người đối thoại.
        let (core, mut _rx, _dir) = core_with_events();
        let v = json!({"data": {"msgs": [{
            "uidFrom": "1000000000000000001",
            "idTo": "me1",
            "msgType": "webchat",
            "content": "chào bạn",
            "ts": "1700000004000",
            "msgId": "m5",
            "dName": "Long",
        }]}});
        dispatch_chat(&core, "me1", &v);
        let page = core.db.history("1000000000000000001", None, None, 10).unwrap();
        assert_eq!(page.len(), 1, "1-1 vẫn cache theo người đối thoại");
        assert_eq!(page[0]["sender"], "Long");
        // Không được tự phong là nhóm.
        assert!(!core.db.group_ids().contains("1000000000000000001"));
    }

    #[test]
    fn typing_action_emits_thread() {
        let (core, mut rx, _dir) = core_with_events();
        let v = json!({"data": {"actions": [{
            "act_type": "typing",
            "data": r#""uid":"friend1", "ts": "1793240667250", "isPC":0"#,
        }]}});
        dispatch_chat(&core, "me1", &v);

        let (event, payload) = rx.try_recv().expect("phải emit typing");
        assert_eq!(event, "chat-event");
        assert_eq!(payload["type"], "typing");
        assert_eq!(payload["thread_id"], "friend1");
    }

    #[test]
    fn delivered_and_seen_emit_thread_ts() {
        let (core, mut rx, _dir) = core_with_events();
        let v = json!({"data": {
            "delivereds": [{"idTo": "friend1", "ts": "111"}],
            "seens": [{"uidFrom": "friend2", "ts": "222"}],
        }});
        dispatch_chat(&core, "me1", &v);

        let (_, d) = rx.try_recv().expect("delivered");
        assert_eq!(d["type"], "delivered");
        assert_eq!(d["thread_id"], "friend1");
        assert_eq!(d["ts"], 111);
        let (_, s) = rx.try_recv().expect("seen");
        assert_eq!(s["type"], "seen");
        assert_eq!(s["thread_id"], "friend2");
        assert_eq!(s["ts"], 222);
    }

    #[test]
    fn seen_1on1_handles_real_msg_id_idto_is_me_and_cmd_502_sub_2() {
        let (core, mut rx, _dir) = core_with_events();
        // Trường hợp 1: Zalo gửi `idTo = me1` (chính mình), `uidFrom = dola_uid`, `msgId = "0"`, `realMsgId = "900123"`.
        let v1 = json!({
            "cmd": 502,
            "subCmd": 2,
            "data": {
                "uidFrom": "dola_uid",
                "idTo": "me1",
                "msgId": "0",
                "realMsgId": "900123"
            }
        });
        dispatch_chat(&core, "me1", &v1);
        let (_, ev1) = rx.try_recv().expect("cmd 502 sub 2 seen");
        assert_eq!(ev1["type"], "seen");
        assert_eq!(ev1["thread_id"], "dola_uid");
        assert_eq!(ev1["msg_id"], 900123);
        let rows = core.db.list_msg_status("dola_uid");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].1, 900123);

        // Trường hợp 2: `delivereds[]` dưới `cmd=502, subCmd=2` không có trường `seen` nhưng subCmd=2 đã là Seen.
        let v2 = json!({
            "cmd": 502,
            "subCmd": 2,
            "data": {
                "delivereds": [
                    "{\"idTo\":\"dola_uid\",\"realMsgId\":\"900555\"}"
                ]
            }
        });
        dispatch_chat(&core, "me1", &v2);
        let (_, ev2) = rx.try_recv().expect("cmd 502 sub 2 stringified item");
        assert_eq!(ev2["type"], "seen");
        assert_eq!(ev2["thread_id"], "dola_uid");
        assert_eq!(ev2["msg_id"], 900555);
    }

    #[test]
    fn reaction_rtype_fallback_handles_haha_zero_angry_20_dislike_4_and_remove_neg1() {
        assert_eq!(r_type_to_icon(0), ":>");
        assert_eq!(r_type_to_icon(20), ":-h");
        assert_eq!(r_type_to_icon(4), "/-weak");
        assert_eq!(r_type_to_icon(1), "--b");
        assert_eq!(r_type_to_icon(8), ":-*");
        assert_eq!(r_type_to_icon(29), ";xx");
        assert_eq!(r_type_to_icon(-1), "");

        // WS cmd=612 chỉ gửi rType=0 (HAHA) không kèm rIcon → PHẢI giải thành ":>" và removed=false!
        let (core, mut rx, _dir) = core_with_events();
        let v = json!({
            "cmd": 612,
            "subCmd": 0,
            "data": {
                "reacts": [{
                    "msgId": "act_haha_1",
                    "uidFrom": "friend1",
                    "idTo": "0",
                    "content": "{\"rMsg\":[{\"gMsgID\":\"7001\",\"cMsgID\":\"c1\"}],\"rIcon\":\"\",\"rType\":0,\"source\":6}"
                }]
            }
        });
        dispatch_chat(&core, "me1", &v);
        let (_, ev) = rx.try_recv().expect("reaction event");
        assert_eq!(ev["type"], "reaction");
        assert_eq!(ev["icon"], ":>");
        assert_eq!(ev["removed"], false);
    }

    #[test]
    fn cmd_504_clear_unreads_emits_clear_unread_event() {
        let (core, mut rx, _dir) = core_with_events();
        let v = json!({
            "cmd": 504,
            "subCmd": 0,
            "data": {
                "clearUnreads": [
                    {"idTo": "friend9", "lastMsgId": "88001"}
                ]
            }
        });
        dispatch_chat(&core, "me1", &v);
        let (_, ev) = rx.try_recv().expect("clear_unread");
        assert_eq!(ev["type"], "clear_unread");
        assert_eq!(ev["thread_id"], "friend9");
        assert_eq!(ev["last_msg_id"], "88001");
    }

    #[test]
    fn stale_clear_unreads_watermark_does_not_wipe_newer_unread_messages() {
        let (core, mut rx, _dir) = core_with_events();
        // Hội thoại khác có 2 tin chưa đọc (msgId 90002, 90003).
        for (mid, ts, txt) in [("90002", 20_000i64, "Tin 1"), ("90003", 30_000i64, "Tin 2")] {
            let msg = json!({
                "cmd": 501,
                "subCmd": 0,
                "data": {
                    "msgs": [{
                        "uidFrom": "friend_other",
                        "idTo": "me1",
                        "dName": "Bạn khác",
                        "msgId": mid,
                        "cliMsgId": format!("c_{mid}"),
                        "ts": ts,
                        "msgType": "webchat",
                        "content": txt
                    }]
                }
            });
            dispatch_chat(&core, "me1", &msg);
        }
        while rx.try_recv().is_ok() {}
        assert_eq!(
            core.db.conversations().into_iter().find(|c| c.id == "friend_other").unwrap().unread,
            2
        );

        // Server đẩy clearUnreads với mốc cũ 90001 (< 90003): KHÔNG được xoá unread và KHÔNG phát clear_unread.
        let stale = json!({
            "cmd": 510,
            "subCmd": 1,
            "data": {
                "clearUnreads": [
                    {"idTo": "friend_other", "lastMsgId": "90001"}
                ]
            }
        });
        dispatch_chat(&core, "me1", &stale);
        assert!(
            rx.try_recv().is_err(),
            "clearUnreads mốc cũ không được phát sự kiện clear_unread"
        );
        assert_eq!(
            core.db.conversations().into_iter().find(|c| c.id == "friend_other").unwrap().unread,
            2,
            "clearUnreads mốc cũ không được xoá badge chưa đọc"
        );

        // Khi mốc đọc thực sự đạt tới tin mới nhất (90003): PHẢI xoá unread và phát clear_unread.
        let fresh = json!({
            "cmd": 504,
            "subCmd": 0,
            "data": {
                "clearUnreads": [
                    {"idTo": "friend_other", "lastMsgId": "90003"}
                ]
            }
        });
        dispatch_chat(&core, "me1", &fresh);
        let (_, ev) = rx.try_recv().expect("clear_unread khi mốc >= last_msg_id");
        assert_eq!(ev["type"], "clear_unread");
        assert_eq!(ev["thread_id"], "friend_other");
        assert_eq!(
            core.db.conversations().into_iter().find(|c| c.id == "friend_other").unwrap().unread,
            0
        );
    }

    #[test]
    fn replayed_old_own_message_does_not_clear_newer_unread() {
        let (core, mut rx, _dir) = core_with_events();
        // Hội thoại có tin mới của đối phương ở ts = 50_000 -> unread = 1.
        let incoming = json!({
            "cmd": 501,
            "subCmd": 0,
            "data": {
                "msgs": [{
                    "uidFrom": "friend_replay",
                    "idTo": "me1",
                    "dName": "Bạn",
                    "msgId": "91005",
                    "cliMsgId": "c_91005",
                    "ts": 50_000,
                    "msgType": "webchat",
                    "content": "Tin mới chưa đọc"
                }]
            }
        });
        dispatch_chat(&core, "me1", &incoming);
        while rx.try_recv().is_ok() {}
        assert_eq!(
            core.db.conversations().into_iter().find(|c| c.id == "friend_replay").unwrap().unread,
            1
        );

        // WS cmd 510 replay lại tin cũ của chính mình ở ts = 10_000 (< 50_000).
        let old_mine = json!({
            "cmd": 510,
            "subCmd": 1,
            "data": {
                "msgs": [{
                    "uidFrom": "me1",
                    "idTo": "friend_replay",
                    "msgId": "91001",
                    "cliMsgId": "c_91001",
                    "ts": 10_000,
                    "msgType": "webchat",
                    "content": "Tin cũ của tôi"
                }]
            }
        });
        dispatch_chat(&core, "me1", &old_mine);
        assert_eq!(
            core.db.conversations().into_iter().find(|c| c.id == "friend_replay").unwrap().unread,
            1,
            "replay tin cũ của mình không được xoá unread của tin đối phương mới hơn"
        );
    }

    #[test]
    fn chat_reaction_in_message_stream_applies_reaction_instead_of_caching_bubble() {
        let (core, mut rx, _dir) = core_with_events();
        assert!(core.db.cache_message(
            "friend1",
            "me",
            "Tôi",
            "Tin gốc",
            1_000,
            Some("75001"),
            Some("c75001"),
            "webchat",
            ""
        ));
        let v = json!({
            "cmd": 501,
            "subCmd": 0,
            "data": {
                "msgs": [{
                    "msgId": "act_stream_1",
                    "uidFrom": "friend1",
                    "idTo": "0",
                    "msgType": "chat.reaction",
                    "content": "{\"rMsg\":[{\"gMsgID\":\"75001\",\"cMsgID\":\"c75001\"}],\"rIcon\":\"/-heart\",\"rType\":5,\"source\":6}",
                    "ts": "2000"
                }]
            }
        });
        dispatch_chat(&core, "me1", &v);
        let (_, ev) = rx.try_recv().expect("reaction from chat.reaction stream");
        assert_eq!(ev["type"], "reaction");
        assert_eq!(ev["thread_id"], "friend1");
        assert_eq!(ev["msg_id"], "75001");
        assert_eq!(ev["icon"], "/-heart");
        let hist = core.db.history("friend1", None, None, 10).unwrap();
        assert_eq!(hist.len(), 1, "chat.reaction không được tạo thành bong bóng tin nhắn rác");
        assert_eq!(hist[0]["reactions"]["/-heart"], json!(["friend1"]));
    }

    #[test]
    fn delete_action_removes_target_and_skips_notice() {
        let (core, mut rx, _dir) = core_with_events();
        assert!(core.db.cache_message(
            "friend1",
            "them",
            "An",
            "tin bị xoá",
            1_000,
            Some("8434473835257"),
            Some("c1"),
            "webchat",
            ""
        ));
        let v = json!({"data": {"msgs": [{
            "uidFrom": "friend1",
            "idTo": "0",
            "msgType": "chat.delete",
            "content": [{
                "actionType": 0,
                "clientDelMsgId": 987654321,
                "globalDelMsgId": 8434473835257i64,
                "type": 1,
                "uidFrom": 1,
                "uidTo": 2
            }],
            "ts": "1700000002000",
            "msgId": "d1",
            "dName": "An",
        }]}});
        dispatch_chat(&core, "me1", &v);

        let (event, payload) = rx.try_recv().expect("chat.delete phải emit delete");
        assert_eq!(event, "chat-event");
        assert_eq!(payload["type"], "delete");
        assert_eq!(payload["thread_id"], "friend1");
        let ids = payload["ids"].as_array().expect("ids là mảng");
        assert!(ids.iter().any(|v| v == "8434473835257"), "ids={ids:?}");
        assert!(ids.iter().any(|v| v == "987654321"), "ids={ids:?}");
        assert!(rx.try_recv().is_err(), "chat.delete không được emit bubble");
        let page = core.db.history("friend1", None, None, 10).expect("history");
        assert!(page.is_empty(), "target/notice còn trong history: {page:?}");
        let count: i64 = core
            .db
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE thread_id='friend1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count, 0, "notice chat.delete không được cache");
    }

    #[test]
    fn reaction_object_content_and_numeric_ids_are_normalized() {
        let (core, mut rx, _dir) = core_with_events();
        assert!(core.db.cache_message(
            "friend1",
            "them",
            "An",
            "tin",
            1_000,
            Some("12345"),
            Some("c1"),
            "webchat",
            ""
        ));
        // `content` là object (không phải chuỗi JSON), uid/id là number.
        let v = json!({"data": {"reacts": [{
            "uidFrom": 111,
            "idTo": 0,
            "content": {"rIcon": "❤", "rType": 5, "rMsg": [{"gMsgID": 12345}]},
        }]}});
        dispatch_chat(&core, "me1", &v);

        let (event, p) = rx.try_recv().expect("phải emit reaction");
        assert_eq!(event, "chat-event");
        assert_eq!(p["type"], "reaction");
        assert_eq!(p["thread_id"], "111");
        assert_eq!(p["msg_id"], "12345");
        assert_eq!(p["icon"], "❤");
        assert_eq!(p["uid"], "111");
        assert_eq!(p["removed"], false);

        let page = core.db.history("friend1", None, None, 10).expect("history");
        assert_eq!(page[0]["reactions"]["❤"], json!(["111"]));
    }

    #[test]
    fn actionlist_message_is_decoded_and_emits_pin() {
        let (core, mut rx, _dir) = core_with_events();
        let content = json!({
            "action": "msginfo.actionlist",
            "description": "",
            "params": json!({
                "msg": {"vi": "%1$s đã ghim tin nhắn %2$s."},
                "highLightsV2": [{"dpn": "Dô La"}, {"dpn": "gì thế ku?"}]
            }).to_string()
        });
        let v = json!({"data": {"msgs": [{
            "uidFrom": "friend1",
            "idTo": "0",
            "msgType": "webchat",
            "content": content,
            "ts": "1700000003000",
            "msgId": "p1",
            "dName": "An",
        }]}});
        dispatch_chat(&core, "me1", &v);

        let (_, message) = rx.try_recv().expect("message");
        assert_eq!(message["type"], "message");
        assert_eq!(message["text"], "Dô La đã ghim tin nhắn gì thế ku.");
        let (_, pin) = rx.try_recv().expect("pin event");
        assert_eq!(pin["type"], "pin");
        assert_eq!(pin["thread_id"], "friend1");
    }

    #[test]
    fn session_expired_only_on_code_600() {
        assert!(is_session_expired(&json!({"error_code": 600})));
        assert!(!is_session_expired(&json!({"error_code": 0})));
        assert!(!is_session_expired(&json!({"error_code": "600"})));
        assert!(!is_session_expired(&json!({"data": {}})));
    }

    #[test]
    fn page_msgs_oa_notification_is_cached_marked_oa_and_emitted() {
        let (core, mut rx, _dir) = core_with_events();
        let v = json!({"data": {"pageMsgs": [{
            "uidFrom": "2159126269039524874",
            "idTo": "me1",
            "msgType": "chat.webcontent",
            "content": {
                "title": "Thời tiết hôm nay",
                "description": "TP.HCM nắng đẹp 32°C"
            },
            "ts": "1796579999000",
            "msgId": "oa_m1",
            "dName": "Thời Tiết",
        }]}});
        dispatch_chat(&core, "me1", &v);

        let (event, payload) = rx.try_recv().expect("pageMsgs phải emit chat-event");
        assert_eq!(event, "chat-event");
        assert_eq!(payload["thread_id"], "2159126269039524874");
        assert_eq!(payload["from"], "them");
        assert_eq!(payload["text"], "TP.HCM nắng đẹp 32°C");

        let row = core
            .db
            .conversations()
            .into_iter()
            .find(|r| r.id == "2159126269039524874")
            .expect("OA phải có trong registry");
        assert_eq!(row.conv_type, "oa");
        assert_eq!(row.unread, 1);
    }

    #[test]
    fn own_group_call_and_ended_notice_are_emitted_without_bumping_unread() {
        let (core, mut rx, _dir) = core_with_events();
        core.db.merge_group_ids(&["559422071561687871".to_string()]);
        let v = json!({"data": {"groupMsgs": [
            {
                "uidFrom": "0",
                "idTo": "559422071561687871",
                "msgType": "chat.recommended",
                "content": {
                    "action": "recommened.groupcall",
                    "title": "sendGroupCallMessage",
                    "description": "Cuộc gọi nhóm",
                    "params": "{\"callId\":1051743106,\"type\":1}"
                },
                "ts": "1796580001000",
                "msgId": "gc1"
            },
            {
                "uidFrom": "0",
                "idTo": "559422071561687871",
                "msgType": "webchat",
                "content": {
                    "action": "msginfo.actionlist",
                    "params": "{\"msg\":{\"vi\":\"Cuộc gọi nhóm đã kết thúc\"}}"
                },
                "ts": "1796580015000",
                "msgId": "gc2"
            }
        ]}});
        dispatch_chat(&core, "me1", &v);

        let (_, p1) = rx.try_recv().expect("groupcall phải emit");
        assert_eq!(p1["thread_id"], "559422071561687871");
        assert_eq!(p1["from"], "me");
        assert_eq!(p1["msg_type"], "chat.recommended");

        let (_, p2) = rx.try_recv().expect("group call ended phải emit");
        assert_eq!(p2["thread_id"], "559422071561687871");
        assert_eq!(p2["from"], "me");
        assert_eq!(p2["text"], "Cuộc gọi nhóm đã kết thúc");

        let row = core
            .db
            .conversations()
            .into_iter()
            .find(|r| r.id == "559422071561687871")
            .expect("nhóm trong registry");
        assert_eq!(row.unread, 0, "tin cuộc gọi của mình không được tăng unread");
    }

    #[test]
    fn next_queue_page_follows_more_until_done_or_same_cursor() {
        let mut pending = std::collections::HashMap::new();
        pending.insert(
            "req_0".to_string(),
            QueueReq {
                cmd: 511,
                sub: 1,
                page: 0,
                last_id: "0".to_string(),
                updated_at: Instant::now(),
            },
        );
        let mut nreq = 1u32;
        let resp = json!({
            "data": {
                "reqId": "req_0",
                "more": 1,
                "lastActionId": "9001"
            }
        });
        let (cmd, sub, body) = next_queue_page(&mut pending, &resp, &mut nreq)
            .expect("phải kéo trang kế khi more=1");
        assert_eq!((cmd, sub), (511, 1));
        let parsed: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(parsed["first"], false);
        assert_eq!(parsed["lastId"], "9001");
        assert_eq!(parsed["reqId"], "req_1");

        // Nếu server trả lại cùng lastActionId → dừng tránh vòng lặp vô hạn.
        let dup = json!({
            "data": {
                "reqId": "req_1",
                "more": 1,
                "lastActionId": "9001"
            }
        });
        assert!(next_queue_page(&mut pending, &dup, &mut nreq).is_none());
    }

    #[test]
    fn next_queue_page_paginates_past_25_pages_and_falls_back_to_msg_cursor() {
        let mut pending = std::collections::HashMap::new();
        pending.insert(
            "req_30".to_string(),
            QueueReq {
                cmd: 511,
                sub: 1,
                page: 30,
                last_id: "8000".to_string(),
                updated_at: Instant::now(),
            },
        );
        let mut nreq = 31u32;
        // Không có lastActionId/queueStatus, chỉ có groupMsgs + more=1 -> phải fallback sang msgId cuối.
        let resp = json!({
            "data": {
                "reqId": "req_30",
                "more": 1,
                "groupMsgs": [
                    { "msgId": "8001" },
                    { "msgId": "8002" }
                ]
            }
        });
        let (cmd, sub, body) = next_queue_page(&mut pending, &resp, &mut nreq)
            .expect("cmd 511 ở trang 30 phải tiếp tục phân trang và fallback sang msgId cuối");
        assert_eq!((cmd, sub), (511, 1));
        let parsed: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(parsed["lastId"], "8002");
        assert_eq!(parsed["first"], false);
    }

    #[test]
    fn register_pending_queue_tracks_ws_out_old_messages_for_pagination() {
        let mut pending = std::collections::HashMap::new();
        let body = json!({
            "first": true,
            "reqId": "old_510_12345",
            "lastId": "0",
            "preIds": []
        })
        .to_string();
        assert!(register_pending_queue(&mut pending, 510, 1, &body));
        assert!(pending.contains_key("old_510_12345"));

        // Lệnh first=true trùng trên cùng (510, 1) khi đang phân trang phải bị bỏ qua để không đè cursor.
        let dup_body = json!({
            "first": true,
            "reqId": "old_510_99999",
            "lastId": "1",
            "preIds": []
        })
        .to_string();
        assert!(
            !register_pending_queue(&mut pending, 510, 1, &dup_body),
            "không được ghi đè queue 510 đang phân trang dở"
        );
        assert!(!pending.contains_key("old_510_99999"));

        let mut nreq = 0u32;
        let resp = json!({
            "data": {
                "reqId": "old_510_12345",
                "more": 1,
                "lastActionId": "777001"
            }
        });
        let (cmd, sub, next_body) = next_queue_page(&mut pending, &resp, &mut nreq)
            .expect("phải tự kéo trang 2 cho lệnh 510 gửi qua ws_out");
        assert_eq!((cmd, sub), (510, 1));
        let parsed: Value = serde_json::from_str(&next_body).unwrap();
        assert_eq!(parsed["first"], false);
        assert_eq!(parsed["lastId"], "777001");
    }

    #[test]
    fn cloud_delete_from_phone_routes_to_cloud_thread_and_updates_preview() {
        let (core, mut rx, _dir) = core_with_events();
        core.db.cache_message(
            "4511173271240897382",
            "me",
            "",
            "Ảnh giữ lại",
            1_000,
            Some("111"),
            Some("c111"),
            "chat.photo",
            "",
        );
        core.db.cache_message(
            "4511173271240897382",
            "me",
            "",
            "[Ảnh]",
            2_000,
            Some("8569173676584"),
            Some("1796583196492"),
            "chat.photo",
            "",
        );
        core.db.update_conversation_last(
            "4511173271240897382",
            "cloud",
            "[Ảnh]",
            "chat.photo",
            2_000,
            "8569173676584",
            "1796583196492",
        );

        let v = json!({"data": {"msgs": [{
            "uidFrom": "me1",
            "idTo": "4511173271240897382",
            "msgType": "chat.delete",
            "content": [{
                "type": 1,
                "actionType": 0,
                "uidFrom": "me1",
                "uidTo": 4511173271240897382i64,
                "clientDelMsgId": 1796583196492i64,
                "globalDelMsgId": 8569173676584i64,
                "destId": 4511173271240897382i64
            }],
            "ts": "1796583225157",
            "msgId": "8569173786254",
        }]}});
        dispatch_chat(&core, "me1", &v);

        let (ev, payload) = rx.try_recv().expect("phải emit sự kiện delete cho Cloud");
        assert_eq!(ev, "chat-event");
        assert_eq!(payload["type"], "delete");
        assert_eq!(payload["thread_id"], "4511173271240897382");
        let hist = core
            .db
            .history("4511173271240897382", None, None, 10)
            .unwrap();
        assert_eq!(hist.len(), 1);
        assert_eq!(hist[0]["msgId"], "111");
        let conv = core
            .db
            .conversations()
            .into_iter()
            .find(|c| c.id == "4511173271240897382")
            .expect("Cloud conv");
        assert_eq!(conv.last_text, "Ảnh giữ lại");
    }

    #[test]
    fn own_message_from_other_device_clears_unread_and_emits_me() {
        let (core, mut rx, _dir) = core_with_events();
        core.db.set_setting("me_global", "ME_GLOBAL_32CHARS_00000000000000");

        // 1) Bạn nhắn tới -> unread = 1.
        let incoming = json!({"data": {"msgs": [{
            "uidFrom": "friend1",
            "idTo": "me1",
            "msgType": "webchat",
            "content": "bạn ơi",
            "ts": "1700000010000",
            "msgId": "in_1",
            "dName": "An",
        }]}});
        dispatch_chat(&core, "me1", &incoming);
        let _ = rx.try_recv().expect("incoming event");
        let u1 = core.db.conversations().into_iter().find(|c| c.id == "friend1").unwrap().unread;
        assert_eq!(u1, 1);

        // 2) Chính mình trả lời từ điện thoại với `uidFrom == me_uid` (thử luôn me_uid="" để kiểm tra fallback ctx.uid).
        let reply_uid = json!({"data": {"msgs": [{
            "uidFrom": "me1",
            "idTo": "friend1",
            "msgType": "webchat",
            "content": "mình đây",
            "ts": "1700000020000",
            "msgId": "out_1",
            "dName": "Tôi",
        }]}});
        dispatch_chat(&core, "", &reply_uid);
        let (_, p1) = rx.try_recv().expect("emit own message");
        assert_eq!(p1["thread_id"], "friend1");
        assert_eq!(p1["from"], "me");
        let u2 = core.db.conversations().into_iter().find(|c| c.id == "friend1").unwrap().unread;
        assert_eq!(u2, 0, "tin của mình (uidFrom == me_uid) phải xoá unread về 0");

        // 3) Bạn nhắn tiếp -> unread = 1, rồi mình trả lời với `uidFrom == "0"` -> unread = 0.
        let incoming2 = json!({"data": {"msgs": [{
            "uidFrom": "friend1",
            "idTo": "me1",
            "msgType": "webchat",
            "content": "ok chưa?",
            "ts": "1700000030000",
            "msgId": "in_2",
            "dName": "An",
        }]}});
        dispatch_chat(&core, "me1", &incoming2);
        let _ = rx.try_recv().expect("incoming2");
        assert_eq!(core.db.conversations().into_iter().find(|c| c.id == "friend1").unwrap().unread, 1);

        let reply_zero = json!({"data": {"msgs": [{
            "uidFrom": "0",
            "idTo": "friend1",
            "msgType": "webchat",
            "content": "ok rồi",
            "ts": "1700000040000",
            "msgId": "out_2",
        }]}});
        dispatch_chat(&core, "me1", &reply_zero);
        let (_, p2) = rx.try_recv().expect("emit own message zero");
        assert_eq!(p2["from"], "me");
        assert_eq!(
            core.db.conversations().into_iter().find(|c| c.id == "friend1").unwrap().unread,
            0,
            "tin của mình (uidFrom == \"0\") phải xoá unread về 0"
        );

        // 4) Bạn nhắn tiếp -> unread = 1, rồi mình trả lời với `uidFrom == me_global` -> unread = 0.
        let incoming3 = json!({"data": {"msgs": [{
            "uidFrom": "friend1",
            "idTo": "me1",
            "msgType": "webchat",
            "content": "ping",
            "ts": "1700000050000",
            "msgId": "in_3",
            "dName": "An",
        }]}});
        dispatch_chat(&core, "me1", &incoming3);
        let _ = rx.try_recv().expect("incoming3");
        assert_eq!(core.db.conversations().into_iter().find(|c| c.id == "friend1").unwrap().unread, 1);

        let reply_global = json!({"data": {"msgs": [{
            "uidFrom": "ME_GLOBAL_32CHARS_00000000000000",
            "idTo": "friend1",
            "msgType": "webchat",
            "content": "pong",
            "ts": "1700000060000",
            "msgId": "out_3",
        }]}});
        dispatch_chat(&core, "me1", &reply_global);
        let (_, p3) = rx.try_recv().expect("emit own message global");
        assert_eq!(p3["from"], "me");
        assert_eq!(
            core.db.conversations().into_iter().find(|c| c.id == "friend1").unwrap().unread,
            0,
            "tin của mình (uidFrom == me_global) phải xoá unread về 0"
        );
    }

    #[test]
    fn incoming_ws_message_preserves_mentions_in_content() {
        let (core, mut rx, _dir) = core_with_events();
        let v = json!({"data": {"groupMsgs": [{
            "uidFrom": "u2",
            "idTo": "g99",
            "msgType": "webchat",
            "content": "Chào @An họp nhé",
            "mentions": [{"uid": "me1", "pos": 5, "len": 3, "type": 0}],
            "ts": "1700000090000",
            "msgId": "gm1",
            "dName": "Bình",
        }]}});
        dispatch_chat(&core, "me1", &v);

        let (_, payload) = rx.try_recv().expect("emit group mention");
        let ev_content: Value = serde_json::from_str(payload["content"].as_str().unwrap()).unwrap();
        assert_eq!(ev_content["mentions"][0]["uid"], "me1");
        assert_eq!(ev_content["mentions"][0]["pos"], 5);
        assert_eq!(ev_content["mentions"][0]["len"], 3);

        let hist = core.db.history("g99", None, None, 10).unwrap();
        assert_eq!(hist.len(), 1);
        let db_content: Value = serde_json::from_str(hist[0]["content"].as_str().unwrap()).unwrap();
        assert_eq!(db_content["mentions"][0]["uid"], "me1");
    }

    #[test]
    fn server_heartbeat_secs_parses_ms_and_clamps() {
        assert_eq!(server_heartbeat_secs(&json!({"data": {"pingInterval": 180000}})), Some(150));
        assert_eq!(server_heartbeat_secs(&json!({"data": {"pingInterval": 60000}})), Some(60));
        assert_eq!(server_heartbeat_secs(&json!({"data": {"keepAlive": 10}})), Some(30));
        assert_eq!(server_heartbeat_secs(&json!({"data": {}})), None);
    }

    #[test]
    fn wall_clock_sleep_jump_detector_catches_s3_suspend() {
        let t0 = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        // Nhịp bình thường 500ms: wall ~500ms, monotonic ~500ms -> false.
        assert!(!wall_clock_jumped_from_sleep(
            t0,
            t0 + Duration::from_millis(600),
            Duration::from_millis(500),
        ));
        // S3 sleep 45s: monotonic chỉ tăng 500ms nhưng wall tăng 45s (> 15s) -> true.
        assert!(wall_clock_jumped_from_sleep(
            t0,
            t0 + Duration::from_secs(45),
            Duration::from_millis(500),
        ));
    }

    #[test]
    fn delayed_original_message_does_not_overwrite_recalled_preview_and_preserves_sender_uid() {
        let (core, mut _rx, _dir) = core_with_events();
        // 1) `chat.undo` đến trước qua WS, tạo placeholder thu hồi tại ts = 5000.
        let undo = json!({"data": {"groupMsgs": [{
            "uidFrom": "1000999888",
            "idTo": "511554024108118419",
            "msgKey": "group/511554024108118419",
            "msgType": "chat.undo",
            "content": {"globalMsgId": "m_early_undo", "cliMsgId": "c_early_undo"},
            "ts": "5000",
            "dName": "Minh",
        }]}});
        dispatch_chat(&core, "me1", &undo);
        core.db.update_conversation_last(
            "511554024108118419",
            "group",
            "Tin nhắn đã được thu hồi",
            "chat.undo",
            5000,
            "m_early_undo",
            "c_early_undo",
        );

        // 2) Tin gốc dài > 31 byte đến trễ với cùng msgId/cliMsgId -> TUYỆT ĐỐI không ghi đè `conversations.last_text`.
        let delayed = json!({"data": {"groupMsgs": [{
            "uidFrom": "1000999888",
            "idTo": "511554024108118419",
            "msgKey": "group/511554024108118419",
            "msgType": "webchat",
            "content": "Nội dung nhạy cảm dài hơn ba mươi mốt byte đã bị thu hồi trước đó!",
            "ts": "5000",
            "msgId": "m_early_undo",
            "cliMsgId": "c_early_undo",
            "dName": "Minh",
        }]}});
        dispatch_chat(&core, "me1", &delayed);

        let conv = core
            .db
            .conversations()
            .into_iter()
            .find(|c| c.id == "511554024108118419")
            .expect("group conv");
        assert_eq!(conv.last_text, "Tin nhắn đã được thu hồi");
        assert_eq!(conv.last_msg_type, "chat.undo");

        // 3) Tin nhóm có `dName` hiển thị trong `sender` vẫn giữ nguyên `sender_uid` gốc trong SQLite.
        let normal = json!({"data": {"groupMsgs": [{
            "uidFrom": "1000999888",
            "idTo": "511554024108118419",
            "msgKey": "group/511554024108118419",
            "msgType": "webchat",
            "content": "Chào nhóm",
            "ts": "6000",
            "msgId": "m_norm_1",
            "cliMsgId": "c_norm_1",
            "dName": "Minh",
        }]}});
        dispatch_chat(&core, "me1", &normal);
        let hist = core
            .db
            .history("511554024108118419", None, None, 10)
            .expect("history");
        let row = hist
            .iter()
            .find(|r| r["msgId"] == "m_norm_1")
            .expect("m_norm_1 row");
        assert_eq!(row["sender"], "Minh");
        assert_eq!(row["senderUid"], "1000999888");
    }

    #[test]
    fn oa_msgs_and_zns_msgs_dispatch_and_mark_oa_conversation() {
        let (core, mut rx, _dir) = core_with_events();
        let v = json!({"data": {"znsMsgs": [{
            "oaId": "oa_longchau_1",
            "idTo": "me1",
            "msgType": "chat.webcontent",
            "content": r#"{"title":"Đặt lịch thành công","params":"{\"elements\":[{\"type\":\"table\",\"content\":[{\"key\":\"Mã\",\"value\":\"LP5370992\"}]}]}"}"#,
            "ts": "1796830440000",
            "msgId": "zns_m1",
            "dName": "Tiêm chủng Long Châu",
        }]}});
        dispatch_chat(&core, "me1", &v);

        let (ev, payload) = rx.try_recv().expect("znsMsgs phải emit chat-event");
        assert_eq!(ev, "chat-event");
        assert_eq!(payload["thread_id"], "oa_longchau_1");
        assert_eq!(payload["msgId"], "zns_m1");

        let conv = core
            .db
            .conversations()
            .into_iter()
            .find(|c| c.id == "oa_longchau_1")
            .expect("OA conversation row");
        assert_eq!(conv.conv_type, "oa");
    }

    #[test]
    fn chat_delete_emits_exact_touched_thread_and_handles_object_payload() {
        let (core, mut rx, _dir) = core_with_events();
        core.db.cache_message(
            "peer_42",
            "them",
            "Bạn A",
            "Tin cần xoá",
            10_000,
            Some("del_m1"),
            Some("del_c1"),
            "webchat",
            "",
        );
        // Payload object đơn với uidTo == me1 (lỗi cũ không parse object và không bỏ qua me1).
        let del_ev = json!({
            "cmd": 501,
            "subCmd": 0,
            "data": {
                "msgs": [{
                    "uidFrom": "0",
                    "idTo": "me1",
                    "msgType": "chat.delete",
                    "content": r#"{"globalDelMsgId":"del_m1","uidTo":"me1"}"#,
                    "ts": 11_000
                }]
            }
        });
        dispatch_chat(&core, "me1", &del_ev);
        let (ev, payload) = rx.try_recv().expect("chat.delete phải emit delete cho đúng peer_42");
        assert_eq!(ev, "chat-event");
        assert_eq!(payload["type"], "delete");
        assert_eq!(payload["thread_id"], "peer_42");
        assert_eq!(
            delete_target_thread_from_content(r#"{"uidTo":"me1","uidFrom":"peer_99"}"#, "me1"),
            Some("peer_99".to_string())
        );
    }

    #[test]
    fn alias_control_event_updates_cache_and_emits_realtime_event() {
        let (core, mut rx, _dir) = core_with_events();
        let pkt = json!({
            "data": {
                "controls": [{
                    "content": {
                        "act_type": "update_alias",
                        "data": r#"{"friendId":"777888","alias":"Anh Nam Dev"}"#
                    }
                }]
            }
        });
        dispatch_chat(&core, "me1", &pkt);
        let (ev, payload) = rx.try_recv().expect("update_alias phải emit alias-changed");
        assert_eq!(ev, "alias-changed");
        assert_eq!(payload["uid"], "777888");
        assert_eq!(payload["alias"], "Anh Nam Dev");
        assert_eq!(
            core.cached_aliases_for_session().get("777888").map(String::as_str),
            Some("Anh Nam Dev")
        );
        assert!(
            rx.try_recv().is_err(),
            "update_alias không được phát đôi sự kiện alias-changed"
        );
    }

    #[test]
    fn group_event_cmd_603_emits_realtime_group_changed_with_name_and_desc() {
        let (core, mut rx, _dir) = core_with_events();
        let pkt = json!({
            "cmd": 603,
            "subCmd": 0,
            "data": {
                "data": r#"{"act":"update","groupId":"888999000111","groupName":"Test Đổi Tên","desc":"Nhóm trao đổi","totalMember":3,"sourceId":"me1","time":1700000100000}"#
            }
        });
        dispatch_chat(&core, "me1", &pkt);
        let (ev1, p1) = rx.try_recv().expect("cmd 603 update phải emit chat-event");
        assert_eq!(ev1, "chat-event");
        assert_eq!(p1["msg_type"], "group.event");
        assert!(p1["text"].as_str().unwrap_or("").contains("Test Đổi Tên"));
        let (ev2, p2) = rx.try_recv().expect("cmd 603 phải emit group-changed");
        assert_eq!(ev2, "group-changed");
        assert_eq!(p2["group_id"], "888999000111");
        assert_eq!(p2["name"], "Test Đổi Tên");
        assert_eq!(p2["desc"], "Nhóm trao đổi");
        assert_eq!(p2["total"], 3);
    }

    #[test]
    fn group_event_remove_member_emits_notice_and_updates_total() {
        let (core, mut rx, _dir) = core_with_events();
        let pkt = json!({
            "cmd": 603,
            "subCmd": 0,
            "data": {
                "data": r#"{"act":"remove_member","groupId":"888999000111","sourceId":"me1","totalMember":2,"time":1700000200000,"updateMembers":[{"id":"u99","dName":"Anh Tú Atus"}]}"#
            }
        });
        dispatch_chat(&core, "me1", &pkt);
        let (ev1, p1) = rx.try_recv().expect("remove_member phải emit notice group.event");
        assert_eq!(ev1, "chat-event");
        assert_eq!(p1["msg_type"], "group.event");
        assert_eq!(p1["text"], "Anh Tú Atus được bạn xóa khỏi nhóm.");
        let (ev2, p2) = rx.try_recv().expect("remove_member phải emit group-changed");
        assert_eq!(ev2, "group-changed");
        assert_eq!(p2["total"], 2);
    }

    #[test]
    fn group_event_cmd_601_and_string_control_emit_remove_member_notice() {
        let (core, mut rx, _dir) = core_with_events();
        core.db.remember_user("u99", "Anh Tú Atus");
        let pkt = json!({
            "cmd": 601,
            "subCmd": 0,
            "data": {
                "data": r#"{"act":"remove_member","groupId":"888999000222","sourceId":"me1","totalMember":2,"time":1700000300000,"updateMembers":["u99"]}"#
            }
        });
        dispatch_chat(&core, "me1", &pkt);
        let (ev1, p1) = rx.try_recv().expect("cmd 601 remove_member phải emit chat-event");
        assert_eq!(ev1, "chat-event");
        assert_eq!(p1["text"], "Anh Tú Atus được bạn xóa khỏi nhóm.");
        let (ev2, p2) = rx.try_recv().expect("cmd 601 remove_member phải emit group-changed");
        assert_eq!(ev2, "group-changed");
        assert_eq!(p2["group_id"], "888999000222");
        assert_eq!(p2["total"], 2);
        // `conv_type` trong SQLite phải luôn giữ `"group"` (không bị ghi đè thành tên nhóm hay `"unknown"`).
        assert_eq!(
            core.db.conversation_type("888999000222").as_deref(),
            Some("group")
        );
    }

    #[test]
    fn group_event_update_members_does_not_merge_member_ids_and_desc_only_is_not_rename() {
        let (core, mut rx, _dir) = core_with_events();
        core.db
            .remember_group("999000111", "Nhóm Gốc", "", 5);
        // Gói sự kiện có cả `updateMembers` (1 người) lẫn `memberIds` (cả nhóm):
        // chỉ lấy đúng `updateMembers`, đồng thời hạ chính xác `member_count` xuống 4.
        let pkt_rm = json!({
            "cmd": 603,
            "subCmd": 0,
            "data": {
                "data": r#"{"act":"remove_member","groupId":"999000111","groupName":"Nhóm Gốc","sourceId":"me1","totalMember":4,"time":1700000400000,"updateMembers":[{"id":"u2","dName":"An"}],"memberIds":["u1","u2","u3","u4","u5"]}"#
            }
        });
        dispatch_chat(&core, "me1", &pkt_rm);
        let (ev1, p1) = rx.try_recv().expect("remove_member chat-event");
        assert_eq!(ev1, "chat-event");
        assert_eq!(p1["text"], "An được bạn xóa khỏi nhóm.");
        let _ = rx.try_recv(); // group-changed
        assert_eq!(core.db.conversation_type("999000111").as_deref(), Some("group"));

        // Gói cập nhật chỉ thay đổi `desc` (nhưng Zalo vẫn kèm `groupName` cũ):
        // phải báo cập nhật mô tả chứ không báo nhầm đổi tên nhóm.
        let pkt_desc = json!({
            "cmd": 603,
            "subCmd": 0,
            "data": {
                "data": r#"{"act":"update","groupId":"999000111","groupName":"Nhóm Gốc","desc":"Mô tả mới","sourceId":"me1","totalMember":4,"time":1700000500000}"#
            }
        });
        dispatch_chat(&core, "me1", &pkt_desc);
        let (ev_d, p_d) = rx.try_recv().expect("desc update chat-event");
        assert_eq!(ev_d, "chat-event");
        assert_eq!(p_d["text"], "Bạn đã cập nhật mô tả nhóm.");
    }

    #[test]
    fn extract_file_done_handles_object_and_stringified_data() {
        let obj = json!({
            "act_type": "file_done",
            "fileId": 123456,
            "data": {"url": "https://f48-zpg-r.zdn.vn/a.pdf"}
        });
        assert_eq!(
            extract_file_done_fields(&obj),
            Some(("123456".into(), "https://f48-zpg-r.zdn.vn/a.pdf".into()))
        );

        let str_data = json!({
            "act_type": "file_done",
            "data": r#"{"fileId":"fid_99","fileUrl":"https://f48-zpg-r.zdn.vn/b.zip"}"#
        });
        assert_eq!(
            extract_file_done_fields(&str_data),
            Some(("fid_99".into(), "https://f48-zpg-r.zdn.vn/b.zip".into()))
        );

        let missing = json!({"act_type": "file_done", "fileId": "x", "data": {}});
        assert_eq!(extract_file_done_fields(&missing), None);
    }
}
