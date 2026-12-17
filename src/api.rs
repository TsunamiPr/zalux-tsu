//! Cầu nối duy nhất tới zalo-app.
//!
//! Một `AppCore` dùng chung cho cả vòng đời app: phiên (secret, cookies) nạp
//! một lần ở `restore()`, mọi lệnh sau đó đều thấy nó. Sự kiện (`qr-*`,
//! `chat-event`, `session-expired`) đi qua `take_events()` để UI cập nhật realtime.
//!
//! Lớp này giữ **cấu trúc phẳng, dễ render** cho giao diện GPUI: thread/message
//! đã tách sẵn ảnh, sticker, file, reaction... để component không phải parse
//! JSON của Zalo.

use std::collections::{HashMap, VecDeque};
use std::sync::{Mutex, OnceLock};

use base64::Engine;
use serde_json::{json, Value};
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver};
use zalo_app::AppCore;

struct Shared {
    core: std::sync::Arc<AppCore>,
    events: Mutex<Option<UnboundedReceiver<(String, Value)>>>,
    /// Bản clone sender để lớp shell (tray/notification) bơm `system-event`
    /// vào đúng pump mà UI đang đọc.
    tx: zalo_app::EventTx,
}

static SHARED: OnceLock<Shared> = OnceLock::new();

fn shared() -> &'static Shared {
    SHARED.get_or_init(|| {
        let dir =
            zalo_app::default_data_dir().unwrap_or_else(|_| std::env::temp_dir().join("zalux-r"));
        let (tx, rx) = unbounded_channel();
        let shell_tx = tx.clone();
        let core = AppCore::new(dir, tx).expect("khoi tao AppCore that bai");
        Shared {
            core: std::sync::Arc::new(core),
            events: Mutex::new(Some(rx)),
            tx: shell_tx,
        }
    })
}

fn core() -> &'static AppCore {
    &shared().core
}

/// Thế hệ phiên đăng nhập hiện tại từ `AppCore` (tăng đơn điệu mỗi lần đăng nhập / đăng xuất).
pub fn current_session_gen() -> u64 {
    core().current_session_gen()
}

pub fn wallpaper_db_gen() -> u64 {
    core().db.current_db_gen()
}

pub use zalo_app::db::wallpaper::{Effects as WallpaperEffects, MAX_BYTES as WALLPAPER_MAX_BYTES};

pub fn load_wallpaper(
    uid: &str,
    db_gen: u64,
    tid: Option<&str>,
) -> Result<Option<(Vec<u8>, WallpaperEffects)>, String> {
    core().db.wallpaper(uid, db_gen, tid)
}

pub fn save_wallpaper(
    uid: &str,
    db_gen: u64,
    tid: Option<&str>,
    value: Option<(&[u8], WallpaperEffects)>,
) -> Result<(), String> {
    core().db.set_wallpaper(uid, db_gen, tid, value)
}

pub fn take_events() -> Option<UnboundedReceiver<(String, Value)>> {
    shared().events.lock().ok()?.take()
}

/// Sender để `SystemManager` đẩy sự kiện desktop vào event pump của App.
pub fn events_tx() -> zalo_app::EventTx {
    shared().tx.clone()
}

/// Lấy chuỗi Cookie phiên đăng nhập hiện tại (chỉ dùng nội bộ khi cần xác thực
/// xác thực sẵn cho các liên kết tin cậy của Zalo, tuyệt đối không log ra ngoài).
pub fn session_cookie_header() -> String {
    core()
        .cookies
        .lock()
        .map(|c| c.clone())
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------
// Kiểu dữ liệu cho UI
// ---------------------------------------------------------------------------

#[derive(Clone, PartialEq, Debug, Default)]
pub struct Thread {
    pub id: String,
    pub name: String,
    /// Biệt danh (tên gợi nhớ) do người dùng đặt riêng cho liên hệ này (`alias/list/v2`).
    pub alias: String,
    pub last: String,
    pub avatar: String,
    pub group: bool,
    pub oa: bool,
    pub cloud: bool,
    /// `true` nếu thuộc danh bạ bạn bè (`getfriends`), dùng để phân biệt Tin nhắn từ người lạ.
    pub is_friend: bool,
    /// Tối đa 4 URL ảnh đại diện thành viên nhóm (cho stack avatar khi nhóm chưa có avatar riêng).
    pub member_avatars: Vec<String>,
    pub derived: bool,
    pub unread: i64,
    pub last_ts: i64,
    pub presence: String,
    pub pinned: bool,
    /// Thứ tự ghim từ server (`pinconvers/list`), `None` khi chưa ghim hoặc chưa có thứ tự.
    pub pin_order: Option<usize>,
    pub muted: bool,
    pub hidden: bool,
    /// Hội thoại thuộc mục "Khác" (`archivedchat/list` / `update`).
    pub archived: bool,
    /// Tin cuối là do mình gửi (`"Bạn: ..."`).
    pub last_mine: bool,
    /// Hội thoại đã từng có ít nhất 1 tin nhắn do mình gửi (tự thoát khỏi mục "Người lạ").
    pub has_my_msg: bool,
    /// Tên người gửi tin cuối (nhóm: `"{Tên}: ..."`).
    pub last_sender: String,
    /// Các ID thẻ phân loại (`convlabel/get`) gắn cho hội thoại này.
    pub label_ids: Vec<i64>,
    /// Sĩ số nhóm persist (getlg/v3 + backfill getmg-v2); 0 = chưa biết.
    pub member: i64,
    /// Cảm xúc mới nhất vừa được thả trong hội thoại chưa mở `(icon_code, tên_người_thả)`
    /// — hiển thị dòng thứ 3 trên sidebar giống Zalo gốc và tự ẩn khi mở xem hội thoại.
    pub last_reaction: Option<(String, String)>,
    /// Đã đặt mật mã ẩn (cục bộ, 4 chữ số) — hội thoại ẩn CÓ mật mã mới hiện
    /// trong kết quả tìm nhanh và phải nhập mã để mở (chuẩn Zalo gốc).
    pub pin_protected: bool,
}

#[derive(Clone, PartialEq, Debug, Default)]
pub struct ConvLabel {
    pub id: i64,
    pub text: String,
    pub color: String,
    pub conversations: Vec<String>,
}

#[derive(Clone, PartialEq, Debug, Default)]
pub struct LabelState {
    pub version: i64,
    pub labels: Vec<ConvLabel>,
}

#[derive(Clone, PartialEq, Debug, Default)]
pub struct GroupMember {
    pub uid: String,
    pub name: String,
    pub avatar: String,
    pub global: String,
    pub admin: bool,
}

/// Chỉ mục tra cứu thành viên nhóm `O(1)` dùng chung qua `Arc<GroupMemberIndex>` trên `AppStore`
/// để không phải clone toàn bộ `Vec<GroupMember>` trên từng dòng tin nhắn ở 120Hz.
#[derive(Clone, PartialEq, Debug, Default)]
pub struct GroupMemberIndex {
    pub by_uid: HashMap<String, GroupMember>,
    pub by_name_unique: HashMap<String, Option<GroupMember>>,
}

impl GroupMemberIndex {
    pub fn from_members(members: &[GroupMember]) -> Self {
        let mut by_uid = HashMap::with_capacity(members.len().saturating_mul(2));
        let mut by_name_unique: HashMap<String, Option<GroupMember>> =
            HashMap::with_capacity(members.len());

        for m in members {
            let uid = m.uid.trim();
            let global = m.global.trim();
            if !uid.is_empty() && uid != "0" {
                by_uid.insert(uid.to_string(), m.clone());
            }
            if !global.is_empty() && global != "0" {
                by_uid.insert(global.to_string(), m.clone());
            }
            let name = m.name.trim();
            if !name.is_empty() {
                match by_name_unique.get(name) {
                    None => {
                        by_name_unique.insert(name.to_string(), Some(m.clone()));
                    }
                    Some(Some(existing)) => {
                        let ex_uid = existing.uid.trim();
                        let ex_global = existing.global.trim();
                        let same_member = (!uid.is_empty()
                            && uid != "0"
                            && (ex_uid == uid || ex_global == uid))
                            || (!global.is_empty()
                                && global != "0"
                                && (ex_global == global || ex_uid == global));
                        if !same_member {
                            by_name_unique.insert(name.to_string(), None);
                        }
                    }
                    Some(None) => {}
                }
            }
        }

        Self {
            by_uid,
            by_name_unique,
        }
    }

    pub fn get_by_uid(&self, uid: &str) -> Option<&GroupMember> {
        let key = uid.trim();
        if key.is_empty() || key == "0" {
            return None;
        }
        self.by_uid.get(key)
    }

    pub fn resolve(&self, sender_uid: &str, sender_name: &str) -> Option<&GroupMember> {
        let suid = sender_uid.trim();
        if !suid.is_empty() && suid != "0" {
            return self.get_by_uid(suid);
        }
        let sname = sender_name.trim();
        if sname.is_empty() {
            return None;
        }
        self.by_name_unique.get(sname).and_then(|x| x.as_ref())
    }
}

#[derive(Clone, PartialEq, Debug, Default)]
pub struct GroupSettings {
    /// `true` = cấm thành viên thường đổi tên & ảnh đại diện nhóm (`blockName == 1`).
    pub block_name: bool,
    /// Đánh dấu tin nhắn từ trưởng/phó nhóm (`signAdminMsg == 1`).
    pub sign_admin_msg: bool,
    /// Chỉ trưởng/phó nhóm mới được ghim tin nhắn, ghi chú, bình chọn (`setTopicOnly == 1`).
    pub set_topic_only: bool,
    /// Cho phép thành viên mới đọc tin nhắn gần nhất (`enableMsgHistory == 1`).
    pub enable_msg_history: bool,
    /// Khoá tạo ghi chú, nhắc hẹn với thành viên thường (`lockCreatePost == 1`).
    pub lock_create_post: bool,
    /// Khoá tạo bình chọn với thành viên thường (`lockCreatePoll == 1`).
    pub lock_create_poll: bool,
    /// Khoá gửi tin nhắn với thành viên thường (`lockSendMsg == 1`).
    pub lock_send_msg: bool,
    /// Chế độ phê duyệt thành viên mới (`joinAppr == 1`).
    pub join_appr: bool,
    /// Chỉ trưởng/phó nhóm mới được thêm thành viên (`addMemberOnly == 1`).
    pub add_member_only: bool,
    /// Cho phép dùng link tham gia nhóm (`enableLink == 1`).
    pub enable_link: bool,
}

impl GroupSettings {
    pub fn to_patch_value(&self) -> Value {
        json!({
            "blockName": self.block_name,
            "signAdminMsg": self.sign_admin_msg,
            "setTopicOnly": self.set_topic_only,
            "enableMsgHistory": self.enable_msg_history,
            "lockCreatePost": self.lock_create_post,
            "lockCreatePoll": self.lock_create_poll,
            "lockSendMsg": self.lock_send_msg,
            "joinAppr": self.join_appr,
            "addMemberOnly": self.add_member_only,
        })
    }
}

#[derive(Clone, PartialEq, Debug, Default)]
pub struct GroupInfo {
    pub id: String,
    pub name: String,
    pub desc: String,
    pub avatar: String,
    pub total: i64,
    pub creator_id: String,
    pub admin_ids: Vec<String>,
    pub member_avatars: Vec<String>,
    pub settings: GroupSettings,
    pub members: Vec<GroupMember>,
}

#[derive(Clone, PartialEq, Debug, Default)]
pub struct Attachment {
    /// image | video | gif | file | voice | location | link
    pub kind: String,
    pub url: String,
    pub thumb: String,
    /// Link gốc (href|hdUrl|rawUrl) — ảnh full, file .gif/.mp4 của GIF, video
    /// thật. `url` với ảnh/video là THUMBNAIL (parser ưu tiên thumb); không giữ
    /// href thì lightbox/video chỉ mở được bản nhỏ.
    pub href: String,
    pub title: String,
    pub size: i64,
    pub detail: String,
    /// Tin nhắn thư mục chuẩn Zalo PC (`share.file` có `fType == 2` hoặc `fdata.suffix == "[ZaloPC_Folder]"`).
    pub is_folder: bool,
    /// Tổng số tệp bên trong thư mục (từ `fdata.total` / `fileCount`).
    pub file_count: usize,
}

#[derive(Clone, PartialEq, Debug, Default)]
pub struct Reaction {
    pub icon: String,
    pub emoji: String,
    pub count: usize,
    pub users: String,
    /// uid đã thả icon này (đã khử trùng). Realtime reducer cần mức uid để
    /// thay thế/gỡ đúng một người theo bảng ánh xạ `mã cảm xúc -> danh sách uid`.
    pub uids: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MentionSpan {
    pub uid: String,
    pub pos: usize,
    pub len: usize,
}

#[derive(Clone, PartialEq, Debug, Default)]
pub struct QuoteMeta {
    pub owner: String,
    pub owner_id: String,
    pub msg: String,
    pub msg_id: String,
    pub cli_id: String,
    pub ts: i64,
    pub thumb: String,
    pub media_type: String,
}

#[derive(Clone, PartialEq, Debug)]
pub struct PendingText {
    pub client_id: i64,
    pub thread_id: String,
    pub session_gen: u64,
    pub quote: Option<Value>,
    pub mentions: Option<Value>,
    pub styles: Option<Value>,
}

#[derive(Clone, PartialEq, Debug, Default)]
pub struct Message {
    pub id: String,
    pub cli_id: String,
    pub text: String,
    pub ts: i64,
    pub mine: bool,
    pub sender: String,
    pub sender_uid: String,
    pub kind: String,
    /// Nội dung JSON gốc (để chuyển tiếp đúng loại tin).
    pub raw: String,
    pub attachment: Option<Attachment>,
    /// Trích dẫn (`quote` / `quoted` / `reply`) đã phân tích sẵn một lần khi nạp tin.
    pub quote: Option<QuoteMeta>,
    /// (sticker_id, cat_id)
    pub sticker: Option<(i64, i64)>,
    pub starred: bool,
    pub reactions: Vec<Reaction>,
    /// uid → tên người thả (`reaction_users` từ backend; có thể thiếu với
    /// tin cũ). Viewer modal dùng để suy tên, fallback uid rút gọn.
    pub reaction_users: HashMap<String, String>,
    /// Danh sách nhắc tên `@user` / `@All` với offset UTF-16 (`pos`, `len`).
    pub mentions: Vec<MentionSpan>,
    /// Tin optimistic đang gửi.
    pub pending: bool,
    /// Gửi lỗi (giữ bubble để thử lại).
    pub failed: bool,
    /// Chỉ giữ trong RAM khi chờ gửi hoặc chờ người dùng thử lại.
    pub retry_text: Option<std::sync::Arc<PendingText>>,
    /// Nội dung rich đã giải mã cho tin OA/ZInstant/webcontent/action-list.
    /// `None` = render text thường. Xem `zalo_app::rich` + `ui::rich::RichCard`.
    pub rich: Option<zalo_app::rich::RichMessage>,
    /// Nội dung định dạng văn bản RTF / ZStyle (`action: "rtf"`, `styles[]`, nền thẻ).
    pub rtf: Option<zalo_app::rtf::RtfDocument>,
    /// Người nhận đã nhận (chat-event `delivered`, theo mốc ts).
    pub delivered: bool,
    /// Người nhận đã xem (chat-event `seen`, theo mốc ts).
    pub seen: bool,
    /// Tin nhắn đã ẩn cục bộ (chỉ hiện khi bật nút "Mở mắt xem tin đã ẩn").
    pub hidden: bool,
}

#[derive(Clone, PartialEq, Debug, Default)]
pub struct MediaPhoto {
    pub url: String,
    pub thumb: String,
    pub href: String,
    pub kind: String,
    pub ts: i64,
    pub msg_id: String,
    pub cli_id: String,
}

#[derive(Clone, PartialEq, Debug, Default)]
pub struct MediaFile {
    pub title: String,
    pub href: String,
    pub size: i64,
    pub description: String,
    pub ts: i64,
    pub ext: String,
    pub synced: bool,
    pub local_path: String,
    pub msg_id: String,
    pub cli_id: String,
}

#[derive(Clone, PartialEq, Debug, Default)]
pub struct MediaLink {
    pub url: String,
    pub title: String,
    pub host: String,
    pub thumb: String,
    pub ts: i64,
    pub msg_id: String,
    pub cli_id: String,
}

#[derive(Clone, PartialEq, Debug, Default)]
pub struct Media {
    pub photos: Vec<MediaPhoto>,
    pub files: Vec<MediaFile>,
    pub links: Vec<MediaLink>,
}

#[derive(Clone, PartialEq, Debug, Default)]
pub struct PinnedItem {
    pub id: String,
    pub msg_id: String,
    pub cli_id: String,
    pub title: String,
    pub sender: String,
    pub ts: i64,
}

#[derive(Clone, PartialEq, Debug, Default)]
pub struct Reminder {
    pub id: String,
    pub title: String,
    pub emoji: String,
    pub ts: i64,
}

#[derive(Clone, PartialEq, Debug, Default)]
pub struct StickerHit {
    pub id: i64,
    pub cat_id: i64,
    pub kind: i64,
    /// URL ảnh gốc do Zalo API (`stickerUrl`) trả về nếu có; rỗng → dùng `sticker_url(id, size)`.
    pub url: String,
}

impl StickerHit {
    pub fn thumb_src(&self, size: u32) -> String {
        if !self.url.is_empty() && self.url.starts_with("https://") {
            self.url.clone()
        } else {
            sticker_url(self.id, size)
        }
    }
}

fn str_of(v: &Value, key: &str) -> String {
    v.get(key)
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string()
}

fn num_of(v: &Value, key: &str) -> i64 {
    let Some(x) = v.get(key) else { return 0 };
    match x {
        Value::Number(n) => n.as_i64().unwrap_or(0),
        Value::String(s) => s.parse::<i64>().unwrap_or(0),
        _ => 0,
    }
}

fn bool_of(v: &Value, key: &str) -> bool {
    match v.get(key) {
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_i64().unwrap_or(0) != 0,
        _ => false,
    }
}

fn arr_of<'a>(v: &'a Value, key: &str) -> &'a [Value] {
    v.get(key)
        .and_then(|x| x.as_array())
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

fn parse_jsonish(s: &str) -> Value {
    if s.trim().is_empty() {
        return Value::Null;
    }
    serde_json::from_str::<Value>(s).unwrap_or(Value::Null)
}

/// URL ảnh sticker tĩnh trên CDN Zalo (host `*.zadn.vn` — `photo_thumb` cho phép).
pub fn sticker_url(id: i64, size: u32) -> String {
    format!("https://zalo-api.zadn.vn/api/emoticon/sticker/webpc?eid={id}&size={size}")
}

/// Metadata dải sprite sticker động (chỉ tồn tại khi sticker có >= 2 khung hình).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StickerSpriteMeta {
    pub uri: String,
    pub frames: u32,
}

const STICKER_SPRITE_CACHE_MAX: usize = 256;

struct StickerSpriteCache {
    map: HashMap<i64, Option<StickerSpriteMeta>>,
    order: VecDeque<i64>,
}

impl StickerSpriteCache {
    fn new() -> Self {
        Self {
            map: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    fn get(&self, id: &i64) -> Option<&Option<StickerSpriteMeta>> {
        self.map.get(id)
    }

    fn insert(&mut self, id: i64, val: Option<StickerSpriteMeta>) {
        if self.map.contains_key(&id) {
            self.map.insert(id, val);
            return;
        }
        while self.map.len() >= STICKER_SPRITE_CACHE_MAX {
            let Some(oldest) = self.order.pop_front() else {
                self.map.clear();
                break;
            };
            self.map.remove(&oldest);
        }
        self.order.push_back(id);
        self.map.insert(id, val);
    }

    fn clear(&mut self) {
        self.map.clear();
        self.order.clear();
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.map.len()
    }
}

static STICKER_SPRITE_CACHE: OnceLock<Mutex<StickerSpriteCache>> = OnceLock::new();

fn sticker_sprite_cache() -> &'static Mutex<StickerSpriteCache> {
    STICKER_SPRITE_CACHE.get_or_init(|| Mutex::new(StickerSpriteCache::new()))
}

/// Tải trực tiếp bytes dải sprite sticker động (`sprite?eid={id}&size=130`) không qua base64.
pub async fn sticker_sprite_raw_bytes(id: i64) -> Option<(Vec<u8>, u32)> {
    if id <= 0 {
        return None;
    }
    let lease = img_lock(&format!("stk-sprite:{id}"));
    let _guard = lease.lock.lock().await;
    let (path, w, h) = core().sticker_sprite_raw(id).await.ok()?;
    let frames = if h > 0 {
        ((w as f64) / (h as f64)).round().max(1.0) as u32
    } else {
        1
    };
    if frames < 2 {
        return None;
    }
    let bytes = tokio::fs::read(&path).await.ok()?;
    Some((bytes, frames))
}

/// Tải và cache thông tin sprite sticker động (mỗi `id` chỉ probe 1 lần trong giới hạn cache).
pub async fn sticker_sprite_meta(id: i64) -> Option<StickerSpriteMeta> {
    if id <= 0 {
        return None;
    }
    let cache = sticker_sprite_cache();
    if let Ok(g) = cache.lock() {
        if let Some(hit) = g.get(&id) {
            return hit.clone();
        }
    }
    let lease = img_lock(&format!("stk-sprite:{id}"));
    let _guard = lease.lock.lock().await;
    if let Ok(g) = cache.lock() {
        if let Some(hit) = g.get(&id) {
            return hit.clone();
        }
    }
    let res = match core().sticker_sprite_raw(id).await {
        Ok((path, w, h)) => {
            let frames = if h > 0 {
                ((w as f64) / (h as f64)).round().max(1.0) as u32
            } else {
                1
            };
            if frames >= 2 {
                let uri = if zasset_enabled() {
                    path.file_name()
                        .and_then(|n| n.to_str())
                        .map(|name| format!("zasset://localhost/thumb/{name}"))
                } else {
                    tokio::fs::read(&path).await.ok().map(|bytes| {
                        let mime = if path.extension().and_then(|e| e.to_str()) == Some("webp") {
                            "image/webp"
                        } else {
                            "image/png"
                        };
                        let mut out = format!("data:{mime};base64,");
                        base64::engine::general_purpose::STANDARD.encode_string(bytes, &mut out);
                        out
                    })
                };
                uri.map(|u| StickerSpriteMeta { uri: u, frames })
            } else {
                None
            }
        }
        Err(_) => None,
    };
    if let Ok(mut g) = cache.lock() {
        g.insert(id, res.clone());
    }
    res
}

// ---------------------------------------------------------------------------
// Phiên
// ---------------------------------------------------------------------------

pub async fn restore() -> Value {
    tokio::spawn(async move { core().session_status().await })
        .await
        .unwrap_or_else(|_| serde_json::json!({"logged_in": false}))
}

pub async fn qr_start() -> Result<String, String> {
    let v = core().qr_start().await?;
    v.get("qr_image")
        .and_then(|x| x.as_str())
        .map(String::from)
        .ok_or_else(|| "Không nhận được ảnh QR".to_string())
}

pub async fn qr_cancel() -> Result<(), String> {
    core().qr_cancel().await
}

pub async fn logout(wipe: bool) -> Result<(), String> {
    core().logout(wipe).await
}

// ---------------------------------------------------------------------------
// Hội thoại
// ---------------------------------------------------------------------------

static LABELS_CACHE: OnceLock<Mutex<LabelState>> = OnceLock::new();

fn labels_cache() -> &'static Mutex<LabelState> {
    LABELS_CACHE.get_or_init(|| Mutex::new(LabelState::default()))
}

pub fn cached_labels() -> LabelState {
    labels_cache()
        .lock()
        .map(|g| g.clone())
        .unwrap_or_default()
}

fn default_label_palette() -> Vec<ConvLabel> {
    vec![
        ConvLabel { id: 1, text: "Khách hàng".into(), color: "#ef4444".into(), conversations: vec![] },
        ConvLabel { id: 2, text: "Gia đình".into(), color: "#f97316".into(), conversations: vec![] },
        ConvLabel { id: 3, text: "Công việc".into(), color: "#eab308".into(), conversations: vec![] },
        ConvLabel { id: 4, text: "Bạn bè".into(), color: "#22c55e".into(), conversations: vec![] },
        ConvLabel { id: 5, text: "Trả lời sau".into(), color: "#3b82f6".into(), conversations: vec![] },
    ]
}

fn parse_labels_value(v: &Value) -> LabelState {
    let version = v
        .get("version")
        .or_else(|| v.pointer("/data/version"))
        .and_then(|x| x.as_i64())
        .unwrap_or(0);
    let raw_data = v
        .get("labelData")
        .or_else(|| v.pointer("/data/labelData"))
        .cloned()
        .unwrap_or(Value::Null);
    let arr = match raw_data {
        Value::String(s) => serde_json::from_str::<Value>(&s)
            .ok()
            .and_then(|x| x.as_array().cloned())
            .unwrap_or_default(),
        Value::Array(a) => a,
        _ => Vec::new(),
    };
    let mut labels = Vec::new();
    for item in arr {
        let id = item.get("id").and_then(|x| x.as_i64()).unwrap_or(0);
        let text = item
            .get("text")
            .or_else(|| item.get("name"))
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        if id == 0 || text.is_empty() {
            continue;
        }
        let color = item
            .get("color")
            .and_then(|x| x.as_str())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("#3b82f6")
            .to_string();
        let conversations: Vec<String> = item
            .get("conversations")
            .and_then(|x| x.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|x| {
                        x.as_str()
                            .map(String::from)
                            .or_else(|| x.as_i64().map(|n| n.to_string()))
                    })
                    .collect()
            })
            .unwrap_or_default();
        labels.push(ConvLabel {
            id,
            text,
            color,
            conversations,
        });
    }
    if labels.is_empty() {
        labels = default_label_palette();
    }
    LabelState { version, labels }
}

fn extract_id_list(v: &Value, keys: &[&str]) -> Vec<String> {
    let mut out = Vec::new();
    let collect_arr = |arr: &[Value], out: &mut Vec<String>| {
        for item in arr {
            if let Some(s) = item.as_str() {
                let s = s.trim_start_matches(['u', 'g']);
                if !s.is_empty() {
                    out.push(s.to_string());
                }
            } else if let Some(obj) = item.as_object() {
                for k in ["thread_id", "threadId", "id", "toid", "grid"] {
                    if let Some(s) = obj.get(k).and_then(|x| x.as_str()) {
                        let s = s.trim_start_matches(['u', 'g']);
                        if !s.is_empty() {
                            out.push(s.to_string());
                            break;
                        }
                    } else if let Some(n) = obj.get(k).and_then(|x| x.as_i64()) {
                        out.push(n.to_string());
                        break;
                    }
                }
            }
        }
    };
    for k in keys {
        if let Some(arr) = v.get(*k).and_then(|x| x.as_array()) {
            collect_arr(arr, &mut out);
        }
        if let Some(arr) = v.pointer(&format!("/data/{k}")).and_then(|x| x.as_array()) {
            collect_arr(arr, &mut out);
        }
    }
    if let Some(arr) = v.as_array() {
        collect_arr(arr, &mut out);
    }
    out
}

/// Tầng 1 tức thì (< 3ms): đọc danh sách hội thoại + tin cuối đã lưu từ SQLite (`conversations`)
/// để sidebar & hội thoại đầu hiện NGAY khi mở app mà không phải chờ 5–6 giây API mạng.
pub fn threads_local_instant() -> Vec<Thread> {
    let convs = core().db.conversations();
    if convs.is_empty() {
        return Vec::new();
    }
    let names = core().db.user_names();
    let aliases: HashMap<String, String> = core()
        .db
        .setting("user_aliases")
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    let muted_set = core().db.server_muted_ids();
    let ids: Vec<String> = convs
        .iter()
        .filter(|r| !r.id.trim().is_empty() && r.id != "0")
        .map(|r| r.id.clone())
        .collect();
    let (previews, sender_meta) = core().db.latest_preview_and_sender_batch(&ids, &names);
    let my_msg_threads = core().db.threads_with_my_messages();
    if let Some(cloud_id) = convs
        .iter()
        .find(|r| r.conv_type == "cloud" && !r.id.trim().is_empty())
        .map(|r| r.id.clone())
    {
        cache_send2me_id(Some(cloud_id));
    }
    let mut out: Vec<Thread> = convs
        .into_iter()
        .filter(|r| !r.id.trim().is_empty() && r.id != "0")
        .map(|r| {
            let is_group = r.conv_type == "group";
            let is_oa = r.conv_type == "oa";
            let is_cloud = r.conv_type == "cloud";
            let alias = if !is_group {
                aliases
                    .get(&r.id)
                    .map(|s| s.trim())
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
            } else {
                None
            };
            let name = if let Some(ref al) = alias {
                al.clone()
            } else if !r.name.trim().is_empty() {
                r.name.clone()
            } else if let Some(n) = names.get(&r.id).filter(|s| !s.trim().is_empty()) {
                n.clone()
            } else if is_cloud {
                "Cloud của tôi".to_string()
            } else {
                r.id.clone()
            };
            let muted = r.muted || muted_set.contains(&r.id);
            let (last, last_ts) = if let Some((_mt, text, ts, dir, sender)) = previews.get(&r.id) {
                let ts = *ts;
                if ts > 0 && ts >= r.last_ts && !text.trim().is_empty() && text != "[Tin nhắn]" {
                    let body: String = text.trim().chars().take(120).collect();
                    let formatted = if dir == "me" {
                        if body.starts_with("Bạn:") || body.starts_with("You:") {
                            body
                        } else {
                            format!("Bạn: {body}")
                        }
                    } else if is_group {
                        let s = sender.trim();
                        let valid_name = !s.is_empty()
                            && !(s.len() >= 24 && s.bytes().all(|b| b.is_ascii_alphanumeric()))
                            && !s.bytes().all(|b| b.is_ascii_digit());
                        if valid_name && !body.starts_with(&format!("{s}:")) {
                            format!("{s}: {body}")
                        } else {
                            body
                        }
                    } else {
                        body
                    };
                    (formatted, ts)
                } else {
                    (r.last_text, r.last_ts)
                }
            } else {
                (r.last_text, r.last_ts)
            };
            let (last_mine, last_sender) = sender_meta
                .get(&r.id)
                .cloned()
                .unwrap_or((false, String::new()));
            let has_my_msg = last_mine || my_msg_threads.contains(&r.id);
            let alias_val = alias.unwrap_or_default();
            Thread {
                id: r.id,
                name,
                alias: alias_val,
                last,
                avatar: r.avatar,
                group: is_group,
                oa: is_oa,
                cloud: is_cloud,
                is_friend: !is_group && !is_oa && !is_cloud,
                member_avatars: r.member_avatars,
                derived: false,
                unread: r.unread.max(0),
                last_ts,
                presence: String::new(),
                pinned: r.pinned,
                pin_order: None,
                muted,
                hidden: r.hidden,
                archived: false,
                last_mine,
                has_my_msg,
                last_sender,
                label_ids: Vec::new(),
                member: r.member_count,
                last_reaction: None,
                pin_protected: false,
            }
        })
        .collect();
    sort_threads(&mut out);
    out
}

/// Phiên bản bất đồng bộ của `threads_local_instant` chạy trên blocking pool
/// để không chạm khoá SQLite trên luồng UI chính.
pub async fn threads_local_instant_async() -> Vec<Thread> {
    tokio::task::spawn_blocking(threads_local_instant)
        .await
        .unwrap_or_default()
}

pub async fn threads() -> Result<Vec<Thread>, String> {
    // Đẩy toàn bộ nạp danh sách hội thoại + SQLite sang worker pool Tokio để KHÔNG BAO GIỜ
    // chặn luồng giao diện chính (tránh đơ khung hình khi nạp danh sách lớn).
    tokio::spawn(threads_inner())
        .await
        .map_err(|e| e.to_string())?
}

fn aux_thread_cache() -> &'static Mutex<(String, Vec<String>, Vec<String>, Vec<String>)> {
    static AUX_THREAD_CACHE: OnceLock<
        Mutex<(String, Vec<String>, Vec<String>, Vec<String>)>,
    > = OnceLock::new();
    AUX_THREAD_CACHE.get_or_init(|| Mutex::new((String::new(), Vec::new(), Vec::new(), Vec::new())))
}

async fn threads_inner() -> Result<Vec<Thread>, String> {
    let (threads, pins, hidden_res, archived_res, labels_res) = tokio::join!(
        core().threads(),
        core().get_pin_conversations(),
        core().get_hidden_conversations(),
        core().get_archived_conversations(),
        core().get_conversation_labels(),
    );
    let vals = threads?;

    let me_uid = core().current_uid().unwrap_or_default();
    let aux_lock = aux_thread_cache();

    let pins_ok = pins.is_ok();
    let parsed_pins: Option<Vec<String>> = pins.ok().map(|v| {
        let mut out = Vec::new();
        for list in [
            v.get("conversations")
                .or_else(|| v.pointer("/data/conversations"))
                .or_else(|| v.get("data"))
                .and_then(|x| x.as_array()),
            v.get("otherTabConvs")
                .or_else(|| v.pointer("/data/otherTabConvs"))
                .and_then(|x| x.as_array()),
        ]
        .into_iter()
        .flatten()
        {
            for x in list {
                if let Some(s) = x.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                    if !out.iter().any(|p| p == s) {
                        out.push(s.to_string());
                    }
                }
            }
        }
        out
    });
    let parsed_hidden: Option<Vec<String>> = hidden_res
        .ok()
        .map(|v| extract_id_list(&v, &["threads", "hidden_convers", "conversations", "data"]));
    let parsed_archived: Option<Vec<String>> = archived_res
        .ok()
        .map(|v| extract_id_list(&v, &["ids", "items", "conversations", "threads", "data"]));

    // Giữ bản gần nhất theo `me_uid` nếu các API phụ (pin / hidden / archived / labels) tạm lỗi
    // để tránh hàng loạt thẻ trên sidebar bị nháy mất ghim, mất nhãn màu hoặc nhảy tab.
    let (pin_ids, hidden_ids, archived_ids) = if let Ok(mut g) = aux_lock.lock() {
        if g.0 != me_uid {
            *g = (me_uid.clone(), Vec::new(), Vec::new(), Vec::new());
        }
        if let Some(v) = parsed_pins {
            g.1 = v;
        }
        if let Some(v) = parsed_hidden {
            g.2 = v;
        }
        if let Some(v) = parsed_archived {
            g.3 = v;
        }
        (g.1.clone(), g.2.clone(), g.3.clone())
    } else {
        (
            parsed_pins.unwrap_or_default(),
            parsed_hidden.unwrap_or_default(),
            parsed_archived.unwrap_or_default(),
        )
    };
    if pins_ok {
        core().sync_pinned_flags(&pin_ids);
    }
    // Trạng thái tắt thông báo đã được `core().threads()` đồng bộ chuẩn (lọc hết hạn +
    // chuẩn hoá id) vào `v["muted"]` và `db.server_muted_ids()`.
    let server_muted = core().db.server_muted_ids();
    let mute_ids: Vec<String> = Vec::new();
    let label_state = match labels_res {
        Ok(v) => {
            let st = parse_labels_value(&v);
            if let Ok(mut g) = labels_cache().lock() {
                *g = st.clone();
            }
            st
        }
        Err(_) => labels_cache()
            .lock()
            .ok()
            .map(|g| g.clone())
            .unwrap_or_else(|| LabelState {
                version: 0,
                labels: default_label_palette(),
            }),
    };
    // Mật mã ẩn cục bộ (4 chữ số): hội thoại ẩn có mật mã mới hiện ở search.
    let local_pin_ids: std::collections::HashSet<String> = core()
        .thread_pin_ids()
        .into_iter()
        .collect();

    let mut out: Vec<Thread> = vals
        .iter()
        .map(|v| {
            let mut t = thread_from_value(v, &pin_ids, &mute_ids);
            if !t.group && !t.oa && !t.cloud {
                // Chỉ tin trạng thái `"online"` từ nguồn chuẩn (`/api/social/profile/lastOnline`
                // hoặc WS `online_status` có TTL), KHÔNG tự tổng hợp chấm xanh từ `lastActionTime`
                // của `getfriends` vì dễ lệch múi/trễ và bỏ qua cài đặt ẩn trạng thái hoạt động.
                if let Some(cached) = cached_friend_presence(&t.id) {
                    t.presence = cached.unwrap_or_default();
                } else {
                    let last_act = num_of(v, "last_active");
                    if let Some(p) = format_last_online(last_act).filter(|s| s != "online") {
                        t.presence = p;
                    } else {
                        t.presence.clear();
                    }
                }
            }
            if hidden_ids.iter().any(|h| h == &t.id) {
                t.hidden = true;
            }
            if local_pin_ids.contains(&t.id) {
                t.pin_protected = true;
            }
            if archived_ids.iter().any(|a| a == &t.id) {
                t.archived = true;
            }
            let prefix = if t.group { "g" } else { "u" };
            let prefixed = format!("{prefix}{}", t.id);
            for lb in &label_state.labels {
                if lb.conversations.iter().any(|c| c == &t.id || c == &prefixed) {
                    t.label_ids.push(lb.id);
                }
            }
            t
        })
        .filter(|t| !t.id.is_empty())
        .collect();

    // Vật chất hoá các hội thoại ĐÃ GHIM trên server nhưng chưa có trong `friends`/`groups`/`get-last-msgs`
    // (vd. người lạ, OA, hoặc hội thoại chưa kịp đồng bộ) để hội thoại ghim không bao giờ biến mất.
    let mut missing_pin_users: Vec<String> = Vec::new();
    let mut missing_pins: Vec<(String, bool, usize)> = Vec::new();
    for (idx, raw) in pin_ids.iter().enumerate() {
        let (raw_id, is_group) = if let Some(g) = raw.strip_prefix('g') {
            (g.to_string(), true)
        } else if let Some(u) = raw.strip_prefix('u') {
            (u.to_string(), false)
        } else {
            (raw.clone(), false)
        };
        if raw_id.is_empty() || out.iter().any(|t| t.id == raw_id) {
            continue;
        }
        if !is_group {
            missing_pin_users.push(raw_id.clone());
        }
        missing_pins.push((raw_id, is_group, idx));
    }
    if !missing_pins.is_empty() {
        let mut user_meta: HashMap<String, (String, String)> = HashMap::new();
        if !missing_pin_users.is_empty() {
            let profs = core().user_profiles_bulk(&missing_pin_users).await;
            for (uid, p) in profs {
                let name = p
                    .get("displayName")
                    .or_else(|| p.get("zaloName"))
                    .or_else(|| p.get("name"))
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_string();
                let av = p
                    .get("avatar")
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_string();
                user_meta.insert(uid, (name, av));
            }
        }
        for (raw_id, is_group, idx) in missing_pins {
            let (name, avatar) = if is_group {
                match core().group_info(&raw_id).await {
                    Ok(g) => (
                        str_of(&g, "name"),
                        str_of(&g, "avatar"),
                    ),
                    Err(_) => (String::new(), String::new()),
                }
            } else {
                user_meta.remove(&raw_id).unwrap_or_default()
            };
            let display_name = if !name.is_empty() {
                name
            } else if is_group {
                format!("Nhóm {raw_id}")
            } else if raw_id.len() > 4 {
                format!("Người dùng …{}", &raw_id[raw_id.len() - 4..])
            } else {
                raw_id.clone()
            };
            let archived = archived_ids.iter().any(|a| a == &raw_id);
            let muted = server_muted.contains(&raw_id);
            let hidden = hidden_ids.iter().any(|h| h == &raw_id);
            out.push(Thread {
                id: raw_id,
                name: display_name,
                avatar,
                group: is_group,
                pinned: true,
                pin_order: Some(idx),
                muted,
                hidden,
                archived,
                derived: true,
                ..Default::default()
            });
        }
    }

    sort_threads(&mut out);
    Ok(out)
}

/// Sắp xếp danh sách hội thoại:
/// 1) Hội thoại ghim lên đầu (giữ đúng thứ tự ghim server `pin_order`).
/// 2) Không ẩn trước ẩn.
/// 3) Tin nhắn cuối mới nhất (`last_ts`) giảm dần.
/// 4) Tie-breaker ổn định theo tên + id.
pub fn sort_threads(list: &mut [Thread]) {
    list.sort_by(|a, b| {
        b.pinned
            .cmp(&a.pinned)
            .then_with(|| {
                if a.pinned && b.pinned {
                    a.pin_order
                        .unwrap_or(usize::MAX)
                        .cmp(&b.pin_order.unwrap_or(usize::MAX))
                } else {
                    std::cmp::Ordering::Equal
                }
            })
            .then(a.hidden.cmp(&b.hidden))
            .then(b.last_ts.cmp(&a.last_ts))
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            .then_with(|| a.id.cmp(&b.id))
    });
}

/// Tra cứu tên hội thoại tức thì từ SQLite cục bộ (hỗ trợ thông báo desktop
/// và fallback hiển thị khi cache RAM chưa có hội thoại).
pub fn thread_name_from_db(tid: &str) -> Option<String> {
    if tid.trim().is_empty() {
        return None;
    }
    core().db.conversation_name(tid)
}

pub fn is_thread_muted_in_db(tid: &str) -> bool {
    let t = tid.trim();
    if t.is_empty() {
        return false;
    }
    if core().db.server_muted_ids().contains(t) {
        return true;
    }
    core()
        .db
        .conversations()
        .into_iter()
        .find(|c| c.id == t)
        .map(|c| c.muted)
        .unwrap_or(false)
}

fn parse_mentions_value(raw: &Value) -> Vec<MentionSpan> {
    let owned_arr;
    let arr: &[Value] = match raw {
        Value::Array(a) => a.as_slice(),
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return Vec::new();
            }
            match serde_json::from_str::<Value>(trimmed) {
                Ok(Value::Array(a)) => {
                    owned_arr = a;
                    owned_arr.as_slice()
                }
                _ => return Vec::new(),
            }
        }
        _ => return Vec::new(),
    };
    let mut out = Vec::new();
    for item in arr {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let uid = match obj.get("uid") {
            Some(Value::String(s)) => s.trim().to_string(),
            Some(Value::Number(n)) => n.to_string(),
            _ => String::new(),
        };
        let parse_usize = |val: Option<&Value>| -> Option<usize> {
            match val {
                Some(Value::Number(n)) => n.as_u64().map(|x| x as usize),
                Some(Value::String(s)) => s.trim().parse::<usize>().ok(),
                _ => None,
            }
        };
        let Some(pos) = parse_usize(obj.get("pos")) else {
            continue;
        };
        let Some(len) = parse_usize(obj.get("len")) else {
            continue;
        };
        if uid.is_empty() || len == 0 {
            continue;
        }
        out.push(MentionSpan { uid, pos, len });
    }
    out.sort_by(|a, b| a.pos.cmp(&b.pos).then_with(|| b.len.cmp(&a.len)));
    out.dedup();
    out
}

fn extract_mentions(v: &Value, c: &Value) -> Vec<MentionSpan> {
    if let Some(raw) = c.get("mentions") {
        let spans = parse_mentions_value(raw);
        if !spans.is_empty() {
            return spans;
        }
    }
    if let Some(raw) = c.pointer("/propertyExt/mentions") {
        let spans = parse_mentions_value(raw);
        if !spans.is_empty() {
            return spans;
        }
    }
    if let Some(Value::String(s)) = c.get("propertyExt") {
        let ext = parse_jsonish(s);
        if let Some(raw) = ext.get("mentions") {
            let spans = parse_mentions_value(raw);
            if !spans.is_empty() {
                return spans;
            }
        }
    }
    if let Some(raw) = v.get("mentions") {
        let spans = parse_mentions_value(raw);
        if !spans.is_empty() {
            return spans;
        }
    }
    Vec::new()
}

/// Kiểm tra payload `content` có chứa trường mà UI đọc trực tiếp từ `Message.raw`
/// (quote, ảnh/media/album, poll, reminder, decor, link gợi ý, highlight hệ thống).
fn raw_needed_by_ui(raw: &str) -> bool {
    const UI_KEYS: &[&str] = &[
        "quote",
        "href",
        "oriUrl",
        "thumb",
        "groupLayoutId",
        "decorInfo",
        "templateId=11397",
        "action.group.create.reminder",
        "msginfo.actionlist",
        "poll",
        "creator",
        "recommened.link",
        "duration",
        "voiceDuration",
        "width",
        "height",
        "params",
        "highlight",
    ];
    UI_KEYS.iter().any(|k| raw.contains(k))
}

/// Cắt gọn các chuỗi JSON/HTML `content` khổng lồ (> 2 KiB, thường là OA/ZInstant/Ecard
/// đã được phân tích đầy đủ vào `Message.rich`) khỏi RAM trong khi vẫn giữ nguyên trên SQLite.
fn compact_raw_for_ram(content: String, has_rich: bool) -> String {
    if has_rich && content.len() > 2048 && !raw_needed_by_ui(&content) {
        String::new()
    } else {
        content
    }
}

fn quote_fallback_for_media_type(cli_msg_type: i64, media_type: &str) -> &'static str {
    match cli_msg_type {
        31 => "[Tin nhắn thoại]",
        32 | 37 => "[Hình ảnh]",
        36 => "[Sticker]",
        38 => "[Danh thiếp]",
        40 => "[Liên kết]",
        43 => "[Vị trí]",
        44 => "[Video]",
        46 => "[Tệp]",
        49 => "[GIF]",
        52 | 61 => "[Nội dung chia sẻ]",
        _ => match media_type {
            "chat.voice" | "chat.voice.msg" | "voice" => "[Tin nhắn thoại]",
            "chat.photo" | "chat.doodle" | "photo" | "image" => "[Hình ảnh]",
            "chat.sticker" | "sticker" => "[Sticker]",
            "chat.contact" | "chat.vcard" | "contact" => "[Danh thiếp]",
            "chat.recommended" | "chat.link" | "link" => "[Liên kết]",
            "chat.location" | "chat.location.new" | "location" => "[Vị trí]",
            "chat.video" | "chat.video.msg" | "chat.video.live.msg" | "video" => "[Video]",
            "share.file" | "chat.file" | "file" => "[Tệp]",
            "chat.gif" | "gif" => "[GIF]",
            "chat.webcontent" | "chat.webcontent.v2" => "[Nội dung chia sẻ]",
            _ => "",
        },
    }
}

/// Nhận diện chuỗi JSON thô (`{"phone":...,"qrCodeUrl":...}` hoặc mảng object)
/// để không bao giờ hiển thị nhầm payload kỹ thuật làm nội dung bong bóng, quote hay preview.
pub fn looks_like_raw_json(s: &str) -> bool {
    let t = s.trim();
    if t.len() < 2 {
        return false;
    }
    let is_obj = t.starts_with('{') && t.ends_with('}');
    let is_arr = t.starts_with('[') && t.ends_with(']') && t.contains("\":");
    if !is_obj && !is_arr {
        return false;
    }
    serde_json::from_str::<Value>(t)
        .map(|v| v.is_object() || v.is_array())
        .unwrap_or(false)
}

/// Phân tích sẵn thông tin trích dẫn (`quote` / `quoted` / `reply`) từ JSON `content`.
pub fn parse_quote_meta(content: &Value) -> Option<QuoteMeta> {
    let raw = content
        .get("quote")
        .or_else(|| content.get("quoted"))
        .or_else(|| content.get("reply"))?;
    let owned_obj;
    let obj = match raw {
        Value::Object(_) => raw,
        Value::String(s) => {
            let t = s.trim();
            if !t.starts_with('{') {
                return None;
            }
            owned_obj = serde_json::from_str::<Value>(t).ok()?;
            if !owned_obj.is_object() {
                return None;
            }
            &owned_obj
        }
        _ => return None,
    };

    let text = |keys: &[&str]| -> String {
        for k in keys {
            if let Some(v) = obj.get(*k) {
                match v {
                    Value::String(s) if !s.trim().is_empty() => return s.trim().to_string(),
                    Value::Number(n) => return n.to_string(),
                    _ => {}
                }
            }
        }
        String::new()
    };

    let owner = text(&["owner", "ownerName", "fromD", "name", "username"]);
    let owner_id = text(&["ownerId", "fromUid", "qmsgOwner"]);
    let msg_id = text(&["globalMsgId", "msgId", "qmsgId"]);
    let cli_id = text(&["cliMsgId", "qmsgCliId", "clientId"]);
    let cli_msg_type = obj
        .get("cliMsgType")
        .or_else(|| obj.get("qmsgType"))
        .and_then(|v| v.as_i64().or_else(|| v.as_str()?.trim().parse().ok()))
        .unwrap_or(0);
    let mut media_type = text(&["mediaType", "cliMsgType", "qmsgType", "msgType"]);

    let att_v: Option<Value> = match obj.get("attach") {
        Some(Value::String(s)) if !s.trim().is_empty() => {
            serde_json::from_str::<Value>(s.trim()).ok()
        }
        Some(v @ Value::Object(_)) => Some(v.clone()),
        _ => None,
    };

    let mut thumb = text(&["thumb"]);
    if thumb.is_empty() {
        if let Some(av) = att_v.as_ref() {
            thumb = av
                .get("thumb")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
        }
    }
    if media_type.is_empty() {
        if let Some(av) = att_v.as_ref() {
            media_type = av
                .get("mediaType")
                .or_else(|| av.get("type"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
        }
    }

    let mut msg = text(&["msg", "text", "message", "content", "partialQuote"]);
    let is_structured_quote =
        cli_msg_type != 0 || !media_type.is_empty() || att_v.is_some() || msg.contains("qrCodeUrl");
    if is_structured_quote && looks_like_raw_json(&msg) {
        let jv = parse_jsonish(&msg);
        let extracted = str_of(&jv, "caption");
        msg = if !extracted.trim().is_empty() && !looks_like_raw_json(&extracted) {
            extracted.trim().to_string()
        } else {
            String::new()
        };
    }
    if msg.is_empty() {
        let cand = text(&["title", "description"]);
        if !looks_like_raw_json(&cand) {
            msg = cand;
        }
    }
    if msg.is_empty() {
        if let Some(av) = att_v.as_ref() {
            let cand = av
                .get("title")
                .or_else(|| av.get("description"))
                .or_else(|| av.get("href"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            if !looks_like_raw_json(&cand) {
                msg = cand;
            }
        }
    }
    if msg.is_empty() {
        let fb = quote_fallback_for_media_type(cli_msg_type, &media_type);
        if !fb.is_empty() {
            msg = fb.to_string();
        }
    }

    let ts = match obj
        .get("ts")
        .or_else(|| obj.get("time"))
        .or_else(|| obj.get("msgTime"))
    {
        Some(Value::Number(n)) => n.as_i64().unwrap_or(0),
        Some(Value::String(s)) => s.trim().parse::<i64>().unwrap_or(0),
        _ => 0,
    };

    if owner.is_empty()
        && owner_id.is_empty()
        && msg.is_empty()
        && ts == 0
        && msg_id.is_empty()
        && cli_id.is_empty()
        && thumb.is_empty()
    {
        return None;
    }

    Some(QuoteMeta {
        owner,
        owner_id,
        msg,
        msg_id,
        cli_id,
        ts,
        thumb,
        media_type,
    })
}

/// Parse JSON content thô thành `Message` cho lớp hiển thị (pub cho test UI).
pub fn message_from_row(v: &Value) -> Message {
    let kind = str_of(v, "msg_type");
    let content = str_of(v, "content");
    let c = parse_jsonish(&content);
    let mut text = str_of(v, "text");
    let mut attachment: Option<Attachment> = None;
    let mut sticker: Option<(i64, i64)> = None;

    // RTF / ZStyle (`action: "rtf"` + `params.styles[]` / nền ZStyle): giải mã trước RichCard.
    // Truyền thêm cột `text` làm fallback vì DB nén đã lược bỏ `title`/`text` lặp lại khỏi JSON `content`.
    let rtf = zalo_app::rtf::parse_rtf_with_fallback(&content, &text);

    // OA/ZInstant/action-list: giải mã model rich (đệ quy JSON lồng). Chat
    // text thường không vào đây; `rich_from_content` tự trả None khi content
    // không phải JSON/decodable hoặc là RTF.
    let mut rich = if rtf.is_some() {
        None
    } else {
        match kind.as_str() {
            "chat.webcontent"
            | "chat.webcontent.v2"
            | "webchat"
            | "chat.list.action"
            | "chat.list"
            | "msginfo.actionlist"
            | "chat.ecard"
            | "chat.recommended"
            | "15"
            | "24"
            | "52"
            | "53"
            | "61" => zalo_app::rich::rich_from_content(&kind, &content),
            k if k.starts_with("chat.list.")
                || k.starts_with("chat.oa")
                || k.starts_with("oa.") =>
            {
                zalo_app::rich::rich_from_content(&kind, &content)
            }
            _ => None,
        }
    };
    // Nếu thẻ OA/ZInstant chưa có tiêu đề (hoặc chỉ có nhãn giữ chỗ "Thẻ Zalo")
    // nhưng cột `text` đã có tiêu đề thật từ preview/sync → dùng ngay làm tiêu đề.
    if let Some(r) = rich.as_mut() {
        let trimmed = text.trim();
        let usable = !trimmed.is_empty()
            && !matches!(
                trimmed,
                "[Tin nhắn]" | "[Ảnh]" | "[Hình ảnh]" | "[Tệp]" | "[Sticker]" | "[Video]" | "[GIF]"
            );
        if usable && (r.title.trim().is_empty() || r.title.trim() == "Thẻ Zalo") {
            r.title = trimmed.to_string();
        }
    }

    match kind.as_str() {
        "chat.photo" | "chat.doodle" | "chat.gif" | "chat.video.msg" | "chat.video" | "chat.video.live.msg" => {
            let mut thumb = str_of(&c, "thumb");
            let is_photo = matches!(kind.as_str(), "chat.photo" | "chat.doodle");
            let params_obj: Option<Value> = match c.get("params") {
                Some(Value::String(s)) => serde_json::from_str::<Value>(s).ok(),
                Some(v @ Value::Object(_)) => Some(v.clone()),
                _ => None,
            };
            let pick_http = |v: Option<&Value>, k: &str| -> String {
                v.and_then(|o| o.get(k))
                    .and_then(|x| x.as_str())
                    .map(str::trim)
                    .filter(|s| s.starts_with("https://") || s.starts_with("http://"))
                    .unwrap_or("")
                    .to_string()
            };
            if thumb.is_empty() {
                thumb = pick_http(params_obj.as_ref(), "thumb");
                if thumb.is_empty() {
                    thumb = pick_http(params_obj.as_ref(), "thumbUrl");
                }
            }
            // Với ảnh (`chat.photo`/`chat.doodle`): ưu tiên URL HD gốc (`hdUrl` / `params.hd` /
            // `oriUrl` / `rawUrl`) trước `href` để Lightbox & Tải về luôn nhận ảnh sắc nét nhất
            // (tránh tải nhầm bản nén `f20-zpc` khi đã có bản HD `b-f11-zpc`).
            let mut href = if is_photo {
                let mut best = pick_http(Some(&c), "hdUrl");
                if best.is_empty() {
                    best = pick_http(params_obj.as_ref(), "hd");
                }
                if best.is_empty() {
                    best = pick_http(params_obj.as_ref(), "hdUrl");
                }
                if best.is_empty() {
                    best = pick_http(Some(&c), "oriUrl");
                }
                if best.is_empty() {
                    best = pick_http(params_obj.as_ref(), "oriUrl");
                }
                if best.is_empty() {
                    best = pick_http(Some(&c), "rawUrl");
                }
                if best.is_empty() {
                    best = pick_http(params_obj.as_ref(), "rawUrl");
                }
                if best.is_empty() {
                    best = str_of(&c, "href");
                }
                best
            } else {
                let mut h = str_of(&c, "href");
                if h.is_empty() {
                    h = str_of(&c, "hdUrl");
                }
                if h.is_empty() {
                    h = str_of(&c, "rawUrl");
                }
                if h.is_empty() {
                    h = pick_http(params_obj.as_ref(), "fileUrl");
                }
                if h.is_empty() {
                    h = pick_http(params_obj.as_ref(), "videoUrl");
                }
                if h.is_empty() {
                    h = pick_http(params_obj.as_ref(), "href");
                }
                if h.is_empty() {
                    h = pick_http(params_obj.as_ref(), "url");
                }
                h
            };
            if href.is_empty() && content.starts_with("http") {
                href = content.clone();
            }
            let is_gif = kind == "chat.gif";
            let url = if is_gif && href.to_ascii_lowercase().ends_with(".gif") {
                href.clone()
            } else if !thumb.is_empty() {
                thumb.clone()
            } else {
                href.clone()
            };
            // GIF: thumbnail `.p` trên CDN không phải ảnh động chuẩn →
            // preview dùng chính file .gif: `Img` render URL gốc giữ animation
            // (đường thumbnail gdk-pixbuf chỉ lấy khung đầu).
            let thumb = if is_gif && url.to_ascii_lowercase().ends_with(".gif") {
                url.clone()
            } else {
                thumb
            };
            let raw_title = str_of(&c, "title");
            let raw_desc = {
                let d = str_of(&c, "description");
                if looks_like_raw_json(&d) { String::new() } else { d }
            };
            let caption = [raw_title.as_str(), raw_desc.as_str(), text.as_str()]
                .into_iter()
                .map(str::trim)
                .find(|s| {
                    !s.is_empty()
                        && !looks_like_raw_json(s)
                        && !matches!(
                            *s,
                            "[Ảnh]"
                                | "[Hình ảnh]"
                                | "[Video]"
                                | "[GIF]"
                                | "[Hình vẽ]"
                                | "[Tin nhắn]"
                        )
                })
                .unwrap_or("")
                .to_string();
            attachment = Some(Attachment {
                kind: if is_gif {
                    "gif".into()
                } else if matches!(kind.as_str(), "chat.video.msg" | "chat.video" | "chat.video.live.msg") {
                    "video".into()
                } else {
                    "image".into()
                },
                url,
                href: href.clone(),
                thumb: if thumb.is_empty() {
                    href.clone()
                } else {
                    thumb
                },
                title: if kind == "chat.doodle" {
                    String::new()
                } else if !caption.is_empty() {
                    caption.clone()
                } else {
                    text.clone()
                },
                size: 0,
                detail: if !caption.is_empty() { caption } else { raw_desc },
                ..Default::default()
            });
        }
        // `share.file` (nhận từ Zalo khác) và `chat.file` (Zalux tự gửi qua
        // upload) cùng shape content `{href, title, params}` — trước đây thiếu
        // `chat.file` → rơi text thô "[Tệp]". `chat.video` đi nhánh media trên.
        "share.file" | "chat.file" => {
            let params = match c.get("params") {
                Some(Value::String(s)) => parse_jsonish(s),
                Some(v @ Value::Object(_)) => v.clone(),
                _ => Value::Null,
            };
            let title = str_of(&c, "title");
            let href = str_of(&c, "href");
            // Title trống hoặc là placeholder label → lấy tên file từ path href.
            let title = if title.is_empty() || title.starts_with('[') {
                let from_text = text.trim();
                let from_text = if from_text.starts_with('[') { "" } else { from_text };
                let path = href.split(['?', '#']).next().unwrap_or("");
                let from_href = path
                    .rsplit('/')
                    .find(|s| !s.is_empty() && s.contains('.'))
                    .unwrap_or("")
                    .to_string();
                if !from_text.is_empty() {
                    from_text.to_string()
                } else {
                    from_href
                }
            } else {
                title
            };
            let file_desc = {
                let d = str_of(&c, "description");
                if looks_like_raw_json(&d) { String::new() } else { d }
            };
            let (is_folder, file_count) = parse_zalo_folder_meta(&params);
            attachment = Some(Attachment {
                kind: if kind == "chat.video" { "video".into() } else { "file".into() },
                url: href.clone(),
                thumb: str_of(&c, "thumb"),
                href: href.clone(),
                title,
                size: num_of(&params, "fileSize").max(num_of(&params, "totalSize")),
                detail: file_desc,
                is_folder,
                file_count,
            });
        }
        "chat.sticker" => {
            let s = c.get("sticker").unwrap_or(&c);
            let id = num_of(s, "id");
            let cat = num_of(s, "catId").max(num_of(s, "cateId"));
            if id > 0 {
                sticker = Some((id, cat));
            }
        }
        "chat.voice" | "chat.voice.msg" => {
            let params = match c.get("params") {
                Some(Value::String(s)) => parse_jsonish(s),
                Some(v @ Value::Object(_)) => v.clone(),
                _ => Value::Null,
            };
            // Ưu tiên bản M4A trong params; fallback lần lượt sang href / voiceUrl / url.
            let v_url = [
                str_of(&params, "m4a"),
                str_of(&c, "href"),
                str_of(&c, "voiceUrl"),
                str_of(&c, "url"),
                str_of(&params, "href"),
                str_of(&params, "voiceUrl"),
                str_of(&params, "url"),
            ]
            .into_iter()
            .map(|s| s.trim().to_string())
            .find(|s| !s.is_empty())
            .unwrap_or_default();
            let raw_dur = num_of(&c, "duration")
                .max(num_of(&c, "length"))
                .max(num_of(&params, "duration"))
                .max(num_of(&params, "length"));
            attachment = Some(Attachment {
                kind: "voice".into(),
                url: v_url.clone(),
                thumb: String::new(),
                href: v_url,
                title: text.clone(),
                size: raw_dur,
                detail: String::new(),
                ..Default::default()
            });
        }
        "chat.location" | "chat.location.new" => {
            let params = match c.get("params") {
                Some(Value::String(s)) => parse_jsonish(s),
                Some(v @ Value::Object(_)) => v.clone(),
                _ => Value::Null,
            };
            let lat = params
                .get("latitude")
                .or_else(|| c.get("latitude"))
                .and_then(|x| x.as_f64().or_else(|| x.as_str()?.trim().parse().ok()));
            let lng = params
                .get("longitude")
                .or_else(|| c.get("longitude"))
                .and_then(|x| x.as_f64().or_else(|| x.as_str()?.trim().parse().ok()));
            let addr = [
                str_of(&c, "address"),
                str_of(&c, "description"),
                str_of(&c, "title"),
                text.clone(),
            ]
            .into_iter()
            .find(|s| !s.trim().is_empty() && s.trim() != "[Vị trí]" && !looks_like_raw_json(s))
            .unwrap_or_else(|| "Vị trí được chia sẻ".into());
            let (maps_url, coords) = match (lat, lng) {
                (Some(la), Some(lo)) if la.abs() <= 90.0 && lo.abs() <= 180.0 => (
                    format!("https://www.google.com/maps/search/?api=1&query={la:.6},{lo:.6}"),
                    format!("{la:.5}, {lo:.5}"),
                ),
                _ => (String::new(), String::new()),
            };
            attachment = Some(Attachment {
                kind: "location".into(),
                url: maps_url,
                thumb: str_of(&c, "thumb"),
                href: coords.clone(),
                title: addr,
                size: 0,
                detail: coords,
                ..Default::default()
            });
        }
        "chat.recommended" | "chat.link" | "chat.webcontent" | "chat.contact" | "chat.vcard" => {
            let action = str_of(&c, "action");
            let action_low = action.to_ascii_lowercase();
            let raw_title = str_of(&c, "title");
            let params = match c.get("params") {
                Some(Value::String(s)) => parse_jsonish(s),
                Some(v @ Value::Object(_)) => v.clone(),
                _ => Value::Null,
            };
            let is_call_msg = action_low.contains("call")
                || raw_title.eq_ignore_ascii_case("sendBubbleMessage")
                || raw_title.eq_ignore_ascii_case("sendGroupCallMessage")
                || (kind == "chat.recommended"
                    && (params.get("calltype").is_some()
                        || params.get("callType").is_some()
                        || params.get("callId").is_some()
                        || params.get("call_id").is_some()));
            if is_call_msg {
                let ct = params
                    .get("calltype")
                    .or_else(|| params.get("callType"))
                    .or_else(|| params.get("type"))
                    .and_then(|v| v.as_i64().or_else(|| v.as_str().and_then(|s| s.parse().ok())))
                    .unwrap_or(0);
                let is_group_action = action_low.contains("groupcall")
                    || raw_title.eq_ignore_ascii_case("sendGroupCallMessage")
                    || params.get("groupId").is_some();
                let is_video = matches!(ct, 1 | 3 | 6);
                let base_action = if !action.is_empty() {
                    action
                } else if is_group_action {
                    "recommened.groupcall".to_string()
                } else {
                    "recommened.calltime".to_string()
                };
                let detail = if is_video {
                    format!("{base_action}|video")
                } else {
                    base_action
                };
                let title = if is_group_action {
                    if is_video {
                        "Cuộc gọi video nhóm".into()
                    } else {
                        "Cuộc gọi nhóm".into()
                    }
                } else if text.is_empty()
                    || text == "[Cuộc gọi]"
                    || text == "sendBubbleMessage"
                    || text == "sendGroupCallMessage"
                {
                    "Cuộc gọi".into()
                } else {
                    text.clone()
                };
                rich = None;
                attachment = Some(Attachment {
                    kind: "call".into(),
                    url: String::new(),
                    thumb: String::new(),
                    href: String::new(),
                    title,
                    size: num_of(&params, "duration"),
                    detail,
                    ..Default::default()
                });
            } else if action.eq_ignore_ascii_case("recommened.user")
                || action.eq_ignore_ascii_case("recommend.user")
                || kind == "chat.contact"
                || kind == "chat.vcard"
            {
                let desc_raw = str_of(&c, "description");
                let desc_v = parse_jsonish(&desc_raw);
                let phone = {
                    let p = str_of(&desc_v, "phone");
                    if !p.is_empty() { p } else { str_of(&params, "phone") }
                };
                let qr = {
                    let q = str_of(&desc_v, "qrCodeUrl");
                    if !q.is_empty() { q } else { str_of(&params, "qrCodeUrl") }
                };
                let caption = {
                    let cap = str_of(&desc_v, "caption");
                    if !cap.is_empty() { cap } else { str_of(&params, "caption") }
                };
                let mut uid = match c.get("params") {
                    Some(Value::String(s)) if !looks_like_raw_json(s) => s.trim().to_string(),
                    Some(Value::Number(n)) => n.to_string(),
                    _ => String::new(),
                };
                if uid.is_empty() || uid == "0" {
                    uid = str_of(&desc_v, "uid");
                }
                if uid.is_empty() || uid == "0" {
                    uid = str_of(&desc_v, "gUid");
                }
                if uid.is_empty() || uid == "0" {
                    uid = str_of(&params, "uid");
                }
                if uid.is_empty() || uid == "0" {
                    uid = str_of(&params, "gUid");
                }
                let name = {
                    let t = str_of(&c, "title");
                    if t.is_empty() || looks_like_raw_json(&t) {
                        "Danh thiếp".into()
                    } else {
                        t
                    }
                };
                if !caption.trim().is_empty() && !looks_like_raw_json(&caption) {
                    text = caption;
                } else if looks_like_raw_json(&text)
                    || text.trim().starts_with("[Danh thiếp]")
                    || text.trim() == "Danh thiếp"
                {
                    // Cột `text` cũ từ sync/live từng lưu nhầm JSON `{"phone":...,"qrCodeUrl":...}`
                    // hoặc nhãn "[Danh thiếp] <Tên>": xoá sạch để không lặp/rò rỉ vào thân thẻ danh thiếp.
                    text.clear();
                }
                rich = None;
                attachment = Some(Attachment {
                    kind: "contact".into(),
                    url: qr,
                    thumb: str_of(&c, "thumb"),
                    href: uid,
                    title: name,
                    size: 0,
                    detail: phone,
                    ..Default::default()
                });
            } else if action.eq_ignore_ascii_case("zinstant.bankcard") {
                let data_url = params
                    .pointer("/pcItem/data_url")
                    .or_else(|| params.pointer("/item/data_url"))
                    .or_else(|| params.pointer("/bubbleItem/data_url"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let custom_msg = params
                    .pointer("/customMsg/msg")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_string();
                rich = None;
                attachment = Some(Attachment {
                    kind: "bank".into(),
                    url: data_url,
                    thumb: String::new(),
                    href: String::new(),
                    title: "Tài khoản ngân hàng".into(),
                    size: 0,
                    detail: custom_msg,
                    ..Default::default()
                });
            } else {
                let thumb = str_of(&c, "thumb");
                let href = str_of(&c, "href");
                if !href.is_empty() || !thumb.is_empty() {
                    // Nếu `chat.recommended` đã giải mã được bảng ZNS / thẻ con nhiều mục thì giữ rich.
                    let keep_structured_rich = rich.as_ref().is_some_and(|r| {
                        r.blocks
                            .iter()
                            .any(|b| matches!(b, zalo_app::rich::RichBlock::Table(_)))
                            || r.cards.len() > 1
                    });
                    if !keep_structured_rich && kind == "chat.recommended" {
                        rich = None;
                    }
                    let user_msg_title = str_of(&c, "title");
                    let media_title = str_of(&params, "mediaTitle");
                    let desc = {
                        let d = str_of(&c, "description");
                        if looks_like_raw_json(&d) { String::new() } else { d }
                    };
                    let src_host = str_of(&params, "src");
                    // Với `recommened.link`: `content.title` là NỘI DUNG TIN NHẮN người dùng gõ
                    // (kèm @mention, URL, xuống dòng `\n`), còn `params.mediaTitle` là TIÊU ĐỀ thẻ link.
                    if action.eq_ignore_ascii_case("recommened.link")
                        && !user_msg_title.is_empty()
                        && !looks_like_raw_json(&user_msg_title)
                    {
                        text = user_msg_title.clone();
                    } else if looks_like_raw_json(&text) {
                        text.clear();
                    }
                    let card_title = if !media_title.is_empty() {
                        media_title
                    } else if !user_msg_title.is_empty()
                        && user_msg_title != text
                        && !looks_like_raw_json(&user_msg_title)
                    {
                        user_msg_title
                    } else if !src_host.is_empty() {
                        src_host
                    } else if !text.is_empty() && !looks_like_raw_json(&text) {
                        text.clone()
                    } else {
                        href.clone()
                    };
                    attachment = Some(Attachment {
                        kind: "link".into(),
                        url: href,
                        thumb,
                        href: String::new(),
                        title: card_title,
                        size: 0,
                        detail: desc,
                        ..Default::default()
                    });
                }
            }
        }
        "chat.undo" => {
            attachment = None;
            sticker = None;
            rich = None;
        }
        _ => {}
    }
    let text = if kind == "chat.undo" {
        "Tin nhắn đã được thu hồi".to_string()
    } else {
        text
    };
    let rtf = if kind == "chat.undo" { None } else { rtf };

    let users = v.get("reaction_users").cloned().unwrap_or(Value::Null);
    let reaction_users: HashMap<String, String> = users
        .as_object()
        .map(|o| {
            o.iter()
                .filter_map(|(uid, name)| {
                    let name = name.as_str().unwrap_or("").trim().to_string();
                    (!name.is_empty()).then_some((uid.clone(), name))
                })
                .collect()
        })
        .unwrap_or_default();
    let mut reactions = Vec::new();
    if let Some(map) = v.get("reactions").and_then(|x| x.as_object()) {
        for (icon, uids) in map {
            let Some(list) = uids.as_array() else {
                continue;
            };
            if list.is_empty() {
                continue;
            }
            // Giữ nguyên số lần thả lặp của cùng uid (Zalo cho phép 1 người spam nhiều lần
            // cùng 1 icon → count = tổng số lượt thả thật trên server).
            let group_uids: Vec<String> = list
                .iter()
                .filter_map(|u| u.as_str())
                .filter(|uid| !uid.is_empty())
                .map(str::to_string)
                .collect();
            if group_uids.is_empty() {
                continue;
            }
            let mut per_uid: Vec<(String, usize)> = Vec::new();
            for uid in &group_uids {
                if let Some((_, c)) = per_uid.iter_mut().find(|(u, _)| u == uid) {
                    *c += 1;
                } else {
                    per_uid.push((uid.clone(), 1));
                }
            }
            let names: Vec<String> = per_uid
                .iter()
                .map(|(uid, c)| {
                    let base = users
                        .get(uid)
                        .and_then(|x| x.as_str())
                        .filter(|s| !s.is_empty())
                        .unwrap_or("Ai đó");
                    if *c > 1 {
                        format!("{base} ×{c}")
                    } else {
                        base.to_string()
                    }
                })
                .collect();
            reactions.push(Reaction {
                icon: icon.clone(),
                emoji: reaction_emoji(icon).to_string(),
                count: group_uids.len(),
                users: names.join(", "),
                uids: group_uids,
            });
        }
    }
    reactions.sort_by(|a, b| b.count.cmp(&a.count));

    let mentions = if kind == "chat.undo" {
        Vec::new()
    } else {
        extract_mentions(v, &c)
    };
    let quote = if kind == "chat.undo" {
        None
    } else {
        parse_quote_meta(&c)
    };

    let raw = compact_raw_for_ram(content, rich.is_some());

    Message {
        id: {
            let mid = str_of(v, "msgId");
            if mid.is_empty() {
                str_of(v, "cliMsgId")
            } else {
                mid
            }
        },
        cli_id: str_of(v, "cliMsgId"),
        text,
        ts: num_of(v, "ts"),
        mine: str_of(v, "from") == "me",
        sender: str_of(v, "sender"),
        sender_uid: str_of(v, "senderUid"),
        kind,
        raw,
        attachment,
        quote,
        sticker,
        starred: bool_of(v, "starred"),
        reactions,
        reaction_users,
        mentions,
        pending: false,
        failed: false,
        retry_text: None,
        rich,
        rtf,
        delivered: bool_of(v, "delivered"),
        seen: bool_of(v, "seen") || bool_of(v, "is_seen"),
        hidden: bool_of(v, "hidden"),
    }
}

/// Chuyển payload `chat-event {type:"message"}` thành row giống `history()`.
pub fn message_from_event(v: &Value) -> Message {
    let row = json!({
        "from": v.get("from").cloned().unwrap_or(json!("them")),
        "text": v.get("text").cloned().unwrap_or(json!("")),
        "sender": v.get("sender").cloned().unwrap_or(json!("")),
        "senderUid": v
            .get("senderUid")
            .or_else(|| v.get("sender_uid"))
            .or_else(|| v.get("uidFrom"))
            .cloned()
            .unwrap_or(json!("")),
        "ts": v.get("ts").cloned().unwrap_or(json!(0)),
        "msg_type": v.get("msg_type").cloned().unwrap_or(json!("")),
        "content": v.get("content").cloned().unwrap_or(json!("")),
        "msgId": v.get("msgId").cloned().unwrap_or(json!("")),
        "cliMsgId": v.get("cliMsgId").cloned().unwrap_or(json!("")),
        "mentions": v.get("mentions").cloned().unwrap_or(Value::Null),
        "starred": false,
        "reactions": {},
    });
    message_from_row(&row)
}

/// Nạp template ZInstant HTML từ `data_url` (bất đồng bộ, timeout + cache
/// sidecar trong app data). Ok = model đã gộp HTML; Err = lỗi mạng, UI render
/// fallback cục bộ được ngay trong lúc chờ và tắt nhãn "đang tải".
pub async fn hydrate_rich(
    rich: &zalo_app::rich::RichMessage,
) -> Result<zalo_app::rich::RichMessage, String> {
    let dir = core().data_dir.join("rich-cache");
    zalo_app::rich::hydrate(rich, &dir).await
}

fn thread_msg_cache() -> &'static Mutex<HashMap<String, Vec<Message>>> {
    static CACHE: OnceLock<Mutex<HashMap<String, Vec<Message>>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn older_page_cache() -> &'static Mutex<HashMap<(String, i64), Vec<Message>>> {
    static CACHE: OnceLock<Mutex<HashMap<(String, i64), Vec<Message>>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn thread_media_cache() -> &'static Mutex<HashMap<String, Media>> {
    static CACHE: OnceLock<Mutex<HashMap<String, Media>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Hồ sơ rút gọn (tên + avatar) dùng chung cho Cảm xúc, Bình chọn, Đã xem/Đã nhận.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UserMini {
    pub name: String,
    pub avatar: String,
}

fn user_mini_cache() -> &'static Mutex<HashMap<String, UserMini>> {
    static CACHE: OnceLock<Mutex<HashMap<String, UserMini>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

pub fn looks_unresolved_uid_name(name: &str, uid: &str) -> bool {
    let n = name.trim();
    if n.is_empty() || n == uid.trim() || n == "Ai đó" || n == "Người dùng" {
        return true;
    }
    if n.starts_with("Người dùng ") {
        return true;
    }
    let stripped = n.trim_end_matches('…').trim_end_matches("...");
    !stripped.is_empty() && stripped.len() >= 4 && stripped.chars().all(|c| c.is_ascii_digit())
}

fn clean_avatar_url(avatar: &str) -> String {
    let a = avatar.trim();
    if a.is_empty() || a.ends_with("/default") {
        String::new()
    } else {
        a.to_string()
    }
}

fn user_global_links() -> &'static Mutex<HashMap<String, String>> {
    static MAP: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Nạp sẵn (name, avatar) vào RAM cache dùng chung cho cả `uid` và `global`.
pub fn seed_user_mini(uid: &str, global: &str, name: &str, avatar: &str) {
    let av = clean_avatar_url(avatar);
    let nm = if looks_unresolved_uid_name(name, uid) {
        String::new()
    } else {
        name.trim().to_string()
    };
    let uid_k = uid.trim();
    let glob_k = global.trim();
    if !uid_k.is_empty() && uid_k != "0" && !glob_k.is_empty() && glob_k != "0" && uid_k != glob_k
    {
        if let Ok(mut links) = user_global_links().lock() {
            if links.len() >= 4096 {
                links.clear();
            }
            links.insert(uid_k.to_string(), glob_k.to_string());
        }
    }
    if nm.is_empty() && av.is_empty() {
        return;
    }
    if let Ok(mut map) = user_mini_cache().lock() {
        if map.len() >= 4096 {
            // Tránh xoá trắng toàn bộ cache gây nhấp nháy avatar hàng loạt khi có nhiều nhóm lớn:
            // chỉ giữ lại các mục đã có avatar hoặc thu gọn nhẹ một nửa.
            let mut keep = true;
            map.retain(|_, v| {
                keep = !keep;
                !v.avatar.is_empty() || keep
            });
            if map.len() >= 4096 {
                let mut toggle = false;
                map.retain(|_, _| {
                    toggle = !toggle;
                    toggle
                });
            }
        }
        for key in [uid.trim(), global.trim()] {
            if key.is_empty() || key == "0" {
                continue;
            }
            let entry = map.entry(key.to_string()).or_default();
            if !nm.is_empty() && entry.name.is_empty() {
                entry.name = nm.clone();
            } else if !nm.is_empty() && entry.name != nm {
                entry.name = nm.clone();
            }
            if !av.is_empty() {
                entry.avatar = av.clone();
            }
        }
    }
}

/// Đọc nhanh (tên, avatar) trong RAM cache (< 0,01ms).
pub fn cached_user_mini(uid: &str) -> Option<UserMini> {
    let key = uid.trim();
    if key.is_empty() {
        return None;
    }
    user_mini_cache()
        .lock()
        .ok()
        .and_then(|m| m.get(key).cloned())
}

/// Xoá 1 người dùng (cả `uid` lẫn `global_id` liên kết) khỏi RAM cache mini-profile.
pub fn invalidate_user_mini(uid: &str) {
    let key = uid.trim();
    if key.is_empty() {
        return;
    }
    let linked_global = user_global_links()
        .lock()
        .ok()
        .and_then(|links| links.get(key).cloned());
    if let Ok(mut map) = user_mini_cache().lock() {
        map.remove(key);
        if let Some(g) = linked_global {
            map.remove(&g);
        }
    }
}

/// Xả toàn bộ RAM cache mini-profile (khi đồng bộ lại danh sách bạn bè / alias).
pub fn clear_user_mini_cache() {
    if let Ok(mut map) = user_mini_cache().lock() {
        map.clear();
    }
    if let Ok(mut links) = user_global_links().lock() {
        links.clear();
    }
}

/// Tra cứu hàng loạt tên + avatar cho danh sách UID/globalId (dùng chung cho Cảm xúc,
/// Bình chọn, Đã xem): kiểm tra RAM cache → SQLite cục bộ → gọi batch API `user_profiles_bulk`
/// + `group_member_profiles_bulk` (thành viên nhóm ngoài danh bạ) trên worker Tokio.
pub async fn resolve_user_profiles_batch(uids: Vec<String>) -> HashMap<String, UserMini> {
    tokio::spawn(async move {
        let mut unique: Vec<String> = Vec::new();
        for u in uids {
            let t = u.trim();
            if !t.is_empty() && t != "0" && !unique.iter().any(|x| x == t) {
                unique.push(t.to_string());
            }
        }
        if unique.is_empty() {
            return HashMap::new();
        }
        let mut out: HashMap<String, UserMini> = HashMap::new();
        let mut missing: Vec<String> = Vec::new();

        // 1) RAM cache
        if let Ok(cache) = user_mini_cache().lock() {
            for id in &unique {
                if let Some(m) = cache.get(id) {
                    out.insert(id.clone(), m.clone());
                    if !looks_unresolved_uid_name(&m.name, id) && !m.avatar.is_empty() {
                        continue;
                    }
                }
                missing.push(id.clone());
            }
        } else {
            missing = unique.clone();
        }

        if missing.is_empty() {
            return out;
        }

        // 2) SQLite cục bộ (conversations + user_names) trong 1 lượt blocking duy nhất.
        let missing_local = missing.clone();
        let local_hits: HashMap<String, UserMini> = tokio::task::spawn_blocking(move || {
            let mut hits: HashMap<String, UserMini> = HashMap::new();
            let names = core().db.user_names();
            let convs = core().db.conversations();
            for c in convs {
                if missing_local.iter().any(|x| x == &c.id) {
                    let av = clean_avatar_url(&c.avatar);
                    let nm = if looks_unresolved_uid_name(&c.name, &c.id) {
                        String::new()
                    } else {
                        c.name
                    };
                    if !nm.is_empty() || !av.is_empty() {
                        hits.insert(c.id, UserMini { name: nm, avatar: av });
                    }
                }
            }
            for id in &missing_local {
                if let Some(n) = names.get(id) {
                    if !looks_unresolved_uid_name(n, id) {
                        let e = hits.entry(id.clone()).or_default();
                        if e.name.is_empty() {
                            e.name = n.trim().to_string();
                        }
                    }
                }
            }
            hits
        })
        .await
        .unwrap_or_default();

        for (id, hit) in local_hits {
            seed_user_mini(&id, "", &hit.name, &hit.avatar);
            let e = out.entry(id).or_default();
            if e.name.is_empty() && !hit.name.is_empty() {
                e.name = hit.name;
            }
            if e.avatar.is_empty() && !hit.avatar.is_empty() {
                e.avatar = hit.avatar;
            }
        }

        let need_remote: Vec<String> = missing
            .into_iter()
            .filter(|id| {
                out.get(id)
                    .map(|m| looks_unresolved_uid_name(&m.name, id) || m.avatar.is_empty())
                    .unwrap_or(true)
            })
            .collect();

        if need_remote.is_empty() {
            return out;
        }

        // 3) Batch API chuẩn Zalo: `getprofiles/v2` (hỗ trợ cả uid + globalId).
        let bulk = core().user_profiles_bulk(&need_remote).await;
        for (k, v) in bulk {
            let nm = str_of(&v, "name");
            let av = clean_avatar_url(&str_of(&v, "avatar"));
            let gid = str_of(&v, "global");
            let uid = str_of(&v, "uid");
            seed_user_mini(&k, &gid, &nm, &av);
            if !uid.is_empty() && uid != k {
                seed_user_mini(&uid, &gid, &nm, &av);
            }
            let valid_nm = !looks_unresolved_uid_name(&nm, &k);
            if valid_nm || !av.is_empty() {
                let e = out.entry(k.clone()).or_default();
                if valid_nm {
                    e.name = nm.clone();
                }
                if !av.is_empty() {
                    e.avatar = av.clone();
                }
                for alias in [uid.trim(), gid.trim()] {
                    if !alias.is_empty() && alias != "0" && alias != k {
                        let ea = out.entry(alias.to_string()).or_default();
                        if valid_nm && ea.name.is_empty() {
                            ea.name = nm.clone();
                        }
                        if !av.is_empty() && ea.avatar.is_empty() {
                            ea.avatar = av.clone();
                        }
                    }
                }
            }
        }

        // 4) Fallback thành viên nhóm ngoài danh bạ: `/api/social/group/members` + `getminiprofiles`.
        let still_missing: Vec<String> = need_remote
            .into_iter()
            .filter(|id| {
                out.get(id)
                    .map(|m| looks_unresolved_uid_name(&m.name, id) || m.avatar.is_empty())
                    .unwrap_or(true)
            })
            .collect();
        if !still_missing.is_empty() {
            let group_bulk = core().group_member_profiles_bulk(&still_missing).await;
            for (k, v) in group_bulk {
                let nm = str_of(&v, "name");
                let av = clean_avatar_url(&str_of(&v, "avatar"));
                let gid = str_of(&v, "global");
                let uid = str_of(&v, "uid");
                seed_user_mini(&k, &gid, &nm, &av);
                if !uid.is_empty() && uid != k {
                    seed_user_mini(&uid, &gid, &nm, &av);
                }
                let valid_nm = !looks_unresolved_uid_name(&nm, &k);
                if valid_nm || !av.is_empty() {
                    let e = out.entry(k.clone()).or_default();
                    if valid_nm {
                        e.name = nm.clone();
                    }
                    if !av.is_empty() {
                        e.avatar = av.clone();
                    }
                    for alias in [uid.trim(), gid.trim()] {
                        if !alias.is_empty() && alias != "0" && alias != k {
                            let ea = out.entry(alias.to_string()).or_default();
                            if valid_nm && ea.name.is_empty() {
                                ea.name = nm.clone();
                            }
                            if !av.is_empty() && ea.avatar.is_empty() {
                                ea.avatar = av.clone();
                            }
                        }
                    }
                }
            }
        }

        out.retain(|k, m| !looks_unresolved_uid_name(&m.name, k) || !m.avatar.is_empty());
        out
    })
    .await
    .unwrap_or_default()
}

/// Số tin nhắn tối đa lưu trong cache RAM mỗi hội thoại (`INITIAL_HISTORY_LIMIT + 10` = 45),
/// tránh giữ hàng nghìn tin đã cuộn ngược trong RAM vĩnh viễn.
pub const THREAD_MSG_CACHE_MAX_LEN: usize = INITIAL_HISTORY_LIMIT as usize + 10;

pub fn update_thread_msg_cache(tid: &str, msgs: &[Message]) {
    if tid.is_empty() {
        return;
    }
    if msgs.is_empty() {
        // Không bao giờ ghim mảng rỗng `[]` vào cache: lúc mới đăng nhập/đang đồng bộ,
        // `prewarm_top_threads` hoặc `history_instant` đọc SQLite trước khi sync đổ xong tin
        // sẽ làm kẹt trắng hội thoại vĩnh viễn nếu lưu `[]`.
        if let Ok(mut map) = thread_msg_cache().lock() {
            map.remove(tid);
        }
        return;
    }
    let start = msgs.len().saturating_sub(THREAD_MSG_CACHE_MAX_LEN);
    let tail = &msgs[start..];
    if let Ok(mut map) = thread_msg_cache().lock() {
        if map.len() >= 16 && !map.contains_key(tid) {
            map.clear();
        }
        map.insert(tid.to_string(), tail.to_vec());
    }
}

pub fn invalidate_thread_msg_cache(tid: &str) {
    if let Ok(mut map) = thread_msg_cache().lock() {
        map.remove(tid);
    }
    if let Ok(mut map) = older_page_cache().lock() {
        map.retain(|(t, _), _| t != tid);
    }
    if let Ok(mut map) = thread_media_cache().lock() {
        map.remove(tid);
    }
}

/// Xoá toàn bộ cache tin nhắn & media theo hội thoại (dùng sau khi đồng bộ từ điện thoại
/// đổ dữ liệu mới vào SQLite), vẫn giữ nguyên cache avatar/emoji/sticker để UI mượt.
pub fn invalidate_all_msg_caches() {
    if let Ok(mut map) = thread_msg_cache().lock() {
        map.clear();
    }
    if let Ok(mut map) = older_page_cache().lock() {
        map.clear();
    }
    if let Ok(mut map) = thread_media_cache().lock() {
        map.clear();
    }
}

/// Đọc nhanh media đã cache trong RAM (< 0,1ms) để panel phải hiện tức thì khi chuyển hội thoại.
pub fn media_cached(tid: &str) -> Option<Media> {
    thread_media_cache()
        .lock()
        .ok()
        .and_then(|map| map.get(tid).cloned())
}

/// Nạp sẵn trước 1 trang tin cũ hơn `before_ts` vào RAM cache ở nền để khi cuộn lên nối tức thì (0ms).
pub fn prewarm_older(tid: String, before_ts: i64) {
    if tid.is_empty() || before_ts <= 0 {
        return;
    }
    if let Ok(map) = older_page_cache().lock() {
        if map.contains_key(&(tid.clone(), before_ts)) {
            return;
        }
    }
    crate::app::tokio_rt().spawn_blocking(move || {
        let Ok(vals) = core().history_local(&tid, Some(before_ts), None, OLDER_PAGE_LIMIT as u32) else {
            return;
        };
        let mut out: Vec<Message> = vals.iter().map(message_from_row).collect();
        out.sort_by_key(|m| m.ts);
        if let Ok(mut map) = older_page_cache().lock() {
            if map.len() >= 16 {
                map.clear();
            }
            map.insert((tid, before_ts), out);
        }
    });
}

/// Nạp sẵn 35 tin gần nhất của top hội thoại vào RAM cache ở nền sau khi danh sách hội thoại tải xong.
pub fn prewarm_top_threads(tids: Vec<String>) {
    if tids.is_empty() {
        return;
    }
    crate::app::tokio_rt().spawn_blocking(move || {
        for tid in tids.into_iter().take(6) {
            if tid.is_empty() {
                continue;
            }
            let already = thread_msg_cache()
                .lock()
                .map(|m| m.contains_key(&tid))
                .unwrap_or(false);
            if already {
                continue;
            }
            if let Ok(vals) = core().history_local(&tid, None, None, INITIAL_HISTORY_LIMIT) {
                let mut out: Vec<Message> = vals.iter().map(message_from_row).collect();
                out.sort_by_key(|m| m.ts);
                update_thread_msg_cache(&tid, &out);
            }
        }
    });
}

/// Xoá toàn bộ cache trong RAM của tầng UI/API khi đăng xuất hoặc đổi tài khoản.
pub fn shrink_db_memory() {
    core().db.shrink_memory();
}

pub fn clear_all_caches() {
    if let Ok(mut map) = thread_msg_cache().lock() {
        map.clear();
    }
    if let Ok(mut map) = older_page_cache().lock() {
        map.clear();
    }
    if let Ok(mut map) = thread_media_cache().lock() {
        map.clear();
    }
    if let Ok(mut map) = user_mini_cache().lock() {
        map.clear();
    }
    if let Ok(mut map) = image_cache().lock() {
        map.clear();
    }
    if let Ok(mut cache) = sticker_sprite_cache().lock() {
        cache.clear();
    }
    if let Ok(mut cache) = emoji_cells_cache().lock() {
        cache.clear();
    }
    drop_emoji_sheet();
    if let Ok(mut g) = hello_sticker_cache().lock() {
        *g = None;
    }
    if let Ok(mut map) = suggest_stickers_cache().lock() {
        map.clear();
    }
    if let Ok(mut map) = img_locks_map().lock() {
        map.retain(|_, v| std::sync::Arc::strong_count(v) > 1);
    }
    if let Ok(mut g) = labels_cache().lock() {
        *g = LabelState {
            version: 0,
            labels: default_label_palette(),
        };
    }
    if let Ok(mut g) = last_online_cache().lock() {
        g.clear();
    }
    if let Ok(mut g) = aux_thread_cache().lock() {
        *g = (String::new(), Vec::new(), Vec::new(), Vec::new());
    }
    if let Ok(mut g) = send2me_id_cache().lock() {
        *g = None;
    }
}

/// Số tin nhắn nạp mỗi trang khi cuộn lên xem lịch sử cũ (`history_before` / `prewarm_older`).
pub const OLDER_PAGE_LIMIT: usize = 45;

/// Số lượng tin nhắn nạp ban đầu khi mở hội thoại (đủ lấp >2 viewport,
/// mở nhóm nặng tức thì; cuộn lên trên sẽ phân trang mượt qua `history_before`).
pub const INITIAL_HISTORY_LIMIT: u32 = 35;

/// Đọc lịch sử tức thì CHỈ TỪ RAM CACHE (0ms, tuyệt đối không chặn UI thread bằng SQLite).
pub fn history_cached_only(tid: &str) -> Option<Vec<Message>> {
    thread_msg_cache()
        .lock()
        .ok()
        .and_then(|map| map.get(tid).cloned())
}

/// Đọc lịch sử tức thì (< 1ms): ưu tiên cache RAM, hụt thì đọc thẳng SQLite cục bộ
/// (không chờ bất kỳ request HTTP nào). Chỉ nên gọi từ luồng nền hoặc khi đã biết cache nóng.
pub fn history_instant(tid: &str) -> Result<Vec<Message>, String> {
    if let Ok(map) = thread_msg_cache().lock() {
        if let Some(hit) = map.get(tid) {
            return Ok(hit.clone());
        }
    }
    let vals = core().history_local(tid, None, None, INITIAL_HISTORY_LIMIT)?;
    let mut out: Vec<Message> = vals.iter().map(message_from_row).collect();
    out.sort_by_key(|m| m.ts);
    update_thread_msg_cache(tid, &out);
    Ok(out)
}

/// Đọc lại SQLite cục bộ bỏ qua RAM cache (dùng sau khi có tin realtime/reaction/sync).
pub fn history_local_fresh(tid: &str) -> Result<Vec<Message>, String> {
    let vals = core().history_local(tid, None, None, INITIAL_HISTORY_LIMIT)?;
    let mut out: Vec<Message> = vals.iter().map(message_from_row).collect();
    out.sort_by_key(|m| m.ts);
    update_thread_msg_cache(tid, &out);
    Ok(out)
}

/// Phiên bản chạy trên blocking pool của `history_local_fresh` để không chặn luồng UI chính.
pub async fn history_local_fresh_async(tid: &str) -> Result<Vec<Message>, String> {
    let tid = tid.to_string();
    tokio::task::spawn_blocking(move || history_local_fresh(&tid))
        .await
        .map_err(|e| e.to_string())?
}

/// Đồng bộ nền lịch sử nhóm + reaction cũ từ server; trả `Some(list)` nếu SQLite có
/// tin nhắn mới hoặc khác bản cũ để UI cập nhật êm.
pub async fn sync_history_remote(tid: &str) -> Result<Option<Vec<Message>>, String> {
    let tid = tid.to_string();
    tokio::spawn(async move {
        let touched = core().sync_history_remote(&tid, INITIAL_HISTORY_LIMIT).await?;
        let resolved = core().resolve_unknown_senders(Some(&tid), 80).await;
        if !touched && resolved == 0 {
            return Ok(None);
        }
        let fresh = history_local_fresh(&tid)?;
        Ok(Some(fresh))
    })
    .await
    .map_err(|e| e.to_string())?
}

#[allow(dead_code)]
pub async fn history(tid: &str) -> Result<Vec<Message>, String> {
    let vals = core().history(tid, None, None, INITIAL_HISTORY_LIMIT).await?;
    let mut out: Vec<Message> = vals.iter().map(message_from_row).collect();
    out.sort_by_key(|m| m.ts);
    update_thread_msg_cache(tid, &out);
    Ok(out)
}

/// Nạp thêm tin cũ hơn mốc `before_ts` (phân trang ngược — ưu tiên lấy từ RAM pre-warm 0ms,
/// rồi tự pre-warm sẵn trang cũ kế tiếp ở nền).
pub async fn history_before(tid: &str, before_ts: i64) -> Result<Vec<Message>, String> {
    if before_ts > 0 {
        // Phải nhả khoá `older_page_cache` TRƯỚC khi gọi `prewarm_older` (tránh tự deadlock mutex!).
        let cached = older_page_cache()
            .lock()
            .ok()
            .and_then(|mut map| map.remove(&(tid.to_string(), before_ts)));
        if let Some(hit) = cached {
            if let Some(next_oldest) = hit
                .first()
                .map(|m| m.ts)
                .filter(|&t| t > 0 && t < before_ts)
            {
                prewarm_older(tid.to_string(), next_oldest);
            }
            return Ok(hit);
        }
    }
    let tid_s = tid.to_string();
    let tid_pw = tid_s.clone();
    let out = tokio::task::spawn_blocking(move || {
        let vals = core().history_local(
            &tid_s,
            if before_ts > 0 { Some(before_ts) } else { None },
            None,
            OLDER_PAGE_LIMIT as u32,
        )?;
        let mut out: Vec<Message> = vals.iter().map(message_from_row).collect();
        out.sort_by_key(|m| m.ts);
        Ok::<Vec<Message>, String>(out)
    })
    .await
    .map_err(|e| e.to_string())??;
    if let Some(next_oldest) = out.first().map(|m| m.ts).filter(|&t| t > 0 && (before_ts <= 0 || t < before_ts)) {
        prewarm_older(tid_pw, next_oldest);
    }
    Ok(out)
}

/// Nạp thêm tin mới hơn mốc `after_ts` (phân trang xuôi sau khi nhảy tìm kiếm FTS5 về quá khứ).
pub async fn history_newer(tid: &str, after_ts: i64) -> Result<Vec<Message>, String> {
    let tid_s = tid.to_string();
    crate::app::tokio_rt()
        .spawn_blocking(move || {
            let vals = core().history_local(
                &tid_s,
                None,
                if after_ts > 0 { Some(after_ts) } else { None },
                OLDER_PAGE_LIMIT as u32,
            )?;
            let mut out: Vec<Message> = vals.iter().map(message_from_row).collect();
            out.sort_by_key(|m| m.ts);
            Ok::<Vec<Message>, String>(out)
        })
        .await
        .map_err(|e| e.to_string())?
}

/// Nhảy thẳng tới cửa sổ tin nhắn quanh `target_ts` trong SQLite (`read_conn`),
/// trả về `(messages_sorted_asc, has_older, has_newer)`.
pub async fn history_around(
    tid: &str,
    target_ts: i64,
    before: usize,
    after: usize,
) -> Result<(Vec<Message>, bool, bool), String> {
    let tid_s = tid.to_string();
    tokio::task::spawn_blocking(move || {
        let (vals, has_older, has_newer) = core().history_around(&tid_s, target_ts, before, after)?;
        let mut out: Vec<Message> = vals.iter().map(message_from_row).collect();
        out.sort_by_key(|m| m.ts);
        Ok::<(Vec<Message>, bool, bool), String>((out, has_older, has_newer))
    })
    .await
    .map_err(|e| e.to_string())?
}

fn sent_ids(v: &Value) -> (String, String) {
    let val_to_str = |x: &Value| -> String {
        match x {
            Value::String(s) => s.clone(),
            Value::Number(n) => n.to_string(),
            _ => String::new(),
        }
    };
    let cli = v.get("clientId").map(val_to_str).unwrap_or_default();
    let mid = v
        .get("msgId")
        .or_else(|| v.pointer("/msg/data/msgId"))
        .or_else(|| v.pointer("/msg/msgId"))
        .map(val_to_str)
        .unwrap_or_default();
    (cli, mid)
}

/// Trả (clientId, msgId) của tin vừa gửi.
pub async fn send_text(tid: &str, text: &str) -> Result<(String, String), String> {
    let v = core().send_text(tid, text).await?;
    invalidate_thread_msg_cache(tid);
    Ok(sent_ids(&v))
}

/// Gửi kèm trích dẫn (shape quote theo PC; backend có thể từ chối nếu chưa verify).
pub async fn send_text_quote(
    tid: &str,
    text: &str,
    quote: Value,
) -> Result<(String, String), String> {
    let v = core().send_text_with(tid, text, Some(quote), None).await?;
    invalidate_thread_msg_cache(tid);
    Ok(sent_ids(&v))
}

/// Gửi tin nhắn văn bản có định dạng RTF (`textProperties.styles`) + tuỳ chọn trích dẫn.
pub async fn send_text_styled(
    tid: &str,
    text: &str,
    quote: Option<Value>,
    styles: Option<Value>,
) -> Result<(String, String), String> {
    send_text_full(tid, text, quote, None, styles).await
}

/// Gửi tin nhắn văn bản kèm trích dẫn, nhắc tên nhóm có cấu trúc (`mentionInfo` UTF-16) và RTF styles.
pub async fn send_text_full(
    tid: &str,
    text: &str,
    quote: Option<Value>,
    mentions: Option<Value>,
    styles: Option<Value>,
) -> Result<(String, String), String> {
    let v = core()
        .send_text_with_styles(tid, text, quote, mentions, styles)
        .await?;
    invalidate_thread_msg_cache(tid);
    Ok(sent_ids(&v))
}

pub async fn send_pending_text(
    text: &str,
    pending: &PendingText,
) -> Result<(String, bool), String> {
    if current_session_gen() != pending.session_gen {
        return Err("Phiên đăng nhập đã thay đổi".into());
    }
    let (v, without_quote) = core()
        .send_text_with_id(
            &pending.thread_id,
            text,
            pending.client_id,
            pending.quote.clone(),
            pending.mentions.clone(),
            pending.styles.clone(),
        )
        .await?;
    invalidate_thread_msg_cache(&pending.thread_id);
    Ok((sent_ids(&v).1, without_quote))
}

pub async fn mark_seen(tid: &str) -> Result<(), String> {
    let cfg = crate::system::window_state::settings();
    if cfg.hide_delivered && cfg.hide_seen {
        tracing::debug!("[privacy] blocked deliveredv2 + seenv2 for thread={tid}");
        return Ok(());
    }
    let tid = tid.to_string();
    tokio::spawn(async move {
        if !cfg.hide_delivered {
            core().mark_delivered(&tid, &[]).await.ok();
        } else {
            tracing::debug!("[privacy] blocked deliveredv2 for thread={tid}");
        }
        if !cfg.hide_seen {
            core().mark_seen(&tid, &[]).await.map(|_| ())
        } else {
            tracing::debug!("[privacy] blocked seenv2 for thread={tid}");
            Ok(())
        }
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Gửi ACK Đã nhận (`deliveredv2`) ở nền khi có tin nhắn mới đến qua WS
/// (tôn trọng cài đặt Riêng tư `hide_delivered`).
pub async fn mark_delivered_bg(tid: &str) {
    if crate::system::window_state::settings().hide_delivered {
        tracing::debug!("[privacy] blocked background deliveredv2 for thread={tid}");
        return;
    }
    let _ = core().mark_delivered(tid, &[]).await;
}

/// Watermark trạng thái Đã nhận / Đã xem của từng người nhận trong hội thoại.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct MsgStatusEntry {
    pub uid: String,
    pub name: String,
    pub avatar: String,
    pub seen_msg_id: i64,
    pub deliver_msg_id: i64,
    pub updated_ts: i64,
}

fn parse_status_entries(v: &Value) -> Vec<MsgStatusEntry> {
    arr_of(v, "entries")
        .iter()
        .filter_map(|e| {
            let uid = str_of(e, "uid");
            if uid.is_empty() {
                return None;
            }
            Some(MsgStatusEntry {
                uid,
                name: str_of(e, "name"),
                avatar: str_of(e, "avatar"),
                seen_msg_id: num_of(e, "seenMsgId"),
                deliver_msg_id: num_of(e, "deliverMsgId"),
                updated_ts: num_of(e, "updatedTs"),
            })
        })
        .collect()
}

/// Đọc ngay watermark Đã xem / Đã nhận đã lưu trong SQLite (không chờ mạng).
pub fn get_msg_status_cached(tid: &str) -> Vec<MsgStatusEntry> {
    parse_status_entries(&core().get_msg_status_cached(tid))
}

/// Gọi API server (`getStatusMsg` 1-1 / nhóm) lấy danh sách watermark mới nhất.
pub async fn get_msg_status(tid: &str, member_ids: &[String]) -> Result<Vec<MsgStatusEntry>, String> {
    let v = core().get_msg_status(tid, member_ids).await?;
    Ok(parse_status_entries(&v))
}

/// Đọc trạng thái cài đặt tài khoản Zalo `display_seen_status` trên máy chủ Zalo.
pub async fn get_account_display_seen() -> Result<bool, String> {
    core().get_account_display_seen().await
}

/// Bật/tắt cài đặt tài khoản Zalo `display_seen_status` (`1` = hiện, `0` = ẩn) trên máy chủ Zalo.
pub async fn set_account_display_seen(show: bool) -> Result<(), String> {
    core().set_account_display_seen(show).await
}

/// Phân loại danh sách người Đã xem, Đã nhận & Chưa xem cho một tin nhắn
/// (so sánh `globalMsgId`: `msg_id <= seen_msg_id` → Đã xem; `msg_id <= deliver_msg_id` → Đã nhận).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct MsgReceiptReport {
    pub overall: &'static str,
    pub seen: Vec<MsgStatusEntry>,
    pub delivered: Vec<MsgStatusEntry>,
    pub unseen: Vec<MsgStatusEntry>,
}

pub fn classify_msg_receipts(
    m: &Message,
    entries: &[MsgStatusEntry],
    my_uid: &str,
    peer_name: &str,
    peer_avatar: &str,
    is_group: bool,
    group_members: &[GroupMember],
) -> MsgReceiptReport {
    let msg_num = m.id.trim().parse::<i64>().unwrap_or(0);
    let member_map: HashMap<&str, &GroupMember> = group_members
        .iter()
        .filter(|gm| !gm.uid.is_empty())
        .map(|gm| (gm.uid.as_str(), gm))
        .collect();
    let sender_uid = m.sender_uid.trim();
    let sender_name = m.sender.trim();
    let is_excluded = |uid: &str, name: &str| -> bool {
        if uid.is_empty() || uid == "0" {
            return true;
        }
        if !my_uid.is_empty() && uid == my_uid {
            return true;
        }
        if !m.mine {
            if !sender_uid.is_empty() && uid == sender_uid {
                return true;
            }
            if sender_uid.is_empty() && !sender_name.is_empty() && !name.is_empty() && name == sender_name {
                return true;
            }
        }
        false
    };

    let mut seen = Vec::new();
    let mut delivered = Vec::new();
    let mut accounted: std::collections::HashSet<String> = std::collections::HashSet::new();
    for e in entries {
        let mut item = e.clone();
        if let Some(gm) = member_map.get(item.uid.as_str()) {
            if item.name.trim().is_empty() && !gm.name.trim().is_empty() {
                item.name = gm.name.clone();
            }
            if item.avatar.trim().is_empty() && !gm.avatar.trim().is_empty() {
                item.avatar = gm.avatar.clone();
            }
        }
        if is_excluded(&item.uid, item.name.trim()) {
            continue;
        }
        if item.name.trim().is_empty() && !is_group && !peer_name.trim().is_empty() {
            item.name = peer_name.to_string();
        }
        if item.avatar.trim().is_empty() && !is_group && !peer_avatar.trim().is_empty() {
            item.avatar = peer_avatar.to_string();
        }
        if item.name.trim().is_empty() {
            item.name = "Thành viên".to_string();
        }
        if msg_num > 0 && item.seen_msg_id > 0 && msg_num <= item.seen_msg_id {
            accounted.insert(item.uid.clone());
            seen.push(item);
        } else if msg_num > 0 && item.deliver_msg_id > 0 && msg_num <= item.deliver_msg_id {
            accounted.insert(item.uid.clone());
            delivered.push(item);
        }
    }

    let mut unseen = Vec::new();
    if is_group {
        for gm in group_members {
            if accounted.contains(&gm.uid) || is_excluded(&gm.uid, gm.name.trim()) {
                continue;
            }
            unseen.push(MsgStatusEntry {
                uid: gm.uid.clone(),
                name: if gm.name.trim().is_empty() {
                    "Thành viên".to_string()
                } else {
                    gm.name.clone()
                },
                avatar: gm.avatar.clone(),
                seen_msg_id: 0,
                deliver_msg_id: 0,
                updated_ts: 0,
            });
        }
    }

    let overall = if m.failed {
        "Gửi thất bại"
    } else if m.pending {
        "Đang gửi…"
    } else if !seen.is_empty() || m.seen {
        "Đã xem"
    } else if !delivered.is_empty() || m.delivered || !m.mine {
        "Đã nhận"
    } else {
        "Đã gửi"
    };
    MsgReceiptReport {
        overall,
        seen,
        delivered,
        unseen,
    }
}

/// Đánh dấu thread đã đọc ở máy này: reset số chưa đọc trong registry + đẩy
/// mốc đọc. Gọi khi mở/focus thread (kể cả khi `mark_seen` lỗi) để số đếm
/// cục bộ khớp với những gì người dùng thực sự đã xem.
pub async fn clear_unread_local(tid: &str) {
    core().mark_thread_read(tid);
}

/// Chỉ xoá số chưa đọc cục bộ khi `msg_ts` đạt mốc tin mới nhất trong SQLite,
/// tránh replay tin cũ của chính mình xoá nhầm unread của các tin mới hơn.
pub async fn clear_unread_local_if_latest(tid: &str, msg_ts: i64) {
    let tid = tid.to_string();
    let _ = tokio::task::spawn_blocking(move || {
        core().db.mark_thread_read_if_latest(&tid, msg_ts);
    })
    .await;
}

pub async fn typing(tid: &str) {
    if crate::system::window_state::settings().hide_typing {
        return;
    }
    let _ = core().typing_start(tid).await;
}

pub async fn typing_stop(tid: &str) {
    if crate::system::window_state::settings().hide_typing {
        return;
    }
    let _ = core().typing_stop(tid).await;
}

pub async fn react(tid: &str, mid: &str, cid: &str, emoji: &str) -> Result<(), String> {
    let res = core().send_reaction(tid, mid, cid, emoji).await.map(|_| ());
    if res.is_ok() {
        invalidate_thread_msg_cache(tid);
    }
    res
}

pub async fn recall(tid: &str, mid: &str, cid: &str) -> Result<(), String> {
    let res = core().recall_message(tid, mid, cid).await.map(|_| ());
    if res.is_ok() {
        invalidate_thread_msg_cache(tid);
    }
    res
}

pub async fn delete_for_me(
    tid: &str,
    mid: &str,
    cid: &str,
    owner_uid: &str,
) -> Result<(), String> {
    let res = core()
        .delete_message(tid, mid, cid, owner_uid, true)
        .await
        .map(|_| ());
    if res.is_ok() {
        invalidate_thread_msg_cache(tid);
    }
    res
}

pub async fn pin(
    tid: &str,
    mid: &str,
    cid: &str,
    sender_uid: &str,
    sender_name: &str,
    text: &str,
    msg_type: &str,
) -> Result<(), String> {
    core()
        .pin_message(
            tid,
            mid,
            cid,
            sender_uid,
            sender_name,
            text,
            if msg_type.is_empty() { "text" } else { msg_type },
            "",
            2,
            1,
        )
        .await
        .map(|_| ())
}

/// Chuẩn hoá mốc `lastOnline` (ms hoặc s) sang chuỗi trạng thái hoạt động.
pub fn format_last_online(last_raw: i64) -> Option<String> {
    if last_raw <= 0 {
        return None;
    }
    let last_ms = if last_raw < 10_000_000_000 {
        last_raw * 1000
    } else {
        last_raw
    };
    let now = crate::ui::common::now_ms();
    let diff_s = ((now - last_ms).max(0)) / 1000;
    let en = crate::i18n::current().is_en();
    if diff_s < 300 {
        Some("online".to_string())
    } else if diff_s < 3600 {
        let mins = (diff_s / 60).max(1);
        Some(if en {
            format!("Active {mins}m ago")
        } else {
            format!("Truy cập {mins} phút trước")
        })
    } else if diff_s < 86_400 {
        let hrs = diff_s / 3600;
        Some(if en {
            format!("Active {hrs}h ago")
        } else {
            format!("Truy cập {hrs} giờ trước")
        })
    } else {
        let days = diff_s / 86_400;
        if days == 1 {
            Some(if en {
                "Active yesterday".to_string()
            } else {
                "Truy cập hôm qua".to_string()
            })
        } else if days <= 7 {
            Some(if en {
                format!("Active {days}d ago")
            } else {
                format!("Truy cập {days} ngày trước")
            })
        } else {
            let d = crate::ui::common::full_datetime(last_ms);
            let date_part = d.split('·').nth(1).map(str::trim).unwrap_or(&d);
            Some(if en {
                format!("Last seen {date_part}")
            } else {
                format!("Truy cập {date_part}")
            })
        }
    }
}

static LAST_ONLINE_CACHE: OnceLock<Mutex<HashMap<String, (Option<String>, i64)>>> =
    OnceLock::new();

const PRESENCE_CACHE_TTL_MS: i64 = 90_000;
const LAST_ONLINE_CACHE_CAP: usize = 2048;

fn last_online_cache() -> &'static Mutex<HashMap<String, (Option<String>, i64)>> {
    LAST_ONLINE_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn record_friend_presence_capped(
    map: &mut HashMap<String, (Option<String>, i64)>,
    uid: &str,
    status: Option<String>,
    now: i64,
) {
    if !map.contains_key(uid) && map.len() >= LAST_ONLINE_CACHE_CAP {
        map.retain(|_, (_, ts)| now.saturating_sub(*ts) <= PRESENCE_CACHE_TTL_MS);
        if map.len() >= LAST_ONLINE_CACHE_CAP {
            let mut by_age: Vec<(String, i64)> =
                map.iter().map(|(k, (_, ts))| (k.clone(), *ts)).collect();
            by_age.sort_by_key(|(_, ts)| *ts);
            let evict_n = (map.len() - LAST_ONLINE_CACHE_CAP + 1).max(map.len() / 4);
            for (k, _) in by_age.into_iter().take(evict_n) {
                map.remove(&k);
            }
        }
    }
    map.insert(uid.to_string(), (status, now));
}

pub fn note_friend_presence(uid: &str, status: Option<String>) {
    if uid.trim().is_empty() {
        return;
    }
    let now = crate::ui::common::now_ms();
    if let Ok(mut g) = last_online_cache().lock() {
        record_friend_presence_capped(&mut g, uid, status, now);
    }
}

pub fn cached_friend_presence(uid: &str) -> Option<Option<String>> {
    let now = crate::ui::common::now_ms();
    let g = last_online_cache().lock().ok()?;
    let (status, ts) = g.get(uid)?;
    if now.saturating_sub(*ts) <= PRESENCE_CACHE_TTL_MS {
        Some(status.clone())
    } else {
        None
    }
}

/// Truy vấn trạng thái hoạt động / lần truy cập cuối của 1 người (`GET /api/social/profile/lastOnline`, 12090).
/// Phân biệt rõ `Ok(None)` (người dùng ẩn trạng thái hoạt động / không có dữ liệu) với `Err(())` (lỗi mạng)
/// để UI xoá chấm xanh cũ khi người dùng thực sự đã offline hoặc tắt hiển thị online.
pub async fn friend_last_online_checked(uid: &str) -> Result<Option<String>, ()> {
    let uid = uid.to_string();
    let uid_ret = uid.clone();
    let res = tokio::spawn(async move {
        let v = core().get_last_online(&uid).await.map_err(|_| ())?;
        let show = match v
            .pointer("/settings/show_online_status")
            .or_else(|| v.pointer("/data/settings/show_online_status"))
        {
            Some(Value::Bool(b)) => *b,
            Some(Value::Number(n)) => n.as_i64().unwrap_or(1) != 0,
            _ => true,
        };
        if !show {
            return Ok(None);
        }
        let last_raw = v
            .get("lastOnline")
            .or_else(|| v.get("lastActionTime"))
            .or_else(|| v.pointer("/data/lastOnline"))
            .or_else(|| v.pointer("/data/lastActionTime"))
            .and_then(|x| {
                x.as_i64()
                    .or_else(|| x.as_str().and_then(|s| s.trim().parse::<i64>().ok()))
            })
            .unwrap_or(0);
        Ok(format_last_online(last_raw))
    })
    .await
    .map_err(|_| ())?;
    if let Ok(ref status) = res {
        note_friend_presence(&uid_ret, status.clone());
    }
    res
}

/// Truy vấn trạng thái hoạt động / lần truy cập cuối của 1 người (`GET /api/social/profile/lastOnline`, 12090).
pub async fn friend_last_online(uid: &str) -> Option<String> {
    friend_last_online_checked(uid).await.ok().flatten()
}

/// Kiểm tra chủ động trạng thái hoạt động (`lastOnline`, 12090) theo lô nhẹ cho top bạn bè
/// trên sidebar (chạy song song từng đợt 5 người, bỏ qua người còn hạn cache 90s).
pub async fn refresh_friends_presence_batch(uids: Vec<String>) -> Vec<(String, Option<String>)> {
    let mut todo: Vec<String> = Vec::new();
    for uid in uids {
        if uid.trim().is_empty()
            || cached_friend_presence(&uid).is_some()
            || todo.iter().any(|x| x == &uid)
        {
            continue;
        }
        todo.push(uid);
        if todo.len() >= 15 {
            break;
        }
    }
    if todo.is_empty() {
        return Vec::new();
    }
    let mut results = Vec::with_capacity(todo.len());
    for chunk in todo.chunks(5) {
        let mut set = tokio::task::JoinSet::new();
        for uid in chunk {
            let u = uid.clone();
            set.spawn(async move {
                let res = friend_last_online_checked(&u).await;
                (u, res)
            });
        }
        while let Some(joined) = set.join_next().await {
            if let Ok((u, Ok(status_opt))) = joined {
                results.push((u, status_opt));
            }
        }
    }
    results
}

pub fn star(tid: &str, ts: i64, text: &str) -> Result<(), String> {
    core().toggle_star(tid, ts, text).map(|_| ())
}

#[derive(Clone, Debug, PartialEq, Default)]
pub struct SearchHit {
    pub thread_id: String,
    pub msg_id: String,
    pub cli_id: String,
    pub sender: String,
    pub text: String,
    pub ts: i64,
    pub mine: bool,
}

pub async fn search_messages(tid: Option<&str>, query: &str, limit: usize) -> Vec<SearchHit> {
    let tid = tid.map(str::to_string);
    let q = query.to_string();
    tokio::task::spawn_blocking(move || {
        core()
            .search_messages(tid.as_deref(), &q, limit)
            .unwrap_or_default()
            .into_iter()
            .map(|v| SearchHit {
                thread_id: str_of(&v, "thread_id"),
                msg_id: str_of(&v, "msgId"),
                cli_id: str_of(&v, "cliMsgId"),
                sender: str_of(&v, "sender"),
                text: str_of(&v, "text"),
                ts: v.get("ts").and_then(|x| x.as_i64()).unwrap_or(0),
                mine: str_of(&v, "from") == "me",
            })
            .collect()
    })
    .await
    .unwrap_or_default()
}

/// Gửi danh thiếp của `contact_uid` vào hội thoại `thread_id`, tuỳ chọn kèm `phone`.
pub async fn send_contact_card(
    thread_id: &str,
    contact_uid: &str,
    phone: Option<&str>,
) -> Result<(), String> {
    let res = core()
        .send_contact_card(thread_id, contact_uid, phone)
        .await
        .map(|_| ());
    if res.is_ok() {
        invalidate_thread_msg_cache(thread_id);
    }
    res
}

pub async fn forward_many(
    from: &str,
    targets: &[String],
    payload: &Value,
    msg_type: &str,
) -> Result<(), String> {
    if targets.is_empty() {
        return Err("Chọn ít nhất một hội thoại để chuyển tiếp".into());
    }
    let res = core()
        .forward_message(from, payload, targets, msg_type, None)
        .await
        .map(|_| ());
    if res.is_ok() {
        for t in targets {
            invalidate_thread_msg_cache(t);
        }
    }
    res
}

/// Chuyển tiếp tin nhắn gốc từ SQLite theo `msg_id`/`cli_id` tới danh sách hội thoại đích.
pub async fn forward_msg_by_id(
    tid: &str,
    msg_id: &str,
    cli_id: &str,
    targets: &[String],
) -> Result<(), String> {
    let res = core()
        .forward_message_by_id(tid, msg_id, cli_id, targets)
        .await
        .map(|_| ());
    if res.is_ok() {
        for t in targets {
            invalidate_thread_msg_cache(t);
        }
    }
    res
}

/// Chuyển tiếp tin nhắn gốc (tìm từ SQLite theo `msg_id`/`cli_id`) sang Cloud (`My Documents`)
/// để giữ nguyên preview ảnh/video/tệp giống thao tác chuột phải trong khung chat.
pub async fn forward_msg_by_id_to_cloud(
    tid: &str,
    msg_id: &str,
    cli_id: &str,
    cloud_id: &str,
) -> Result<(), String> {
    let res = core()
        .forward_message_by_id_to_cloud(tid, msg_id, cli_id, cloud_id)
        .await
        .map(|_| ());
    if res.is_ok() {
        invalidate_thread_msg_cache(cloud_id);
    }
    res
}

/// Lưu trực tiếp 1 URL ảnh / video / tệp vào Cloud (`My Documents`) thông qua tải tạm + `send_file`.
pub async fn save_media_to_cloud(cloud_id: &str, url: &str, filename: &str) -> Result<(), String> {
    let res = core()
        .save_media_url_to_cloud(cloud_id, url, filename)
        .await
        .map(|_| ());
    if res.is_ok() {
        invalidate_thread_msg_cache(cloud_id);
    }
    res
}

// ---------------------------------------------------------------------------
// Bình chọn nhóm (Group Poll — opcode 12080..12089)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default, PartialEq)]
pub struct PollOption {
    pub id: i64,
    pub content: String,
    pub votes: i64,
    pub voted: bool,
    pub voters: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct PollInfo {
    pub poll_id: i64,
    pub question: String,
    pub options: Vec<PollOption>,
    pub allow_multi: bool,
    pub allow_add: bool,
    pub is_anonymous: bool,
    pub closed: bool,
    pub total_votes: i64,
    pub expired_time: i64,
}

/// Cập nhật lạc quan (optimistic) ngay trên UI trước khi server trả về:
/// đặt lại `voted` + cộng/trừ `votes` theo danh sách option id mới.
pub fn poll_apply_vote(poll: &mut PollInfo, ids: &[i64]) {
    for o in poll.options.iter_mut() {
        let want = ids.contains(&o.id);
        if o.voted != want {
            o.voted = want;
            if want {
                o.votes += 1;
            } else {
                o.votes = (o.votes - 1).max(0);
            }
        }
    }
    poll.total_votes = poll.options.iter().map(|o| o.votes).sum();
}

/// Trạng thái mở modal "Bình chọn": dữ liệu poll + tin nhắn gốc
/// (để ghim/gửi vào nhóm) + tên người tạo.
#[derive(Clone, PartialEq, Debug, Default)]
pub struct PollModalState {
    pub poll: PollInfo,
    pub msg: Message,
    pub creator: String,
}

pub fn parse_poll_value(v: &Value) -> Option<PollInfo> {
    // Tin `group.poll` (create/vote) chỉ mang `params` là chuỗi JSON escape —
    // mở lớp đó trước, nếu không thì bubble rơi "[Tin nhắn]".
    let inner = v
        .get("params")
        .and_then(|x| x.as_str())
        .and_then(|s| serde_json::from_str::<Value>(s).ok());
    let root = v
        .get("poll_detail")
        .or_else(|| v.get("pollDetail"))
        .or_else(|| v.get("data"))
        .filter(|x| x.is_object())
        .or_else(|| {
            inner.as_ref().filter(|p| {
                p.get("pollId").is_some()
                    || p.get("poll_id").is_some()
                    || p.get("question").is_some()
            })
        })
        .unwrap_or(v);
    let poll_id = num_of(root, "poll_id").max(num_of(root, "pollId")).max(num_of(root, "id"));
    let question = str_of(root, "question")
        .non_empty()
        .or_else(|| str_of(root, "title").non_empty())
        .unwrap_or_default();
    if poll_id <= 0 && question.is_empty() {
        return None;
    }
    let opts_raw = root
        .get("options")
        .or_else(|| root.get("option_list"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut options = Vec::new();
    let mut sum_votes = 0i64;
    for (idx, o) in opts_raw.iter().enumerate() {
        let oid = num_of(o, "option_id")
            .max(num_of(o, "optionId"))
            .max(num_of(o, "id"));
        let oid = if oid > 0 { oid } else { (idx + 1) as i64 };
        let content = str_of(o, "content")
            .non_empty()
            .or_else(|| str_of(o, "title").non_empty())
            .or_else(|| o.as_str().map(str::to_string))
            .unwrap_or_default();
        if content.is_empty() {
            continue;
        }
        let voters: Vec<String> = o
            .get("voters")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|x| {
                        x.as_str()
                            .map(str::to_string)
                            .or_else(|| x.as_i64().map(|n| n.to_string()))
                    })
                    .collect()
            })
            .unwrap_or_default();
        let votes = num_of(o, "votes")
            .max(num_of(o, "vote_count"))
            .max(voters.len() as i64);
        sum_votes += votes;
        options.push(PollOption {
            id: oid,
            content,
            votes,
            voted: bool_of(o, "voted"),
            voters,
        });
    }
    let total_votes = num_of(root, "total_vote")
        .max(num_of(root, "totalVote"))
        .max(sum_votes);
    Some(PollInfo {
        poll_id,
        question,
        options,
        allow_multi: bool_of(root, "allow_multi_choices") || bool_of(root, "allowMultiChoices"),
        allow_add: bool_of(root, "allow_add_new_option") || bool_of(root, "allowAddNewOption"),
        is_anonymous: bool_of(root, "is_anonymous") || bool_of(root, "isAnonymous"),
        closed: bool_of(root, "is_closed") || bool_of(root, "isClosed") || num_of(root, "status") == 2,
        total_votes,
        expired_time: num_of(root, "expired_time").max(num_of(root, "expiredTime")),
    })
}

#[allow(clippy::too_many_arguments)]
pub async fn poll_create(
    group_id: &str,
    question: &str,
    options: &[String],
    allow_multi: bool,
    allow_add: bool,
    hide_preview: bool,
    is_anonymous: bool,
    expired_time: i64,
) -> Result<PollInfo, String> {
    let v = core()
        .poll_create(
            group_id,
            question,
            options,
            allow_multi,
            allow_add,
            hide_preview,
            is_anonymous,
            expired_time,
        )
        .await?;
    Ok(parse_poll_value(&v).unwrap_or(PollInfo {
        question: question.to_string(),
        ..Default::default()
    }))
}

/// Tên hiển thị của uid (ưu tiên RAM cache, fallback DB đã nhớ).
pub fn user_name_of(uid: &str) -> String {
    let key = uid.trim();
    if let Some(m) = cached_user_mini(key) {
        if !looks_unresolved_uid_name(&m.name, key) {
            return m.name;
        }
    }
    core()
        .db
        .user_names()
        .get(key)
        .cloned()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| key.to_string())
}

pub async fn poll_detail(poll_id: i64) -> Result<PollInfo, String> {
    let v = core().poll_detail(poll_id).await?;
    parse_poll_value(&v).ok_or_else(|| "Không đọc được chi tiết bình chọn".to_string())
}

/// Lịch sử bình chọn của nhóm: quét DB + parse đầy đủ để panel info hiển thị.
/// Tin `group.poll` (create/vote) chỉ mang `params{pollId,question,...}` —
/// chi tiết options phải fetch qua `poll_detail` khi mở.
pub fn polls_for_thread(tid: &str) -> Vec<PollHistoryEntry> {
    let mut by_id: HashMap<i64, PollHistoryEntry> = HashMap::new();
    for (ts, content) in core().db.polls_for_thread(tid, 160) {
        // Duyệt cả chuỗi JSON lồng (content.params là chuỗi escape).
        let mut candidates: Vec<serde_json::Value> = Vec::new();
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&content) {
            candidates.push(v.clone());
            // `params` là chuỗi JSON escape — unwrap thêm 1 lớp.
            if let Some(s) = v.get("params").and_then(|x| x.as_str()) {
                if let Ok(p) = serde_json::from_str::<serde_json::Value>(s) {
                    candidates.push(p);
                }
            }
            // deep: mọi chuỗi JSON lồng trong object.
            fn collect(v: &serde_json::Value, out: &mut Vec<serde_json::Value>) {
                if let serde_json::Value::String(s) = v {
                    let t = s.trim_start();
                    if t.starts_with('{') || t.starts_with('[') {
                        if let Ok(p) = serde_json::from_str::<serde_json::Value>(t) {
                            if p.get("pollId").is_some() || p.get("poll_id").is_some() {
                                out.push(p.clone());
                            }
                            collect(&p, out);
                        }
                    }
                } else if let serde_json::Value::Object(m) = v {
                    for x in m.values() {
                        collect(x, out);
                    }
                } else if let serde_json::Value::Array(a) = v {
                    for x in a {
                        collect(x, out);
                    }
                }
            }
            let mut deep: Vec<serde_json::Value> = Vec::new();
            collect(&v, &mut deep);
            candidates.extend(deep);
        }
        let mut picked: Option<PollInfo> = None;
        for c in candidates {
            if let Some(p) = parse_poll_value(&c) {
                if p.poll_id > 0 {
                    let better = match &picked {
                        None => true,
                        Some(cur) => {
                            (!p.question.trim().is_empty() && cur.question.trim().is_empty())
                                || p.options.len() > cur.options.len()
                                || p.total_votes > cur.total_votes
                        }
                    };
                    if better {
                        picked = Some(p);
                    }
                }
            }
        }
        if let Some(p) = picked {
            // Hợp nhất theo `poll_id`: tin vote sau chỉ có `pollId` không được xoá mất
            // `question`/`options` của tin tạo bình chọn gốc!
            by_id
                .entry(p.poll_id)
                .and_modify(|cur| {
                    if cur.poll.question.trim().is_empty() && !p.question.trim().is_empty() {
                        cur.poll.question = p.question.clone();
                    }
                    if p.options.len() > cur.poll.options.len() {
                        cur.poll.options = p.options.clone();
                    }
                    let sum_votes: i64 = cur.poll.options.iter().map(|o| o.votes).sum();
                    cur.poll.total_votes = cur.poll.total_votes.max(p.total_votes).max(sum_votes);
                    cur.poll.allow_multi = cur.poll.allow_multi || p.allow_multi;
                    cur.poll.allow_add = cur.poll.allow_add || p.allow_add;
                    cur.poll.is_anonymous = cur.poll.is_anonymous || p.is_anonymous;
                    cur.poll.closed = cur.poll.closed || p.closed;
                    // Giữ `ts` mới nhất khi chưa có question, hoặc ưu tiên `ts` tin có question
                    // để "Tìm lại vị trí" nhảy trúng thẻ bình chọn gốc trong chat.
                    if !p.question.trim().is_empty() && (cur.ts == 0 || ts < cur.ts) {
                        cur.ts = ts;
                    } else if cur.ts == 0 {
                        cur.ts = ts;
                    }
                })
                .or_insert_with(|| {
                    let mut p = p;
                    let sum_votes: i64 = p.options.iter().map(|o| o.votes).sum();
                    p.total_votes = p.total_votes.max(sum_votes);
                    PollHistoryEntry { poll: p, ts }
                });
        }
    }
    let mut out: Vec<PollHistoryEntry> = by_id.into_values().collect();
    out.sort_by_key(|e| std::cmp::Reverse(e.ts));
    out.truncate(30);
    out
}

pub struct PollHistoryEntry {
    pub poll: PollInfo,
    pub ts: i64,
}

/// Một dòng nhật ký hoạt động bình chọn (từ tin `group.poll` trong lịch sử):
/// ai tạo / tham gia / đổi lựa chọn / thêm lựa chọn, lúc nào.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PollEvent {
    pub ts: i64,
    pub uid: String,
    pub d_name: String,
    /// "create" | "vote" | "change" | "add_option"
    pub kind: &'static str,
    pub question: String,
}

/// Nhật ký hoạt động của 1 bình chọn trong nhóm: quét tin `group.poll`
/// (params chứa uid/dName/template msg) — đây là nguồn duy nhất cho
/// "ai đã đổi lựa chọn lúc nào" vì API detail chỉ trả trạng thái sau cùng.
pub fn poll_events_for_thread(tid: &str, poll_id: i64, limit: usize) -> Vec<PollEvent> {
    let mut out: Vec<PollEvent> = Vec::new();
    for (ts, content) in core().db.polls_for_thread(tid, 300) {
        let Ok(v) = serde_json::from_str::<Value>(&content) else { continue };
        // `params` là chuỗi JSON escape — unwrap 1 lớp.
        let Some(p) = v
            .get("params")
            .and_then(|x| x.as_str())
            .and_then(|s| serde_json::from_str::<Value>(s).ok())
        else {
            continue;
        };
        if num_of(&p, "pollId").max(num_of(&p, "poll_id")) != poll_id {
            continue;
        }
        let vi = p
            .get("msg")
            .and_then(|m| m.get("vi"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let kind: &'static str = if vi.contains("tạo cuộc bình chọn") {
            "create"
        } else if vi.contains("đổi lựa chọn") {
            "change"
        } else if vi.contains("thêm lựa chọn") {
            "add_option"
        } else if vi.contains("tham gia cuộc bình chọn") {
            "vote"
        } else {
            continue;
        };
        out.push(PollEvent {
            ts,
            uid: p
                .get("uid")
                .and_then(Value::as_i64)
                .map(|n| n.to_string())
                .or_else(|| str_of(&p, "uid").non_empty())
                .unwrap_or_default(),
            d_name: str_of(&p, "dName").non_empty().unwrap_or_default(),
            kind,
            question: str_of(&p, "question"),
        });
    }
    out.sort_by_key(|e| std::cmp::Reverse(e.ts));
    out.truncate(limit);
    out
}

pub async fn poll_vote(poll_id: i64, option_ids: &[i64]) -> Result<Option<PollInfo>, String> {
    let v = core().poll_vote(poll_id, option_ids).await?;
    Ok(parse_poll_value(&v))
}

pub async fn poll_add_option(
    poll_id: i64,
    new_options: &[String],
    voted_ids: &[i64],
) -> Result<Option<PollInfo>, String> {
    let v = core().poll_add_option(poll_id, new_options, voted_ids).await?;
    Ok(parse_poll_value(&v))
}

pub async fn poll_lock(poll_id: i64) -> Result<(), String> {
    core().poll_lock(poll_id).await.map(|_| ())
}

// ---------------------------------------------------------------------------
// Ẩn tin nhắn / Thùng rác cục bộ ("Mở mắt xem tin đã ẩn")
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default, PartialEq)]
pub struct HiddenMsgItem {
    pub thread_id: String,
    pub thread_name: String,
    pub msg_id: String,
    pub cli_id: String,
    pub sender: String,
    pub text: String,
    pub ts: i64,
    pub mine: bool,
    pub hidden: bool,
    pub trashed: bool,
    pub recalled: bool,
    pub msg_type: String,
    pub orig_type: String,
    pub file_title: String,
    pub file_url: String,
    pub file_size: i64,
    pub media_url: String,
    pub media_thumb: String,
    pub media_is_video: bool,
}

fn extract_captured_payload(
    msg_type: &str,
    raw_text: &str,
    content: &str,
) -> (String, String, String, String, i64, String, String, bool) {
    let mut text = raw_text.trim().to_string();
    let mut orig_type = String::new();
    let mut file_title = String::new();
    let mut file_url = String::new();
    let mut file_size = 0i64;
    let mut media_url = String::new();
    let mut media_thumb = String::new();
    let mut media_is_video = false;

    let parse_inner = |cv: &Value,
                       effective_type: &str,
                       text: &mut String,
                       file_title: &mut String,
                       file_url: &mut String,
                       file_size: &mut i64,
                       media_url: &mut String,
                       media_thumb: &mut String,
                       media_is_video: &mut bool| {
        let t_txt = str_of(cv, "text");
        if !t_txt.trim().is_empty() && t_txt.trim() != "Tin nhắn đã được thu hồi" {
            *text = t_txt.trim().to_string();
        }
        let href = str_of(cv, "href");
        let title = str_of(cv, "title");
        let desc = str_of(cv, "description");
        let thumb = str_of(cv, "thumb");
        let params_raw = str_of(cv, "params");
        let params_v = serde_json::from_str::<Value>(&params_raw).ok();

        let is_file = effective_type == "share.file"
            || effective_type == "chat.file"
            || (!href.is_empty() && href.contains("dlfl.vn"));
        let is_video = effective_type == "chat.video.msg"
            || href.to_ascii_lowercase().contains(".mp4")
            || href.contains("video");
        let is_photo = effective_type == "chat.photo"
            || effective_type == "chat.gif"
            || (!href.is_empty() && !is_file && !is_video && (href.contains("zdn.vn") || !thumb.is_empty()));

        if is_file && !href.is_empty() {
            *file_url = href.clone();
            *file_title = if title.trim().is_empty() {
                "Tệp đính kèm".to_string()
            } else {
                title.trim().to_string()
            };
            if let Some(pv) = params_v.as_ref() {
                *file_size = num_of(pv, "fileSize");
            }
        } else if is_video && (!href.is_empty() || !thumb.is_empty()) {
            *media_is_video = true;
            *media_url = if !href.is_empty() { href.clone() } else { thumb.clone() };
            *media_thumb = thumb.clone();
        } else if is_photo && (!href.is_empty() || !thumb.is_empty()) {
            let hd = params_v
                .as_ref()
                .map(|pv| {
                    for k in ["hd", "hdUrl", "oriUrl", "rawUrl"] {
                        let u = str_of(pv, k);
                        if !u.is_empty() {
                            return u;
                        }
                    }
                    String::new()
                })
                .unwrap_or_default();
            *media_url = if !hd.is_empty() {
                hd
            } else if !href.is_empty() {
                href.clone()
            } else {
                thumb.clone()
            };
            *media_thumb = if !thumb.is_empty() {
                thumb.clone()
            } else {
                media_url.clone()
            };
        }

        if text.is_empty() || text == "Tin nhắn đã được thu hồi" {
            if !title.trim().is_empty() {
                *text = title.trim().to_string();
            } else if !desc.trim().is_empty() {
                *text = desc.trim().to_string();
            }
        }
    };

    if let Ok(cv) = serde_json::from_str::<Value>(content) {
        let ot = str_of(&cv, "orig_text");
        if !ot.trim().is_empty() && ot.trim() != "Tin nhắn đã được thu hồi" {
            text = ot.trim().to_string();
        }
        orig_type = str_of(&cv, "orig_type");
        let orig_content = str_of(&cv, "orig_content");
        if !orig_content.trim().is_empty() {
            if let Ok(ocv) = serde_json::from_str::<Value>(&orig_content) {
                let eff = if !orig_type.is_empty() {
                    orig_type.as_str()
                } else {
                    msg_type
                };
                parse_inner(
                    &ocv,
                    eff,
                    &mut text,
                    &mut file_title,
                    &mut file_url,
                    &mut file_size,
                    &mut media_url,
                    &mut media_thumb,
                    &mut media_is_video,
                );
            }
        }
        let eff_top = if !orig_type.is_empty() {
            orig_type.as_str()
        } else {
            msg_type
        };
        parse_inner(
            &cv,
            eff_top,
            &mut text,
            &mut file_title,
            &mut file_url,
            &mut file_size,
            &mut media_url,
            &mut media_thumb,
            &mut media_is_video,
        );
    }

    if text == "Tin nhắn đã được thu hồi" {
        text.clear();
    }

    (
        text,
        orig_type,
        file_title,
        file_url,
        file_size,
        media_url,
        media_thumb,
        media_is_video,
    )
}

pub fn set_message_hidden(
    tid: &str,
    msg_id: &str,
    cli_id: &str,
    ts: i64,
    hidden: bool,
) -> Result<usize, String> {
    invalidate_thread_msg_cache(tid);
    core().set_message_hidden(tid, msg_id, cli_id, ts, hidden)
}

pub fn set_message_trashed(
    tid: &str,
    msg_id: &str,
    cli_id: &str,
    ts: i64,
    trashed: bool,
) -> Result<usize, String> {
    invalidate_thread_msg_cache(tid);
    core().set_message_trashed(tid, msg_id, cli_id, ts, trashed)
}

pub fn permanently_delete_trashed_message(
    tid: &str,
    msg_id: &str,
    cli_id: &str,
    ts: i64,
) -> Result<usize, String> {
    let res = core().permanently_delete_trashed_message(tid, msg_id, cli_id, ts);
    if res.is_ok() {
        invalidate_thread_msg_cache(tid);
    }
    res
}

pub fn clear_all_trashed_messages() -> Result<usize, String> {
    let res = core().clear_all_trashed_messages();
    if res.is_ok() {
        invalidate_all_msg_caches();
    }
    res
}

pub use zalo_app::db::ThreadInteractionStat;

fn parse_hidden_msg_item(v: Value) -> Option<HiddenMsgItem> {
    let msg_type = str_of(&v, "msg_type");
    let content = str_of(&v, "content");
    let raw_text = str_of(&v, "text");
    let hidden = bool_of(&v, "hidden");
    let trashed = bool_of(&v, "trashed");
    let recalled = bool_of(&v, "recalled") || msg_type == "chat.undo" || msg_type == "recall";
    let (
        text,
        orig_type,
        file_title,
        file_url,
        file_size,
        media_url,
        media_thumb,
        media_is_video,
    ) = extract_captured_payload(&msg_type, &raw_text, &content);

    if recalled
        && !trashed
        && !hidden
        && text.is_empty()
        && file_url.is_empty()
        && media_url.is_empty()
        && orig_type.is_empty()
    {
        return None;
    }

    let msg_id = {
        let a = str_of(&v, "msg_id");
        if !a.is_empty() { a } else { str_of(&v, "msgId") }
    };
    let cli_id = {
        let a = str_of(&v, "cli_msg_id");
        if !a.is_empty() { a } else { str_of(&v, "cliMsgId") }
    };
    let mine = bool_of(&v, "mine") || str_of(&v, "from") == "me";
    Some(HiddenMsgItem {
        thread_id: str_of(&v, "thread_id"),
        thread_name: str_of(&v, "thread_name"),
        msg_id,
        cli_id,
        sender: str_of(&v, "sender"),
        text,
        ts: num_of(&v, "ts"),
        mine,
        hidden,
        trashed,
        recalled,
        msg_type,
        orig_type,
        file_title,
        file_url,
        file_size,
        media_url,
        media_thumb,
        media_is_video,
    })
}

pub fn hidden_or_trashed_messages(limit: usize) -> Vec<HiddenMsgItem> {
    core()
        .hidden_or_trashed_messages(limit)
        .into_iter()
        .filter_map(parse_hidden_msg_item)
        .collect()
}

pub fn recalled_messages_page(before_ts: Option<i64>, limit: usize) -> (Vec<HiddenMsgItem>, usize) {
    let (rows, total) = core().recalled_messages_page(before_ts, limit);
    let items = rows.into_iter().filter_map(parse_hidden_msg_item).collect();
    (items, total)
}

pub fn thread_interaction_stats() -> HashMap<String, ThreadInteractionStat> {
    core()
        .thread_interaction_stats()
        .into_iter()
        .map(|s| (s.thread_id.clone(), s))
        .collect()
}

/// Lưu media Zalo vào kho quản lý theo tài khoản & hội thoại (`accounts/<uid>/files/<tid>/<key>/<name>`),
/// hỗ trợ tải streaming không giới hạn 32MB.
pub async fn save_media_for_thread(
    thread_id: &str,
    msg_id: &str,
    kind: &str,
    url: &str,
    name_hint: &str,
) -> Result<String, String> {
    let url = url.trim();
    if url.is_empty() {
        return Err("Tin nhắn không có link để lưu".into());
    }
    let path = core()
        .save_for_thread(thread_id, msg_id, kind, url, name_hint)
        .await?;
    Ok(path.to_string_lossy().to_string())
}

/// Giữ chữ ký cũ tương thích mọi caller: lưu vào kho tài khoản hiện tại.
pub async fn save_media(url: &str, name_hint: &str) -> Result<String, String> {
    save_media_for_thread("", "", "", url, name_hint).await
}

/// #84: buộc tải lại media (xoá cache hỏng + tải lại từ CDN) cho nút "Tải lại".
pub async fn redownload_media(url: &str, name_hint: &str) -> Result<String, String> {
    let path = core()
        .force_redownload_media("", "", "", url, name_hint)
        .await?;
    Ok(path.to_string_lossy().to_string())
}

/// Xuất (Save As) media/tệp ra đường dẫn do người dùng chọn (ưu tiên copy từ kho tài khoản nếu đã tải).
pub async fn export_media_to_path(
    thread_id: &str,
    url: &str,
    dest_path: &std::path::Path,
) -> Result<String, String> {
    let url = url.trim();
    if url.is_empty() {
        return Err("Tin nhắn không có link để tải".into());
    }
    let path = core()
        .export_media_to_path(thread_id, url, dest_path)
        .await?;
    Ok(path.to_string_lossy().to_string())
}

/// Đề xuất tên tệp không trùng (`ten (1).ext`, `ten (2).ext`…) trong thư mục tải xuống mặc định.
pub fn next_download_file_name(dir: &std::path::Path, desired_name: &str) -> String {
    zalo_app::media::next_available_download_path(dir, desired_name)
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| desired_name.to_string())
}

/// File đã từng tải về máy trong kho tài khoản (`local_files`, fallback `downloads/` cũ).
pub async fn lookup_saved_file(title: &str, href: &str) -> Option<String> {
    core().saved_file(title, href)
}

/// Nạp bản đồ URL → đường dẫn đã lưu ngoài kho nội bộ (per-account, bền qua restart).
pub fn load_saved_file_records(uid: &str) -> std::collections::HashMap<String, String> {
    core().load_saved_file_records(uid)
}

/// Ghi nhớ đường dẫn đã lưu cho URL (gọi trên luồng nền — có I/O file JSON).
pub fn remember_saved_file(uid: &str, url: &str, path: &str) {
    core().remember_saved_file_record(uid, url, path);
}

/// Ghi nhận thư mục đã giải nén trên máy vào bảng `local_files` (`kind = "folder"`).
pub fn register_local_folder(
    thread_id: &str,
    url: &str,
    folder_name: &str,
    local_dir: &std::path::Path,
    size_bytes: u64,
) {
    core().register_local_folder(thread_id, url, folder_name, local_dir, size_bytes);
}

/// Pha 1 siêu nhanh (`< 5ms`): thống kê ổ đĩa, dung lượng DB và chỉ mục `local_files`.
pub fn storage_summary_fast() -> zalo_app::media::AccountStorageSummary {
    core().storage_summary_fast()
}

/// Thống kê dung lượng sử dụng đầy đủ của tài khoản hiện tại + dung lượng ổ đĩa.
pub fn storage_summary() -> zalo_app::media::AccountStorageSummary {
    core().storage_summary()
}

/// Dọn dữ liệu tệp/ảnh cục bộ của các hội thoại đã chọn (TUYỆT ĐỐI không xoá tin nhắn DB).
pub fn clear_account_storage(
    thread_ids: &[String],
    scope: &str,
    clear_thumbs: bool,
    clear_legacy: bool,
) -> (usize, u64) {
    core().clear_account_storage(thread_ids, scope, clear_thumbs, clear_legacy)
}

/// Bảo trì nền mặc định 1 lần (không chặn UI, không cần người dùng bấm nút):
/// - Chuyển các tệp cũ trong `downloads/` vào đúng thư mục riêng từng hội thoại `accounts/<uid>/files/<tid>/`.
/// - Nâng cấp index gọn, dọn telemetry `propertyExt` vô nghĩa và `VACUUM` DB.
pub fn run_background_storage_maintenance() {
    let c = core();
    zalo_app::session::cleanup_trashed_account_dirs(&c.data_dir);
    let moved = c.migrate_legacy_downloads();
    if moved > 0 {
        tracing::info!("[storage] đã chuyển {moved} tệp cũ vào thư mục riêng theo hội thoại");
    }
    if let Some((before, after)) = c.db.optimize_storage_if_needed() {
        tracing::info!(
            "[db] tối ưu dung lượng nền hoàn tất: {:.1} MB → {:.1} MB (giảm {:.1} MB)",
            before as f64 / 1_048_576.0,
            after as f64 / 1_048_576.0,
            before.saturating_sub(after) as f64 / 1_048_576.0
        );
    }
}

/// Link preview (endpoint 11285 `/api/message/parselink`) cho URL trong tin
/// text thuần. Chỉ tối đa 4 request song song + hoãn nhẹ để mở hội thoại cũ
/// nhiều link không dồn dập máy chủ.
pub async fn parse_link_preview(url: &str) -> Result<serde_json::Value, String> {
    static LINK_SEM: std::sync::OnceLock<tokio::sync::Semaphore> = std::sync::OnceLock::new();
    let sem = LINK_SEM.get_or_init(|| tokio::sync::Semaphore::new(4));
    let _permit = sem.acquire().await.map_err(|_| "semaphore đóng".to_string())?;
    tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    core().parse_link(url).await
}

pub async fn conv(tid: &str, kind: &str, on: bool) -> Result<(), String> {
    match kind {
        "pin" => core().set_pin_conversation(tid, on).await.map(|_| ()),
        "mute" => core()
            .set_mute(tid, if on { 1 } else { 3 }, -1)
            .await
            .map(|_| ()),
        "archive" => core().set_archived_conversation(tid, on).await.map(|_| ()),
        "unread" => core().set_unread_mark(tid, on).await.map(|_| ()),
        _ => core().set_hidden(tid, on).await.map(|_| ()),
    }
}

/// Đặt mã ẩn trò chuyện cấp tài khoản trên server (4 chữ số) — áp dụng cho
/// hội thoại đã ẩn trên mọi thiết bị (opcode 10050 `hiddenconvers/update-pin`).
pub async fn set_hidden_chat_pin(pin: &str) -> Result<(), String> {
    core().set_hidden_chat_pin(pin).await.map(|_| ())
}

/// DEBUG: probe no-op `hiddenconvers/add-remove` tới 2 host (conversation thật
/// + dev-wpa) — xác định host phục vụ endpoint cho tài khoản này.
pub async fn probe_hidden_hosts() -> String {
    core().probe_hidden_hosts().await
}

pub async fn set_mute_duration(tid: &str, mute: bool, duration_sec: i64) -> Result<(), String> {
    core()
        .set_mute(tid, if mute { 1 } else { 3 }, if mute { duration_sec } else { -1 })
        .await
        .map(|_| ())
}

/// Đặt / xoá mật mã ẩn hội thoại (cục bộ, đúng 4 chữ số; `None` = xoá mã).
pub fn set_thread_pin(tid: &str, pin: Option<&str>) -> Result<(), String> {
    core().set_thread_pin(tid, pin)
}

/// Kiểm tra PIN nhập vào khớp mật mã hội thoại (chưa đặt mã → true).
pub fn verify_thread_pin(tid: &str, pin: &str) -> bool {
    core().verify_thread_pin(tid, pin)
}

/// Kiểm tra PIN hội thoại ẩn trên worker blocking pool (không bao giờ chạy Argon2id trên luồng render 120Hz).
pub async fn verify_thread_pin_async(tid: String, pin: String) -> bool {
    crate::app::tokio_rt()
        .spawn_blocking(move || verify_thread_pin(&tid, &pin))
        .await
        .unwrap_or(false)
}

pub async fn delete_conversation(tid: &str) -> Result<(), String> {
    invalidate_thread_msg_cache(tid);
    core().delete_conversation(tid).await.map(|_| ())
}

/// Gắn hoặc gỡ một thẻ phân loại (`convlabel/update`) cho hội thoại `tid`.
pub async fn toggle_thread_label(tid: &str, is_group: bool, label_id: i64) -> Result<LabelState, String> {
    let mut state = cached_labels();
    if state.labels.is_empty() {
        state.labels = default_label_palette();
    }
    let prefix = if is_group { "g" } else { "u" };
    let key = format!("{prefix}{tid}");
    // Định dạng khoá nhãn phân loại: nhóm dùng tiền tố `"g{tid}"`, 1-1 dùng `"{tid}"`.
    let push_key = if is_group {
        format!("g{tid}")
    } else {
        tid.to_string()
    };
    for lb in state.labels.iter_mut() {
        if lb.id == label_id {
            if let Some(pos) = lb
                .conversations
                .iter()
                .position(|c| c == tid || c == &key)
            {
                lb.conversations.remove(pos);
            } else {
                lb.conversations.push(push_key.clone());
            }
        }
    }
    save_conversation_labels(state.labels).await
}

/// Lưu toàn bộ danh sách thẻ phân loại (`convlabel/update`) lên server Zalo (thêm / đổi tên / đổi màu / xoá).
pub async fn save_conversation_labels(labels: Vec<ConvLabel>) -> Result<LabelState, String> {
    let mut state = cached_labels();
    state.labels = labels;
    let arr: Vec<Value> = state
        .labels
        .iter()
        .enumerate()
        .map(|(offset, lb)| {
            json!({
                "id": lb.id,
                "text": lb.text,
                "color": lb.color,
                "offset": offset,
                "conversations": lb.conversations,
            })
        })
        .collect();
    let payload = serde_json::to_string(&arr).unwrap_or_else(|_| "[]".into());
    let _ = core().update_conversation_labels(&payload, state.version).await;
    state.version += 1;
    if let Ok(mut g) = labels_cache().lock() {
        *g = state.clone();
    }
    Ok(state)
}

/// Tìm nhanh tin nhắn cục bộ trên toàn bộ SQLite cho Search Mode ở sidebar.
pub fn search_messages_global(query: &str, limit: usize) -> Vec<(String, Message)> {
    let Ok(vals) = core().search_messages(None, query, limit) else {
        return Vec::new();
    };
    vals.iter()
        .filter_map(|v| {
            let tid = str_of(v, "thread_id");
            if tid.is_empty() {
                return None;
            }
            Some((tid, message_from_row(v)))
        })
        .collect()
}

/// Lọc nhanh toàn bộ tin nhắn cục bộ theo `"mentions"` (Nhắc bạn) hoặc `"reactions"` (Biểu cảm).
pub fn filter_messages_global(
    mode: &str,
    own_uid: &str,
    own_name: &str,
    limit: usize,
) -> Vec<(String, Message)> {
    let Ok(vals) = core().filter_messages_global(mode, own_uid, own_name, limit) else {
        return Vec::new();
    };
    vals.iter()
        .filter_map(|v| {
            let tid = str_of(v, "thread_id");
            if tid.is_empty() {
                return None;
            }
            Some((tid, message_from_row(v)))
        })
        .collect()
}

pub async fn set_alias(uid: &str, alias: &str) -> Result<(), String> {
    core().set_alias(uid, alias).await.map(|_| ())
}

pub use zalo_app::media::{FolderSendMeta, PhotoGroupMeta};

pub async fn send_folder(
    tid: &str,
    zip_path: &str,
    folder: &FolderSendMeta,
) -> Result<(), String> {
    let res = core().send_folder(tid, zip_path, folder).await.map(|_| ());
    if res.is_ok() {
        invalidate_thread_msg_cache(tid);
    }
    res
}

pub async fn send_file(tid: &str, path: &str) -> Result<(), String> {
    let res = core().send_file(tid, path).await.map(|_| ());
    if res.is_ok() {
        invalidate_thread_msg_cache(tid);
    }
    res
}

pub async fn send_file_with_caption(tid: &str, path: &str, caption: &str) -> Result<(), String> {
    let res = core().send_file_with_caption(tid, path, caption).await.map(|_| ());
    if res.is_ok() {
        invalidate_thread_msg_cache(tid);
    }
    res
}

pub async fn send_file_with_options(
    tid: &str,
    path: &str,
    caption: &str,
    photo_group: Option<&PhotoGroupMeta>,
) -> Result<(), String> {
    let res = core()
        .send_file_with_options(tid, path, caption, photo_group)
        .await
        .map(|_| ());
    if res.is_ok() {
        invalidate_thread_msg_cache(tid);
    }
    res
}

/// Nhận diện tin nhắn thư mục chuẩn Zalo PC trong `params` của `share.file` (`fType == 2` hoặc
/// `fdata` chứa `"suffix": "[ZaloPC_Folder]"`) và trích tổng số tệp (`fdata.total` / `fileCount`).
fn parse_zalo_folder_meta(params: &Value) -> (bool, usize) {
    let f_type = num_of(params, "fType");
    let fdata = match params.get("fdata") {
        Some(Value::String(s)) if !s.trim().is_empty() => parse_jsonish(s),
        Some(v @ Value::Object(_)) => v.clone(),
        _ => Value::Null,
    };
    let has_suffix = str_of(&fdata, "suffix") == "[ZaloPC_Folder]";
    let is_folder = f_type == 2 || has_suffix;
    if !is_folder {
        return (false, 0);
    }
    let total = num_of(&fdata, "total")
        .max(num_of(params, "fileCount"))
        .max(0) as usize;
    (true, total)
}

/// Kiểm tra tin có phải ảnh hoặc video gom được vào cụm album (không gồm GIF/sticker/reply).
pub fn is_groupable_photo(m: &Message) -> bool {
    if !matches!(m.kind.as_str(), "chat.photo" | "chat.video.msg" | "chat.video")
        || m.sticker.is_some()
        || m.rich.is_some()
        || m.hidden
        || is_e2ee_message(m)
    {
        return false;
    }
    let Some(att) = m.attachment.as_ref() else {
        return false;
    };
    if !matches!(att.kind.as_str(), "image" | "video") {
        return false;
    }
    if crate::ui::bubbles::sticker_url_hint(att).is_some() {
        return false;
    }
    m.quote.is_none() && crate::ui::bubbles::quote_of(m).is_none()
}

/// Trích xuất `(group_layout_id, id_in_group)` từ JSON content của tin `chat.photo`.
pub fn photo_group_meta(raw: &str) -> Option<(String, usize)> {
    let t = raw.trim();
    if t.is_empty() || !t.starts_with('{') {
        return None;
    }
    let v = serde_json::from_str::<Value>(t).ok()?;
    let read_str = |obj: &Value, keys: &[&str]| -> Option<String> {
        for k in keys {
            if let Some(val) = obj.get(*k) {
                let s = match val {
                    Value::String(s) => s.trim().to_string(),
                    Value::Number(n) => n.to_string(),
                    _ => String::new(),
                };
                if !s.is_empty() && s != "0" {
                    return Some(s);
                }
            }
        }
        None
    };
    let read_idx = |obj: &Value| -> usize {
        for k in ["id_in_group", "idInGroup"] {
            if let Some(val) = obj.get(k) {
                if let Some(n) = val
                    .as_u64()
                    .or_else(|| val.as_str().and_then(|s| s.parse::<u64>().ok()))
                {
                    return n as usize;
                }
            }
        }
        0
    };
    let params = match v.get("params") {
        Some(Value::String(s)) => serde_json::from_str::<Value>(s).unwrap_or(Value::Null),
        Some(p @ Value::Object(_)) => p.clone(),
        _ => Value::Null,
    };
    let gid = read_str(&params, &["group_layout_id", "groupLayoutId"])
        .or_else(|| read_str(&v, &["group_layout_id", "groupLayoutId"]))
        .or_else(|| {
            v.get("extMsgProp")
                .and_then(|x| match x {
                    Value::String(s) => serde_json::from_str::<Value>(s).ok(),
                    other => Some(other.clone()),
                })
                .and_then(|ext| {
                    ext.pointer("/groupMediaMsg/groupLayoutId")
                        .and_then(|g| match g {
                            Value::String(s) => Some(s.trim().to_string()),
                            Value::Number(n) => Some(n.to_string()),
                            _ => None,
                        })
                })
                .filter(|s| !s.is_empty() && s != "0")
        })?;
    let idx = read_idx(&params).max(read_idx(&v));
    Some((gid, idx))
}

/// Rút chữ chú thích (caption) thực của tin ảnh/media từ `content.title` / `description` / `m.text`
/// (bỏ các nhãn giữ chỗ `[Ảnh]`, `[Hình ảnh]`, `[Video]`, `[GIF]`).
pub fn photo_caption_of(m: &Message) -> String {
    let clean = |s: &str| -> Option<String> {
        let t = s.trim();
        if t.is_empty()
            || looks_like_raw_json(t)
            || matches!(
                t,
                "[Ảnh]" | "[Hình ảnh]" | "[Video]" | "[GIF]" | "[Tin nhắn]"
            )
        {
            None
        } else {
            Some(t.to_string())
        }
    };
    if let Some(att) = m.attachment.as_ref() {
        if let Some(c) = clean(&att.detail) {
            return c;
        }
        if let Some(c) = clean(&att.title) {
            return c;
        }
    }
    if let Some(c) = clean(&m.text) {
        return c;
    }
    String::new()
}

// ---------------------------------------------------------------------------
// Đồng bộ / cuộc gọi / gọi nhóm
// ---------------------------------------------------------------------------

pub async fn sync_status() -> Result<Value, String> {
    zalo_app::sync::status(&shared().core.sync)
}

pub async fn sync_start() -> Result<Value, String> {
    zalo_app::sync::start(&shared().core).await
}

pub async fn sync_start_full() -> Result<Value, String> {
    zalo_app::sync::start_full(&shared().core).await
}

pub async fn sync_cancel() -> Result<Value, String> {
    zalo_app::sync::cancel(shared().core.as_ref())
        .await
        .map(|_| json!({"ok": true}))
}

/// Dừng khẩn cấp phiên đồng bộ đang chạy (gửi `CMD_SYNC_RELEASE` không chặn trước khi thoát app).
/// Trả `true` nếu thực sự có phiên đồng bộ vừa được giải phóng.
pub fn force_stop_sync_now() -> bool {
    zalo_app::sync::force_stop(shared().core.as_ref())
}

pub async fn call_invite(peer_uid: &str, video: bool) -> Result<Value, String> {
    zalo_app::call::invite(&shared().core, peer_uid, video).await
}

pub async fn call_accept_with_options(
    call_id: &str,
    cam_start_off: bool,
) -> Result<Value, String> {
    zalo_app::call::accept_with_options(&shared().core, call_id, cam_start_off).await
}

pub async fn call_decline(call_id: &str) -> Result<Value, String> {
    zalo_app::call::decline(&shared().core, call_id).await
}

pub async fn call_hangup(call_id: &str) -> Result<Value, String> {
    zalo_app::call::hangup(shared().core.as_ref(), call_id).await
}

pub async fn call_mute(call_id: &str, muted: bool) -> Result<Value, String> {
    zalo_app::call::mute(shared().core.as_ref(), call_id, muted).await
}

pub async fn call_speaker_off(off: bool) -> Result<Value, String> {
    zalo_app::call::set_speaker_off(&shared().core, off).await
}

pub async fn call_camera(on: bool) -> Result<Value, String> {
    zalo_app::call::set_camera(&shared().core, on).await
}

pub async fn call_set_audio_device(
    input: Option<String>,
    output: Option<String>,
) -> Result<Value, String> {
    zalo_app::call::set_audio_device(&shared().core, input, output).await
}

pub fn list_audio_devices() -> (Vec<(String, String)>, Vec<(String, String)>) {
    zalo_app::call::list_audio_devices()
}

pub fn default_audio_devices() -> (String, String) {
    zalo_app::call::default_audio_devices(&shared().core)
}

pub fn saved_audio_device_prefs() -> (String, String) {
    zalo_app::call::saved_audio_device_prefs(&shared().core)
}

pub fn saved_video_device_pref() -> String {
    zalo_app::call::saved_video_device_pref(&shared().core)
}

pub fn list_video_devices() -> Vec<(String, String, bool)> {
    zalo_app::call::list_video_devices()
}

pub fn default_video_device() -> String {
    zalo_app::call::default_video_device(&shared().core)
}

pub fn set_video_device(path: &str) {
    zalo_app::call::set_video_device(&shared().core, path);
}

pub async fn group_set_video_device(path: String) -> Result<Value, String> {
    zalo_app::call::set_video_device(&shared().core, &path);
    zalo_app::group_engine::restart_camera_if_on(&shared().core).await
}

/// Thư mục chứa ảnh dán tạm từ clipboard (`<data_dir>/paste`).
pub fn paste_dir() -> std::path::PathBuf {
    shared().core.data_dir.join("paste")
}

pub fn rich_cache_dir() -> std::path::PathBuf {
    shared().core.data_dir.join("rich-cache")
}

// ---------------------------------------------------------------------------
// Cuộc gọi nhóm
// ---------------------------------------------------------------------------

pub async fn group_start(
    conv_id: &str,
    name: &str,
    avatar: &str,
    video: bool,
    member_ids: Option<&[String]>,
) -> Result<Value, String> {
    let info = group_info(conv_id).await;
    // Đối chiếu ZWC `group.js`: `12433/12434` BẮT BUỘC nhận `userId` dạng số 18–19 chữ số (`m.uid`),
    // TUYỆT ĐỐI KHÔNG gửi `globalId` 32 ký tự chữ-số (server trả err=114 và không đổ chuông).
    let members: Vec<(String, String, String)> = info
        .members
        .iter()
        .filter(|m| !m.uid.trim().is_empty())
        .filter(|m| match member_ids {
            None => true,
            Some(ids) => {
                ids.is_empty()
                    || ids
                        .iter()
                        .any(|i| i == &m.uid || (!m.global.is_empty() && i == &m.global))
            }
        })
        .map(|m| (m.uid.trim().to_string(), m.name.clone(), m.avatar.clone()))
        .collect();
    zalo_app::group_engine::start(&shared().core, conv_id, name, avatar, video, &members).await
}

pub async fn group_accept(call_id: &str) -> Result<Value, String> {
    zalo_app::group_engine::accept(&shared().core, call_id).await
}

pub async fn group_decline(call_id: &str) -> Result<Value, String> {
    zalo_app::group_engine::decline(&shared().core, call_id).await
}

pub async fn group_hangup() -> Result<Value, String> {
    zalo_app::group_engine::hangup(&shared().core).await
}

pub async fn group_mute(muted: bool) -> Result<Value, String> {
    zalo_app::group_engine::set_muted(&shared().core, muted).await
}

pub async fn group_camera(on: bool) -> Result<Value, String> {
    zalo_app::group_engine::set_camera(&shared().core, on).await
}

pub async fn group_speaker_off(off: bool) -> Result<Value, String> {
    zalo_app::group_engine::set_speaker_off(&shared().core, off).await
}

pub async fn group_set_audio_device(
    input: Option<String>,
    output: Option<String>,
) -> Result<Value, String> {
    zalo_app::group_engine::set_audio_device(&shared().core, input, output).await
}

pub async fn group_screen_share(on: bool) -> Result<Value, String> {
    zalo_app::group_engine::set_screen_share(&shared().core, on).await
}

pub async fn call_screen_share(on: bool) -> Result<Value, String> {
    zalo_app::call_engine::set_screen_share(&shared().core, on).await
}

pub async fn group_invite_call(user_ids: &[String]) -> Result<Value, String> {
    zalo_app::group_engine::invite_members(&shared().core, user_ids).await
}

pub async fn group_rejoin(
    call_id: &str,
    group_id: &str,
    host_id: &str,
    name: &str,
    avatar: &str,
    video: bool,
) -> Result<Value, String> {
    zalo_app::group_engine::rejoin(&shared().core, call_id, group_id, host_id, name, avatar, video)
        .await
}

/// Parse một row JSON backend thành `Thread` (pure để test): ghim/mute theo
/// id trần lẫn prefix `g`/`u`, cờ nhóm/OA/cloud/derived và sĩ số nhóm persist.
fn thread_from_value(v: &Value, pin_ids: &[String], mute_ids: &[String]) -> Thread {
    let id = str_of(v, "id");
    let group = bool_of(v, "group");
    let prefix = if group { "g" } else { "u" };
    let prefixed = format!("{prefix}{id}");
    let pin_order = pin_ids
        .iter()
        .position(|p| p == &id || p == &prefixed);
    let member_avatars: Vec<String> = v
        .get("memberAvatars")
        .and_then(|x| x.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|x| x.as_str().map(str::trim))
                .filter(|s| !s.is_empty() && !s.ends_with("/default"))
                .take(4)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    Thread {
        pinned: pin_order.is_some() || bool_of(v, "pinned"),
        pin_order,
        muted: bool_of(v, "muted") || mute_ids.iter().any(|m| m == &id),
        hidden: bool_of(v, "hidden"),
        archived: bool_of(v, "archived"),
        last_mine: bool_of(v, "lastMine"),
        has_my_msg: bool_of(v, "hasMyMsg") || bool_of(v, "lastMine"),
        last_sender: str_of(v, "lastSender"),
        label_ids: Vec::new(),
        last_ts: num_of(v, "lastTs"),
        unread: num_of(v, "unread"),
        pin_protected: false,
        avatar: str_of(v, "avatar"),
        group,
        oa: bool_of(v, "oa"),
        member: num_of(v, "member"),
        cloud: bool_of(v, "cloud"),
        is_friend: bool_of(v, "isFriend"),
        member_avatars,
        derived: bool_of(v, "derived"),
        presence: str_of(v, "presence"),
        last: str_of(v, "last"),
        alias: str_of(v, "alias"),
        name: str_of(v, "name"),
        id,
        last_reaction: None,
    }
}

// ---------------------------------------------------------------------------
// Profile của mình (rail + self card)
// ---------------------------------------------------------------------------

/// Dữ liệu người dùng hiện tại, nạp từ `me-v2`. Mặc định rỗng — UI tự fallback
/// chữ cái đầu, không dùng ảnh/uid làm tên.
#[derive(Clone, PartialEq, Debug, Default)]
pub struct MeProfile {
    pub uid: String,
    pub global: String,
    pub name: String,
    pub avatar: String,
    pub full_avatar: String,
    pub status: String,
    pub cover: String,
    pub gender: i64,
    pub sdob: String,
    pub phone: String,
}

/// Map shape phẳng từ backend (`{uid,global,name,avatar,status,...}`) thành
/// `MeProfile`. Thuần để test.
pub fn me_profile_from(v: &Value) -> MeProfile {
    MeProfile {
        uid: str_of(v, "uid"),
        global: str_of(v, "global"),
        name: str_of(v, "name"),
        avatar: str_of(v, "avatar"),
        full_avatar: str_of(v, "full_avatar"),
        status: str_of(v, "status"),
        cover: str_of(v, "cover"),
        gender: num_of(v, "gender"),
        sdob: str_of(v, "sdob"),
        phone: str_of(v, "phone"),
    }
}

pub async fn own_profile() -> MeProfile {
    match core().own_profile().await {
        Ok(v) => me_profile_from(&v),
        Err(_) => MeProfile::default(),
    }
}

pub async fn update_own_profile(name: &str, gender: i64, dob: &str) -> Result<(), String> {
    core().update_own_profile(name, gender, dob).await.map(|_| ())
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct FriendItem {
    pub uid: String,
    pub name: String,
    pub zalo_name: String,
    pub avatar: String,
    pub status: String,
    pub online: bool,
    pub gender: i64,
    pub sdob: String,
    pub phone: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct FriendRequest {
    pub uid: String,
    pub name: String,
    pub avatar: String,
    pub msg: String,
    pub ts: i64,
    pub incoming: bool,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct UserProfileDetail {
    pub uid: String,
    pub name: String,
    pub zalo_name: String,
    pub avatar: String,
    pub full_avatar: String,
    pub cover: String,
    pub status: String,
    pub sdob: String,
    pub phone: String,
    pub gender: i64,
    pub is_friend: bool,
    pub online: bool,
    pub oa: bool,
}

fn flag_of(v: &Value, key: &str) -> bool {
    v.get(key).and_then(|x| x.as_bool()).unwrap_or(false)
}

fn user_profile_from(v: &Value) -> UserProfileDetail {
    UserProfileDetail {
        uid: str_of(v, "uid"),
        name: str_of(v, "name"),
        zalo_name: str_of(v, "zalo_name"),
        avatar: str_of(v, "avatar"),
        full_avatar: str_of(v, "full_avatar"),
        cover: str_of(v, "cover"),
        status: str_of(v, "status"),
        sdob: str_of(v, "sdob"),
        phone: str_of(v, "phone"),
        gender: v.get("gender").and_then(|x| x.as_i64()).unwrap_or(-1),
        is_friend: flag_of(v, "is_friend"),
        online: flag_of(v, "online"),
        oa: flag_of(v, "oa"),
    }
}

pub async fn user_profile(uid: &str) -> Result<UserProfileDetail, String> {
    core().user_profile(uid).await.map(|v| user_profile_from(&v))
}

/// Map uid -> alias; có thể chạm đĩa, gọi trong `spawn_bg`.
pub fn user_aliases() -> HashMap<String, String> {
    core().cached_aliases_for_session()
}

pub async fn friends_list() -> Result<Vec<FriendItem>, String> {
    friends_list_refresh(false).await
}

pub async fn friends_list_refresh(force: bool) -> Result<Vec<FriendItem>, String> {
    let rows = core().friends_list_refresh(force).await?;
    Ok(rows
        .into_iter()
        .map(|v| FriendItem {
            uid: str_of(&v, "uid"),
            name: str_of(&v, "name"),
            zalo_name: str_of(&v, "zalo_name"),
            avatar: str_of(&v, "avatar"),
            status: str_of(&v, "status"),
            online: flag_of(&v, "online"),
            gender: num_of(&v, "gender"),
            sdob: str_of(&v, "sdob"),
            phone: str_of(&v, "phone"),
        })
        .collect())
}

pub async fn probe_all_apis() -> Value {
    core().probe_all_apis().await
}

/// Một mục sự kiện thực tế hiển thị trong Trung tâm Thông báo (`rail_tab == 2`).
#[derive(Clone, PartialEq, Debug, Default)]
pub struct NotificationItem {
    pub id: String,
    /// `friend_req` | `friend` | `reminder` | `call` | `activity` | `unread`
    pub kind: String,
    pub thread_id: String,
    pub thread_name: String,
    pub avatar: String,
    pub title: String,
    pub body: String,
    pub ts: i64,
    pub due_ts: i64,
    pub msg_id: String,
    pub cli_id: String,
    pub missed: bool,
    pub done: bool,
    /// Khi là `friend_req`, chứa UID người gửi để thao tác Đồng ý / Từ chối ngay.
    pub action_uid: String,
}

/// Tổng hợp sự kiện thật cho màn Thông báo: lời mời kết bạn đang chờ, nhắc hẹn từ API & lịch sử,
/// cuộc gọi nhỡ/gần đây, bình chọn nhóm, bạn mới, @mention và hội thoại chưa đọc.
/// Đọc trạng thái đã xem thông báo bền vững của tài khoản hiện tại từ SQLite `settings`.
pub fn load_notif_read_state() -> (i64, std::collections::HashSet<String>) {
    let seen_ts = core()
        .db
        .setting("notifs_seen_ts")
        .and_then(|s| s.trim().parse::<i64>().ok())
        .unwrap_or(0);
    let read_ids: std::collections::HashSet<String> = core()
        .db
        .setting("notifs_read_ids")
        .and_then(|s| serde_json::from_str::<Vec<String>>(&s).ok())
        .unwrap_or_default()
        .into_iter()
        .collect();
    (seen_ts, read_ids)
}

/// Lưu bền vững mốc `notifs_seen_ts` & danh sách ID thông báo đã xem vào SQLite `settings`
/// trên luồng nền `spawn_blocking` (0ms chặn luồng UI chính GPUI).
pub fn save_notif_read_state(seen_ts: i64, read_ids: &std::collections::HashSet<String>) {
    let mut vec: Vec<String> = read_ids.iter().cloned().collect();
    vec.sort();
    if vec.len() > 240 {
        vec.drain(0..vec.len() - 240);
    }
    let json_opt = serde_json::to_string(&vec).ok();
    let expected_gen = current_session_gen();
    crate::app::tokio_rt().spawn_blocking(move || {
        if current_session_gen() != expected_gen {
            return;
        }
        core()
            .db
            .set_setting("notifs_seen_ts", &seen_ts.to_string());
        if let Some(json) = json_opt {
            core().db.set_setting("notifs_read_ids", &json);
        }
    });
}

/// Đọc danh sách hội thoại "Tìm gần đây" bền vững của tài khoản hiện tại từ SQLite `settings`.
pub fn load_recent_searches() -> Vec<String> {
    let mut out = Vec::new();
    let Some(raw) = core().db.setting("recent_searches") else {
        return out;
    };
    if let Ok(list) = serde_json::from_str::<Vec<String>>(&raw) {
        for id in list {
            let clean = id.trim();
            if !clean.is_empty() && !out.iter().any(|x| x == clean) {
                out.push(clean.to_string());
                if out.len() >= 10 {
                    break;
                }
            }
        }
    }
    out
}

static RECENT_SEARCHES_SAVE_SEQ: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// Lưu bền vững danh sách "Tìm gần đây" (tối đa 10 mục) vào SQLite `settings` trên luồng nền.
/// Dùng sequence guard đơn điệu để các thao tác xoá/cập nhật liên tiếp không ghi đè ngược thứ tự.
pub fn save_recent_searches(ids: &[String]) {
    let trimmed: Vec<String> = ids
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .take(10)
        .collect();
    let Ok(json) = serde_json::to_string(&trimmed) else {
        return;
    };
    let seq = RECENT_SEARCHES_SAVE_SEQ
        .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
        .wrapping_add(1);
    let expected_gen = current_session_gen();
    crate::app::tokio_rt().spawn_blocking(move || {
        if current_session_gen() != expected_gen
            || RECENT_SEARCHES_SAVE_SEQ.load(std::sync::atomic::Ordering::SeqCst) != seq
        {
            return;
        }
        core().db.set_setting("recent_searches", &json);
    });
}

pub async fn load_notifications(
    my_name: &str,
    threads: &[Thread],
    incoming_reqs: &[FriendRequest],
) -> Vec<NotificationItem> {
    // Chạy toàn bộ tổng hợp thông báo (API + SQLite) trên Tokio worker pool — 0ms chặn UI chính!
    let my_name = my_name.to_string();
    let threads = threads.to_vec();
    let incoming_reqs = incoming_reqs.to_vec();
    tokio::spawn(async move {
        load_notifications_inner(&my_name, &threads, &incoming_reqs).await
    })
    .await
    .unwrap_or_default()
}

async fn load_notifications_inner(
    my_name: &str,
    threads: &[Thread],
    incoming_reqs: &[FriendRequest],
) -> Vec<NotificationItem> {
    let mut out: Vec<NotificationItem> = Vec::new();
    let mut seen = std::collections::HashSet::<String>::new();

    let lookup_thread = |tid: &str| -> (String, String) {
        threads
            .iter()
            .find(|t| t.id == tid)
            .map(|t| (t.name.clone(), t.avatar.clone()))
            .unwrap_or_default()
    };

    // 1) Lời mời kết bạn đến (live API)
    for r in incoming_reqs.iter().filter(|r| r.incoming) {
        let key = format!("freq:{}", r.uid);
        if seen.insert(key.clone()) {
            out.push(NotificationItem {
                id: key,
                kind: "friend_req".into(),
                thread_id: r.uid.clone(),
                thread_name: r.name.clone(),
                avatar: r.avatar.clone(),
                title: format!("{} muốn kết bạn", r.name),
                body: if r.msg.trim().is_empty() {
                    "Gửi lời mời kết bạn đến bạn".into()
                } else {
                    r.msg.trim().to_string()
                },
                ts: r.ts,
                action_uid: r.uid.clone(),
                ..Default::default()
            });
        }
    }

    // 2) Hội thoại chưa đọc thật (ưu tiên không muted/hidden)
    for t in threads
        .iter()
        .filter(|t| t.unread > 0 && !t.muted && !t.hidden)
    {
        let key = format!("unread:{}", t.id);
        if seen.insert(key.clone()) {
            out.push(NotificationItem {
                id: key,
                kind: "unread".into(),
                thread_id: t.id.clone(),
                thread_name: t.name.clone(),
                avatar: t.avatar.clone(),
                title: format!("{} ({} tin chưa đọc)", t.name, t.unread),
                body: if t.last.trim().is_empty() {
                    "Tin nhắn mới".into()
                } else {
                    t.last.trim().to_string()
                },
                ts: t.last_ts,
                ..Default::default()
            });
        }
    }

    // 3) Nhắc hẹn thật từ Zalo API trên tối đa 3 hội thoại gần nhất (chạy SONG SONG + timeout 1.2s)
    //    đồng thời đọc song song sự kiện SQLite (`recent_activity_events`) để tab Thông báo mở tức thì.
    let rem_targets: Vec<(String, String, String)> = threads
        .iter()
        .filter(|t| !t.oa && !t.cloud && !t.hidden)
        .take(3)
        .map(|t| (t.id.clone(), t.name.clone(), t.avatar.clone()))
        .collect();
    let mut rem_set = tokio::task::JoinSet::new();
    for (tid, tname, tav) in rem_targets {
        rem_set.spawn(async move {
            let items =
                tokio::time::timeout(std::time::Duration::from_millis(1200), reminders(&tid))
                    .await
                    .unwrap_or_default();
            (tid, tname, tav, items)
        });
    }
    let my_name_owned = my_name.to_string();
    let activity_fut = tokio::task::spawn_blocking(move || {
        core().recent_activity_events(&my_name_owned, 60)
    });
    let rem_all_fut = async move {
        let mut results = Vec::new();
        while let Some(res) = rem_set.join_next().await {
            if let Ok(item) = res {
                results.push(item);
            }
        }
        results
    };
    let (rem_results, activity_res) = tokio::join!(rem_all_fut, activity_fut);

    for (tid, tname, tav, items) in rem_results {
        for r in items {
            let key = format!("rem-api:{}", r.id);
            if r.title.trim().is_empty() || !seen.insert(key.clone()) {
                continue;
            }
            // Tránh trùng nhắc hẹn cùng id với nhánh SQLite (`rem-{id}`).
            seen.insert(format!("rem:rem-{}", r.id));
            out.push(NotificationItem {
                id: key,
                kind: "reminder".into(),
                thread_id: tid.clone(),
                thread_name: tname.clone(),
                avatar: tav.clone(),
                title: r.title,
                body: if tname.is_empty() {
                    "Nhắc hẹn".into()
                } else {
                    format!("Nhắc hẹn · {tname}")
                },
                ts: r.ts,
                due_ts: r.ts,
                ..Default::default()
            });
        }
    }

    // 4) Sự kiện thật từ SQLite (nhắc hẹn, cuộc gọi nhỡ/gần đây, bình chọn nhóm, bạn mới, @mention)
    // Bỏ qua hoạt động / @mention / cuộc gọi đến từ các hội thoại đã tắt thông báo (muted/hidden).
    for ev in activity_res.unwrap_or_default() {
        let id = str_of(&ev, "id");
        let kind = str_of(&ev, "kind");
        let dedup = if kind == "reminder" {
            format!("rem:{id}")
        } else {
            id.clone()
        };
        if id.is_empty() || !seen.insert(dedup) {
            continue;
        }
        let tid = str_of(&ev, "thread_id");
        let suppressed = threads
            .iter()
            .find(|t| t.id == tid)
            .map(|t| t.hidden || (t.muted && kind != "reminder"))
            .unwrap_or_else(|| kind != "reminder" && is_thread_muted_in_db(&tid));
        if suppressed {
            continue;
        }
        let (tname, tav) = lookup_thread(&tid);
        let sender = str_of(&ev, "sender");
        let display_who = if !tname.is_empty() { tname } else { sender };
        out.push(NotificationItem {
            id,
            kind,
            thread_id: tid,
            thread_name: display_who,
            avatar: tav,
            title: str_of(&ev, "title"),
            body: str_of(&ev, "body"),
            ts: num_of(&ev, "ts"),
            due_ts: num_of(&ev, "due_ts"),
            msg_id: str_of(&ev, "msg_id"),
            cli_id: str_of(&ev, "cli_id"),
            missed: flag_of(&ev, "missed"),
            done: flag_of(&ev, "done"),
            action_uid: String::new(),
        });
    }

    // Lời mời kết bạn đang chờ lên đầu, sau đó sắp xếp giảm dần theo thời gian thực.
    out.sort_by(|a, b| {
        let pa = if a.kind == "friend_req" { 0 } else if a.missed { 1 } else { 2 };
        let pb = if b.kind == "friend_req" { 0 } else if b.missed { 1 } else { 2 };
        pa.cmp(&pb).then_with(|| b.ts.cmp(&a.ts))
    });
    out.truncate(80);
    out
}

pub async fn friend_requests_incoming() -> Result<Vec<FriendRequest>, String> {
    let rows = core().friend_requests_incoming().await?;
    Ok(rows
        .into_iter()
        .map(|v| FriendRequest {
            uid: str_of(&v, "uid"),
            name: str_of(&v, "name"),
            avatar: str_of(&v, "avatar"),
            msg: str_of(&v, "msg"),
            ts: num_of(&v, "ts"),
            incoming: flag_of(&v, "incoming"),
        })
        .collect())
}

pub async fn friend_requests_sent() -> Result<Vec<FriendRequest>, String> {
    let rows = core().friend_requests_sent().await?;
    Ok(rows
        .into_iter()
        .map(|v| FriendRequest {
            uid: str_of(&v, "uid"),
            name: str_of(&v, "name"),
            avatar: str_of(&v, "avatar"),
            msg: str_of(&v, "msg"),
            ts: num_of(&v, "ts"),
            incoming: false,
        })
        .collect())
}

pub async fn find_user_by_phone(phone: &str) -> Result<UserProfileDetail, String> {
    core()
        .find_user_by_phone(phone)
        .await
        .map(|v| user_profile_from(&v))
}

pub async fn send_friend_request(to_uid: &str, msg: &str) -> Result<(), String> {
    core().send_friend_request(to_uid, msg).await.map(|_| ())
}

pub async fn accept_friend(fid: &str) -> Result<(), String> {
    core().accept_friend_request(fid).await.map(|_| ())
}

pub async fn reject_friend(fid: &str) -> Result<(), String> {
    core().reject_friend_request(fid).await.map(|_| ())
}

pub async fn undo_friend_request(fid: &str) -> Result<(), String> {
    core().undo_friend_request(fid).await.map(|_| ())
}

pub async fn remove_friend(fid: &str) -> Result<(), String> {
    core().remove_friend(fid).await.map(|_| ())
}

pub async fn set_block_friend(fid: &str, block: bool) -> Result<(), String> {
    core().set_block_friend(fid, block).await.map(|_| ())
}

pub async fn set_block_feed(fid: &str, block: bool) -> Result<(), String> {
    core().set_block_feed(fid, block).await.map(|_| ())
}

pub async fn related_groups(fid: &str) -> Result<Vec<String>, String> {
    core().related_groups(fid).await
}

pub async fn create_group(name: &str, members: &[String]) -> Result<String, String> {
    let raw = core().create_group(name, members).await?;
    let gid = raw
        .pointer("/data/groupId")
        .or_else(|| raw.get("groupId"))
        .and_then(|x| {
            x.as_str()
                .map(str::to_string)
                .or_else(|| x.as_i64().map(|n| n.to_string()))
        })
        .unwrap_or_default();
    Ok(gid)
}

pub async fn group_invite_members(gid: &str, members: &[String]) -> Result<(), String> {
    core().group_invite_members(gid, members).await.map(|_| ())
}

pub async fn group_remove_members(gid: &str, members: &[String]) -> Result<(), String> {
    core().group_remove_members(gid, members).await.map(|_| ())
}

pub async fn group_leave(gid: &str, silent: bool) -> Result<(), String> {
    core().group_leave(gid, silent).await.map(|_| ())
}

pub async fn group_disperse(gid: &str) -> Result<(), String> {
    core().group_disperse(gid).await.map(|_| ())
}

pub async fn group_link(gid: &str, action: &str) -> Result<String, String> {
    core().group_link(gid, action).await
}

pub async fn update_group_settings(gid: &str, settings: &GroupSettings) -> Result<(), String> {
    core()
        .update_group_settings(gid, &settings.to_patch_value())
        .await
        .map(|_| ())
}

pub async fn set_group_link_enabled(gid: &str, enabled: bool) -> Result<(), String> {
    core()
        .update_group_settings(gid, &json!({ "enableLink": enabled }))
        .await
        .map(|_| ())
}

/// Cắt vuông 480×480 JPEG và tải ảnh đại diện nhóm lên Zalo (`/api/group/upavatar`).
pub async fn upload_group_avatar(gid: &str, path: &str) -> Result<String, String> {
    let p = std::path::PathBuf::from(path);
    let (jpeg, w, _) = tokio::task::spawn_blocking(move || {
        zalo_app::AppCore::crop_avatar_jpeg(&p, 1.0, 0.0, 0.0)
    })
    .await
    .map_err(|e| e.to_string())??;
    core().upload_group_avatar(gid, jpeg, w.clamp(120, 480)).await
}

// ---------------------------------------------------------------------------
// Panel thông tin
// ---------------------------------------------------------------------------

pub async fn media(tid: &str) -> Media {
    let Ok(v) = core().thread_media(tid).await else {
        return Media::default();
    };
    let photos = arr_of(&v, "photos")
        .iter()
        .map(|p| MediaPhoto {
            url: str_of(p, "url"),
            thumb: str_of(p, "thumb"),
            href: str_of(p, "href"),
            kind: str_of(p, "type"),
            ts: num_of(p, "ts"),
            msg_id: str_of(p, "msg_id"),
            cli_id: str_of(p, "cli_id"),
        })
        .collect();
    let files = arr_of(&v, "files")
        .iter()
        .map(|f| MediaFile {
            title: str_of(f, "title"),
            href: str_of(f, "href"),
            size: num_of(f, "size"),
            description: str_of(f, "description"),
            ts: num_of(f, "ts"),
            ext: str_of(f, "ext"),
            synced: bool_of(f, "synced"),
            local_path: str_of(f, "local_path"),
            msg_id: str_of(f, "msg_id"),
            cli_id: str_of(f, "cli_id"),
        })
        .collect();
    let links = arr_of(&v, "links")
        .iter()
        .map(|l| MediaLink {
            url: str_of(l, "url"),
            title: str_of(l, "title"),
            host: str_of(l, "host"),
            thumb: str_of(l, "thumb"),
            ts: num_of(l, "ts"),
            msg_id: str_of(l, "msg_id"),
            cli_id: str_of(l, "cli_id"),
        })
        .collect();
    let media = Media { photos, files, links };
    if let Ok(mut map) = thread_media_cache().lock() {
        if map.len() >= 12 && !map.contains_key(tid) {
            map.clear();
        }
        map.insert(tid.to_string(), media.clone());
    }
    media
}

pub async fn get_auto_delete_ttl(tid: &str) -> i64 {
    core()
        .get_auto_delete_convers()
        .await
        .ok()
        .and_then(|m| m.get(tid).copied())
        .unwrap_or(0)
}

pub async fn set_auto_delete_ttl(tid: &str, ttl_ms: i64) -> Result<(), String> {
    core()
        .update_auto_delete_convers(tid, ttl_ms)
        .await
        .map(|_| ())
}

pub async fn group_info(tid: &str) -> GroupInfo {
    let tid = tid.to_string();
    tokio::spawn(async move {
        let Ok(v) = core().group_info(&tid).await else {
            return GroupInfo::default();
        };
        let mut seen_uids = std::collections::HashSet::new();
        let members: Vec<GroupMember> = arr_of(&v, "members")
            .iter()
            .filter_map(|m| {
                let uid = str_of(m, "uid").trim().to_string();
                if uid.is_empty() || uid == "0" || !seen_uids.insert(uid.clone()) {
                    return None;
                }
                let mut name = str_of(m, "name").trim().to_string();
                let mut avatar = str_of(m, "avatar").trim().to_string();
                let global = str_of(m, "global").trim().to_string();
                if looks_unresolved_uid_name(&name, &uid) || avatar.is_empty() {
                    if let Some(mini) = cached_user_mini(&uid)
                        .or_else(|| (!global.is_empty()).then(|| cached_user_mini(&global)).flatten())
                    {
                        if looks_unresolved_uid_name(&name, &uid) && !mini.name.is_empty() {
                            name = mini.name;
                        }
                        if avatar.is_empty() && !mini.avatar.is_empty() {
                            avatar = mini.avatar;
                        }
                    }
                }
                if name.is_empty() {
                    name = uid.clone();
                }
                let gm = GroupMember {
                    uid,
                    name,
                    avatar,
                    global,
                    admin: m.get("admin").and_then(|x| x.as_bool()).unwrap_or(false),
                };
                seed_user_mini(&gm.uid, &gm.global, &gm.name, &gm.avatar);
                Some(gm)
            })
            .collect();
        let creator_id = {
            let c = str_of(&v, "creator_id");
            if !c.is_empty() { c } else { str_of(&v, "creator") }
        };
        let admin_ids: Vec<String> = v
            .get("admin_ids")
            .or_else(|| v.get("admins"))
            .and_then(|x| x.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|x| {
                        x.as_str()
                            .map(str::to_string)
                            .or_else(|| x.as_i64().map(|n| n.to_string()))
                    })
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        let member_avatars: Vec<String> = v
            .get("member_avatars")
            .and_then(|x| x.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|x| x.as_str().map(str::trim))
                    .filter(|s| !s.is_empty() && !s.ends_with("/default"))
                    .take(4)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_else(|| {
                members
                    .iter()
                    .map(|m| m.avatar.trim())
                    .filter(|s| !s.is_empty() && !s.ends_with("/default"))
                    .take(4)
                    .map(str::to_string)
                    .collect()
            });
        let s = v.get("setting").unwrap_or(&Value::Null);
        let settings = GroupSettings {
            block_name: bool_of(s, "blockName"),
            sign_admin_msg: bool_of(s, "signAdminMsg"),
            set_topic_only: bool_of(s, "setTopicOnly"),
            enable_msg_history: bool_of(s, "enableMsgHistory"),
            lock_create_post: bool_of(s, "lockCreatePost"),
            lock_create_poll: bool_of(s, "lockCreatePoll"),
            lock_send_msg: bool_of(s, "lockSendMsg"),
            join_appr: bool_of(s, "joinAppr"),
            add_member_only: bool_of(s, "addMemberOnly"),
            enable_link: bool_of(s, "enableLink"),
        };
        GroupInfo {
            id: str_of(&v, "id"),
            name: str_of(&v, "name"),
            desc: str_of(&v, "desc"),
            avatar: str_of(&v, "avatar"),
            total: num_of(&v, "total"),
            creator_id,
            admin_ids,
            member_avatars,
            settings,
            members,
        }
    })
    .await
    .unwrap_or_default()
}

pub async fn rename_group(tid: &str, name: &str) -> Result<Value, String> {
    core().rename_group(tid, name).await
}

pub async fn update_group_info(
    tid: &str,
    name: &str,
    desc: Option<&str>,
) -> Result<Value, String> {
    core().update_group_info(tid, name, desc).await
}

pub async fn pinned(tid: &str) -> Vec<PinnedItem> {
    let tid = tid.to_string();
    tokio::spawn(async move {
        let Ok(v) = core().get_pinned(&tid).await else {
            return Vec::new();
        };
        arr_of(&v, "items")
            .iter()
            .map(|p| PinnedItem {
                id: {
                    let id = num_or_str_str(p.get("topicId"));
                    if id.is_empty() {
                        num_or_str_str(p.get("id"))
                    } else {
                        id
                    }
                },
                msg_id: num_or_str_str(p.get("msgId")),
                cli_id: num_or_str_str(p.get("cliMsgId")),
                title: str_of(p, "title"),
                sender: str_of(p, "senderName"),
                ts: num_of(p, "ts"),
            })
            .filter(|p| !p.title.is_empty() || !p.id.is_empty())
            .collect()
    })
    .await
    .unwrap_or_default()
}

pub async fn unpin(tid: &str, topic_id: &str) -> Result<(), String> {
    core()
        .unpin_message(tid, topic_id, 2)
        .await
        .map(|_| ())
}

#[derive(Clone, PartialEq, Debug, Default)]
pub struct TodoItem {
    pub id: String,
    pub content: String,
    pub done: bool,
    pub due_ms: i64,
    pub created_ms: i64,
}

pub async fn todo_list() -> Result<Vec<TodoItem>, String> {
    let v = core().todo_list().await?;
    let arr = v
        .as_array()
        .cloned()
        .or_else(|| v.get("items").and_then(|x| x.as_array()).cloned())
        .or_else(|| v.get("tasks").and_then(|x| x.as_array()).cloned())
        .or_else(|| v.get("data").and_then(|x| x.as_array()).cloned())
        .unwrap_or_default();
    Ok(arr
        .iter()
        .filter_map(|it| {
            let id = num_or_str_str(it.get("id").or_else(|| it.get("taskId")));
            let content = str_of(it, "content")
                .non_empty()
                .or_else(|| str_of(it, "title").non_empty())
                .unwrap_or_default();
            if id.is_empty() && content.is_empty() {
                return None;
            }
            let status = num_of(it, "status");
            Some(TodoItem {
                id,
                content,
                done: status == 2 || bool_of(it, "done"),
                due_ms: num_of(it, "dueDate"),
                created_ms: num_of(it, "createdTime").max(num_of(it, "createTime")),
            })
        })
        .collect())
}

pub async fn todo_create(content: &str, assignees: &[String], due_ms: i64, tid: Option<&str>) -> Result<(), String> {
    core()
        .todo_create(content, assignees, due_ms, tid)
        .await
        .map(|_| ())
}

pub async fn todo_set_done(id: &str, done: bool) -> Result<(), String> {
    core().todo_update_status(id, done).await.map(|_| ())
}

pub async fn todo_delete(id: &str) -> Result<(), String> {
    core().todo_delete(id).await.map(|_| ())
}

pub async fn reminders(tid: &str) -> Vec<Reminder> {
    let Ok(v) = core().reminder_list(tid).await else {
        return Vec::new();
    };
    let list = v
        .get("data")
        .map(|d| {
            if let Some(a) = d.as_array() {
                a.clone()
            } else {
                d.get("items")
                    .or_else(|| d.get("reminders"))
                    .or_else(|| d.get("data"))
                    .and_then(|x| x.as_array())
                    .cloned()
                    .unwrap_or_default()
            }
        })
        .unwrap_or_default();
    list.iter()
        .map(|r| {
            let params = match r.get("params") {
                Some(Value::String(s)) => parse_jsonish(s),
                Some(v @ Value::Object(_)) => v.clone(),
                _ => Value::Null,
            };
            let title = {
                let t = str_of(&params, "title");
                if t.is_empty() {
                    let t2 = str_of(r, "title");
                    if t2.is_empty() {
                        str_of(r, "description")
                    } else {
                        t2
                    }
                } else {
                    t
                }
            };
            Reminder {
                id: {
                    let id = num_or_str_str(r.get("reminderId"));
                    if id.is_empty() {
                        let id = num_or_str_str(r.get("topicId"));
                        if id.is_empty() {
                            num_or_str_str(r.get("id"))
                        } else {
                            id
                        }
                    } else {
                        id
                    }
                },
                title,
                emoji: {
                    let e = str_of(r, "emoji");
                    if e.is_empty() {
                        "⏰".into()
                    } else {
                        e
                    }
                },
                ts: {
                    let t = num_of(r, "startTime");
                    if t > 0 {
                        t
                    } else {
                        num_of(r, "createTime")
                    }
                },
            }
        })
        .filter(|r| !r.id.is_empty() || !r.title.is_empty())
        .collect()
}

#[allow(dead_code)]
pub async fn reminder_create(tid: &str, title: &str) -> Result<(), String> {
    reminder_create_at(tid, title, 0).await
}

pub async fn reminder_create_at(tid: &str, title: &str, start_ms: i64) -> Result<(), String> {
    core()
        .reminder_create(tid, title, start_ms, "⏰")
        .await
        .map(|_| ())
}

pub async fn reminder_remove(tid: &str, rid: &str) -> Result<(), String> {
    core().reminder_remove(tid, rid).await.map(|_| ())
}

// ---------------------------------------------------------------------------
// Sticker
// ---------------------------------------------------------------------------

pub async fn search_stickers(keyword: &str) -> Result<Vec<StickerHit>, String> {
    let v = core().search_stickers(keyword).await?;
    Ok(arr_of(&v, "stickers")
        .iter()
        .filter_map(|s| {
            let id = s.get("id")?.as_i64()?;
            let cat = s.get("catId")?.as_i64()?;
            let raw_u = sanitize_pack_url(&str_of(s, "url"));
            let url = if raw_u.is_empty() {
                sticker_url(id, 130)
            } else {
                raw_u
            };
            Some(StickerHit {
                id,
                cat_id: cat,
                kind: s.get("type").and_then(|x| x.as_i64()).unwrap_or(7),
                url,
            })
        })
        .take(30)
        .collect())
}

fn sticker_hits_from_val(v: &Value, cap: usize) -> Vec<StickerHit> {
    arr_of(v, "stickers")
        .iter()
        .filter_map(|s| {
            let id = num_of(s, "id");
            if id <= 0 {
                return None;
            }
            let cat = num_of(s, "catId").max(num_of(s, "cateId"));
            let kind = num_of(s, "type");
            Some(StickerHit {
                id,
                cat_id: cat,
                kind: if kind > 0 { kind } else { 7 },
                url: sanitize_pack_url(&str_of(s, "url")),
            })
        })
        .take(cap)
        .collect()
}

pub async fn pack_stickers(cat_id: i64) -> Result<Vec<StickerHit>, String> {
    let v = core().get_pack_stickers(cat_id).await?;
    Ok(sticker_hits_from_val(&v, 60))
}

fn hello_sticker_cache() -> &'static Mutex<Option<Vec<StickerHit>>> {
    static HELLO_CACHE: OnceLock<Mutex<Option<Vec<StickerHit>>>> = OnceLock::new();
    HELLO_CACHE.get_or_init(|| Mutex::new(None))
}

/// Sticker chào mừng gợi ý (`11751 suggestion` + `"xin chào"` / `"hello"`), cache RAM 1 lần/phiên.
pub async fn greeting_stickers() -> Vec<StickerHit> {
    let slot = hello_sticker_cache();
    if let Ok(g) = slot.lock() {
        if let Some(list) = g.as_ref() {
            if !list.is_empty() {
                return list.clone();
            }
        }
    }
    let list = match core().get_sticker_hello().await {
        Ok(v) => sticker_hits_from_val(&v, 24),
        Err(_) => Vec::new(),
    };
    if !list.is_empty() {
        if let Ok(mut g) = slot.lock() {
            *g = Some(list.clone());
        }
    }
    list
}

#[derive(Clone, PartialEq, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct StickerPack {
    #[serde(default)]
    pub id: i64,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub icon: String,
    /// Ảnh bìa lớn (`thumbImg`) phân biệt rõ từng bộ — tránh `iconUrl` trùng `ami3_icon.png`.
    #[serde(default)]
    pub cover: String,
    /// Giá bộ (0 = miễn phí) để tách "Miễn phí"/"Trả phí" trong kho.
    #[serde(default)]
    pub price: i64,
    /// Tổng số sticker bộ khai báo trong kho.
    #[serde(default)]
    pub total: i64,
}

impl StickerPack {
    /// Ảnh preview tốt nhất của bộ: ưu tiên `cover` (nếu có), tránh `icon` dùng chung `ami3_icon.png`/`icon.png`.
    pub fn preview_img(&self) -> &str {
        if !self.cover.is_empty() {
            return &self.cover;
        }
        if !self.icon.is_empty()
            && !self.icon.ends_with("/ami3_icon.png")
            && !self.icon.ends_with("/icon.png")
        {
            return &self.icon;
        }
        if !self.icon.is_empty() {
            &self.icon
        } else {
            ""
        }
    }
}

#[derive(Clone, PartialEq, Debug, Default)]
pub struct GifItem {
    pub id: String,
    pub url: String,
    pub preview: String,
    pub width: i64,
    pub height: i64,
    pub title: String,
}

/// Một sticker gần đây: đủ id + bộ + loại để gửi lại mà không cần tra cứu.
/// `kind` (serde default cho file cũ) giữ nguyên `type` gốc — sticker động
/// (frames > 1) gửi sai type sẽ rớt ở server.
#[derive(Clone, PartialEq, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct RecentSticker {
    pub id: i64,
    #[serde(default)]
    pub cat_id: i64,
    #[serde(default)]
    pub kind: i64,
}

/// File `zalux-packs.json` v2: bộ đã lưu + sticker gần đây.
/// Bản cũ là mảng `Vec<StickerPack>` — `packs_file_from_json` đọc được cả hai.
#[derive(Clone, PartialEq, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct PacksFile {
    #[serde(default)]
    pub packs: Vec<StickerPack>,
    #[serde(default)]
    pub recent: Vec<RecentSticker>,
}

/// Parse nội dung `zalux-packs.json`: chấp nhận mảng cũ (chỉ packs) hoặc
/// object v2 (`{packs, recent}`). Trả `None` khi file rỗng/hỏng hoàn toàn.
pub fn packs_file_from_json(txt: &str) -> Option<PacksFile> {
    let v = serde_json::from_str::<Value>(txt).ok()?;
    match v {
        Value::Array(_) => {
            let packs = serde_json::from_value::<Vec<StickerPack>>(v).ok()?;
            Some(PacksFile {
                packs: valid_packs(packs),
                recent: Vec::new(),
            })
        }
        Value::Object(_) => {
            let f = serde_json::from_value::<PacksFile>(v).ok()?;
            Some(PacksFile {
                packs: valid_packs(f.packs),
                recent: f.recent.into_iter().filter(|r| r.id > 0).collect(),
            })
        }
        _ => None,
    }
}

/// Chuẩn hoá danh sách bộ: id > 0, không trùng, giữ thứ tự.
fn valid_packs(packs: Vec<StickerPack>) -> Vec<StickerPack> {
    let mut out: Vec<StickerPack> = Vec::new();
    for p in packs {
        if p.id <= 0 || out.iter().any(|x| x.id == p.id) {
            continue;
        }
        out.push(p);
    }
    out
}

fn packs_file() -> Option<std::path::PathBuf> {
    if let Some(st) = SHARED.get() {
        let dir = st.core.account_data_dir();
        return Some(dir.join("zalux-packs.json"));
    }
    zalo_app::default_data_dir()
        .ok()
        .map(|d| d.join("zalux-packs.json"))
}

fn read_packs_file() -> PacksFile {
    let Some(path) = packs_file() else {
        return PacksFile::default();
    };
    let Ok(txt) = std::fs::read_to_string(path) else {
        return PacksFile::default();
    };
    packs_file_from_json(&txt).unwrap_or_default()
}

fn write_packs_file(f: &PacksFile) -> Result<(), String> {
    let path = packs_file().ok_or_else(|| "không xác định được thư mục dữ liệu".to_string())?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    let txt = serde_json::to_string_pretty(f).map_err(|e| e.to_string())?;
    std::fs::write(path, txt).map_err(|e| e.to_string())
}

/// Các bộ sticker người dùng đã lưu cục bộ trên thiết bị.
pub fn saved_packs() -> Vec<StickerPack> {
    read_packs_file().packs
}

/// Sticker gần đây (đã dùng trong panel).
pub fn recent_stickers() -> Vec<RecentSticker> {
    read_packs_file().recent
}

/// Bật/tắt "đã lưu" cho 1 bộ trong danh sách; không tạo bản trùng.
/// Trả `(danh sách mới, true nếu vừa thêm)`.
pub fn toggle_pack_in_list(list: Vec<StickerPack>, pack: &StickerPack) -> (Vec<StickerPack>, bool) {
    let existed = list.iter().any(|p| p.id == pack.id);
    let mut out = list;
    if existed {
        out.retain(|p| p.id != pack.id);
    } else {
        out.insert(0, pack.clone());
    }
    (out, !existed)
}

/// Ghi nhận sticker vừa dùng vào "Gần đây": dedupe theo id, mới nhất lên
/// đầu, tối đa 24 mục như bản Zalo; giữ kèm `type` gốc để gửi lại đúng loại.
pub fn note_recent_in_list(
    list: Vec<RecentSticker>,
    id: i64,
    cat_id: i64,
    kind: i64,
) -> Vec<RecentSticker> {
    if id <= 0 {
        return list;
    }
    let mut out: Vec<RecentSticker> = list
        .into_iter()
        .filter(|r| r.id != id)
        .take(RECENT_MAX - 1)
        .collect();
    out.insert(0, RecentSticker { id, cat_id, kind });
    out
}

const RECENT_MAX: usize = 24;

pub fn save_pack(pack: &StickerPack) -> Result<(), String> {
    let mut f = read_packs_file();
    let (packs, _) = toggle_pack_in_list(f.packs, pack);
    f.packs = packs;
    write_packs_file(&f)
}

pub fn unsave_pack(id: i64) -> Result<(), String> {
    let mut f = read_packs_file();
    f.packs.retain(|p| p.id != id);
    write_packs_file(&f)
}

/// Lưu nguyên danh sách bộ sticker đã sắp xếp vào bộ nhớ cục bộ.
pub fn reorder_saved_packs(ordered: &[StickerPack]) -> Result<(), String> {
    let mut f = read_packs_file();
    f.packs = ordered.to_vec();
    write_packs_file(&f)
}

/// Ghi nhận sticker vừa dùng/nhận vào "Gần đây" (persist cùng packs file).
pub fn note_recent(id: i64, cat_id: i64, kind: i64) -> Vec<RecentSticker> {
    let mut f = read_packs_file();
    f.recent = note_recent_in_list(f.recent, id, cat_id, kind);
    let _ = write_packs_file(&f);
    f.recent
}

/// Tên dự phòng do bộ lưu khi kho chưa nạp xong (meta placeholder):
/// tên rỗng hoặc đúng dạng `Bộ {id}` sinh ra từ lần merge trước.
fn is_placeholder_name(id: i64, name: &str) -> bool {
    let t = name.trim();
    t.is_empty() || t == format!("Bộ {id}")
}

/// Gộp các bộ đã tải: lưu cục bộ trước, rồi bộ sở hữu trên server.
/// Không trùng id, đếm mỗi bộ đúng 1 lần; bộ owned thiếu meta mượn từ kho,
/// cuối cùng fallback tên `Bộ {id}`.
///
/// Meta của bộ **đã lưu** thiếu/placeholder được BỔ SUNG từ kho — bộ lưu lúc
/// kho chưa tải không bị kẹt tên "Bộ {id}" và icon trống vĩnh viễn (bug
/// "tải nhầm bộ": ô đã tải hiển thị sai tên/ảnh của bộ vừa chọn).
fn sanitize_pack_url(raw: &str) -> String {
    let s = raw.trim();
    if s.is_empty() {
        return String::new();
    }
    let https = if let Some(rest) = s.strip_prefix("http://") {
        format!("https://{rest}")
    } else {
        s.to_string()
    };
    https.replace(' ', "%20")
}

fn is_internal_test_pack(name: &str) -> bool {
    let lo = name.trim().to_lowercase();
    lo.contains("kwd_test") || lo.contains("testupload") || lo.contains("test 3 fss") || lo == "test"
}

pub fn merge_packs(
    saved: &[StickerPack],
    owned: &[i64],
    store: &[StickerPack],
) -> Vec<StickerPack> {
    let mut out: Vec<StickerPack> = Vec::new();
    for p in saved {
        if p.id <= 0 || out.iter().any(|x| x.id == p.id) {
            continue;
        }
        let mut p = p.clone();
        p.icon = sanitize_pack_url(&p.icon);
        p.cover = sanitize_pack_url(&p.cover);
        if let Some(m) = store.iter().find(|s| s.id == p.id) {
            if (is_placeholder_name(p.id, &p.name) || p.name.trim().is_empty())
                && !m.name.trim().is_empty()
            {
                p.name = m.name.clone();
            }
            if p.cover.is_empty() && !m.cover.is_empty() {
                p.cover = m.cover.clone();
            }
            if p.icon.is_empty()
                || p.icon.ends_with("/ami3_icon.png")
                || p.icon.ends_with("/icon.png")
            {
                if !m.cover.is_empty() {
                    p.cover = m.cover.clone();
                }
                if !m.icon.is_empty() {
                    p.icon = m.icon.clone();
                }
            }
            if p.total <= 0 {
                p.total = m.total;
            }
        }
        out.push(p);
    }
    for id in owned {
        if *id <= 0 || out.iter().any(|x| x.id == *id) {
            continue;
        }
        let meta = store.iter().find(|p| p.id == *id);
        out.push(StickerPack {
            id: *id,
            name: meta.map(|p| p.name.clone()).unwrap_or_default(),
            icon: meta.map(|p| p.icon.clone()).unwrap_or_default(),
            cover: meta.map(|p| p.cover.clone()).unwrap_or_default(),
            price: meta.map(|p| p.price).unwrap_or(0),
            total: meta.map(|p| p.total).unwrap_or(0),
        });
    }
    out.into_iter()
        .map(|p| {
            if p.name.trim().is_empty() {
                StickerPack {
                    name: format!("Bộ {}", p.id),
                    ..p
                }
            } else {
                p
            }
        })
        .collect()
}

/// Bộ sticker của tài khoản (catId).
pub async fn my_sticker_packs() -> Vec<i64> {
    let Ok(v) = core().my_sticker_packs().await else {
        return Vec::new();
    };
    arr_of(&v, "catIds")
        .iter()
        .filter_map(|x| x.as_i64())
        .collect()
}

/// Chi tiết 1 bộ sticker chưa có trong catalog phổ biến (chữa tên `"Bộ {id}"` & cover rỗng).
pub async fn sticker_pack_detail(cat_id: i64) -> Option<StickerPack> {
    let v = core().sticker_pack_detail(cat_id).await.ok()?;
    let obj = v.get("cate").or_else(|| v.get("category")).unwrap_or(&v);
    let name = str_of(obj, "name").trim().to_string();
    let cover = sanitize_pack_url(&str_of(obj, "thumbImg"));
    let icon = sanitize_pack_url(&str_of(obj, "iconUrl"));
    if name.is_empty() && cover.is_empty() && icon.is_empty() {
        return None;
    }
    Some(StickerPack {
        id: cat_id,
        name: if name.is_empty() { format!("Bộ {cat_id}") } else { name },
        icon,
        cover,
        price: num_of(obj, "price"),
        total: num_of(obj, "totalImage"),
    })
}

pub async fn sync_personalized_pack(cat_id: i64, add: bool) -> Result<(), String> {
    core()
        .update_personalized_stickers(cat_id, add)
        .await
        .map(|_| ())
}

pub async fn sync_personalized_order(cat_ids: Vec<i64>) -> Result<(), String> {
    core()
        .set_personalized_stickers_order(&cat_ids)
        .await
        .map(|_| ())
}

/// Kho sticker (có cache 1 ngày trong data dir). Giữ nguyên thứ tự kho Zalo;
/// encode dấu cách URL, ưu tiên `thumbImg` (`cover`), bỏ các bộ test nội bộ Zalo.
pub async fn sticker_store() -> Vec<StickerPack> {
    let Ok(v) = core().sticker_store().await else {
        return Vec::new();
    };
    arr_of(&v, "packs")
        .iter()
        .filter_map(|p| {
            let id = num_of(p, "id");
            if id <= 0 {
                return None;
            }
            let name = str_of(p, "name").trim().to_string();
            if is_internal_test_pack(&name) {
                return None;
            }
            let cover = sanitize_pack_url(&str_of(p, "cover"));
            let icon = sanitize_pack_url(&str_of(p, "icon"));
            Some(StickerPack {
                id,
                name: if name.is_empty() { format!("Bộ {id}") } else { name },
                icon: if icon.is_empty() { cover.clone() } else { icon },
                cover,
                price: num_of(p, "price"),
                total: num_of(p, "total"),
            })
        })
        .collect()
}

trait StrNonEmpty {
    fn non_empty(self) -> Option<String>;
}
impl StrNonEmpty for String {
    fn non_empty(self) -> Option<String> {
        let t = self.trim();
        if t.is_empty() { None } else { Some(t.to_string()) }
    }
}

fn parse_gif_items(v: &Value) -> Vec<GifItem> {
    let list = v
        .as_array()
        .cloned()
        .or_else(|| v.get("data_list").and_then(|x| x.as_array()).cloned())
        .or_else(|| v.pointer("/data/data_list").and_then(|x| x.as_array()).cloned())
        .or_else(|| v.get("items").and_then(|x| x.as_array()).cloned())
        .or_else(|| v.get("gifs").and_then(|x| x.as_array()).cloned())
        .or_else(|| v.get("data").and_then(|x| x.as_array()).cloned())
        .or_else(|| v.pointer("/data/items").and_then(|x| x.as_array()).cloned())
        .unwrap_or_default();
    let mut out = Vec::new();
    for (idx, it) in list.iter().enumerate() {
        let url = str_of(it, "gifUrl")
            .non_empty()
            .or_else(|| str_of(it, "gif_url").non_empty())
            .or_else(|| str_of(it, "url").non_empty())
            .or_else(|| str_of(it, "href").non_empty())
            .or_else(|| {
                it.pointer("/original/url")
                    .or_else(|| it.pointer("/hd/url"))
                    .or_else(|| it.pointer("/normal/url"))
                    .or_else(|| it.pointer("/images/original/url"))
                    .or_else(|| it.pointer("/images/fixed_width/url"))
                    .or_else(|| it.pointer("/images/downsized/url"))
                    .or_else(|| it.pointer("/media_formats/gif/url"))
                    .and_then(|x| x.as_str())
                    .map(String::from)
            })
            .unwrap_or_default();
        let preview = str_of(it, "thumbUrl")
            .non_empty()
            .or_else(|| str_of(it, "thumb_url").non_empty())
            .or_else(|| str_of(it, "preview_url").non_empty())
            .or_else(|| str_of(it, "thumb").non_empty())
            .or_else(|| str_of(it, "preview").non_empty())
            .or_else(|| {
                it.pointer("/normal/url")
                    .or_else(|| it.pointer("/small/url"))
                    .or_else(|| it.pointer("/preview/url"))
                    .or_else(|| it.pointer("/original/url"))
                    .or_else(|| it.pointer("/images/fixed_width_small/url"))
                    .or_else(|| it.pointer("/images/fixed_height_small/url"))
                    .or_else(|| it.pointer("/images/fixed_width/url"))
                    .or_else(|| it.pointer("/media_formats/tinygif/url"))
                    .and_then(|x| x.as_str())
                    .map(String::from)
            })
            .unwrap_or_else(|| url.clone());
        let url = sanitize_pack_url(&url);
        let preview = sanitize_pack_url(&preview);
        if url.is_empty() {
            continue;
        }
        let id = str_of(it, "id")
            .non_empty()
            .unwrap_or_else(|| format!("gif-{idx}"));
        let width = num_of(it, "width")
            .max(it.pointer("/original/width").and_then(|x| x.as_i64()).unwrap_or(0))
            .max(it.pointer("/normal/width").and_then(|x| x.as_i64()).unwrap_or(0))
            .max(
                it.pointer("/images/fixed_width/width")
                    .and_then(|x| x.as_str().and_then(|s| s.parse().ok()).or_else(|| x.as_i64()))
                    .unwrap_or(0),
            );
        let height = num_of(it, "height")
            .max(it.pointer("/original/height").and_then(|x| x.as_i64()).unwrap_or(0))
            .max(it.pointer("/normal/height").and_then(|x| x.as_i64()).unwrap_or(0))
            .max(
                it.pointer("/images/fixed_width/height")
                    .and_then(|x| x.as_str().and_then(|s| s.parse().ok()).or_else(|| x.as_i64()))
                    .unwrap_or(0),
            );
        let width = if width > 0 { width } else { 240 };
        let height = if height > 0 { height } else { 180 };
        let title = str_of(it, "title");
        out.push(GifItem {
            id,
            url,
            preview,
            width,
            height,
            title,
        });
    }
    out
}

pub async fn gif_trending() -> Result<Vec<GifItem>, String> {
    let v = core().gif_trending(0, 36).await?;
    Ok(parse_gif_items(&v))
}

pub async fn gif_search(query: &str) -> Result<Vec<GifItem>, String> {
    if query.trim().is_empty() {
        return gif_trending().await;
    }
    let v = core().gif_search(query, 0, 36).await?;
    Ok(parse_gif_items(&v))
}

pub async fn send_gif(tid: &str, gif: &GifItem) -> Result<(), String> {
    invalidate_thread_msg_cache(tid);
    core()
        .send_gif(tid, &gif.url, &gif.preview, gif.width, gif.height)
        .await
        .map(|_| ())
}

/// Tên hiển thị của 1 bộ: ưu tiên bộ đã tải, rồi kho, cuối `Bộ {id}`.
pub fn pack_display_name(id: i64, mine: &[StickerPack], store: &[StickerPack]) -> String {
    if let Some(p) = mine.iter().find(|p| p.id == id) {
        if !p.name.trim().is_empty() {
            return p.name.clone();
        }
    }
    if let Some(p) = store.iter().find(|p| p.id == id) {
        if !p.name.trim().is_empty() {
            return p.name.clone();
        }
    }
    format!("Bộ {id}")
}

/// Nhóm kết quả tìm kiếm theo bộ: thứ tự bộ theo lần đầu gặp, sticker trong
/// bộ không trùng id. Trả `(cat_id, hits)`; caller tự gắn tên/hiển thị.
pub fn group_hits_by_pack(hits: &[StickerHit]) -> Vec<(i64, Vec<StickerHit>)> {
    let mut out: Vec<(i64, Vec<StickerHit>)> = Vec::new();
    for h in hits {
        if h.id <= 0 {
            continue;
        }
        let Some(group) = out.iter_mut().find(|(cat, _)| *cat == h.cat_id) else {
            out.push((h.cat_id, vec![h.clone()]));
            continue;
        };
        if !group.1.iter().any(|x| x.id == h.id) {
            group.1.push(h.clone());
        }
    }
    out
}

/// 1 emoji trong map Zalo: mã, background-position và **chỉ số gốc trong map**
/// (1-based) — bảng nhóm emoji của Zalo đánh theo chỉ số gốc, không phải vị
/// trí sau khi lọc.
#[derive(Clone, PartialEq, Debug, serde::Serialize, serde::Deserialize)]
pub struct EmojiEntry {
    pub code: String,
    pub pos: String,
    #[serde(default)]
    pub index: usize,
}

#[derive(Clone, PartialEq, Debug, Default)]
pub struct EmojiPack {
    pub sprite: String,
    /// (code, background-position, index gốc) giữ đúng thứ tự Zalo.
    pub entries: Vec<EmojiEntry>,
    /// `background-size` suy từ lưới map (vd "5100% auto") — đi kèm asset để
    /// ô emoji không bị kéo giãn khi asset khác kích thước gốc.
    pub bg_size: String,
}

#[derive(Clone, PartialEq, Debug)]
pub enum EmojiPart {
    Text(String),
    Emoji { pos: String },
}

#[derive(Clone, Debug)]
struct EmojiSpriteMeta {
    path: std::path::PathBuf,
    mime: &'static str,
    cols: u32,
    rows: u32,
}

const EMOJI_CELLS_MAX: usize = 128;
const EMOJI_SHEET_IDLE_SECS: u64 = 15;

struct EmojiCellCache {
    map: HashMap<(u32, u32), Vec<u8>>,
    order: VecDeque<(u32, u32)>,
}

impl EmojiCellCache {
    fn new() -> Self {
        Self {
            map: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    fn get(&self, key: &(u32, u32)) -> Option<&Vec<u8>> {
        self.map.get(key)
    }

    fn insert(&mut self, key: (u32, u32), bytes: Vec<u8>) {
        if self.map.contains_key(&key) {
            self.map.insert(key, bytes);
            return;
        }
        while self.map.len() >= EMOJI_CELLS_MAX {
            let Some(oldest) = self.order.pop_front() else {
                self.map.clear();
                break;
            };
            self.map.remove(&oldest);
        }
        self.order.push_back(key);
        self.map.insert(key, bytes);
    }

    fn clear(&mut self) {
        self.map.clear();
        self.order.clear();
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.map.len()
    }
}

struct EmojiSheetSlot {
    sheet: Option<image::DynamicImage>,
    last_used: std::time::Instant,
    reaper_active: bool,
}

static EMOJI_PACK: OnceLock<EmojiPack> = OnceLock::new();
static EMOJI_MAP: OnceLock<HashMap<String, String>> = OnceLock::new();
static EMOJI_SPRITE_META: OnceLock<EmojiSpriteMeta> = OnceLock::new();
static EMOJI_SHEET: OnceLock<Mutex<EmojiSheetSlot>> = OnceLock::new();
static EMOJI_CELLS: OnceLock<Mutex<EmojiCellCache>> = OnceLock::new();
static ZASSET_ENABLED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn emoji_sheet_slot() -> &'static Mutex<EmojiSheetSlot> {
    EMOJI_SHEET.get_or_init(|| {
        Mutex::new(EmojiSheetSlot {
            sheet: None,
            last_used: std::time::Instant::now(),
            reaper_active: false,
        })
    })
}

fn emoji_cells_cache() -> &'static Mutex<EmojiCellCache> {
    EMOJI_CELLS.get_or_init(|| Mutex::new(EmojiCellCache::new()))
}

fn drop_emoji_sheet() {
    if let Ok(mut slot) = emoji_sheet_slot().lock() {
        slot.sheet = None;
    }
}

fn spawn_emoji_sheet_reaper() {
    let spawned = std::thread::Builder::new()
        .name("emoji-sheet-reaper".to_string())
        .spawn(|| {
            let idle_limit = std::time::Duration::from_secs(EMOJI_SHEET_IDLE_SECS);
            loop {
                let sleep_for = {
                    let Ok(mut slot) = emoji_sheet_slot().lock() else {
                        return;
                    };
                    if slot.sheet.is_none() {
                        slot.reaper_active = false;
                        return;
                    }
                    let elapsed = slot.last_used.elapsed();
                    if elapsed >= idle_limit {
                        slot.sheet = None;
                        slot.reaper_active = false;
                        return;
                    }
                    idle_limit - elapsed
                };
                std::thread::sleep(sleep_for);
            }
        });
    if spawned.is_err() {
        if let Ok(mut slot) = emoji_sheet_slot().lock() {
            slot.reaper_active = false;
        }
    }
}

fn ecell_disk_path(col: u32, row: u32) -> Option<std::path::PathBuf> {
    thumbs_dir().map(|d| d.join("ecell").join(format!("{col}_{row}.png")))
}

fn write_ecell_atomic(path: &std::path::Path, bytes: &[u8]) {
    static TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let Some(parent) = path.parent() else {
        return;
    };
    if std::fs::create_dir_all(parent).is_err() {
        return;
    }
    let seq = TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = parent.join(format!(
        ".ecell.{}.{}.tmp",
        std::process::id(),
        seq
    ));
    if std::fs::write(&tmp, bytes).is_ok() {
        if std::fs::rename(&tmp, path).is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
    }
}

/// Kích hoạt cơ chế phục vụ tài nguyên ảnh nội bộ (`/zasset/...`)
/// để tránh tạo chuỗi `data:image/png;base64,...` cỡ lớn trong bộ nhớ.
pub fn enable_zasset_protocol() {
    ZASSET_ENABLED.store(true, std::sync::atomic::Ordering::Release);
}

pub fn zasset_enabled() -> bool {
    ZASSET_ENABLED.load(std::sync::atomic::Ordering::Acquire)
}

/// Đọc trực tiếp sprite emoji từ đĩa theo yêu cầu (không ghim 1.6 MB cố định trong RAM).
pub fn emoji_sprite_bytes() -> Option<(&'static str, Vec<u8>)> {
    let meta = EMOJI_SPRITE_META.get()?;
    let bytes = std::fs::read(&meta.path).ok()?;
    (!bytes.is_empty()).then_some((meta.mime, bytes))
}

/// Giải mã chuỗi `pos` dạng CSS phần trăm (`"12.00% 45.00%"`) thành `(col, row)` trên
/// lưới `EMOJI_SPRITE_META` và trả byte PNG 64×64 của ô emoji (dùng trực tiếp cho GPUI).
pub fn emoji_cell_png_for_pos(pos: &str) -> Option<Vec<u8>> {
    let meta = EMOJI_SPRITE_META.get()?;
    if meta.cols == 0 || meta.rows == 0 {
        return None;
    }
    let (xp, yp) = parse_pos_pct(pos)?;
    let col = ((xp / 100.0) * (meta.cols.saturating_sub(1) as f64))
        .round()
        .clamp(0.0, meta.cols.saturating_sub(1) as f64) as u32;
    let row = ((yp / 100.0) * (meta.rows.saturating_sub(1) as f64))
        .round()
        .clamp(0.0, meta.rows.saturating_sub(1) as f64) as u32;
    emoji_cell_png(col, row)
}

/// URL ảnh PNG 64×64 của từng ô emoji đơn lẻ (`/zasset/ecell/<col>_<row>.png`),
/// giúp cắt sẵn ô ảnh nhỏ thay vì giải mã và co giãn lại toàn bộ tấm
/// sprite 3264×2624 ở nhiều kích thước khác nhau (15px reaction vs 18-20px text).
pub fn emoji_cell_url(pos: &str) -> Option<String> {
    if !zasset_enabled() {
        return None;
    }
    let meta = EMOJI_SPRITE_META.get()?;
    if meta.cols == 0 || meta.rows == 0 {
        return None;
    }
    let (xp, yp) = parse_pos_pct(pos)?;
    let col = ((xp / 100.0) * (meta.cols.saturating_sub(1) as f64))
        .round()
        .clamp(0.0, meta.cols.saturating_sub(1) as f64) as u32;
    let row = ((yp / 100.0) * (meta.rows.saturating_sub(1) as f64))
        .round()
        .clamp(0.0, meta.rows.saturating_sub(1) as f64) as u32;
    Some(format!("zasset://localhost/ecell/{col}_{row}.png"))
}

/// Cắt và cache PNG 64×64 của ô `(col, row)`:
/// 1) Ưu tiên LRU RAM nhỏ (tối đa 128 ô ≈ 300 KB).
/// 2) Kiểm tra cache đĩa `<data_dir>/thumbs/ecell/{col}_{row}.png` (không cần giải mã sprite 34 MB!).
/// 3) Nếu thiếu trên đĩa → giải mã tạm sprite gốc (tự giải phóng sau 15s không dùng), cắt ô, ghi nguyên tử xuống đĩa.
pub fn emoji_cell_png(col: u32, row: u32) -> Option<Vec<u8>> {
    let meta = EMOJI_SPRITE_META.get()?;
    if col >= meta.cols || row >= meta.rows || meta.cols == 0 || meta.rows == 0 {
        return None;
    }
    let cache = emoji_cells_cache();
    if let Ok(guard) = cache.lock() {
        if let Some(b) = guard.get(&(col, row)) {
            return Some(b.clone());
        }
    }
    let disk_path = ecell_disk_path(col, row);
    if let Some(ref p) = disk_path {
        if let Ok(bytes) = std::fs::read(p) {
            if !bytes.is_empty() {
                if let Ok(mut guard) = cache.lock() {
                    guard.insert((col, row), bytes.clone());
                }
                return Some(bytes);
            }
        }
    }
    let (bytes, should_spawn_reaper) = {
        let mut slot = emoji_sheet_slot().lock().ok()?;
        if slot.sheet.is_none() {
            let raw = std::fs::read(&meta.path).ok()?;
            let img = image::load_from_memory(&raw).ok()?;
            slot.sheet = Some(img);
        }
        slot.last_used = std::time::Instant::now();
        let mut spawn_reaper = false;
        if !slot.reaper_active {
            slot.reaper_active = true;
            spawn_reaper = true;
        }
        let encoded = slot.sheet.as_ref().and_then(|sheet| {
            let cw = sheet.width() / meta.cols;
            let ch = sheet.height() / meta.rows;
            if cw == 0 || ch == 0 {
                return None;
            }
            let sub = sheet.crop_imm(col * cw, row * ch, cw, ch);
            let mut buf = std::io::Cursor::new(Vec::new());
            sub.write_to(&mut buf, image::ImageFormat::Png).ok()?;
            Some(buf.into_inner())
        });
        (encoded, spawn_reaper)
    };
    if should_spawn_reaper {
        spawn_emoji_sheet_reaper();
    }
    let bytes = bytes?;
    if let Some(ref p) = disk_path {
        write_ecell_atomic(p, &bytes);
    }
    if let Ok(mut guard) = cache.lock() {
        guard.insert((col, row), bytes.clone());
    }
    Some(bytes)
}

pub fn thumbs_dir() -> Option<std::path::PathBuf> {
    zalo_app::default_data_dir().ok().map(|d| d.join("thumbs"))
}

/// Lấy byte ảnh gốc tối ưu tốc độ (zero re-encode) từ cache đĩa hoặc tải qua `AppCore::photo_raw`.
/// Tham số `_width` giữ nguyên chữ ký tương thích; việc scale theo cỡ đích do `media_cache` thực hiện
/// 1 lượt duy nhất trong RAM (và giữ 100% độ phân giải gốc khi `width == 0`).
pub async fn photo_thumb_bytes(url: &str, _width: u32) -> Option<Vec<u8>> {
    let url = url.trim();
    if url.is_empty() || url.split('?').next().unwrap_or(url).ends_with("/default") {
        return None;
    }
    if let Some(name) = url
        .strip_prefix("zasset://localhost/thumb/")
        .or_else(|| url.strip_prefix("/zasset/thumb/"))
    {
        if let Some(dir) = thumbs_dir() {
            return tokio::fs::read(dir.join(name)).await.ok();
        }
        return None;
    }
    if !url.starts_with("https://") && !url.starts_with("http://") {
        return None;
    }
    core().photo_raw(url).await.ok()
}

fn send2me_id_cache() -> &'static Mutex<Option<(u64, Option<String>)>> {
    static CACHE: OnceLock<Mutex<Option<(u64, Option<String>)>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(None))
}

fn cache_send2me_id(id: Option<String>) {
    let gen = current_session_gen();
    if let Ok(mut g) = send2me_id_cache().lock() {
        *g = Some((gen, id));
    }
}

/// Đọc nhanh `send2me_id` từ RAM cache (0ms, không bao giờ khoá SQLite trên luồng UI GPUI).
/// Nếu cache lạnh thì khởi chạy warm-up 1 lần ở nền cho các lần gọi kế tiếp.
pub fn send2me_id() -> Option<String> {
    let gen = current_session_gen();
    if let Ok(g) = send2me_id_cache().lock() {
        if let Some((cached_gen, ref val)) = *g {
            if cached_gen == gen {
                return val.clone();
            }
        }
    }
    crate::app::tokio_rt().spawn_blocking(move || {
        if current_session_gen() != gen {
            return;
        }
        let resolved = core().send2me_id();
        if current_session_gen() == gen {
            if let Ok(mut g) = send2me_id_cache().lock() {
                *g = Some((gen, resolved));
            }
        }
    });
    None
}

fn sprite_candidates() -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    if let Ok(cwd) = std::env::current_dir() {
        out.push(cwd.join("ui/assets/emoji-sprite.webp"));
        out.push(cwd.join("ui/assets/emoji-sprite.png"));
    }
    if let Ok(exe) = std::env::current_exe() {
        let mut dir = exe.parent();
        let mut depth = 0;
        while let Some(d) = dir {
            out.push(d.join("ui/assets/emoji-sprite.webp"));
            out.push(d.join("ui/assets/emoji-sprite.png"));
            dir = d.parent();
            depth += 1;
            if depth >= 8 {
                break;
            }
        }
    }
    out.push(
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("ui/assets/emoji-sprite.webp"),
    );
    out.push(
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("ui/assets/emoji-sprite.png"),
    );
    if let Ok(d) = zalo_app::default_data_dir() {
        out.push(d.join("emoji-sprite.png"));
        out.push(d.join("emoji-sprite.webp"));
    }
    out
}

fn data_uri(bytes: &[u8], mime: &str) -> String {
    let mut out = format!("data:{mime};base64,");
    base64::engine::general_purpose::STANDARD.encode_string(bytes, &mut out);
    out
}

/// Kích thước ảnh đọc từ header (PNG IHDR / WebP VP8X-VP8-VP8L) — không cần
/// decoder. Dùng để chọn sprite độ phân giải đầy đủ: kho tài nguyên có cả `emoji-sprite.png`
/// (3264×2624, nét ở mọi density) và `emoji-sprite.webp` (683×549 — bản thu
/// nhỏ; kéo lên 1428px CSS bị mờ). Trả `None` khi không đọc được header.
pub fn image_dims(bytes: &[u8]) -> Option<(u32, u32)> {
    let png_sig: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    if bytes.len() >= 24 && bytes[..8] == png_sig {
        let w = u32::from_be_bytes(bytes[16..20].try_into().ok()?);
        let h = u32::from_be_bytes(bytes[20..24].try_into().ok()?);
        return (w > 0 && h > 0).then_some((w, h));
    }
    // WebP: "RIFF" + len + "WEBP" + chunk.
    if bytes.len() >= 25 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        let tag = &bytes[12..16];
        if tag == b"VP8X" && bytes.len() >= 30 {
            // Canvas w/h-1 lưu 24-bit LE tại offset 24.
            let u24 = |b: &[u8]| b[0] as u32 | (b[1] as u32) << 8 | (b[2] as u32) << 16;
            let w = u24(&bytes[24..27]) + 1;
            let h = u24(&bytes[27..30]) + 1;
            return (w > 0 && h > 0).then_some((w, h));
        }
        if tag == b"VP8 " && bytes.len() >= 30 {
            // frame tag 3B + sync 0x9D012A + w/h 16-bit LE (14 bit dùng).
            let sync: [u8; 3] = [0x9D, 0x01, 0x2A];
            if bytes[23..26] == sync {
                let w = u16::from_le_bytes(bytes[26..28].try_into().ok()?) & 0x3FFF;
                let h = u16::from_le_bytes(bytes[28..30].try_into().ok()?) & 0x3FFF;
                return (w > 0 && h > 0).then_some((w as u32, h as u32));
            }
        }
        if tag == b"VP8L" && bytes.len() >= 25 && bytes[20] == 0x2F {
            let b = [
                bytes[21], bytes[22], bytes[23], bytes[24],
            ];
            let w = 1 + (b[0] as u32 | ((b[1] as u32 & 0x3F) << 8));
            let h = 1 + ((b[1] as u32 >> 6) | (b[2] as u32) << 2 | ((b[3] as u32 & 0x0F) << 10));
            return (w > 0 && h > 0).then_some((w, h));
        }
    }
    None
}

/// Chọn sprite có ĐỘ PHÂN GIẢI CAO NHẤT trong các ứng viên (path + bytes):
/// bản 683×549 kéo lên lưới 28px×51 cột (≈1428px CSS, ×2 trên HiDPI) bị mờ;
/// bản 3264×2624 xuống scale → sắc nét ở mọi display density hiện hành.
/// Không đọc được dims ở bản nào → dùng bản đọc được đầu tiên.
pub fn pick_sprite_asset(candidates: &[(String, Vec<u8>)]) -> Option<(usize, String, (u32, u32))> {
    let mut best: Option<(usize, String, (u32, u32), u64)> = None;
    let mut first_readable: Option<(usize, String)> = None;
    for (i, (mime, bytes)) in candidates.iter().enumerate() {
        if first_readable.is_none() && !bytes.is_empty() {
            first_readable = Some((i, mime.clone()));
        }
        if let Some(dims) = image_dims(bytes) {
            let area = dims.0 as u64 * dims.1 as u64;
            if best.as_ref().map(|(_, _, _, a)| area > *a).unwrap_or(true) {
                best = Some((i, mime.clone(), dims, area));
            }
        }
    }
    match best {
        Some((i, mime, dims, _)) => Some((i, mime, dims)),
        None => first_readable.map(|(i, mime)| (i, mime, (0, 0))),
    }
}

/// Bước % nhỏ nhất giữa các toạ độ trong map (định dạng `82.00% 17.50%`,
/// tương thích cả dạng số thuần).
fn parse_pos_pct(raw: &str) -> Option<(f64, f64)> {
    let norm = raw.trim();
    if norm.is_empty() {
        return None;
    }
    if let Some(v) = norm.split_once('%') {
        let x: f64 = v.0.trim().parse().ok()?;
        let rest = v.1.trim_start();
        let y: f64 = rest.trim_end_matches('%').trim().parse().ok()?;
        return Some((x, y));
    }
    let (x, y) = norm.split_once([' ', '\t'])?;
    Some((x.trim().parse().ok()?, y.trim().parse().ok()?))
}

/// Lưới sprite suy từ map (51×41 cho sprite Zalo hiện hành): vị trí dạng
/// `%` là `100·col/(cols−1)` → bước nhỏ nhất d cho `cols = 100/d + 1`.
/// Fallback (51, 41) khi map trống/không đọc được bước.
pub fn sprite_grid(entries: &[EmojiEntry]) -> (usize, usize) {
    let mut xs: Vec<f64> = Vec::new();
    let mut ys: Vec<f64> = Vec::new();
    for e in entries {
        if let Some((x, y)) = parse_pos_pct(&e.pos) {
            xs.push(x);
            ys.push(y);
        }
    }
    let axis = |mut vals: Vec<f64>, fallback: usize| -> usize {
        vals.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        vals.dedup_by(|a, b| (*a - *b).abs() < 0.01);
        let step = vals
            .windows(2)
            .map(|w| w[1] - w[0])
            .filter(|d| *d > 0.01)
            .fold(f64::INFINITY, f64::min);
        if !step.is_finite() {
            return fallback;
        }
        (100.0 / step).round().clamp(1.0, 512.0) as usize + 1
    };
    (axis(xs, 51), axis(ys, 41))
}

/// `background-size` cho sprite theo số cột của map: với lưới `cols` cột,
/// `100·cols%` (auto height) đặt đúng 1 ô emoji mỗi bước `%`
/// (51 cột → `"5100% auto"`).
pub fn sprite_bg_size(cols: usize) -> String {
    if cols <= 1 {
        return "5100% auto".to_string();
    }
    format!("{}% auto", 100 * cols)
}

/// Nạp sprite + map emoji Zalo. Cache vĩnh viễn trong process; request đồng
/// thời gộp qua lock (không fetch/đọc file 2 lần khi hai caller đua nhau).
pub async fn emoji_pack() -> EmojiPack {
    if let Some(p) = EMOJI_PACK.get() {
        return p.clone();
    }
    static EMOJI_INFLIGHT: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    let lock = EMOJI_INFLIGHT.get_or_init(|| tokio::sync::Mutex::new(()));
    let _guard = lock.lock().await;
    if let Some(p) = EMOJI_PACK.get() {
        return p.clone();
    }
    let mut entries: Vec<EmojiEntry> = Vec::new();
    if let Ok(v) = core().emoji_pack().await {
        let parsed = match v.get("map") {
            Some(Value::String(raw)) => serde_json::from_str::<Value>(raw).ok(),
            Some(other) => Some(other.clone()),
            None => None,
        };
        if let Some(Value::Object(obj)) = parsed {
            for (i, (code, pos)) in obj.into_iter().enumerate() {
                if let Some(pos) = pos.as_str() {
                    entries.push(EmojiEntry {
                        code,
                        pos: pos.to_string(),
                        index: i + 1,
                    });
                }
            }
        }
    }
    // Đọc TẤT CẢ ứng viên rồi chọn bản phân giải cao nhất (png 3264×2624
    // thắng webp 683×549) — sprite mờ là do nhặt nhầm bản thu nhỏ.
    let mut cand_paths: Vec<std::path::PathBuf> = Vec::new();
    let mut candidates: Vec<(String, Vec<u8>)> = Vec::new();
    for path in sprite_candidates() {
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        let mime = if path.extension().and_then(|e| e.to_str()) == Some("webp") {
            "image/webp"
        } else {
            "image/png"
        };
        cand_paths.push(path);
        candidates.push((mime.to_string(), bytes));
    }
    let (sprite, bg_size) = match pick_sprite_asset(&candidates) {
        Some((i, mime, dims)) => {
            let bytes = &candidates[i].1;
            let (cols, rows) = sprite_grid(&entries);
            // Ô emoji phải vuông theo lưới map: w/cols ≈ h/rows. Sai lệch lớn
            // → asset không cùng lưới với map (đổi sprite/mapper lệch bản) —
            // vẫn dùng bg-size theo map (vị trí % quy chiếu theo map) nhưng
            // cảnh báo để dễ phát hiện asset/khoá map lệch nhau.
            if dims.0 > 0 && cols > 0 && rows > 0 {
                let cw = dims.0 as f64 / cols as f64;
                let ch = dims.1 as f64 / rows as f64;
                let drift = (cw - ch).abs() / cw.max(1.0);
                if drift > 0.15 {
                    eprintln!(
                        "[emoji] sprite {}x{} lệch lưới map {cols}×{rows} ({drift:.0}%)",
                        dims.0, dims.1
                    );
                }
            }
            let static_mime: &'static str = if mime == "image/webp" {
                "image/webp"
            } else {
                "image/png"
            };
            let _ = EMOJI_SPRITE_META.set(EmojiSpriteMeta {
                path: cand_paths[i].clone(),
                mime: static_mime,
                cols: cols as u32,
                rows: rows as u32,
            });
            // Giữ nguyên sprite gốc phân giải cao trên đĩa (3264×2624 = 64×64px/ô) và chỉ giải mã
            // tạm thời khi cắt ô chưa có trên cache đĩa `thumbs/ecell/` (tránh ghim 34.3 MB RGBA trong RAM).
            let sprite_url = if zasset_enabled() {
                "zasset://localhost/emoji".to_string()
            } else {
                data_uri(bytes, &mime)
            };
            (sprite_url, sprite_bg_size(cols))
        }
        None => (String::new(), sprite_bg_size(51)),
    };
    let pack = if sprite.is_empty() {
        EmojiPack {
            sprite,
            entries: Vec::new(),
            bg_size,
        }
    } else {
        EmojiPack {
            sprite,
            entries,
            bg_size,
        }
    };
    if !pack.entries.is_empty() {
        let mut map: HashMap<String, String> = HashMap::with_capacity(pack.entries.len() + 96);
        for e in &pack.entries {
            map.insert(e.code.clone(), e.pos.clone());
            // Bản không có variation selector `U+FE0F` để `❤️`, `✌️`, `☺️` luôn khớp sprite Zalo.
            if e.code.contains('\u{fe0f}') {
                let stripped = e.code.replace('\u{fe0f}', "");
                map.entry(stripped).or_insert_with(|| e.pos.clone());
            } else if !e.code.is_ascii() {
                map.entry(format!("{}\u{fe0f}", e.code))
                    .or_insert_with(|| e.pos.clone());
            }
        }
        for &(uni, zalo_code) in ZALO_NATIVE_SPRITES {
            if let Some(pos) = emoji_lookup(&map, zalo_code) {
                map.insert(uni.to_string(), pos.clone());
                if !uni.contains('\u{fe0f}') {
                    map.insert(format!("{uni}\u{fe0f}"), pos);
                }
            }
        }
        let _ = EMOJI_MAP.set(map);
        let _ = EMOJI_PACK.set(pack.clone());
    }
    pack
}

/// Ưu tiên bộ sprite emoticon bản địa của Zalo (hàng 82%–84%) cho các biểu cảm quen thuộc
/// để hiển thị đồng nhất theo bộ biểu cảm Zalo thay vì ký tự Unicode hệ thống.
const ZALO_NATIVE_SPRITES: &[(&str, &str)] = &[
    ("😂", ":))"),
    ("😄", ":D"),
    ("🙂", ":)"),
    ("😆", ":>"),
    ("😉", ";-)"),
    ("😎", "B-)"),
    ("🤑", "$-)"),
    ("😭", ":-(("),
    ("😢", ":')"),
    ("🙁", ":("),
    ("😣", ":~"),
    ("😮", ":o"),
    ("😲", ";o"),
    ("😛", ":P"),
    ("😜", ";p"),
    ("😗", ":3"),
    ("😘", ":*"),
    ("😳", ":$"),
    ("😐", ":|"),
    ("😏", ":v"),
    ("😶", ":x"),
    ("😴", ":z"),
    ("😪", "|-)"),
    ("😋", ":b"),
    ("😬", ":!"),
    ("😤", ":q"),
    ("😖", ":t"),
    ("😓", ":l"),
    ("🤪", ":-r"),
    ("😒", ":-<"),
    ("😵", ":-f"),
    ("😡", ":-h"),
    ("😫", "&-("),
    ("😠", "p-("),
    ("😑", ":--|"),
    ("🤔", ";?"),
    ("😱", ";!"),
    ("😰", ";s"),
    ("🤐", ";x"),
    ("😕", ";-/"),
    ("🙄", "--b"),
    ("😅", ":wipe"),
    ("🤭", ":-dig"),
    ("❤", "/-heart"),
    ("❤️", "/-heart"),
    ("💔", "/-break"),
    ("😍", "/-showlove"),
    ("🥰", "/-loveu"),
    ("👍", "/-strong"),
    ("👎", "/-weak"),
    ("👌", "/-ok"),
    ("✌", "/-v"),
    ("✌️", "/-v"),
    ("🙏", "/-thanks"),
    ("👊", "/-punch"),
    ("🙅", "/-no"),
    ("🌹", "/-rose"),
    ("🥀", "/-fade"),
    ("🍺", "/-beer"),
    ("☕", "/-coffee"),
    ("🎂", "/-cake"),
    ("🎁", "/-bd"),
    ("💣", "/-bome"),
    ("💩", "/-shit"),
    ("🚩", "/-flag"),
    ("⚡", "/-li"),
    ("🤝", "/-share"),
    ("🙇", "_()_"),
    ("👋", ":-bye"),
    ("👏", ":handclap"),
];

fn map_candidates() -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    if let Ok(cwd) = std::env::current_dir() {
        out.push(cwd.join("ui/assets/emoji-map.json"));
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(d) = exe.parent() {
            out.push(d.join("ui/assets/emoji-map.json"));
            if let Some(p) = d.parent() {
                out.push(p.join("share/zalux-r/ui/assets/emoji-map.json"));
                out.push(p.join("ui/assets/emoji-map.json"));
            }
        }
    }
    out.push(std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("ui/assets/emoji-map.json"));
    if let Ok(d) = zalo_app::default_data_dir() {
        out.push(d.join("emoji-map.json"));
    }
    out
}

pub fn emoji_loaded() -> bool {
    EMOJI_PACK.get().is_some()
}

/// Dữ liệu nguồn đồng bộ cho trình sinh font màu `sbix` `"Zalo Emoji"`:
/// trả `(đường_dẫn_sprite, cols, rows, vec<(codepoint_u32, col, row)>)` đã ưu tiên sẵn
/// toàn bộ `ZALO_NATIVE_SPRITES` (`:D`→😄, `:)`→🙂, `:))`→😂, `/-heart`→❤…).
pub fn zalo_emoji_font_source() -> Option<(std::path::PathBuf, u32, u32, Vec<(u32, u32, u32)>)> {
    let (sprite_path, cols, rows, owned_map) =
        if let (Some(meta), Some(map)) = (EMOJI_SPRITE_META.get(), EMOJI_MAP.get()) {
            (meta.path.clone(), meta.cols, meta.rows, map.clone())
        } else {
            let raw_map = map_candidates()
                .into_iter()
                .find_map(|p| std::fs::read_to_string(p).ok())?;
            let Value::Object(obj) = serde_json::from_str::<Value>(&raw_map).ok()? else {
                return None;
            };
            let mut entries = Vec::with_capacity(obj.len());
            let mut map: HashMap<String, String> = HashMap::with_capacity(obj.len() + 96);
            for (i, (code, pos)) in obj.into_iter().enumerate() {
                if let Some(pos_str) = pos.as_str() {
                    map.insert(code.clone(), pos_str.to_string());
                    if code.contains('\u{fe0f}') {
                        let stripped = code.replace('\u{fe0f}', "");
                        map.entry(stripped).or_insert_with(|| pos_str.to_string());
                    }
                    entries.push(EmojiEntry {
                        code,
                        pos: pos_str.to_string(),
                        index: i + 1,
                    });
                }
            }
            for &(uni, zalo_code) in ZALO_NATIVE_SPRITES {
                if let Some(pos) = emoji_lookup(&map, zalo_code) {
                    map.insert(uni.to_string(), pos.clone());
                    if !uni.contains('\u{fe0f}') {
                        map.insert(format!("{uni}\u{fe0f}"), pos);
                    }
                }
            }
            let mut cand_paths = Vec::new();
            let mut candidates = Vec::new();
            for path in sprite_candidates() {
                let Ok(bytes) = std::fs::read(&path) else {
                    continue;
                };
                let mime = if path.extension().and_then(|e| e.to_str()) == Some("webp") {
                    "image/webp"
                } else {
                    "image/png"
                };
                cand_paths.push(path);
                candidates.push((mime.to_string(), bytes));
            }
            let (best_i, _, _) = pick_sprite_asset(&candidates)?;
            let (cols, rows) = sprite_grid(&entries);
            (cand_paths[best_i].clone(), cols as u32, rows as u32, map)
        };

    if cols == 0 || rows == 0 {
        return None;
    }
    let mut by_cp: HashMap<u32, (u32, u32)> = HashMap::with_capacity(owned_map.len());
    for (key, pos) in &owned_map {
        let stripped = key.replace('\u{fe0f}', "");
        let mut chars = stripped.chars();
        let Some(ch) = chars.next() else {
            continue;
        };
        if chars.next().is_some() || ch.is_ascii() {
            continue;
        }
        let Some((xp, yp)) = parse_pos_pct(pos) else {
            continue;
        };
        let col = ((xp / 100.0) * (cols.saturating_sub(1) as f64))
            .round()
            .clamp(0.0, cols.saturating_sub(1) as f64) as u32;
        let row = ((yp / 100.0) * (rows.saturating_sub(1) as f64))
            .round()
            .clamp(0.0, rows.saturating_sub(1) as f64) as u32;
        by_cp.insert(ch as u32, (col, row));
    }
    let mut list: Vec<(u32, u32, u32)> = by_cp
        .into_iter()
        .map(|(cp, (c, r))| (cp, c, r))
        .collect();
    list.sort_unstable_by_key(|&(cp, _, _)| cp);
    Some((sprite_path, cols, rows, list))
}

/// Mã ẩn không hiển thị trong lưới emoji (bản legacy Zalo).
pub const EMOJI_HIDDEN: &[&str] = &[":-|", ":+", ";8", "/-jj", "/-JJ"];
/// Dải chỉ số (1-based) của nhóm mã chữ (alias) bị ẩn trong lưới.
pub const EMOJI_SKIP_RANGE: (usize, usize) = (87, 145);
/// Dừng duyệt map ở key thứ 1440 như bản legacy.
pub const EMOJI_MAX_INDEX: usize = 1440;

/// Nhóm hiển thị của một emoji theo **chỉ số gốc** trong map
/// (`EMOJI_CATS` của Zalo: 0, 86, 290, 437, 504, 561, 676, 854, 1124).
pub fn emoji_group_label(index: usize) -> &'static str {
    let cats: [(usize, &str); 9] = [
        (0, "Cảm xúc"),
        (86, "Con người"),
        (290, "Tự nhiên"),
        (437, "Đồ ăn"),
        (504, "Hoạt động"),
        (561, "Du lịch"),
        (676, "Đồ vật"),
        (854, "Biểu tượng"),
        (1124, "Quốc gia"),
    ];
    let mut label = cats[0].1;
    for (start, name) in cats {
        if index >= start {
            label = name;
        }
    }
    label
}

/// Danh sách emoji hiển thị theo đúng logic legacy Zalo: bỏ nhóm mã chữ
/// (chỉ số gốc 87..145) và mã ẩn, dừng ở key 1440. Không lọc theo query —
/// caller tự lọc khi đang tìm. Trả `(index, code, pos)` giữ thứ tự map.
pub fn zalo_emoji_rows(entries: &[EmojiEntry]) -> Vec<(usize, String, String)> {
    let (skip_lo, skip_hi) = EMOJI_SKIP_RANGE;
    let mut out = Vec::new();
    for e in entries {
        if e.index == 0 || e.index > EMOJI_MAX_INDEX {
            continue;
        }
        if e.index >= skip_lo && e.index <= skip_hi {
            continue;
        }
        if EMOJI_HIDDEN.contains(&e.code.as_str()) {
            continue;
        }
        if e.pos.trim().is_empty() {
            continue;
        }
        out.push((e.index, e.code.clone(), e.pos.clone()));
        if out.len() >= EMOJI_MAX_INDEX {
            break;
        }
    }
    out
}


/// CSS khai báo sprite một lần cho toàn app: ảnh + background-size suy từ
/// lưới map (51 cột → 5100%). Mọi chỗ dùng sprite đọc 2 biến này.
pub fn emoji_css(sprite: &str, bg_size: &str) -> String {
    let bg = if bg_size.trim().is_empty() {
        sprite_bg_size(51)
    } else {
        bg_size.to_string()
    };
    format!(":root{{--emoji-sprite:url(\"{sprite}\");--emoji-bg-size:{bg}}}")
}

/// Tra vị trí sprite cho 1 mã trong map. Map có thể lưu khoá kèm space cuối
/// (`":-(( "`) hoặc không (`":-(("`) — thử cả hai: khớp gốc, bản trim, rồi
/// trim + space. Giữ thuần để test không cần prime static.
pub fn emoji_lookup(map: &HashMap<String, String>, code: &str) -> Option<String> {
    if code.is_empty() {
        return None;
    }
    let trimmed = code.trim();
    let stripped = trimmed.replace('\u{fe0f}', "");
    let low = trimmed.to_ascii_lowercase();
    let hit = map
        .get(code)
        .or_else(|| map.get(trimmed))
        .or_else(|| map.get(&format!("{trimmed} ")))
        .or_else(|| map.get(&stripped))
        .or_else(|| map.get(&low));
    hit.map(|p| p.to_string()).filter(|p| !p.trim().is_empty())
}

/// Kiểm tra xem một tin nhắn có chỉ chứa 1..=3 emoji/emoticon (bỏ khoảng trắng) hay không
/// để bong bóng chat tự phóng to sắc nét (38px).
pub fn emoji_only_count(text: &str) -> Option<usize> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    let parts = tokenize_emoji(trimmed);
    let mut count = 0usize;
    for part in parts {
        match part {
            EmojiPart::Emoji { .. } => count += 1,
            EmojiPart::Text(s) => {
                if s.chars().any(|c| !c.is_whitespace() && c != '\u{fe0f}') {
                    return None;
                }
            }
        }
    }
    (1..=3).contains(&count).then_some(count)
}

/// Vị trí sprite hiện hành của một mã emoji (map Zalo đã nạp). `None` khi
/// map chưa nạp/mã không có — caller fallback glyph unicode.
pub fn emoji_pos(code: &str) -> Option<String> {
    EMOJI_MAP.get().and_then(|m| emoji_lookup(m, code))
}

/// Ánh xạ ngược từ vị trí sprite (`"-256px -0px"`) sang ký tự Unicode emoji thật trong `emoji-map.json`
/// (Zalo lưu cả `:grinning:` và `"😀"` ở cùng tọa độ sprite → đổi toàn bộ 1.295 mã `:colon:` thành Unicode thật).
pub fn emoji_unicode_for_pos(pos: &str) -> Option<String> {
    let key = pos.trim();
    if key.is_empty() {
        return None;
    }
    let pack = EMOJI_PACK.get()?;
    pack.entries
        .iter()
        .find(|e| e.pos.trim() == key && !e.code.is_ascii())
        .map(|e| e.code.trim().to_string())
}

fn is_emoji_sep_left(text: &str, i: usize, prev_was_emoji: bool) -> bool {
    if i == 0 || prev_was_emoji {
        return true;
    }
    text[..i]
        .chars()
        .next_back()
        .map(|c| c.is_whitespace() || !c.is_ascii())
        .unwrap_or(true)
}

fn is_emoji_sep_right(text: &str, end: usize, map: &HashMap<String, String>) -> bool {
    if end >= text.len() {
        return true;
    }
    let rest = &text[end..];
    if let Some(ch) = rest.chars().next() {
        if ch.is_whitespace() || !ch.is_ascii() {
            return true;
        }
    }
    // Khớp liền kề 1 emoticon khác ngay phía sau (vd `":):D"`).
    let max_len = 16.min(rest.len());
    for len in (1..=max_len).rev() {
        if rest.is_char_boundary(len) && map.contains_key(&rest[..len]) {
            return true;
        }
    }
    false
}

/// Tách text thành đoạn thường và emoji theo map Zalo (khớp dài nhất trước,
/// kiểm tra ranh giới từ cho mã ASCII để `"12:30"`, `"http://..."`, `"foo:bar"` không bị biến thành `:3`/`:b`).
pub fn tokenize_emoji(text: &str) -> Vec<EmojiPart> {
    if EMOJI_PACK
        .get()
        .map(|p| p.sprite.is_empty())
        .unwrap_or(true)
    {
        return vec![EmojiPart::Text(text.to_string())];
    }
    let Some(map) = EMOJI_MAP.get() else {
        return vec![EmojiPart::Text(text.to_string())];
    };
    let mut out = Vec::new();
    let mut buf = String::new();
    let mut i = 0;
    let mut prev_was_emoji = false;
    while i < text.len() {
        let mut hit: Option<(&str, usize)> = None;
        let max_len = 16.min(text.len() - i);
        for len in (1..=max_len).rev() {
            if let Some(end) = text.get(i..i + len) {
                if text.is_char_boundary(i + len) && map.contains_key(end) {
                    if end.is_ascii()
                        && (!is_emoji_sep_left(text, i, prev_was_emoji)
                            || !is_emoji_sep_right(text, i + len, map))
                    {
                        continue;
                    }
                    hit = Some((end, len));
                    break;
                }
            }
        }
        match hit {
            Some((code, len)) => {
                if !buf.is_empty() {
                    out.push(EmojiPart::Text(std::mem::take(&mut buf)));
                }
                out.push(EmojiPart::Emoji {
                    pos: map.get(code).cloned().unwrap_or_default(),
                });
                i += len;
                prev_was_emoji = true;
            }
            None => {
                let ch = text[i..].chars().next().unwrap_or(' ');
                buf.push(ch);
                i += ch.len_utf8();
                prev_was_emoji = false;
            }
        }
    }
    if !buf.is_empty() {
        out.push(EmojiPart::Text(buf));
    }
    out
}

/// Tìm các khoảng byte `(range, sprite_pos)` của emoji/emoticon Zalo trong ô soạn tin để hiển thị
/// trực tiếp bằng ảnh sprite Zalo (`InlineToken`) ngay trong `Textarea`:
/// - Mã ASCII (`:v`, `:3`, `:D`, `:))`, `/-heart`, `<3`…): cần ranh giới trái hợp lệ (đầu chuỗi,
///   khoảng trắng, emoji liền trước), và đổi ngay khi
///   (a) ngay sau nó là khoảng trắng / xuống dòng, hoặc
///   (b) nó nằm cuối nội dung và **không còn mã nào dài hơn** bắt đầu bằng nó
///   (`:v`, `:D`, `<3` hiện icon ngay khi gõ xong; `:)` chờ để còn gõ tiếp thành `:))`).
///   Nhờ vậy `12:30` hay `https://zalo.me:8080` không bao giờ bị nhận nhầm.
/// - Emoji Unicode (chọn từ Emoji Picker hoặc dán vào): khớp ngay lập tức.
///
/// Chi phí `O(n)` cho văn bản thường: chỉ thử khớp tại vị trí có ký tự đầu trùng với ký tự đầu của
/// một mã trong bảng (chữ cái tiếng Việt có dấu không bao giờ rơi vào nhánh tra cứu nặng).
fn build_emoji_starters(map: &HashMap<String, String>) -> std::collections::HashSet<char> {
    let mut starters: std::collections::HashSet<char> = map
        .keys()
        .filter_map(|k| k.trim().chars().next())
        .collect();
    starters.extend(crate::emoji_shortcode::emoticon_start_chars());
    starters
}

fn find_composer_emoji_spans_inner(
    text: &str,
    map: &HashMap<String, String>,
    starters: &std::collections::HashSet<char>,
) -> Vec<(std::ops::Range<usize>, String)> {
    if text.is_empty() || map.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut i = 0usize;
    let mut prev_was_emoji = false;
    while i < text.len() {
        let first_ch = text[i..].chars().next().unwrap_or(' ');
        if first_ch.is_whitespace() || first_ch == '\u{fe0f}' || first_ch == '\u{200d}' {
            i += first_ch.len_utf8();
            prev_was_emoji = false;
            continue;
        }
        if !starters.contains(&first_ch) {
            i += first_ch.len_utf8();
            prev_was_emoji = false;
            continue;
        }
        let mut hit: Option<(usize, String)> = None;
        let max_len = 36.min(text.len() - i);
        for len in (1..=max_len).rev() {
            let end_idx = i + len;
            if !text.is_char_boundary(end_idx) {
                continue;
            }
            let slice = &text[i..end_idx];
            if slice.chars().next_back().is_some_and(char::is_whitespace) {
                continue;
            }
            // Không cắt đôi cụm grapheme có Variation Selector / ZWJ ở ngay phía sau.
            if text[end_idx..]
                .chars()
                .next()
                .is_some_and(|c| c == '\u{fe0f}' || c == '\u{200d}')
            {
                continue;
            }
            if slice.is_ascii() {
                if !is_emoji_sep_left(text, i, prev_was_emoji) {
                    continue;
                }
                let right_ok = match text[end_idx..].chars().next() {
                    Some(c) => c.is_whitespace(),
                    // Cuối nội dung: đổi ngay nếu không còn mã dài hơn bắt đầu bằng `slice`.
                    None => !map
                        .keys()
                        .any(|k| {
                            let kt = k.trim();
                            kt.len() > slice.len() && kt.starts_with(slice)
                        }),
                };
                if !right_ok {
                    continue;
                }
                let pos = emoji_lookup(map, slice).or_else(|| {
                    crate::emoji_shortcode::lookup_shortcode(slice)
                        .and_then(|uni| emoji_lookup(map, &uni))
                });
                if let Some(pos) = pos {
                    hit = Some((len, pos));
                    break;
                }
            } else if let Some(pos) = emoji_lookup(map, slice) {
                hit = Some((len, pos));
                break;
            }
        }
        if let Some((len, pos)) = hit {
            out.push((i..i + len, pos));
            i += len;
            prev_was_emoji = true;
        } else {
            i += first_ch.len_utf8();
            prev_was_emoji = false;
        }
    }
    out
}

pub fn find_composer_emoji_spans_with_map(
    text: &str,
    map: &HashMap<String, String>,
) -> Vec<(std::ops::Range<usize>, String)> {
    if text.is_empty() || map.is_empty() {
        return Vec::new();
    }
    let starters = build_emoji_starters(map);
    find_composer_emoji_spans_inner(text, map, &starters)
}

/// Tìm danh sách `(byte_range, sprite_pos)` cho ô soạn tin dựa trên bộ sprite Zalo đã nạp.
pub fn find_composer_emoji_spans(text: &str) -> Vec<(std::ops::Range<usize>, String)> {
    static EMOJI_STARTERS: OnceLock<std::collections::HashSet<char>> = OnceLock::new();
    if EMOJI_PACK
        .get()
        .map(|p| p.sprite.is_empty())
        .unwrap_or(true)
    {
        return Vec::new();
    }
    let Some(map) = EMOJI_MAP.get() else {
        return Vec::new();
    };
    let starters = EMOJI_STARTERS.get_or_init(|| build_emoji_starters(map));
    find_composer_emoji_spans_inner(text, map, starters)
}

pub async fn send_sticker(tid: &str, sid: i64, cid: i64, kind: i64) -> Result<(), String> {
    let res = core()
        .send_sticker(tid, sid, cid, Some(kind))
        .await
        .map(|_| ());
    if res.is_ok() {
        invalidate_thread_msg_cache(tid);
    }
    res
}

fn suggest_stickers_cache() -> &'static Mutex<HashMap<String, Vec<StickerHit>>> {
    static CACHE: OnceLock<Mutex<HashMap<String, Vec<StickerHit>>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Gợi ý sticker theo từ khoá (cache tối đa 120 từ khoá trong RAM — kể cả kết quả rỗng `[]`
/// để tránh spam API khi gõ từ động; trả tối đa 16 ứng viên cho composer ưu tiên bộ đã tải).
pub async fn suggest_stickers(keyword: &str) -> Vec<StickerHit> {
    let key = keyword.trim().to_lowercase();
    if key.is_empty() {
        return Vec::new();
    }
    let map = suggest_stickers_cache();
    if let Ok(g) = map.lock() {
        if let Some(hit) = g.get(&key) {
            return hit.clone();
        }
    }
    match search_stickers(&key).await {
        Ok(mut found) => {
            found.truncate(16);
            if let Ok(mut g) = map.lock() {
                if g.len() >= 120 {
                    g.clear();
                }
                g.insert(key, found.clone());
            }
            found
        }
        Err(_) => Vec::new(),
    }
}

/// Đọc ảnh cục bộ ra Data URI JPEG nhỏ gọn để xem trước trong trình Crop Avatar.
pub fn avatar_preview_data_uri(path: &str) -> Result<String, String> {
    let p = std::path::PathBuf::from(path);
    let (jpeg, _, _) = zalo_app::AppCore::crop_avatar_jpeg(&p, 1.0, 0.0, 0.0)?;
    use base64::Engine as _;
    let b64 = base64::engine::general_purpose::STANDARD.encode(&jpeg);
    Ok(format!("data:image/jpeg;base64,{b64}"))
}

/// Cắt ảnh đại diện theo `(zoom, off_x, off_y)` và tải lên Zalo (`/api/profile/upavatar`).
pub async fn upload_profile_avatar(
    path: &str,
    zoom: f32,
    off_x: f32,
    off_y: f32,
) -> Result<(), String> {
    core()
        .upload_profile_avatar(std::path::Path::new(path), zoom, off_x, off_y)
        .await
        .map(|_| ())
}

// ---------------------------------------------------------------------------
// Ảnh: tải thumbnail về bộ nhớ đệm cục bộ để hiển thị trực tiếp
// ---------------------------------------------------------------------------

/// Thời sống negative-cache của ảnh tải lỗi: 10 phút, backoff nhân đôi mỗi
/// lần fail liên tiếp, trần 60 phút. 404/banner chết không được fetch lại
/// mỗi lần re-render.
const IMG_FAIL_BASE_SECS: u64 = 600;
const IMG_FAIL_MAX_SECS: u64 = 3_600;

#[derive(Clone, Debug)]
struct ImageMemoEntry {
    /// `Some(uri)` đã tải xong (giữ vĩnh viễn); `None` = lần tải lỗi gần nhất.
    uri: Option<String>,
    /// Số lần fail liên tiếp (reset khi thành công) → tính TTL backoff.
    failures: u32,
    at: std::time::Instant,
}

/// Kết quả tra memo: `Ready` = đã biết kết quả (kể cả lỗi còn TTL) — không
/// fetch lại; `Miss` = phải tải.
enum ImgHit {
    Ready(Option<String>),
    Miss,
}

/// TTL của entry lỗi: 10' × 2^(failures-1), trần 60'. Entry thành công vĩnh viễn.
fn img_fail_ttl(failures: u32) -> u64 {
    let shift = failures.saturating_sub(1).min(3);
    (IMG_FAIL_BASE_SECS << shift).min(IMG_FAIL_MAX_SECS)
}

fn img_hit(map: &HashMap<String, ImageMemoEntry>, url: &str, now: std::time::Instant) -> ImgHit {
    let Some(entry) = map.get(url) else {
        return ImgHit::Miss;
    };
    match entry.uri {
        Some(_) => ImgHit::Ready(entry.uri.clone()),
        None => {
            let ttl = img_fail_ttl(entry.failures);
            if now.duration_since(entry.at).as_secs() < ttl {
                ImgHit::Ready(None)
            } else {
                ImgHit::Miss
            }
        }
    }
}

const IMAGE_CACHE_MAX_ENTRIES: usize = 512;

fn img_record(
    map: &mut HashMap<String, ImageMemoEntry>,
    url: &str,
    result: Option<String>,
    now: std::time::Instant,
) {
    if !map.contains_key(url) && map.len() >= IMAGE_CACHE_MAX_ENTRIES {
        let mut by_age: Vec<(String, std::time::Instant)> =
            map.iter().map(|(k, v)| (k.clone(), v.at)).collect();
        by_age.sort_by_key(|(_, at)| *at);
        let evict_count = (map.len() / 2).max(1);
        for (k, _) in by_age.into_iter().take(evict_count) {
            map.remove(&k);
        }
    }
    let failures = if result.is_some() {
        0
    } else {
        map.get(url).map(|e| e.failures + 1).unwrap_or(1)
    };
    map.insert(
        url.to_string(),
        ImageMemoEntry {
            uri: result,
            failures,
            at: now,
        },
    );
}

fn image_cache() -> &'static Mutex<HashMap<String, ImageMemoEntry>> {
    static CACHE: OnceLock<Mutex<HashMap<String, ImageMemoEntry>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Cache ảnh in-memory: URI thành công giữ vĩnh viễn (URL sticker/CDN là
/// bất biến), URL **lỗi** bị tạm chặn `FAIL_TTL_SECS` giây để một cell render
/// lại (đổi view, mở panel) không bắn lại request lỗi liên tục.
#[allow(dead_code)]
const FAIL_TTL_SECS: i64 = 60;

#[derive(Default)]
#[allow(dead_code)]
struct ImgCache {
    ok: HashMap<String, String>,
    fail: HashMap<String, i64>,
}

/// Pure helper giữ cho test cũ; `image_data_uri` dùng memo backoff ở trên.
#[allow(dead_code)]
fn img_fetch_decision(cache: &ImgCache, url: &str, now: i64) -> Result<Option<String>, ()> {
    if let Some(uri) = cache.ok.get(url) {
        return Ok(Some(uri.clone()));
    }
    if cache.fail.get(url).is_some_and(|until| *until > now) {
        return Ok(None);
    }
    Err(())
}

fn img_locks_map() -> &'static Mutex<HashMap<String, std::sync::Arc<tokio::sync::Mutex<()>>>> {
    static LOCKS: OnceLock<Mutex<HashMap<String, std::sync::Arc<tokio::sync::Mutex<()>>>>> =
        OnceLock::new();
    LOCKS.get_or_init(|| Mutex::new(HashMap::new()))
}

struct ImgLockLease {
    key: String,
    lock: std::sync::Arc<tokio::sync::Mutex<()>>,
}

impl Drop for ImgLockLease {
    fn drop(&mut self) {
        release_img_lock(&self.key, &self.lock);
    }
}

/// Khoá per-URL để hai `Img` cùng mount một URL không fetch song song 2 lần
/// (in-flight dedupe ngoài negative-cache). Tự dọn entry khỏi `LOCKS` khi lease cuối drop.
fn img_lock(url: &str) -> ImgLockLease {
    let mut guard = img_locks_map().lock().expect("img lock map");
    let lock = guard
        .entry(url.to_string())
        .or_insert_with(|| std::sync::Arc::new(tokio::sync::Mutex::new(())))
        .clone();
    ImgLockLease {
        key: url.to_string(),
        lock,
    }
}

fn release_img_lock(key: &str, lock: &std::sync::Arc<tokio::sync::Mutex<()>>) {
    if let Ok(mut guard) = img_locks_map().lock() {
        if let Some(existing) = guard.get(key) {
            if std::sync::Arc::ptr_eq(existing, lock)
                && std::sync::Arc::strong_count(existing) <= 2
            {
                guard.remove(key);
            }
        }
    }
}

/// Bucket cỡ ảnh tách biệt hoàn toàn để ảnh preview trong bubble KHÔNG BAO GIỜ ghi đè
/// ảnh gốc sắc nét trong Lightbox (kể cả khi `thumb == href` trên CDN `photo-stal-*`):
/// - `0`         → `"orig"` (độ phân giải gốc 100%, dùng cho Lightbox)
/// - `1..=560`   → `"s"`    (avatar, sticker, filmstrip, grid nhỏ)
/// - `561..=1080`→ `"m"`    (ảnh preview trong chat bubble, vd 720 / 960px)
/// - `> 1080`    → `"l"`    (cỡ lớn có giới hạn chiều ngang)
pub fn img_bucket(width: u32) -> &'static str {
    if width == 0 {
        "orig"
    } else if width <= 560 {
        "s"
    } else if width <= 1080 {
        "m"
    } else {
        "l"
    }
}

/// Khoá cache ảnh RAM: giữ nguyên query nhận diện tài nguyên (`eid`, `size`, `id`, `sid`, `cid`, `version`...)
/// để MỌI sticker `.../webpc?eid=<ID>&size=130` có khóa riêng (KHÔNG đụng cùng 1 con vịt!),
/// chỉ loại bỏ các tham số chữ ký tạm (`key`, `time`, `t`, `ts`, `expires`, `sig`, `token`, `_`) để avatar
/// ký lại vẫn trúng cache. Khớp hoàn toàn với `crates/zalo-app/src/media.rs::cache_key`.
pub(crate) fn img_cache_key(url: &str, width: u32) -> String {
    let mut parts = url.splitn(2, '?');
    let base = parts.next().unwrap_or(url);
    let kept = match parts.next() {
        Some(q) if !q.is_empty() => {
            let mut pairs: Vec<&str> = q
                .split('&')
                .filter(|pair| !pair.is_empty())
                .filter(|pair| {
                    let k = pair.split('=').next().unwrap_or("").to_ascii_lowercase();
                    !matches!(
                        k.as_str(),
                        "key" | "time" | "t" | "ts" | "expires" | "expire" | "sig" | "signature" | "token" | "_"
                    )
                })
                .collect();
            pairs.sort_unstable();
            pairs.join("&")
        }
        _ => String::new(),
    };
    if kept.is_empty() {
        format!("{base}#{}", img_bucket(width))
    } else {
        format!("{base}?{kept}#{}", img_bucket(width))
    }
}

/// Tải URL ảnh Zalo (chỉ host CDN hợp lệ) → `/zasset/thumb/<file>` (trên Desktop)
/// hoặc `data:image/png;base64,...` (khi chạy unit test độc lập).
/// Kết quả được cache theo URL; LỖI cũng được ghi negative-cache với TTL
/// backoff (10' → 60') để 404 không bị fetch lại mỗi lần re-render; request
/// đồng thời cùng URL gộp lại qua lock per-URL.
pub async fn image_data_uri(url: &str, width: u32) -> Option<String> {
    let url = url.trim();
    if url.is_empty() {
        return None;
    }
    if url.starts_with("data:") || url.starts_with("zasset://") || url.starts_with("/zasset/") {
        return Some(url.to_string());
    }
    if !url.starts_with("https://") || url.split('?').next().unwrap_or(url).ends_with("/default") {
        return None;
    }
    let key = img_cache_key(url, width);
    if let Ok(cache) = image_cache().lock() {
        match img_hit(&cache, &key, std::time::Instant::now()) {
            ImgHit::Ready(uri) => return uri,
            ImgHit::Miss => {}
        }
    }

    let lease = img_lock(&key);
    let _guard = lease.lock.lock().await;
    // Re-check sau khi giành được lock: request chờ phía sau nhận kết quả
    // của request đầu thay vì fetch lại.
    if let Ok(cache) = image_cache().lock() {
        match img_hit(&cache, &key, std::time::Instant::now()) {
            ImgHit::Ready(uri) => return uri,
            ImgHit::Miss => {}
        }
    }

    let result = match core().photo_thumb(url, width).await {
        Ok(path) => {
            if zasset_enabled() {
                path.file_name()
                    .and_then(|n| n.to_str())
                    .map(|name| format!("zasset://localhost/thumb/{name}"))
            } else {
                tokio::fs::read(&path).await.ok().map(|bytes| {
                    let mut out = String::from("data:image/png;base64,");
                    base64::engine::general_purpose::STANDARD.encode_string(bytes, &mut out);
                    out
                })
            }
        }
        Err(e) => {
            eprintln!("[img] {e}: {url}");
            None
        }
    };
    if let Ok(mut cache) = image_cache().lock() {
        img_record(&mut cache, &key, result.clone(), std::time::Instant::now());
    }
    result
}

// ---------------------------------------------------------------------------
// Helper parse
// ---------------------------------------------------------------------------

fn num_or_str_str(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.trim().to_string(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

/// Preview ngắn cho danh sách hội thoại.
/// Định dạng preview tin cuối kèm tiền tố người gửi (`Bạn: ...` hoặc `<Tên>: ...` cho nhóm).
pub fn format_msg_preview(is_group: bool, m: &Message) -> String {
    let base = preview_text(m);
    let body = base.trim();
    if body.is_empty() {
        return String::new();
    }
    if m.mine {
        if body.starts_with("Bạn:") || body.starts_with("You:") {
            body.to_string()
        } else {
            format!("Bạn: {body}")
        }
    } else if is_group {
        let s = m.sender.trim();
        let is_raw_gid = s.len() == 32
            && s.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit());
        let is_raw_uid = s.len() >= 6 && s.bytes().all(|b| b.is_ascii_digit());
        if !s.is_empty() && !is_raw_gid && !is_raw_uid && !body.starts_with(&format!("{s}:")) {
            format!("{s}: {body}")
        } else {
            body.to_string()
        }
    } else {
        body.to_string()
    }
}

/// Nhận diện chuỗi Base64 chuẩn (RFC 4648) chứa gói mã hoá đầu cuối Zalo (Signal Protocol v3):
/// - Double Ratchet (`0x0a 0x21`): header `[0x00..=0x03, 0x33, 0x0A, 0x21]` (ratchet key 33 byte), tối thiểu 48 byte giải mã.
/// - PreKeySignalMessage (`0x08`): header `[0x00..=0x03, 0x33, 0x08, ..]`, tối thiểu 64 byte giải mã.
pub fn is_e2ee_ciphertext(s: &str) -> bool {
    let trimmed = s.trim();
    if trimmed.len() < 64 || !trimmed.len().is_multiple_of(4) {
        return false;
    }
    let Ok(decoded) = base64::engine::general_purpose::STANDARD.decode(trimmed) else {
        return false;
    };
    if decoded.len() < 48 {
        return false;
    }
    let b0 = decoded[0];
    let b1 = decoded[1];
    let b2 = decoded[2];
    let b3 = decoded[3];
    b0 <= 0x03
        && b1 == 0x33
        && ((b2 == 0x0a && b3 == 0x21) || (b2 == 0x08 && decoded.len() >= 64))
}

/// Kiểm tra tin nhắn có chứa payload mã hoá đầu cuối (E2EE) chưa giải mã được hay không
/// (áp dụng cho cả tin chữ lẫn tệp/ảnh E2EE).
pub fn is_e2ee_message(m: &Message) -> bool {
    if is_e2ee_ciphertext(&m.text) {
        return true;
    }
    if let Some(att) = m.attachment.as_ref() {
        if is_e2ee_ciphertext(&att.title)
            || is_e2ee_ciphertext(&att.url)
            || is_e2ee_ciphertext(&att.href)
        {
            return true;
        }
    }
    false
}

pub fn preview_text(m: &Message) -> String {
    if is_e2ee_message(m) {
        return "[Tin nhắn mã hoá đầu cuối]".to_string();
    }
    let t_clean = m.text.trim();
    let label: String = match m.kind.as_str() {
        "chat.undo" => "Tin nhắn đã được thu hồi".to_string(),
        "chat.photo" => {
            if !t_clean.is_empty() && !matches!(t_clean, "[Ảnh]" | "[Hình ảnh]" | "[Tin nhắn]") {
                t_clean.chars().take(120).collect()
            } else {
                "[Ảnh]".to_string()
            }
        }
        "chat.gif" => "[GIF]".to_string(),
        "chat.video" | "chat.video.msg" => "[Video]".to_string(),
        "chat.sticker" => "[Sticker]".to_string(),
        "share.file" | "chat.file" => {
            if !t_clean.is_empty() && !matches!(t_clean, "[Tệp]" | "[Tập tin]" | "[Tin nhắn]") {
                t_clean.chars().take(120).collect()
            } else if let Some(title) = m
                .attachment
                .as_ref()
                .map(|a| a.title.trim())
                .filter(|s| !s.is_empty())
            {
                title.chars().take(120).collect()
            } else {
                "[Tệp]".to_string()
            }
        }
        "chat.voice" | "chat.voice.msg" => "[Tin nhắn thoại]".to_string(),
        "chat.location" | "chat.location.new" => "[Vị trí]".to_string(),
        "chat.contact" | "chat.vcard" => {
            if let Some(name) = m
                .attachment
                .as_ref()
                .map(|a| a.title.trim())
                .filter(|s| !s.is_empty() && *s != "Danh thiếp" && *s != "[Danh thiếp]")
            {
                format!("[Danh thiếp] {name}")
            } else {
                "[Danh thiếp]".to_string()
            }
        }
        "chat.recommended" => {
            if let Some(a) = m.attachment.as_ref().filter(|a| a.kind == "contact") {
                let name = a.title.trim();
                if !name.is_empty() && name != "Danh thiếp" && name != "[Danh thiếp]" {
                    format!("[Danh thiếp] {name}")
                } else {
                    "[Danh thiếp]".to_string()
                }
            } else if m.raw.contains("recommened.user") || m.raw.contains("recommend.user") {
                "[Danh thiếp]".to_string()
            } else if let Some(a) = m.attachment.as_ref().filter(|a| a.kind == "bank") {
                let d = a.detail.trim();
                if !d.is_empty() && !looks_like_raw_json(d) {
                    format!("[Ngân hàng] {}", d.chars().take(80).collect::<String>())
                } else {
                    "[Tài khoản ngân hàng]".to_string()
                }
            } else if m.raw.contains("zinstant.bankcard") {
                "[Tài khoản ngân hàng]".to_string()
            } else if m.raw.contains("recommened.link")
                || m.attachment.as_ref().is_some_and(|a| a.kind == "link")
            {
                "[Liên kết]".to_string()
            } else if let Some(a) = m.attachment.as_ref().filter(|a| a.kind == "call") {
                let dl = a.detail.to_lowercase();
                let is_video = dl.contains("|video");
                let is_group = dl.contains("groupcall");
                if dl.contains("misscall") {
                    if is_video {
                        "Cuộc gọi video nhỡ".to_string()
                    } else {
                        "Cuộc gọi nhỡ".to_string()
                    }
                } else if is_group {
                    if is_video {
                        "Cuộc gọi video nhóm".to_string()
                    } else {
                        "Cuộc gọi nhóm".to_string()
                    }
                } else if is_video {
                    "Cuộc gọi video".to_string()
                } else {
                    "Cuộc gọi thoại".to_string()
                }
            } else {
                "[Cuộc gọi]".to_string()
            }
        }
        _ => String::new(),
    };
    if !label.is_empty() {
        return label;
    }
    let t = m.text.trim();
    let is_plain_text_kind = m.kind.is_empty() || m.kind == "webchat";
    if !t.is_empty() && t != "[Tin nhắn]" && (is_plain_text_kind || !looks_like_raw_json(t)) {
        return t.chars().take(120).collect();
    }
    // OA/ZInstant: text gốc thường rỗng → dùng title/subtitle/đoạn đầu của
    // model rich (bản địa vi/en/my đã fill `%1$s`) thay vì "[Tin nhắn]".
    if let Some(rich) = &m.rich {
        if !rich.title.trim().is_empty() {
            return collapse_preview(&rich.title);
        }
        if !rich.subtitle.trim().is_empty() {
            return collapse_preview(&rich.subtitle);
        }
        for block in &rich.blocks {
            let t = match block {
                zalo_app::rich::RichBlock::Paragraph(i)
                | zalo_app::rich::RichBlock::Heading(i) => i.plain(),
                _ => continue,
            };
            if !t.trim().is_empty() {
                return collapse_preview(&t);
            }
        }
    }
    "[Tin nhắn]".to_string()
}

fn collapse_preview(s: &str) -> String {
    let t = s.trim();
    if t.chars().count() > 120 {
        t.chars().take(120).collect()
    } else {
        t.to_string()
    }
}

/// Mã reaction của Zalo → emoji để hiện chip.
pub fn reaction_emoji(code: &str) -> &'static str {
    match code {
        "/-heart" | "❤" | "❤️" => "❤️",
        "/-strong" | "👍" => "👍",
        "/-weak" | "👎" => "👎",
        ":')" | ":>" | "😂" => "😆",
        ":o" | "😮" => "😮",
        ":-(( " | ":-(" | "😢" => "😢",
        ":-h" | "😡" => "😡",
        _ => "♥",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sort_threads_giu_thu_tu_ghim_va_tin_moi_nhat() {
        let mut list = vec![
            Thread {
                id: "u_old".into(),
                name: "Cũ".into(),
                last_ts: 1000,
                ..Default::default()
            },
            Thread {
                id: "u_pin2".into(),
                name: "Ghim 2".into(),
                pinned: true,
                pin_order: Some(1),
                last_ts: 9000,
                ..Default::default()
            },
            Thread {
                id: "u_new".into(),
                name: "Mới nhất".into(),
                last_ts: 5000,
                ..Default::default()
            },
            Thread {
                id: "u_pin1".into(),
                name: "Ghim 1".into(),
                pinned: true,
                pin_order: Some(0),
                last_ts: 0,
                ..Default::default()
            },
        ];
        sort_threads(&mut list);
        let ids: Vec<&str> = list.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(ids, vec!["u_pin1", "u_pin2", "u_new", "u_old"]);
    }

    #[test]
    fn parse_tin_anh_va_reaction() {
        let row = json!({
            "from": "them",
            "text": "[Hình ảnh]",
            "sender": "An",
            "ts": 1700000000,
            "msg_type": "chat.photo",
            "content": r#"{"thumb":"https://s120-ava-talk.zadn.vn/a.jpg","href":"https://s120-ava-talk.zadn.vn/b.jpg"}"#,
            "msgId": "111",
            "cliMsgId": "222",
            "starred": true,
            "reactions": {"/-strong": ["u1", "u2"], "/-heart": ["u3"]},
            "reaction_users": {"u1": "An", "u2": "Binh", "u3": "Chi"},
        });
        let m = message_from_row(&row);
        assert_eq!(m.kind, "chat.photo");
        assert!(!m.mine);
        assert!(m.starred);
        let a = m.attachment.expect("phải có ảnh");
        assert_eq!(a.kind, "image");
        assert_eq!(a.url, "https://s120-ava-talk.zadn.vn/a.jpg");
        assert_eq!(m.reactions.len(), 2);
        assert_eq!(m.reactions[0].count, 2);
        assert_eq!(m.reactions[0].emoji, "👍");
        assert_eq!(m.reactions[0].users, "An, Binh");
    }

    #[test]
    fn parse_tin_sticker() {
        let row = json!({
            "from": "me", "text": "[Sticker]", "sender": "", "ts": 1,
            "msg_type": "chat.sticker",
            "content": r#"{"id":12345,"catId":678,"type":7}"#,
            "msgId": "", "cliMsgId": "1",
        });
        let m = message_from_row(&row);
        assert_eq!(m.sticker, Some((12345, 678)));
        assert_eq!(m.id, "1");
    }

    #[test]
    fn parse_reminder_dang_object_va_array() {
        let arr = json!({"data":[{"reminderId":"r1","emoji":"⏰","startTime":10,"params":"{\"title\":\"hop\"}"}]});
        assert_eq!(arr_of(&arr, "data").len(), 1);
    }

    #[test]
    fn me_profile_map_du_se_dat_ten() {
        let v = json!({"uid": "u1", "global": "g1", "name": "An", "avatar": "a.png", "status": "hi"});
        let me = me_profile_from(&v);
        assert_eq!(me.uid, "u1");
        assert_eq!(me.name, "An");
        assert_eq!(me.avatar, "a.png");
        assert_eq!(me.status, "hi");
        assert_eq!(me.global, "g1");
        // Thiếu trường → rỗng, KHÔNG lấy uid làm tên (UI fallback chữ cái).
        let me = me_profile_from(&json!({"uid": "u2"}));
        assert_eq!(me.uid, "u2");
        assert_eq!(me.name, "");
        assert_eq!(me.avatar, "");
        assert_eq!(me.status, "");
    }

    #[test]
    fn webcontent_oa_co_rich_model() {
        // Row y hệt shape DB: content JSON, params là chuỗi escape lồng.
        let content = json!({
            "params": json!({
                "customMsg": {"msg": {"vi": "Cảm ơn %1$s đã quan tâm"}},
                "highLightsV2": [{"dpn": "An"}]
            })
            .to_string()
        })
        .to_string();
        let row = json!({
            "from": "them", "text": "[Tin nhắn]", "sender": "OA", "ts": 5,
            "msg_type": "chat.webcontent", "content": content,
            "msgId": "9", "cliMsgId": "9",
        });
        let m = message_from_row(&row);
        let rich = m.rich.expect("webcontent OA phải có rich model");
        let zalo_app::rich::RichBlock::Paragraph(p) = &rich.blocks[0] else {
            panic!("sai block: {:?}", rich.blocks);
        };
        assert_eq!(p.plain(), "Cảm ơn An đã quan tâm");
        // Text trần (webchat thường) → không rich, giữ bubble text.
        let plain = json!({
            "from": "me", "text": "xin chào", "sender": "", "ts": 6,
            "msg_type": "webchat", "content": "xin chào", "msgId": "10", "cliMsgId": "10",
        });
        assert!(message_from_row(&plain).rich.is_none());
    }

    #[test]
    fn webcontent_content_whitespace_va_zinstant_co_rich() {
        // Content thụt khoảng trắng (WS push lưu qua live.rs) vẫn decode.
        let content = "  ".to_string()
            + &json!({"description": "Thiệp mời họp nhóm", "params": "{\"item\":\"{\\\"data_url\\\":\\\"https://h.zdn.vn/x\\\"}\"}"})
                .to_string();
        let row = json!({
            "from": "them", "text": "[Tin nhắn]", "sender": "OA", "ts": 7,
            "msg_type": "chat.webcontent.v2", "content": content,
            "msgId": "11", "cliMsgId": "11",
        });
        let m = message_from_row(&row);
        let rich = m.rich.expect("whitespace không được làm mất rich");
        assert_eq!(rich.subtitle, "Thiệp mời họp nhóm");
        assert_eq!(rich.data_url, "https://h.zdn.vn/x");
        assert!(rich.renderable());
    }

    #[test]
    fn thread_parse_member_count_and_group_flags() {
        let v = json!({
            "id": "2000000000000000001", "name": "Dự án Zalux", "last": "họp lúc 9h",
            "group": true, "member": 7, "unread": 2, "lastTs": 1,
            "pinned": false, "muted": false, "hidden": false,
        });
        let t = thread_from_value(&v, &[], &[]);
        assert!(t.group);
        assert_eq!(t.member, 7, "sĩ số persist phải đi tới header nhóm");
        assert_eq!(t.name, "Dự án Zalux");
        assert!(!t.oa && !t.cloud && !t.derived);
        // Ghim theo prefix `g` cho nhóm (server pin list dùng `g<gid>`).
        let t = thread_from_value(&v, &["g2000000000000000001".to_string()], &[]);
        assert!(t.pinned, "ghim qua prefix g phải khớp nhóm");
        // Sĩ số nhóm vắng → 0 (header fallback "Nhóm").
        let t = thread_from_value(
            &json!({"id": "u1", "name": "An", "group": false}),
            &[],
            &[],
        );
        assert_eq!(t.member, 0);
        assert!(!t.group);
    }

    #[test]
    fn sticker_url_dung_cdn_zalo() {
        assert!(sticker_url(1, 130).contains("zalo-api.zadn.vn"));
        // Shape chính xác (sticker-re.md): GET .../sticker/webpc?eid=<id>&size=<size>.
        assert_eq!(
            sticker_url(12345, 130),
            "https://zalo-api.zadn.vn/api/emoticon/sticker/webpc?eid=12345&size=130"
        );
        assert_eq!(
            sticker_url(9, 100),
            "https://zalo-api.zadn.vn/api/emoticon/sticker/webpc?eid=9&size=100"
        );
    }

    #[test]
    fn merge_packs_dedupes_no_double_count() {
        let saved = vec![
            StickerPack { id: 3, name: "Ba".into(), icon: "i3".into(), price: 0, total: 3, ..Default::default() },
            StickerPack { id: 1, name: "Một".into(), icon: "i1".into(), price: 0, total: 1, ..Default::default() },
        ];
        let owned = [1, 2, 0, -5]; // 1 trùng saved, 0/âm bỏ
        let store = vec![
            StickerPack { id: 2, name: "Hai".into(), icon: "i2".into(), price: 0, total: 2, ..Default::default() },
            StickerPack { id: 1, name: "Hai-mỉa-mai".into(), icon: String::new(), price: 0, total: 0, ..Default::default() },
        ];
        let out = merge_packs(&saved, &owned, &store);
        // Mỗi id đếm đúng 1 lần: saved(3,1) + owned(2) → tổng 3, không trùng.
        let ids: Vec<i64> = out.iter().map(|p| p.id).collect();
        assert_eq!(ids, vec![3, 1, 2]);
        assert_eq!(out.len(), 3, "không đếm đôi bộ trùng");
        // Meta của owned mượn từ kho (không ghi đè bộ đã lưu trước đó).
        assert_eq!(out[2].name, "Hai");
        assert_eq!(out[2].icon, "i2");
    }

    #[test]
    fn merge_packs_owned_thieu_ten_duoc_danh_so() {
        let owned = [77];
        let out = merge_packs(&[], &owned, &[]);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].name, "Bộ 77");
        assert!(out[0].icon.is_empty());
    }

    #[test]
    fn merge_packs_bo_sung_meta_placeholder_tu_kho() {
        // Bộ lưu khi kho chưa nạp: tên placeholder "Bộ 9", icon trống.
        let saved = vec![StickerPack {
            id: 9,
            name: "Bộ 9".into(),
            ..Default::default()
        }];
        let store = vec![StickerPack {
            id: 9,
            name: "Mèo Cảnh".into(),
            icon: "https://i9".into(),
            total: 24,
            ..Default::default()
        }];
        let out = merge_packs(&saved, &[], &store);
        assert_eq!(out.len(), 1);
        // Tên/icon/total được BỔ SUNG từ kho đúng id — không còn "Bộ 9" mồ côi.
        assert_eq!(out[0].name, "Mèo Cảnh");
        assert_eq!(out[0].icon, "https://i9");
        assert_eq!(out[0].total, 24);
        // Tên thật của bộ đã lưu → giữ nguyên, không bị kho ghi đè.
        let real = vec![StickerPack {
            id: 9,
            name: "Tên đã lưu".into(),
            icon: "old".into(),
            total: 5,
            ..Default::default()
        }];
        let out = merge_packs(&real, &[], &store);
        assert_eq!(out[0].name, "Tên đã lưu");
        assert_eq!(out[0].total, 5);
        // Kho không có meta → vẫn fallback "Bộ {id}".
        let out = merge_packs(&saved, &[], &[]);
        assert_eq!(out[0].name, "Bộ 9");
    }

    #[test]
    fn recent_king_serde_roundtrip_giu_type_goc() {
        // File cũ không có kind → default 0; file mới giữ type gốc.
        let txt = r#"{"packs":[],"recent":[{"id":5,"cat_id":9},{"id":6,"cat_id":9,"kind":2}]}"#;
        let f = packs_file_from_json(txt).expect("parse recent");
        assert_eq!(f.recent[0].kind, 0, "file cũ default 0");
        assert_eq!(f.recent[1].kind, 2);
        let txt2 = serde_json::to_string(&f).unwrap();
        let f2 = packs_file_from_json(&txt2).expect("roundtrip");
        assert_eq!(f2.recent[1].kind, 2, "kind sống qua persist");
    }

    #[test]
    fn gif_preview_dung_file_gif_thay_thumb_p() {
        // Server trả thumb `.p` + href `.gif`: bubble
        // phải render chính file .gif để giữ animation.
        let row = json!({
            "from": "them", "text": "[GIF]", "sender": "An", "ts": 1,
            "msg_type": "chat.gif",
            "content": r#"{"thumb":"https://s120-ava-talk.zadn.vn/g.p","href":"https://s120-ava-talk.zadn.vn/g.gif"}"#,
            "msgId": "1", "cliMsgId": "2",
        });
        let m = message_from_row(&row);
        let a = m.attachment.expect("phải có attachment");
        assert_eq!(a.kind, "gif");
        assert_eq!(a.url, "https://s120-ava-talk.zadn.vn/g.gif");
        assert_eq!(
            a.thumb, a.url,
            "preview phải là file .gif, không phải thumb .p"
        );
        // Ảnh thường: thumb giữ nguyên (không dính nhánh gif).
        let photo = json!({
            "from": "them", "text": "[Ảnh]", "sender": "", "ts": 1,
            "msg_type": "chat.photo",
            "content": r#"{"thumb":"https://s120-ava-talk.zadn.vn/a.jpg","href":"https://s120-ava-talk.zadn.vn/b.jpg"}"#,
            "msgId": "3", "cliMsgId": "4",
        });
        let m = message_from_row(&photo);
        let a = m.attachment.expect("phải có attachment");
        assert_eq!(a.kind, "image");
        assert_eq!(a.thumb, "https://s120-ava-talk.zadn.vn/a.jpg");
    }

    // --- sprite: chọn asset nét + background-size theo lưới map ---

    fn png_bytes(w: u32, h: u32) -> Vec<u8> {
        let mut v = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A].to_vec();
        v.extend(13u32.to_be_bytes());
        v.extend(b"IHDR");
        v.extend(w.to_be_bytes());
        v.extend(h.to_be_bytes());
        v.extend([8u8, 6, 0, 0, 0]);
        v.extend([0u8; 4]);
        v
    }

    fn webp_vp8x_bytes(w: u32, h: u32) -> Vec<u8> {
        let mut v = b"RIFF\x00\x00\x00\x00WEBPVP8X".to_vec();
        v.extend(10u32.to_le_bytes());
        v.extend([0u8; 4]);
        let enc = |n: u32| [n as u8, (n >> 8) as u8, (n >> 16) as u8];
        v.extend(enc(w - 1));
        v.extend(enc(h - 1));
        v
    }

    fn webp_vp8l_bytes(w: u32, h: u32) -> Vec<u8> {
        let mut v = b"RIFF\x00\x00\x00\x00WEBPVP8L".to_vec();
        v.extend(5u32.to_le_bytes());
        v.push(0x2F);
        let wb = (w - 1) as u16;
        let hb = (h - 1) as u16;
        let b0 = wb as u8;
        let b1 = ((wb >> 8) as u8 & 0x3F) | ((hb as u8 & 0x3) << 6);
        let b2 = ((hb >> 2) & 0xFF) as u8;
        let b3 = ((hb >> 10) & 0x0F) as u8;
        v.extend([b0, b1, b2, b3]);
        v
    }

    #[test]
    fn image_dims_doc_dung_png_va_webp() {
        assert_eq!(image_dims(&png_bytes(3264, 2624)), Some((3264, 2624)));
        assert_eq!(image_dims(&webp_vp8x_bytes(683, 549)), Some((683, 549)));
        assert_eq!(image_dims(&webp_vp8l_bytes(683, 549)), Some((683, 549)));
        // Header sai / file rỗng → None.
        assert_eq!(image_dims(b"not an image"), None);
        assert_eq!(image_dims(&[]), None);
    }

    #[test]
    fn sprite_chon_ban_phan_giai_cao_nhat() {
        // webp 683×549 (bản thu nhỏ) đứng trước png 3264×2624 → chọn PNG.
        let cands = vec![
            ("image/webp".to_string(), webp_vp8x_bytes(683, 549)),
            ("image/png".to_string(), png_bytes(3264, 2624)),
        ];
        let (i, mime, dims) = pick_sprite_asset(&cands).expect("chọn được");
        assert_eq!(i, 1, "PNG 3264×2624 thắng webp thu nhỏ");
        assert_eq!(mime, "image/png");
        assert_eq!(dims, (3264, 2624));
        // Không đọc được dims ở bản nào → dùng bản đọc được đầu tiên.
        let cands = vec![("image/png".to_string(), b"junk".to_vec())];
        assert!(pick_sprite_asset(&cands).is_some());
        assert!(pick_sprite_asset(&[]).is_none());
    }

    #[test]
    fn sprite_grid_va_bg_size_theo_map() {
        // Map chuẩn Zalo: 51 cột (bước x 2%), 41 hàng (bước y 2.5%).
        let mut entries: Vec<EmojiEntry> = Vec::new();
        for col in 0..51usize {
            for row in 0..41usize {
                entries.push(EmojiEntry {
                    code: format!("e{col}-{row}"),
                    pos: format!("{}% {}%", col as f64 * 2.0, row as f64 * 2.5),
                    index: entries.len() + 1,
                });
            }
        }
        let (cols, rows) = sprite_grid(&entries);
        assert_eq!(cols, 51);
        assert_eq!(rows, 41);
        assert_eq!(sprite_bg_size(51), "5100% auto");
        // Lưới 4 cột (bước 100/3 %) → background-size 400%.
        let small: Vec<EmojiEntry> = [0.0, 100.0 / 3.0, 200.0 / 3.0, 100.0]
            .iter()
            .map(|x| EmojiEntry {
                code: "e".into(),
                pos: format!("{x}% 0%"),
                index: 1,
            })
            .collect();
        let (cols, _) = sprite_grid(&small);
        assert_eq!(cols, 4);
        assert_eq!(sprite_bg_size(4), "400% auto");
        // Map trống → fallback lưới Zalo hiện hành.
        assert_eq!(sprite_grid(&[]), (51, 41));
        // 1 cột → không chia 0.
        assert_eq!(sprite_bg_size(1), "5100% auto");
    }

    #[test]
    fn sprite_map_that_va_asset_giong_nhau_51_cot_64px() {
        // Map THẬT của repo + asset THẬT: lưới suy từ map (51 cột) phải khớp
        // kích thước asset (3264×2624 → ô vuông 64px). Đây là契约 giữa map,
        // asset và background-size sinh ra — kéo lệch là emoji lệch ô.
        let map = include_str!("../ui/assets/emoji-map.json");
        let v: Value = serde_json::from_str(map).expect("map json");
        let entries: Vec<EmojiEntry> = v
            .as_object()
            .expect("map object")
            .into_iter()
            .enumerate()
            .map(|(i, (code, pos))| EmojiEntry {
                code: code.clone(),
                pos: pos.as_str().unwrap_or_default().to_string(),
                index: i + 1,
            })
            .collect();
        let (cols, rows) = sprite_grid(&entries);
        assert_eq!(cols, 51, "số cột suy từ map phải là 51");
        assert_eq!(rows, 41);
        // Asset gốc: PNG 3264×2624 → 3264/51 = 64 = 2624/41 (ô vuông).
        let png = include_bytes!("../ui/assets/emoji-sprite.png");
        let (w, h) = image_dims(png).expect("png dims");
        assert_eq!((w, h), (3264, 2624));
        assert_eq!(
            sprite_bg_size(cols),
            "5100% auto",
            "bg-size khớp công thức 100×cols"
        );
        // WebP thu nhỏ (683×549) cùng lưới nhưng bị loại khi có PNG.
        let webp = include_bytes!("../ui/assets/emoji-sprite.webp");
        assert_eq!(image_dims(webp), Some((683, 549)));
    }

    #[test]
    fn emoji_lookup_khop_goc_va_trim() {
        // Map Zalo hiện hành: khoá KHÔNG kèm space (":-(("), server trả mã
        // kèm space cuối → trim khớp.
        let mut map = HashMap::new();
        map.insert(":-((".to_string(), "84% 2.5%".to_string());
        map.insert("/-heart".to_string(), "84% 72.5%".to_string());
        // Bản map kèm space cuối (biến thể dữ liệu) → khớp cả 2 hướng.
        let mut spaced = HashMap::new();
        spaced.insert(":-(( ".to_string(), "84% 2.5%".to_string());
        for m in [&map, &spaced] {
            assert_eq!(
                emoji_lookup(m, ":-(( ").as_deref(),
                Some("84% 2.5%"),
                "mã server kèm space vẫn khớp"
            );
            assert_eq!(
                emoji_lookup(m, ":-((").as_deref(),
                Some("84% 2.5%"),
                "mã trim khớp map 2 kiểu khoá"
            );
        }
        assert_eq!(
            emoji_lookup(&map, "/-heart").as_deref(),
            Some("84% 72.5%")
        );
        // Mã lạ / rỗng / vị trí rỗng → None (caller fallback unicode).
        assert_eq!(emoji_lookup(&map, "/-kiss2"), None);
        assert_eq!(emoji_lookup(&map, ""), None);
        assert_eq!(emoji_lookup(&map, ":- (("), None, "chỉ trim mép");
        let mut m2 = HashMap::new();
        m2.insert("x".to_string(), "  ".to_string());
        assert_eq!(emoji_lookup(&m2, "x"), None, "pos rỗng coi như không có");
    }

    #[test]
    fn toggle_pack_khong_tao_ban_trung() {
        let pack = StickerPack { id: 5, name: "Năm".into(), ..Default::default() };
        // Chưa có → thêm 1 lần.
        let (list, added) = toggle_pack_in_list(Vec::new(), &pack);
        assert!(added);
        assert_eq!(list.len(), 1);
        // Toggle lần nữa (đã có) → xoá, không nhân đôi.
        let (list, added) = toggle_pack_in_list(list, &pack);
        assert!(!added);
        assert!(list.is_empty());
        // Thêm 2 lần liên tiếp vẫn chỉ 1 bản ghi.
        let (list, _) = toggle_pack_in_list(Vec::new(), &pack);
        let (list, added) = toggle_pack_in_list(list, &pack);
        assert!(!added, "đã có sẵn → toggle là xoá, không thêm bản ghi thứ hai");
        assert!(list.is_empty());
    }

    #[test]
    fn recent_dedupes_cap_24_moi_nhat_len_dau() {
        let mut list = Vec::new();
        for id in 1..=30 {
            list = note_recent_in_list(list, id, 100 + id, 7);
        }
        assert_eq!(list.len(), 24, "cap 24 như Zalo");
        assert_eq!(list[0].id, 30, "mới nhất lên đầu");
        assert_eq!(list[23].id, 7);
        // Dùng lại sticker cũ → về đầu, không nhân đôi.
        let len = list.len();
        list = note_recent_in_list(list, 22, 122, 2);
        assert_eq!(list.len(), len, "không double count");
        assert_eq!(list[0].id, 22);
        assert_eq!(list[0].kind, 2, "type gốc được giữ để gửi lại đúng loại");
        // id rác bỏ qua.
        assert_eq!(note_recent_in_list(list.clone(), 0, 0, 7), list);
        assert_eq!(note_recent_in_list(list, -3, 0, 7).len(), 24);
    }

    #[test]
    fn packs_file_doc_cu_ca_dinh_dang_cu_va_moi() {
        // Định dạng cũ: mảng Vec<StickerPack>.
        let old = r#"[{"id": 10, "name": "Mèo", "icon": "i.png"}]"#;
        let f = packs_file_from_json(old).expect("parse mảng cũ");
        assert_eq!(f.packs.len(), 1);
        assert_eq!(f.packs[0].id, 10);
        assert!(f.recent.is_empty());
        // Định dạng v2: object packs + recent.
        let new = r#"{
            "packs": [{"id": 11, "name": "Chó", "icon": "", "price": 0, "total": 0}],
            "recent": [{"id": 5, "cat_id": 9}]
        }"#;
        let f = packs_file_from_json(new).expect("parse v2");
        assert_eq!(f.packs[0].id, 11);
        assert_eq!(f.recent.len(), 1);
        assert_eq!(f.recent[0].cat_id, 9);
        // Rác: id <= 0 và bản ghi trùng bị lọc.
        let bad = r#"[
            {"id": 0, "name": "a"}, {"id": -1, "name": "b"},
            {"id": 3, "name": "c"}, {"id": 3, "name": "d"}
        ]"#;
        let f = packs_file_from_json(bad).expect("parse rác");
        assert_eq!(f.packs.len(), 1);
        assert_eq!(f.packs[0].name, "c");
        assert!(packs_file_from_json("junk").is_none());
    }

    #[test]
    fn group_hits_theo_bo_giu_thu_tu_khong_double_count() {
        let hits = vec![
            StickerHit { id: 1, cat_id: 10, kind: 7, url: String::new() },
            StickerHit { id: 2, cat_id: 11, kind: 7, url: String::new() },
            StickerHit { id: 1, cat_id: 10, kind: 7, url: String::new() }, // trùng id trong bộ → bỏ
            StickerHit { id: 3, cat_id: 10, kind: 7, url: String::new() },
            StickerHit { id: 0, cat_id: 12, kind: 7, url: String::new() }, // id rác → bỏ
        ];
        let groups = group_hits_by_pack(&hits);
        assert_eq!(groups.len(), 2, "2 bộ theo lần đầu gặp");
        assert_eq!(groups[0].0, 10);
        assert_eq!(groups[0].1.len(), 2, "1 và 3, không đếm đôi sticker 1");
        assert_eq!(groups[1].0, 11);
        assert_eq!(groups[1].1.len(), 1);
    }

    #[test]
    fn pack_display_name_uu_tien_cua_toi_roi_kho() {
        let mine = vec![StickerPack { id: 1, name: "Của tôi".into(), ..Default::default() }];
        let store = vec![
            StickerPack { id: 1, name: "Kho-trùng".into(), ..Default::default() },
            StickerPack { id: 2, name: "Trong kho".into(), ..Default::default() },
        ];
        assert_eq!(pack_display_name(1, &mine, &store), "Của tôi");
        assert_eq!(pack_display_name(2, &mine, &store), "Trong kho");
        assert_eq!(pack_display_name(3, &mine, &store), "Bộ 3");
        // Tên rỗng trong mine → rơi xuống kho.
        let empty = vec![StickerPack { id: 2, name: String::new(), ..Default::default() }];
        assert_eq!(pack_display_name(2, &empty, &store), "Trong kho");
    }

    #[test]
    fn emoji_rows_bo_nhom_87_145_va_ma_an_cap_1440() {
        // Dựng map giả 1500 key; key 87..145 là alias, 3 key ẩn, quá 1440 bỏ.
        let mut entries: Vec<EmojiEntry> = Vec::new();
        for i in 1..=1500usize {
            entries.push(EmojiEntry {
                code: format!("e{i}"),
                pos: "0% 0%".to_string(),
                index: i,
            });
        }
        // Cài mã ẩn đúng vị trí của map thật.
        entries[86].code = ":-|".into(); // index 87 (1-based)
        entries[87].code = ":+".into();
        entries[88].code = ";8".into();
        entries[1439].code = "/-jj".into(); // index 1440
        let rows = zalo_emoji_rows(&entries);
        let count = rows.len();
        // Duyệt đúng 1440 key (cap theo chỉ số gốc); bỏ 59 dải 87..=145 và
        // 1 mã ẩn ở 1440 → giữ 1380.
        assert_eq!(count, 1380, "skip 87..=145 + mã ẩn, cap theo chỉ số gốc");
        let idxs: Vec<usize> = rows.iter().map(|(i, _, _)| *i).collect();
        assert!(idxs.contains(&86));
        assert!(!idxs.contains(&87), "dải alias 87..145 bị bỏ");
        assert!(!idxs.contains(&145));
        assert!(idxs.contains(&146));
        assert!(!idxs.contains(&1440), "mã ẩn /-jj bị bỏ");
        assert!(!idxs.contains(&1441), "quá cap 1440 bị bỏ");
        // Không trùng code.
        let codes: Vec<&str> = rows.iter().map(|(_, c, _)| c.as_str()).collect();
        assert_eq!(codes.len(), rows.len(), "không có row nhân đôi");
        // Vị trí rỗng bị bỏ.
        let with_empty = vec![EmojiEntry { code: "x".into(), pos: String::new(), index: 5 }];
        assert!(zalo_emoji_rows(&with_empty).is_empty());
    }

    #[test]
    fn emoji_group_label_theo_bang_zalo() {
        assert_eq!(emoji_group_label(1), "Cảm xúc");
        assert_eq!(emoji_group_label(86), "Con người");
        assert_eq!(emoji_group_label(290), "Tự nhiên");
        assert_eq!(emoji_group_label(437), "Đồ ăn");
        assert_eq!(emoji_group_label(504), "Hoạt động");
        assert_eq!(emoji_group_label(561), "Du lịch");
        assert_eq!(emoji_group_label(676), "Đồ vật");
        assert_eq!(emoji_group_label(854), "Biểu tượng");
        assert_eq!(emoji_group_label(1124), "Quốc gia");
        assert_eq!(emoji_group_label(1440), "Quốc gia");
    }

    #[test]
    fn emoji_map_giu_thu_tu_goc() {
        // Nhóm emoji Zalo đánh theo CHỈ SỐ key — serde_json phải giữ thứ tự
        // chèn (feature `preserve_order` bật ở zalo-app, unify toàn graph).
        let v = serde_json::from_str::<Value>(r#"{"b":1,"a":2,"c":3}"#).unwrap();
        let keys: Vec<String> = v.as_object().unwrap().keys().cloned().collect();
        assert_eq!(keys, vec!["b", "a", "c"], "serde_json mất preserve_order!");
    }

    #[test]
    fn img_cache_chan_lai_url_loi_60_giay() {
        let mut c = ImgCache::default();
        // Chưa có gì → phải fetch.
        assert!(img_fetch_decision(&c, "u", 100).is_err());
        // Lưu URI thành công → dùng cache, không fetch.
        c.ok.insert("u".into(), "data:..".into());
        assert_eq!(img_fetch_decision(&c, "u", 100).unwrap(), Some("data:..".into()));
        // URL lỗi bị chặn tới hạn end.
        c.fail.insert("bad".into(), 160);
        assert_eq!(img_fetch_decision(&c, "bad", 100).unwrap(), None, "đang bị chặn");
        // Hết hạn → fetch lại.
        assert!(img_fetch_decision(&c, "bad", 161).is_err());
    }

    #[test]
    fn preview_theo_loai_tin() {
        let mut m = Message {
            kind: "chat.photo".into(),
            text: "caption".into(),
            ..Default::default()
        };
        assert_eq!(preview_text(&m), "caption");
        m.text.clear();
        assert_eq!(preview_text(&m), "[Ảnh]");
        m.text = "caption".into();
        m.kind = "chat.sticker".into();
        assert_eq!(preview_text(&m), "[Sticker]");
        m.kind = "webchat".into();
        assert_eq!(preview_text(&m), "caption");
    }

    #[test]
    fn preview_rich_oa_dung_title_khi_text_rong() {
        // OA webcontent: text server trả thường "[Tin nhắn]" trống → preview
        // lấy title/subtitle/paragraph từ model rich.
        let mut m = Message {
            kind: "chat.webcontent".into(),
            text: String::new(),
            rich: Some(zalo_app::rich::RichMessage {
                title: "Ưu đãi cuối tuần".into(),
                subtitle: "Từ OA Mini Shop".into(),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_eq!(preview_text(&m), "Ưu đãi cuối tuần");
        m.rich.as_mut().unwrap().title.clear();
        assert_eq!(preview_text(&m), "Từ OA Mini Shop");
        // Không title/subtitle → đoạn text block đầu.
        let mut m2 = Message {
            kind: "chat.webcontent.v2".into(),
            text: String::new(),
            rich: Some(zalo_app::rich::RichMessage {
                blocks: vec![zalo_app::rich::RichBlock::Paragraph(
                    zalo_app::rich::RichInline::from_text("Nhắn tin để nhận quà"),
                )],
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_eq!(preview_text(&m2), "Nhắn tin để nhận quà");
        // Rich hoàn toàn rỗng → vẫn fallback "[Tin nhắn]".
        m2.rich = Some(zalo_app::rich::RichMessage::default());
        assert_eq!(preview_text(&m2), "[Tin nhắn]");
        // Text không rỗng → text thắng, không bị rich đè.
        m2.text = "có chữ rồi".into();
        assert_eq!(preview_text(&m2), "có chữ rồi");
    }

    #[test]
    fn img_memo_negative_cache_backoff_va_reset() {
        let mut map: HashMap<String, ImageMemoEntry> = HashMap::new();
        let url = "https://cdn.zadn.vn/404.png";
        let t0 = std::time::Instant::now();

        // Lần fail đầu: ghi negative-cache TTL 10'.
        img_record(&mut map, url, None, t0);
        assert!(matches!(img_hit(&map, url, t0), ImgHit::Ready(None)));
        assert!(matches!(img_hit(&map, url, t0 + std::time::Duration::from_secs(599)), ImgHit::Ready(None)));
        // Hết TTL → Miss → được phép fetch lại.
        assert!(matches!(img_hit(&map, url, t0 + std::time::Duration::from_secs(601)), ImgHit::Miss));

        // Fail lần 2 → TTL 20'; lần 3 → 40'; lần 4 → trần 60'.
        img_record(&mut map, url, None, t0);
        img_record(&mut map, url, None, t0);
        img_record(&mut map, url, None, t0);
        let e = map.get(url).unwrap();
        assert_eq!(e.failures, 4);
        assert_eq!(img_fail_ttl(1), 600);
        assert_eq!(img_fail_ttl(2), 1_200);
        assert_eq!(img_fail_ttl(3), 2_400);
        assert_eq!(img_fail_ttl(4), 3_600);
        assert_eq!(img_fail_ttl(9), IMG_FAIL_MAX_SECS);

        // Thành công → uri vĩnh viễn + failures reset về 0.
        img_record(&mut map, url, Some("data:image/png;base64,x".into()), t0);
        let e = map.get(url).unwrap();
        assert_eq!(e.failures, 0);
        assert!(matches!(
            img_hit(&map, url, t0 + std::time::Duration::from_secs(9_999)),
            ImgHit::Ready(_)
        ));
    }

    #[test]
    fn parse_anh_gif_video_giu_href_goc_cho_lightbox() {
        // Ảnh: `url` là thumb, `href` giữ bản gốc — lightbox mở full.
        let m = message_from_row(&json!({
            "msg_type": "chat.photo",
            "content": r#"{"thumb":"https://z/t.jxl","href":"https://z/full.jxl"}"#,
        }));
        let a = m.attachment.clone().unwrap();
        assert_eq!(a.kind, "image");
        assert_eq!(a.url, "https://z/t.jxl");
        assert_eq!(a.href, "https://z/full.jxl");

        // Video: href là file mp4 thật (poster nằm ở thumb).
        let m = message_from_row(&json!({
            "msg_type": "chat.video.msg",
            "content": r#"{"thumb":"https://z/poster.jxl","href":"https://z/v.mp4"}"#,
        }));
        let a = m.attachment.unwrap();
        assert_eq!(a.kind, "video");
        assert_eq!(a.href, "https://z/v.mp4");

        // GIF dạng mp4 (chat.gif href .mp4): url = thumb (ảnh tĩnh), href = mp4
        // — media_src chọn nhánh video dựa trên href này.
        let m = message_from_row(&json!({
            "msg_type": "chat.gif",
            "content": r#"{"thumb":"https://z/g.jxl","href":"https://z/g.mp4"}"#,
        }));
        let a = m.attachment.unwrap();
        assert_eq!(a.kind, "gif");
        assert_eq!(a.url, "https://z/g.jxl");
        assert_eq!(a.href, "https://z/g.mp4");

        // GIF file .gif: url dùng chính file gif thay vì thumb `.p`.
        let m = message_from_row(&json!({
            "msg_type": "chat.gif",
            "content": r#"{"thumb":"https://z/g.p","href":"https://z/g.gif"}"#,
        }));
        let a = m.attachment.unwrap();
        assert_eq!(a.kind, "gif");
        assert_eq!(a.url, "https://z/g.gif");
        assert_eq!(a.href, "https://z/g.gif");
    }

    #[test]
    fn img_bucket_va_cache_key_tach_thumb_full() {
        // 0 → "orig" (Lightbox gốc); ≤560 → "s" (avatar/sticker/grid);
        // 561..=1080 → "m" (bubble preview 720/960); >1080 → "l" — không bao giờ trộn cache!
        assert_eq!(img_bucket(0), "orig");
        assert_eq!(img_bucket(56), "s");
        assert_eq!(img_bucket(130), "s");
        assert_eq!(img_bucket(560), "s");
        assert_eq!(img_bucket(561), "m");
        assert_eq!(img_bucket(720), "m");
        assert_eq!(img_bucket(960), "m");
        assert_eq!(img_bucket(1080), "m");
        assert_eq!(img_bucket(1400), "l");
        assert_eq!(img_cache_key("https://z/a.jxl", 0), "https://z/a.jxl#orig");
        assert_eq!(img_cache_key("https://z/a.jxl", 560), "https://z/a.jxl#s");
        assert_eq!(img_cache_key("https://z/a.jxl", 960), "https://z/a.jxl#m");
        assert_eq!(img_cache_key("https://z/a.jxl", 1400), "https://z/a.jxl#l");
        // Bubble preview (720/960) và Lightbox (0 / 1600) PHẢI khác khoá!
        assert_ne!(img_cache_key("https://z/a.jpg", 720), img_cache_key("https://z/a.jpg", 0));
        assert_ne!(img_cache_key("https://z/a.jpg", 960), img_cache_key("https://z/a.jpg", 0));
        assert_ne!(img_cache_key("https://z/a.jpg", 720), img_cache_key("https://z/a.jpg", 1600));
        // Hai Img cùng URL nhưng khác cỡ → 2 khoá riêng, không trộn cache.
        assert_ne!(img_cache_key("https://z/a.jxl", 320), img_cache_key("https://z/a.jxl", 1400));
        // Cùng cỡ → cùng khoá (dedupe in-flight).
        assert_eq!(img_cache_key("https://z/a.jxl", 320), img_cache_key("https://z/a.jxl", 320));
    }

    #[test]
    fn photo_attachment_prefers_params_hd_over_compressed_href() {
        let m = message_from_row(&serde_json::json!({
            "msg_type": "chat.photo",
            "text": "[Ảnh]",
            "content": serde_json::json!({
                "href": "https://f20-zpc.zdn.vn/1/normal.jpg",
                "thumb": "https://t-f20-zpc.zdn.vn/1/thumb.jpg",
                "params": "{\"hd\":\"https://b-f11-zpc.zdn.vn/1/hd.jpg\",\"width\":1915,\"height\":592}"
            }).to_string()
        }));
        let att = m.attachment.expect("attachment");
        assert_eq!(att.href, "https://b-f11-zpc.zdn.vn/1/hd.jpg");
        assert_eq!(att.thumb, "https://t-f20-zpc.zdn.vn/1/thumb.jpg");
    }

    #[tokio::test]
    async fn image_data_uri_tu_choi_url_khong_hop_le_truoc_network() {
        assert_eq!(image_data_uri("", 300).await, None);
        assert_eq!(image_data_uri("http://insecure.zadn.vn/a.png", 300).await, None);
        assert_eq!(image_data_uri("javascript:alert(1)", 300).await, None);
        // data URI đi thẳng, không fetch.
        assert_eq!(
            image_data_uri("data:image/png;base64,AAA", 300).await.as_deref(),
            Some("data:image/png;base64,AAA")
        );
    }

    #[test]
    fn map_reaction_emoji() {
        assert_eq!(reaction_emoji("/-strong"), "👍");
        assert_eq!(reaction_emoji(":>"), "😆");
        assert_eq!(reaction_emoji("/-heart"), "❤️");
    }

    #[test]
    fn parse_gif_items_zalo_data_list() {
        let payload = json!({
            "data_list": [{
                "id": "3000000000000000001",
                "original": {"width": 461, "height": 498, "url": "https://zgif-v2.zdn.vn/a2334ca777e29ebcc7f3.gif"},
                "normal": {"width": 230, "height": 249, "url": "https://zgif-v2.zdn.vn/small.gif"},
                "hd": {"width": 461, "height": 498, "url": "https://zgif-v2.zdn.vn/hd.gif"}
            }]
        });
        let items = parse_gif_items(&payload);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].id, "3000000000000000001");
        assert_eq!(items[0].url, "https://zgif-v2.zdn.vn/a2334ca777e29ebcc7f3.gif");
        assert_eq!(items[0].preview, "https://zgif-v2.zdn.vn/small.gif");
        assert_eq!(items[0].width, 461);
        assert_eq!(items[0].height, 498);
    }

    #[test]
    fn classify_msg_receipts_separates_seen_and_delivered_by_global_id() {
        let m = Message {
            id: "1000".into(),
            cli_id: "c1".into(),
            mine: true,
            text: "Alo".into(),
            ts: 1700000000000,
            ..Default::default()
        };
        let entries = vec![
            MsgStatusEntry {
                uid: "u1".into(),
                name: "Lan".into(),
                avatar: String::new(),
                seen_msg_id: 1005,
                deliver_msg_id: 1005,
                updated_ts: 1,
            },
            MsgStatusEntry {
                uid: "u2".into(),
                name: "Minh".into(),
                avatar: String::new(),
                seen_msg_id: 990,
                deliver_msg_id: 1002,
                updated_ts: 1,
            },
            MsgStatusEntry {
                uid: "u3".into(),
                name: "Nam".into(),
                avatar: String::new(),
                seen_msg_id: 500,
                deliver_msg_id: 800,
                updated_ts: 1,
            },
        ];
        let members = vec![
            GroupMember { uid: "u1".into(), name: "Lan".into(), ..Default::default() },
            GroupMember { uid: "u2".into(), name: "Minh".into(), ..Default::default() },
            GroupMember { uid: "u3".into(), name: "Nam".into(), ..Default::default() },
            GroupMember { uid: "me".into(), name: "Tôi".into(), ..Default::default() },
        ];
        let rep = classify_msg_receipts(&m, &entries, "me", "", "", true, &members);
        assert_eq!(rep.overall, "Đã xem");
        assert_eq!(rep.seen.len(), 1);
        assert_eq!(rep.seen[0].uid, "u1");
        assert_eq!(rep.delivered.len(), 1);
        assert_eq!(rep.delivered[0].uid, "u2");
        assert_eq!(rep.unseen.len(), 1);
        assert_eq!(rep.unseen[0].uid, "u3");
    }

    #[test]
    fn img_cache_key_preserves_sticker_eid_and_strips_auth_tokens() {
        let k1 = img_cache_key(
            "https://zalo-api.zadn.vn/api/emoticon/sticker/webpc?eid=45678&size=130&sig=abc",
            130,
        );
        let k2 = img_cache_key(
            "https://zalo-api.zadn.vn/api/emoticon/sticker/webpc?eid=99999&size=130&sig=xyz",
            130,
        );
        let k1_reauth = img_cache_key(
            "https://zalo-api.zadn.vn/api/emoticon/sticker/webpc?size=130&eid=45678&token=newtok",
            130,
        );
        assert_ne!(k1, k2, "hai sticker eid khác nhau tuyệt đối không được trùng cache key");
        assert_eq!(k1, k1_reauth, "cùng eid nhưng khác token tạm phải dùng chung cache key");
    }

    #[test]
    fn parse_poll_value_reads_options_and_votes() {
        let v = json!({
            "poll_detail": {
                "poll_id": 778899,
                "question": "Trưa nay ăn gì?",
                "allow_multi_choices": true,
                "allow_add_new_option": true,
                "options": [
                    { "option_id": 1, "content": "Phở", "votes": 3, "voted": true },
                    { "option_id": 2, "content": "Bún chả", "votes": 2, "voted": false }
                ]
            }
        });
        let p = parse_poll_value(&v).expect("poll");
        assert_eq!(p.poll_id, 778899);
        assert_eq!(p.question, "Trưa nay ăn gì?");
        assert!(p.allow_multi);
        assert!(p.allow_add);
        assert_eq!(p.options.len(), 2);
        assert_eq!(p.total_votes, 5);
        assert!(p.options[0].voted);
        assert_eq!(p.options[1].content, "Bún chả");
    }

    #[test]
    fn message_from_row_and_preview_handle_all_14_synced_types() {
        let row = |kind: &str, text: &str, content: &str| {
            message_from_row(&json!({
                "id": 1,
                "direction": "them",
                "sender": "An",
                "text": text,
                "ts": 1_700_000_000_000_i64,
                "msg_type": kind,
                "content": content,
            }))
        };

        // 1. webchat
        let m = row("webchat", "Xin chào", "");
        assert_eq!(preview_text(&m), "Xin chào");

        // 2. chat.photo
        let m = row("chat.photo", "[Ảnh]", r#"{"href":"https://p/1.jpg","thumb":"https://p/t.jpg"}"#);
        assert_eq!(m.attachment.as_ref().unwrap().kind, "image");
        assert_eq!(preview_text(&m), "[Ảnh]");

        // 3. chat.sticker
        let m = row("chat.sticker", "", r#"{"catId":12045,"id":47629}"#);
        assert!(m.sticker.is_some());
        assert_eq!(preview_text(&m), "[Sticker]");

        // 4. chat.recommended (link / contact / call)
        let m_link = row(
            "chat.recommended",
            "[Liên kết]",
            r#"{"action":"recommened.link","href":"https://example.com","title":"Bài viết"}"#,
        );
        assert_eq!(m_link.attachment.as_ref().unwrap().kind, "link");
        assert_eq!(preview_text(&m_link), "[Liên kết]");

        let m_card = row(
            "chat.recommended",
            "[Danh thiếp]",
            r#"{"action":"recommened.user","title":"Minh","params":"123"}"#,
        );
        assert_eq!(m_card.attachment.as_ref().unwrap().kind, "contact");

        let m_call = row(
            "chat.recommended",
            "0:43",
            r#"{"action":"recommened.calltime","title":"sendBubbleMessage","params":"{\"calltype\":0,\"duration\":43}"}"#,
        );
        assert!(
            m_call.rich.is_none(),
            "cuộc gọi 1:1 không được bị RichCard chiếm chỗ"
        );
        assert_eq!(m_call.attachment.as_ref().unwrap().kind, "call");
        assert_eq!(preview_text(&m_call), "Cuộc gọi thoại");

        let m_miss = row(
            "chat.recommended",
            "Cuộc gọi nhỡ",
            r#"{"action":"recommened.misscall","title":"sendBubbleMessage","params":"{\"calltype\":1,\"duration\":0}"}"#,
        );
        assert!(
            m_miss.rich.is_none(),
            "cuộc gọi nhỡ không được bị RichCard chiếm chỗ"
        );
        assert_eq!(m_miss.attachment.as_ref().unwrap().kind, "call");

        let m_gcall = row(
            "chat.recommended",
            "[Cuộc gọi]",
            r#"{"action":"recommened.groupcall","title":"sendGroupCallMessage","description":"Cuộc gọi video nhóm","params":"{\"callId\":1448727589,\"type\":1,\"duration\":45}"}"#,
        );
        assert!(
            m_gcall.rich.is_none(),
            "cuộc gọi nhóm không được bị RichCard chiếm chỗ"
        );
        assert_eq!(m_gcall.attachment.as_ref().unwrap().kind, "call");
        assert!(m_gcall.attachment.as_ref().unwrap().detail.contains("groupcall"));

        let m_live_bubble = row(
            "chat.recommended",
            "Cuộc gọi",
            r#"{"title":"sendBubbleMessage","description":"Cuộc gọi","params":"{\"calltype\":0,\"duration\":12}"}"#,
        );
        assert!(
            m_live_bubble.rich.is_none(),
            "sendBubbleMessage không có action vẫn phải render call bubble"
        );
        assert_eq!(m_live_bubble.attachment.as_ref().unwrap().kind, "call");

        // 5. chat.list.action
        let m = row("chat.list.action", "Đăng nhập Zalo thành công", r#"{"action":"action.open.logindevices"}"#);
        assert_eq!(m.text, "Đăng nhập Zalo thành công");

        // 6. chat.undo
        let m = row("chat.undo", "Tin nhắn đã được thu hồi", r#"{"recalled":true}"#);
        assert_eq!(preview_text(&m), "Tin nhắn đã được thu hồi");

        // 7. share.file
        let m = row("share.file", "report.zip", r#"{"title":"report.zip","href":"https://f/r.zip"}"#);
        assert_eq!(m.attachment.as_ref().unwrap().kind, "file");

        // 8. group.poll
        let m = row("group.poll", "Tạo bình chọn: Ăn gì", r#"{"action":"create","params":"{\"pollId\":\"1\"}"}"#);
        assert_eq!(m.kind, "group.poll");

        // 9. chat.webcontent
        let m = row("chat.webcontent", "Nhắc hẹn: Họp", r#"{"params":"{\"item\":{\"title\":\"Họp\"}}"}"#);
        assert_eq!(m.kind, "chat.webcontent");

        // 10. chat.video.msg
        let m = row("chat.video.msg", "[Video]", r#"{"href":"https://v/a.mp4","thumb":"https://v/t.jpg"}"#);
        assert_eq!(m.attachment.as_ref().unwrap().kind, "video");
        assert_eq!(preview_text(&m), "[Video]");

        // 11. chat.location.new
        let m = row(
            "chat.location.new",
            "[Vị trí]",
            r#"{"params":"{\"latitude\":10.78,\"longitude\":106.75}","description":"95 Tạ Hiện"}"#,
        );
        assert_eq!(m.attachment.as_ref().unwrap().kind, "location");
        assert_eq!(preview_text(&m), "[Vị trí]");

        // 12. chat.gif
        let m = row("chat.gif", "[GIF]", r#"{"href":"https://g/a.gif","thumb":"https://g/a.gif"}"#);
        assert_eq!(m.attachment.as_ref().unwrap().kind, "gif");
        assert_eq!(preview_text(&m), "[GIF]");

        // 13. chat.voice
        let m = row(
            "chat.voice",
            "[Tin nhắn thoại]",
            r#"{"params":"{\"m4a\":\"https://v/a.aac\",\"duration\":4096}"}"#,
        );
        assert_eq!(m.attachment.as_ref().unwrap().kind, "voice");
        assert_eq!(preview_text(&m), "[Tin nhắn thoại]");

        // 14. chat.doodle
        let m = row("chat.doodle", "[Hình vẽ]", r#"{"href":"https://d/1.jpg","thumb":"https://d/1.jpg"}"#);
        assert_eq!(m.attachment.as_ref().unwrap().kind, "image");
        assert_eq!(m.attachment.as_ref().unwrap().title, "");
        assert_eq!(m.attachment.as_ref().unwrap().detail, "");
    }

    #[test]
    fn message_from_row_parses_mentions_from_content_and_property_ext() {
        // 1. Array directly inside content JSON (unsorted + numeric uid + @All -1)
        let m1 = message_from_row(&json!({
            "msg_type": "webchat",
            "text": "Chào @Nguyễn Văn A và @All",
            "content": r#"{"mentions":[{"uid":-1,"pos":22,"len":4},{"uid":"100234","pos":5,"len":13},{"uid":"bad","pos":0,"len":0}]}"#,
            "ts": 1_700_000_000_000_i64,
        }));
        assert_eq!(
            m1.mentions,
            vec![
                MentionSpan { uid: "100234".into(), pos: 5, len: 13 },
                MentionSpan { uid: "-1".into(), pos: 22, len: 4 },
            ]
        );

        // 2. JSON-encoded string in propertyExt.mentions
        let m2 = message_from_row(&json!({
            "msg_type": "webchat",
            "text": "@Bình xem nhé",
            "content": r#"{"propertyExt":{"mentions":"[{\"uid\":555,\"pos\":0,\"len\":5}]"}}"#,
            "ts": 1_700_000_000_001_i64,
        }));
        assert_eq!(
            m2.mentions,
            vec![MentionSpan { uid: "555".into(), pos: 0, len: 5 }]
        );

        // 3. Top-level row mentions (e.g. realtime event)
        let m3 = message_from_event(&json!({
            "msg_type": "webchat",
            "text": "Ping @An",
            "content": "",
            "mentions": [{"uid": "u9", "pos": 5, "len": 3}],
            "ts": 1_700_000_000_002_i64,
        }));
        assert_eq!(
            m3.mentions,
            vec![MentionSpan { uid: "u9".into(), pos: 5, len: 3 }]
        );

        // 4. Recalled message clears mentions
        let m4 = message_from_row(&json!({
            "msg_type": "chat.undo",
            "text": "Tin nhắn đã được thu hồi",
            "content": r#"{"mentions":[{"uid":"1","pos":0,"len":3}]}"#,
            "ts": 1_700_000_000_003_i64,
        }));
        assert!(m4.mentions.is_empty());
    }

    fn global_cache_test_lock() -> &'static Mutex<()> {
        static TEST_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        TEST_LOCK.get_or_init(|| Mutex::new(()))
    }

    #[test]
    fn image_cache_is_bounded_at_512() {
        let mut map: HashMap<String, ImageMemoEntry> = HashMap::new();
        let base = std::time::Instant::now();
        for i in 0..(IMAGE_CACHE_MAX_ENTRIES + 120) {
            let key = format!("https://cdn.zadn.vn/img/{i}.png#s");
            let t = base + std::time::Duration::from_millis(i as u64);
            img_record(&mut map, &key, Some(format!("zasset://localhost/thumb/{i}.png")), t);
            assert!(map.len() <= IMAGE_CACHE_MAX_ENTRIES);
        }
        // Oldest entries must have been evicted, newest preserved.
        assert!(!map.contains_key("https://cdn.zadn.vn/img/0.png#s"));
        let newest = format!("https://cdn.zadn.vn/img/{}.png#s", IMAGE_CACHE_MAX_ENTRIES + 119);
        assert!(map.contains_key(&newest));
    }

    #[test]
    fn sticker_sprite_cache_is_bounded_at_256() {
        let mut cache = StickerSpriteCache::new();
        for id in 1..=((STICKER_SPRITE_CACHE_MAX as i64) + 50) {
            cache.insert(
                id,
                Some(StickerSpriteMeta {
                    uri: format!("zasset://localhost/thumb/s{id}.png"),
                    frames: 4,
                }),
            );
            assert!(cache.len() <= STICKER_SPRITE_CACHE_MAX);
        }
        assert_eq!(cache.len(), STICKER_SPRITE_CACHE_MAX);
        assert!(cache.get(&1).is_none());
        assert!(cache.get(&((STICKER_SPRITE_CACHE_MAX as i64) + 50)).is_some());
    }

    #[test]
    fn img_lock_cleans_up_on_drop_and_preserves_contended_entries() {
        let key_single = "test-lock-cleanup:single";
        {
            let _lease = img_lock(key_single);
            assert!(img_locks_map().lock().unwrap().contains_key(key_single));
        }
        assert!(
            !img_locks_map().lock().unwrap().contains_key(key_single),
            "single lease must be removed from LOCKS on drop"
        );

        let key_contended = "test-lock-cleanup:contended";
        let lease1 = img_lock(key_contended);
        let lease2 = img_lock(key_contended);
        assert!(std::sync::Arc::ptr_eq(&lease1.lock, &lease2.lock));
        drop(lease1);
        assert!(
            img_locks_map().lock().unwrap().contains_key(key_contended),
            "entry must remain while second lease is still alive"
        );
        drop(lease2);
        assert!(
            !img_locks_map().lock().unwrap().contains_key(key_contended),
            "entry must be cleaned up once last lease drops"
        );
    }

    #[test]
    fn update_thread_msg_cache_caps_at_45_tail_messages() {
        let _guard = global_cache_test_lock().lock().unwrap_or_else(|e| e.into_inner());
        let tid = "test-thread-cap-45";
        let msgs: Vec<Message> = (0..100)
            .map(|i| Message {
                id: format!("m{i}"),
                ts: 1000 + i as i64,
                text: format!("msg {i}"),
                ..Default::default()
            })
            .collect();
        update_thread_msg_cache(tid, &msgs);
        let cached = thread_msg_cache()
            .lock()
            .unwrap()
            .get(tid)
            .cloned()
            .expect("thread cached");
        assert_eq!(cached.len(), THREAD_MSG_CACHE_MAX_LEN);
        assert_eq!(cached.first().unwrap().id, "m55");
        assert_eq!(cached.last().unwrap().id, "m99");
        clear_all_caches();
    }

    #[test]
    fn clear_all_caches_clears_every_static_cache() {
        let _guard = global_cache_test_lock().lock().unwrap_or_else(|e| e.into_inner());

        update_thread_msg_cache("t1", &[Message::default()]);
        older_page_cache()
            .lock()
            .unwrap()
            .insert(("t1".into(), 123), vec![Message::default()]);
        thread_media_cache()
            .lock()
            .unwrap()
            .insert("t1".into(), Media::default());
        user_mini_cache()
            .lock()
            .unwrap()
            .insert("u1".into(), UserMini { name: "A".into(), avatar: String::new() });
        {
            let mut img_map = image_cache().lock().unwrap();
            img_record(
                &mut img_map,
                "https://cdn.zadn.vn/a.png#s",
                Some("zasset://localhost/thumb/a.png".into()),
                std::time::Instant::now(),
            );
        }
        sticker_sprite_cache().lock().unwrap().insert(99, None);
        emoji_cells_cache().lock().unwrap().insert((1, 2), vec![1, 2, 3]);
        {
            let mut slot = emoji_sheet_slot().lock().unwrap();
            slot.sheet = Some(image::DynamicImage::new_rgba8(2, 2));
        }
        *hello_sticker_cache().lock().unwrap() = Some(vec![StickerHit::default()]);
        suggest_stickers_cache()
            .lock()
            .unwrap()
            .insert("hi".into(), vec![StickerHit::default()]);
        {
            let mut lbl = labels_cache().lock().unwrap();
            lbl.version = 42;
            lbl.labels.clear();
        }
        note_friend_presence("u_presence_1", Some("online".into()));
        *aux_thread_cache().lock().unwrap() = (
            "u_prev".into(),
            vec!["p1".into()],
            vec!["h1".into()],
            vec!["a1".into()],
        );

        clear_all_caches();

        assert!(thread_msg_cache().lock().unwrap().is_empty());
        assert!(older_page_cache().lock().unwrap().is_empty());
        assert!(thread_media_cache().lock().unwrap().is_empty());
        assert!(user_mini_cache().lock().unwrap().is_empty());
        assert!(image_cache().lock().unwrap().is_empty());
        assert!(last_online_cache().lock().unwrap().is_empty());
        assert!(aux_thread_cache().lock().unwrap().0.is_empty());
        assert_eq!(sticker_sprite_cache().lock().unwrap().len(), 0);
        assert_eq!(emoji_cells_cache().lock().unwrap().len(), 0);
        assert!(emoji_sheet_slot().lock().unwrap().sheet.is_none());
        assert!(hello_sticker_cache().lock().unwrap().is_none());
        assert!(suggest_stickers_cache().lock().unwrap().is_empty());
        {
            let lbl = labels_cache().lock().unwrap();
            assert_eq!(lbl.version, 0);
            assert!(!lbl.labels.is_empty());
        }
    }

    #[test]
    fn compact_raw_for_ram_drops_giant_rich_html_and_preserves_ui_metadata() {
        let giant_oa = format!(r#"{{"zinstantData":"{}"}}"#, "x".repeat(4096));
        assert!(compact_raw_for_ram(giant_oa.clone(), true).is_empty());
        assert_eq!(compact_raw_for_ram(giant_oa.clone(), false), giant_oa);

        let giant_with_quote = format!(r#"{{"quote":{{}},"body":"{}"}}"#, "y".repeat(4096));
        assert_eq!(compact_raw_for_ram(giant_with_quote.clone(), true), giant_with_quote);

        let small = r#"{"title":"short"}"#.to_string();
        assert_eq!(compact_raw_for_ram(small.clone(), true), small);
    }

    #[test]
    fn update_thread_msg_cache_evicts_empty_and_invalidate_all_clears_msg_caches() {
        let _guard = global_cache_test_lock().lock().unwrap_or_else(|e| e.into_inner());
        clear_all_caches();

        // Không được lưu mảng rỗng vào cache (tránh đầu độc cache khi sync chưa đổ xong SQLite).
        update_thread_msg_cache("t_empty", &[]);
        assert!(!thread_msg_cache().lock().unwrap().contains_key("t_empty"));

        // Cập nhật rỗng lên hội thoại đã từng cache -> xoá khỏi cache để buộc đọc lại SQLite.
        update_thread_msg_cache("t1", &[Message::default()]);
        assert!(thread_msg_cache().lock().unwrap().contains_key("t1"));
        update_thread_msg_cache("t1", &[]);
        assert!(!thread_msg_cache().lock().unwrap().contains_key("t1"));

        // `invalidate_all_msg_caches` xả sạch 3 cache tin nhắn/media nhưng giữ user_mini_cache.
        update_thread_msg_cache("t2", &[Message::default()]);
        older_page_cache()
            .lock()
            .unwrap()
            .insert(("t2".into(), 100), vec![Message::default()]);
        thread_media_cache()
            .lock()
            .unwrap()
            .insert("t2".into(), Media::default());
        user_mini_cache()
            .lock()
            .unwrap()
            .insert("u_keep".into(), UserMini { name: "Keep".into(), avatar: String::new() });

        invalidate_all_msg_caches();

        assert!(thread_msg_cache().lock().unwrap().is_empty());
        assert!(older_page_cache().lock().unwrap().is_empty());
        assert!(thread_media_cache().lock().unwrap().is_empty());
        assert!(user_mini_cache().lock().unwrap().contains_key("u_keep"));
        clear_all_caches();
    }

    #[test]
    fn message_from_row_handles_bankcard_contact_caption_and_compacted_rtf() {
        // 1) zinstant.bankcard -> Attachment kind="bank" với data_url từ bubbleItem fallback.
        let bank_row = json!({
            "msg_type": "chat.webcontent",
            "text": "[Tài khoản ngân hàng]",
            "content": json!({
                "action": "zinstant.bankcard",
                "params": json!({
                    "bubbleItem": {"data_url": "https://zinst-stc.zadn.vn/static/3m/11845/abc"},
                    "customMsg": {"msg": "VCB 0123456789"}
                }).to_string()
            }).to_string(),
        });
        let m_bank = message_from_row(&bank_row);
        let att_b = m_bank.attachment.expect("bank attachment");
        assert_eq!(att_b.kind, "bank");
        assert_eq!(att_b.url, "https://zinst-stc.zadn.vn/static/3m/11845/abc");
        assert_eq!(att_b.detail, "VCB 0123456789");
        assert!(m_bank.rich.is_none());

        // 2) recommened.user -> lấy đủ phone, qrCodeUrl, gUid fallback và caption.
        let contact_row = json!({
            "msg_type": "chat.recommended",
            "text": "[Danh thiếp]",
            "content": json!({
                "action": "recommened.user",
                "title": "Nguyễn Văn A",
                "thumb": "https://s120-ava-talk.zadn.vn/a.jpg",
                "description": json!({
                    "phone": "0901234567",
                    "qrCodeUrl": "https://qr-talk.zdn.vn/1/qr.jpg",
                    "gUid": "987654321",
                    "caption": "Số liên hệ anh A nhé"
                }).to_string()
            }).to_string(),
        });
        let m_c = message_from_row(&contact_row);
        let att_c = m_c.attachment.expect("contact attachment");
        assert_eq!(att_c.kind, "contact");
        assert_eq!(att_c.detail, "0901234567");
        assert_eq!(att_c.url, "https://qr-talk.zdn.vn/1/qr.jpg");
        assert_eq!(att_c.href, "987654321");
        assert_eq!(m_c.text, "Số liên hệ anh A nhé");

        // 2b) recommened.user khi cột `text` cũ chứa JSON `{"phone":...,"qrCodeUrl":...}` không có caption:
        // tuyệt đối không rò rỉ JSON ra bong bóng hay sidebar preview (không biến thành "[Cuộc gọi]").
        let raw_json_desc = r#"{"phone":"0902881869","qrCodeUrl":"https:\/\/qr-talk.zdn.vn\/24\/3866654\/9cb2ebf4eeb807e65ea9.jpg"}"#;
        let contact_raw_text = json!({
            "msg_type": "chat.recommended",
            "text": raw_json_desc,
            "content": json!({
                "action": "recommened.user",
                "title": "Lan Phương",
                "thumb": "https://s120-ava-talk.zadn.vn/lp.jpg",
                "description": raw_json_desc,
                "params": "3866654"
            }).to_string(),
        });
        let m_lp = message_from_row(&contact_raw_text);
        assert_eq!(m_lp.text, "", "không được giữ nguyên chuỗi JSON thô của danh thiếp làm text");
        let att_lp = m_lp.attachment.as_ref().expect("contact attachment");
        assert_eq!(att_lp.kind, "contact");
        assert_eq!(att_lp.detail, "0902881869");
        assert_eq!(preview_text(&m_lp), "[Danh thiếp] Lan Phương");

        // 3) Compacted RTF (`action:"rtf"` không có `title` trong JSON, nội dung ở cột `text`).
        let rtf_row = json!({
            "msg_type": "webchat",
            "text": "Thông báo khẩn",
            "content": r#"{"action":"rtf","params":"{\"styles\":[{\"start\":0,\"len\":9,\"st\":\"b,c_db342e\"}],\"ver\":0}","remains":[]}"#,
        });
        let m_r = message_from_row(&rtf_row);
        let doc = m_r.rtf.expect("compacted rtf parsed via text fallback");
        assert_eq!(doc.lines[0].runs[0].text, "Thông báo");
        assert!(doc.lines[0].runs[0].bold);
        assert_eq!(doc.lines[0].runs[0].color.as_deref(), Some("#db342e"));
    }

    #[test]
    fn group_member_index_resolves_uid_and_never_collides_duplicate_display_names() {
        let members = vec![
            GroupMember {
                uid: "1001".into(),
                global: "G_MINH_1".into(),
                name: "Minh".into(),
                avatar: "https://ava/minh1.jpg".into(),
                admin: true,
            },
            GroupMember {
                uid: "1002".into(),
                global: "G_MINH_2".into(),
                name: "Minh".into(),
                avatar: "https://ava/minh2.jpg".into(),
                admin: false,
            },
            GroupMember {
                uid: "1003".into(),
                global: "G_LAN".into(),
                name: "Lan".into(),
                avatar: "https://ava/lan.jpg".into(),
                admin: false,
            },
        ];

        let idx = GroupMemberIndex::from_members(&members);

        // 1) Cùng tên "Minh" nhưng khác sender_uid/globalId -> phân biệt chính xác 100%, không bao giờ đụng nhau.
        assert_eq!(idx.resolve("1001", "Minh").map(|m| m.uid.as_str()), Some("1001"));
        assert_eq!(idx.resolve("1002", "Minh").map(|m| m.uid.as_str()), Some("1002"));
        assert_eq!(idx.resolve("G_MINH_2", "Minh").map(|m| m.uid.as_str()), Some("1002"));

        // 2) sender_uid khác rỗng nhưng nằm ngoài danh sách -> trả None (TUYỆT ĐỐI không fallback sang người trùng tên!).
        assert!(idx.resolve("9999", "Lan").is_none());
        assert!(idx.resolve("9999", "Minh").is_none());

        // 3) Tin lịch sử cũ mất sender_uid (""): chỉ fallback theo tên khi tên đó là DUY NHẤT trong nhóm.
        assert!(
            idx.resolve("", "Minh").is_none(),
            "2 thành viên trùng tên Minh không được đoán bừa khi thiếu sender_uid"
        );
        assert_eq!(idx.resolve("", "Lan").map(|m| m.uid.as_str()), Some("1003"));
    }

    #[test]
    fn message_from_row_preparses_quote_meta_and_clears_on_undo() {
        let row = json!({
            "msgId": "888",
            "cliMsgId": "777",
            "from": "them",
            "sender": "Bình",
            "senderUid": "2002",
            "text": "Đồng ý nhé",
            "ts": 1_700_000_100_000_i64,
            "msg_type": "webchat",
            "content": json!({
                "text": "Đồng ý nhé",
                "quote": {
                    "owner": "An",
                    "ownerId": "1001",
                    "msg": "",
                    "globalMsgId": "555",
                    "cliMsgId": "444",
                    "cliMsgType": 32,
                    "ts": 1_700_000_050_000_i64,
                    "attach": "{\"thumb\":\"https://cdn.zadn.vn/qthumb.jpg\"}"
                }
            }).to_string(),
        });
        let m = message_from_row(&row);
        let q = m.quote.expect("pre-parsed QuoteMeta");
        assert_eq!(q.owner, "An");
        assert_eq!(q.owner_id, "1001");
        assert_eq!(q.msg, "[Hình ảnh]");
        assert_eq!(q.msg_id, "555");
        assert_eq!(q.cli_id, "444");
        assert_eq!(q.ts, 1_700_000_050_000_i64);
        assert_eq!(q.thumb, "https://cdn.zadn.vn/qthumb.jpg");
        assert_eq!(q.media_type, "32");

        // Tin thu hồi phải xoá sạch quote để không lộ trích dẫn cũ.
        let recalled = message_from_row(&json!({
            "msgId": "888",
            "msg_type": "chat.undo",
            "text": "Tin nhắn đã được thu hồi",
            "content": row["content"].clone(),
        }));
        assert!(recalled.quote.is_none());
    }

    #[test]
    fn parse_hidden_msg_item_preserves_thread_name_and_presence_cache_is_bounded() {
        let item = parse_hidden_msg_item(json!({
            "thread_id": "g_team_01",
            "thread_name": "Nhóm Kỹ Thuật",
            "msg_id": "m10",
            "cli_msg_id": "c10",
            "sender": "Minh",
            "text": "Nội dung đã ẩn",
            "ts": 1_700_000_000_000_i64,
            "hidden": true,
            "trashed": false,
            "msg_type": "webchat",
            "content": "{}"
        }))
        .expect("hidden msg item");
        assert_eq!(item.thread_id, "g_team_01");
        assert_eq!(item.thread_name, "Nhóm Kỹ Thuật");
        assert!(item.hidden);

        let mut map = HashMap::new();
        for i in 0..(LAST_ONLINE_CACHE_CAP + 200) {
            record_friend_presence_capped(
                &mut map,
                &format!("u_{i}"),
                Some("online".into()),
                1_700_000_000_000 + i as i64,
            );
            assert!(map.len() <= LAST_ONLINE_CACHE_CAP);
        }
        assert!(map.contains_key(&format!("u_{}", LAST_ONLINE_CACHE_CAP + 199)));
    }

    #[test]
    fn voice_attachment_uses_m4a_params_with_href_fallback() {
        for kind in ["chat.voice", "chat.voice.msg"] {
            for params in [
                json!({"m4a": " https://v/clip.m4a "}),
                json!(r#"{"m4a":" https://v/clip.m4a "}"#),
            ] {
                let m = message_from_row(&json!({
                    "msg_type": kind,
                    "content": json!({
                        "href": "https://v/clip.amr",
                        "params": params,
                    }).to_string(),
                }));
                let att = m.attachment.unwrap();
                assert_eq!(att.href, "https://v/clip.m4a");
                assert_eq!(att.url, att.href);
            }
            for params in [Value::Null, json!("invalid json"), json!({"m4a": "  "})] {
                let m = message_from_row(&json!({
                    "msg_type": kind,
                    "content": json!({
                        "href": "https://v/clip.aac",
                        "params": params,
                    }).to_string(),
                }));
                let att = m.attachment.unwrap();
                assert_eq!(att.href, "https://v/clip.aac");
                assert_eq!(att.url, att.href);
            }
        }
    }

    #[test]
    fn e2ee_ciphertext_detector_matches_signal_v3_and_ignores_plain_text() {
        let sample1 = "AjMKIQU6V7Bn9KiJc0TtI53Z5R1+8EhwcXIU+g5XvrXrDDYZJRAFGAAiEJqjzK/O4ebJ0pabQ0iUyCx8ecil/NacYw==";
        let sample2 = "ATMKIQUIDDCO1PXTVuRvcifS6x5OHmnnHcjZN/lR5hh4eWPIExACGAAiIPJq0W17ANeC9LPfht8Mq8T/ZTkMuqVBN0bik/rAZjlG448Sr7Yc4fk=";
        assert!(is_e2ee_ciphertext(sample1));
        assert!(is_e2ee_ciphertext(sample2));
        assert!(!is_e2ee_ciphertext("thấy khách than quá kk"));
        assert!(!is_e2ee_ciphertext("https://example.com/some/very/long/path/without/spaces"));
        assert!(!is_e2ee_ciphertext("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"));

        // Base64 có dấu '=' nằm giữa chuỗi phải bị từ chối.
        let bad_pad = "AjMKIQU6V7Bn9KiJc0TtI53Z5R1+8Ehw=XIU+g5XvrXrDDYZJRAFGAAiEJqjzK/O4ebJ0pabQ0iUyCx8ecil/NacYw==";
        assert!(!is_e2ee_ciphertext(bad_pad));

        // Nhánh PreKeySignalMessage (0x08): >= 64 byte hợp lệ, < 64 byte bị từ chối.
        let mut prekey_ok = vec![0u8; 72];
        prekey_ok[0] = 0x01;
        prekey_ok[1] = 0x33;
        prekey_ok[2] = 0x08;
        let prekey_ok_b64 = base64::engine::general_purpose::STANDARD.encode(&prekey_ok);
        assert!(is_e2ee_ciphertext(&prekey_ok_b64));

        let mut prekey_short = vec![0u8; 52];
        prekey_short[0] = 0x01;
        prekey_short[1] = 0x33;
        prekey_short[2] = 0x08;
        let prekey_short_b64 = base64::engine::general_purpose::STANDARD.encode(&prekey_short);
        assert!(!is_e2ee_ciphertext(&prekey_short_b64));

        let m = Message {
            text: sample2.to_string(),
            ..Default::default()
        };
        assert!(is_e2ee_message(&m));
        assert_eq!(preview_text(&m), "[Tin nhắn mã hoá đầu cuối]");

        let m_file = Message {
            kind: "share.file".to_string(),
            attachment: Some(Attachment {
                kind: "file".to_string(),
                title: sample1.to_string(),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(is_e2ee_message(&m_file));
        assert_eq!(preview_text(&m_file), "[Tin nhắn mã hoá đầu cuối]");

        // Ảnh E2EE không được gom vào album với ảnh khác.
        let m_e2ee_photo = Message {
            kind: "chat.photo".to_string(),
            attachment: Some(Attachment {
                kind: "image".to_string(),
                url: sample1.to_string(),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(!is_groupable_photo(&m_e2ee_photo));
    }

    #[test]
    fn composer_emoji_spans_inline_rules() {
        let mut map = HashMap::new();
        for (code, pos) in [
            (":v", "-1px 0px"),
            (":3", "-2px 0px"),
            (":D", "-3px 0px"),
            (":)", "-4px 0px"),
            (":))", "-5px 0px"),
            ("<3", "-6px 0px"),
            ("/-heart", "-7px 0px"),
            ("😄", "-3px 0px"),
            ("❤", "-8px 0px"),
        ] {
            map.insert(code.to_string(), pos.to_string());
        }
        let spans = |t: &str| find_composer_emoji_spans_with_map(t, &map);

        // Mã gõ xong và không còn mã dài hơn: đổi ngay, không cần dấu cách.
        assert_eq!(spans(":v"), vec![(0..2, "-1px 0px".to_string())]);
        assert_eq!(spans("haha :3"), vec![(5..7, "-2px 0px".to_string())]);
        assert_eq!(spans("yêu <3"), vec![(5..7, "-6px 0px".to_string())]);
        assert_eq!(spans("/-heart"), vec![(0..7, "-7px 0px".to_string())]);

        // `:)` còn có thể gõ tiếp thành `:))` nên chờ dấu cách; `:))` đổi ngay.
        assert!(spans(":)").is_empty());
        assert_eq!(spans(":) "), vec![(0..2, "-4px 0px".to_string())]);
        assert_eq!(spans(":))"), vec![(0..3, "-5px 0px".to_string())]);

        // Có dấu cách / xuống dòng ngay sau thì đổi như thường.
        assert_eq!(
            spans("haha :3 :D\n"),
            vec![
                (5..7, "-2px 0px".to_string()),
                (8..10, "-3px 0px".to_string()),
            ]
        );

        // Không bao giờ nhận nhầm giờ giấc, URL, từ dính liền hay mã nằm giữa chữ.
        assert!(spans("12:30 ").is_empty());
        assert!(spans("https://zalo.me:3 ").is_empty());
        assert!(spans("ok:v").is_empty());
        assert!(spans(":vui").is_empty());

        // Emoji Unicode khớp ngay và ôm trọn Variation Selector-16.
        assert_eq!(
            spans("ok 😄"),
            vec![(3.."ok 😄".len(), "-3px 0px".to_string())]
        );
        let heart = "❤️";
        assert_eq!(spans(heart), vec![(0..heart.len(), "-8px 0px".to_string())]);

        // Văn bản tiếng Việt dài không chứa emoji không được quét nặng và không có kết quả giả.
        let vi = "Tiếng Việt có dấu đầy đủ, không có emoji nào cả. ".repeat(400);
        assert!(spans(&vi).is_empty());
    }

    #[test]
    fn parses_zalo_pc_folder_share_file_payload() {
        let raw_content = r#"{"title":"plan.zip","description":"","href":"https://file-stal-21.dlfl.vn/no/abc/def","thumb":"","childnumber":0,"action":"","params":"{\"fileSize\":\"452441\", \"checksum\":\"8f5faf85fac78affcfe01e213a8f74b7\", \"checksumSha\":\"null\", \"fileExt\":\"zip\", \"fdata\":\"{\\\"type\\\":1,\\\"cntImg\\\":0,\\\"total\\\":17,\\\"ver\\\":2,\\\"suffix\\\":\\\"[ZaloPC_Folder]\\\"}\", \"fType\":2}","type":""}"#;
        let row = json!({
            "msgId": "8591819331699",
            "from": "them",
            "sender": "Dô La",
            "text": "plan.zip",
            "ts": 1797095265995i64,
            "msg_type": "share.file",
            "content": raw_content,
        });
        let msg = message_from_row(&row);
        let att = msg.attachment.expect("folder attachment");
        assert_eq!(att.kind, "file");
        assert!(att.is_folder);
        assert_eq!(att.file_count, 17);
        assert_eq!(att.size, 452441);
        assert_eq!(att.title, "plan.zip");

        let plain_zip = json!({
            "msgId": "8591803592000",
            "from": "me",
            "text": "cordis-tutorial.zip",
            "ts": 1797094392955i64,
            "msg_type": "share.file",
            "content": r#"{"title":"cordis-tutorial.zip","href":"https://ot146.dlfl.vn/a/b","params":"{\"fileSize\":\"40550\",\"fileExt\":\"zip\",\"fdata\":\"{}\",\"fType\":1}"}"#,
        });
        let m_zip = message_from_row(&plain_zip);
        let att_zip = m_zip.attachment.expect("zip attachment");
        assert!(!att_zip.is_folder);
        assert_eq!(att_zip.file_count, 0);
    }
}
