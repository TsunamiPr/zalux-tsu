//! Model tin nhắn rich (Zalo OA / ZInstant) — clean-room, render theo model.
//!
//! Tin OA đến dưới dạng `chat.webcontent`, `chat.webcontent.v2`, `webchat`
//! (action-list) hoặc `msginfo.actionlist`. `content` thường là JSON lồng
//! JSON: `params` là chuỗi escape, bên trong lại là `customMsg`, `bundle_data`,
//! `item` dạng chuỗi escape tiếp. Module này cung cấp:
//!
//! - [`deep_decode`]: mở đệ quy MỌI chuỗi JSON lồng (không chỉ 1–2 lớp gốc như
//!   `chat::parse_jsonish`), hỗ trợ giá trị escape hai lần.
//! - [`rich_from_content`]: dựng [`RichMessage`] từ `content` — text bản địa
//!   `customMsg.msg.vi|en|my`, tham số `%1$s`/`$1$s`, `highLightsV2`, action
//!   list, thẻ link/webcontent, `bundle_data` (broadcastId, icons,
//!   showReaction, single/multi).
//! - [`fetch_zinstant_payload`] + [`hydrate`]: tải `data_url` (ZInstant HTML,
//!   content-type có thể là `application/octet-stream`) bất đồng bộ có timeout
//!   và cache JSON sidecar trong app data; fetch lỗi thì giữ bản fallback.
//! - [`parse_zinstant_html`] / [`parse_zinstant_payload`]: parser HTML tối giản
//!   tự viết — chỉ trích nội dung hiển thị (đoạn text, span đậm, ảnh, liên
//!   kết, nút bấm qua `data-click-data`/`data-click-action`, banner từ CSS
//!   `content: url(...)`, biến thể dark `--theme-dark`) và blob JSON trong
//!   `<zinstant-attr-theme>`. Không thực thi script/CSS; mọi URL đi qua
//!   [`sanitize_url`] (chỉ giữ http/https).
//!
//! UI KHÔNG bao giờ innerHTML chuỗi HTML remote; chỉ render qua model.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{Map, Value};

// ---------------------------------------------------------------------------
// Model
// ---------------------------------------------------------------------------

/// Nguồn gốc nội dung rich; quyết định UI có cần hydrate HTML hay không.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum RichSource {
    /// Text decode từ template action-list (`msginfo.actionlist`).
    ActionText,
    /// ZInstant/webcontent decode cục bộ (bundle_data, item, customMsg) — chưa
    /// nạp HTML từ `data_url`.
    ZinstantLocal,
    /// Đã nạp + parse HTML từ `data_url` và gộp vào model.
    ZinstantHtml,
    /// Thẻ link thường (title/description/href/thumb).
    WebLink,
    /// Webcontent OA không phân loại được nhưng vẫn có nội dung decodable.
    OAWebcontent,
}

impl Default for RichSource {
    fn default() -> Self {
        Self::OAWebcontent
    }
}

/// Một đoạn text inline: chữ thường/đậm/nghiêng (từ `<b>`/`<i>`/highlight)
/// và liên kết.
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct RichSpan {
    pub text: String,
    pub bold: bool,
    pub italic: bool,
    /// URL đã sanitize (chỉ http(s)); `None` nếu không phải link.
    pub href: Option<String>,
}

/// Chuỗi inline gồm nhiều span (text thường + tham số highlight).
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct RichInline(pub Vec<RichSpan>);

impl RichInline {
    pub fn from_text(text: impl Into<String>) -> Self {
        let text = collapse_ws(&text.into());
        if text.is_empty() {
            return Self(Vec::new());
        }
        Self(vec![RichSpan {
            text,
            bold: false,
            italic: false,
            href: None,
        }])
    }

    /// Text phẳng của cả đoạn (label nút, preview...). Các span giữ nguyên
    /// khoảng trắng biên nên nối trực tiếp là ra câu đúng.
    pub fn plain(&self) -> String {
        collapse_ws(
            &self
                .0
                .iter()
                .map(|s| s.text.as_str())
                .collect::<Vec<_>>()
                .concat(),
        )
    }

    pub fn is_empty(&self) -> bool {
        self.plain().is_empty()
    }
}

/// Khối nội dung cấp block của thẻ rich.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum RichBlock {
    Heading(RichInline),
    Paragraph(RichInline),
    Image { url: String, alt: String },
    Button { label: String, url: String, action: String },
    List(Vec<RichInline>),
    /// Bảng thông tin key-value (thẻ ZNS / OA xác nhận lịch hẹn, giao dịch, ưu đãi).
    Table(Vec<(String, String)>),
}

/// Liên kết phụ (không phải nút) thu từ `href`/`<a>`.
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct RichLink {
    pub label: String,
    pub url: String,
}

/// Thẻ con dạng link-card trong payload OA (nhiều mục `items`).
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct RichCard {
    pub title: String,
    pub description: String,
    pub url: String,
    pub image: String,
}

/// Trường định danh broadcast OA lấy từ `bundle_data`.
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct RichOaInfo {
    pub broadcast_id: String,
    /// URL icon (đã sanitize) từ `bundle_data.icons` / `customMsg.iconUrl`.
    pub icons: Vec<String>,
    pub show_reaction: bool,
    /// `single` | `multi` — kiểu hiển thị reaction OA.
    pub template_kind: String,
    pub template_id: String,
}

/// Thẻ chào mừng / ecard Zalo (`"… đang sử dụng Zalo"` + nút gửi lời chào bằng Sticker).
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct RichGreeting {
    /// Ảnh nền ecard (`href`, vd `ecard_wb_middle_1@2x_...png`).
    pub bg_url: String,
    /// Avatar người dùng (đã nâng cấp https để đi qua `zasset://`).
    pub avatar_url: String,
    /// UID người liên quan từ `bundle_data.friend_uid`.
    pub friend_uid: String,
    /// Nhãn hướng dẫn / CTA (vd `"Chọn một sticker dưới đây để gửi lời chào"`).
    pub action_label: String,
    /// Bộ sticker gợi ý (`catId`, vd `10651`).
    pub cat_id: i64,
    /// Sticker chính gợi ý (`id`, vd `26236`).
    pub sticker_id: i64,
    /// Loại sticker (`type`, vd `7`).
    pub sticker_type: i64,
    /// Danh sách nhiều sticker chào kèm theo `data.stickerList` (nếu server cung cấp).
    pub stickers: Vec<(i64, i64, i64)>,
    /// `true` chỉ khi thực sự là thiệp kết bạn mới (`templateId=16321` / `target=new_friend` / từ khoá kết bạn).
    pub is_new_friend: bool,
    /// `true` khi là thiệp chúc mừng sinh nhật (tuyệt đối không hiển thị nội dung `"đã trở thành bạn bè"`).
    pub is_birthday: bool,
}

pub fn text_looks_birthday(s: &str) -> bool {
    let low = s.to_lowercase();
    low.contains("sinh nhật")
        || low.contains("sinh nhat")
        || low.contains("birthday")
        || low.contains("hpbd")
        || low.contains("snvv")
        || low.contains("tuổi mới")
        || low.contains("tuoi moi")
        || low.contains("ecard_bd")
        || low.contains("ecard_sn")
        || low.contains("target=birthday")
}

pub fn text_looks_new_friend(s: &str) -> bool {
    let low = s.to_lowercase();
    low.contains("kết bạn")
        || low.contains("ket ban")
        || low.contains("trở thành bạn")
        || low.contains("tro thanh ban")
        || low.contains("là bạn bè")
        || low.contains("la ban be")
        || low.contains(" là bạn của nhau")
        || low.contains("become friends")
        || low.contains("now friends")
        || low.contains("is now your friend")
        || low.contains("đang sử dụng zalo")
        || low.contains("target=new_friend")
        || low.contains("16321")
}

/// Toàn bộ nội dung rich đã giải mã của một tin nhắn.
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct RichMessage {
    pub title: String,
    pub subtitle: String,
    /// Logo thương hiệu ngang ở góc trên thẻ ZNS (`sections[].logo.l`).
    pub logo: String,
    /// Biến thể tối của logo thương hiệu (`sections[].logo.d`).
    pub logo_dark: Option<String>,
    /// Ảnh banner sáng (CSS `content: url(...)` hoặc bundle_data/slider).
    pub banner: String,
    /// Biến thể dark của banner (`--theme-dark`), nếu template khai báo.
    pub banner_dark: Option<String>,
    pub blocks: Vec<RichBlock>,
    pub links: Vec<RichLink>,
    pub cards: Vec<RichCard>,
    /// ZInstant data URL (`...?data=html`) chờ hydrate; rỗng nếu không có.
    pub data_url: String,
    pub oa: Option<RichOaInfo>,
    /// Thẻ chào mừng / ecard gửi sticker (vd `attType: "4"`, `action: "show.profile"`).
    pub greeting: Option<RichGreeting>,
    pub source: RichSource,
}

impl RichMessage {
    /// Không còn bất kỳ thông tin nào để hiển thị.
    pub fn is_empty(&self) -> bool {
        self.title.is_empty()
            && self.subtitle.is_empty()
            && self.logo.is_empty()
            && self.banner.is_empty()
            && self.blocks.is_empty()
            && self.links.is_empty()
            && self.cards.is_empty()
            && self.data_url.is_empty()
            && self.oa.is_none()
            && self.greeting.is_none()
    }

    /// Có thứ đáng hiển thị cho UI không (bubble rich thay bubble text)?
    /// Khác `is_empty`: model chỉ chứa metadata OA (icon/broadcastId) —
    /// thường gặp trên thẻ quảng cáo cuya nội dung nằm hết trong ZInstant
    /// HTML — vẫn `Some` nhưng KHÔNG renderable; UI phải rơi về bubble text
    /// thay vì khung icon trống ("broken HTML box").
    pub fn renderable(&self) -> bool {
        !(self.title.is_empty()
            && self.subtitle.is_empty()
            && self.logo.is_empty()
            && self.banner.is_empty()
            && self.blocks.is_empty()
            && self.links.is_empty()
            && self.cards.is_empty()
            && self.data_url.is_empty()
            && self.greeting.is_none())
    }
}

// ---------------------------------------------------------------------------
// JSON lồng JSON
// ---------------------------------------------------------------------------

fn looks_like_json(s: &str) -> bool {
    let t = s.trim();
    ((t.starts_with('{') && t.ends_with('}')) || (t.starts_with('[') && t.ends_with(']')))
        && t.len() > 1
}

fn starts_like_json(s: &str) -> bool {
    let t = s.trim();
    looks_like_json(t) || (t.starts_with('"') && t.len() > 1)
}

/// Mở chuỗi lồng JSON ở gốc (tối đa 4 lớp) — tương tự `chat::parse_jsonish`
/// nhưng đủ cho escape kép trong payload OA.
pub fn parse_jsonish(raw: &str) -> Option<Value> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut value: Value = serde_json::from_str(trimmed).ok()?;
    for _ in 0..4 {
        let next = match &value {
            Value::String(s) if starts_like_json(s) => serde_json::from_str::<Value>(s.trim()).ok(),
            _ => None,
        };
        match next {
            Some(v) => value = v,
            None => break,
        }
    }
    Some(value)
}

/// Đệ quy mở MỌI giá trị chuỗi là JSON lồng trong cây (params → item →
/// customMsg → bundle_data → meta/attrs của data_url...). Chuỗi escape hai
/// lần được unwrap nhiều lớp, có chặn độ sâu để không lặp bệnh hoạn.
pub fn deep_decode(value: &Value) -> Value {
    deep_decode_at(value, 0)
}

fn deep_decode_at(value: &Value, depth: usize) -> Value {
    if depth > 6 {
        return value.clone();
    }
    match value {
        Value::String(s) => {
            // Vòng unwrap: `"{"a":1}"` → String tiếp theo → Object.
            let mut current = s.trim().to_string();
            let mut parsed: Option<Value> = None;
            for _ in 0..4 {
                if !starts_like_json(&current) {
                    break;
                }
                match serde_json::from_str::<Value>(&current) {
                    Ok(Value::String(inner)) => current = inner.trim().to_string(),
                    Ok(next) => {
                        parsed = Some(next);
                        break;
                    }
                    Err(_) => break,
                }
            }
            match parsed {
                Some(v) => deep_decode_at(&v, depth + 1),
                None => Value::String(s.clone()),
            }
        }
        Value::Object(m) => {
            let mut out = Map::with_capacity(m.len());
            for (k, v) in m {
                out.insert(k.clone(), deep_decode_at(v, depth + 1));
            }
            Value::Object(out)
        }
        Value::Array(a) => Value::Array(a.iter().map(|v| deep_decode_at(v, depth + 1)).collect()),
        other => other.clone(),
    }
}

/// Parse `content` thô (string JSON/escape) rồi deep decode.
/// Hỗ trợ cả gốc là Object lẫn gốc là Array (`chat.list.action` dạng `[header, item1, item2...]`).
pub fn decode_content(content: &str) -> Option<Value> {
    let root = parse_jsonish(content)?;
    let root = deep_decode(&root);
    match root {
        Value::Object(mut map) => {
            // Giải cứu các dòng OA cũ lỡ bị bọc dưới `{"text": "[{...},{...}]"}` hoặc `{"text": "{...}"}`:
            if map.get("attaches").is_none() && map.get("title").is_none() {
                match map.get("text").cloned() {
                    Some(Value::Array(items)) if !items.is_empty() => {
                        if let Some(first) = items.first().and_then(Value::as_object) {
                            for (k, v) in first {
                                map.entry(k.clone()).or_insert_with(|| v.clone());
                            }
                        }
                        map.insert("attaches".to_string(), Value::Array(items));
                    }
                    Some(Value::Object(inner)) if !inner.is_empty() => {
                        for (k, v) in inner {
                            map.entry(k).or_insert(v);
                        }
                    }
                    _ => {}
                }
            }
            Some(Value::Object(map))
        }
        Value::Array(items) if !items.is_empty() => {
            let mut map = items
                .first()
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            map.insert("attaches".to_string(), Value::Array(items));
            Some(Value::Object(map))
        }
        _ => None,
    }
}

/// Trần dung lượng sau giải nén cho payload rich message (gzip/zlib). Template
/// thật chỉ vài chục KB; chặn "bom giải nén" vài MB nở ra hàng GB gây OOM.
const MAX_DECOMPRESSED_BYTES: u64 = 8 * 1024 * 1024;

/// Trần dung lượng body tải về từ `data_url` (trước giải nén).
const MAX_PAYLOAD_BYTES: usize = 4 * 1024 * 1024;

/// Đọc hết `r` nhưng trả lỗi nếu vượt `limit` byte.
fn read_to_end_capped<R: std::io::Read>(r: R, limit: u64) -> std::io::Result<Vec<u8>> {
    use std::io::Read as _;
    let mut out = Vec::new();
    r.take(limit + 1).read_to_end(&mut out)?;
    if out.len() as u64 > limit {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "dữ liệu giải nén vượt giới hạn",
        ));
    }
    Ok(out)
}

/// Giải mã trường `zinstantData.data` dạng `base64(gzip/zlib(JSON))` của `chat.webcontent.v2`
/// (chứa `item`, `pcItem`, và `bundle_data` cho các thẻ ZNS như Long Châu, MBBank...).
fn decode_zinstant_data_blob(zin_data: &Value) -> Value {
    let raw_str = match zin_data {
        Value::Object(m) => m.get("data").and_then(Value::as_str),
        Value::String(s) => Some(s.as_str()),
        _ => None,
    };
    let Some(s) = raw_str.map(str::trim).filter(|s| s.len() >= 12) else {
        return Value::Null;
    };
    use base64::Engine as _;
    let Ok(bytes) = base64::engine::general_purpose::STANDARD
        .decode(s)
        .or_else(|_| base64::engine::general_purpose::STANDARD_NO_PAD.decode(s))
        .or_else(|_| base64::engine::general_purpose::URL_SAFE.decode(s))
        .or_else(|_| base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(s))
    else {
        return Value::Null;
    };
    let unpacked: Vec<u8> = if bytes.len() >= 2 && bytes[0] == 0x1f && bytes[1] == 0x8b {
        match read_to_end_capped(
            flate2::read::GzDecoder::new(bytes.as_slice()),
            MAX_DECOMPRESSED_BYTES,
        ) {
            Ok(out) => out,
            Err(_) => return Value::Null,
        }
    } else if bytes.len() >= 2 && bytes[0] == 0x78 && matches!(bytes[1], 0x01 | 0x9c | 0xda) {
        match read_to_end_capped(
            flate2::read::ZlibDecoder::new(bytes.as_slice()),
            MAX_DECOMPRESSED_BYTES,
        ) {
            Ok(out) => out,
            Err(_) => return Value::Null,
        }
    } else {
        bytes
    };
    serde_json::from_slice::<Value>(&unpacked)
        .ok()
        .map(|v| deep_decode(&v))
        .unwrap_or(Value::Null)
}

fn is_null_placeholder(s: &str) -> bool {
    s.eq_ignore_ascii_case("null") || s.eq_ignore_ascii_case("undefined")
}

fn as_str(v: Option<&Value>) -> Option<&str> {
    v.and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && !is_null_placeholder(s))
}

/// String từ giá trị JSON (accept number/bool nhỏ, bỏ qua cấu trúc và chuỗi `"null"`/`"undefined"`).
fn as_scalar(v: Option<&Value>) -> Option<String> {
    match v? {
        Value::String(s) => {
            let t = s.trim();
            (!t.is_empty() && !is_null_placeholder(t)).then(|| t.to_string())
        }
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

/// Field string đầu tiên khớp key, tìm theo thứ tự layer đã deep decode.
fn field(layers: &[&Value], keys: &[&str]) -> Option<String> {
    for layer in layers {
        let Some(obj) = layer.as_object() else { continue };
        for key in keys {
            if let Some(s) = as_scalar(obj.get(*key)) {
                return Some(s);
            }
        }
    }
    None
}

fn field_val<'a>(layers: &[&'a Value], key: &str) -> Option<&'a Value> {
    layers
        .iter()
        .filter_map(|l| l.as_object())
        .find_map(|o| o.get(key))
        .filter(|v| !v.is_null())
}

/// Tìm chuỗi theo key ở bất kỳ độ sâu nào (data_url nằm trong item/bundle...).
fn find_key_string(value: &Value, keys: &[&str], depth: usize) -> Option<String> {
    if depth > 6 {
        return None;
    }
    match value {
        Value::Object(m) => {
            for key in keys {
                if let Some(s) = as_str(m.get(*key)) {
                    return Some(s.to_string());
                }
            }
            m.values().find_map(|v| find_key_string(v, keys, depth + 1))
        }
        Value::Array(a) => a
            .iter()
            .find_map(|v| find_key_string(v, keys, depth + 1)),
        _ => None,
    }
}

/// Nhận diện URL tài nguyên tĩnh (`.js`, `.css`, script ZInstant) KHÔNG phải đích điều hướng cho người dùng.
pub fn is_static_asset_url(raw: &str) -> bool {
    let low = raw.trim().to_ascii_lowercase();
    let no_q = low.split('?').next().unwrap_or(&low);
    if no_q.ends_with(".js")
        || no_q.ends_with(".mjs")
        || no_q.ends_with(".css")
        || no_q.ends_with(".map")
        || no_q.contains("/static/js/")
        || no_q.contains("/static/css/")
        || no_q.contains("zinstant.zadn.vn/static/")
    {
        return true;
    }
    false
}

/// Chỉ giữ URL http(s) hợp lệ; mọi scheme khác (javascript:, data:, ftp:,
/// URL tương đối, rỗng) bị loại.
pub fn sanitize_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if !lower.starts_with("http://") && !lower.starts_with("https://") {
        return None;
    }
    let parsed = url::Url::parse(trimmed).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    if parsed.host_str().unwrap_or("").is_empty() {
        return None;
    }
    Some(String::from(parsed))
}

/// Chuẩn hoá số điện thoại thành `tel:<digits>` an toàn cho nút `oa.open.phone`.
pub fn sanitize_tel_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
        return None;
    }
    let body = trimmed
        .strip_prefix("tel:")
        .or_else(|| trimmed.strip_prefix("TEL:"))
        .unwrap_or(trimmed)
        .trim();
    let cleaned: String = body
        .chars()
        .filter(|c| c.is_ascii_digit() || *c == '+')
        .collect();
    if cleaned.chars().filter(|c| c.is_ascii_digit()).count() < 4 {
        return None;
    }
    Some(format!("tel:{cleaned}"))
}

/// `data-click-data` có thể là URL trần hoặc JSON escape chứa url/href/phone.
fn click_data_url(raw: &str) -> Option<String> {
    if starts_like_json(raw) {
        let v = deep_decode(&Value::String(raw.to_string()));
        if let Some(u) = find_key_string(&v, &["url", "href", "link", "targetUrl", "dataUrl"], 0) {
            if let Some(s) = sanitize_url(&u) {
                return Some(s);
            }
        }
        if let Some(ph) = find_key_string(&v, &["phone_code", "phone", "phoneNumber", "tel"], 0) {
            if let Some(tel) = sanitize_tel_url(&ph) {
                return Some(tel);
            }
        }
    }
    if raw.trim().to_ascii_lowercase().starts_with("tel:") {
        return sanitize_tel_url(raw);
    }
    sanitize_url(raw)
}

/// URL từ value JSON của key click: sau deep_decode, `data-click-data` có thể
/// đã trở thành object `{url:...}` hoặc `{phone_code:...}` thay vì chuỗi escape.
fn extract_url_candidate(v: Option<&Value>) -> Option<String> {
    match v? {
        Value::String(s) => click_data_url(s),
        Value::Object(_) => {
            if let Some(u) =
                find_key_string(v?, &["url", "href", "link", "targetUrl", "dataUrl"], 0)
                    .and_then(|s| sanitize_url(&s))
            {
                return Some(u);
            }
            find_key_string(v?, &["phone_code", "phone", "phoneNumber", "tel"], 0)
                .and_then(|s| sanitize_tel_url(&s))
        }
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Template & highlight
// ---------------------------------------------------------------------------

/// Tham số template: text + có phải segment highlight (`highLightsV2`) không.
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct RichArg {
    pub text: String,
    pub bold: bool,
}

/// Ưu tiên bản địa hóa: `vi` → `en` → `my`; nhận cả chuỗi thuần.
fn localized_text(value: &Value) -> Option<String> {
    if let Value::String(s) = value {
        let t = s.trim();
        if !t.is_empty() && !starts_like_json(t) {
            return Some(t.to_string());
        }
    }
    let obj = value.as_object()?;
    for key in ["vi", "en", "my"] {
        if let Some(s) = as_str(obj.get(key)) {
            return Some(s.to_string());
        }
    }
    None
}

fn push_arg(out: &mut Vec<RichArg>, value: &Value) {
    match value {
        Value::String(s) => out.push(RichArg {
            text: s.trim().to_string(),
            bold: false,
        }),
        Value::Number(n) => out.push(RichArg {
            text: n.to_string(),
            bold: false,
        }),
        Value::Object(o) => {
            // `dpn` là tên hiển thị được Zalo highlight → giữ bold để UI đậm
            // hóa như app PC. Entry rỗng vẫn chiếm slot index.
            let dpn = as_str(o.get("dpn"));
            let text = dpn
                .or_else(|| as_str(o.get("value")))
                .or_else(|| as_str(o.get("text")))
                .or_else(|| as_str(o.get("name")))
                .unwrap_or("")
                .to_string();
            out.push(RichArg {
                text,
                bold: dpn.is_some(),
            });
        }
        _ => out.push(RichArg::default()),
    }
}

/// Tham số template: `highLightsV2` trước, fallback `args`/`values`.
fn action_args(params: &Value) -> Vec<RichArg> {
    let mut args = Vec::new();
    if let Some(arr) = field_val(&[params], "highLightsV2").and_then(Value::as_array) {
        for item in arr {
            push_arg(&mut args, item);
        }
    }
    if args.iter().all(|a| a.text.trim().is_empty()) {
        args.clear();
        for key in ["args", "values"] {
            if let Some(arr) = field_val(&[params], key).and_then(Value::as_array) {
                for item in arr {
                    push_arg(&mut args, item);
                }
            }
            if !args.is_empty() {
                break;
            }
        }
    }
    args
}

/// Thay `%1$s` và `$1$s`; thiếu tham số thì BỎ placeholder (không sót `%n$s`).
/// Mỗi tham số thay vào là một span riêng; highlight (`dpn`) mang bold.
/// Literal giữ khoảng trắng biên để UI nối span trực tiếp vẫn đúng câu, nhưng
/// hai literal liền kề (arg bị bỏ qua) không được nhân đôi dấu cách.
pub fn fill_spans(template: &str, args: &[RichArg]) -> Vec<RichSpan> {
    fn push_literal(spans: &mut Vec<RichSpan>, raw: &mut String) {
        let mut text = std::mem::take(raw);
        text = squash_ws(&text);
        if text.trim().is_empty() {
            return;
        }
        if let Some(last) = spans.last() {
            // Chỉ dedupe khi span trước là literal còn giữ dấu cách đuôi
            // (arg đã trim nên không bao giờ kết thúc bằng space).
            if !last.bold && last.href.is_none() && last.text.ends_with(' ') {
                while text.starts_with(' ') {
                    text.remove(0);
                }
                if text.trim().is_empty() {
                    return;
                }
            }
        }
        spans.push(RichSpan {
            text,
            bold: false,
            italic: false,
            href: None,
        });
    }
    let bytes = template.as_bytes();
    let mut spans: Vec<RichSpan> = Vec::new();
    let mut literal = String::new();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%' || bytes[i] == b'$' {
            let mut j = i + 1;
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                j += 1;
            }
            if j > i + 1
                && j < bytes.len()
                && bytes[j] == b'$'
                && j + 1 < bytes.len()
                && bytes[j + 1] == b's'
            {
                let n: usize = template[i + 1..j].parse().unwrap_or(0);
                if n >= 1 {
                    push_literal(&mut spans, &mut literal);
                    if let Some(arg) = args.get(n - 1) {
                        if !arg.text.trim().is_empty() {
                            spans.push(RichSpan {
                                text: collapse_ws(&arg.text),
                                bold: arg.bold,
                                italic: false,
                                href: None,
                            });
                        }
                    }
                }
                i = j + 2;
                continue;
            }
        }
        let ch = template[i..].chars().next().unwrap();
        literal.push(ch);
        i += ch.len_utf8();
    }
    push_literal(&mut spans, &mut literal);
    spans
}

/// Gộp chuỗi whitespace thành một dấu cách NHƯNG giữ khoảng trắng biên
/// (cần để UI nối span trực tiếp vẫn đúng câu).
fn squash_ws(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut pending = false;
    for ch in text.chars() {
        if ch.is_whitespace() {
            pending = true;
            continue;
        }
        if pending {
            out.push(' ');
        }
        pending = false;
        out.push(ch);
    }
    if pending {
        out.push(' ');
    }
    out
}

fn collapse_ws(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut pending = false;
    for ch in text.chars() {
        if ch.is_whitespace() {
            if !out.is_empty() {
                pending = true;
            }
            continue;
        }
        if pending {
            out.push(' ');
        }
        pending = false;
        out.push(ch);
    }
    out
}

// ---------------------------------------------------------------------------
// rich_from_content
// ---------------------------------------------------------------------------

/// Dựng [`RichMessage`] từ `content` gốc của tin `chat.webcontent(.v2)`,
/// `webchat` action-list hoặc thẻ link OA. Trả `None` khi không giải mã được
/// gì có nghĩa (caller giữ fallback text hiện hữu, không `[Tin nhắn]` giả).
pub fn rich_from_content(msg_type: &str, content: &str) -> Option<RichMessage> {
    let root = decode_content(content)?;
    let msg_type = msg_type.trim().to_lowercase();

    // Layer lookup (sau deep decode, mọi string lồng đã là object):
    // gốc → params → zinstantMsg → zinstantData (giải mã base64+gzip nếu có) → customMsg → item → bundle_data.
    let params = field_val(&[&root], "params")
        .cloned()
        .unwrap_or(Value::Null);
    let zin_msg = field_val(&[&root, &params], "zinstantMsg")
        .cloned()
        .unwrap_or(Value::Null);
    let zin_data = field_val(&[&root, &params], "zinstantData")
        .cloned()
        .unwrap_or(Value::Null);
    let zin_unpacked = decode_zinstant_data_blob(&zin_data);
    let custom = field_val(&[&root, &params, &zin_msg, &zin_unpacked], "customMsg")
        .cloned()
        .unwrap_or(Value::Null);
    let item = field_val(&[&root, &params, &custom, &zin_unpacked], "item")
        .cloned()
        .unwrap_or(Value::Null);
    let bundle = field_val(&[&root, &params, &item, &zin_unpacked, &zin_data], "bundle_data")
        .or_else(|| field_val(&[&root, &params, &zin_unpacked, &zin_data], "bundleData"))
        .cloned()
        .unwrap_or(Value::Null);
    let ext_info = field_val(&[&root, &params], "extInfo")
        .cloned()
        .unwrap_or(Value::Null);
    let remains = field_val(&[&root, &params], "remains")
        .cloned()
        .unwrap_or(Value::Null);
    let extra_val = field_val(&[&root, &params], "extra")
        .cloned()
        .unwrap_or(Value::Null);

    let action = field(&[&root], &["action"]).unwrap_or_default();
    let action_low = action.to_ascii_lowercase();
    let root_title_low = field(&[&root], &["title"])
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    if action_low == "rtf"
        || action_low.contains("call")
        || root_title_low == "sendbubblemessage"
        || root_title_low == "sendgroupcallmessage"
    {
        // Tin định dạng văn bản RTF (`action: "rtf"`) và nhật ký cuộc gọi 1:1 / nhóm
        // (`recommened.calltime`, `recommened.misscall`, `recommened.groupcall`,
        // `sendBubbleMessage`, `sendGroupCallMessage`) có renderer chuyên biệt,
        // KHÔNG để rơi vào OA RichCard.
        return None;
    }
    let att_type = field(&[&root], &["attType"]).unwrap_or_default();
    let is_action_list = action.eq_ignore_ascii_case("msginfo.actionlist")
        || msg_type == "msginfo.actionlist";
    let is_webcontent = matches!(
        msg_type.as_str(),
        "chat.webcontent"
            | "chat.webcontent.v2"
            | "webchat"
            | "chat.list.action"
            | "chat.list"
            | "chat.ecard"
            | "15"
            | "24"
            | "52"
            | "53"
            | "61"
    ) || msg_type.starts_with("chat.list.")
        || msg_type.starts_with("chat.oa")
        || msg_type.starts_with("oa.");

    let mut rich = RichMessage::default();

    // Nhận diện thẻ chào mừng / ecard Zalo (`attType: "4"`, `action: "show.profile"`
    // hoặc `chat.ecard` kèm `action.open.sendsticker` / ảnh nền `ecard_`).
    if let Some(greeting) = extract_greeting_ecard(&root, &params, &msg_type, &action, &att_type) {
        rich.title = collapse_ws(
            &field(&[&root, &params], &["title", "heading", "notifyTxt"]).unwrap_or_default(),
        );
        rich.subtitle = collapse_ws(
            &field(&[&root, &params], &["description", "desc", "previewTxt"]).unwrap_or_default(),
        );
        rich.greeting = Some(greeting);
        rich.source = RichSource::OAWebcontent;
        return Some(rich);
    }

    // Text chính: template `msg.vi|en|my` + tham số `highLightsV2`, tìm theo
    // thứ tự layer custom → params → zinstantMsg → bundle.
    let text_layers: [&Value; 4] = [&custom, &params, &zin_msg, &bundle];
    let mut filled: Option<Vec<RichSpan>> = None;
    for layer in text_layers {
        let Some(msg) = field_val(&[layer], "msg") else {
            continue;
        };
        let template = localized_text(msg);
        let Some(template) = template.filter(|t| !t.trim().is_empty()) else {
            continue;
        };
        // highLightsV2 có thể nằm cạnh msg HOẶC ở layer cha (params).
        let mut args = action_args(layer);
        if args.is_empty() {
            for l2 in [&params, &bundle, &zin_msg, &root] {
                args = action_args(l2);
                if !args.is_empty() {
                    break;
                }
            }
        }
        let spans = fill_spans(&template, &args);
        if !spans.is_empty() {
            filled = Some(spans);
            break;
        }
    }
    if let Some(spans) = filled {
        rich.blocks.push(RichBlock::Paragraph(RichInline(spans)));
    }
    // customMsg có thể chỉ có nội dung trần (không msg object).
    if rich.blocks.is_empty() {
        if let Some(t) = field(&[&custom], &["content", "text"]).filter(|_| !is_action_list) {
            let inline = RichInline::from_text(t);
            if !inline.is_empty() {
                rich.blocks.push(RichBlock::Paragraph(inline));
            }
        }
    }

    // Title / subtitle (action-list không có title riêng).
    if !is_action_list {
        let title_layers: [&Value; 6] = [&root, &bundle, &item, &zin_msg, &custom, &params];
        rich.title = collapse_ws(&field(&title_layers, &["title", "heading"]).unwrap_or_default());
        rich.subtitle = collapse_ws(
            &field(&title_layers, &["description", "desc"]).unwrap_or_default(),
        );
    }

    // Banner + icon. `background`/`bg` là candidate của bundle_data OA.
    let banner_layers: [&Value; 5] = [&bundle, &item, &root, &params, &zin_data];
    rich.banner = [
        "bannerUrl",
        "banner",
        "coverUrl",
        "cover",
        "background",
        "bg",
        "imageUrl",
        "image",
        "thumb",
    ]
    .iter()
    .find_map(|k| {
        field(&banner_layers, &[*k])
            .and_then(|v| sanitize_url(&v))
            .filter(|u| !u.to_ascii_lowercase().contains("reminder_"))
    })
    .unwrap_or_default();
    rich.banner_dark = find_key_string(
        &bundle,
        &["bannerDarkUrl", "darkBannerUrl", "bannerUrlDark"],
        0,
    )
    .and_then(|v| sanitize_url(&v));

    // ZInstant: ưu tiên `pcItem.data_url` (HTML cho PC, `data_type: 4`) trước `item.data_url` (FlatBuffers mobile).
    let pc_item = field_val(&[&root, &params, &custom, &zin_unpacked], "pcItem")
        .cloned()
        .unwrap_or(Value::Null);
    rich.data_url = find_key_string(&pc_item, &["data_url", "dataUrl", "zinstantUrl", "htmlUrl"], 0)
        .or_else(|| find_key_string(&zin_unpacked, &["data_url", "dataUrl", "zinstantUrl", "htmlUrl"], 0))
        .or_else(|| find_key_string(&root, &["data_url", "dataUrl", "zinstantUrl", "htmlUrl"], 0))
        .unwrap_or_default();
    let zinstant_id = field(
        &[&pc_item, &item, &zin_unpacked, &root, &params],
        &["zinstantdata_id", "zinstantDataId"],
    )
    .unwrap_or_default();
    let template_id = find_key_string(&root, &["templateId", "template_id"], 0)
        .or_else(|| find_key_string(&zin_unpacked, &["templateId", "template_id"], 0))
        .or_else(|| field(&[&zin_data, &bundle], &["templateId", "template_id"]))
        .or_else(|| {
            zinstant_id
                .strip_prefix("templateId=")
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        })
        .unwrap_or_default();
    let bundle_friend_uid = field(&[&bundle], &["friend_uid", "friendUid"]).unwrap_or_default();

    // Nhận diện sớm thẻ chào ZInstant (`templateId=16321` / `bundle_data.friend_uid`)
    // TRƯỚC khi hydrate để UI render thẳng `.ecard-row`, phân biệt rõ Kết bạn vs Sinh nhật.
    let is_greeting_zinstant = !bundle_friend_uid.is_empty()
        || zinstant_id.contains("16321")
        || template_id == "16321";
    if is_greeting_zinstant {
        if rich.title.is_empty() {
            if let Some(first_txt) = rich.blocks.iter().find_map(|b| match b {
                RichBlock::Paragraph(i) | RichBlock::Heading(i) => {
                    let s = i.plain().trim().to_string();
                    (!s.is_empty()).then_some(s)
                }
                _ => None,
            }) {
                rich.title = first_txt;
            }
        }
        let probe = format!("{} {} {} {}", rich.title, rich.subtitle, zinstant_id, template_id);
        let bday = text_looks_birthday(&probe);
        let new_fr = !bday
            && (zinstant_id.contains("16321")
                || template_id == "16321"
                || text_looks_new_friend(&probe)
                || rich.title.is_empty());
        rich.blocks.clear();
        rich.greeting = Some(RichGreeting {
            bg_url: String::new(),
            avatar_url: String::new(),
            friend_uid: bundle_friend_uid,
            action_label: if bday {
                "Chọn một sticker dưới đây để gửi lời chúc".to_string()
            } else {
                "Chọn một sticker dưới đây để gửi lời chào".to_string()
            },
            cat_id: 0,
            sticker_id: 0,
            sticker_type: 7,
            stickers: Vec::new(),
            is_new_friend: new_fr,
            is_birthday: bday,
        });
        rich.source = if !rich.data_url.is_empty() {
            RichSource::ZinstantLocal
        } else {
            RichSource::OAWebcontent
        };
        return Some(rich);
    }

    // bundle_data: broadcastId, icons, showReaction, type single/multi.
    let mut oa = RichOaInfo {
        broadcast_id: field(&[&bundle, &root, &params], &["broadcastId", "broadcast_id"])
            .unwrap_or_default(),
        icons: Vec::new(),
        show_reaction: false,
        template_kind: field(&[&bundle], &["type"]).unwrap_or_default(),
        template_id: template_id.clone(),
    };
    if let Some(v) = field_val(&[&bundle, &root], "showReaction")
        .or_else(|| field_val(&[&bundle, &root], "show_reaction"))
    {
        oa.show_reaction = match v {
            Value::Bool(b) => *b,
            Value::Number(n) => n.as_i64().unwrap_or(0) != 0,
            Value::String(s) => matches!(s.trim(), "1" | "true"),
            _ => false,
        };
    }
    if let Some(icons) = field_val(&[&bundle], "icons").and_then(Value::as_array) {
        for icon in icons {
            let url = match icon {
                Value::String(s) => sanitize_url(s),
                Value::Object(o) => ["icon", "url", "href", "value"]
                    .iter()
                    .find_map(|k| as_str(o.get(*k)).and_then(sanitize_url)),
                _ => None,
            };
            if let Some(url) = url {
                if !oa.icons.contains(&url) {
                    oa.icons.push(url);
                }
            }
        }
    }
    if let Some(icon) = field(&[&custom], &["iconUrl", "icon"]).and_then(|v| sanitize_url(&v)) {
        if !oa.icons.contains(&icon) {
            oa.icons.push(icon);
        }
    }
    if let Some(icon) = field(&[&bundle], &["icon", "iconUrl"]).and_then(|v| sanitize_url(&v)) {
        if !oa.icons.contains(&icon) {
            oa.icons.push(icon);
        }
    }
    if !oa.broadcast_id.is_empty()
        || !oa.icons.is_empty()
        || oa.show_reaction
        || !oa.template_kind.is_empty()
        || !oa.template_id.is_empty()
    {
        rich.oa = Some(oa);
    }

    // Thẻ OA / ZNS v2 (`bundle_data.sections[]` gồm logo/slider/title/p/p_effect/table/cta/otp):
    // khi `sections[]` dựng được nội dung có cấu trúc thật, bỏ đoạn preview rút gọn từ
    // `zinstantMsg.customMsg` để không lặp lại 2 dòng đầu trước tiêu đề/bảng thật.
    let mut parsed_zns_sections = false;
    if !is_action_list {
        let zns_sections = field_val(&[&bundle, &zin_unpacked, &params, &root], "sections")
            .and_then(Value::as_array)
            .filter(|arr| {
                arr.iter().any(|item| {
                    item.as_object().is_some_and(|m| {
                        m.contains_key("logo")
                            || m.contains_key("slider")
                            || m.contains_key("p")
                            || m.contains_key("p_effect")
                            || m.contains_key("table")
                            || m.contains_key("cta")
                            || m.contains_key("otp")
                            || m.contains_key("rating")
                    })
                })
            });
        if let Some(secs) = zns_sections {
            let mut zns_rich = RichMessage::default();
            collect_zns_sections(secs, &mut zns_rich);
            if !zns_rich.title.is_empty()
                || !zns_rich.logo.is_empty()
                || !zns_rich.banner.is_empty()
                || !zns_rich.blocks.is_empty()
            {
                parsed_zns_sections = true;
                rich.blocks = zns_rich.blocks;
                if !zns_rich.title.is_empty() {
                    rich.title = zns_rich.title;
                }
                if !zns_rich.logo.is_empty() {
                    rich.logo = zns_rich.logo;
                }
                if zns_rich.logo_dark.is_some() {
                    rich.logo_dark = zns_rich.logo_dark;
                }
                if !zns_rich.banner.is_empty() {
                    rich.banner = zns_rich.banner;
                }
                if zns_rich.banner_dark.is_some() {
                    rich.banner_dark = zns_rich.banner_dark;
                }
                for l in zns_rich.links {
                    if !rich.links.iter().any(|x| x.url == l.url) {
                        rich.links.push(l);
                    }
                }
                // Vỏ template `17175`/`17230` dùng chung cho mọi OA — đã render đủ từ `bundle_data.sections[]`.
                rich.data_url.clear();
            }
        }
    }

    // Thẻ OA / ZNS có cấu trúc `elements[]`, `components[]`, `table` / `rows` / `fields` (xác nhận lịch hẹn,
    // giao dịch, khuyến mãi như Long Châu, MBBank...): đọc trước các nút hành động để giữ thứ tự tự nhiên.
    if !is_action_list && !parsed_zns_sections {
        for layer in [
            &params,
            &bundle,
            &zin_unpacked,
            &item,
            &custom,
            &zin_msg,
            &zin_data,
            &ext_info,
            &remains,
            &extra_val,
            &root,
        ] {
            collect_oa_structured_elements(layer, &mut rich);
        }
    }

    // Danh sách action → Button blocks. `cta`/`ctas` của bundle_data (object/array/
    // URL trần) cũng là nút bấm của thẻ.
    for key in [
        "actions",
        "actionList",
        "actionlist",
        "buttons",
        "ctas",
        "suggestedActions",
        "cta",
    ] {
        for layer in [
            &params,
            &bundle,
            &zin_unpacked,
            &item,
            &custom,
            &zin_msg,
            &zin_data,
            &ext_info,
            &remains,
            &extra_val,
            &root,
        ] {
            match field_val(&[layer], key) {
                Some(Value::Array(arr)) => {
                    for entry in arr {
                        push_action_button(entry, &mut rich.blocks);
                    }
                }
                Some(v @ (Value::Object(_) | Value::String(_))) => {
                    push_action_button(v, &mut rich.blocks);
                }
                _ => {}
            }
        }
    }

    // href chính → card (có title/mô tả) hoặc link thường. `clickData` của
    // item/bundle là JSON object lồng chứa url — đi qua extract_url_candidate.
    let href = ["href", "url", "link", "targetUrl", "clickData"]
        .iter()
        .find_map(|k| {
            field_val(&[&root, &item, &bundle, &params, &zin_msg], k)
                .and_then(|v| extract_url_candidate(Some(v)))
        });
    let thumb = ["thumb", "image", "imageUrl"]
        .iter()
        .find_map(|k| field(&[&root, &item, &bundle, &params], &[*k]).and_then(|v| sanitize_url(&v)));
    if !is_action_list {
        if let Some(url) = href.clone() {
            if !rich.title.is_empty() || !rich.subtitle.is_empty() || thumb.is_some() {
                rich.cards.push(RichCard {
                    title: rich.title.clone(),
                    description: rich.subtitle.clone(),
                    url,
                    image: thumb.unwrap_or_default(),
                });
            } else {
                rich.links.push(RichLink {
                    label: url.clone(),
                    url,
                });
            }
        }
    }
    // `items` kiểu danh sách thẻ (OA multi-card).
    if let Some(arr) = field_val(&[&params, &bundle, &root], "items").and_then(Value::as_array) {
        for it in arr {
            push_oa_card_or_button(it, &mut rich);
        }
    }

    // `attaches[]` từ `sync-v2` (OA broadcast nhiều bài như 1 bài chính + 3 dòng con bên dưới,
    // hoặc thẻ ZNS có nhiều thành phần đính kèm): `attaches[0]` đã nằm ở top-level nên chỉ bỏ
    // qua phần tử trùng hoàn toàn với header chính, giữ đủ các mục con `attaches[1..]`.
    if !is_action_list {
        if let Some(arr) = field_val(&[&root, &params], "attaches").and_then(Value::as_array) {
            for (idx, att) in arr.iter().enumerate() {
                if let Some(att_params) = att.get("params") {
                    collect_oa_structured_elements(att_params, &mut rich);
                }
                for sub_key in ["extInfo", "remains", "extra", "zinstantData", "zinstantMsg"] {
                    if let Some(sub_v) = att.get(sub_key) {
                        collect_oa_structured_elements(sub_v, &mut rich);
                    }
                }
                if idx == 0 {
                    // `attaches[0]` đã được ánh xạ vào title/subtitle/banner/href ở top-level;
                    // chỉ kiểm tra thêm nút hành động nếu có trong `attaches[0]`.
                    if let Some(btns) = att.get("buttons").and_then(Value::as_array) {
                        for b in btns {
                            push_action_button(b, &mut rich.blocks);
                        }
                    }
                    continue;
                }
                push_oa_card_or_button(att, &mut rich);
            }
        }
    }

    let has_text = !rich.blocks.is_empty() || !rich.title.is_empty() || !rich.subtitle.is_empty();

    // Với ZNS `chat.webcontent.v2` có `bundle_data` giải mã từ `zinstantData.data`,
    // `pcItem.data_url` (vd `templateId=17175`/`17230`) là vỏ template dùng chung cho nhiều OA khác nhau.
    // Khi `bundle_data` đã trích đủ nội dung có cấu trúc (bảng, nút, thẻ con), không hydrate vỏ chung đó
    // để tránh ghi đè dữ liệu thật bằng khung template rỗng.
    let has_structured_bundle = !zin_unpacked.is_null()
        && rich
            .blocks
            .iter()
            .any(|b| matches!(b, RichBlock::Table(_) | RichBlock::Button { .. }));
    if has_structured_bundle {
        rich.data_url.clear();
    }

    // Không decodable gì → None (giữ fallback text hiện hữu của caller).
    if !has_text && rich.cards.is_empty() && rich.links.is_empty() && rich.banner.is_empty() && rich.oa.is_none() && rich.data_url.is_empty() {
        return None;
    }
    // ZInstant thuần chưa có text → nhãn ngắn để hydrate bổ sung.
    if !is_action_list && !rich.data_url.is_empty() && rich.title.is_empty() && !has_text {
        rich.title = "Thẻ Zalo".to_string();
    }
    if is_action_list {
        rich.source = RichSource::ActionText;
    } else if !rich.data_url.is_empty() || !template_id.is_empty() {
        rich.source = RichSource::ZinstantLocal;
    } else if is_webcontent {
        rich.source = RichSource::OAWebcontent;
    } else if !rich.links.is_empty() || !rich.cards.is_empty() {
        rich.source = RichSource::WebLink;
    } else {
        rich.source = RichSource::OAWebcontent;
    };
    Some(rich)
}

/// Một entry action-list (`{label,url,action}` nhiều biến thể key) → Button.
fn push_action_button(entry: &Value, blocks: &mut Vec<RichBlock>) {
    let obj = match entry {
        Value::Object(o) => o,
        // Chuỗi đơn thuần là URL hành động.
        Value::String(s) => {
            if let Some(url) = sanitize_url(s).filter(|u| !is_static_asset_url(u)) {
                blocks.push(RichBlock::Button {
                    label: url.clone(),
                    url,
                    action: String::new(),
                });
            }
            return;
        }
        _ => return,
    };
    let label = ["actionLabel", "label", "text", "name", "title", "caption"]
        .iter()
        .find_map(|k| as_str(obj.get(*k)))
        .map(str::to_string)
        .or_else(|| {
            ["actionLabelv2", "actionLabelV2", "labelV2"]
                .iter()
                .find_map(|k| obj.get(*k).and_then(localized_text))
        })
        .unwrap_or_default();
    let url = [
        "url",
        "href",
        "link",
        "targetUrl",
        "dataUrl",
        "data-click-data",
        "dataClickData",
        "clickData",
        "payload",
        "default_action",
        "data",
        "content",
    ]
    .iter()
    .find_map(|k| extract_url_candidate(obj.get(*k)).filter(|u| !is_static_asset_url(u)))
    .or_else(|| {
        ["phone_code", "phone_number", "phoneNumber", "phone", "tel", "hotline"]
            .iter()
            .find_map(|k| as_scalar(obj.get(*k)).and_then(|s| sanitize_tel_url(&s)))
    })
    .unwrap_or_default();
    let action = [
        "action",
        "actionId",
        "actionType",
        "type",
        "cmd",
        "data-click-action",
        "dataClickAction",
    ]
    .iter()
    .find_map(|k| as_str(obj.get(*k)))
    .unwrap_or("")
    .to_string();
    if label.is_empty() && url.is_empty() && action.is_empty() {
        return;
    }
    let label = if label.is_empty() {
        if url.is_empty() {
            let low = action.to_ascii_lowercase();
            if low.contains("reminder") || low.contains("calendar") {
                "Xem nhắc hẹn".to_string()
            } else if low.contains("grouptopic") {
                "Xem".to_string()
            } else {
                action.clone()
            }
        } else {
            url.clone()
        }
    } else {
        collapse_ws(&label)
    };
    if blocks.iter().any(|b| {
        matches!(b, RichBlock::Button { label: l, url: u, action: a } if *l == label && *u == url && *a == action)
    }) {
        return;
    }
    blocks.push(RichBlock::Button { label, url, action });
}

/// Đọc 1 mục con trong `items[]` / `attaches[1..]` thành `RichCard` hoặc `RichBlock::Button`
/// (chống trùng tiêu đề + URL).
fn push_oa_card_or_button(it: &Value, rich: &mut RichMessage) {
    let t = collapse_ws(
        &field(&[it], &["title", "name", "label", "text", "content"]).unwrap_or_default(),
    );
    let d = collapse_ws(&field(&[it], &["description", "desc", "subtitle"]).unwrap_or_default());
    let u = [
        "href",
        "url",
        "link",
        "targetUrl",
        "default_action",
        "clickData",
        "payload",
        "params",
    ]
    .iter()
    .find_map(|k| extract_url_candidate(it.get(*k)).filter(|u| !is_static_asset_url(u)))
    .unwrap_or_default();
    let img = ["thumb", "image", "image_url", "imageUrl", "iconUrl", "icon"]
        .iter()
        .find_map(|k| field(&[it], &[*k]).and_then(|v| sanitize_url(&v)))
        .unwrap_or_default();
    let act = field(&[it], &["action", "type", "actionType"]).unwrap_or_default();
    let act_low = act.to_ascii_lowercase();
    let looks_btn = img.is_empty()
        && d.is_empty()
        && (u.starts_with("tel:")
            || act_low.contains("open.phone")
            || act_low.contains("query.")
            || act_low.contains("open.sms")
            || act_low == "button");
    if looks_btn {
        if !t.is_empty() || !u.is_empty() {
            push_action_button(
                &Value::Object({
                    let mut m = Map::new();
                    m.insert("label".into(), Value::String(t));
                    if !u.is_empty() {
                        m.insert("url".into(), Value::String(u));
                    }
                    if !act.is_empty() {
                        m.insert("action".into(), Value::String(act));
                    }
                    m
                }),
                &mut rich.blocks,
            );
        }
        return;
    }
    if t.is_empty() && d.is_empty() && u.is_empty() && img.is_empty() {
        return;
    }
    if rich
        .cards
        .iter()
        .any(|c| c.title == t && c.url == u && c.image == img && c.description == d)
    {
        return;
    }
    rich.cards.push(RichCard {
        title: t,
        description: d,
        url: u,
        image: img,
    });
}

/// Rút một bảng key-value (`[{key, value}]` / `[{label, value}]` / `[{title, value}]`) thành `Vec<(String, String)>`.
fn parse_kv_rows(arr: &[Value]) -> Vec<(String, String)> {
    let mut rows = Vec::new();
    for entry in arr {
        let Some(obj) = entry.as_object() else {
            continue;
        };
        let k = ["key", "label", "name", "title", "k", "field"]
            .iter()
            .find_map(|f| as_scalar(obj.get(*f)))
            .map(|s| collapse_ws(&s))
            .unwrap_or_default();
        let v = ["value", "val", "text", "content", "v", "desc", "description"]
            .iter()
            .find_map(|f| as_scalar(obj.get(*f)))
            .map(|s| collapse_ws(&s))
            .unwrap_or_default();
        if k.is_empty() && v.is_empty() {
            continue;
        }
        rows.push((k, v));
    }
    rows
}

/// Giải mã văn bản ZNS chứa `<span class="param">...</span>`, `<b>...</b>`, `<br/>` và `\n`
/// thành danh sách đoạn `RichInline` giữ nguyên phần in đậm.
fn parse_zns_inline_markup(raw: &str) -> Vec<RichInline> {
    let mut lines: Vec<RichInline> = Vec::new();
    let mut cur: Vec<RichSpan> = Vec::new();
    let mut bold = false;
    let mut buf = String::new();

    let flush_buf = |buf: &mut String, bold: bool, cur: &mut Vec<RichSpan>| {
        if buf.is_empty() {
            return;
        }
        let decoded = decode_entities(buf);
        buf.clear();
        if decoded.is_empty() {
            return;
        }
        cur.push(RichSpan {
            text: decoded,
            bold,
            italic: false,
            href: None,
        });
    };
    let flush_line = |cur: &mut Vec<RichSpan>, lines: &mut Vec<RichInline>| {
        let merged = merge_adjacent(std::mem::take(cur));
        if !merged.is_empty() {
            lines.push(RichInline(merged));
        }
    };

    let mut i = 0usize;
    let bytes = raw.as_bytes();
    while i < bytes.len() {
        if bytes[i] == b'\n' {
            flush_buf(&mut buf, bold, &mut cur);
            flush_line(&mut cur, &mut lines);
            i += 1;
            continue;
        }
        if bytes[i] == b'\r' {
            i += 1;
            continue;
        }
        if bytes[i] == b'<' {
            if let Some(rel_end) = raw[i..].find('>') {
                let tag = &raw[i + 1..i + rel_end];
                let tag_low = tag.trim().to_ascii_lowercase();
                if tag_low == "b"
                    || tag_low.starts_with("b ")
                    || tag_low == "strong"
                    || tag_low.starts_with("strong ")
                    || (tag_low.starts_with("span") && tag_low.contains("param"))
                {
                    flush_buf(&mut buf, bold, &mut cur);
                    bold = true;
                    i += rel_end + 1;
                    continue;
                } else if tag_low == "/b" || tag_low == "/strong" || tag_low == "/span" {
                    flush_buf(&mut buf, bold, &mut cur);
                    bold = false;
                    i += rel_end + 1;
                    continue;
                } else if tag_low == "br" || tag_low == "br/" || tag_low.starts_with("br ") {
                    flush_buf(&mut buf, bold, &mut cur);
                    flush_line(&mut cur, &mut lines);
                    i += rel_end + 1;
                    continue;
                }
            }
        }
        let ch = raw[i..].chars().next().unwrap();
        buf.push(ch);
        i += ch.len_utf8();
    }
    flush_buf(&mut buf, bold, &mut cur);
    flush_line(&mut cur, &mut lines);
    lines
}

/// Rút URL hoặc `tel:` từ một nút CTA trong `bundle_data.sections[].cta[]`.
fn push_zns_cta_button(entry: &Value, blocks: &mut Vec<RichBlock>) {
    let Some(obj) = entry.as_object() else {
        return;
    };
    let label = ["text", "title", "label", "name"]
        .iter()
        .find_map(|k| as_str(obj.get(*k)))
        .map(collapse_ws)
        .unwrap_or_default();
    let action = ["action", "actionType", "cmd"]
        .iter()
        .find_map(|k| as_str(obj.get(*k)))
        .unwrap_or("")
        .to_string();
    let act_low = action.to_ascii_lowercase();
    let mut url = ["data", "data_detail", "url", "href", "link", "payload"]
        .iter()
        .find_map(|k| extract_url_candidate(obj.get(*k)).filter(|u| !is_static_asset_url(u)))
        .unwrap_or_default();
    if url.is_empty() {
        // Trường `data` hoặc `data_detail` có thể là số tổng đài trần (`"18006928"` hoặc `{"phone":"18006928"}`).
        let phone_candidate = obj
            .get("data")
            .and_then(|v| match v {
                Value::String(s) => sanitize_tel_url(s),
                Value::Object(_) => find_key_string(
                    v,
                    &["phone", "phone_code", "phone_number", "phoneNumber", "tel", "hotline"],
                    0,
                )
                .and_then(|s| sanitize_tel_url(&s)),
                _ => None,
            })
            .or_else(|| {
                obj.get("data_detail").and_then(|v| {
                    find_key_string(
                        v,
                        &["phone", "phone_code", "phone_number", "phoneNumber", "tel", "hotline"],
                        0,
                    )
                    .and_then(|s| sanitize_tel_url(&s))
                })
            });
        if let Some(tel) = phone_candidate {
            if act_low.contains("phone") || act_low.contains("call") || act_low.is_empty() || label.to_lowercase().contains("tổng đài") || label.to_lowercase().contains("gọi") {
                url = tel;
            }
        }
    }
    if label.is_empty() && url.is_empty() && action.is_empty() {
        return;
    }
    let btn_type = obj
        .get("type")
        .and_then(|v| match v {
            Value::String(s) => Some(s.trim().to_ascii_lowercase()),
            Value::Number(n) => Some(n.to_string()),
            _ => None,
        })
        .unwrap_or_default();
    let tagged_action = if btn_type.contains("primary") || btn_type == "1" {
        if action.is_empty() {
            "zns.primary".to_string()
        } else {
            format!("zns.primary|{action}")
        }
    } else if btn_type.contains("secondary") || btn_type.contains("neutral") || btn_type == "2" || btn_type == "3" {
        if action.is_empty() {
            "zns.secondary".to_string()
        } else {
            format!("zns.secondary|{action}")
        }
    } else {
        action
    };
    push_unique_block(
        blocks,
        RichBlock::Button {
            label: if label.is_empty() { url.clone() } else { label },
            url,
            action: tagged_action,
        },
    );
}

/// Giải mã mảng `bundle_data.sections[]` chuẩn ZNS v2 (mỗi phần tử là object 1 key:
/// `logo`, `slider`, `title`, `p`, `p_effect`, `table`, `cta`, `otp`, `rating`, `divider`).
fn collect_zns_sections(sections: &[Value], rich: &mut RichMessage) {
    for sec in sections {
        let Some(obj) = sec.as_object() else {
            continue;
        };
        for (kind, val) in obj {
            match kind.as_str() {
                "logo" => {
                    if let Some(lo) = val.as_object() {
                        if let Some(l) = as_str(lo.get("l").or_else(|| lo.get("light")).or_else(|| lo.get("url")))
                            .and_then(sanitize_url)
                        {
                            if rich.logo.is_empty() {
                                rich.logo = l;
                            }
                        }
                        if let Some(d) = as_str(lo.get("d").or_else(|| lo.get("dark")))
                            .and_then(sanitize_url)
                        {
                            if rich.logo_dark.is_none() {
                                rich.logo_dark = Some(d);
                            }
                        }
                    } else if let Some(u) = as_str(Some(val)).and_then(sanitize_url) {
                        if rich.logo.is_empty() {
                            rich.logo = u;
                        }
                    }
                }
                "slider" => {
                    if let Some(items) = val
                        .as_object()
                        .and_then(|so| so.get("items"))
                        .and_then(Value::as_array)
                    {
                        for item in items {
                            let Some(io) = item.as_object() else { continue };
                            if let Some(u) = ["image", "image_url", "imageUrl", "url", "thumb"]
                                .iter()
                                .find_map(|k| as_str(io.get(*k)).and_then(sanitize_url))
                            {
                                if rich.banner.is_empty() {
                                    rich.banner = u;
                                    if let Some(click_u) = io
                                        .get("click")
                                        .and_then(|c| extract_url_candidate(c.get("data")).or_else(|| extract_url_candidate(c.get("data_detail"))))
                                        .filter(|u| !is_static_asset_url(u))
                                    {
                                        rich.links.push(RichLink {
                                            label: String::new(),
                                            url: click_u,
                                        });
                                    }
                                    break;
                                }
                            }
                        }
                    }
                }
                "title" => {
                    if let Some(txt) = localized_text(val) {
                        let parsed = parse_zns_inline_markup(&txt);
                        let joined = parsed
                            .iter()
                            .map(RichInline::plain)
                            .filter(|s| !s.is_empty())
                            .collect::<Vec<_>>()
                            .join(" ");
                        if !joined.is_empty() {
                            if rich.title.is_empty() {
                                rich.title = joined;
                            } else {
                                push_unique_block(
                                    &mut rich.blocks,
                                    RichBlock::Heading(RichInline::from_text(joined)),
                                );
                            }
                        }
                    }
                }
                "p" => {
                    if let Some(txt) = localized_text(val) {
                        for line in parse_zns_inline_markup(&txt) {
                            if !line.is_empty() {
                                push_unique_block(&mut rich.blocks, RichBlock::Paragraph(line));
                            }
                        }
                    }
                }
                "p_effect" => {
                    let raw = val
                        .as_object()
                        .and_then(|o| o.get("text").or_else(|| o.get("content")))
                        .and_then(localized_text)
                        .or_else(|| localized_text(val));
                    if let Some(txt) = raw {
                        for line in parse_zns_inline_markup(&txt) {
                            if !line.is_empty() {
                                push_unique_block(&mut rich.blocks, RichBlock::Paragraph(line));
                            }
                        }
                    }
                }
                "table" => {
                    if let Some(arr) = val.as_array() {
                        let rows = parse_kv_rows(arr);
                        if !rows.is_empty() {
                            push_unique_block(&mut rich.blocks, RichBlock::Table(rows));
                        }
                    }
                }
                "cta" => {
                    if let Some(arr) = val.as_array() {
                        for btn in arr {
                            push_zns_cta_button(btn, &mut rich.blocks);
                        }
                    } else if val.is_object() {
                        push_zns_cta_button(val, &mut rich.blocks);
                    }
                }
                "otp" => {
                    let code = as_scalar(Some(val)).or_else(|| {
                        val.as_object().and_then(|o| {
                            ["code", "otp", "value", "text"]
                                .iter()
                                .find_map(|k| as_scalar(o.get(*k)))
                        })
                    });
                    if let Some(c) = code.filter(|s| !s.trim().is_empty()) {
                        push_unique_block(
                            &mut rich.blocks,
                            RichBlock::Table(vec![("Mã xác thực:".to_string(), c)]),
                        );
                    }
                }
                "rating" => {
                    if let Some(txt) = val
                        .as_object()
                        .and_then(|o| o.get("title").or_else(|| o.get("text")).or_else(|| o.get("label")))
                        .and_then(localized_text)
                    {
                        for line in parse_zns_inline_markup(&txt) {
                            if !line.is_empty() {
                                push_unique_block(&mut rich.blocks, RichBlock::Paragraph(line));
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }
}

/// Đọc cấu trúc thẻ OA Transaction / Promotion / ZNS (banner, header, text, table key-value,
/// list, buttons) ở nhiều độ sâu (`elements`, `payload.elements`, `attachment.payload.elements`,
/// `template`, `zns`, `table`, `rows`, `fields`).
fn collect_oa_structured_elements(val: &Value, rich: &mut RichMessage) {
    collect_oa_structured_at(val, rich, 0);
}

fn collect_oa_structured_at(val: &Value, rich: &mut RichMessage, depth: usize) {
    if depth > 4 {
        return;
    }
    let Some(obj) = val.as_object() else {
        return;
    };
    // Đi sâu vào các wrapper phổ biến của OA/ZNS (`attachment`, `payload`, `template`, `zns`, `data`, `message`, `body`, `header`, `detail`).
    for wrap in [
        "attachment",
        "payload",
        "template",
        "zns",
        "data",
        "message",
        "body",
        "content",
        "detail",
        "info",
    ] {
        if let Some(sub) = obj.get(wrap) {
            if sub.is_object() {
                collect_oa_structured_at(sub, rich, depth + 1);
            }
        }
    }
    // Logo / Banner dạng object `{light, dark, url}` hoặc chuỗi URL (thẻ ZNS `logo`, `banner`, `header`).
    for img_key in ["logo", "banner", "header_image", "headerImage", "cover"] {
        match obj.get(img_key) {
            Some(Value::String(s)) => {
                if let Some(u) = sanitize_url(s) {
                    if rich.banner.is_empty() {
                        rich.banner = u;
                    }
                }
            }
            Some(Value::Object(lo)) => {
                if let Some(u) = ["light", "image_url", "imageUrl", "url", "src", "light_url", "lightUrl"]
                    .iter()
                    .find_map(|k| as_str(lo.get(*k)).and_then(sanitize_url))
                {
                    if rich.banner.is_empty() {
                        rich.banner = u;
                    }
                }
                if let Some(du) = ["dark", "dark_image_url", "darkImageUrl", "dark_url", "darkUrl"]
                    .iter()
                    .find_map(|k| as_str(lo.get(*k)).and_then(sanitize_url))
                {
                    if rich.banner_dark.is_none() {
                        rich.banner_dark = Some(du);
                    }
                }
            }
            _ => {}
        }
    }
    // 1) Mảng phần tử theo chuẩn Zalo OA Transaction / Promotion / List / ZNS (`elements`, `components`, `sections`, `blocks`).
    for list_key in ["elements", "components", "sections", "blocks", "contents"] {
    if let Some(elems) = obj.get(list_key).and_then(Value::as_array) {
        for el in elems {
            let Some(eo) = el.as_object() else { continue };
            let etype = as_str(eo.get("type")).unwrap_or("").to_ascii_lowercase();
            match etype.as_str() {
                "banner" | "image" | "photo" | "logo" => {
                    if let Some(u) = ["image_url", "imageUrl", "light", "url", "thumb", "src"]
                        .iter()
                        .find_map(|k| as_str(eo.get(*k)).and_then(sanitize_url))
                    {
                        if rich.banner.is_empty() {
                            rich.banner = u;
                        } else {
                            push_unique_block(
                                &mut rich.blocks,
                                RichBlock::Image {
                                    url: u,
                                    alt: String::new(),
                                },
                            );
                        }
                    }
                    if let Some(dark_u) = ["dark_image_url", "darkImageUrl", "dark", "bannerDarkUrl"]
                        .iter()
                        .find_map(|k| as_str(eo.get(*k)).and_then(sanitize_url))
                    {
                        if rich.banner_dark.is_none() {
                            rich.banner_dark = Some(dark_u);
                        }
                    }
                }
                "header" | "title" | "heading" => {
                    if let Some(txt) = ["content", "title", "text", "value"]
                        .iter()
                        .find_map(|k| eo.get(*k).and_then(localized_text))
                    {
                        let clean = collapse_ws(&txt);
                        if !clean.is_empty() {
                            if rich.title.is_empty() {
                                rich.title = clean;
                            } else {
                                push_unique_block(
                                    &mut rich.blocks,
                                    RichBlock::Heading(RichInline::from_text(clean)),
                                );
                            }
                        }
                    }
                }
                "text" | "paragraph" | "note" | "footer" | "subtitle" | "sub_title" => {
                    if let Some(txt) = ["content", "text", "title", "value"]
                        .iter()
                        .find_map(|k| eo.get(*k).and_then(localized_text))
                    {
                        for line in txt.split('\n') {
                            let inl = RichInline::from_text(line);
                            if !inl.is_empty() {
                                push_unique_block(&mut rich.blocks, RichBlock::Paragraph(inl));
                            }
                        }
                    }
                }
                "table" | "kv" | "key_value" => {
                    let rows_arr = eo
                        .get("content")
                        .or_else(|| eo.get("rows"))
                        .or_else(|| eo.get("items"))
                        .or_else(|| eo.get("fields"))
                        .and_then(Value::as_array);
                    if let Some(arr) = rows_arr {
                        let rows = parse_kv_rows(arr);
                        if !rows.is_empty() {
                            push_unique_block(&mut rich.blocks, RichBlock::Table(rows));
                        }
                    }
                }
                "button" | "buttons" | "cta" | "ctas" => {
                    if let Some(arr) = eo
                        .get("buttons")
                        .or_else(|| eo.get("ctas"))
                        .or_else(|| eo.get("items"))
                        .and_then(Value::as_array)
                    {
                        for b in arr {
                            push_action_button(b, &mut rich.blocks);
                        }
                    } else {
                        push_action_button(el, &mut rich.blocks);
                    }
                }
                _ => {
                    // Phần tử danh sách kiểu OA List (`title` + `subtitle` + `image_url` + `default_action`).
                    if eo.contains_key("key") && eo.contains_key("value") {
                        let rows = parse_kv_rows(std::slice::from_ref(el));
                        if !rows.is_empty() {
                            push_unique_block(&mut rich.blocks, RichBlock::Table(rows));
                        }
                    } else if eo.contains_key("title")
                        || eo.contains_key("image_url")
                        || eo.contains_key("default_action")
                    {
                        push_oa_card_or_button(el, rich);
                    }
                }
            }
        }
    }
    }
    // 2) Bảng key-value trực tiếp (`table` / `tables` / `rows` / `fields` / `kvList` / `attributes` / `details`).
    for tkey in ["table", "tables", "rows", "fields", "kvList", "attributes", "details"] {
        if let Some(arr) = obj.get(tkey).and_then(Value::as_array) {
            let rows = parse_kv_rows(arr);
            if !rows.is_empty() {
                push_unique_block(&mut rich.blocks, RichBlock::Table(rows));
            } else {
                for sub in arr {
                    if let Some(sub_rows) = sub
                        .as_object()
                        .and_then(|so| so.get("rows").or_else(|| so.get("items")).or_else(|| so.get("content")))
                        .and_then(Value::as_array)
                    {
                        let r = parse_kv_rows(sub_rows);
                        if !r.is_empty() {
                            push_unique_block(&mut rich.blocks, RichBlock::Table(r));
                        }
                    }
                }
            }
        }
    }
    // 3) Ghi chú / đoạn văn (`paragraphs` / `notes` / `footer` / `note` / `bottomText` / `subText`).
    for pkey in ["paragraphs", "notes"] {
        if let Some(arr) = obj.get(pkey).and_then(Value::as_array) {
            for item in arr {
                if let Some(txt) = localized_text(item)
                    .or_else(|| item.as_object().and_then(|o| o.get("content").or_else(|| o.get("text"))).and_then(localized_text))
                {
                    for line in txt.split('\n') {
                        let inl = RichInline::from_text(line);
                        if !inl.is_empty() {
                            push_unique_block(&mut rich.blocks, RichBlock::Paragraph(inl));
                        }
                    }
                }
            }
        }
    }
    for fkey in ["footer", "note", "bottomText", "bottom_text", "subText", "sub_text"] {
        if let Some(txt) = obj.get(fkey).and_then(localized_text) {
            for line in txt.split('\n') {
                let inl = RichInline::from_text(line);
                if !inl.is_empty() {
                    push_unique_block(&mut rich.blocks, RichBlock::Paragraph(inl));
                }
            }
        }
    }
    // 4) Nút trong các tầng wrapper (`payload.buttons`, `template.buttons`, `ctas`).
    for bkey in ["buttons", "ctas"] {
        if let Some(btns) = obj.get(bkey).and_then(Value::as_array) {
            for b in btns {
                push_action_button(b, &mut rich.blocks);
            }
        }
    }
}

fn upgrade_https_url(raw: &str) -> Option<String> {
    let u = sanitize_url(raw)?;
    if let Some(rest) = u.strip_prefix("http://") {
        Some(format!("https://{rest}"))
    } else {
        Some(u)
    }
}

fn extract_greeting_ecard(
    root: &Value,
    params: &Value,
    msg_type: &str,
    action: &str,
    att_type: &str,
) -> Option<RichGreeting> {
    let actions = field_val(&[params, root], "actions").and_then(Value::as_array);
    // Loại trừ tuyệt đối thẻ Nhắc hẹn (`chat.ecard` type="8", `action.open.reminder`, `reminder_*.png`)
    // để không bao giờ bị render nhầm thành thẻ "Gửi lời chào bằng Sticker".
    let is_reminder_ecard = field(&[root], &["type"]).as_deref() == Some("8")
        || actions.is_some_and(|arr| {
            arr.iter().any(|a| {
                let aid = field(&[a], &["actionId", "actionType", "action"]).unwrap_or_default();
                let low = aid.to_ascii_lowercase();
                low.contains("reminder") || low.contains("calendar") || low.contains("todo")
            })
        });
    if is_reminder_ecard {
        return None;
    }
    let send_sticker_act = actions.and_then(|arr| {
        arr.iter().find(|a| {
            let aid = field(&[a], &["actionId", "action"]).unwrap_or_default();
            aid.eq_ignore_ascii_case("action.open.sendsticker")
        })
    });
    let href_raw = field(&[root, params], &["href", "background", "bg", "cover"]).unwrap_or_default();
    if href_raw.to_ascii_lowercase().contains("reminder_") {
        return None;
    }
    let looks_ecard_bg = href_raw.contains("ecard_")
        || href_raw.ends_with(".png")
        || href_raw.ends_with(".jpg")
        || href_raw.ends_with(".webp");
    let is_greeting = send_sticker_act.is_some()
        || (msg_type == "chat.ecard" && !is_reminder_ecard)
        || (action.eq_ignore_ascii_case("show.profile") && (att_type == "4" || looks_ecard_bg))
        // Nới: attType 4 + nền ảnh ecard (hoặc webchat) là thẻ chào hỏi dù
        // action không phải show.profile — lịch sử cũ hay thiếu action này.
        || (att_type == "4" && (looks_ecard_bg || msg_type == "webchat"));
    if !is_greeting {
        return None;
    }
    let card_title = field(&[root, params], &["title", "heading", "notifyTxt"]).unwrap_or_default();
    let card_desc =
        field(&[root, params], &["description", "desc", "previewTxt"]).unwrap_or_default();
    let ecard_probe = format!("{card_title} {card_desc} {href_raw}");
    let is_birthday = text_looks_birthday(&ecard_probe);
    let is_new_friend = !is_birthday && text_looks_new_friend(&ecard_probe);
    let bg_url = upgrade_https_url(&href_raw).unwrap_or_default();
    let avatar_url = field(&[root, params], &["thumb", "avatar", "icon"])
        .and_then(|v| upgrade_https_url(&v))
        .unwrap_or_default();
    let mut action_label = if is_birthday {
        "Chọn một sticker dưới đây để gửi lời chúc".to_string()
    } else {
        "Gửi lời chào bằng Sticker".to_string()
    };
    let mut cat_id = 0i64;
    let mut sticker_id = 0i64;
    let mut sticker_type = 0i64;
    let mut stickers: Vec<(i64, i64, i64)> = Vec::new();
    if let Some(act) = send_sticker_act {
        if let Some(name) = field(&[act], &["name", "label", "text"]).filter(|s| !s.is_empty()) {
            action_label = collapse_ws(&name);
        }
        if let Some(data) = act.get("data") {
            let data_obj = match data {
                Value::Object(_) => Some(data.clone()),
                Value::String(s) => parse_jsonish(s),
                _ => None,
            };
            if let Some(d) = data_obj {
                cat_id = d.get("catId").and_then(|x| x.as_i64()).unwrap_or(0);
                sticker_id = d.get("id").and_then(|x| x.as_i64()).unwrap_or(0);
                sticker_type = d.get("type").and_then(|x| x.as_i64()).unwrap_or(0);
                if let Some(list) = d.get("stickerList").and_then(Value::as_array) {
                    for s in list {
                        let sid = s.get("id").and_then(Value::as_i64).unwrap_or(0);
                        let scid = s.get("catId").and_then(Value::as_i64).unwrap_or(cat_id);
                        let stype = s.get("type").and_then(Value::as_i64).unwrap_or(7);
                        if sid > 0 && !stickers.iter().any(|(id, _, _)| *id == sid) {
                            stickers.push((sid, scid, stype));
                        }
                    }
                }
            }
        }
    }
    Some(RichGreeting {
        bg_url,
        avatar_url,
        friend_uid: String::new(),
        action_label,
        cat_id,
        sticker_id,
        sticker_type,
        stickers,
        is_new_friend,
        is_birthday,
    })
}

// ---------------------------------------------------------------------------
// Parser HTML ZInstant (mini, an toàn, không panic với HTML hỏng)
// ---------------------------------------------------------------------------

const RAW_TAGS: [&str; 2] = ["script", "style"];
/// Tag custom giữ blob text thô (JSON) tới close tag.
const OPAQUE_CUSTOM_TAGS: [&str; 1] = ["zinstant-attr-theme"];
const VOID_TAGS: [&str; 13] = [
    "img", "br", "hr", "input", "meta", "link", "area", "base", "col", "embed", "param", "source",
    "track",
];
/// Bỏ hẳn: không render text, không lấy ảnh (script/style chỉ soi CSS url).
const SKIP_TAGS: [&str; 7] = ["noscript", "template", "textarea", "head", "title", "iframe", "i18n"];
const BLOCK_TAGS: [&str; 21] = [
    "div", "section", "article", "header", "footer", "main", "ul", "ol", "p", "h1", "h2", "h3",
    "h4", "h5", "h6", "table", "form", "figure", "blockquote", "li", "body",
];
const INLINE_TAGS: [&str; 13] = [
    "span", "b", "strong", "i", "em", "u", "small", "label", "code", "sup", "sub", "font", "br",
];

#[derive(Clone, Debug)]
pub(crate) enum HN {
    El(HEl),
    Text(String),
}

#[derive(Clone, Debug, Default)]
pub(crate) struct HEl {
    tag: String,
    attrs: Vec<(String, String)>,
    kids: Vec<HN>,
    /// Nội dung thô của raw/opaque tag (script, style, zinstant-attr-theme).
    raw: String,
}

impl HEl {
    fn attr(&self, key: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }
    fn has_class_any(&self, needles: &[&str]) -> bool {
        let class = self.attr("class").unwrap_or("").to_ascii_lowercase();
        needles.iter().any(|n| class.contains(n))
    }
}

/// Độ sâu lồng thẻ tối đa khi parse HTML. Template thật chỉ vài chục cấp; HTML
/// lồng hàng chục nghìn `<div>` sẽ làm tràn stack ở các bước duyệt cây đệ quy.
const MAX_HTML_DEPTH: usize = 128;

/// Parse HTML thành cây node tối giản; KHÔNG panic với HTML hỏng (tag chưa
/// đóng, quote chưa khép, EOF giữa chừng, thẻ lạ).
pub(crate) fn parse_html(src: &str) -> Vec<HN> {
    let bytes = src.as_bytes();
    let mut stack: Vec<HEl> = Vec::new();
    let mut out: Vec<HN> = Vec::new();
    let mut i = 0usize;

    while i < bytes.len() {
        let lt = match find_byte(bytes, i, b'<') {
            Some(p) => p,
            None => {
                push_text(&mut stack, &mut out, &src[i..]);
                break;
            }
        };
        if lt > i {
            push_text(&mut stack, &mut out, &src[i..lt]);
        }
        let j = lt + 1;
        if j >= bytes.len() {
            break;
        }
        match bytes[j] {
            b'!' => {
                // So khớp theo byte: `bytes[j]` là `!`, comment bắt đầu bằng `<!--`.
                // (Bản cũ cắt `&src[j..j + 2]` — so `"!x"` với `"--"` nên không bao giờ
                // khớp, và panic khi `j + 2` rơi giữa ký tự UTF-8 nhiều byte, vd `<!é`.)
                if bytes[j..].starts_with(b"!--") {
                    i = find_sub(bytes, j + 3, b"-->").map(|p| p + 3).unwrap_or(bytes.len());
                } else {
                    i = find_byte(bytes, j, b'>').map(|p| p + 1).unwrap_or(bytes.len());
                }
            }
            b'/' => {
                let mut k = j + 1;
                let name = read_name(bytes, &mut k);
                i = find_byte(bytes, k, b'>').map(|p| p + 1).unwrap_or(bytes.len());
                // Đóng tới đúng tag mở gần nhất; tag lạ bỏ qua.
                if let Some(pos) = stack.iter().rposition(|e| e.tag == name) {
                    while stack.len() > pos + 1 {
                        let el = stack.pop().expect("stack vừa kiểm tra pos");
                        attach(&mut stack, &mut out, el);
                    }
                    let el = stack.pop().expect("stack vừa kiểm tra pos");
                    attach(&mut stack, &mut out, el);
                }
            }
            c if c.is_ascii_alphabetic() => {
                let mut k = j;
                let name = read_name(bytes, &mut k);
                let (attrs, self_closed, next) = parse_attrs(bytes, k);
                let mut el = HEl {
                    tag: name.clone(),
                    attrs,
                    kids: Vec::new(),
                    raw: String::new(),
                };
                if RAW_TAGS.contains(&name.as_str()) || OPAQUE_CUSTOM_TAGS.contains(&name.as_str())
                {
                    let (end_close, end_after) = find_close_tag(bytes, next, &name);
                    // `<zinstant-attr-theme>` chứa JSON có chuỗi HTML-escaped
                    // (`&quot;`) — giải mã entity TRƯỚC khi parse JSON sẽ phá vỡ
                    // cú pháp chuỗi JSON. Giữ nguyên raw để parse JSON rồi mới
                    // giải mã từng giá trị chuỗi bên trong.
                    el.raw = if name == "zinstant-attr-theme" {
                        src[next..end_close].to_string()
                    } else {
                        decode_entities(&src[next..end_close])
                    };
                    i = end_after;
                    attach(&mut stack, &mut out, el);
                } else if VOID_TAGS.contains(&name.as_str())
                    || self_closed
                    || stack.len() >= MAX_HTML_DEPTH
                {
                    // Quá `MAX_HTML_DEPTH` cấp: gắn như thẻ rỗng, con của nó rơi về cha
                    // → cây luôn nông, các hàm duyệt đệ quy không tràn stack.
                    i = next;
                    attach(&mut stack, &mut out, el);
                } else {
                    i = next;
                    stack.push(el);
                }
            }
            _ => {
                // `<` lạc lõng giữa text → ký tự thường.
                push_text(&mut stack, &mut out, "<");
                i = j;
            }
        }
    }
    while let Some(el) = stack.pop() {
        attach(&mut stack, &mut out, el);
    }
    out
}

fn find_byte(hay: &[u8], from: usize, needle: u8) -> Option<usize> {
    (from..hay.len()).find(|&p| hay[p] == needle)
}

fn find_sub(hay: &[u8], from: usize, needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || from + needle.len() > hay.len() {
        return None;
    }
    (from..=hay.len() - needle.len()).find(|&p| &hay[p..p + needle.len()] == needle)
}

fn is_ws(c: u8) -> bool {
    c == b' ' || c == b'\t' || c == b'\n' || c == b'\r' || c == b'\x0c'
}

fn read_name(bytes: &[u8], pos: &mut usize) -> String {
    let mut s = String::new();
    while *pos < bytes.len() {
        let c = bytes[*pos];
        if c.is_ascii_alphanumeric() || c == b'-' || c == b':' || c == b'_' {
            s.push(c as char);
            *pos += 1;
        } else {
            break;
        }
    }
    s.to_ascii_lowercase()
}

fn attach(stack: &mut Vec<HEl>, out: &mut Vec<HN>, el: HEl) {
    match stack.last_mut() {
        Some(parent) => parent.kids.push(HN::El(el)),
        None => out.push(HN::El(el)),
    }
}

fn push_text(stack: &mut Vec<HEl>, out: &mut Vec<HN>, text: &str) {
    let decoded = decode_entities(text);
    // Giữ node chỉ-whitespace (là dấu cách giữa các inline element); span rỗng
    // sẽ bị merge_adjacent loại sau.
    if decoded.is_empty() {
        return;
    }
    match stack.last_mut() {
        Some(parent) => parent.kids.push(HN::Text(decoded)),
        None => out.push(HN::Text(decoded)),
    }
}

/// `(vị trí '<' của close tag khớp, vị trí sau '>')`; không thấy → cuối chuỗi.
fn find_close_tag(bytes: &[u8], from: usize, tag: &str) -> (usize, usize) {
    let mut k = from;
    while let Some(p) = find_byte(bytes, k, b'<') {
        if p + 1 < bytes.len() && bytes[p + 1] == b'/' {
            let mut q = p + 2;
            let name = read_name(bytes, &mut q);
            if name == tag {
                let gt = find_byte(bytes, q, b'>').map(|g| g + 1).unwrap_or(bytes.len());
                return (p, gt);
            }
        }
        k = p + 1;
    }
    (bytes.len(), bytes.len())
}

/// Đọc attribute từ `pos` (sau tên tag) tới hết open tag.
/// Trả `(attrs, self_closed, vị trí sau '>')`.
fn parse_attrs(bytes: &[u8], mut pos: usize) -> (Vec<(String, String)>, bool, usize) {
    let mut attrs: Vec<(String, String)> = Vec::new();
    let mut self_closed = false;
    while pos < bytes.len() {
        while pos < bytes.len() && is_ws(bytes[pos]) {
            pos += 1;
        }
        if pos >= bytes.len() {
            break;
        }
        match bytes[pos] {
            b'>' => return (attrs, self_closed, pos + 1),
            b'/' => {
                self_closed = true;
                pos += 1;
                continue;
            }
            _ => {}
        }
        let start = pos;
        while pos < bytes.len() && !is_ws(bytes[pos]) && !matches!(bytes[pos], b'=' | b'>' | b'/') {
            pos += 1;
        }
        if pos == start {
            // Ký tự không hợp lệ trong tag → nhảy tới '>' kế tiếp (không loop).
            pos = find_byte(bytes, start, b'>').map(|p| p + 1).unwrap_or(bytes.len());
            continue;
        }
        let name = String::from_utf8_lossy(&bytes[start..pos])
            .to_ascii_lowercase()
            .to_string();
        let mut value = String::new();
        while pos < bytes.len() && is_ws(bytes[pos]) {
            pos += 1;
        }
        if pos < bytes.len() && bytes[pos] == b'=' {
            pos += 1;
            while pos < bytes.len() && is_ws(bytes[pos]) {
                pos += 1;
            }
            if pos < bytes.len() && (bytes[pos] == b'"' || bytes[pos] == b'\'') {
                let quote = bytes[pos];
                pos += 1;
                let vstart = pos;
                match find_byte(bytes, pos, quote) {
                    Some(end) => {
                        value = String::from_utf8_lossy(&bytes[vstart..end]).to_string();
                        pos = end + 1;
                    }
                    None => {
                        // Quote chưa khép tới EOF → lấy nốt phần còn lại.
                        value = String::from_utf8_lossy(&bytes[vstart..]).to_string();
                        pos = bytes.len();
                    }
                }
            } else {
                let vstart = pos;
                while pos < bytes.len() && !is_ws(bytes[pos]) && bytes[pos] != b'>' {
                    pos += 1;
                }
                value = String::from_utf8_lossy(&bytes[vstart..pos]).to_string();
            }
        }
        attrs.push((name, decode_entities(&value)));
    }
    (attrs, self_closed, pos)
}

/// Giải mã entity HTML thông dụng + numeric reference.
fn decode_entities(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    let b = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut i = 0usize;
    while i < b.len() {
        if b[i] == b'&' && i + 1 < b.len() {
            if let Some(rel) = (i + 1..(i + 12).min(b.len())).find(|&p| b[p] == b';') {
                let ent = &s[i + 1..rel];
                if let Some(rep) = named_entity(ent) {
                    out.push_str(rep);
                    i = rel + 1;
                    continue;
                }
                if let Some(rest) = ent.strip_prefix('#') {
                    let cp = match rest.strip_prefix(['x', 'X']) {
                        Some(hex) => u32::from_str_radix(hex, 16).ok(),
                        None => rest.parse::<u32>().ok(),
                    };
                    if let Some(c) = cp.and_then(char::from_u32) {
                        out.push(c);
                        i = rel + 1;
                        continue;
                    }
                }
            }
        }
        let ch = s[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn named_entity(ent: &str) -> Option<&'static str> {
    Some(match ent {
        "amp" => "&",
        "lt" => "<",
        "gt" => ">",
        "quot" => "\"",
        "apos" => "'",
        "nbsp" => " ",
        "shy" => "",
        "mdash" => "—",
        "ndash" => "–",
        _ => return None,
    })
}

// ---------------------------------------------------------------------------
// CSS → ảnh banner (content: url / background: url)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct CssUrl {
    pub selector: String,
    pub prop: String,
    pub url: String,
}

/// Quét `selector { ... }` (kể cả trong `@media`/`@supports`) tìm
/// `content:url(...)` và `background(-image): url(...)`.
pub(crate) fn collect_css_urls(css: &str, out: &mut Vec<CssUrl>) {
    let src = strip_css_comments(css);
    let b = src.as_bytes();
    let mut i = 0usize;
    let mut sel_start = 0usize;
    while i < b.len() {
        if b[i] == b'{' {
            let selector = collapse_ws(&src[sel_start..i]);
            let mut depth = 1usize;
            let mut j = i + 1;
            while j < b.len() {
                match b[j] {
                    b'{' => depth += 1,
                    b'}' => {
                        depth -= 1;
                        if depth == 0 {
                            break;
                        }
                    }
                    _ => {}
                }
                j += 1;
            }
            let body = &src[i + 1..j.min(b.len())];
            if selector.starts_with("@media") || selector.starts_with("@supports") {
                collect_css_urls(body, out);
            } else if !selector.starts_with('@') {
                for decl in body.split(';') {
                    let Some((prop, value)) = decl.split_once(':') else {
                        continue;
                    };
                    let prop = prop.trim().to_ascii_lowercase();
                    if !matches!(prop.as_str(), "content" | "background" | "background-image") {
                        continue;
                    }
                    if let Some(u) = css_url_token(value) {
                        out.push(CssUrl {
                            selector: selector.clone(),
                            prop,
                            url: u,
                        });
                    }
                }
            }
            i = j + 1;
            sel_start = i;
        } else {
            i += 1;
        }
    }
}

fn strip_css_comments(css: &str) -> String {
    let mut out = String::with_capacity(css.len());
    let mut rest = css;
    while let Some(p) = rest.find("/*") {
        out.push_str(&rest[..p]);
        match rest[p..].find("*/") {
            Some(end) => rest = &rest[p + end + 2..],
            None => rest = "",
        }
    }
    out.push_str(rest);
    out
}

/// Token `url(...)` đầu tiên trong value CSS, đã sanitize http(s).
fn css_url_token(value: &str) -> Option<String> {
    let lower = value.to_ascii_lowercase();
    let at = lower.find("url(")?;
    let rest = &value[at + 4..];
    let close = rest.find(')')?;
    let inner = rest[..close].trim().trim_matches('"').trim_matches('\'').trim();
    sanitize_url(inner)
}

fn selector_is_dark(sel: &str) -> bool {
    sel.to_ascii_lowercase().contains("dark")
}

/// Chọn banner sáng/tối: `content:` thắng `background:`; selector chứa
/// `dark` (vd. class `--theme-dark`) → biến thể tối.
fn pick_banners(urls: &[CssUrl]) -> (String, Option<String>) {
    let raster = |u: &str| {
        let l = u.to_ascii_lowercase();
        [".jpg", ".jpeg", ".png", ".webp"]
            .iter()
            .any(|ext| l.contains(&format!("{ext}?")) || l.ends_with(ext))
    };
    let mut light_content: Option<String> = None;
    let mut light_bg: Option<String> = None;
    let mut dark = None;
    for rule in urls {
        if selector_is_dark(&rule.selector) {
            if dark.is_none() {
                dark = Some(rule.url.clone());
            }
            continue;
        }
        if rule.prop == "content" {
            if light_content.is_none() {
                light_content = Some(rule.url.clone());
            }
        } else if light_bg.is_none() && raster(&rule.url) {
            light_bg = Some(rule.url.clone());
        }
    }
    (light_content.or(light_bg).unwrap_or_default(), dark)
}

// ---------------------------------------------------------------------------
// Blob JSON <zinstant-attr-theme> + payload JSON của data_url
// ---------------------------------------------------------------------------

#[derive(Default)]
struct HtmlAcc {
    blocks: Vec<RichBlock>,
    links: Vec<RichLink>,
    banner: String,
    banner_dark: Option<String>,
    /// Bảng map CSS class từ `<zinstant-attr-theme>` → thuộc tính đã decode
    /// entity (vd: `_z8i6n8s6t8a6n8t_17` → `data-click-data` / `data-click-action`).
    theme_attrs: std::collections::HashMap<String, std::collections::HashMap<String, String>>,
}

impl HtmlAcc {
    fn theme_attr(&self, el: &HEl, key: &str) -> Option<&str> {
        let cls = el.attr("class")?;
        for tok in cls.split_whitespace() {
            if let Some(map) = self.theme_attrs.get(tok) {
                if let Some(val) = map.get(key) {
                    if !val.trim().is_empty() {
                        return Some(val.as_str());
                    }
                }
            }
        }
        None
    }

    fn has_theme_click(&self, el: &HEl) -> bool {
        self.theme_attr(el, "data-click-data").is_some()
            || self.theme_attr(el, "data-click-action").is_some()
            || self.theme_attr(el, "data-clickable").is_some()
    }
}

/// Giải mã entity trên mọi lá chuỗi sau khi JSON đã parse hợp lệ.
fn decode_json_entities(v: &Value) -> Value {
    match v {
        Value::String(s) => Value::String(decode_entities(s)),
        Value::Array(a) => Value::Array(a.iter().map(decode_json_entities).collect()),
        Value::Object(m) => Value::Object(
            m.iter()
                .map(|(k, val)| (k.clone(), decode_json_entities(val)))
                .collect(),
        ),
        other => other.clone(),
    }
}

fn ingest_theme_object(map: &Map<String, Value>, acc: &mut HtmlAcc) {
    for (cls, attrs_val) in map {
        if let Value::Object(amap) = attrs_val {
            let entry = acc.theme_attrs.entry(cls.clone()).or_default();
            for (k, val) in amap {
                if let Some(s) = val.as_str() {
                    entry.insert(k.to_ascii_lowercase(), decode_entities(s));
                }
            }
        }
    }
}

fn ingest_theme_json_str(raw: &str, acc: &mut HtmlAcc) {
    if let Some(v) = parse_jsonish(raw) {
        match &v {
            Value::Object(map) => ingest_theme_object(map, acc),
            Value::Array(arr) => {
                for item in arr {
                    if let Value::Object(map) = item {
                        ingest_theme_object(map, acc);
                    }
                }
            }
            _ => {}
        }
        let decoded = deep_decode(&decode_json_entities(&v));
        collect_json(&decoded, acc, 0, false);
    }
}

fn collect_theme_from_raw_html(src: &str, acc: &mut HtmlAcc) {
    let lower = src.to_ascii_lowercase();
    let open_pat = "<zinstant-attr-theme";
    let close_pat = "</zinstant-attr-theme>";
    let mut pos = 0usize;
    while let Some(rel) = lower[pos..].find(open_pat) {
        let start = pos + rel;
        let Some(gt_rel) = src[start..].find('>') else {
            break;
        };
        let body_start = start + gt_rel + 1;
        let Some(end_rel) = lower[body_start..].find(close_pat) else {
            break;
        };
        let body = &src[body_start..body_start + end_rel];
        ingest_theme_json_str(body, acc);
        pos = body_start + end_rel + close_pat.len();
    }
}

fn collect_theme_all(nodes: &[HN], acc: &mut HtmlAcc) {
    for n in nodes {
        if let HN::El(el) = n {
            if el.tag == "zinstant-attr-theme" {
                ingest_theme_json_str(&el.raw, acc);
            } else {
                collect_theme_all(&el.kids, acc);
            }
        }
    }
}

/// Kết quả parse HTML/JSON template ZInstant.
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct ZinstantHtml {
    pub title: String,
    pub description: String,
    pub banner: String,
    pub banner_dark: Option<String>,
    pub blocks: Vec<RichBlock>,
    pub links: Vec<RichLink>,
    /// Template thẻ chào kết bạn (`target=new_friend`): dựng sẵn RichGreeting
    /// với dải sticker từ slider để render GreetingEcard thay vì dump OA.
    pub greeting: Option<RichGreeting>,
}

/// Parse thân trả về của `data_url`: HTML thuần HOẶC JSON chứa html +
/// meta/attrs escape nhiều lớp.
pub fn parse_zinstant_payload(body: &str) -> ZinstantHtml {
    let trimmed = body.trim();
    if !looks_like_json(trimmed) {
        return parse_zinstant_html(trimmed);
    }
    let value = deep_decode(&Value::String(trimmed.to_string()));
    let mut acc = HtmlAcc::default();
    // HTML nằm trong key quen thuộc, kể cả lồng sâu; chỉ nhận chuỗi markup.
    let html_src = ["html", "template", "zinstantHtml", "content", "data", "body"]
        .iter()
        .find_map(|k| {
            find_key_string(&value, &[*k], 0).filter(|s| s.trim_start().starts_with('<'))
        })
        .unwrap_or_default();
    collect_json(&value, &mut acc, 0, false);
    let mut out = if html_src.is_empty() {
        ZinstantHtml::default()
    } else {
        parse_zinstant_html(&html_src)
    };
    merge_json_acc(
        &mut out.blocks,
        &mut out.links,
        &mut out.banner,
        &mut out.banner_dark,
        acc,
    );
    out
}

fn merge_json_acc(
    blocks: &mut Vec<RichBlock>,
    links: &mut Vec<RichLink>,
    banner: &mut String,
    banner_dark: &mut Option<String>,
    acc: HtmlAcc,
) {
    for b in acc.blocks {
        push_unique_block(blocks, b);
    }
    for l in acc.links {
        if !links.iter().any(|e| e.url == l.url) {
            links.push(l);
        }
    }
    if banner.is_empty() && !acc.banner.is_empty() {
        *banner = acc.banner;
    }
    if banner_dark.is_none() && acc.banner_dark.is_some() {
        *banner_dark = acc.banner_dark;
    }
}

/// Đệ quy quét object/array JSON tìm action button + ảnh banner/theme.
/// `dark_hint` được thừa kế từ key chứa "dark" (template hay tổ chức
/// `{"theme":{"dark":{"banner":"..."}}}`).
fn collect_json(value: &Value, acc: &mut HtmlAcc, depth: usize, dark_hint: bool) {
    if depth > 6 {
        return;
    }
    match value {
        Value::Object(m) => {
            let label = ["label", "text", "title", "name", "caption"]
                .iter()
                .find_map(|k| as_str(m.get(*k)))
                .unwrap_or("")
                .to_string();
            let raw_url = [
                "url",
                "href",
                "link",
                "data-click-data",
                "dataClickData",
                "dataUrl",
                "targetUrl",
            ]
            .iter()
            .find_map(|k| extract_url_candidate(m.get(*k)));
            let raw_action = ["action", "data-click-action", "actionType", "cmd"]
                .iter()
                .find_map(|k| as_str(m.get(*k)))
                .map(str::to_string);
            if !label.is_empty() && (raw_url.is_some() || raw_action.is_some()) {
                acc.blocks.push(RichBlock::Button {
                    label: collapse_ws(&label),
                    url: raw_url.unwrap_or_default(),
                    action: raw_action.unwrap_or_default(),
                });
            }
            for (k, v) in m {
                let kl = k.to_ascii_lowercase();
                let dark = dark_hint || kl.contains("dark");
                if let Some(s) = v.as_str() {
                    if let Some(u) = sanitize_url(s) {
                        if dark && acc.banner_dark.is_none() {
                            acc.banner_dark = Some(u);
                        } else if !dark
                            && matches!(
                                kl.as_str(),
                                "banner"
                                    | "bannerurl"
                                    | "cover"
                                    | "coverurl"
                                    | "bg"
                                    | "background"
                            )
                            && acc.banner.is_empty()
                        {
                            acc.banner = u;
                        }
                    }
                    continue;
                }
                collect_json(v, acc, depth + 1, dark);
            }
        }
        Value::Array(a) => {
            for v in a {
                collect_json(v, acc, depth + 1, dark_hint);
            }
        }
        _ => {}
    }
}

/// Parse HTML template ZInstant → model hiển thị.
pub fn parse_zinstant_html(src: &str) -> ZinstantHtml {
    let doc = parse_html(src);
    let mut acc = HtmlAcc::default();

    // CSS trong <style> / style="" → banner + biến thể dark.
    let mut css_urls = Vec::new();
    collect_css_all(&doc, &mut css_urls);
    let (banner, banner_dark) = pick_banners(&css_urls);
    acc.banner = banner;
    acc.banner_dark = banner_dark;

    // Thu `<zinstant-attr-theme>` trực tiếp từ raw HTML (vì Zalo thường lồng bên trong `<style>`)
    // lẫn từ cây DOM để mọi phần tử/slider_item nhận đủ `data-click-data` / `data-click-action`.
    collect_theme_from_raw_html(src, &mut acc);
    collect_theme_all(&doc, &mut acc);

    walk_root(&doc, &mut acc);

    let mut title = String::new();
    let mut description = String::new();
    for block in &acc.blocks {
        match block {
            RichBlock::Heading(h) if title.is_empty() => title = h.plain(),
            RichBlock::Paragraph(p) if description.is_empty() => description = p.plain(),
            _ => {}
        }
    }

    // Template nhắc hẹn (`<h3>reminder|new|remind|delete</h3>`): thân là đống
    // paragraph VI+EN rác của server — nén về (title, ngày giờ, vài dòng còn
    // lại) thay vì dump toàn bộ. Dấu `<i18n>` bản EN đã bị SKIP_TAGS bỏ.
    let is_reminder_tpl = src.contains("reminder|");
    if is_reminder_tpl {
        let old = std::mem::take(&mut acc.blocks);
        let mut kept: Vec<String> = Vec::new();
        for block in old {
            match &block {
                RichBlock::Paragraph(p) | RichBlock::Heading(p) => {
                    let t = p.plain();
                    let low_t = t.trim().to_lowercase();
                    let junky = t == "Bạn"
                        || low_t == "zalo user"
                        || low_t == "xoá nhắc hẹn"
                        || low_t == "xóa nhắc hẹn"
                        || low_t == "xóa nhắc hẹn."
                        || low_t == "xoá nhắc hẹn."
                        || looks_month_header(&t)
                        || looks_caps_button(&t)
                        || looks_en_leftover(&t);
                    if !junky {
                        kept.push(t);
                    }
                }
                RichBlock::Button { .. } | RichBlock::Image { .. } => acc.blocks.push(block),
                _ => {}
            }
        }
        // title = dòng đầu; ghép thêm dòng động từ ngay sau nếu là cụm ngắn
        // thường ("Minh Anh" + "đã tạo một nhắc hẹn").
        if !kept.is_empty() {
            title = kept.remove(0);
            if let Some(next) = kept.first() {
                let joined_ok = title.chars().count() + next.chars().count() <= 48
                    && next.chars().next().is_some_and(|c| c.is_lowercase());
                if joined_ok {
                    let n = kept.remove(0);
                    title = format!("{title} {n}");
                }
            }
        }
        // description = dòng ngày giờ ("… lúc 11:55" / "… at 11:55").
        if let Some(pos) = kept.iter().position(|t| looks_datetime(t)) {
            description = kept.remove(pos);
        }
        for line in kept {
            acc.blocks.push(RichBlock::Paragraph(RichInline::from_text(line)));
        }
    }

    // Template thẻ chào kết bạn (`target=new_friend`): ưu tiên đọc `data-click-data` từ
    // `<zinstant-attr-theme>` (`{id, catId, type}`) vì `<div id="...">` chứa id cũ 404 (vd 28838).
    let mut greeting: Option<RichGreeting> = None;
    let html_is_new_friend = src.contains("target=new_friend");
    let html_is_birthday = !html_is_new_friend && text_looks_birthday(src);
    if html_is_new_friend || html_is_birthday {
        let stickers = collect_slider_stickers(&doc, &acc);
        if !stickers.is_empty() {
            let bg = if acc.banner_dark.as_deref().is_some_and(|u| !u.is_empty()) {
                acc.banner_dark.clone().unwrap_or_default()
            } else {
                acc.banner.clone()
            };
            let (first_id, first_cat, first_type) = stickers[0];
            greeting = Some(RichGreeting {
                bg_url: bg,
                avatar_url: String::new(),
                friend_uid: String::new(),
                action_label: if html_is_birthday {
                    "Chọn một sticker dưới đây để gửi lời chúc".to_string()
                } else {
                    "Chọn một sticker dưới đây để gửi lời chào".to_string()
                },
                cat_id: first_cat,
                sticker_id: first_id,
                sticker_type: first_type,
                stickers,
                is_new_friend: html_is_new_friend,
                is_birthday: html_is_birthday,
            });
            // Không giữ dòng placeholder chưa hydrate `"Bạn và ."` làm description/title.
            if looks_broken_new_friend_placeholder(&title) {
                title.clear();
            }
            if looks_broken_new_friend_placeholder(&description) {
                description.clear();
            }
            // Toàn bộ chữ trong template đã nằm trong GreetingEcard — bỏ blocks
            // để merge không tạo dump song song.
            acc.blocks.clear();
        }
    }

    ZinstantHtml {
        title,
        description,
        banner: acc.banner,
        banner_dark: acc.banner_dark,
        blocks: acc.blocks,
        links: acc.links,
        greeting,
    }
}

/// Dòng ngày giờ nhắc hẹn: "Thứ Bảy, 05 tháng 12 lúc 11:55" / "… at 11:35".
fn looks_datetime(t: &str) -> bool {
    let low = t.to_lowercase();
    (low.contains("lúc") || low.contains(" at "))
        && low.contains(':')
        && low.chars().any(|c| c.is_ascii_digit())
}

/// Header tháng rác trong template nhắc hẹn: "THG 12".
fn looks_month_header(t: &str) -> bool {
    let up = t.trim().to_uppercase();
    let mut words = up.split_whitespace();
    if words.next() == Some("THG") {
        return words
            .next()
            .is_some_and(|w| !w.is_empty() && w.chars().all(|c| c.is_ascii_digit()));
    }
    false
}

/// Nhãn nút bị template render thành paragraph in hoa ("MỞ LỊCH").
fn looks_caps_button(t: &str) -> bool {
    let t = t.trim();
    let len = t.chars().count();
    (3..=24).contains(&len)
        && t.chars().any(|c| c.is_alphabetic())
        && t.chars().all(|c| c.is_uppercase() || !c.is_alphabetic())
}

/// Bản EN còn sót trong template nhắc hẹn (server nhét VI+EN song song bằng
/// <p> thuần, không bọc <i18n>): "Reminder: X", "created a reminder",
/// "Sunday, … at 01:35", "Repeats daily", "OPEN CALENDAR"…
fn looks_en_leftover(t: &str) -> bool {
    let low = t.trim().to_lowercase();
    for marker in [
        "created a reminder",
        "created a time reminder",
        "removed time reminder",
        "repeats daily",
        "repeats weekly",
        "repeats every",
        "open calendar",
        "reminder:",
        "you and ",
        "has become friends",
    ] {
        if low.contains(marker) {
            return true;
        }
    }
    // Dòng ngày giờ EN: "Sunday, November 1st at 01:35".
    const EN_DOW: [&str; 7] = [
        "monday", "tuesday", "wednesday", "thursday", "friday", "saturday", "sunday",
    ];
    if EN_DOW.iter().any(|d| low.starts_with(d)) && low.contains(" at ") {
        return true;
    }
    false
}

/// Id sticker trong slider của template chào kết bạn:
/// `<div id="19773" class="slider_item ..."><img class="sticker_img">`.
fn looks_broken_new_friend_placeholder(s: &str) -> bool {
    let t = s.trim();
    t.is_empty()
        || t == "Bạn và ."
        || t == "Bạn và"
        || t.contains("Bạn và .")
        || t.ends_with("và .")
        || t == "đã trở thành bạn bè"
}

fn parse_i64_jsonish(v: Option<&Value>) -> i64 {
    match v {
        Some(Value::Number(n)) => n.as_i64().unwrap_or(0),
        Some(Value::String(s)) => s.trim().parse::<i64>().unwrap_or(0),
        _ => 0,
    }
}

fn collect_slider_stickers(doc: &[HN], acc: &HtmlAcc) -> Vec<(i64, i64, i64)> {
    let mut out: Vec<(i64, i64, i64)> = Vec::new();
    for n in doc {
        if let HN::El(el) = n {
            if el.has_class_any(&["slider_item"]) {
                let mut entry: Option<(i64, i64, i64)> = None;
                if let Some(raw_cd) = acc
                    .theme_attr(el, "data-click-data")
                    .or_else(|| el.attr("data-click-data"))
                {
                    let decoded = decode_entities(raw_cd);
                    if let Ok(v) = serde_json::from_str::<Value>(&decoded) {
                        let sid = parse_i64_jsonish(v.get("id"));
                        let cid = parse_i64_jsonish(v.get("catId").or_else(|| v.get("cateId")));
                        let stype = parse_i64_jsonish(v.get("type")).max(3);
                        if sid > 0 {
                            entry = Some((sid, cid, stype));
                        }
                    }
                }
                if entry.is_none() {
                    if let Some(id) = el.attr("id").and_then(|s| s.trim().parse::<i64>().ok()) {
                        if id > 0 {
                            entry = Some((id, 0, 7));
                        }
                    }
                }
                if let Some((sid, cid, stype)) = entry {
                    if !out.iter().any(|(x, _, _)| *x == sid) {
                        out.push((sid, cid, stype));
                    }
                }
            }
            for item in collect_slider_stickers(&el.kids, acc) {
                if !out.iter().any(|(x, _, _)| *x == item.0) {
                    out.push(item);
                }
            }
        }
    }
    out
}

fn collect_css_all(nodes: &[HN], out: &mut Vec<CssUrl>) {
    for n in nodes {
        if let HN::El(el) = n {
            if el.tag == "style" {
                collect_css_urls(&el.raw, out);
            }
            if let Some(style) = el.attr("style") {
                // Bọc giả thành rule để tái dùng bộ quét; selector = class element.
                let sel = el
                    .attr("class")
                    .filter(|c| !c.trim().is_empty())
                    .unwrap_or(".inline");
                collect_css_urls(&format!("{sel}{{{style}}}"), out);
            }
            if el.tag == "zinstant-attr-theme" {
                continue;
            }
            collect_css_all(&el.kids, out);
        }
    }
}

/// Gốc document: text rơi trực tiếp cũng thành Paragraph.
fn walk_root(nodes: &[HN], acc: &mut HtmlAcc) {
    let mut buf: Vec<HN> = Vec::new();
    for n in nodes {
        match n {
            HN::Text(_) => buf.push(n.clone()),
            HN::El(el) => {
                flush_buf(&mut buf, acc);
                walk_el(el, acc);
            }
        }
    }
    flush_buf(&mut buf, acc);
}

fn flush_buf(buf: &mut Vec<HN>, acc: &mut HtmlAcc) {
    if buf.is_empty() {
        return;
    }
    let kids = std::mem::take(buf);
    for piece in inline_pieces(&kids) {
        if !piece.is_empty() {
            acc.blocks.push(RichBlock::Paragraph(piece));
        }
    }
}

fn is_buttonish(el: &HEl) -> bool {
    el.tag == "button"
        || el.attrs.iter().any(|(k, _)| {
            matches!(
                k.as_str(),
                "data-click-action" | "data-click-data" | "data-clickable"
            )
        })
        || (matches!(el.tag.as_str(), "a" | "div" | "span") && el.has_class_any(&["btn", "button"]))
}

fn walk_el(el: &HEl, acc: &mut HtmlAcc) {
    if SKIP_TAGS.contains(&el.tag.as_str()) {
        return;
    }
    // Bỏ qua phần tử ẩn (vd: `<div class="... hidden" id="ReactionContainer">`)
    // để không rò chữ rác `"0"` vào thẻ OA.
    if el.has_class_any(&["hidden", "d-none"]) {
        return;
    }
    if el.tag == "zinstant-attr-theme" {
        return; // đã nạp ở pre-pass `collect_theme_all`.
    }
    if matches!(el.tag.as_str(), "script" | "style") {
        return; // đã soi CSS ở bước riêng.
    }
    if matches!(el.tag.as_str(), "h1" | "h2" | "h3" | "h4" | "h5" | "h6") {
        for piece in inline_pieces(&el.kids) {
            // Heading rác của template nhắc hẹn ("reminder|new|remind|delete")
            // là marker máy, không phải tiêu đề hiển thị.
            if !piece.is_empty() && !piece.plain().contains("reminder|") {
                acc.blocks.push(RichBlock::Heading(piece));
            }
        }
        // ảnh/nút lồng trong heading vẫn ăn.
        walk_nodes(&el.kids, acc);
        return;
    }
    if el.tag == "table" {
        let mut rows: Vec<(String, String)> = Vec::new();
        collect_html_table_rows(&el.kids, &mut rows);
        if !rows.is_empty() {
            acc.blocks.push(RichBlock::Table(rows));
            return;
        }
    }
    if matches!(el.tag.as_str(), "ul" | "ol") {
        let mut items = Vec::new();
        for kid in &el.kids {
            if let HN::El(li) = kid {
                if li.tag == "li" {
                    for piece in inline_pieces(&li.kids) {
                        if !piece.is_empty() {
                            items.push(piece);
                        }
                    }
                }
            }
        }
        if !items.is_empty() {
            acc.blocks.push(RichBlock::List(items));
        }
        return;
    }
    if el.tag == "img" {
        if let Some(url) = el.attr("src").and_then(sanitize_url) {
            acc.blocks.push(RichBlock::Image {
                url,
                alt: collapse_ws(el.attr("alt").unwrap_or("")),
            });
        }
        return;
    }
    if is_buttonish(el) || acc.has_theme_click(el) {
        let label = inline_pieces(&el.kids)
            .into_iter()
            .map(|p| p.plain())
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        let url = ["data-click-data", "href", "url"]
            .iter()
            .find_map(|k| {
                el.attr(k)
                    .or_else(|| acc.theme_attr(el, k))
                    .and_then(click_data_url)
            })
            .unwrap_or_default();
        let action = ["data-click-action", "action", "data-action"]
            .iter()
            .find_map(|k| el.attr(k).or_else(|| acc.theme_attr(el, k)))
            .unwrap_or("")
            .to_string();
        if !label.is_empty() || !url.is_empty() || !action.is_empty() {
            // Bọc ảnh/banner có `data-click-data` (không phải nút chữ) → vẫn
            // đi tiếp vào con nếu không có nhãn chữ, chỉ tạo nút khi có nhãn
            // hoặc thực sự là button.
            if label.is_empty() && !is_buttonish(el) {
                if !url.is_empty() {
                    acc.links.push(RichLink {
                        label: url.clone(),
                        url,
                    });
                }
                emit_flow(el, acc);
                return;
            }
            acc.blocks.push(RichBlock::Button {
                label: if label.is_empty() { url.clone() } else { label },
                url,
                action,
            });
        }
        return;
    }
    if el.tag == "a" {
        let label = inline_pieces(&el.kids)
            .into_iter()
            .map(|p| p.plain())
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        if let Some(url) = el.attr("href").and_then(sanitize_url).filter(|u| !is_static_asset_url(u)) {
            acc.links.push(RichLink {
                label: if label.is_empty() { url.clone() } else { label },
                url,
            });
        }
        // Banner/ảnh bọc trong `<a>` (mẫu template rất phổ biến: ảnh-quảng-cáo
        // click được) — link không được nuốt mất ảnh/nút bên trong.
        walk_nodes(&el.kids, acc);
        return;
    }
    // div/section/p/span...: chạy qua con; text + inline con gom thành
    // Paragraph, con block/nút/ảnh xử lý đệ quy.
    emit_flow(el, acc);
}

fn walk_nodes(nodes: &[HN], acc: &mut HtmlAcc) {
    for n in nodes {
        if let HN::El(el) = n {
            if !INLINE_TAGS.contains(&el.tag.as_str()) {
                walk_el(el, acc);
            }
        }
    }
}

fn emit_flow(el: &HEl, acc: &mut HtmlAcc) {
    let mut buf: Vec<HN> = Vec::new();
    for kid in &el.kids {
        match kid {
            HN::Text(_) => buf.push(kid.clone()),
            // inline thường mới vào buffer; span.btn / element data-click là
            // NÚT → walk_el độc lập để không mất action.
            HN::El(ke) if INLINE_TAGS.contains(&ke.tag.as_str()) && !is_buttonish(ke) => {
                buf.push(kid.clone())
            }
            HN::El(_) => {
                flush_buf(&mut buf, acc);
                walk_el(kid_as_el(kid), acc);
            }
        }
    }
    flush_buf(&mut buf, acc);
}

fn kid_as_el(n: &HN) -> &HEl {
    match n {
        HN::El(el) => el,
        HN::Text(_) => unreachable!("gọi chỉ khi kid là El"),
    }
}

/// Gom text inline; mỗi `<br>` cắt thành một đoạn. Block con (div, p, img,
/// a, button...) bị BỎ qua ở đây vì walk_el lo phần đó — chỉ giữ `a` có href
/// trong dòng text (span.href) nếu nó nằm giữa text.
fn inline_pieces(nodes: &[HN]) -> Vec<RichInline> {
    let mut pieces: Vec<RichInline> = Vec::new();
    let mut cur: Vec<RichSpan> = Vec::new();
    collect_inline(nodes, false, false, None, &mut cur, &mut pieces);
    flush_inline(&mut cur, &mut pieces);
    pieces
}

fn flush_inline(cur: &mut Vec<RichSpan>, pieces: &mut Vec<RichInline>) {
    let merged = merge_adjacent(std::mem::take(cur));
    if !merged.is_empty() {
        pieces.push(RichInline(merged));
    }
}

/// Gộp span kề nhau cùng style rồi mới normalize khoảng trắng — giữ đúng
/// khoảng trắng vốn có giữa các phần tử inline (`a<b>b</b>` → `ab`).
fn merge_adjacent(spans: Vec<RichSpan>) -> Vec<RichSpan> {
    let mut out: Vec<RichSpan> = Vec::with_capacity(spans.len());
    for s in spans {
        if let Some(last) = out.last_mut() {
            if last.bold == s.bold && last.italic == s.italic && last.href == s.href {
                last.text.push_str(&s.text);
                continue;
            }
        }
        out.push(s);
    }
    for s in out.iter_mut() {
        s.text = squash_ws(&s.text);
    }
    out.retain(|s| !s.text.trim().is_empty());
    out
}

fn collect_inline(
    nodes: &[HN],
    bold: bool,
    italic: bool,
    href: Option<&str>,
    cur: &mut Vec<RichSpan>,
    pieces: &mut Vec<RichInline>,
) {
    for n in nodes {
        match n {
            HN::Text(t) => {
                // Giữ nguyên whitespace thô; merge_adjacent mới collapse để
                // không nhốt chữ giữa các node inline kề nhau.
                if !t.is_empty() {
                    cur.push(RichSpan {
                        text: t.clone(),
                        bold,
                        italic,
                        href: href.map(str::to_string),
                    });
                }
            }
            HN::El(el) => match el.tag.as_str() {
                "br" => flush_inline(cur, pieces),
                "b" | "strong" => collect_inline(&el.kids, true, italic, href, cur, pieces),
                "i" | "em" => collect_inline(&el.kids, bold, true, href, cur, pieces),
                "a" => {
                    let new_href = el.attr("href").and_then(sanitize_url);
                    let href_ref = new_href.as_deref().or(href);
                    collect_inline(&el.kids, bold, italic, href_ref, cur, pieces);
                }
                // img/script/style/theme: block-level, walk_el xử lý riêng.
                "img" | "script" | "style" | "zinstant-attr-theme" => {}
                tag if BLOCK_TAGS.contains(&tag) || is_buttonish(el) => {
                    flush_inline(cur, pieces);
                }
                _ => collect_inline(&el.kids, bold, italic, href, cur, pieces),
            },
        }
    }
}

// ---------------------------------------------------------------------------
// Fetch + cache + hydrate
// ---------------------------------------------------------------------------

/// Thời gian sống của bản cache HTML (3 ngày).
const CACHE_TTL_SECS: u64 = 3 * 24 * 3600;
/// Timeout một lượt tải template (không chặn render vô hạn).
const FETCH_TIMEOUT: Duration = Duration::from_secs(8);

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Đường dẫn sidecar cache cho URL: `<dir>/<md5(url)>.json`.
pub fn cache_path_for(cache_dir: &Path, url: &str) -> PathBuf {
    let digest = md5::compute(url.as_bytes());
    cache_dir.join(format!("{digest:x}.json"))
}

fn is_corrupt_binary_body(body: &str) -> bool {
    if body.is_empty() || body.starts_with('\u{1f}') || body.contains('\0') {
        return true;
    }
    let bad = body
        .chars()
        .take(128)
        .filter(|&c| c == '\u{FFFD}' || (c < ' ' && !matches!(c, '\n' | '\r' | '\t')))
        .count();
    bad > 4
}

fn escape_html_text(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn is_internal_flatbuf_token(s: &str) -> bool {
    let t = s.trim();
    if t.len() < 3 {
        return true;
    }
    let low = t.to_ascii_lowercase();
    if low.starts_with("oa_event_")
        || low.starts_with("__zinstant__")
        || low.starts_with("templateid=")
        || low.starts_with("action.")
        || low.starts_with("zalo.")
        || low.starts_with("com.")
        || low.starts_with("[ \"")
        || low.starts_with("[\"")
        || low.starts_with("[{")
        || low.starts_with("const ")
        || low.starts_with("let ")
        || low.starts_with("var ")
        || low.starts_with("function ")
        || low.starts_with("return ")
        || low.contains(" = \"")
        || low.contains(" = '")
        || t.ends_with(';')
        || (t.starts_with('{') && t.ends_with('}'))
        || (t.starts_with('[') && t.ends_with(']'))
        || low == "thông tin tham khảo"
        || low == "chất lượng không khí:"
    {
        return true;
    }
    // Bỏ mảnh nhiệt độ trống hoặc nhãn ngắn vô nghĩa (vd `" °"`, `"12790"`).
    if t.chars().count() <= 3 && !t.chars().any(|c| c.is_alphabetic()) {
        return true;
    }
    // Bỏ version / mã tracking / định danh không khoảng trắng kiểu `261203_9k2m_tier3`, `4.3.0`, `zstyle_oa`.
    if !t.contains(' ') {
        if t.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '/' | ':' | '=')) {
            return true;
        }
    }
    false
}

/// Trích xuất văn bản UTF-8, ảnh banner, các mục tin con và liên kết CTA từ template ZInstant nhị phân
/// (FlatBuffers: chuỗi UTF-8 có độ dài `u32 LE` căn lề 4 byte + kết thúc `\0`)
/// rồi dựng HTML sạch an toàn để `parse_zinstant_html` hiển thị trọn vẹn (vd. thẻ zStyle, thời tiết, OA).
fn extract_flatbuffers_zinstant_html(raw: &[u8]) -> Option<String> {
    if raw.len() < 16 {
        return None;
    }
    let mut strings: Vec<String> = Vec::new();
    let mut i = 0usize;
    while i + 8 <= raw.len() {
        let len = u32::from_le_bytes([raw[i], raw[i + 1], raw[i + 2], raw[i + 3]]) as usize;
        if (4..=1024).contains(&len) && i + 4 + len < raw.len() && raw[i + 4 + len] == 0 {
            let slice = &raw[i + 4..i + 4 + len];
            if let Ok(s) = std::str::from_utf8(slice) {
                let clean = collapse_ws(s);
                let ctrl = clean.chars().filter(|c| c.is_control() && !c.is_whitespace()).count();
                if ctrl == 0 && !clean.is_empty() && !strings.contains(&clean) {
                    strings.push(clean);
                }
                i = (i + 4 + len + 4) & !3;
                continue;
            }
        }
        i += 4;
    }
    if strings.is_empty() {
        return None;
    }

    let is_image_url = |u: &str| -> bool {
        let low = u.to_ascii_lowercase();
        low.ends_with(".png")
            || low.ends_with(".jpg")
            || low.ends_with(".jpeg")
            || low.ends_with(".webp")
            || low.contains("/upload/media/")
            || low.contains("photo-baomoi")
            || low.contains("zcast-photo")
            || low.contains("photo-resize-zmp3")
    };
    let is_internal_img = |u: &str| -> bool {
        let low = u.to_ascii_lowercase();
        low.contains("icon_")
            || low.contains("icn_")
            || low.contains("chat_tip_icon_")
            || low.contains("bggradient")
            || low.contains("gradient")
    };

    // Bước 1: Nhận diện bộ 3 mục tin/nhạc con `(tiêu đề, ảnh thumb, link)` liên tiếp trong FlatBuffers
    // (cấu trúc đặc trưng của OA Thời tiết / Báo Mới: tránh trộn ảnh thumb thành banner lớn).
    let mut used = vec![false; strings.len()];
    let mut sub_items: Vec<(String, String, String)> = Vec::new();
    let mut idx = 0usize;
    while idx + 2 < strings.len() {
        let a = &strings[idx];
        let b = &strings[idx + 1];
        let c = &strings[idx + 2];
        if sanitize_url(a).is_none()
            && !is_internal_flatbuf_token(a)
            && a.chars().any(|ch| ch.is_alphabetic())
        {
            if let (Some(u1), Some(u2)) = (sanitize_url(b), sanitize_url(c)) {
                if is_image_url(&u1)
                    && !is_image_url(&u2)
                    && !is_static_asset_url(&u2)
                    && !is_internal_img(&u1)
                {
                    sub_items.push((a.clone(), u1, u2));
                    used[idx] = true;
                    used[idx + 1] = true;
                    used[idx + 2] = true;
                    idx += 3;
                    continue;
                }
            }
        }
        idx += 1;
    }

    let mut banner: Option<String> = None;
    let mut cta_url: Option<String> = None;
    let mut texts: Vec<String> = Vec::new();
    for (k, s) in strings.iter().enumerate() {
        if used[k] {
            continue;
        }
        if let Some(u) = sanitize_url(s) {
            if is_image_url(&u) {
                if !is_internal_img(&u) && banner.is_none() {
                    banner = Some(u);
                }
            } else if !is_static_asset_url(&u) && cta_url.is_none() {
                cta_url = Some(u);
            }
            continue;
        }
        if !is_internal_flatbuf_token(s) && s.chars().any(|c| c.is_alphabetic()) {
            texts.push(s.clone());
        }
    }

    if banner.is_none() && cta_url.is_none() && texts.is_empty() && sub_items.is_empty() {
        return None;
    }

    // Trong FlatBuffers OA template, nút CTA thường là chuỗi ngắn nhất (<= 36 ký tự),
    // tiêu đề/mô tả là các câu dài hơn (thường lưu ngược thứ tự layout trong buffer).
    texts.reverse();
    let mut cta_label: Option<String> = None;
    let mut body_lines: Vec<String> = Vec::new();
    for t in texts {
        if cta_url.is_some() && cta_label.is_none() && t.chars().count() <= 36 {
            cta_label = Some(t);
        } else {
            body_lines.push(t);
        }
    }

    let mut html = String::from("<div>");
    if let Some(b) = banner {
        html.push_str(&format!("<img src=\"{}\" alt=\"\"/>", escape_html_text(&b)));
    }
    if let Some((first, rest)) = body_lines.split_first() {
        html.push_str(&format!("<h3>{}</h3>", escape_html_text(first)));
        for line in rest {
            html.push_str(&format!("<p>{}</p>", escape_html_text(line)));
        }
    }
    // Các mục tin/nhạc con hiển thị dạng liên kết gọn (có tiêu đề + link mở ngoài).
    for (title, _thumb, link) in sub_items {
        html.push_str(&format!(
            "<p><a href=\"{}\">{}</a></p>",
            escape_html_text(&link),
            escape_html_text(&title)
        ));
    }
    if let Some(u) = cta_url {
        let lbl = cta_label.unwrap_or_else(|| "Xem chi tiết".to_string());
        html.push_str(&format!(
            "<a class=\"btn\" href=\"{}\">{}</a>",
            escape_html_text(&u),
            escape_html_text(&lbl)
        ));
    }
    html.push_str("</div>");
    Some(html)
}

fn decode_zinstant_bytes(bytes: &[u8]) -> Result<String, String> {
    let raw: Vec<u8> = if bytes.len() >= 2 && bytes[0] == 0x1f && bytes[1] == 0x8b {
        read_to_end_capped(flate2::read::GzDecoder::new(bytes), MAX_DECOMPRESSED_BYTES)
            .map_err(|e| format!("giải nén gzip lỗi: {e}"))?
    } else {
        bytes.to_vec()
    };
    let text = String::from_utf8_lossy(&raw).to_string();
    if is_corrupt_binary_body(&text) {
        if let Some(html) = extract_flatbuffers_zinstant_html(&raw) {
            return Ok(html);
        }
        return Err("template nhị phân (FlatBuffers) không có nội dung đọc được".to_string());
    }
    Ok(text)
}

fn zinstant_candidate_urls(url: &str) -> Vec<String> {
    let mut out = Vec::new();
    let lower = url.to_ascii_lowercase();
    let looks_zinst = lower.contains("zinst") || lower.contains(".zadn.vn") || lower.contains("zaloapp.com");
    if looks_zinst && !lower.contains("data=html") {
        let sep = if url.contains('?') { '&' } else { '?' };
        out.push(format!("{url}{sep}data=html"));
    }
    out.push(url.to_string());
    out
}

fn read_cached(cache_dir: &Path, url: &str, max_age: u64) -> Option<String> {
    let path = cache_path_for(cache_dir, url);
    let raw = std::fs::read_to_string(path).ok()?;
    let v: Value = serde_json::from_str(&raw).ok()?;
    // Chống va chạm md5 / file bị ghi lệch URL.
    if v.get("url").and_then(Value::as_str) != Some(url) {
        return None;
    }
    let fetched = v.get("fetched_at").and_then(Value::as_u64).unwrap_or(0);
    if now_secs().saturating_sub(fetched) > max_age {
        return None;
    }
    let body = v.get("body").and_then(Value::as_str)?;
    // Tự hồi phục cache cũ từng lưu nhầm byte gzip/FlatBuffers hỏng hoặc mã JS/JSON rò rỉ.
    if is_corrupt_binary_body(body)
        || body.contains("const PROVINCE_ID")
        || body.contains("[{&quot;hours&quot;")
        || body.contains("[{\"hours\"")
        || body.contains("zinstant.zadn.vn/static/js/")
    {
        return None;
    }
    Some(body.to_string())
}

fn write_cached(cache_dir: &Path, url: &str, body: &str) {
    if is_corrupt_binary_body(body) {
        return;
    }
    if std::fs::create_dir_all(cache_dir).is_err() {
        return;
    }
    let entry = Value::Object({
        let mut m = Map::new();
        m.insert("v".into(), Value::from(2u64));
        m.insert("url".into(), Value::String(url.to_string()));
        m.insert("fetched_at".into(), Value::from(now_secs()));
        m.insert("body".into(), Value::String(body.to_string()));
        m
    });
    let path = cache_path_for(cache_dir, url);
    let tmp = path.with_extension("tmp");
    if std::fs::write(&tmp, entry.to_string()).is_ok() {
        let _ = std::fs::rename(&tmp, path);
    }
}

/// Tải thân trả về của `data_url` (HTML hoặc JSON) với timeout + cache JSON
/// sidecar. Ưu tiên biến thể `?data=html` cho URL ZInstant (vốn trả HTML thay
/// vì FlatBuffers nhị phân) và tự giải nén gzip (magic `1f 8b`).
pub async fn fetch_zinstant_payload(url: &str, cache_dir: &Path) -> Result<String, String> {
    let url = sanitize_url(url).ok_or_else(|| "data_url không hợp lệ (chỉ http/s)".to_string())?;
    if let Some(body) = read_cached(cache_dir, &url, CACHE_TTL_SECS) {
        return Ok(body);
    }
    let client = zalo_core::proxy::client_builder()
        .timeout(FETCH_TIMEOUT)
        .redirect(reqwest::redirect::Policy::limited(5))
        .build()
        .map_err(|e| format!("không tạo được http client: {e}"))?;
    let mut last_err = String::from("không tải được template");
    for cand in zinstant_candidate_urls(&url) {
        match client.get(&cand).send().await {
            Ok(res) if res.status().is_success() => match crate::media::read_body_capped(res, MAX_PAYLOAD_BYTES).await {
                Ok(bytes) => match decode_zinstant_bytes(&bytes) {
                    Ok(body) => {
                        write_cached(cache_dir, &url, &body);
                        return Ok(body);
                    }
                    Err(e) => last_err = e,
                },
                Err(e) => last_err = format!("đọc body lỗi: {e}"),
            },
            Ok(res) => last_err = format!("HTTP {}", res.status().as_u16()),
            Err(e) => last_err = format!("fetch lỗi: {e}"),
        }
    }
    stale_or_err(cache_dir, &url, last_err)
}

fn stale_or_err(cache_dir: &Path, url: &str, err: String) -> Result<String, String> {
    // Hết TTL vẫn còn hơn mất nội dung khi mạng chập chờn.
    read_cached(cache_dir, url, u64::MAX).ok_or(err)
}

/// Nạp HTML `data_url` và gộp vào model. Không có URL → no-op nguyên bản;
/// fetch lỗi → `Err` với bản local không đổi (UI luôn render được fallback
/// customMsg + title/banner và biết để tắt nhãn "đang tải").
pub async fn hydrate(rich: &RichMessage, cache_dir: &Path) -> Result<RichMessage, String> {
    if rich.data_url.trim().is_empty() || rich.source == RichSource::ZinstantHtml {
        return Ok(rich.clone());
    }
    let body = fetch_zinstant_payload(&rich.data_url, cache_dir).await?;
    Ok(merge_zinstant(rich, &parse_zinstant_payload(&body)))
}

/// Gộp HTML template (blocks/banner) vào bản decode cục bộ (title/subtitle/
/// action từ bundle_data). HTML thắng về body; nút hợp nhất từ cả hai nguồn.
/// Paragraph/Heading bản địa thu được từ `customMsg` mà template cũng có
/// (chữ giống nhau sau chuẩn hoá) bị bỏ bản text trần — template đầy đủ hơn
/// (bold/link), giữ cả hai sẽ nhìn như tin lặp đôi.
pub fn merge_zinstant(local: &RichMessage, html: &ZinstantHtml) -> RichMessage {
    let mut out = local.clone();
    // Thẻ nhắc hẹn ZInstant (`templateId=11397/11366/10709`): `customMsg` local đã có sẵn
    // câu bản địa sạch kèm highlight — KHÔNG để HTML rác (`Bạn`, `Zalo User`, `xoá nhắc hẹn`)
    // ghi đè tiêu đề/phụ đề hay nối thêm đoạn lặp.
    let is_reminder_local = out.oa.as_ref().is_some_and(|o| {
        matches!(o.template_id.as_str(), "11397" | "11366" | "10709")
    }) || out.data_url.contains("/11397/")
        || out.data_url.contains("/11366/")
        || out.data_url.contains("/10709/");
    if is_reminder_local && !out.blocks.is_empty() {
        if out.subtitle.trim().is_empty() && looks_datetime(&html.description) {
            out.subtitle = html.description.clone();
        }
        out.source = RichSource::ZinstantHtml;
        return out;
    }
    if (out.title.trim().is_empty() || out.title.trim() == "Thẻ Zalo") && !html.title.trim().is_empty()
    {
        out.title = html.title.clone();
    }
    if out.subtitle.trim().is_empty() && !looks_broken_new_friend_placeholder(&html.description) {
        out.subtitle = html.description.clone();
    }
    if let Some(g) = &html.greeting {
        match out.greeting.as_mut() {
            Some(existing) => {
                if existing.bg_url.is_empty() && !g.bg_url.is_empty() {
                    existing.bg_url = g.bg_url.clone();
                }
                if existing.avatar_url.is_empty() && !g.avatar_url.is_empty() {
                    existing.avatar_url = g.avatar_url.clone();
                }
                if existing.friend_uid.is_empty() && !g.friend_uid.is_empty() {
                    existing.friend_uid = g.friend_uid.clone();
                }
                if !g.action_label.is_empty() {
                    existing.action_label = g.action_label.clone();
                }
                if !g.stickers.is_empty() {
                    existing.stickers = g.stickers.clone();
                    existing.sticker_id = g.sticker_id;
                    existing.cat_id = g.cat_id;
                    existing.sticker_type = g.sticker_type;
                }
                if g.is_birthday {
                    existing.is_birthday = true;
                    existing.is_new_friend = false;
                } else if g.is_new_friend && !existing.is_birthday {
                    existing.is_new_friend = true;
                }
            }
            None => {
                out.greeting = Some(g.clone());
            }
        }
    } else if let Some(existing) = out.greeting.as_mut() {
        let hydrated_probe = format!("{} {} {} {}", out.title, out.subtitle, html.title, html.description);
        if text_looks_birthday(&hydrated_probe) {
            existing.is_birthday = true;
            existing.is_new_friend = false;
        }
    }
    if out.greeting.is_some() {
        // GreetingEcard tự render đủ — không ghép block dump.
        out.blocks = Vec::new();
        if looks_broken_new_friend_placeholder(&out.subtitle) {
            out.subtitle.clear();
        }
    }
    if !html.banner.is_empty() {
        out.banner = html.banner.clone();
    }
    if html.banner_dark.is_some() {
        out.banner_dark = html.banner_dark.clone();
    }
    let html_texts: std::collections::HashSet<String> = html
        .blocks
        .iter()
        .filter_map(|b| match b {
            RichBlock::Paragraph(i) | RichBlock::Heading(i) => Some(norm_text(&i.plain())),
            _ => None,
        })
        .collect();
    let mut body: Vec<RichBlock> = Vec::new();
    let mut buttons: Vec<RichBlock> = Vec::new();
    for (block, is_local) in local
        .blocks
        .iter()
        .map(|b| (b, true))
        .chain(html.blocks.iter().map(|b| (b, false)))
    {
        // Chỉ bản local mới được bỏ khi trùng template (HTML luôn giữ).
        if is_local {
            if let RichBlock::Paragraph(i) = block {
                if html_texts.contains(&norm_text(&i.plain())) {
                    continue;
                }
            }
        }
        if matches!(block, RichBlock::Button { .. }) {
            push_unique_block(&mut buttons, block.clone());
        } else {
            push_unique_block(&mut body, block.clone());
        }
    }
    out.blocks = body;
    out.blocks.append(&mut buttons);
    for link in &html.links {
        if !out.links.iter().any(|l| l.url == link.url) {
            out.links.push(link.clone());
        }
    }
    out.source = RichSource::ZinstantHtml;
    out
}

/// Chuẩn hoá chữ để so nội dung trùng: gộp whitespace + bỏ hoa/thường.
fn norm_text(s: &str) -> String {
    collapse_ws(s).to_lowercase()
}

/// Ảnh block đầu tiên có URL — fallback khi banner 404 (không để khung trống).
pub fn fallback_image(blocks: &[RichBlock]) -> Option<String> {
    blocks.iter().find_map(|b| match b {
        RichBlock::Image { url, .. } if !url.trim().is_empty() => Some(url.clone()),
        _ => None,
    })
}

/// Chọn banner theo theme: dark shell → ưu tiên biến thể `--theme-dark`
/// nếu template khai báo, ngược lại bản sáng.
pub fn banner_for_theme(banner: &str, dark: Option<String>, dark_theme: bool) -> String {
    if dark_theme {
        if let Some(d) = dark.filter(|s| !s.trim().is_empty()) {
            return d;
        }
    }
    banner.to_string()
}

fn push_unique_block(list: &mut Vec<RichBlock>, block: RichBlock) {
    let dup = match &block {
        RichBlock::Button { label, url, action } => list.iter().any(|b| {
            matches!(b, RichBlock::Button { label: l, url: u, action: a } if l == label && u == url && a == action)
        }),
        RichBlock::Image { url, .. } => list
            .iter()
            .any(|b| matches!(b, RichBlock::Image { url: u, .. } if u == url)),
        RichBlock::Paragraph(inline) => list
            .iter()
            .any(|b| matches!(b, RichBlock::Paragraph(i) if i.plain() == inline.plain())),
        RichBlock::Heading(inline) => list
            .iter()
            .any(|b| matches!(b, RichBlock::Heading(i) if i.plain() == inline.plain())),
        RichBlock::Table(rows) => list
            .iter()
            .any(|b| matches!(b, RichBlock::Table(r) if r == rows)),
        _ => false,
    };
    if !dup {
        list.push(block);
    }
}

/// Rút các hàng 2 cột (`<tr><td>nhãn</td><td>giá trị</td></tr>`) từ HTML `<table>`
/// phục vụ thẻ ZInstant/ZNS dạng bảng thông tin.
fn collect_html_table_rows(nodes: &[HN], out: &mut Vec<(String, String)>) {
    for n in nodes {
        let HN::El(el) = n else { continue };
        if el.tag == "tr" {
            let mut cells: Vec<String> = Vec::new();
            for kid in &el.kids {
                if let HN::El(cell) = kid {
                    if matches!(cell.tag.as_str(), "td" | "th") {
                        let txt = inline_pieces(&cell.kids)
                            .into_iter()
                            .map(|p| p.plain())
                            .filter(|s| !s.is_empty())
                            .collect::<Vec<_>>()
                            .join(" ");
                        if !txt.is_empty() {
                            cells.push(txt);
                        }
                    }
                }
            }
            if cells.len() >= 2 {
                let key = cells[0].clone();
                let val = cells[1..].join(" · ");
                out.push((key, val));
            }
        } else {
            collect_html_table_rows(&el.kids, out);
        }
    }
}

#[cfg(test)]
mod tests;
