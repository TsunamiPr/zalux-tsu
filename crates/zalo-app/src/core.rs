//! `AppCore` — trạng thái trung tâm của phiên làm việc Zalux.
//!
//! Bố cục thư mục dữ liệu:
//! - `$XDG_DATA_HOME/me.zalo.lite.unofficial` (hoặc thư mục dữ liệu ứng dụng theo hệ điều hành)
//! - `zalo-lite.db` (SQLCipher cục bộ), `session.json` (siêu dữ liệu phiên đã mã hoá Envelope)
//! - Secret Service: service `me.zalo.lite.unofficial`, user `session`

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use serde_json::Value;
use zalo_core::context::{create_pc_context, Context};
use zalo_core::qr::HttpClient;

use crate::db::Db;

pub type EventTx = tokio::sync::mpsc::UnboundedSender<(String, Value)>;

/// Chốt chặn phiên + thế hệ DB chụp trước `.await` / `spawn_blocking` để chặn ghi chéo tài khoản (`[CRIT-02]`).
#[derive(Clone, Debug)]
pub(crate) struct SessionGuard {
    pub session_gen: u64,
    pub db_gen: u64,
    pub uid: String,
    pub had_db_owner: bool,
}
/// Snapshot phiên không giữ lock qua `.await`.
pub(crate) struct SessionParts {
    pub ctx: Context,
    pub uid: String,
    pub secret: String,
    pub imei: String,
    pub cookies: String,
}

#[derive(Default)]
struct LiveState {
    running_gen: Option<u64>,
    next_gen: u64,
}

#[derive(Clone)]
pub struct AppCore {
    pub data_dir: PathBuf,
    pub db: Db,
    /// `Arc<Mutex<_>>` để vòng lặp kiểm tra QR và tầng giao diện dùng chung an toàn.
    pub ctx: Arc<Mutex<Context>>,
    pub cookies: Arc<Mutex<String>>,
    pub service_map: Arc<Mutex<Value>>,
    pub zpw_ws: Arc<Mutex<Vec<String>>>,
    pub events: EventTx,
    /// Trạng thái đồng bộ tin nhắn (transfer-sync-v2).
    pub sync: Arc<crate::sync::SyncManager>,
    /// Cuộc gọi thoại/video (ZRTC + SRTP).
    pub call: Arc<crate::call_engine::CallManager>,
    /// Cuộc gọi nhóm (Zavi SFU).
    pub group: Arc<crate::group_engine::GroupManager>,

    client: Arc<Mutex<Option<HttpClient>>>,
    poll_cancel: Arc<AtomicBool>,
    qr_generation: Arc<AtomicU64>,
    /// Thế hệ phiên đăng nhập tăng đơn điệu mỗi lần login / logout / đổi tài khoản.
    session_gen: Arc<AtomicU64>,
    last_status: Arc<Mutex<Value>>,
    /// Mốc `typing_start` cuối theo thread (debounce 4s phía gửi).
    typing_last: Arc<Mutex<std::collections::HashMap<String, std::time::Instant>>>,
    /// Mốc gọi `request_old_messages` gần nhất theo WS cmd (510 = 1:1, 511 = nhóm, 513/516/518 = OA) để debounce 20s.
    old_msg_req_last: Arc<Mutex<std::collections::HashMap<u16, std::time::Instant>>>,
    /// Danh sách hàng đợi OA/Page (`cmd`, `subCmd`) mà server cung cấp trong `qCmds` lúc handshake WS
    /// (vd `513_0`, `516_0`, `518_0`) để có thể kéo bổ sung khi phát hiện tin OA/ZNS mới.
    pub(crate) oa_ws_queues: Arc<Mutex<Vec<(u16, u8)>>>,
    /// Mốc gọi `request_old_reactions` gần nhất theo WS cmd (610 = 1:1, 611 = nhóm) để debounce 20s.
    old_react_req_last: Arc<Mutex<std::collections::HashMap<u16, std::time::Instant>>>,
    /// Cooldown đồng bộ nền `/api/group/history` theo nhóm (30s) để tránh gọi lặp mỗi chu kỳ 45s.
    group_hist_cool: Arc<Mutex<std::collections::HashMap<String, std::time::Instant>>>,
    /// Danh sách nhóm phát hiện có tin mới hơn mốc cục bộ (`gid -> prev_local_ts`) đang chờ
    /// `sync_group_history_once` lấp khoảng trống (không bị che mất bởi tin ngọn ở nhóm #6..N).
    pub(crate) pending_group_gaps: Arc<Mutex<std::collections::HashMap<String, i64>>>,
    /// Kênh gửi lệnh qua WS realtime (cmd, subCmd, body). `None` khi chưa có
    /// kết nối; `request_old_reactions` dùng kênh này để không cần await.
    pub(crate) ws_out:
        Arc<Mutex<Option<tokio::sync::mpsc::UnboundedSender<(u16, u8, String)>>>>,
    /// Trạng thái vòng đời WS realtime nguyên tử (`running_gen` + `next_gen`).
    live_state: Arc<Mutex<LiveState>>,
    /// Chờ WS `file_done` (cmd 601) cho upload asyncfile: fileId → fileUrl.
    pub upload_waiters:
        Arc<Mutex<std::collections::HashMap<String, tokio::sync::oneshot::Sender<String>>>>,
    /// Bộ đệm giữ tạm `file_done` đến sớm (TTL 120s) trước khi `wait_file_done` kịp đăng ký.
    /// Luôn khoá sau `upload_waiters` để đảm bảo nguyên tử và tránh deadlock.
    pub upload_early_done:
        Arc<Mutex<std::collections::HashMap<String, (String, std::time::Instant)>>>,
    /// HTTP client dùng chung cho upload chunk (tái sử dụng kết nối TLS thay vì tạo mới mỗi tệp).
    upload_http: Arc<std::sync::OnceLock<reqwest::Client>>,
    /// Backoff backfill tên nhóm (`getmg-v2` gộp): gid → lượt thử cuối.
    /// Nhóm server không bao giờ trả info không bị hỏi lại mỗi lượt 45s.
    group_enrich_cool: Arc<Mutex<std::collections::HashMap<String, std::time::Instant>>>,
    /// Cache dùng chung + singleflight lock cho `/api/social/friend/getfriends`:
    /// chia sẻ xuyên suốt giữa `threads()`, `friends_list()`, `friend_global_ids()` và `sync`
    /// để tránh gọi trùng lặp dẫn tới Zalo rate-limit (HTTP 429 / empty body).
    pub(crate) friends_raw_cache: Arc<Mutex<Option<(std::time::Instant, Vec<Value>)>>>,
    pub(crate) friends_fetch_lock: Arc<tokio::sync::Mutex<()>>,
    /// Cache dùng chung (TTL 45s) cho `/api/social/friend/onlines`.
    pub(crate) onlines_cache: Arc<Mutex<Option<(std::time::Instant, Value)>>>,
    /// Cờ nhận diện tài khoản đã chuyển sang `task.chat.zalo.me` (`board-wpa` trả `-69`).
    pub(crate) board_migrated: Arc<AtomicBool>,
}

impl AppCore {
    pub fn new(data_dir: PathBuf, events: EventTx) -> Result<Self, String> {
        std::fs::create_dir_all(&data_dir).map_err(|e| {
            format!("tạo thư mục dữ liệu {}: {e}", data_dir.display())
        })?;
        // Siết quyền 0700/0600 cho thư mục dữ liệu, tệp log & xoá tệp cookie dạng rõ tồn đọng từ bản cũ.
        crate::vault::harden_data_dir(&data_dir);
        // Nếu đã có `session.json` kèm `uid`, mở thẳng DB riêng `<data_dir>/accounts/<uid>/zalo-lite.db`
        // ngay khi khởi động để tuyệt đối không lẫn dữ liệu tài khoản cũ.
        let db = if let Some(uid) = crate::session::peek_session_uid(&data_dir) {
            let d = Db::open_for_account(&data_dir, &uid)?;
            d.backfill_fts5_background();
            d
        } else {
            Db::open(&data_dir)?
        };
        let mut ctx = create_pc_context(None);
        ctx.imei = Some(zalo_core::utils::new_imei(
            zalo_core::context::PC_USER_AGENT,
        ));
        Ok(Self {
            data_dir,
            db,
            ctx: Arc::new(Mutex::new(ctx)),
            cookies: Arc::new(Mutex::new(String::new())),
            service_map: Arc::new(Mutex::new(Value::Null)),
            zpw_ws: Arc::new(Mutex::new(Vec::new())),
            events,
            sync: Arc::new(crate::sync::SyncManager::default()),
            call: Arc::new(crate::call_engine::CallManager::default()),
            group: Arc::new(crate::group_engine::GroupManager::default()),
            client: Arc::new(Mutex::new(None)),
            poll_cancel: Arc::new(AtomicBool::new(false)),
            qr_generation: Arc::new(AtomicU64::new(0)),
            session_gen: Arc::new(AtomicU64::new(1)),
            last_status: Arc::new(Mutex::new(serde_json::json!({"state": "idle"}))),
            typing_last: Arc::new(Mutex::new(std::collections::HashMap::new())),
            old_msg_req_last: Arc::new(Mutex::new(std::collections::HashMap::new())),
            oa_ws_queues: Arc::new(Mutex::new(Vec::new())),
            old_react_req_last: Arc::new(Mutex::new(std::collections::HashMap::new())),
            group_hist_cool: Arc::new(Mutex::new(std::collections::HashMap::new())),
            pending_group_gaps: Arc::new(Mutex::new(std::collections::HashMap::new())),
            ws_out: Arc::new(Mutex::new(None)),
            live_state: Arc::new(Mutex::new(LiveState::default())),
            upload_waiters: Arc::new(Mutex::new(std::collections::HashMap::new())),
            upload_early_done: Arc::new(Mutex::new(std::collections::HashMap::new())),
            upload_http: Arc::new(std::sync::OnceLock::new()),
            group_enrich_cool: Arc::new(Mutex::new(std::collections::HashMap::new())),
            friends_raw_cache: Arc::new(Mutex::new(None)),
            friends_fetch_lock: Arc::new(tokio::sync::Mutex::new(())),
            onlines_cache: Arc::new(Mutex::new(None)),
            board_migrated: Arc::new(AtomicBool::new(false)),
        })
    }

    /// Thế hệ phiên đăng nhập hiện tại (bắt đầu từ `1`).
    pub fn current_session_gen(&self) -> u64 {
        self.session_gen.load(Ordering::SeqCst)
    }

    /// Tăng thế hệ phiên đăng nhập khi login / logout / chuyển tài khoản để mọi tác vụ nền cũ tự huỷ.
    pub fn bump_session_gen(&self) -> u64 {
        self.session_gen.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// Chụp chốt chặn `(session_gen, db_gen, uid)` trước khi nhả luồng `.await` / `spawn_blocking`.
    pub(crate) fn session_guard(&self) -> SessionGuard {
        let uid = self.current_uid().unwrap_or_default();
        self.session_guard_for_uid(uid)
    }

    /// Chụp chốt chặn với `uid` đã trích xuất sẵn từ `SessionParts`.
    pub(crate) fn session_guard_for_uid(&self, uid: String) -> SessionGuard {
        SessionGuard {
            session_gen: self.current_session_gen(),
            db_gen: self.db.current_db_gen(),
            uid,
            had_db_owner: self.db.current_owner_uid().is_some(),
        }
    }

    /// Kiểm tra tác vụ nền chụp `SessionGuard` trước `.await` có còn thuộc đúng phiên & chủ sở hữu DB hiện tại không.
    pub(crate) fn check_session_guard(&self, guard: &SessionGuard) -> bool {
        if self.current_session_gen() != guard.session_gen {
            return false;
        }
        if self.db.current_db_gen() != guard.db_gen {
            return false;
        }
        if guard.had_db_owner || self.db.current_owner_uid().is_some() {
            return !guard.uid.is_empty() && self.db.matches_owner(&guard.uid);
        }
        true
    }

    /// `uid` đang đăng nhập trong RAM (nếu có).
    pub fn current_uid(&self) -> Option<String> {
        Self::lock(&self.ctx)
            .ok()
            .and_then(|c| c.uid.clone())
            .filter(|s| !s.trim().is_empty())
    }

    /// Thư mục dữ liệu riêng theo tài khoản đang đăng nhập (`accounts/<uid>`),
    /// fallback về `db.current_owner_uid()` hoặc `data_dir` nếu chưa có phiên.
    pub fn account_data_dir(&self) -> PathBuf {
        self.current_uid()
            .or_else(|| self.db.current_owner_uid())
            .and_then(|uid| crate::db::account_dir(&self.data_dir, &uid))
            .unwrap_or_else(|| self.data_dir.clone())
    }

    /// WebSocket realtime hiện đã có kênh gửi lệnh (`ws_out`) hay chưa.
    pub fn ws_ready(&self) -> bool {
        Self::lock(&self.ws_out)
            .map(|slot| slot.is_some())
            .unwrap_or(false)
    }

    /// HTTP client dùng chung cho tải chunk tệp/ảnh (HTTP/1.1 + connection pool).
    pub(crate) fn upload_http_client(&self) -> Result<reqwest::Client, String> {
        if let Some(c) = self.upload_http.get() {
            return Ok(c.clone());
        }
        let built = zalo_core::proxy::client_builder()
            .timeout(std::time::Duration::from_secs(120))
            .http1_only()
            .pool_idle_timeout(std::time::Duration::from_secs(30))
            .build()
            .map_err(|e| e.to_string())?;
        Ok(self.upload_http.get_or_init(|| built).clone())
    }

    /// Bàn giao kết quả WS `file_done` (`fileId` -> `fileUrl`): nếu đã có waiter thì đánh thức ngay,
    /// ngược lại lưu tạm vào `upload_early_done` (TTL 120s) để tệp nhẹ không bị race rồi treo 30s.
    pub(crate) fn resolve_upload_file_done(&self, file_id: &str, url: String) {
        const EARLY_TTL: std::time::Duration = std::time::Duration::from_secs(120);
        const MAX_EARLY_ENTRIES: usize = 256;
        if file_id.is_empty() || url.is_empty() {
            return;
        }
        if let Ok(mut waiters) = Self::lock(&self.upload_waiters) {
            if let Some(tx) = waiters.remove(file_id) {
                let _ = tx.send(url);
                return;
            }
            if let Ok(mut early) = Self::lock(&self.upload_early_done) {
                let now = std::time::Instant::now();
                early.retain(|_, (_, at)| now.saturating_duration_since(*at) < EARLY_TTL);
                if early.len() >= MAX_EARLY_ENTRIES && !early.contains_key(file_id) {
                    if let Some(oldest_k) = early
                        .iter()
                        .min_by_key(|(_, (_, at))| *at)
                        .map(|(k, _)| k.clone())
                    {
                        early.remove(&oldest_k);
                    }
                }
                early.insert(file_id.to_string(), (url, now));
            }
        }
    }

    /// Đồng bộ cờ `pinned` trong DB với danh sách ghim chính thức từ server.
    pub fn sync_pinned_flags(&self, pinned_ids: &[String]) {
        self.db.sync_pinned_flags(pinned_ids);
    }

    /// Xoá toàn bộ cache trong RAM + HTTP cookie store khi đổi tài khoản / đăng xuất.
    pub fn reset_account_caches(&self) {
        self.invalidate_friends_cache();
        if let Ok(mut m) = self.upload_waiters.lock() {
            m.clear();
        }
        if let Ok(mut m) = self.upload_early_done.lock() {
            m.clear();
        }
        if let Ok(mut m) = self.group_enrich_cool.lock() {
            m.clear();
        }
        if let Ok(mut m) = self.typing_last.lock() {
            m.clear();
        }
        if let Ok(mut m) = self.old_msg_req_last.lock() {
            m.clear();
        }
        if let Ok(mut q) = self.oa_ws_queues.lock() {
            q.clear();
        }
        if let Ok(mut m) = self.old_react_req_last.lock() {
            m.clear();
        }
        if let Ok(mut m) = self.group_hist_cool.lock() {
            m.clear();
        }
        if let Ok(mut m) = self.pending_group_gaps.lock() {
            m.clear();
        }
        crate::live::clear_seen_reaction_actions();
        self.board_migrated.store(false, Ordering::SeqCst);
        if let Ok(mut cl) = self.client.lock() {
            *cl = None;
        }
        zalo_core::webqr::clear_cookies();
    }

    /// Xoá cache bạn bè & trạng thái online khi có thay đổi (kết bạn/huỷ/đổi biệt danh/đăng xuất).
    pub fn invalidate_friends_cache(&self) {
        if let Ok(mut g) = self.friends_raw_cache.lock() {
            *g = None;
        }
        if let Ok(mut g) = self.onlines_cache.lock() {
            *g = None;
        }
    }

    /// Gửi event tới UI. Không log payload (có thể chứa nội dung tin).
    pub fn emit(&self, event: &str, payload: Value) {
        let _ = self.events.send((event.to_string(), payload));
    }

    pub(crate) fn lock<T>(m: &Mutex<T>) -> Result<MutexGuard<'_, T>, String> {
        m.lock().map_err(|e| format!("khoá dữ liệu bị lỗi: {e}"))
    }

    pub(crate) fn set_last_status(&self, v: Value) {
        if let Ok(mut last) = Self::lock(&self.last_status) {
            *last = v;
        }
    }

    pub(crate) fn last_status_value(&self) -> Value {
        Self::lock(&self.last_status)
            .map(|v| v.clone())
            .unwrap_or_else(|_| serde_json::json!({"state": "idle"}))
    }

    /// Backfill tên nhóm này đang trong cooldown (10 phút, in-memory)?
    pub(crate) fn group_enrich_cooling(&self, gid: &str) -> bool {
        match Self::lock(&self.group_enrich_cool) {
            Ok(m) => m
                .get(gid)
                .is_some_and(|t| t.elapsed() < std::time::Duration::from_secs(600)),
            Err(_) => false,
        }
    }

    /// Ghi nhận một lượt backfill cho gid (kể cả thất bại — cooldown tránh
    /// hỏi lại mỗi lượt refresh 45s). Nhóm nào resolve được sẽ tự khỏi cần
    /// backfill nữa vì tên đã persist.
    pub(crate) fn mark_group_enrich(&self, gid: &str) {
        if let Ok(mut m) = Self::lock(&self.group_enrich_cool) {
            m.insert(gid.to_string(), std::time::Instant::now());
        }
    }

    /// Nhóm này vừa được silent catchup `/api/group/history` trong vòng 30s gần đây?
    pub(crate) fn group_hist_cooling(&self, gid: &str) -> bool {
        match Self::lock(&self.group_hist_cool) {
            Ok(m) => m
                .get(gid)
                .is_some_and(|t| t.elapsed() < std::time::Duration::from_secs(30)),
            Err(_) => false,
        }
    }

    /// Đánh dấu mốc vừa gọi silent catchup `/api/group/history` cho nhóm `gid`.
    pub(crate) fn mark_group_hist(&self, gid: &str) {
        if let Ok(mut m) = Self::lock(&self.group_hist_cool) {
            m.insert(gid.to_string(), std::time::Instant::now());
        }
    }

    pub(crate) fn cancel_flag(&self) -> bool {
        self.poll_cancel.load(Ordering::SeqCst)
    }

    pub(crate) fn set_cancel(&self, value: bool) {
        self.poll_cancel.store(value, Ordering::SeqCst);
    }

    /// Tăng thế hệ QR; poll loop cũ tự dừng khi thấy thế hệ đổi.
    pub(crate) fn next_qr_generation(&self) -> u64 {
        self.qr_generation.fetch_add(1, Ordering::SeqCst) + 1
    }

    pub(crate) fn current_qr_generation(&self) -> u64 {
        self.qr_generation.load(Ordering::SeqCst)
    }

    /// Bắt đầu listener WS realtime nguyên tử. `None` nếu đã chạy (idempotent).
    pub(crate) fn begin_live(&self) -> Option<u64> {
        let mut st = Self::lock(&self.live_state).ok()?;
        if st.running_gen.is_some() {
            return None;
        }
        st.next_gen += 1;
        let g = st.next_gen;
        st.running_gen = Some(g);
        Some(g)
    }

    /// Dừng listener nguyên tử (logout/force logout/login tài khoản mới).
    /// Tăng `next_gen` và xoá `running_gen = None` dưới cùng một khoá để:
    /// - vòng lặp WS cũ thấy `current_live_generation() != generation` và thoát tức thì;
    /// - `begin_live()` kế tiếp không bao giờ bị kẹt dù `end_live(old)` chưa kịp chạy.
    pub(crate) fn stop_live(&self) {
        if let Ok(mut st) = Self::lock(&self.live_state) {
            st.next_gen += 1;
            st.running_gen = None;
        }
        self.clear_ws_out();
    }

    /// Task listener kết thúc; chỉ nhả `running_gen` nếu vẫn đúng thế hệ đang chạy.
    pub(crate) fn end_live(&self, generation: u64) {
        if let Ok(mut st) = Self::lock(&self.live_state) {
            if st.running_gen == Some(generation) {
                st.running_gen = None;
            }
        }
    }

    pub(crate) fn current_live_generation(&self) -> u64 {
        Self::lock(&self.live_state)
            .map(|st| st.running_gen.unwrap_or(st.next_gen))
            .unwrap_or(0)
    }

    /// Debounce typing chiều đi: `true` = vừa gửi trong 4s, caller nên bỏ qua.
    /// `false` = đã ghi mốc mới, caller được gửi.
    pub(crate) fn typing_throttled(&self, thread_id: &str) -> bool {
        const THROTTLE: std::time::Duration = std::time::Duration::from_secs(4);
        let now = std::time::Instant::now();
        let Ok(mut m) = Self::lock(&self.typing_last) else {
            return false;
        };
        if let Some(last) = m.get(thread_id) {
            if now.duration_since(*last) < THROTTLE {
                return true;
            }
        }
        m.insert(thread_id.to_string(), now);
        false
    }

    /// Xoá mốc debounce (khi gửi tin xong hoặc dừng nhập).
    pub(crate) fn clear_typing(&self, thread_id: &str) {
        if let Ok(mut m) = Self::lock(&self.typing_last) {
            m.remove(thread_id);
        }
    }

    /// Gắn kênh WS của connection hiện tại (session_loop gọi khi bắt đầu).
    pub(crate) fn set_ws_out(
        &self,
        tx: tokio::sync::mpsc::UnboundedSender<(u16, u8, String)>,
    ) {
        if let Ok(mut slot) = Self::lock(&self.ws_out) {
            *slot = Some(tx);
        }
    }

    /// Bỏ kênh khi connection đóng; lệnh sau đó trả `sent:false` thay vì treo.
    pub(crate) fn clear_ws_out(&self) {
        if let Ok(mut slot) = Self::lock(&self.ws_out) {
            *slot = None;
        }
    }

    /// Yêu cầu máy chủ đồng bộ lại lịch sử cảm xúc của hội thoại:
    /// sử dụng `cmd 610` (1-1) hoặc `cmd 611` (nhóm), `subCmd 1`.
    /// Best-effort: chưa có WS/không gửi được thì trả `{sent:false}`. Có debounce 20s theo cmd.
    pub fn request_old_reactions(&self, thread_id: &str) -> Result<Value, String> {
        self.request_old_reactions_with_cooldown(
            self.is_group(thread_id),
            std::time::Duration::from_secs(20),
        )
    }

    pub(crate) fn request_old_reactions_with_cooldown(
        &self,
        is_group: bool,
        min_interval: std::time::Duration,
    ) -> Result<Value, String> {
        let cmd = old_reaction_cmd(is_group);
        if !min_interval.is_zero() {
            if let Ok(m) = Self::lock(&self.old_react_req_last) {
                if m.get(&cmd).is_some_and(|t| t.elapsed() < min_interval) {
                    return Ok(serde_json::json!({"sent": false, "debounced": true, "cmd": cmd}));
                }
            }
        }
        let tx = {
            let slot = Self::lock(&self.ws_out)?;
            slot.clone()
        };
        let Some(tx) = tx else {
            return Ok(serde_json::json!({"sent": false, "cmd": cmd}));
        };
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let req_id = format!("old_react_{cmd}_{now_ms}");
        // `WsConnection::send_cmd` đã tự gắn 4-byte binary header `[1, cmd_lo, cmd_hi, sub]`,
        // nên body gửi vào `ws_out` bắt buộc phải là JSON phẳng.
        // Lần kéo đầu tiên của hàng đợi phản hồi cảm xúc `610/611` dùng `lastId: null`
        // để máy chủ trả đủ loạt cảm xúc gần nhất rồi phân trang lùi về.
        let body = serde_json::json!({
            "first": true,
            "reqId": req_id,
            "lastId": serde_json::Value::Null,
            "preIds": [],
        })
        .to_string();
        match tx.send((cmd, 1, body)) {
            Ok(()) => {
                if let Ok(mut m) = Self::lock(&self.old_react_req_last) {
                    m.insert(cmd, std::time::Instant::now());
                }
                Ok(serde_json::json!({"sent": true, "cmd": cmd}))
            }
            Err(_) => Ok(serde_json::json!({"sent": false, "cmd": cmd, "reason": "ws đã đóng"})),
        }
    }

    /// Yêu cầu server đẩy lại hàng đợi tin nhắn gần đây qua WS (cmd 510 cho 1-1, 511 cho nhóm,
    /// subCmd 1) — dùng cho đồng bộ ngầm (silent sync) khi mở hội thoại hoặc phát hiện tin mới
    /// mà không gây popup xác nhận trên điện thoại. Có debounce 20s theo loại cmd.
    pub fn request_old_messages(&self, is_group: bool) -> Result<Value, String> {
        self.request_old_messages_with_cooldown(is_group, std::time::Duration::from_secs(20))
    }

    pub(crate) fn request_old_messages_with_cooldown(
        &self,
        is_group: bool,
        min_interval: std::time::Duration,
    ) -> Result<Value, String> {
        let cmd = old_message_cmd(is_group);
        if !min_interval.is_zero() {
            if let Ok(m) = Self::lock(&self.old_msg_req_last) {
                if m.get(&cmd).is_some_and(|t| t.elapsed() < min_interval) {
                    return Ok(serde_json::json!({"sent": false, "debounced": true, "cmd": cmd}));
                }
            }
        }
        let tx = {
            let slot = Self::lock(&self.ws_out)?;
            slot.clone()
        };
        let Some(tx) = tx else {
            return Ok(serde_json::json!({"sent": false, "cmd": cmd}));
        };
        let req_id = format!(
            "old_{cmd}_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0)
        );
        // `WsConnection::send_cmd` đã tự gắn 4-byte header `[1, cmd_lo, cmd_hi, sub]`,
        // nên payload gửi vào `ws_out` phải là JSON phẳng giống `open_queues` trong `live.rs`
        // với `lastId: 1` cho trang đầu tiên.
        let body = serde_json::json!({
            "first": true,
            "reqId": req_id,
            "lastId": 1,
            "preIds": [],
        })
        .to_string();
        match tx.send((cmd, 1, body)) {
            Ok(()) => {
                if let Ok(mut m) = Self::lock(&self.old_msg_req_last) {
                    m.insert(cmd, std::time::Instant::now());
                }
                Ok(serde_json::json!({"sent": true, "cmd": cmd}))
            }
            Err(_) => Ok(serde_json::json!({"sent": false, "cmd": cmd, "reason": "ws đã đóng"})),
        }
    }

    /// Ghi nhận mốc vừa mở/kéo hàng đợi tin nhắn offline (vd. từ `open_queues` lúc kết nối WS)
    /// để `request_old_messages` không gửi trùng ngay lập tức khi `threads()` chạy song song.
    pub(crate) fn note_old_msg_requested(&self, cmd: u16) {
        if let Ok(mut m) = Self::lock(&self.old_msg_req_last) {
            m.insert(cmd, std::time::Instant::now());
        }
    }

    /// Ghi nhận các queue OA/ZNS (`512..=529`, vd `513_0`, `516_0`, `518_0`) từ handshake `qCmds`.
    pub(crate) fn set_oa_ws_queues(&self, queues: Vec<(u16, u8)>) {
        if let Ok(mut slot) = self.oa_ws_queues.lock() {
            *slot = queues;
        }
    }

    /// Yêu cầu server đẩy lại các hàng đợi OA/ZNS đã đăng ký khi phát hiện tin OA mới hoặc
    /// người dùng làm mới hội thoại OA (debounce 20s mỗi cmd để tránh spam WS).
    pub fn request_old_oa_messages(&self) -> Result<Value, String> {
        let tx = {
            let slot = Self::lock(&self.ws_out)?;
            slot.clone()
        };
        let Some(tx) = tx else {
            return Ok(serde_json::json!({"sent": 0}));
        };
        let queues: Vec<(u16, u8)> = self
            .oa_ws_queues
            .lock()
            .map(|q| q.clone())
            .unwrap_or_default();
        let queues = if queues.is_empty() {
            vec![(513, 0), (516, 0), (518, 0)]
        } else {
            queues
        };
        let min_interval = std::time::Duration::from_secs(20);
        let mut sent = 0u32;
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        for (cmd, sub) in queues {
            if let Ok(m) = Self::lock(&self.old_msg_req_last) {
                if m.get(&cmd).is_some_and(|t| t.elapsed() < min_interval) {
                    continue;
                }
            }
            let req_id = format!("old_oa_{cmd}_{now_ms}");
            let body = serde_json::json!({
                "first": true,
                "reqId": req_id,
                "lastId": "0",
                "preIds": [],
            })
            .to_string();
            if tx.send((cmd, sub, body)).is_ok() {
                if let Ok(mut m) = Self::lock(&self.old_msg_req_last) {
                    m.insert(cmd, std::time::Instant::now());
                }
                sent += 1;
            }
        }
        Ok(serde_json::json!({"sent": sent}))
    }

    pub(crate) fn http_client(&self) -> Result<HttpClient, String> {
        let mut client = Self::lock(&self.client)?;
        if client.is_none() {
            *client = Some(zalo_core::qr::http_client().map_err(|e| e.to_string())?);
        }
        Ok(client.clone().expect("HTTP client vừa khởi tạo"))
    }

    pub(crate) fn session_parts(&self) -> Result<SessionParts, String> {
        let ctx = { Self::lock(&self.ctx)?.clone() };
        let secret = ctx.secret_key.clone().unwrap_or_default();
        if secret.is_empty() {
            return Err("chưa đăng nhập".into());
        }
        let uid = ctx.uid.clone().unwrap_or_default();
        let imei = ctx.imei.clone().unwrap_or_default();
        let cookies = Self::lock(&self.cookies)?.clone();
        Ok(SessionParts {
            ctx,
            uid,
            secret,
            imei,
            cookies,
        })
    }

    pub(crate) fn service_map_value(&self) -> Value {
        Self::lock(&self.service_map)
            .map(|v| v.clone())
            .unwrap_or(Value::Null)
    }

    pub(crate) fn clear_session_state(&self) -> Result<(), String> {
        self.bump_session_gen();
        {
            let mut ctx = Self::lock(&self.ctx)?;
            ctx.uid = None;
            ctx.secret_key = None;
        }
        *Self::lock(&self.cookies)? = String::new();
        *Self::lock(&self.service_map)? = Value::Null;
        self.zpw_ws
            .lock()
            .map_err(|e| format!("khoá zpw_ws bị lỗi: {e}"))?
            .clear();
        self.reset_account_caches();
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn session_path(&self) -> PathBuf {
        crate::session::session_path(&self.data_dir)
    }
}

/// Truy vấn cảm xúc cũ dùng `cmd 610` cho hội thoại 1-1 và `cmd 611` cho nhóm.
pub(crate) fn old_reaction_cmd(is_group: bool) -> u16 {
    if is_group { 611 } else { 610 }
}

/// Queue kéo tin nhắn gần đây/offline qua WS: 510 cho chat 1-1, 511 cho nhóm.
pub(crate) fn old_message_cmd(is_group: bool) -> u16 {
    if is_group { 511 } else { 510 }
}

/// `$XDG_DATA_HOME/me.zalo.lite.unofficial` hoặc `$HOME/.local/share/...`.
/// Tách hàm thuần để test không cần đụng biến môi trường.
pub fn data_dir_from(
    xdg_data_home: Option<PathBuf>,
    home: Option<PathBuf>,
) -> Result<PathBuf, String> {
    let base = xdg_data_home
        .filter(|p| !p.as_os_str().is_empty())
        .or_else(|| {
            home.filter(|p| !p.as_os_str().is_empty())
                .map(|h| h.join(".local").join("share"))
        })
        .ok_or_else(|| "không xác định được XDG_DATA_HOME/HOME".to_string())?;
    Ok(base.join("me.zalo.lite.unofficial"))
}

pub fn default_data_dir() -> Result<PathBuf, String> {
    #[cfg(target_os = "windows")]
    {
        if let Some(p) = std::env::var_os("APPDATA")
            .or_else(|| std::env::var_os("LOCALAPPDATA"))
            .map(PathBuf::from)
            .filter(|p| !p.as_os_str().is_empty())
        {
            return Ok(p.join("me.zalo.lite.unofficial"));
        }
        if let Some(h) = std::env::var_os("USERPROFILE")
            .map(PathBuf::from)
            .filter(|p| !p.as_os_str().is_empty())
        {
            return Ok(h
                .join("AppData")
                .join("Roaming")
                .join("me.zalo.lite.unofficial"));
        }
    }
    #[cfg(target_os = "macos")]
    {
        if let Some(h) = std::env::var_os("HOME")
            .map(PathBuf::from)
            .filter(|p| !p.as_os_str().is_empty())
        {
            return Ok(h
                .join("Library")
                .join("Application Support")
                .join("me.zalo.lite.unofficial"));
        }
    }
    let xdg = std::env::var_os("XDG_DATA_HOME").map(PathBuf::from);
    let home = std::env::var_os("HOME").map(PathBuf::from);
    data_dir_from(xdg, home)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn data_dir_prefers_xdg() {
        let p = data_dir_from(
            Some(PathBuf::from("/tmp/xdg")),
            Some(PathBuf::from("/home/u")),
        )
        .unwrap();
        assert_eq!(p, PathBuf::from("/tmp/xdg/me.zalo.lite.unofficial"));
    }

    #[test]
    fn data_dir_falls_back_to_home() {
        let p = data_dir_from(None, Some(PathBuf::from("/home/u"))).unwrap();
        assert_eq!(
            p,
            PathBuf::from("/home/u/.local/share/me.zalo.lite.unofficial")
        );
    }

    #[test]
    fn data_dir_requires_a_base() {
        assert!(data_dir_from(None, None).is_err());
        assert!(data_dir_from(Some(PathBuf::new()), Some(PathBuf::new())).is_err());
    }

    #[test]
    fn old_reaction_cmd_picks_direct_or_group() {
        assert_eq!(old_reaction_cmd(false), 610);
        assert_eq!(old_reaction_cmd(true), 611);
    }

    #[test]
    fn old_message_cmd_picks_direct_or_group() {
        assert_eq!(old_message_cmd(false), 510);
        assert_eq!(old_message_cmd(true), 511);
    }

    #[tokio::test]
    async fn request_old_messages_sends_flat_payload_and_debounces() {
        let dir = std::env::temp_dir().join(format!(
            "zalo-app-old-msg-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let (ev_tx, _ev_rx) = tokio::sync::mpsc::unbounded_channel();
        let core = AppCore::new(dir.clone(), ev_tx).expect("AppCore::new");
        // Offline -> sent:false, không ghi debounce.
        let off = core.request_old_messages(false).expect("offline vẫn Ok");
        assert_eq!(off["sent"], false);

        let (ws_tx, mut ws_rx) = tokio::sync::mpsc::unbounded_channel();
        core.set_ws_out(ws_tx);

        // Lần 1 (1:1 -> cmd 510) phải gửi JSON phẳng khớp `open_queues`.
        let r1 = core.request_old_messages(false).expect("online Ok");
        assert_eq!(r1["sent"], true);
        assert_eq!(r1["cmd"], 510);
        let (cmd, sub, body) = ws_rx.try_recv().expect("phải nhận lệnh WS 510");
        assert_eq!((cmd, sub), (510, 1));
        let v: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["first"], true);
        assert_eq!(v["lastId"], 1);
        assert!(v["reqId"].as_str().is_some_and(|s| s.starts_with("old_510_")));
        assert!(v.get("version").is_none(), "send_cmd tự gắn header, body phải phẳng");

        // Lần 2 ngay lập tức cùng loại (510) -> bị debounce.
        let r2 = core.request_old_messages(false).expect("debounce Ok");
        assert_eq!(r2["sent"], false);
        assert_eq!(r2["debounced"], true);
        assert!(ws_rx.try_recv().is_err());

        // Loại khác (nhóm -> cmd 511) vẫn gửi bình thường.
        let r3 = core.request_old_messages(true).expect("group Ok");
        assert_eq!(r3["sent"], true);
        assert_eq!(r3["cmd"], 511);
        let (gcmd, gsub, _) = ws_rx.try_recv().expect("phải nhận lệnh WS 511");
        assert_eq!((gcmd, gsub), (511, 1));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn request_old_reactions_without_ws_reports_not_sent() {
        let dir = std::env::temp_dir().join(format!(
            "zalo-app-old-reaction-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let core = AppCore::new(dir.clone(), tx).expect("AppCore::new");
        let v = core.request_old_reactions("u1").expect("offline vẫn Ok");
        assert_eq!(v["sent"], false);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn request_old_reactions_sends_flat_payload_and_debounces() {
        let dir = std::env::temp_dir().join(format!(
            "zalo-app-old-react-flat-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let (ev_tx, _ev_rx) = tokio::sync::mpsc::unbounded_channel();
        let core = AppCore::new(dir.clone(), ev_tx).expect("AppCore::new");
        let (ws_tx, mut ws_rx) = tokio::sync::mpsc::unbounded_channel();
        core.set_ws_out(ws_tx);

        // 1:1 thread -> cmd 610, flat JSON payload (no double-wrapped version/cmd/data).
        let r1 = core.request_old_reactions("1000001").expect("online Ok");
        assert_eq!(r1["sent"], true);
        assert_eq!(r1["cmd"], 610);
        let (cmd, sub, body) = ws_rx.try_recv().expect("phải nhận lệnh WS 610");
        assert_eq!((cmd, sub), (610, 1));
        let v: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["first"], true);
        assert!(v["lastId"].is_null());
        assert_eq!(v["preIds"], serde_json::json!([]));
        assert!(
            v["reqId"]
                .as_str()
                .is_some_and(|s| s.starts_with("old_react_610_")),
            "reqId={}",
            v["reqId"]
        );
        assert!(
            v.get("version").is_none() && v.get("data").is_none(),
            "send_cmd đã tự gắn header 4-byte, body bắt buộc phải phẳng: {body}"
        );

        // Gọi lặp ngay lập tức cùng cmd 610 -> bị debounce 20s.
        let r2 = core.request_old_reactions("1000002").expect("debounced Ok");
        assert_eq!(r2["sent"], false);
        assert_eq!(r2["debounced"], true);
        assert!(ws_rx.try_recv().is_err());

        // Nhóm -> cmd 611 vẫn gửi bình thường, không bị chặn bởi debounce 610.
        core.db.merge_group_ids(&["511554024108118419".to_string()]);
        let r3 = core
            .request_old_reactions("511554024108118419")
            .expect("group Ok");
        assert_eq!(r3["sent"], true);
        assert_eq!(r3["cmd"], 611);
        let (gcmd, gsub, gbody) = ws_rx.try_recv().expect("phải nhận lệnh WS 611");
        assert_eq!((gcmd, gsub), (611, 1));
        let gv: Value = serde_json::from_str(&gbody).unwrap();
        assert!(
            gv["reqId"]
                .as_str()
                .is_some_and(|s| s.starts_with("old_react_611_"))
        );

        // Reset tài khoản phải xoá luôn bảng debounce `old_react_req_last`.
        let (ws_tx2, mut ws_rx2) = tokio::sync::mpsc::unbounded_channel();
        core.reset_account_caches();
        core.set_ws_out(ws_tx2);
        let r4 = core.request_old_reactions("1000001").expect("after reset Ok");
        assert_eq!(r4["sent"], true);
        assert!(ws_rx2.try_recv().is_ok());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn atomic_live_lifecycle_prevents_stuck_started_race() {
        let dir = std::env::temp_dir().join(format!(
            "zalo-app-live-lifecycle-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let core = AppCore::new(dir.clone(), tx).expect("AppCore::new");

        // 1) Bắt đầu thế hệ 1; gọi lặp khi đang chạy phải trả None (idempotent).
        let g1 = core.begin_live().expect("begin_live #1");
        assert_eq!(g1, 1);
        assert_eq!(core.current_live_generation(), g1);
        assert_eq!(core.begin_live(), None);

        let (ws_tx, _ws_rx) = tokio::sync::mpsc::unbounded_channel();
        core.set_ws_out(ws_tx);
        assert!(core.ws_ready());

        // 2) `stop_live()` phải đổi `current_live_generation()` ngay lập tức, xoá `ws_out`
        //    và cho phép `begin_live()` mới thành công trước cả khi `end_live(g1)` kịp chạy!
        core.stop_live();
        assert!(!core.ws_ready());
        assert_ne!(
            core.current_live_generation(),
            g1,
            "vòng lặp WS cũ kiểm tra current_live_generation() != g1 phải thoát tức thì"
        );

        let g2 = core
            .begin_live()
            .expect("begin_live #2 không được bị kẹt khi g1 chưa gọi end_live");
        assert!(g2 > g1);
        assert_eq!(core.current_live_generation(), g2);

        // 3) Task cũ `g1` kết thúc muộn gọi `end_live(g1)` KHÔNG được tắt nhầm `g2` đang chạy!
        core.end_live(g1);
        assert_eq!(core.begin_live(), None, "g2 vẫn đang chạy, không được mở trùng");
        assert_eq!(core.current_live_generation(), g2);

        // 4) Khi chính `g2` kết thúc -> `begin_live` tiếp theo mở sạch thế hệ mới.
        core.end_live(g2);
        let g3 = core.begin_live().expect("begin_live #3 sau khi g2 kết thúc");
        assert!(g3 > g2);
        core.end_live(g3);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn app_core_creates_db_and_session_path() {
        let dir = std::env::temp_dir().join(format!(
            "zalo-app-core-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let core = AppCore::new(dir.clone(), tx).expect("AppCore::new");
        assert!(dir.join("zalo-lite.db").exists());
        assert_eq!(
            core.session_path(),
            dir.join("session.json"),
            "session.json phải nằm cùng data dir"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
