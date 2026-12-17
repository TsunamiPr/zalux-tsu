//! Toàn bộ bong bóng tin nhắn thuần GPUI (`render_message_row`) cùng các hàm phân tích thuần
//! (`quote_of`, `poll_of`, `sticker_url_hint`, `parse_bank_syntax`, `parse_lat_lon`,
//! `recalled_orig_text`, `reminder_of`, `decor_class_of`, `voice_duration`, `sender_avatar_src`).

use std::collections::{HashMap, HashSet};
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::Duration;

use gpui::prelude::*;
use crate::ui::zoom::{logical, px};
use gpui::{
    AnyElement, App, AsyncApp, Background, BoxShadow, ElementId, Entity, FontWeight, Hsla,
    ImageSource, MouseButton, ObjectFit, SharedString, Window, div, img, linear_color_stop,
    linear_gradient, point,
};
use gpui_component::text::TextView;
use gpui_component::tooltip::Tooltip;
use serde_json::Value;

use crate::api;
use crate::app::{
    AppStore, LightboxItem, MsgPreviewModalState, ReminderDetailState, call_actions, chat_actions,
    media_actions, social_actions, spawn_bg,
};
use crate::i18n::{Lang, t, tr};
use crate::system;
use crate::ui::common::{
    MentionSegment, TextLinkPart, fmt_day_sep, fmt_size, fmt_time, initials, is_placeholder_text,
    render_async_img, render_avatar, render_inline_preview_text, render_sticker_img_interactive,
    request_emoji_for_store, split_mentions, split_urls,
};
use crate::ui::icons::{IconKind, icon};
use crate::ui::media as m;
use crate::ui::reaction::{render_heart_bursts, render_reaction_pills};
use crate::ui::rich::{extract_first_url, render_link_preview_card, render_rich_card};
use crate::ui::rows::Row;
use crate::ui::theme::{Palette, hex, hexa};

mod chat_gif;
mod copy_code;

use copy_code::Codes;

// ---------------------------------------------------------------------------
// Bộ nhớ đệm UI nhẹ (trạng thái mở rộng tin thu hồi, tra cứu file đĩa, poll fetch)
// ---------------------------------------------------------------------------

fn recalled_expanded() -> &'static RwLock<HashSet<String>> {
    static SET: OnceLock<RwLock<HashSet<String>>> = OnceLock::new();
    SET.get_or_init(|| RwLock::new(HashSet::new()))
}

fn file_disk_checked() -> &'static RwLock<HashSet<String>> {
    static SET: OnceLock<RwLock<HashSet<String>>> = OnceLock::new();
    SET.get_or_init(|| RwLock::new(HashSet::new()))
}

fn poll_fetched_once() -> &'static RwLock<HashSet<i64>> {
    static SET: OnceLock<RwLock<HashSet<i64>>> = OnceLock::new();
    SET.get_or_init(|| RwLock::new(HashSet::new()))
}

const MAX_BANKCARD_CACHE_ENTRIES: usize = 256;

fn bankcard_cache() -> &'static RwLock<HashMap<String, Option<BankCardInfo>>> {
    static MAP: OnceLock<RwLock<HashMap<String, Option<BankCardInfo>>>> = OnceLock::new();
    MAP.get_or_init(|| RwLock::new(HashMap::new()))
}

fn bankcard_inflight() -> &'static RwLock<HashSet<String>> {
    static SET: OnceLock<RwLock<HashSet<String>>> = OnceLock::new();
    SET.get_or_init(|| RwLock::new(HashSet::new()))
}

fn poll_voter_fetched() -> &'static Mutex<HashSet<String>> {
    static SET: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    SET.get_or_init(|| Mutex::new(HashSet::new()))
}

pub fn clear_bubble_static_caches() {
    if let Ok(mut g) = recalled_expanded().write() {
        g.clear();
    }
    if let Ok(mut g) = file_disk_checked().write() {
        g.clear();
    }
    if let Ok(mut g) = poll_fetched_once().write() {
        g.clear();
    }
    if let Ok(mut g) = bankcard_cache().write() {
        g.clear();
    }
    if let Ok(mut g) = bankcard_inflight().write() {
        g.clear();
    }
    if let Ok(mut g) = poll_voter_fetched().lock() {
        g.clear();
    }
}

fn hash_u64(s: &str) -> u64 {
    let mut h = DefaultHasher::new();
    s.hash(&mut h);
    h.finish()
}

// ---------------------------------------------------------------------------
// Kiểu & hàm phân tích thuần (dùng chung cho rows.rs, api.rs, menu.rs, chat.rs)
// ---------------------------------------------------------------------------

/// Trích dẫn đã parse từ payload `content.quote|quoted|reply` gốc.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct QuoteInfo {
    pub owner: String,
    pub owner_id: String,
    pub msg: String,
    pub thumb: String,
    pub msg_id: String,
    pub cli_id: String,
    pub cli_msg_type: i64,
    pub ts: i64,
}

fn is_zalo_internal_media_url(s: &str) -> bool {
    let u = s.trim();
    if !(u.starts_with("https://") || u.starts_with("http://")) || u.contains(char::is_whitespace) {
        return false;
    }
    let low = u.to_ascii_lowercase();
    let after = low
        .strip_prefix("https://")
        .or_else(|| low.strip_prefix("http://"))
        .unwrap_or(&low);
    let host = after.split('/').next().unwrap_or("");
    host.starts_with("photo-stal")
        || host.starts_with("f-stal")
        || host.starts_with("file-stal")
        || host.starts_with("video-stal")
        || host.starts_with("zgif")
        || host.ends_with(".dlfl.vn")
        || host == "dlfl.vn"
        || ((host.ends_with(".zdn.vn") || host.ends_with(".zadn.vn"))
            && (low.contains("/photo")
                || low.contains("/gr/")
                || low.ends_with(".jpg")
                || low.ends_with(".jpeg")
                || low.ends_with(".png")
                || low.ends_with(".webp")
                || low.ends_with(".gif")
                || low.ends_with(".jxl")
                || low.ends_with(".mp4")))
}

fn fallback_label_for_zalo_media_url(u: &str) -> &'static str {
    let low = u.to_ascii_lowercase();
    if low.contains("file-stal") || low.contains("dlfl.vn") {
        tr("[Tệp]", "[File]")
    } else if low.contains("video-stal") || low.ends_with(".mp4") {
        "[Video]"
    } else if low.contains("zgif") || low.ends_with(".gif") {
        "[GIF]"
    } else {
        tr("[Hình ảnh]", "[Photo]")
    }
}

fn quote_fallback_label(cli_msg_type: i64) -> &'static str {
    match cli_msg_type {
        31 => tr("[Tin nhắn thoại]", "[Voice message]"),
        32 | 37 => tr("[Hình ảnh]", "[Photo]"),
        36 => "[Sticker]",
        38 => tr("[Danh thiếp]", "[Contact]"),
        40 => tr("[Liên kết]", "[Link]"),
        43 => tr("[Vị trí]", "[Location]"),
        44 => "[Video]",
        46 => tr("[Tệp]", "[File]"),
        49 => "[GIF]",
        52 | 61 => tr("[Nội dung chia sẻ]", "[Shared content]"),
        _ => "",
    }
}

/// Parse JSON content thô (kiểu proto sync-v2 + WS/history + optimistic gửi đi).
pub fn parse_quote(content: &Value) -> Option<QuoteInfo> {
    let raw = content
        .get("quote")
        .or_else(|| content.get("quoted"))
        .or_else(|| content.get("reply"))?;
    let obj = match raw {
        Value::Object(_) => raw.clone(),
        Value::String(s) => {
            let t = s.trim();
            if !t.starts_with('{') {
                return None;
            }
            serde_json::from_str::<Value>(t).ok()?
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
    let mut msg = text(&["msg", "text", "message", "content", "partialQuote"]);
    let mut thumb = text(&["thumb"]);
    if msg.is_empty() {
        msg = text(&["title", "description"]);
    }
    if let Some(att_str) = obj
        .get("attach")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    {
        if let Ok(att_v) = serde_json::from_str::<Value>(att_str.trim()) {
            let is_safe_media_thumb = |u: &str| -> bool {
                let low = u.to_ascii_lowercase();
                is_zalo_internal_media_url(u)
                    && !low.contains("dlfl.vn")
                    && !low.contains("file-stal")
                    && !low.ends_with(".mp4")
            };
            if thumb.is_empty() {
                thumb = att_v
                    .get("thumb")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|u| is_safe_media_thumb(u))
                    .or_else(|| {
                        att_v
                            .get("href")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|u| is_safe_media_thumb(u))
                    })
                    .unwrap_or("")
                    .to_string();
            }
            if msg.is_empty() {
                msg = att_v
                    .get("title")
                    .or_else(|| att_v.get("description"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_string();
            }
        }
    }
    if api::is_e2ee_ciphertext(&msg) {
        msg = tr(
            "Tin nhắn được mã hoá đầu cuối",
            "End-to-end encrypted message",
        )
        .to_string();
    }
    if api::is_e2ee_ciphertext(&thumb) {
        thumb.clear();
    }
    if is_zalo_internal_media_url(&msg) {
        let raw_u = msg.clone();
        if thumb.is_empty() && !raw_u.to_ascii_lowercase().contains("dlfl.vn") && !raw_u.to_ascii_lowercase().contains("file-stal") && !raw_u.to_ascii_lowercase().ends_with(".mp4") {
            thumb = raw_u.clone();
        }
        let fb = quote_fallback_label(cli_msg_type);
        msg = if !fb.is_empty() {
            fb.to_string()
        } else {
            fallback_label_for_zalo_media_url(&raw_u).to_string()
        };
    }
    if msg.is_empty() {
        let fb = quote_fallback_label(cli_msg_type);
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
    if owner.is_empty() && msg.is_empty() && ts == 0 && msg_id.is_empty() && cli_id.is_empty() && thumb.is_empty() {
        return None;
    }
    Some(QuoteInfo {
        owner,
        owner_id,
        msg,
        thumb,
        msg_id,
        cli_id,
        cli_msg_type,
        ts,
    })
}

/// Quote từ trường `m.quote` đã parse sẵn (0 chi phí JSON trên mỗi frame 120Hz),
/// fallback sang `m.raw` chỉ khi `m.quote.is_none()`.
pub fn quote_of(m: &api::Message) -> Option<QuoteInfo> {
    if let Some(ref qm) = m.quote {
        let mut msg = qm.msg.trim().to_string();
        let mut thumb = qm.thumb.trim().to_string();
        if (!qm.media_type.trim().is_empty() || msg.contains("qrCodeUrl"))
            && api::looks_like_raw_json(&msg)
        {
            msg.clear();
        }
        let mut media_url_fallback: Option<String> = None;
        if api::is_e2ee_ciphertext(&msg) {
            msg = tr(
                "Tin nhắn được mã hoá đầu cuối",
                "End-to-end encrypted message",
            )
            .to_string();
        }
        if api::is_e2ee_ciphertext(&thumb) {
            thumb.clear();
        }
        if is_zalo_internal_media_url(&msg) {
            let raw_u = std::mem::take(&mut msg);
            if thumb.is_empty()
                && !raw_u.to_ascii_lowercase().contains("dlfl.vn")
                && !raw_u.to_ascii_lowercase().contains("file-stal")
                && !raw_u.to_ascii_lowercase().ends_with(".mp4")
            {
                thumb = raw_u.clone();
            }
            media_url_fallback = Some(raw_u);
        }
        let cli_msg_type = qm.media_type.trim().parse::<i64>().unwrap_or(0);
        if msg.is_empty() {
            let fb = match qm.media_type.trim() {
                "photo" | "image" | "chat.photo" => tr("[Hình ảnh]", "[Photo]"),
                "video" | "chat.video.msg" => "[Video]",
                "gif" | "chat.gif" => "[GIF]",
                "sticker" | "chat.sticker" => "[Sticker]",
                "voice" | "chat.voice" => tr("[Tin nhắn thoại]", "[Voice message]"),
                "file" | "share.file" | "chat.file" => tr("[Tệp]", "[File]"),
                "location" | "chat.location.new" => tr("[Vị trí]", "[Location]"),
                "contact" | "recommend.user" | "recommened.user" => tr("[Danh thiếp]", "[Contact]"),
                "link" | "recommened.link" => tr("[Liên kết]", "[Link]"),
                _ => quote_fallback_label(cli_msg_type),
            };
            if !fb.is_empty() {
                msg = fb.to_string();
            } else if let Some(ref raw_u) = media_url_fallback {
                msg = fallback_label_for_zalo_media_url(raw_u).to_string();
            }
        }
        if !qm.owner.is_empty()
            || !qm.owner_id.is_empty()
            || !msg.is_empty()
            || qm.ts != 0
            || !qm.msg_id.is_empty()
            || !qm.cli_id.is_empty()
            || !thumb.is_empty()
        {
            return Some(QuoteInfo {
                owner: qm.owner.clone(),
                owner_id: qm.owner_id.clone(),
                msg,
                thumb,
                msg_id: qm.msg_id.clone(),
                cli_id: qm.cli_id.clone(),
                cli_msg_type,
                ts: qm.ts,
            });
        }
        return None;
    }
    let t = m.raw.trim_start();
    if !t.starts_with('{') {
        return None;
    }
    let v = serde_json::from_str::<Value>(&m.raw).ok()?;
    parse_quote(&v)
}

fn as_i64(v: &Value, keys: &[&str]) -> i64 {
    for k in keys {
        if let Some(x) = v.get(*k) {
            let n = match x {
                Value::Number(n) => n.as_i64().unwrap_or(0),
                Value::String(s) => s.trim().parse::<i64>().unwrap_or(0),
                _ => 0,
            };
            if n > 0 {
                return n;
            }
        }
    }
    0
}

/// Thời lượng voice (giây): `params.duration` là milliseconds; trường ngoài cùng giữ tương thích giây/ms.
pub fn voice_duration(m: &api::Message) -> i64 {
    voice_duration_ms(m).saturating_add(999) / 1000
}

fn voice_duration_ms(m: &api::Message) -> i64 {
    let t = m.raw.trim_start();
    if t.starts_with('{') {
        if let Ok(v) = serde_json::from_str::<Value>(&m.raw) {
            let params = match v.get("params") {
                Some(Value::String(s)) => serde_json::from_str::<Value>(s).unwrap_or(Value::Null),
                Some(p @ Value::Object(_)) => p.clone(),
                _ => Value::Null,
            };
            let millis = as_i64(&params, &["duration", "length", "msgTime", "voiceDuration"]);
            if millis > 0 {
                return if millis > 600 {
                    millis
                } else {
                    millis.saturating_mul(1000)
                };
            }
            let top = as_i64(&v, &["duration", "length", "msgTime", "voiceDuration"]);
            if top > 0 {
                return if top > 600 {
                    top
                } else {
                    top.saturating_mul(1000)
                };
            }
        }
    }
    let att_sz = m.attachment.as_ref().map(|a| a.size).unwrap_or(0);
    if att_sz > 600 {
        att_sz
    } else {
        att_sz.max(0).saturating_mul(1000)
    }
}

pub fn mmss(secs: i64) -> String {
    let s = secs.max(0);
    format!("{}:{:02}", s / 60, s % 60)
}

/// Nhận diện sticker gửi dưới dạng GIF/ảnh (`chat.gif`/`chat.photo`) không có field `sticker`.
pub fn sticker_url_hint(att: &api::Attachment) -> Option<String> {
    if !matches!(att.kind.as_str(), "gif" | "image") {
        return None;
    }
    for cand in [&att.href, &att.url, &att.thumb] {
        let u = cand.trim();
        if u.is_empty() {
            continue;
        }
        let low = u.to_ascii_lowercase();
        if (low.contains("zadn.vn") || low.contains("zaloapp.com"))
            && (low.contains("emoticon") || low.contains("sticker"))
        {
            return Some(u.to_string());
        }
    }
    None
}

/// Tiến trình upload đang chạy trên `AppStore`.
pub fn active_upload(store: &AppStore) -> Option<(i64, i64)> {
    store
        .uploads
        .values()
        .find(|(_, tot)| *tot > 0)
        .copied()
}

/// Trích toạ độ `(lat, lon)` từ chuỗi `"10.77,106.70"` hoặc URL Google Maps.
pub fn parse_lat_lon(att: &api::Attachment) -> Option<(f64, f64)> {
    fn from_pair(s: &str) -> Option<(f64, f64)> {
        let mut parts = s.split(',');
        let lat: f64 = parts.next()?.trim().parse().ok()?;
        let lon: f64 = parts
            .next()?
            .trim()
            .split(|c: char| !c.is_ascii_digit() && c != '.' && c != '-' && c != '+')
            .next()?
            .parse()
            .ok()?;
        if (-85.0..=85.0).contains(&lat)
            && (-180.0..=180.0).contains(&lon)
            && (lat != 0.0 || lon != 0.0)
        {
            Some((lat, lon))
        } else {
            None
        }
    }
    for cand in [&att.href, &att.detail] {
        if let Some(pair) = from_pair(cand) {
            return Some(pair);
        }
    }
    for marker in ["q=", "query=", "ll=", "@"] {
        if let Some(pos) = att.url.find(marker) {
            let tail = &att.url[pos + marker.len()..];
            if let Some(pair) = from_pair(tail) {
                return Some(pair);
            }
        }
    }
    None
}

fn lat_lon_to_tile(lat: f64, lon: f64, z: u32) -> (i32, i32) {
    let n = (1u64 << z) as f64;
    let xf = (lon + 180.0) / 360.0 * n;
    let lat_rad = lat.to_radians();
    let yf = (1.0 - (lat_rad.tan() + 1.0 / lat_rad.cos()).ln() / std::f64::consts::PI) / 2.0 * n;
    (xf.floor() as i32, yf.floor() as i32)
}

#[derive(Clone, Debug, PartialEq)]
pub struct BankCardInfo {
    pub bin: String,
    pub short_name: String,
    pub bank_name: String,
    pub account_no: String,
    pub holder: String,
}

impl BankCardInfo {
    /// Sinh mã QR chuyển khoản (chuẩn EMVCo NAPAS 247, gắn logo Zalux ở tâm) 100% OFFLINE
    /// thành `data:image/png;base64,...` (không gửi số tài khoản hay tên chủ thẻ ra máy chủ ngoài).
    pub fn bank_qr_url(&self) -> String {
        if self.bin.is_empty() || self.account_no.is_empty() {
            return String::new();
        }
        crate::app::bank_qr::bank_qr_png_data_uri(&self.bin, &self.account_no)
    }
}

const VN_BANKS: &[(&str, &str, &str, &[&str])] = &[
    ("970436", "VCB", "Vietcombank", &["vcb", "vietcombank"]),
    ("970407", "TCB", "Techcombank", &["tcb", "techcombank"]),
    ("970416", "ACB", "Ngân hàng ACB", &["acb"]),
    ("970422", "MB", "MB Bank", &["mb", "mbbank", "mb bank"]),
    ("970418", "BIDV", "BIDV", &["bidv"]),
    ("970415", "VTB", "VietinBank", &["vtb", "vietinbank", "vietin"]),
    ("970432", "VPB", "VPBank", &["vpb", "vpbank"]),
    ("970423", "TPB", "TPBank", &["tpb", "tpbank"]),
    ("970403", "STB", "Sacombank", &["stb", "sacombank"]),
    ("970437", "HDB", "HDBank", &["hdb", "hdbank"]),
    ("970441", "VIB", "VIB", &["vib"]),
    ("970443", "SHB", "SHB", &["shb"]),
    ("970448", "OCB", "OCB", &["ocb"]),
    ("970426", "MSB", "MSB", &["msb", "maritimebank"]),
    ("970440", "SEAB", "SeABank", &["seab", "seabank"]),
    ("970405", "AGR", "Agribank", &["agr", "agribank"]),
    ("970429", "SCB", "SCB", &["scb"]),
    ("970431", "EIB", "Eximbank", &["eib", "eximbank"]),
    ("970449", "LPB", "LPBank", &["lpb", "lpbank", "lienvietpostbank"]),
    ("970428", "NAB", "Nam A Bank", &["nab", "namabank"]),
    ("970425", "ABB", "ABBank", &["abb", "abbank"]),
    ("970409", "BAB", "Bac A Bank", &["bab", "bacabank"]),
    ("970406", "DAB", "DongA Bank", &["dab", "dongabank"]),
    ("970438", "BVB", "BaoViet Bank", &["bvb", "baovietbank"]),
    ("970414", "OJB", "OceanBank", &["oceanbank"]),
    ("970419", "NCB", "NCB", &["ncb"]),
    ("970446", "COOP", "Co-opBank", &["coopbank"]),
    ("546034", "CAKE", "CAKE by VPBank", &["cake"]),
    ("546035", "UBANK", "Ubank by VPBank", &["ubank"]),
    ("963388", "TIMO", "Timo Digital Bank", &["timo"]),
];

fn lookup_bank_by_bin(bin: &str) -> Option<(&'static str, &'static str)> {
    let b = bin.trim();
    VN_BANKS
        .iter()
        .find(|&&(code, _, _, _)| code == b)
        .map(|&(_, short, full, _)| (short, full))
}

fn decode_basic_html_entities(s: &str) -> String {
    s.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&nbsp;", " ")
        .trim()
        .to_string()
}

/// Giải mã HTML template `zinstant.bankcard` thành [`BankCardInfo`].
pub fn parse_bankcard_html(html: &str) -> Option<BankCardInfo> {
    let extract_by_marker = |needle: &str| -> String {
        let Some(pos) = html.find(needle) else {
            return String::new();
        };
        let after = &html[pos + needle.len()..];
        let Some(gt) = after.find('>') else {
            return String::new();
        };
        let rest = &after[gt + 1..];
        let end = rest.find('<').unwrap_or(rest.len());
        decode_basic_html_entities(&rest[..end])
    };
    let bin = extract_by_marker("id=\"bank_bin\"");
    let number = extract_by_marker("number_text");
    let mut name = extract_by_marker("bank_info");
    if name.is_empty() {
        name = extract_by_marker("normal_text");
    }
    let mut holder = extract_by_marker("account_name");
    if holder.is_empty() {
        holder = extract_by_marker("owner_name");
    }
    if holder.is_empty() {
        holder = extract_by_marker("holder_name");
    }
    if !bin.is_empty() || !number.is_empty() {
        let (short, fallback_name) =
            lookup_bank_by_bin(&bin).unwrap_or(("BANK", tr("Ngân hàng", "Bank")));
        let bank_name = if name.is_empty() {
            fallback_name.to_string()
        } else {
            name
        };
        return Some(BankCardInfo {
            bin,
            short_name: short.to_string(),
            bank_name,
            account_no: number,
            holder,
        });
    }
    // Fallback cuối: nếu template đổi tên class, trích text trần để nhận diện cú pháp ngân hàng.
    let mut plain = String::with_capacity(html.len().min(512));
    let mut in_tag = false;
    for ch in html.chars() {
        match ch {
            '<' => {
                in_tag = true;
                plain.push('\n');
            }
            '>' => in_tag = false,
            _ if !in_tag => plain.push(ch),
            _ => {}
        }
        if plain.len() >= 512 {
            break;
        }
    }
    parse_bank_syntax(&decode_basic_html_entities(&plain))
}

#[derive(Clone)]
enum BankCardLoad {
    Loading,
    Ready(BankCardInfo),
    Failed,
}

fn resolve_bankcard_for_store(
    store: &Entity<AppStore>,
    data_url: &str,
    cx: &mut App,
) -> BankCardLoad {
    let url = data_url.trim();
    if url.is_empty() {
        return BankCardLoad::Failed;
    }
    let (logged_in, sess_gen) = {
        let s = store.read(cx);
        (s.logged_in, s.session_gen)
    };
    if !logged_in {
        return BankCardLoad::Failed;
    }
    if let Ok(cache) = bankcard_cache().read() {
        if let Some(entry) = cache.get(url) {
            return match entry {
                Some(info) => BankCardLoad::Ready(info.clone()),
                None => BankCardLoad::Failed,
            };
        }
    }
    let should_spawn = bankcard_inflight()
        .write()
        .map(|mut set| set.insert(url.to_string()))
        .unwrap_or(false);
    if should_spawn {
        let url_bg = url.to_string();
        let url_key = url.to_string();
        let weak = store.downgrade();
        cx.spawn(async move |cx: &mut AsyncApp| {
            let parsed = spawn_bg(async move {
                let html =
                    zalo_app::rich::fetch_zinstant_payload(&url_bg, &api::rich_cache_dir())
                        .await
                        .ok()?;
                parse_bankcard_html(&html)
            })
            .await
            .ok()
            .flatten();
            let _ = weak.update(cx, |s, cx| {
                if s.session_gen == sess_gen && s.logged_in {
                    if let Ok(mut cache) = bankcard_cache().write() {
                        if cache.len() >= MAX_BANKCARD_CACHE_ENTRIES && !cache.contains_key(&url_key)
                        {
                            if let Some(evict_k) = cache.keys().next().cloned() {
                                cache.remove(&evict_k);
                            }
                        }
                        cache.insert(url_key.clone(), parsed);
                    }
                    if let Ok(mut set) = bankcard_inflight().write() {
                        set.remove(&url_key);
                    }
                    cx.notify();
                }
            });
        })
        .detach();
    }
    BankCardLoad::Loading
}

/// Nhận diện cú pháp tài khoản ngân hàng Việt Nam trong tin text.
pub fn parse_bank_syntax(text: &str) -> Option<BankCardInfo> {
    let trimmed = text.trim();
    if trimmed.is_empty()
        || trimmed.len() > 260
        || trimmed.contains("http://")
        || trimmed.contains("https://")
    {
        return None;
    }
    let mut found_bank: Option<(&'static str, &'static str, &'static str)> = None;
    let mut found_acc: Option<String> = None;
    let mut holder_lines: Vec<String> = Vec::new();

    for (line_idx, raw_line) in trimmed.lines().enumerate() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let mut line_had = false;
        let low_line = line.to_ascii_lowercase();
        if found_bank.is_none() {
            for &(bin, short, full, aliases) in VN_BANKS {
                let matched = aliases.iter().any(|al| {
                    low_line
                        .split(|c: char| !c.is_ascii_alphanumeric())
                        .any(|tok| tok == *al)
                        || (al.contains(' ') && low_line.contains(al))
                });
                if matched {
                    found_bank = Some((bin, short, full));
                    line_had = true;
                    break;
                }
            }
        }
        if found_acc.is_none() {
            for tok in line.split(|c: char| !(c.is_ascii_digit() || c == '.' || c == '-')) {
                let digits: String = tok.chars().filter(|c| c.is_ascii_digit()).collect();
                if (5..=20).contains(&digits.len()) && !tok.contains(':') {
                    found_acc = Some(digits);
                    line_had = true;
                    break;
                }
            }
        }
        if !line_had && line_idx > 0 && holder_lines.is_empty() {
            let clean = line
                .trim_start_matches(|c: char| matches!(c, '-' | ':' | '•' | ' '))
                .trim();
            if (3..=56).contains(&clean.len())
                && clean.chars().all(|c| c.is_alphabetic() || c.is_whitespace())
            {
                holder_lines.push(clean.to_string());
            }
        }
    }

    let (bin, short, full) = found_bank?;
    let acc = found_acc?;
    Some(BankCardInfo {
        bin: bin.to_string(),
        short_name: short.to_string(),
        bank_name: full.to_string(),
        account_no: acc,
        holder: holder_lines.into_iter().next().unwrap_or_default(),
    })
}

/// Nhận diện tin nhắn chữ kèm Style / Typo của Zalo (`propertyExt.ext.decorInfo`).
pub fn decor_class_of(raw: &str) -> Option<&'static str> {
    let t = raw.trim_start();
    if !t.starts_with('{') || !t.contains("decorInfo") {
        return None;
    }
    let v = serde_json::from_str::<Value>(t).ok()?;
    let ext_str = v.pointer("/propertyExt/ext").and_then(Value::as_str)?;
    let ext = serde_json::from_str::<Value>(ext_str).ok()?;
    let decor = ext.get("decorInfo")?;
    let dtype = decor.get("decorType").and_then(Value::as_i64).unwrap_or(0);
    let typo_id = decor.get("typoId").and_then(Value::as_i64).unwrap_or(0);
    if dtype <= 0 && typo_id <= 0 {
        return None;
    }
    let variant = ((typo_id.unsigned_abs() + dtype.unsigned_abs()) % 5) as usize;
    Some(match variant {
        0 => "msg-decor deco-0",
        1 => "msg-decor deco-1",
        2 => "msg-decor deco-2",
        3 => "msg-decor deco-3",
        _ => "msg-decor deco-4",
    })
}

fn decor_accent_color(cls: &str) -> Hsla {
    if cls.ends_with("deco-0") {
        hex(0xec4899)
    } else if cls.ends_with("deco-1") {
        hex(0x10b981)
    } else if cls.ends_with("deco-2") {
        hex(0xf59e0b)
    } else if cls.ends_with("deco-3") {
        hex(0x8b5cf6)
    } else {
        hex(0x38bdf8)
    }
}

/// Nền gradient kiểu chữ (`decorInfo` / Typo Zalo) khớp `.msg-decor.deco-0..4` trên `main`.
fn decor_bubble_background(cls: &str, is_dark: bool) -> Background {
    let alpha = if is_dark { 0.28 } else { 0.16 };
    let (c1, c2) = if cls.ends_with("deco-0") {
        (hexa(0xff729f, alpha), hexa(0x7289ff, alpha))
    } else if cls.ends_with("deco-1") {
        (hexa(0x2ecc71, alpha), hexa(0x22a6f2, alpha))
    } else if cls.ends_with("deco-2") {
        (hexa(0xffb347, alpha), hexa(0xff6384, alpha))
    } else if cls.ends_with("deco-3") {
        (hexa(0xa46cff, alpha), hexa(0x409eff, alpha))
    } else {
        (hexa(0x38bdf8, alpha), hexa(0x6366f1, alpha))
    };
    linear_gradient(135.0, linear_color_stop(c1, 0.0), linear_color_stop(c2, 1.0))
}

fn urlencoding(s: &str) -> String {
    let mut out = String::new();
    for b in s.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' => {
                out.push(*b as char);
            }
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Phân tích bình chọn nhóm từ `m.raw`.
pub fn poll_of(m: &api::Message) -> Option<api::PollInfo> {
    let is_poll_kind = m.kind.to_lowercase().contains("poll");
    let t = m.raw.trim_start();
    if !t.starts_with('{') {
        return None;
    }
    let v = serde_json::from_str::<Value>(&m.raw).ok()?;
    let looks_poll = is_poll_kind
        || v.get("poll_detail").is_some()
        || v.get("pollDetail").is_some()
        || v.get("poll_id").is_some()
        || v.get("pollId").is_some();
    if !looks_poll {
        return None;
    }
    api::parse_poll_value(&v)
}

fn poll_creator_of(raw: &str) -> String {
    let t = raw.trim_start();
    let Ok(v) = serde_json::from_str::<Value>(t) else {
        return String::new();
    };
    let params = v.get("params").cloned().unwrap_or_default();
    let inner = if params.is_object() {
        params
    } else if let Some(s) = params.as_str() {
        serde_json::from_str::<Value>(s).unwrap_or_default()
    } else {
        return String::new();
    };
    inner
        .get("dName")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string()
}

pub fn sender_avatar_src(
    sender: &str,
    is_group: bool,
    thread_avatar: &str,
    thread_name: &str,
    members: &[api::GroupMember],
) -> (String, String, String) {
    if is_group {
        let name = sender.trim();
        if let Some(mm) = members
            .iter()
            .find(|mm| !name.is_empty() && mm.name.eq_ignore_ascii_case(name) && !mm.avatar.is_empty())
        {
            return (mm.avatar.clone(), name.to_string(), initials(name));
        }
        (String::new(), name.to_string(), initials(name))
    } else {
        let name = if sender.trim().is_empty() {
            thread_name.trim()
        } else {
            sender.trim()
        };
        (thread_avatar.to_string(), name.to_string(), initials(name))
    }
}

/// Tra cứu avatar & tên người gửi tin nhắn nhóm bằng `GroupMemberIndex` `O(1)` trước
/// (`group_member_index.resolve` → `cached_user_mini` → `friends` → `threads`),
/// đảm bảo hiển thị ổn định ở 120Hz không cần clone `Vec<GroupMember>`.
fn sender_avatar_for_msg(
    store: &AppStore,
    msg: &api::Message,
    is_group: bool,
    thread_avatar: &str,
    thread_name: &str,
    member_index: &api::GroupMemberIndex,
) -> (String, String, String) {
    if !is_group {
        return sender_avatar_src(&msg.sender, false, thread_avatar, thread_name, &[]);
    }
    let uid = msg.sender_uid.trim();
    let valid_uid = !uid.is_empty() && uid != "0";
    let mut name = msg.sender.trim().to_string();
    let mut avatar = String::new();

    let mut global = "";
    let mut eff_uid = if valid_uid { uid } else { "" };
    if let Some(mm) = member_index.resolve(uid, &name) {
        global = mm.global.as_str();
        if eff_uid.is_empty() && !mm.uid.trim().is_empty() && mm.uid.trim() != "0" {
            eff_uid = mm.uid.trim();
        }
        if !mm.avatar.trim().is_empty() && !mm.avatar.ends_with("/default") {
            avatar = mm.avatar.trim().to_string();
        }
        if (name.is_empty() || (valid_uid && api::looks_unresolved_uid_name(&name, uid)))
            && !mm.name.trim().is_empty()
        {
            name = mm.name.trim().to_string();
        }
    }

    if valid_uid {
        if avatar.is_empty() || name.is_empty() || api::looks_unresolved_uid_name(&name, uid) {
            if let Some(u) = api::cached_user_mini(uid) {
                if avatar.is_empty() && !u.avatar.trim().is_empty() && !u.avatar.ends_with("/default")
                {
                    avatar = u.avatar.trim().to_string();
                }
                if (name.is_empty() || api::looks_unresolved_uid_name(&name, uid))
                    && !u.name.trim().is_empty()
                {
                    name = u.name.trim().to_string();
                }
            }
        }
        if avatar.is_empty() || name.is_empty() {
            if let Some(f) = store.friends.iter().find(|f| f.uid == uid) {
                if avatar.is_empty() && !f.avatar.trim().is_empty() && !f.avatar.ends_with("/default")
                {
                    avatar = f.avatar.trim().to_string();
                }
                if name.is_empty() && !f.name.trim().is_empty() {
                    name = f.name.trim().to_string();
                }
            }
        }
        if avatar.is_empty() || name.is_empty() {
            if let Some(th) = store.threads.iter().find(|t| !t.group && t.id == uid) {
                if avatar.is_empty() && !th.avatar.trim().is_empty() && !th.avatar.ends_with("/default")
                {
                    avatar = th.avatar.trim().to_string();
                }
                if name.is_empty() && !th.name.trim().is_empty() {
                    name = th.name.trim().to_string();
                }
            }
        }
    }
    // Alias thắng tên gốc (chỉ hiển thị, tra cứu O(1) từ AppStore.user_aliases).
    if let Some(al) = store.alias_of(eff_uid, global) {
        name = al.to_string();
    }
    let ini = initials(&name);
    (avatar, name, ini)
}

#[allow(clippy::too_many_arguments)]
fn resolve_sender_person_for_card(
    store: &AppStore,
    msg: &api::Message,
    is_group: bool,
    resolved_name: &str,
    resolved_avatar: &str,
    thread_avatar: &str,
    group_creator_id: &str,
    member_index: &api::GroupMemberIndex,
) -> Option<api::GroupMember> {
    if is_group {
        let suid = msg.sender_uid.trim();
        member_index
            .resolve(suid, resolved_name)
            .cloned()
            .or_else(|| {
                (!suid.is_empty() && suid != "0").then(|| {
                    let (m_name, m_av) = if let Some(u) = api::cached_user_mini(suid) {
                        (
                            if !resolved_name.trim().is_empty()
                                && !api::looks_unresolved_uid_name(resolved_name, suid)
                            {
                                resolved_name.to_string()
                            } else {
                                u.name
                            },
                            if !resolved_avatar.is_empty() {
                                resolved_avatar.to_string()
                            } else {
                                u.avatar
                            },
                        )
                    } else {
                        (resolved_name.to_string(), resolved_avatar.to_string())
                    };
                    api::GroupMember {
                        uid: suid.to_string(),
                        name: m_name,
                        avatar: m_av,
                        admin: !group_creator_id.is_empty() && suid == group_creator_id,
                        ..Default::default()
                    }
                })
            })
    } else {
        store.active.clone().map(|tid| api::GroupMember {
            uid: tid,
            name: resolved_name.to_string(),
            avatar: thread_avatar.to_string(),
            ..Default::default()
        })
    }
}

/// Trích nội dung gốc đã lưu cục bộ trước khi tin nhắn bị thu hồi (`chat.undo`).
pub fn recalled_orig_text(m: &api::Message) -> Option<String> {
    if m.raw.trim().is_empty() {
        return None;
    }
    let v: Value = serde_json::from_str(&m.raw).ok()?;
    let orig_text = v
        .get("orig_text")
        .and_then(|x| x.as_str())
        .map(str::trim)
        .unwrap_or("");
    if !orig_text.is_empty() && orig_text != "Tin nhắn đã được thu hồi" {
        return Some(orig_text.to_string());
    }
    if let Some(direct_txt) = v
        .get("text")
        .and_then(|x| x.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "Tin nhắn đã được thu hồi")
    {
        return Some(direct_txt.to_string());
    }
    if let Some(direct_title) = v
        .get("title")
        .and_then(|x| x.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(direct_title.to_string());
    }
    let orig_type = v.get("orig_type").and_then(|x| x.as_str()).unwrap_or("");
    let orig_content = v.get("orig_content").and_then(|x| x.as_str()).unwrap_or("");
    if !orig_content.trim().is_empty() {
        if let Ok(cv) = serde_json::from_str::<Value>(orig_content) {
            if let Some(t) = cv
                .get("title")
                .and_then(|x| x.as_str())
                .filter(|s| !s.trim().is_empty())
            {
                return Some(t.trim().to_string());
            }
            if let Some(d) = cv
                .get("description")
                .and_then(|x| x.as_str())
                .filter(|s| !s.trim().is_empty())
            {
                return Some(d.trim().to_string());
            }
        }
    }
    match orig_type {
        "chat.photo" => Some(tr("[Ảnh đã thu hồi]", "[Recalled photo]").to_string()),
        "chat.video.msg" => Some(tr("[Video đã thu hồi]", "[Recalled video]").to_string()),
        "chat.voice" => Some(tr("[Tin nhắn thoại đã thu hồi]", "[Recalled voice message]").to_string()),
        "chat.sticker" => Some(tr("[Sticker đã thu hồi]", "[Recalled sticker]").to_string()),
        "share.file" | "chat.file" => Some(tr("[Tệp đính kèm đã thu hồi]", "[Recalled attachment]").to_string()),
        _ => None,
    }
}

/// Trích ảnh/video gốc `(media_url, thumb_url, is_video)` từ `orig_content` của tin nhắn đã thu hồi
/// để hiển thị trực tiếp ảnh gốc (và bấm phóng to Lightbox) khi người dùng bấm "Xem gốc".
pub fn recalled_orig_media(m: &api::Message) -> Option<(String, String, bool)> {
    if let Some(att) = m.attachment.as_ref() {
        if matches!(att.kind.as_str(), "image" | "gif" | "video") {
            let url = att.url.trim();
            let thumb = att.thumb.trim();
            let best_url = if !url.is_empty() { url } else { thumb };
            let best_thumb = if !thumb.is_empty() { thumb } else { url };
            if !best_url.is_empty() {
                return Some((
                    best_url.to_string(),
                    best_thumb.to_string(),
                    att.kind == "video",
                ));
            }
        }
    }
    if m.raw.trim().is_empty() {
        return None;
    }
    let v: Value = serde_json::from_str(&m.raw).ok()?;
    let orig_type = v
        .get("orig_type")
        .and_then(|x| x.as_str())
        .map(str::trim)
        .unwrap_or("");
    if !orig_type.is_empty()
        && !matches!(orig_type, "chat.photo" | "chat.gif" | "chat.video.msg")
    {
        return None;
    }
    let extract = |cv: &Value| -> Option<(String, String, bool)> {
        let href = cv.get("href").and_then(|x| x.as_str()).map(str::trim).unwrap_or("");
        let thumb = cv.get("thumb").and_then(|x| x.as_str()).map(str::trim).unwrap_or("");
        if href.is_empty() && thumb.is_empty() {
            return None;
        }
        let low_href = href.to_ascii_lowercase();
        if low_href.contains("dlfl.vn") || low_href.contains("file-stal") {
            return None;
        }
        let href_is_zalo_media = !href.is_empty() && is_zalo_internal_media_url(href);
        let thumb_is_zalo_media = !thumb.is_empty() && is_zalo_internal_media_url(thumb);
        let is_video = orig_type == "chat.video.msg"
            || (orig_type.is_empty()
                && href_is_zalo_media
                && (low_href.contains(".mp4") || low_href.contains("video-stal")));
        let is_photo = matches!(orig_type, "chat.photo" | "chat.gif")
            || (orig_type.is_empty() && !is_video && (href_is_zalo_media || thumb_is_zalo_media));
        if !is_video && !is_photo {
            return None;
        }
        let hd = cv
            .get("params")
            .and_then(|p| p.as_str())
            .and_then(|s| serde_json::from_str::<Value>(s).ok())
            .and_then(|pv| {
                ["hd", "hdUrl", "oriUrl", "rawUrl"]
                    .iter()
                    .find_map(|k| {
                        pv.get(*k)
                            .and_then(|x| x.as_str())
                            .map(str::trim)
                            .filter(|u| !u.is_empty())
                            .map(str::to_string)
                    })
            })
            .unwrap_or_default();
        let media_url = if !is_video && !hd.is_empty() {
            hd
        } else if !href.is_empty() {
            href.to_string()
        } else {
            thumb.to_string()
        };
        let media_thumb = if !thumb.is_empty() {
            thumb.to_string()
        } else {
            media_url.clone()
        };
        Some((media_url, media_thumb, is_video))
    };

    if let Some(orig_content) = v.get("orig_content").and_then(|x| x.as_str()) {
        if let Ok(ocv) = serde_json::from_str::<Value>(orig_content) {
            if let Some(hit) = extract(&ocv) {
                return Some(hit);
            }
        }
    }
    extract(&v)
}

/// Phân tích thẻ nhắc hẹn (`chat.ecard` / `chat.webcontent` template 11366/10709).
pub fn reminder_of(m: &api::Message, lang: Lang) -> Option<ReminderDetailState> {
    let raw = m.raw.trim();
    let v = serde_json::from_str::<Value>(raw).ok();
    let title_raw = v
        .as_ref()
        .and_then(|o| o.get("title").and_then(|x| x.as_str()))
        .unwrap_or("");
    let desc_raw = v
        .as_ref()
        .and_then(|o| o.get("description").and_then(|x| x.as_str()))
        .unwrap_or("");
    let href_raw = v
        .as_ref()
        .and_then(|o| o.get("href").and_then(|x| x.as_str()))
        .unwrap_or("");
    let is_rem_ecard = m.kind == "chat.ecard"
        && (href_raw.contains("reminder")
            || title_raw.contains('⏰')
            || title_raw.to_lowercase().contains("nhắc hẹn")
            || m.text.to_lowercase().contains("nhắc hẹn"));
    let is_rem_webcontent = m.kind == "chat.webcontent"
        && (raw.contains("templateId=11366") || raw.contains("templateId=10709"));
    if !is_rem_ecard && !is_rem_webcontent {
        return None;
    }

    if is_rem_webcontent {
        let params = v
            .as_ref()
            .and_then(|o| o.get("params"))
            .and_then(|p| match p {
                Value::String(s) => serde_json::from_str::<Value>(s).ok(),
                other => Some(other.clone()),
            })
            .unwrap_or(Value::Null);
        let hls = params
            .pointer("/customMsg/highLightsV2")
            .and_then(|x| x.as_array())
            .cloned()
            .unwrap_or_default();
        let is_new = raw.contains("templateId=11366");
        let creator_hl = if is_new {
            hls.first()
                .and_then(|h| h.get("dpn").and_then(|x| x.as_str()))
                .unwrap_or("")
                .trim()
                .to_string()
        } else {
            String::new()
        };
        let title_from_hl = hls
            .iter()
            .find(|h| {
                let uid = h.get("uid").and_then(|x| x.as_i64()).unwrap_or(-1);
                let ty = h.get("type").and_then(|x| x.as_i64()).unwrap_or(-1);
                uid == 0 && ty == 0
            })
            .and_then(|h| h.get("dpn").and_then(|x| x.as_str()))
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let text_trim = m.text.trim();
        let (title, due_text) = if let Some(t_hl) = title_from_hl {
            let due = text_trim
                .split_once('–')
                .or_else(|| text_trim.split_once(" - "))
                .map(|(_, d)| d.trim().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| fmt_time(m.ts));
            (t_hl, due)
        } else if let Some((l, r)) = text_trim.split_once('–') {
            (
                l.trim()
                    .trim_start_matches("Nhắc hẹn:")
                    .trim()
                    .to_string(),
                r.trim().to_string(),
            )
        } else {
            (text_trim.to_string(), fmt_time(m.ts))
        };
        let repeat_label = if is_new && !creator_hl.is_empty() {
            if lang.is_en() {
                format!("{creator_hl} created a reminder")
            } else {
                format!("{creator_hl} đã tạo nhắc hẹn")
            }
        } else {
            t(lang, "Nhắc hẹn", "Reminder").to_string()
        };
        let creator = if !creator_hl.is_empty() {
            creator_hl
        } else if m.mine {
            t(lang, "Bạn", "You").to_string()
        } else if !m.sender.trim().is_empty() {
            m.sender.trim().to_string()
        } else {
            t(lang, "Thành viên", "Member").to_string()
        };
        return Some(ReminderDetailState {
            id: m.id.clone(),
            title,
            creator,
            created_ts: m.ts,
            due_text,
            due_ts: m.ts,
            repeat_label,
        });
    }

    let clean_title = title_raw
        .trim()
        .trim_start_matches('⏰')
        .trim()
        .to_string();
    let title = if !clean_title.is_empty() {
        clean_title
    } else {
        m.text.trim().to_string()
    };
    let due_text = if !desc_raw.trim().is_empty() {
        desc_raw.trim().to_string()
    } else if m.text.trim() != title {
        m.text.trim().to_string()
    } else {
        fmt_time(m.ts)
    };
    let repeat_label = v
        .as_ref()
        .and_then(|o| o.get("repeat"))
        .and_then(|x| x.as_i64())
        .map(|r| match r {
            1 => t(lang, "Nhắc theo ngày", "Daily"),
            2 => t(lang, "Nhắc theo tuần", "Weekly"),
            3 => t(lang, "Nhắc theo tháng", "Monthly"),
            _ => t(lang, "Không lặp lại", "Does not repeat"),
        })
        .unwrap_or(t(lang, "Không lặp lại", "Does not repeat"))
        .to_string();
    let creator = if m.mine {
        t(lang, "Bạn", "You").to_string()
    } else if !m.sender.trim().is_empty() {
        m.sender.trim().to_string()
    } else {
        t(lang, "Thành viên", "Member").to_string()
    };
    Some(ReminderDetailState {
        id: m.id.clone(),
        title,
        creator,
        created_ts: m.ts,
        due_text,
        due_ts: m.ts,
        repeat_label,
    })
}

fn kind_fallback_text(kind: &str) -> String {
    match kind {
        "chat.ecard" => tr("Lời chào", "Greeting").to_string(),
        "chat.webcontent" | "chat.webcontent.v2" | "webchat" => {
            tr("Thẻ nội dung", "Content card").to_string()
        }
        "chat.list.action" | "msginfo.actionlist" => {
            tr("Cập nhật hội thoại", "Conversation update").to_string()
        }
        other => format!("[{other}]"),
    }
}

fn parse_hex_color(s: &str) -> Option<Hsla> {
    let raw = s.trim().trim_start_matches('#');
    if raw.len() == 6 {
        let v = u32::from_str_radix(raw, 16).ok()?;
        Some(hex(v))
    } else {
        None
    }
}

/// Rút màu hex đầu tiên từ chuỗi màu / CSS gradient an toàn của ZStyle.
fn extract_card_bg_color(bg: &str) -> Option<Hsla> {
    if let Some(c) = parse_hex_color(bg) {
        return Some(c);
    }
    let bytes = bg.as_bytes();
    for i in 0..bytes.len() {
        if bytes[i] == b'#' && i + 7 <= bytes.len() {
            if let Some(c) = parse_hex_color(&bg[i..i + 7]) {
                return Some(c);
            }
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Entry point chính: render_message_row
// ---------------------------------------------------------------------------

/// Ước lượng chiều rộng thực tế của khung chat hiện tại (trừ Rail 64px, Sidebar/Info khi không overlay)
/// để mọi bong bóng tin nhắn, ảnh, album, quote luôn co gọn thông minh như Zalo mobile khi kéo hẹp cửa sổ.
fn chat_pane_width(store: &Entity<AppStore>, window: &Window, cx: &App) -> f32 {
    let vp_w = logical(window.viewport_size().width);
    let s = store.read(cx);
    let vw = if vp_w > 100.0 {
        vp_w
    } else {
        s.viewport.0 as f32
    };
    let rail_w = 64.0f32;
    let side_w = if vw < 900.0 {
        0.0
    } else if vw < 1060.0 {
        286.0
    } else {
        320.0
    };
    let info_w = if s.show_info && s.rail_tab != 1 && s.active.is_some() && vw >= 1160.0 {
        300.0
    } else {
        0.0
    };
    (vw - rail_w - side_w - info_w).max(260.0)
}

/// Độ rộng tối đa của 1 bong bóng theo chiều rộng khung chat & hướng gửi/nhận:
/// Luôn chừa đủ khoảng sát cạnh bong bóng cho thanh hành động nhanh (`[↩ ↪ ☺ ⋯]`)
/// để nút thao tác luôn gắn liền ngay cạnh trái (tin gửi) hoặc cạnh phải (tin đến) ở mọi kích thước.
fn responsive_bubble_max_w(chat_w: f32, mine: bool) -> f32 {
    if chat_w < 560.0 {
        let reserve = if mine { 128.0 } else { 166.0 };
        (chat_w - reserve).clamp(168.0, 540.0)
    } else if chat_w < 740.0 {
        let reserve = if mine { 156.0 } else { 194.0 };
        (chat_w - reserve).clamp(220.0, 540.0)
    } else {
        540.0
    }
}

thread_local! {
    /// Mép trên (tọa độ Y cửa sổ) của khung Composer để không vẽ đè nút thả cảm xúc `rx-defer`
    /// lên trên chatbox khi bong bóng tin nhắn bị cuộn chìm một phần phía sau chatbox.
    static CHAT_COMPOSER_TOP_Y: std::cell::Cell<f32> = const { std::cell::Cell::new(f32::INFINITY) };
    /// Ghi nhớ nhanh xem bong bóng đang hover có bị đáy che bởi Composer hay không.
    static HOVER_RX_CLIPPED: std::cell::Cell<Option<(usize, bool)>> = const { std::cell::Cell::new(None) };
}

pub fn set_chat_composer_top_y(y: f32) {
    CHAT_COMPOSER_TOP_Y.with(|c| c.set(y));
}

/// Xoá ngay trạng thái hover tin nhắn (gọi khi người dùng cuộn danh sách hoặc rê chuột vào Composer).
pub fn clear_msg_hover(store: &Entity<AppStore>, cx: &mut App) {
    HOVER_RX_CLIPPED.with(|c| c.set(None));
    store.update(cx, |s, cx| {
        s.hovered_msg_gen = s.hovered_msg_gen.wrapping_add(1);
        if s.hovered_msg_idx.take().is_some() {
            cx.notify();
        }
    });
}

/// Cập nhật trạng thái hover của hàng tin nhắn kèm độ trễ thoát 180ms để khi di chuột từ
/// bong bóng sang thanh hành động nhanh hoặc nút thả tim góc dưới không bao giờ bị tắt đột ngột.
fn set_msg_hover(store: &Entity<AppStore>, msg_idx: usize, hovered: bool, cx: &mut App) {
    if hovered {
        let need_notify = store.update(cx, |s, cx| {
            if s.lightbox.is_some() || s.settings_open || s.sticker_open {
                if s.hovered_msg_idx.take().is_some() {
                    cx.notify();
                }
                return false;
            }
            s.hovered_msg_gen = s.hovered_msg_gen.wrapping_add(1);
            if s.hovered_msg_idx != Some(msg_idx) {
                HOVER_RX_CLIPPED.with(|c| c.set(None));
                s.hovered_msg_idx = Some(msg_idx);
                cx.notify();
                true
            } else {
                false
            }
        });
        let _ = need_notify;
    } else {
        let gen = store.update(cx, |s, _| {
            s.hovered_msg_gen = s.hovered_msg_gen.wrapping_add(1);
            s.hovered_msg_gen
        });
        let st = store.clone();
        cx.spawn(async move |cx: &mut gpui::AsyncApp| {
            cx.background_executor()
                .timer(Duration::from_millis(180))
                .await;
            let _ = st.update(cx, |s, cx| {
                if s.hovered_msg_gen == gen && s.hovered_msg_idx == Some(msg_idx) {
                    HOVER_RX_CLIPPED.with(|c| c.set(None));
                    s.hovered_msg_idx = None;
                    cx.notify();
                }
            });
        })
        .detach();
    }
}

/// Dựng 1 hàng trong khung tin nhắn từ `crate::ui::rows::Row`.
pub fn render_message_row(
    store: &Entity<AppStore>,
    row: &Row,
    is_group: bool,
    pal: Palette,
    window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    let lang = store.read(cx).lang();
    let wallpaper = super::wallpaper::visible(store.read(cx));
    match row {
        Row::Day { ts } => {
            let label = fmt_day_sep(*ts, lang);
            div()
                .w_full()
                .py(px(10.0))
                .flex()
                .items_center()
                .justify_center()
                .child(
                    div()
                        .px(px(12.0))
                        .py(px(3.5))
                        .rounded_full()
                        .bg(if pal.is_oled {
                            pal.surface2
                        } else if pal.is_dark {
                            hexa(0x161d2b, 0.90)
                        } else {
                            hexa(0x0f172a, 0.08)
                        })
                        .border_1()
                        .border_color(pal.border)
                        .text_size(px(11.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(pal.muted)
                        .when(wallpaper, |d| d.bg(pal.surface).text_color(pal.text2))
                        .child(label),
                )
                .into_any_element()
        }
        Row::Time { ts } => {
            let label = fmt_time(*ts);
            div()
                .w_full()
                .py(px(6.0))
                .flex()
                .items_center()
                .justify_center()
                .child(
                    div()
                        .text_size(px(11.0))
                        .text_color(pal.faint)
                        .when(wallpaper, |d| {
                            d.px(px(8.0)).rounded_full().bg(pal.surface).text_color(pal.text2)
                        })
                        .child(label),
                )
                .into_any_element()
        }
        Row::Msg {
            idx,
            run,
            mine,
            system: is_sys,
            show_avatar,
            show_sender,
            first_of_group,
            last_of_group,
        } => {
            let (
                msg_opt,
                select_mode,
                is_selected,
                flash_ts,
                thread_av,
                thread_name,
                member_index,
                group_creator_id,
                sign_admin_msg,
                reveal_hidden_msgs,
            ) = {
                let s = store.read(cx);
                let th = s.active_thread();
                (
                    s.messages.get(*idx).cloned(),
                    s.select_mode,
                    s.selected_msgs.contains(idx),
                    s.flash_ts,
                    th.map(|t| t.avatar.clone()).unwrap_or_default(),
                    th.map(|t| t.name.clone()).unwrap_or_default(),
                    Arc::clone(&s.group_member_index),
                    s.group_info.creator_id.clone(),
                    s.group_info.settings.sign_admin_msg,
                    s.reveal_hidden_msgs,
                )
            };
            let Some(msg) = msg_opt else {
                return div().into_any_element();
            };

            let font_px = 14.0_f32;
            let chat_w = chat_pane_width(store, window, cx);
            let is_narrow_chat = chat_w < 560.0;
            let bubble_max_w = responsive_bubble_max_w(chat_w, *mine);
            let inner_text_max_w = (bubble_max_w - 28.0).max(140.0);
            let is_row_hovered = {
                let s = store.read(cx);
                s.lightbox.is_none()
                    && !s.settings_open
                    && !s.sticker_open
                    && s.hovered_msg_idx == Some(*idx)
            };

            let is_recalled = msg.kind == "recall" || msg.kind == "chat.undo";
            let is_masked_hidden = msg.hidden && !reveal_hidden_msgs && !is_recalled;

            // Kiểm tra thông báo/thẻ hệ thống nhóm TRƯỚC khi bọc bubble (kể cả tin ZInstant
            // `chat.webcontent(.v2)` chỉ có nội dung thật sau khi `resolve_rich_for_msg` hydrate xong),
            // nhưng TUYỆT ĐỐI KHÔNG vượt qua lớp che tin đã thu hồi hoặc tin đang bị ẩn!
            let resolved_rich = if !is_recalled && !is_masked_hidden {
                msg.rich
                    .as_ref()
                    .map(|r| crate::ui::rich::resolve_rich_for_msg(store, &msg, r, cx))
            } else {
                None
            };
            if !is_recalled && !is_masked_hidden {
                if let Some(gk) = crate::ui::rows::detect_group_system_kind_with_rich(
                    &msg,
                    resolved_rich.as_ref().map(|(v, _)| v),
                    is_group,
                    lang,
                ) {
                    return match gk {
                        crate::ui::rows::GroupSystemKind::GroupCreated => {
                            let salt = format!("m-{idx}");
                            crate::ui::chat::render_group_greeting_card(
                                store, &salt, pal, lang, cx,
                            )
                        }
                        crate::ui::rows::GroupSystemKind::AvatarChanged { avatar_url, label } => {
                            render_group_avatar_changed_card(
                                store,
                                &avatar_url,
                                &label,
                                chat_w,
                                pal,
                                cx,
                            )
                        }
                        crate::ui::rows::GroupSystemKind::Notice(clean_text) => {
                            let mut cleaned = msg.clone();
                            cleaned.text = clean_text;
                            render_system_note(store, &cleaned, chat_w, pal, lang, cx)
                        }
                    };
                }
                // Trong ~80ms đầu khi ZInstant nhóm đang tải `data_url`, không nháy bong bóng xanh lệch phải.
                if is_group
                    && resolved_rich
                        .as_ref()
                        .is_some_and(|(v, pending)| *pending && v.is_empty())
                {
                    return div().w_full().h(px(18.0)).into_any_element();
                }

                if *is_sys {
                    return render_system_note(store, &msg, chat_w, pal, lang, cx);
                }

                // Thẻ chào mừng Greeting Ecard: căn giữa cả dòng không bọc bong bóng thường.
                if let Some(rich) = msg.rich.as_ref().filter(|r| r.greeting.is_some()) {
                    return div()
                        .w_full()
                        .py(px(8.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(render_rich_card(store, &msg, rich, pal, window, cx))
                        .into_any_element();
                }

                // Thẻ nhắc hẹn (`reminder_of`) — căn giữa dòng chat
                if let Some(rem) = reminder_of(&msg, lang) {
                    return render_reminder_row(store, *idx, &msg, rem, pal, lang);
                }
            }

            let is_e2ee = !is_recalled && api::is_e2ee_message(&msg);
            let is_sticker_row = !is_recalled
                && !is_masked_hidden
                && !is_e2ee
                && (msg.sticker.is_some()
                    || msg
                        .attachment
                        .as_ref()
                        .and_then(sticker_url_hint)
                        .is_some());

            // Thẻ Bình chọn nhóm (`poll_of`) — căn giữa toàn khung chat.
            if !is_recalled && !is_masked_hidden && !is_e2ee && !is_sticker_row {
                if let Some(poll) = poll_of(&msg) {
                    return div()
                        .w_full()
                        .py(px(8.0))
                        .px(px(16.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(
                            div()
                                .w(px(400.0f32.min((chat_w - 32.0).max(240.0))))
                                .max_w_full()
                                .child(render_poll_bubble(
                                    store,
                                    poll,
                                    &msg,
                                    bubble_max_w,
                                    pal,
                                    lang,
                                    cx,
                                )),
                        )
                        .into_any_element();
                }
            }

            // Thẻ sự kiện / kết bạn (`chat.ecard` không có greeting card) — căn giữa như badge hệ thống.
            if !is_recalled
                && !is_masked_hidden
                && msg.kind == "chat.ecard"
                && msg.rich.as_ref().is_none_or(|r| !r.renderable())
            {
                return render_system_note(store, &msg, chat_w, pal, lang, cx);
            }

            let is_poll = false;
            let is_rich_card = !is_recalled
                && !is_e2ee
                && !is_sticker_row
                && !is_poll
                && msg.rich.as_ref().is_some_and(|r| r.renderable());
            let is_photo_album = !is_recalled
                && !is_e2ee
                && !is_sticker_row
                && !is_poll
                && !is_rich_card
                && run.len() > 1
                && msg.sticker.is_none();
            let is_single_media = !is_recalled
                && !is_e2ee
                && !is_sticker_row
                && !is_poll
                && !is_rich_card
                && !is_photo_album
                && msg
                    .attachment
                    .as_ref()
                    .is_some_and(|a| matches!(a.kind.as_str(), "image" | "gif" | "video"));
            let is_flashing = flash_ts > 0 && msg.ts == flash_ts;

            let quote = if is_recalled || is_sticker_row {
                None
            } else {
                quote_of(&msg)
            };
            let single_media_caption = if is_single_media {
                api::photo_caption_of(&msg)
            } else {
                String::new()
            };
            let has_caption = !single_media_caption.trim().is_empty()
                && !is_placeholder_text(&single_media_caption);
            let is_media_only = is_single_media && !has_caption && quote.is_none();
            let is_has_media = (is_single_media && !is_media_only) || is_photo_album;

            // Nội dung chính trong bong bóng (tin đã ẩn sẽ che gọn bằng nhãn Mắt khi chưa bật chế độ xem tin ẩn).
            let body_el = if is_masked_hidden {
                let st_rev = store.clone();
                div()
                    .id(ElementId::Name(SharedString::from(format!("msg-hid-{idx}"))))
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .py(px(2.0))
                    .text_size(px((font_px - 1.0).max(12.0)))
                    .italic()
                    .text_color(pal.muted)
                    .cursor_pointer()
                    .hover(move |s| s.text_color(pal.accent_fg))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(move |_, _, cx| {
                        cx.stop_propagation();
                        st_rev.update(cx, |s, cx| {
                            s.reveal_hidden_msgs = true;
                            cx.notify();
                        });
                    })
                    .child(icon(IconKind::EyeOff, 13.5, pal.muted))
                    .child(t(
                        lang,
                        "Tin nhắn đã ẩn · Bấm để xem",
                        "Hidden message · Click to view",
                    ))
                    .into_any_element()
            } else if is_e2ee {
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .py(px(2.0))
                    .text_size(px((font_px - 1.0).max(12.0)))
                    .italic()
                    .text_color(pal.muted)
                    .child(icon(IconKind::Lock, 13.5, pal.muted))
                    .child(t(
                        lang,
                        "Tin nhắn được mã hoá đầu cuối · Xem trên điện thoại",
                        "End-to-end encrypted message · View on phone",
                    ))
                    .into_any_element()
            } else {
                render_bubble_body(
                    store,
                    *idx,
                    run,
                    &msg,
                    is_group,
                    font_px,
                    bubble_max_w,
                    inner_text_max_w,
                    &thread_av,
                    &thread_name,
                    &member_index,
                    pal,
                    lang,
                    window,
                    cx,
                )
            };

            // Dòng chân tin nhắn: nhãn đã ẩn (nếu đang mở mắt) + sao + giờ + tick đã gửi/nhận/xem
            let time_str = fmt_time(msg.ts);
            let mut footer = div()
                .flex()
                .items_center()
                .justify_end()
                .gap(px(4.0))
                .when(!is_media_only && !is_has_media, |el| el.pt(px(3.0)))
                .when(is_has_media, |el| el.px(px(12.0)).pt(px(2.0)).pb(px(8.0)));
            if msg.hidden && reveal_hidden_msgs {
                footer = footer.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(3.0))
                        .px(px(5.0))
                        .py(px(1.0))
                        .rounded_full()
                        .bg(pal.accent_soft)
                        .text_size(px(9.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(pal.accent_fg)
                        .child(icon(IconKind::EyeOff, 9.5, pal.accent_fg))
                        .child(t(lang, "Đã ẩn", "Hidden")),
                );
            }
            if msg.starred {
                footer = footer.child(icon(IconKind::StarFilled, 11.0, pal.star));
            }
            if !time_str.is_empty() {
                footer = footer.child(
                    div()
                        .text_size(px(10.0))
                        .text_color(if is_media_only {
                            hexa(0xf0f5ff, 0.92)
                        } else if *mine && !pal.is_dark {
                            hexa(0x1e3a5f, 0.72)
                        } else if pal.is_dark {
                            hexa(0xbccce4, 0.62)
                        } else {
                            pal.faint
                        })
                        .child(time_str),
                );
            }
            if *mine && msg.failed && msg.retry_text.is_some() && !select_mode && !is_masked_hidden
            {
                let retry_store = store.clone();
                let id = msg.id.clone();
                footer = footer.child(
                    div()
                        .id(("retry-text", *idx))
                        .cursor_pointer()
                        .px(px(7.0))
                        .py(px(3.0))
                        .rounded_full()
                        .bg(hexa(0xf05d67, 0.16))
                        .text_size(px(12.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(pal.danger)
                        .on_click(move |_, _, cx| {
                            cx.stop_propagation();
                            chat_actions::retry_text(retry_store.clone(), &id, cx);
                        })
                        .child(t(lang, "Thử lại", "Retry")),
                );
            } else if *mine {
                footer = footer.child(render_tick(&msg, *idx, pal, lang));
            }

            // Nền bong bóng (tin đến `pal.surface2`, tin đi `pal.mine`,
            // và nền gradient nổi bật cho tin Kiểu chữ `decorInfo`).
            let decor_cls =
                if !is_recalled && !is_e2ee && !is_sticker_row && !is_poll && !is_media_only {
                decor_class_of(&msg.raw)
            } else {
                None
            };
            let bubble_bg: Background = if is_sticker_row || is_poll || is_media_only {
                gpui::transparent_black().into()
            } else if let Some(dc) = decor_cls {
                decor_bubble_background(dc, pal.is_dark)
            } else if *mine {
                pal.mine.into()
            } else if pal.is_dark {
                pal.surface2.into()
            } else {
                // Light mode: nền trắng tinh `#ffffff` khớp khung chatbox để bong bóng nổi rõ trên nền `#ecebe7`.
                pal.surface.into()
            };
            let bubble_border = if is_flashing {
                pal.accent2
            } else if msg.failed {
                pal.danger
            } else if let Some(dc) = decor_cls {
                decor_accent_color(dc)
            } else if is_sticker_row || is_poll {
                gpui::transparent_black()
            } else if is_media_only {
                pal.border
            } else if *mine {
                pal.mine_border
            } else {
                pal.border
            };

            let r_big = px(17.0);
            let r_tight = px(5.0);
            let mut bubble_box = div()
                .id(ElementId::Name(SharedString::from(format!("msg-bub-{idx}"))))
                .relative()
                .max_w(px(bubble_max_w))
                .min_w(px(0.0))
                .flex()
                .flex_col()
                .bg(bubble_bg)
                .when(msg.pending, |el| el.opacity(0.76));

            if is_media_only {
                bubble_box = bubble_box
                    .rounded(px(14.0))
                    .overflow_hidden()
                    .border_1()
                    .border_color(bubble_border);
                if is_flashing {
                    bubble_box = bubble_box.border_2().shadow_md();
                }
            } else if is_has_media {
                // Ảnh/Album kèm chú thích: ảnh tràn sát mép trên/trái/phải trong cùng card bo 14px như chat.zalo.me.
                bubble_box = bubble_box
                    .rounded(px(14.0))
                    .overflow_hidden()
                    .border_1()
                    .border_color(bubble_border);
                if is_flashing {
                    bubble_box = bubble_box.border_2().shadow_md();
                }
            } else if !is_sticker_row && !is_poll {
                bubble_box = bubble_box
                    .px(px(13.0))
                    .pt(px(8.0))
                    .pb(px(6.0))
                    .border_1()
                    .border_color(bubble_border)
                    .rounded_tl(if !*mine && !*first_of_group && !is_flashing {
                        r_tight
                    } else {
                        r_big
                    })
                    .rounded_bl(if !*mine && !*last_of_group && !is_flashing {
                        r_tight
                    } else {
                        r_big
                    })
                    .rounded_tr(if *mine && !*first_of_group && !is_flashing {
                        r_tight
                    } else {
                        r_big
                    })
                    .rounded_br(if *mine && !*last_of_group && !is_flashing {
                        r_tight
                    } else {
                        r_big
                    });
                if !pal.is_dark && !is_flashing {
                    bubble_box = bubble_box.shadow(vec![BoxShadow {
                        color: hexa(0x0f172a, 0.055),
                        offset: point(px(0.0), px(1.0)),
                        blur_radius: px(3.0),
                        spread_radius: px(0.0),
                        inset: false,
                    }]);
                }
                if is_flashing {
                    // Phát sáng viền tinh tế bằng BoxShadow — giữ nguyên `border_1` để KHÔNG ĐẨY layout!
                    bubble_box = bubble_box
                        .border_color(pal.accent2)
                        .shadow(vec![BoxShadow {
                            color: hexa(0x3f9bff, if pal.is_dark { 0.50 } else { 0.36 }),
                            offset: point(px(0.0), px(0.0)),
                            blur_radius: px(14.0),
                            spread_radius: px(2.0),
                            inset: false,
                        }]);
                }
            } else if is_flashing {
                bubble_box = bubble_box
                    .rounded(px(14.0))
                    .shadow(vec![BoxShadow {
                        color: hexa(0x3f9bff, if pal.is_dark { 0.50 } else { 0.36 }),
                        offset: point(px(0.0), px(0.0)),
                        blur_radius: px(14.0),
                        spread_radius: px(2.0),
                        inset: false,
                    }]);
            }

            // Chuột phải toàn bong bóng → mở menu ngữ cảnh `msg_menu`
            let st_ctx = store.clone();
            let msg_idx = *idx;
            bubble_box = bubble_box.on_mouse_down(MouseButton::Right, move |ev, _, cx| {
                cx.stop_propagation();
                open_bubble_menu(&st_ctx, msg_idx, ev, cx);
            });

            if !is_masked_hidden {
                if let Some(q) = quote {
                    bubble_box =
                        bubble_box.child(render_quote_block(store, q, inner_text_max_w, pal, lang, cx));
                }
            }
            bubble_box = bubble_box.child(body_el);
            let show_footer = *last_of_group
                || msg.starred
                || msg.failed
                || msg.pending
                || is_media_only
                || is_sticker_row;
            if is_media_only {
                bubble_box = bubble_box.child(
                    div()
                        .absolute()
                        .right(px(8.0))
                        .bottom(px(8.0))
                        .px(px(7.0))
                        .py(px(2.0))
                        .rounded_full()
                        .bg(hexa(0x060a12, 0.72))
                        .border_1()
                        .border_color(hexa(0xffffff, 0.14))
                        .child(footer),
                );
            } else if !is_poll && show_footer {
                bubble_box = bubble_box.child(footer);
            }
            if let Some(bursts) = render_heart_bursts(store, &msg, pal, cx) {
                bubble_box = bubble_box.child(bursts);
            }

            // Thanh hành động khi rê chuột (Reply, Forward, Quick React, Download album nếu là cụm media, More ⋯)
            let can_show_toolbar = !select_mode && !is_recalled;
            let album_count = if is_photo_album { run.len() } else { 0 };
            let album_all_saved = album_count > 1 && {
                let s = store.read(cx);
                run.iter().all(|&k| {
                    s.messages
                        .get(k)
                        .and_then(crate::ui::menu::media_menu_of)
                        .is_some_and(|mm| {
                            mm.savable
                                && !mm.url.trim().is_empty()
                                && s.saved_files
                                    .get(&mm.url)
                                    .is_some_and(|p| !p.trim().is_empty())
                        })
                })
            };
            let hover_toolbar_w = if album_count > 1 {
                if is_narrow_chat { 122.0 } else { 138.0 }
            } else if is_narrow_chat {
                99.0
            } else {
                112.0
            };
            let hover_toolbar = if can_show_toolbar && is_row_hovered {
                Some(render_hover_toolbar(
                    store,
                    msg_idx,
                    album_count,
                    album_all_saved,
                    is_narrow_chat,
                    lang,
                    pal,
                ))
            } else {
                None
            };

            // Pill cảm xúc neo góc dưới-phải bong bóng (khớp chat.zalo.me & main)
            let rx_pills = if !is_recalled {
                render_reaction_pills(store, msg_idx, &msg, is_row_hovered, pal, cx)
            } else {
                None
            };

            let mut bubble_col = div()
                .flex()
                .flex_col()
                .min_w(px(0.0))
                .max_w_full();
            if *mine {
                bubble_col = bubble_col.items_end();
            } else {
                bubble_col = bubble_col.items_start();
            }

            // Nhãn tên người gửi + huy hiệu quản trị viên + click mở PersonCard (nhóm, tin đến, đầu cụm)
            if *show_sender && !*mine {
                let (resolved_av, resolved_name, _) = sender_avatar_for_msg(
                    store.read(cx),
                    &msg,
                    is_group,
                    &thread_av,
                    &thread_name,
                    &member_index,
                );
                let sname = if resolved_name.trim().is_empty() {
                    t(lang, "Thành viên", "Member").to_string()
                } else {
                    resolved_name.clone()
                };
                let resolved_mem = member_index.resolve(&msg.sender_uid, &resolved_name);
                let suid = msg.sender_uid.trim();
                let is_creator = !group_creator_id.is_empty()
                    && ((!suid.is_empty() && suid == group_creator_id)
                        || resolved_mem.is_some_and(|m| m.uid == group_creator_id));
                let is_admin = is_creator || resolved_mem.is_some_and(|m| m.admin);
                let show_admin_badge = is_group && is_admin;
                let person_opt = resolve_sender_person_for_card(
                    store.read(cx),
                    &msg,
                    is_group,
                    &sname,
                    &resolved_av,
                    &thread_av,
                    &group_creator_id,
                    &member_index,
                );

                let mut sender_row = div()
                    .id(ElementId::Name(SharedString::from(format!(
                        "msg-sender-{idx}"
                    ))))
                    .pl(px(4.0))
                    .pb(px(3.0))
                    .flex()
                    .items_center()
                    .gap(px(5.0));

                let sender_color = if is_group && sign_admin_msg && is_admin {
                    if is_creator {
                        pal.amber
                    } else {
                        pal.accent_fg
                    }
                } else if pal.is_dark {
                    hex(0x8da6cc)
                } else {
                    pal.muted
                };
                let mut name_lbl = div()
                    .text_size(px(11.5))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(sender_color)
                    .when(wallpaper, |d| {
                        d.px(px(6.0)).rounded_full().bg(pal.surface)
                            .when(!(sign_admin_msg && is_admin), |d| d.text_color(pal.text2))
                    })
                    .child(sname);
                if person_opt.is_some() {
                    let hov_col = pal.accent_fg;
                    name_lbl = name_lbl.hover(move |s| s.text_color(hov_col));
                }
                sender_row = sender_row.child(name_lbl);

                if show_admin_badge {
                    let (badge_txt, badge_bg, badge_fg) = if is_creator {
                        (
                            t(lang, "Trưởng nhóm", "Owner"),
                            hexa(0xf59e0b, 0.16),
                            pal.amber,
                        )
                    } else {
                        (
                            t(lang, "Phó nhóm", "Admin"),
                            pal.accent_soft,
                            pal.accent_fg,
                        )
                    };
                    sender_row = sender_row.child(
                        div()
                            .px(px(5.0))
                            .py(px(0.5))
                            .rounded_full()
                            .bg(badge_bg)
                            .text_size(px(9.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(badge_fg)
                            .child(badge_txt),
                    );
                }

                if let Some(p) = person_opt {
                    let st_p = store.clone();
                    sender_row = sender_row
                        .cursor_pointer()
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(move |_, _, cx| {
                            cx.stop_propagation();
                            social_actions::open_person_card(st_p.clone(), p.clone(), cx);
                        });
                }
                bubble_col = bubble_col.child(sender_row);
            }

            // Bọc bong bóng + pill cảm xúc neo sát góc dưới-phải của chính bong bóng.
            // QUAN TRỌNG: khi tin nhắn CHƯA có cảm xúc (`!has_pills`), nút thả nhanh chỉ hiện lúc hover
            // phải đặt `.absolute()` để CHIẾM 0px chiều cao dọc -> khoảng cách giữa các tin nhắn liền kề khít và đều.
            let mut bubble_anchor = div()
                .relative()
                .max_w(px(bubble_max_w))
                .min_w(px(0.0))
                .flex()
                .flex_col()
                .child(bubble_box);
            let mut has_visible_reactions = false;
            if let Some((pills, has_pills)) = rx_pills {
                has_visible_reactions = has_pills;
                if has_pills {
                    bubble_anchor = bubble_anchor.child(
                        div()
                            .w_full()
                            .mt(px(-9.0))
                            .px(px(6.0))
                            .flex()
                            .items_center()
                            .justify_end()
                            .child(pills),
                    );
                } else {
                    // Kiểm tra vị trí thực tế của bong bóng đang hover: nếu góc dưới-phải nằm dưới
                    // mép trên Composer (tin nhắn đang chìm sau chatbox) thì không vẽ `rx-defer`.
                    let rx_clipped =
                        HOVER_RX_CLIPPED.with(|c| c.get() == Some((msg_idx, true)));
                    bubble_anchor = bubble_anchor.child(
                        gpui::canvas(
                            |_, _, _| (),
                            move |bounds, _, window, _| {
                                let top_y = CHAT_COMPOSER_TOP_Y.with(|c| c.get());
                                let clipped = logical(bounds.bottom()) + 10.0 > top_y;
                                let prev = HOVER_RX_CLIPPED.with(|c| c.get());
                                if prev != Some((msg_idx, clipped)) {
                                    HOVER_RX_CLIPPED.with(|c| c.set(Some((msg_idx, clipped))));
                                    window.refresh();
                                }
                            },
                        )
                        .absolute()
                        .top_0()
                        .left_0()
                        .size_full(),
                    );
                    if !rx_clipped {
                        // Giữ nguyên vị trí thả tim góc dưới-phải quen thuộc (`bottom: -8px`, `right: 6px`),
                        // bọc `gpui::deferred(...).with_priority(8)` để nút luôn vẽ đè sắc nét lên trên
                        // bong bóng tiếp theo (không bị cắt nửa trên/dưới) và giữ hover ổn định khi rê xuống.
                        let st_rx_hov = store.clone();
                        bubble_anchor = bubble_anchor.child(
                            gpui::deferred(
                                div()
                                    .id(ElementId::Name(SharedString::from(format!("rx-defer-{idx}"))))
                                    .absolute()
                                    .right(px(6.0))
                                    .bottom(px(-8.0))
                                    .flex()
                                    .items_center()
                                    .justify_end()
                                    .on_hover(move |hovered, _, cx| {
                                        set_msg_hover(&st_rx_hov, msg_idx, *hovered, cx);
                                    })
                                    .child(pills),
                            )
                            .with_priority(8),
                        );
                    }
                }
            }

            // Hàng chứa bong bóng + thanh hành động nhanh gắn liền ngay sát cạnh bong bóng:
            // - Tin gửi (`mine`): `[toolbar] [bubble]` (sát cạnh trái bong bóng)
            // - Tin đến (`!mine`): `[bubble] [toolbar]` (sát cạnh phải bong bóng)
            // Khi chưa hover giữ slot rỗng cùng kích thước để không bao giờ giật layout;
            // khi hover mới gắn toolbar thật (KHÔNG dùng `.occlude()` làm mất hover hàng!).
            let tb_slot: Option<AnyElement> = if can_show_toolbar {
                if let Some(tb) = hover_toolbar {
                    Some(tb)
                } else {
                    Some(
                        div()
                            .w(px(hover_toolbar_w))
                            .flex_shrink_0()
                            .into_any_element(),
                    )
                }
            } else {
                None
            };
            let mut main_pair = div()
                .flex()
                .items_center()
                .gap(px(if is_narrow_chat { 4.0 } else { 6.0 }))
                .max_w_full()
                .min_w(px(0.0));
            if *mine {
                if let Some(slot) = tb_slot {
                    main_pair = main_pair.child(slot);
                }
                main_pair = main_pair.child(bubble_anchor);
            } else {
                main_pair = main_pair.child(bubble_anchor);
                if let Some(slot) = tb_slot {
                    main_pair = main_pair.child(slot);
                }
            }
            bubble_col = bubble_col.child(main_pair);

            // Avatar người gửi (tin đến)
            let avatar_slot: Option<AnyElement> = if !*mine {
                if *show_avatar {
                    let (src, name, _ini) = sender_avatar_for_msg(
                        store.read(cx),
                        &msg,
                        is_group,
                        &thread_av,
                        &thread_name,
                        &member_index,
                    );
                    let person = resolve_sender_person_for_card(
                        store.read(cx),
                        &msg,
                        is_group,
                        &name,
                        &src,
                        &thread_av,
                        &group_creator_id,
                        &member_index,
                    );
                    let av_el = render_avatar(store, &src, &name, 30.0, false, pal, cx);
                    if let Some(p) = person {
                        let st_p = store.clone();
                        Some(
                            div()
                                .id(ElementId::Name(SharedString::from(format!("msg-av-{idx}"))))
                                .pt(px(2.0))
                                .cursor_pointer()
                                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                                .on_click(move |_, _, cx| {
                                    cx.stop_propagation();
                                    social_actions::open_person_card(st_p.clone(), p.clone(), cx);
                                })
                                .child(av_el)
                                .into_any_element(),
                        )
                    } else {
                        Some(div().pt(px(2.0)).child(av_el).into_any_element())
                    }
                } else {
                    Some(div().w(px(30.0)).flex_shrink_0().into_any_element())
                }
            } else {
                None
            };

            // Khoảng cách dọc tinh gọn giữa các cụm tin nhắn:
            // - Cùng người gửi liền kề: tổng khe hở 3px (`pt: 1.5, pb: 1.5`, không có khoảng chết từ nút like ẩn!)
            // - Khác người gửi / đầu cụm: tổng khe hở 10.5px (`pt: 9.0, pb: 1.5`)
            // - Có reaction pill thực tế: cộng thêm 3px đáy để pill không chạm vào tin tiếp theo.
            let mt = if *first_of_group { px(9.0) } else { px(1.5) };
            let mb = if has_visible_reactions {
                px(4.5)
            } else if is_photo_album {
                px(2.5)
            } else {
                px(1.5)
            };

            let st_row_hov = store.clone();
            let st_row_mm = store.clone();
            let mut outer = div()
                .id(ElementId::Name(SharedString::from(format!("row-wrap-{idx}"))))
                .w_full()
                .px(px(if is_narrow_chat { 10.0 } else { 16.0 }))
                .pt(mt)
                .pb(mb)
                .flex()
                .items_start()
                .gap(px(8.0))
                .on_hover(move |hovered, _, cx| {
                    set_msg_hover(&st_row_hov, msg_idx, *hovered, cx);
                })
                .on_mouse_move(move |ev, _, cx| {
                    let top_y = CHAT_COMPOSER_TOP_Y.with(|c| c.get());
                    if logical(ev.position.y) >= top_y - 2.0 {
                        return;
                    }
                    if st_row_mm.read(cx).hovered_msg_idx != Some(msg_idx) {
                        set_msg_hover(&st_row_mm, msg_idx, true, cx);
                    }
                });

            if select_mode {
                let st_sel = store.clone();
                let chk_bg = if is_selected {
                    pal.accent
                } else {
                    gpui::transparent_black()
                };
                let chk_border = if is_selected {
                    pal.accent
                } else {
                    pal.border_strong
                };
                outer = outer
                    .bg(if is_selected {
                        pal.accent_soft
                    } else {
                        gpui::transparent_black()
                    })
                    .rounded(px(10.0))
                    .cursor_pointer()
                    .on_click(move |_, _, cx| {
                        cx.stop_propagation();
                        chat_actions::toggle_select_msg(st_sel.clone(), msg_idx, cx);
                    })
                    .child(
                        div()
                            .mt(px(8.0))
                            .size(px(18.0))
                            .rounded(px(5.0))
                            .bg(chk_bg)
                            .border_1()
                            .border_color(chk_border)
                            .flex()
                            .items_center()
                            .justify_center()
                            .flex_shrink_0()
                            .when(is_selected, |el| el.child(icon(IconKind::Check, 12.0, pal.accent_ink))),
                    );
            }

            let mut content_row = div()
                .relative()
                .flex_1()
                .min_w(px(0.0))
                .flex()
                .items_start()
                .gap(px(8.0));
            if *mine {
                content_row = content_row.justify_end().child(bubble_col);
            } else {
                if let Some(av) = avatar_slot {
                    content_row = content_row.child(av);
                }
                content_row = content_row.child(bubble_col);
            }

            outer.child(content_row).into_any_element()
        }
    }
}

// ---------------------------------------------------------------------------
// Thanh hành động khi rê chuột vào bong bóng
// ---------------------------------------------------------------------------

fn render_hover_toolbar(
    store: &Entity<AppStore>,
    idx: usize,
    album_count: usize,
    album_all_saved: bool,
    compact: bool,
    lang: Lang,
    pal: Palette,
) -> AnyElement {
    let st_reply = store.clone();
    let st_fwd = store.clone();
    let st_react = store.clone();
    let st_dl = store.clone();
    let st_more = store.clone();
    let st_hov = store.clone();
    let st_hov_btn = store.clone();
    let btn_sz = if compact { 22.0 } else { 24.0 };
    let ico_sz = if compact { 12.5 } else { 13.5 };

    let tool_btn = |id: String,
                    tooltip: &'static str,
                    kind: IconKind,
                    on_click: Box<dyn Fn(&gpui::MouseDownEvent, &mut Window, &mut App)>| {
        let hover_bg = pal.surface3;
        let st_btn = st_hov_btn.clone();
        div()
            .id(ElementId::Name(SharedString::from(id)))
            .size(px(btn_sz))
            .rounded(px(6.0))
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .hover(move |s| s.bg(hover_bg))
            .tooltip(move |window, cx| Tooltip::new(tooltip).build(window, cx))
            // Giữ hover hàng khi di chuột trong toolbar (tránh timer 180ms tắt toolbar
            // ngẫu nhiên khi pointer đi qua con/button).
            .on_hover(move |hovered, _, cx| {
                if *hovered {
                    set_msg_hover(&st_btn, idx, true, cx);
                }
            })
            .on_mouse_down(MouseButton::Left, move |ev, window, cx| {
                cx.stop_propagation();
                on_click(ev, window, cx);
            })
            .child(icon(kind, ico_sz, pal.muted))
    };

    div()
        .id(ElementId::Name(SharedString::from(format!("tb-wrap-{idx}"))))
        .flex()
        .items_center()
        .flex_shrink_0()
        .gap(px(if compact { 1.0 } else { 2.0 }))
        .px(px(if compact { 3.0 } else { 4.0 }))
        .py(px(2.0))
        .rounded(px(9.0))
        .bg(pal.surface2)
        .border_1()
        .border_color(pal.border)
        .shadow_sm()
        .on_hover(move |hovered, _, cx| {
            if *hovered {
                set_msg_hover(&st_hov, idx, true, cx);
            }
        })
        .child(tool_btn(
            format!("tb-reply-{idx}"),
            t(lang, "Trả lời", "Reply"),
            IconKind::Reply,
            Box::new(move |_, _, cx| {
                chat_actions::reply_to_msg(st_reply.clone(), idx, cx);
            }),
        ))
        .child(tool_btn(
            format!("tb-fwd-{idx}"),
            t(lang, "Chuyển tiếp", "Forward"),
            IconKind::Forward,
            Box::new(move |_, _, cx| {
                st_fwd.update(cx, |s, cx| {
                    s.close_popovers();
                    s.forward_batch = None;
                    s.forward_media = None;
                    s.forward_for = Some(idx);
                    s.forward_search.clear();
                    cx.notify();
                });
            }),
        ))
        .child(tool_btn(
            format!("tb-rx-{idx}"),
            t(lang, "Thả cảm xúc", "Add reaction"),
            IconKind::Smile,
            Box::new(move |ev, _, cx| {
                let x = logical(ev.position.x) as f64;
                let y = logical(ev.position.y) as f64;
                st_react.update(cx, |s, cx| {
                    s.close_popovers();
                    s.react_at = (x, y);
                    s.react_for = Some(idx);
                    s.react_more_open = false;
                    cx.notify();
                });
            }),
        ))
        .when(album_count > 1, |el| {
            let (dl_tip, dl_icon) = if album_all_saved {
                (
                    t(lang, "Mở thư mục đã lưu", "Open saved folder"),
                    IconKind::Folder,
                )
            } else {
                (
                    t(lang, "Tải toàn bộ cụm", "Download all"),
                    IconKind::Download,
                )
            };
            el.child(tool_btn(
                format!("tb-dl-{idx}"),
                dl_tip,
                dl_icon,
                Box::new(move |_, _, cx| {
                    if album_all_saved {
                        chat_actions::open_saved_media_folder(st_dl.clone(), idx, cx);
                    } else {
                        chat_actions::download_msg_media(st_dl.clone(), idx, cx);
                    }
                }),
            ))
        })
        .child(tool_btn(
            format!("tb-more-{idx}"),
            t(lang, "Thêm tuỳ chọn", "More actions"),
            IconKind::MoreHoriz,
            Box::new(move |ev, _, cx| {
                let x = logical(ev.position.x) as f64;
                let y = logical(ev.position.y) as f64;
                st_more.update(cx, |s, cx| {
                    s.close_popovers();
                    s.msg_menu = Some((idx, x, y));
                    s.menu_more = false;
                    cx.notify();
                });
            }),
        ))
        .into_any_element()
}

// ---------------------------------------------------------------------------
// Tick trạng thái gửi / nhận / xem
// ---------------------------------------------------------------------------

fn render_tick(m: &api::Message, idx: usize, pal: Palette, lang: Lang) -> AnyElement {
    let tip = if m.failed {
        t(lang, "Gửi thất bại", "Failed to send")
    } else if m.pending {
        t(lang, "Đang gửi…", "Sending…")
    } else if m.seen {
        t(
            lang,
            "Đã xem · Chuột phải tin nhắn để xem chi tiết",
            "Seen · Right-click message for details",
        )
    } else if m.delivered {
        t(
            lang,
            "Đã nhận · Chuột phải tin nhắn để xem chi tiết",
            "Delivered · Right-click message for details",
        )
    } else {
        t(lang, "Đã gửi", "Sent")
    };
    let inner: AnyElement = if m.failed {
        div()
            .px(px(4.0))
            .rounded_full()
            .bg(hexa(0xf05d67, 0.16))
            .text_size(px(10.0))
            .font_weight(FontWeight::BOLD)
            .text_color(pal.danger)
            .child("!")
            .into_any_element()
    } else if m.pending {
        icon(
            IconKind::Clock,
            11.5,
            if pal.is_dark {
                hexa(0xf0f5ff, 0.65)
            } else {
                pal.faint
            },
        )
    } else if m.seen {
        // 2 dấu tick xanh nổi bật = Đã xem; xem danh sách chi tiết qua menu chuột phải.
        icon(
            IconKind::CheckDouble,
            12.5,
            if pal.is_dark {
                hex(0x93c5fd)
            } else {
                pal.accent_fg
            },
        )
    } else if m.delivered {
        // 1 dấu tick rõ = Đã nhận (khác biệt rõ với 2 tick Đã xem).
        icon(
            IconKind::Check,
            12.0,
            if pal.is_dark {
                hexa(0xf0f5ff, 0.85)
            } else {
                pal.muted
            },
        )
    } else {
        icon(
            IconKind::Check,
            12.0,
            if pal.is_dark {
                hexa(0xf0f5ff, 0.52)
            } else {
                pal.faint
            },
        )
    };
    div()
        .id(ElementId::Name(SharedString::from(format!("tick-{idx}"))))
        .flex()
        .items_center()
        .tooltip(move |window, cx| Tooltip::new(tip).build(window, cx))
        .child(inner)
        .into_any_element()
}

// ---------------------------------------------------------------------------
// Trích dẫn (Quote / Reply)
// ---------------------------------------------------------------------------

fn resolve_quote_owner_name(s: &AppStore, raw_owner: &str, raw_owner_id: &str, lang: Lang) -> String {
    let owner = raw_owner.trim();
    let oid = raw_owner_id.trim();
    if !oid.is_empty() && oid != "0" {
        let my_uid = if !s.my_uid.trim().is_empty() {
            s.my_uid.trim()
        } else {
            s.me.uid.trim()
        };
        if !my_uid.is_empty() && oid == my_uid {
            return t(lang, "Bạn", "You").to_string();
        }
        let global = s
            .group_member_index
            .get_by_uid(oid)
            .map(|mm| mm.global.as_str())
            .unwrap_or("");
        if let Some(al) = s.alias_of(oid, global) {
            return al.to_string();
        }
    }
    let needs_resolve =
        owner.is_empty() || (!oid.is_empty() && api::looks_unresolved_uid_name(owner, oid));
    if !needs_resolve {
        return owner.to_string();
    }
    if !oid.is_empty() && oid != "0" {
        if let Some(mm) = s.group_member_index.get_by_uid(oid) {
            let n = mm.name.trim();
            if !n.is_empty() && !api::looks_unresolved_uid_name(n, oid) {
                return n.to_string();
            }
        }
        if let Some(mini) = api::cached_user_mini(oid) {
            let n = mini.name.trim();
            if !n.is_empty() && !api::looks_unresolved_uid_name(n, oid) {
                return n.to_string();
            }
        }
        if let Some(f) = s.friends.iter().find(|f| f.uid == oid) {
            let n = f.name.trim();
            if !n.is_empty() && !api::looks_unresolved_uid_name(n, oid) {
                return n.to_string();
            }
        }
        if let Some(th) = s.threads.iter().find(|th| !th.group && th.id == oid) {
            let n = th.name.trim();
            if !n.is_empty() && !api::looks_unresolved_uid_name(n, oid) {
                return n.to_string();
            }
        }
    }
    if !owner.is_empty() {
        owner.to_string()
    } else {
        t(lang, "Tin nhắn gốc", "Original message").to_string()
    }
}

fn render_quote_block(
    store: &Entity<AppStore>,
    q: QuoteInfo,
    max_quote_w: f32,
    pal: Palette,
    lang: Lang,
    cx: &mut App,
) -> AnyElement {
    let owner_display = resolve_quote_owner_name(store.read(cx), &q.owner, &q.owner_id, lang);
    let owner_for_click = owner_display.clone();
    let preview: String = if q.msg.trim().is_empty() {
        t(lang, "[Tin nhắn]", "[Message]").to_string()
    } else {
        q.msg.chars().take(120).collect()
    };
    let st = store.clone();
    let seed = hash_u64(&format!("{}-{}-{}", q.msg_id, q.cli_id, q.ts));
    let q_msg_id = q.msg_id;
    let q_cli_id = q.cli_id;
    let q_msg = q.msg;
    let q_thumb = q.thumb;
    let q_ts = q.ts;

    let text_col = div()
        .flex_1()
        .min_w(px(0.0))
        .flex()
        .flex_col()
        .gap(px(1.5))
        .child(
            div()
                .w_full()
                .min_w(px(0.0))
                .text_size(px(11.5))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(pal.accent_fg)
                .truncate()
                .child(owner_display),
        )
        .child(
            div()
                .w_full()
                .min_w(px(0.0))
                .overflow_hidden()
                .flex()
                .items_center()
                .child(render_inline_preview_text(
                    store,
                    &preview,
                    12.0,
                    pal.muted,
                    FontWeight::NORMAL,
                    cx,
                )),
        );

    let mut box_el = div()
        .id(ElementId::Name(SharedString::from(format!("quote-{seed:x}"))))
        .w_full()
        .max_w(px(max_quote_w))
        .min_w(px(0.0))
        .overflow_hidden()
        .mb(px(6.0))
        .pl(px(8.0))
        .pr(px(8.0))
        .py(px(5.0))
        .rounded(px(8.0))
        .bg(if pal.is_dark {
            hexa(0x000000, 0.24)
        } else {
            hexa(0x0f172a, 0.05)
        })
        .border_l_2()
        .border_color(pal.accent)
        .cursor_pointer()
        .hover(move |s| {
            s.bg(if pal.is_dark {
                hexa(0x000000, 0.36)
            } else {
                hexa(0x0f172a, 0.09)
            })
        })
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(move |_, _, cx| {
            cx.stop_propagation();
            let fb = MsgPreviewModalState {
                title: t(lang, "Tin nhắn được trả lời", "Replied message").to_string(),
                sender: owner_for_click.clone(),
                body: q_msg.clone(),
                url: extract_first_url(&q_msg).unwrap_or_default(),
                ts: q_ts,
                hint: t(
                    lang,
                    "Tin gốc nằm ngoài lịch sử đang mở",
                    "Original message is outside loaded history",
                )
                .to_string(),
                restore_item: None,
            };
            chat_actions::jump_to_with_preview(
                st.clone(),
                q_msg_id.clone(),
                q_cli_id.clone(),
                q_ts,
                Some(fb),
                cx,
            );
        })
        .flex()
        .items_center()
        .gap(px(8.0));

    if !q_thumb.is_empty() {
        box_el = box_el.child(render_async_img(
            store, &q_thumb, 128, 0, 34.0, 34.0, 6.0, pal, cx,
        ));
    }

    box_el.child(text_col).into_any_element()
}

// ---------------------------------------------------------------------------
// Dispatch nội dung bong bóng theo từng loại tin nhắn
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn render_bubble_body(
    store: &Entity<AppStore>,
    idx: usize,
    run: &[usize],
    msg: &api::Message,
    is_group: bool,
    font_px: f32,
    bubble_max_w: f32,
    inner_text_max_w: f32,
    thread_av: &str,
    thread_name: &str,
    member_index: &api::GroupMemberIndex,
    pal: Palette,
    lang: Lang,
    window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    // 1. Tin đã thu hồi
    if msg.kind == "recall" || msg.kind == "chat.undo" {
        return render_recalled_bubble(store, msg, pal, lang, font_px, inner_text_max_w, cx);
    }

    // 2. Sticker / Cụm sticker
    if msg.sticker.is_some() {
        return render_sticker_cluster(store, run, pal, cx);
    }
    if let Some(att) = msg.attachment.as_ref() {
        if let Some(surl) = sticker_url_hint(att) {
            return render_async_img(store, &surl, 130, 0, 124.0, 124.0, 10.0, pal, cx);
        }
    }

    // 3. Bình chọn nhóm (Poll)
    if let Some(poll) = poll_of(msg) {
        return render_poll_bubble(store, poll, msg, bubble_max_w, pal, lang, cx);
    }

    // 4. Rich OA / ZInstant / Webcontent (trước attachment vì OA hay đính kèm link cũ)
    if let Some(rich) = msg.rich.as_ref().filter(|r| r.renderable()) {
        return render_rich_card(store, msg, rich, pal, window, cx);
    }

    // 5. Cụm ảnh Album (nhiều ảnh liên tiếp hoặc cùng group_layout_id)
    if run.len() > 1 {
        let photos: Vec<(usize, api::Message)> = {
            let s = store.read(cx);
            run.iter()
                .filter_map(|&k| s.messages.get(k).cloned().map(|msg| (k, msg)))
                .collect()
        };
        if photos.len() > 1 {
            return render_photo_album(
                store,
                &photos,
                member_index,
                idx,
                bubble_max_w,
                pal,
                font_px,
                cx,
            );
        }
    }

    // 6. Tệp đính kèm (Ảnh / GIF / Video / File / Voice / Location / Link / Contact / Call)
    if let Some(att) = msg.attachment.as_ref() {
        match att.kind.as_str() {
            "image" | "gif" | "video" => {
                let caption = api::photo_caption_of(msg);
                return render_media_bubble(
                    store,
                    msg,
                    att,
                    &caption,
                    member_index,
                    idx,
                    bubble_max_w,
                    pal,
                    lang,
                    font_px,
                    cx,
                );
            }
            "file" => {
                return render_file_bubble(store, idx, msg, att, inner_text_max_w, pal, lang, cx);
            }
            "voice" => {
                return render_voice_bubble(store, idx, msg, att, pal, lang, cx);
            }
            "location" => {
                let (sav, sname, _) = sender_avatar_for_msg(
                    store.read(cx),
                    msg,
                    is_group,
                    thread_av,
                    thread_name,
                    member_index,
                );
                return render_location_bubble(store, att, &sav, &sname, pal, lang, cx);
            }
            "link" => {
                let target_url = if !att.href.trim().is_empty() {
                    att.href.trim()
                } else {
                    att.url.trim()
                };
                if !target_url.is_empty() {
                    let link_w = 340.0f32.min(inner_text_max_w);
                    let mut col = div()
                        .w(px(link_w))
                        .max_w_full()
                        .min_w(px(0.0))
                        .overflow_hidden()
                        .flex()
                        .flex_col()
                        .gap(px(4.0));
                    if !msg.text.trim().is_empty()
                        && !is_placeholder_text(&msg.text)
                        && !api::looks_like_raw_json(&msg.text)
                    {
                        col = col.child(render_mention_rich_text(
                            store,
                            &msg.text,
                            &msg.mentions,
                            member_index,
                            font_px,
                            link_w,
                            pal.text,
                            pal,
                            idx,
                            cx,
                        ));
                    }
                    col = col.child(render_link_preview_card(
                        store,
                        target_url,
                        Some(&att.title),
                        Some(&att.detail),
                        Some(&att.thumb),
                        pal,
                        cx,
                    ));
                    return col.into_any_element();
                }
            }
            "contact" => {
                return render_contact_bubble(store, msg, att, pal, lang, cx);
            }
            "bank" => {
                return render_zinstant_bank_bubble(store, att, pal, lang, cx);
            }
            "call" => {
                return render_call_bubble(store, msg, att, is_group, pal, lang);
            }
            _ => {}
        }
    }

    if let Some(blocks) = copy_code::blocks(
        store, &msg.text, &msg.mentions, member_index, font_px, inner_text_max_w, pal, idx, cx,
    ) {
        let mut col = div()
            .max_w(px(inner_text_max_w))
            .min_w(px(0.0))
            .flex()
            .flex_col()
            .gap(px(4.0))
            .child(blocks);
        let plain = crate::message_code::prose(&msg.text);
        if let Some(bank) = parse_bank_syntax(&plain) {
            col = col.child(render_bank_card(store, &bank, pal, lang, cx));
        } else if let Some(first_url) = extract_first_url(&plain) {
            col = col.child(render_link_preview_card(
                store,
                &first_url,
                None,
                None,
                None,
                pal,
                cx,
            ));
        }
        return col.into_any_element();
    }

    // 7. ZStyle / RTF Document (`m.rtf`)
    if let Some(doc) = msg.rtf.as_ref().filter(|d| d.is_renderable()) {
        return render_rtf_document(store, doc, font_px, inner_text_max_w, pal, lang, idx, cx);
    }

    // 8. Văn bản thường + @mentions + Zalo emoji sprites + link clickable + link preview + bank card
    let text = if msg.text.trim().is_empty()
        || (!msg.kind.is_empty() && msg.kind != "webchat" && api::looks_like_raw_json(&msg.text))
    {
        if msg.kind.is_empty() {
            t(lang, "[Tin nhắn]", "[Message]").to_string()
        } else {
            kind_fallback_text(&msg.kind)
        }
    } else {
        msg.text.clone()
    };

    let decor_active = decor_class_of(&msg.raw).is_some();
    let eff_font_px = if decor_active {
        (font_px + 2.5).min(20.0)
    } else {
        font_px
    };
    let mut col = div()
        .max_w(px(inner_text_max_w))
        .min_w(px(0.0))
        .flex()
        .flex_col()
        .gap(px(4.0))
        .when(decor_active, |el| el.font_weight(FontWeight::SEMIBOLD));
    col = col.child(render_mention_rich_text(
        store,
        &text,
        &msg.mentions,
        member_index,
        eff_font_px,
        inner_text_max_w,
        pal.text,
        pal,
        idx,
        cx,
    ));

    let plain = crate::message_code::prose(&text);
    if let Some(bank) = parse_bank_syntax(&plain) {
        col = col.child(render_bank_card(store, &bank, pal, lang, cx));
    } else if let Some(first_url) = extract_first_url(&plain) {
        col = col.child(render_link_preview_card(
            store,
            &first_url,
            None,
            None,
            None,
            pal,
            cx,
        ));
    }

    col.into_any_element()
}

// ---------------------------------------------------------------------------
// Tin thu hồi (`chat.undo` / `recall`)
// ---------------------------------------------------------------------------

fn render_recalled_bubble(
    store: &Entity<AppStore>,
    msg: &api::Message,
    pal: Palette,
    lang: Lang,
    font_px: f32,
    max_inner_w: f32,
    cx: &mut App,
) -> AnyElement {
    let orig = recalled_orig_text(msg);
    let orig_media = recalled_orig_media(msg);
    let key = if !msg.id.is_empty() {
        msg.id.clone()
    } else {
        format!("ts-{}", msg.ts)
    };
    let is_open = recalled_expanded()
        .read()
        .map(|s| s.contains(&key))
        .unwrap_or(false);

    let mut top = div()
        .flex()
        .items_center()
        .gap(px(6.0))
        .text_size(px((font_px - 1.0).max(12.0)))
        .italic()
        .text_color(if super::wallpaper::visible(store.read(cx)) { pal.text2 } else { pal.muted })
        .child(icon(IconKind::Refresh, 12.5, pal.faint))
        .child(t(lang, "Tin nhắn đã được thu hồi", "Message recalled"));

    if orig.is_some() || orig_media.is_some() {
        let k = key.clone();
        let st = store.clone();
        let seed = hash_u64(&key);
        top = top.child(
            div()
                .id(ElementId::Name(SharedString::from(format!("rec-tog-{seed:x}"))))
                .px(px(6.0))
                .py(px(1.5))
                .rounded(px(6.0))
                .bg(pal.accent_soft)
                .text_size(px(11.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(pal.accent_fg)
                .cursor_pointer()
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(move |_, _, cx| {
                    cx.stop_propagation();
                    if let Ok(mut set) = recalled_expanded().write() {
                        if !set.remove(&k) {
                            set.insert(k.clone());
                        }
                    }
                    st.update(cx, |_, cx| cx.notify());
                })
                .child(if is_open {
                    t(lang, "Ẩn gốc", "Hide original")
                } else {
                    t(lang, "Xem gốc", "View original")
                }),
        );
    }

    let mut wrap = div().flex().flex_col().gap(px(4.0)).child(top);
    if is_open {
        let mut orig_box = div()
            .p(px(7.0))
            .rounded(px(8.0))
            .bg(pal.surface2)
            .border_1()
            .border_color(pal.border)
            .flex()
            .flex_col()
            .gap(px(6.0));
        let mut has_body = false;

        if let Some((media_url, thumb_url, is_video)) = orig_media {
            let preview_w = (max_inner_w - 16.0).clamp(140.0, 220.0);
            let preview_h = 156.0f32;
            let st_lb = store.clone();
            let u_open = media_url.clone();
            let t_open = thumb_url.clone();
            let seed = hash_u64(&format!("rec-media:{key}"));
            let mut media_btn = div()
                .id(ElementId::Name(SharedString::from(format!("rec-med-{seed:x}"))))
                .relative()
                .w(px(preview_w))
                .h(px(preview_h))
                .rounded(px(8.0))
                .overflow_hidden()
                .cursor_pointer()
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(move |_, _, cx| {
                    cx.stop_propagation();
                    let item = LightboxItem::media(u_open.clone(), t_open.clone(), is_video);
                    chat_actions::open_media_lightbox(st_lb.clone(), item, cx);
                })
                .child(render_async_img(
                    store,
                    &thumb_url,
                    480,
                    0,
                    preview_w,
                    preview_h,
                    8.0,
                    pal,
                    cx,
                ));
            if is_video {
                media_btn = media_btn.child(
                    div()
                        .absolute()
                        .inset_0()
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(
                            div()
                                .size(px(34.0))
                                .rounded_full()
                                .bg(hexa(0x000000, 0.56))
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(icon(IconKind::Play, 15.0, hex(0xffffff))),
                        ),
                );
            }
            orig_box = orig_box.child(media_btn);
            has_body = true;
        }

        if let Some(orig_txt) = orig {
            let is_media_placeholder = has_body
                && matches!(
                    orig_txt.trim(),
                    "[Ảnh]"
                        | "[Hình ảnh]"
                        | "[Ảnh đã thu hồi]"
                        | "[Recalled photo]"
                        | "[Video]"
                        | "[Video đã thu hồi]"
                        | "[Recalled video]"
                        | "[GIF]"
                );
            if !is_media_placeholder {
                orig_box = orig_box.child(render_bubble_rich_text(
                    store,
                    &orig_txt,
                    (font_px - 1.0).max(12.0),
                    (max_inner_w - 16.0).max(140.0),
                    pal.text2,
                    pal,
                    cx,
                ));
                has_body = true;
            }
        }

        if has_body {
            wrap = wrap.child(orig_box);
        }
    }
    wrap.into_any_element()
}

// ---------------------------------------------------------------------------
// Sticker & Cụm Sticker (120Hz animated sprite qua media_cache)
// ---------------------------------------------------------------------------

fn render_sticker_cluster(
    store: &Entity<AppStore>,
    run: &[usize],
    pal: Palette,
    cx: &mut App,
) -> AnyElement {
    let items: Vec<(usize, i64, i64)> = {
        let s = store.read(cx);
        run.iter()
            .filter_map(|&k| {
                let m = s.messages.get(k)?;
                let (sid, cat) = m.sticker?;
                Some((k, sid, cat))
            })
            .collect()
    };

    let size_px = if items.len() > 1 { 108.0 } else { 132.0 };
    let mut wrap = div().flex().flex_wrap().items_end().gap(px(6.0));
    for (k, sid, cat) in items {
        let st = store.clone();
        let inst_key = format!("chat-{k}-{sid}");
        wrap = wrap.child(
            div()
                .id(ElementId::Name(SharedString::from(format!("stk-{k}-{sid}"))))
                .cursor_pointer()
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(move |_, _, cx| {
                    cx.stop_propagation();
                    if cat > 0 {
                        media_actions::open_sticker_pack_preview(st.clone(), cat, cx);
                    }
                })
                .child(render_sticker_img_interactive(
                    store, &inst_key, sid, size_px, pal, cx,
                )),
        );
    }
    wrap.into_any_element()
}

// ---------------------------------------------------------------------------
// Ảnh / GIF / Video đơn & Album nhiều ảnh
// ---------------------------------------------------------------------------

fn compute_media_box(
    dims: Option<(u32, u32)>,
    rot: u32,
    has_caption: bool,
    max_bubble_w: f32,
) -> (f32, f32) {
    let (mut w, mut h) = match dims {
        Some((dw, dh)) if dw > 0 && dh > 0 => (dw as f32, dh as f32),
        _ => (340.0, 255.0),
    };
    if m::rot_flipped(rot) {
        std::mem::swap(&mut w, &mut h);
    }
    let max_w = 380.0f32.min(max_bubble_w).max(180.0);
    // Ảnh dọc/cao (ảnh chụp màn hình, infographic, chân dung) cho hiển thị cao tự nhiên tối đa 560px thay vì bị nén lùn.
    let max_h = if h > w * 1.25 { 560.0f32 } else { 440.0f32 };
    let min_w = (if has_caption { 240.0f32 } else { 140.0f32 }).min(max_w);
    let scale = (max_w / w).min(max_h / h);
    let mut sw = (w * scale).min(max_w);
    let mut sh = (h * scale).min(max_h);
    if sw < min_w {
        let up = min_w / sw.max(1.0);
        sw = min_w;
        sh = (sh * up).min(max_h);
    }
    (sw.clamp(min_w, max_w).round(), sh.clamp(100.0, max_h).round())
}

#[allow(clippy::too_many_arguments)]
fn render_media_bubble(
    store: &Entity<AppStore>,
    msg: &api::Message,
    att: &api::Attachment,
    caption: &str,
    member_index: &api::GroupMemberIndex,
    msg_idx: usize,
    bubble_max_w: f32,
    pal: Palette,
    lang: Lang,
    font_px: f32,
    cx: &mut App,
) -> AnyElement {
    let ms = m::media_src(&att.kind, &att.thumb, &att.url, &att.href);
    let is_video = att.kind == "video" || ms.video;
    let is_gif = att.kind == "gif";
    let is_doodle = msg.kind == "chat.doodle";
    let thumb_url = if is_video && !ms.poster.is_empty() {
        ms.poster.clone()
    } else if !ms.preview.is_empty() {
        ms.preview.clone()
    } else if !ms.full.is_empty() {
        ms.full.clone()
    } else if !att.thumb.trim().is_empty() {
        att.thumb.trim().to_string()
    } else if !att.url.trim().is_empty() {
        att.url.trim().to_string()
    } else {
        att.href.trim().to_string()
    };
    let full_url = if !ms.full.is_empty() {
        ms.full.clone()
    } else {
        thumb_url.clone()
    };
    let rot = {
        let s = store.read(cx);
        s.media_rot
            .get(&full_url)
            .or_else(|| s.media_rot.get(&thumb_url))
            .copied()
            .unwrap_or(0)
    };
    let has_caption = !caption.trim().is_empty() && !is_placeholder_text(caption);
    let width_hint = if is_video { 480 } else { 960 };
    let loaded_img =
        crate::ui::common::request_image_for_store(store, &thumb_url, width_hint, rot, cx);
    let raw_dims = m::media_dims(&msg.raw);
    let natural_dims = loaded_img
        .as_ref()
        .map(|im| {
            let sz = im.size(0);
            (sz.width.0.max(1) as u32, sz.height.0.max(1) as u32)
        })
        .or(raw_dims);
    let is_hd = !is_video
        && !is_gif
        && !is_doodle
        && raw_dims
            .or(natural_dims)
            .is_some_and(|(dw, dh)| dw >= 1200 || dh >= 1200);
    let (w, h) = compute_media_box(natural_dims, rot, has_caption, bubble_max_w);
    let seed = hash_u64(&format!("{}-{}", msg.id, full_url));
    let st = store.clone();
    let click_item = LightboxItem::media(full_url.clone(), thumb_url.clone(), is_video);

    // Áp bo góc trực tiếp lên texture `img` (GPUI `overflow_hidden` chỉ cắt khung chữ nhật):
    // ảnh lẻ không caption bo đủ 4 góc 13px; ảnh có caption bên dưới bo 2 góc trên 13px ăn khớp viền bong bóng 14px.
    let r_top = px(13.0);
    let r_bot = if has_caption { px(0.0) } else { px(13.0) };

    let img_body: AnyElement = if let Some(arc_img) = loaded_img {
        if is_gif && !is_video && arc_img.frame_count() > 1 {
            chat_gif::ChatGif {
                image: arc_img,
                corners: gpui::Corners {
                    top_left: r_top,
                    top_right: r_top,
                    bottom_left: r_bot,
                    bottom_right: r_bot,
                },
            }
            .into_any_element()
        } else if is_doodle {
            // Hình vẽ tay (PNG nền trong suốt): lót nền giấy trắng + Contain để nét vẽ đen
            // luôn rõ nét ở Dark mode và không bị cắt mất mép nét vẽ.
            div()
                .w(px(w))
                .h(px(h))
                .p(px(6.0))
                .rounded_tl(r_top)
                .rounded_tr(r_top)
                .rounded_bl(r_bot)
                .rounded_br(r_bot)
                .bg(hex(0xffffff))
                .flex()
                .items_center()
                .justify_center()
                .child(
                    img(ImageSource::Render(arc_img))
                        .w_full()
                        .h_full()
                        .object_fit(ObjectFit::Contain),
                )
                .into_any_element()
        } else {
            img(ImageSource::Render(arc_img))
                .w(px(w))
                .h(px(h))
                .rounded_tl(r_top)
                .rounded_tr(r_top)
                .rounded_bl(r_bot)
                .rounded_br(r_bot)
                .object_fit(ObjectFit::Cover)
                .into_any_element()
        }
    } else {
        div()
            .w(px(w))
            .h(px(h))
            .rounded_tl(r_top)
            .rounded_tr(r_top)
            .rounded_bl(r_bot)
            .rounded_br(r_bot)
            .bg(if is_doodle { hex(0xf8fafc) } else { pal.surface2 })
            .flex()
            .items_center()
            .justify_center()
            .child(icon(IconKind::Image, 24.0, pal.faint))
            .into_any_element()
    };

    let mut stage = div()
        .id(ElementId::Name(SharedString::from(format!("media-{seed:x}"))))
        .relative()
        .w(px(w))
        .h(px(h))
        .rounded_tl(r_top)
        .rounded_tr(r_top)
        .rounded_bl(r_bot)
        .rounded_br(r_bot)
        .overflow_hidden()
        .cursor_pointer()
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(move |_, _, cx| {
            cx.stop_propagation();
            chat_actions::open_media_lightbox(st.clone(), click_item.clone(), cx);
        })
        .child(img_body);

    if is_video {
        stage = stage
            .child(
                div()
                    .absolute()
                    .top_0()
                    .left_0()
                    .right_0()
                    .bottom_0()
                    .rounded_tl(r_top)
                    .rounded_tr(r_top)
                    .rounded_bl(r_bot)
                    .rounded_br(r_bot)
                    .bg(hexa(0x000000, 0.24))
                    .hover(|s| s.bg(hexa(0x000000, 0.38)))
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        div()
                            .size(px(46.0))
                            .rounded_full()
                            .bg(hexa(0x070a10, 0.76))
                            .border_1()
                            .border_color(hexa(0xffffff, 0.38))
                            .shadow_md()
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(icon(IconKind::Play, 20.0, hex(0xffffff))),
                    ),
            )
            .child(
                div()
                    .absolute()
                    .top(px(8.0))
                    .left(px(8.0))
                    .px(px(6.0))
                    .py(px(2.0))
                    .rounded(px(6.0))
                    .bg(hexa(0x070a10, 0.72))
                    .text_size(px(10.5))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(hex(0xffffff))
                    .child("VIDEO"),
            );
    } else {
        stage = stage.child(
            div()
                .absolute()
                .top_0()
                .left_0()
                .right_0()
                .bottom_0()
                .rounded_tl(r_top)
                .rounded_tr(r_top)
                .rounded_bl(r_bot)
                .rounded_br(r_bot)
                .bg(gpui::transparent_black())
                .hover(|s| s.bg(hexa(0x000000, 0.12))),
        );
        if is_gif || is_hd || is_doodle {
            stage = stage.child(
                div()
                    .absolute()
                    .top(px(8.0))
                    .left(px(8.0))
                    .px(px(6.0))
                    .py(px(1.5))
                    .rounded(px(5.0))
                    .bg(hexa(0x070a10, 0.68))
                    .text_size(px(10.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(hex(0xffffff))
                    .child(if is_gif {
                        "GIF"
                    } else if is_doodle {
                        t(lang, "Vẽ tay", "Doodle")
                    } else {
                        "HD"
                    }),
            );
        }
    }

    let mut col = div().w(px(w)).flex().flex_col().child(stage);
    if has_caption {
        col = col.child(
            div()
                .w(px(w))
                .px(px(12.0))
                .pt(px(9.0))
                .pb(px(2.0))
                .child(render_mention_rich_text(
                    store,
                    caption,
                    &msg.mentions,
                    member_index,
                    font_px,
                    (w - 24.0).max(140.0),
                    pal.text,
                    pal,
                    msg_idx,
                    cx,
                )),
        );
    }
    col.into_any_element()
}

/// Chia chỉ số ảnh album thành các hàng luôn lấp đầy 100% chiều rộng khung,
/// tuyệt đối không còn khoảng trống đen thừa bên phải/dưới như `flex_wrap` lẻ cột.
fn album_row_plan(count: usize, first_is_wide: bool) -> Vec<(usize, f32)> {
    // Trả về danh sách `(số_ảnh_trong_hàng, chiều_cao_hàng_px)` tổng bằng `count`.
    match count {
        0 => Vec::new(),
        1 => vec![(1, 240.0)],
        2 => vec![(2, if first_is_wide { 186.0 } else { 236.0 })],
        3 => {
            if first_is_wide {
                // 1 ảnh ngang lớn trên + 2 ảnh đều nhau dưới
                vec![(1, 196.0), (2, 162.0)]
            } else {
                // 3 ảnh dọc/vuông xếp khít 1 hàng 3 cột đều nhau
                vec![(3, 174.0)]
            }
        }
        4 => vec![(2, 162.0), (2, 162.0)],
        5 => vec![(2, 164.0), (3, 128.0)],
        n => {
            let mut rows = Vec::new();
            let mut rem = n;
            // Nếu chia 3 dư 1 (vd. 7, 10 ảnh): ưu tiên 2 hàng 2 ảnh + các hàng 3 ảnh để không bao giờ lẻ 1 ô nhỏ.
            if rem % 3 == 1 && rem >= 4 {
                rows.push((2, 156.0));
                rows.push((2, 156.0));
                rem -= 4;
            } else if rem % 3 == 2 {
                rows.push((2, 156.0));
                rem -= 2;
            }
            while rem >= 3 {
                rows.push((3, 124.0));
                rem -= 3;
            }
            if rem > 0 {
                rows.push((rem, 156.0));
            }
            rows
        }
    }
}

fn open_bubble_menu(store: &Entity<AppStore>, msg_idx: usize, ev: &gpui::MouseDownEvent, cx: &mut App) {
    let x = logical(ev.position.x) as f64;
    let y = logical(ev.position.y) as f64;
    store.update(cx, |s, cx| {
        s.close_popovers();
        s.msg_menu = Some((msg_idx, x, y));
        s.menu_more = false;
        cx.notify();
    });
}

#[allow(clippy::too_many_arguments)]
fn render_photo_album(
    store: &Entity<AppStore>,
    photos: &[(usize, api::Message)],
    member_index: &api::GroupMemberIndex,
    msg_idx: usize,
    bubble_max_w: f32,
    pal: Palette,
    font_px: f32,
    cx: &mut App,
) -> AnyElement {
    let total_w: f32 = 368.0f32.min(bubble_max_w).max(200.0);
    const GAP: f32 = 2.0;

    let count = photos.len();
    let first_is_wide = photos
        .first()
        .and_then(|(_, pm)| m::media_dims(&pm.raw))
        .is_some_and(|(dw, dh)| dw > 0 && dh > 0 && (dw as f32) > (dh as f32) * 1.12);

    let row_plan = album_row_plan(count, first_is_wide);
    let mut grid = div()
        .w(px(total_w))
        .flex()
        .flex_col()
        .gap(px(GAP));

    let mut album_caption = String::new();
    let mut album_mentions: Vec<api::MentionSpan> = Vec::new();
    let mut cursor = 0usize;
    for (row_idx, (row_cols, row_h)) in row_plan.into_iter().enumerate() {
        if cursor >= count || row_cols == 0 {
            break;
        }
        let end = (cursor + row_cols).min(count);
        let actual_cols = end - cursor;
        let total_gap = GAP * (actual_cols.saturating_sub(1) as f32);
        let base_w = ((total_w - total_gap) / (actual_cols as f32)).floor();
        let mut used_w = 0.0f32;
        let mut row_el = div()
            .w(px(total_w))
            .flex()
            .items_center()
            .gap(px(GAP));

        for (ci, (tile_idx, pm)) in photos[cursor..end].iter().enumerate() {
            let pi = cursor + ci;
            let tile_w = if ci + 1 == actual_cols {
                (total_w - total_gap - used_w).max(base_w)
            } else {
                used_w += base_w;
                base_w
            };
            let cap = api::photo_caption_of(pm);
            if !cap.trim().is_empty() && !is_placeholder_text(&cap) {
                album_caption = cap;
                album_mentions = pm.mentions.clone();
            }
            let Some(att) = pm.attachment.as_ref() else {
                continue;
            };
            let ms = m::media_src(&att.kind, &att.thumb, &att.url, &att.href);
            let is_video = att.kind == "video" || ms.video;
            let thumb = if is_video && !ms.poster.is_empty() {
                ms.poster.clone()
            } else if !ms.preview.is_empty() {
                ms.preview.clone()
            } else if !ms.full.is_empty() {
                ms.full.clone()
            } else if !att.thumb.trim().is_empty() {
                att.thumb.trim().to_string()
            } else {
                att.url.trim().to_string()
            };
            let full = if !ms.full.is_empty() {
                ms.full.clone()
            } else {
                thumb.clone()
            };
            let rot = store
                .read(cx)
                .media_rot
                .get(&full)
                .copied()
                .unwrap_or(0);
            let item = LightboxItem::media(full.clone(), thumb.clone(), is_video);
            let st = store.clone();
            let seed = hash_u64(&format!("{}-{}-{}", pm.id, pi, full));

            // Bo 2 góc trên ngoài cùng của hàng đầu trực tiếp trên texture `img` để khớp đường bo 14px của cụm hình
            // (không bị lộ góc vuông 90° chồm ra ngoài bong bóng như GPUI scissor clip).
            let r_tl = if row_idx == 0 && ci == 0 {
                px(13.0)
            } else {
                px(0.0)
            };
            let r_tr = if row_idx == 0 && ci + 1 == actual_cols {
                px(13.0)
            } else {
                px(0.0)
            };
            let tile_img: AnyElement = if let Some(arc_img) =
                crate::ui::common::request_image_for_store(store, &thumb, 480, rot, cx)
            {
                img(ImageSource::Render(arc_img))
                    .w(px(tile_w))
                    .h(px(row_h))
                    .rounded_tl(r_tl)
                    .rounded_tr(r_tr)
                    .object_fit(ObjectFit::Cover)
                    .into_any_element()
            } else {
                div()
                    .w(px(tile_w))
                    .h(px(row_h))
                    .rounded_tl(r_tl)
                    .rounded_tr(r_tr)
                    .bg(pal.surface2)
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(icon(IconKind::Image, 20.0, pal.faint))
                    .into_any_element()
            };

            let tile_idx = *tile_idx;
            let menu_store = store.clone();
            let mut tile = div()
                .id(ElementId::Name(SharedString::from(format!("alb-{seed:x}"))))
                .relative()
                .w(px(tile_w))
                .h(px(row_h))
                .rounded_tl(r_tl)
                .rounded_tr(r_tr)
                .flex_shrink_0()
                .overflow_hidden()
                .cursor_pointer()
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_mouse_down(MouseButton::Right, move |ev, _, cx| {
                    cx.stop_propagation();
                    open_bubble_menu(&menu_store, tile_idx, ev, cx);
                })
                .on_click(move |_, _, cx| {
                    cx.stop_propagation();
                    chat_actions::open_media_lightbox(st.clone(), item.clone(), cx);
                })
                .child(tile_img);

            if is_video {
                tile = tile.child(
                    div()
                        .absolute()
                        .top_0()
                        .left_0()
                        .right_0()
                        .bottom_0()
                        .rounded_tl(r_tl)
                        .rounded_tr(r_tr)
                        .bg(hexa(0x000000, 0.25))
                        .hover(|s| s.bg(hexa(0x000000, 0.38)))
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(
                            div()
                                .size(px(34.0))
                                .rounded_full()
                                .bg(hexa(0x070a10, 0.74))
                                .border_1()
                                .border_color(hexa(0xffffff, 0.35))
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(icon(IconKind::Play, 15.0, hex(0xffffff))),
                        ),
                );
            } else {
                tile = tile.child(
                    div()
                        .absolute()
                        .top_0()
                        .left_0()
                        .right_0()
                        .bottom_0()
                        .rounded_tl(r_tl)
                        .rounded_tr(r_tr)
                        .bg(gpui::transparent_black())
                        .hover(|s| s.bg(hexa(0x000000, 0.12))),
                );
            }

            row_el = row_el.child(tile);
        }
        grid = grid.child(row_el);
        cursor = end;
    }

    let mut wrap = div().w(px(total_w)).flex().flex_col().child(grid);
    if !album_caption.is_empty() {
        wrap = wrap.child(
            div()
                .w(px(total_w))
                .px(px(12.0))
                .pt(px(9.0))
                .pb(px(2.0))
                .child(render_mention_rich_text(
                    store,
                    &album_caption,
                    &album_mentions,
                    member_index,
                    font_px,
                    (total_w - 24.0).max(140.0),
                    pal.text,
                    pal,
                    msg_idx,
                    cx,
                )),
        );
    }
    wrap.into_any_element()
}

// ---------------------------------------------------------------------------
// File Bubble (`share.file` & `chat.file` — sửa triệt để #0004 & #0007)
// ---------------------------------------------------------------------------

fn file_ext_label(title: &str, url: &str) -> String {
    let pick = |s: &str| {
        let base = s.split('?').next().unwrap_or(s);
        let seg = base.rsplit('/').next().unwrap_or(base);
        seg.rsplit_once('.')
            .map(|(_, e)| e.trim().to_ascii_uppercase())
            .filter(|e| !e.is_empty() && e.len() <= 5 && e.chars().all(|c| c.is_ascii_alphanumeric()))
    };
    pick(title)
        .or_else(|| pick(url))
        .unwrap_or_else(|| "FILE".to_string())
}

fn file_ext_color(ext: &str) -> Hsla {
    match ext {
        "PDF" => hex(0xdc2626),
        "DOC" | "DOCX" | "MD" | "TXT" | "RTF" => hex(0x2563eb),
        "XLS" | "XLSX" | "CSV" => hex(0x16a34a),
        "PPT" | "PPTX" | "ZIP" | "RAR" | "7Z" => hex(0xea580c),
        "PNG" | "JPG" | "JPEG" | "WEBP" | "GIF" | "SVG" => hex(0x7c3aed),
        _ => hex(0x0891b2),
    }
}

fn ensure_local_file_lookup(store: &Entity<AppStore>, title: &str, url: &str, cx: &mut App) {
    let key = if !url.is_empty() {
        url.to_string()
    } else {
        title.to_string()
    };
    if key.is_empty() {
        return;
    }
    let already = file_disk_checked()
        .read()
        .map(|s| s.contains(&key))
        .unwrap_or(true);
    if already {
        return;
    }
    if let Ok(mut set) = file_disk_checked().write() {
        if !set.insert(key.clone()) {
            return;
        }
    }
    let title_bg = title.to_string();
    let url_bg = url.to_string();
    let weak = store.downgrade();
    cx.spawn(async move |cx: &mut AsyncApp| {
        if let Ok(Some(path)) =
            spawn_bg(async move { api::lookup_saved_file(&title_bg, &url_bg).await }).await
        {
            if !path.is_empty() {
                let _ = weak.update(cx, |s, cx| {
                    s.saved_files.insert(key, path);
                    cx.notify();
                });
            }
        }
    })
    .detach();
}

#[allow(clippy::too_many_arguments)]
fn render_file_bubble(
    store: &Entity<AppStore>,
    idx: usize,
    _msg: &api::Message,
    att: &api::Attachment,
    inner_text_max_w: f32,
    pal: Palette,
    lang: Lang,
    cx: &mut App,
) -> AnyElement {
    let is_folder = att.is_folder;
    let url = if att.href.trim().is_empty() {
        att.url.trim().to_string()
    } else {
        att.href.trim().to_string()
    };
    let name = m::file_name_hint("file", &att.title, &url);
    let ext = file_ext_label(&att.title, &url);
    let badge_bg = if is_folder {
        hex(0xf59e0b)
    } else {
        file_ext_color(&ext)
    };
    let size = fmt_size(att.size);
    let folder_meta_prefix = if is_folder && att.file_count > 0 {
        let count_lbl = if lang.is_en() {
            if att.file_count == 1 {
                "1 file".to_string()
            } else {
                format!("{} files", att.file_count)
            }
        } else {
            format!("{} tệp", att.file_count)
        };
        if size.is_empty() {
            count_lbl
        } else {
            format!("{count_lbl} · {size}")
        }
    } else {
        size.clone()
    };
    let savable = !url.is_empty();

    let (local_path, is_downloading) = {
        let s = store.read(cx);
        let lp = s
            .saved_files
            .get(&url)
            .or_else(|| s.saved_files.get(&att.title))
            .cloned()
            .filter(|p| !p.trim().is_empty())
            .unwrap_or_default();
        let dl = !url.is_empty() && s.downloading_files.contains(&url);
        (lp, dl)
    };
    if local_path.is_empty() {
        ensure_local_file_lookup(store, &att.title, &url, cx);
    }

    let has_local = !local_path.is_empty();
    let status_text = if is_downloading {
        if is_folder {
            t(lang, "Đang tải & giải nén thư mục…", "Downloading & extracting folder…").to_string()
        } else {
            t(lang, "Đang tải về máy…", "Downloading…").to_string()
        }
    } else if has_local {
        let open_hint = if is_folder {
            t(lang, "Đã có trên máy — bấm để mở thư mục", "Available locally — click to open folder")
        } else {
            t(lang, "Đã tải — bấm để mở", "Downloaded — click to open")
        };
        if folder_meta_prefix.is_empty() {
            open_hint.to_string()
        } else {
            format!("{folder_meta_prefix} · {open_hint}")
        }
    } else if !savable {
        if folder_meta_prefix.is_empty() {
            t(
                lang,
                "Tệp không còn tồn tại trên máy chủ",
                "File no longer available on server",
            )
            .to_string()
        } else {
            format!(
                "{folder_meta_prefix} · {}",
                t(lang, "không còn link tải", "download link expired")
            )
        }
    } else if is_folder {
        let hint = t(lang, "Thư mục — bấm để mở", "Folder — click to open");
        if folder_meta_prefix.is_empty() {
            hint.to_string()
        } else {
            format!("{folder_meta_prefix} · {hint}")
        }
    } else if size.is_empty() {
        t(
            lang,
            "Tệp đính kèm — bấm để tải & mở",
            "Attachment — click to download & open",
        )
        .to_string()
    } else {
        size
    };

    let mut wrap = div()
        .w(px(304.0f32.min(inner_text_max_w)))
        .max_w_full()
        .flex()
        .flex_col()
        .gap(px(6.0));

    // Ảnh xem trước kèm file (nếu có)
    if !att.thumb.trim().is_empty() {
        let st_lb = store.clone();
        let thumb_u = att.thumb.clone();
        wrap = wrap.child(
            div()
                .id(ElementId::Name(SharedString::from(format!("fthumb-{idx}"))))
                .cursor_pointer()
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(move |_, _, cx| {
                    cx.stop_propagation();
                    chat_actions::open_media_lightbox(
                        st_lb.clone(),
                        LightboxItem::photo(thumb_u.clone()),
                        cx,
                    );
                })
                .child(render_async_img(
                    store,
                    &att.thumb,
                    320,
                    0,
                    290.0,
                    124.0,
                    8.0,
                    pal,
                    cx,
                )),
        );
    }

    let st_open = store.clone();
    let u_open = url.clone();
    let n_open = name.clone();
    let lp_open = local_path.clone();
    let raw_file_title = if att.title.trim().is_empty() {
        name.clone()
    } else {
        att.title.clone()
    };
    let full_file_title = if is_folder {
        crate::app::folder_zip::safe_folder_display_name(&raw_file_title)
    } else {
        raw_file_title
    };
    let full_title_tip = full_file_title.clone();

    let mut card = div()
        .id(ElementId::Name(SharedString::from(format!("file-row-{idx}"))))
        .w_full()
        .p(px(9.0))
        .rounded(px(11.0))
        .bg(if pal.is_dark {
            hexa(0x0b0f17, 0.55)
        } else {
            pal.surface2
        })
        .border_1()
        .border_color(if has_local {
            hexa(0x22c55e, 0.35)
        } else {
            pal.border_strong
        })
        .flex()
        .items_center()
        .gap(px(10.0))
        .tooltip(move |window, cx| Tooltip::new(full_title_tip.clone()).build(window, cx))
        .when(has_local || savable, |el| {
            el.cursor_pointer()
                .hover(move |s| s.border_color(pal.accent2))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(move |_, _, cx| {
                    cx.stop_propagation();
                    if is_folder {
                        chat_actions::open_or_download_folder(
                            st_open.clone(),
                            u_open.clone(),
                            n_open.clone(),
                            lp_open.clone(),
                            cx,
                        );
                    } else {
                        chat_actions::open_or_download_file(
                            st_open.clone(),
                            u_open.clone(),
                            n_open.clone(),
                            lp_open.clone(),
                            true,
                            cx,
                        );
                    }
                })
        })
        .child({
            let badge = div()
                .size(px(38.0))
                .rounded(px(9.0))
                .bg(badge_bg)
                .flex()
                .items_center()
                .justify_center()
                .flex_shrink_0();
            if is_folder {
                badge.child(icon(IconKind::Folder, 20.0, hex(0xffffff)))
            } else {
                badge
                    .text_size(px(10.5))
                    .font_weight(FontWeight::BOLD)
                    .text_color(hex(0xffffff))
                    .child(ext)
            }
        })
        .child(
            div()
                .flex_1()
                .min_w(px(0.0))
                .flex()
                .flex_col()
                .gap(px(2.0))
                .child(
                    div()
                        .text_size(px(13.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(pal.text)
                        .truncate()
                        .child(full_file_title),
                )
                .child(
                    div()
                        .text_size(px(11.0))
                        .text_color(if is_downloading {
                            pal.accent_fg
                        } else if has_local {
                            pal.green
                        } else {
                            pal.muted
                        })
                        .truncate()
                        .child(status_text),
                ),
        );

    let mut acts = div().flex().items_center().gap(px(4.0)).flex_shrink_0();
    if has_local {
        let lp = local_path.clone();
        let lp_dir = local_path.clone();
        acts = acts
            .child(
                div()
                    .id(ElementId::Name(SharedString::from(format!("file-open-{idx}"))))
                    .size(px(28.0))
                    .rounded(px(7.0))
                    .bg(pal.surface3)
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .hover(move |s| s.bg(pal.accent_soft))
                    .tooltip(move |window, cx| {
                        Tooltip::new(if is_folder {
                            t(lang, "Mở thư mục", "Open folder")
                        } else {
                            t(lang, "Mở tệp", "Open file")
                        })
                        .build(window, cx)
                    })
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(move |_, _, cx| {
                        cx.stop_propagation();
                        crate::app::open_local(&lp);
                    })
                    .child(icon(IconKind::ExternalLink, 14.0, pal.green)),
            )
            .child(
                div()
                    .id(ElementId::Name(SharedString::from(format!("file-folder-{idx}"))))
                    .size(px(28.0))
                    .rounded(px(7.0))
                    .bg(pal.surface3)
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .hover(move |s| s.bg(pal.accent_soft))
                    .tooltip(move |window, cx| {
                        Tooltip::new(t(lang, "Mở trong thư mục", "Open in folder"))
                            .build(window, cx)
                    })
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(move |_, _, cx| {
                        cx.stop_propagation();
                        crate::app::reveal_in_folder(&lp_dir);
                    })
                    .child(icon(IconKind::Folder, 14.0, pal.text2)),
            );
    } else if savable {
        let st_dl = store.clone();
        let u_dl = url.clone();
        let n_dl = name.clone();
        acts = acts.child(
            div()
                .id(ElementId::Name(SharedString::from(format!("file-dl-{idx}"))))
                .size(px(28.0))
                .rounded(px(7.0))
                .bg(pal.surface3)
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .hover(move |s| s.bg(pal.accent_soft))
                .tooltip(move |window, cx| {
                    Tooltip::new(if is_folder {
                        t(lang, "Tải & mở thư mục", "Download & open folder")
                    } else {
                        t(lang, "Tải xuống", "Download")
                    })
                    .build(window, cx)
                })
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(move |_, _, cx| {
                    cx.stop_propagation();
                    if !is_downloading {
                        if is_folder {
                            chat_actions::open_or_download_folder(
                                st_dl.clone(),
                                u_dl.clone(),
                                n_dl.clone(),
                                String::new(),
                                cx,
                            );
                        } else {
                            chat_actions::open_or_download_file(
                                st_dl.clone(),
                                u_dl.clone(),
                                n_dl.clone(),
                                String::new(),
                                false,
                                cx,
                            );
                        }
                    }
                })
                .child(icon(
                    if is_downloading {
                        IconKind::Sync
                    } else {
                        IconKind::Download
                    },
                    14.0,
                    pal.accent_fg,
                )),
        );
    }

    card = card.child(acts);
    wrap.child(card).into_any_element()
}

// ---------------------------------------------------------------------------
// Voice Bubble (waveform + duration + phát âm thanh native)
// ---------------------------------------------------------------------------

const VOICE_WAVE_BARS: usize = 18;

fn voice_bar_fill(elapsed: Duration, total: Duration, index: usize) -> f32 {
    if total.is_zero() {
        return 0.0;
    }
    let progress = (elapsed.as_secs_f32() / total.as_secs_f32()).clamp(0.0, 1.0);
    (progress * VOICE_WAVE_BARS as f32 - index as f32).clamp(0.0, 1.0)
}

fn voice_waveform_heights(msg: &api::Message) -> [f32; VOICE_WAVE_BARS] {
    let samples = serde_json::from_str::<Value>(&msg.raw)
        .ok()
        .and_then(|content| {
            let params = match content.get("params")? {
                Value::String(s) => serde_json::from_str::<Value>(s).ok()?,
                v @ Value::Object(_) => v.clone(),
                _ => return None,
            };
            let samples: Vec<f32> = params
                .get("waveformSamples")?
                .as_array()?
                .iter()
                .take(512)
                .map(|v| {
                    v.as_f64()
                        .filter(|n| n.is_finite() && *n <= f32::MAX as f64)
                        .unwrap_or(0.0)
                        .max(0.0) as f32
                })
                .collect();
            (!samples.is_empty()).then_some(samples)
        });
    if let Some(samples) = samples {
        let peak = samples.iter().copied().fold(0.0, f32::max);
        if peak == 0.0 {
            return [6.0; VOICE_WAVE_BARS];
        }
        return std::array::from_fn(|i| {
            let start = i * samples.len() / VOICE_WAVE_BARS;
            let end = ((i + 1) * samples.len())
                .div_ceil(VOICE_WAVE_BARS)
                .min(samples.len());
            let level = samples[start..end].iter().copied().fold(0.0, f32::max);
            6.0 + 16.0 * (level / peak)
        });
    }
    let seed = hash_u64(&format!("{}-{}", msg.id, msg.ts));
    std::array::from_fn(|i| 6.0 + ((seed.wrapping_mul(31).wrapping_add(i as u64 * 17)) % 16) as f32)
}

fn render_voice_bubble(
    store: &Entity<AppStore>,
    idx: usize,
    msg: &api::Message,
    att: &api::Attachment,
    pal: Palette,
    lang: Lang,
    cx: &mut App,
) -> AnyElement {
    let url = if !att.href.trim().is_empty() {
        att.href.trim().to_string()
    } else {
        att.url.trim().to_string()
    };
    let dur = voice_duration(msg);
    let is_playing =
        !url.is_empty() && store.read(cx).playing_voice_url.as_deref() == Some(url.as_str());
    let elapsed = if is_playing {
        store
            .read(cx)
            .playing_voice_started_at
            .map(|started| started.elapsed())
            .unwrap_or_default()
    } else {
        Duration::ZERO
    };
    let total = Duration::from_millis(voice_duration_ms(msg).max(0) as u64);
    let dur_label = if dur > 0 && is_playing {
        format!(
            "{} / {}",
            mmss((elapsed.as_secs() as i64).min(dur)),
            mmss(dur)
        )
    } else if dur > 0 {
        mmss(dur)
    } else if is_playing {
        mmss(elapsed.as_secs() as i64)
    } else {
        t(lang, "Thoại", "Voice").to_string()
    };

    let st = store.clone();
    let play_url = url.clone();
    let msg_id = msg.id.clone();

    let mut wave = div().flex().items_center().gap(px(2.5)).h(px(24.0));
    for (i, height) in voice_waveform_heights(msg).into_iter().enumerate() {
        let fill = voice_bar_fill(elapsed, total, i);
        wave = wave.child(
            div()
                .relative()
                .overflow_hidden()
                .w(px(3.0))
                .h(px(height))
                .rounded_full()
                .bg(pal.faint)
                .child(
                    div()
                        .absolute()
                        .top_0()
                        .left_0()
                        .h_full()
                        .w(px(3.0 * fill))
                        .bg(pal.accent2),
                ),
        );
    }

    div()
        .id(ElementId::Name(SharedString::from(format!("voice-{idx}"))))
        .flex()
        .items_center()
        .gap(px(10.0))
        .min_w(px(200.0))
        .py(px(2.0))
        .child(
            div()
                .id(ElementId::Name(SharedString::from(format!(
                    "voice-btn-{idx}"
                ))))
                .size(px(34.0))
                .rounded_full()
                .bg(pal.accent)
                .flex()
                .items_center()
                .justify_center()
                .flex_shrink_0()
                .cursor_pointer()
                .hover(move |s| s.bg(pal.accent2))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(move |_, _, cx| {
                    cx.stop_propagation();
                    if play_url.is_empty() {
                        st.update(cx, |s, cx| {
                            s.show_toast(
                                t(
                                    lang,
                                    "Không tìm thấy tệp âm thanh",
                                    "Voice audio URL unavailable",
                                ),
                                true,
                                cx,
                            );
                        });
                        return;
                    }
                    let currently_playing =
                        st.read(cx).playing_voice_url.as_deref() == Some(play_url.as_str());
                    if currently_playing {
                        system::sound::stop_preview();
                        st.update(cx, |s, cx| {
                            s.playing_voice_url = None;
                            s.playing_voice_started_at = None;
                            cx.notify();
                        });
                    } else {
                        system::sound::stop_preview();
                        let u_target = play_url.clone();
                        let request = st.update(cx, |s, cx| {
                            s.playing_voice_request = s.playing_voice_request.wrapping_add(1);
                            s.playing_voice_url = Some(u_target.clone());
                            s.playing_voice_started_at = None;
                            cx.notify();
                            s.playing_voice_request
                        });
                        let st_bg = st.clone();
                        let session_gen = st.read(cx).session_gen;
                        let u_dl = play_url.clone();
                        let u_timer = play_url.clone();
                        // Để kho media giữ đuôi từ URL; VoiceSource::prepare sẽ nhận diện định dạng theo magic bytes.
                        let hint =
                            format!("voice-{}", if msg_id.is_empty() { "clip" } else { &msg_id });
                        cx.spawn(async move |cx: &mut AsyncApp| {
                            let res = spawn_bg(async move {
                                let source = system::voice::VoiceSource::parse(&u_dl)?;
                                let path = api::save_media(&source.download_url, &hint).await?;
                                source.prepare(std::path::Path::new(&path))
                            })
                            .await;
                            match res {
                                Ok(Ok(clip)) => {
                                    let still_active = st_bg.read_with(cx, |s, _| {
                                        s.session_gen == session_gen
                                            && s.playing_voice_request == request
                                            && s.playing_voice_url.as_deref()
                                                == Some(u_timer.as_str())
                                    });
                                    if !still_active {
                                        return;
                                    }
                                    let clip_path = clip.path().to_path_buf();
                                    let play_res = spawn_bg(async move {
                                        tokio::task::spawn_blocking(move || {
                                            system::sound::play_preview_checked(&clip_path)
                                        })
                                        .await
                                        .unwrap_or_else(|e| Err(e.to_string()))
                                    })
                                    .await
                                    .unwrap_or_else(|e| Err(e.to_string()));
                                    let playback_gen = match play_res {
                                        Ok(gen) => gen,
                                        Err(err) => {
                                            st_bg.update(cx, |s, cx| {
                                                if s.session_gen != session_gen
                                                    || s.playing_voice_request != request
                                                    || s.playing_voice_url.as_deref()
                                                        != Some(u_timer.as_str())
                                                {
                                                    return;
                                                }
                                                s.playing_voice_url = None;
                                                s.playing_voice_started_at = None;
                                                s.show_toast(err, true, cx);
                                            });
                                            return;
                                        }
                                    };
                                    let still_active = st_bg.read_with(cx, |s, _| {
                                        s.session_gen == session_gen
                                            && s.playing_voice_request == request
                                            && s.playing_voice_url.as_deref()
                                                == Some(u_timer.as_str())
                                    });
                                    if !still_active {
                                        if system::sound::preview_generation() == playback_gen {
                                            system::sound::stop_preview();
                                        }
                                        return;
                                    }
                                    let started = std::time::Instant::now();
                                    st_bg.update(cx, |s, cx| {
                                        s.playing_voice_started_at = Some(started);
                                        cx.notify();
                                    });
                                    loop {
                                        cx.background_executor()
                                            .timer(Duration::from_millis(50))
                                            .await;
                                        let still_active = st_bg.read_with(cx, |s, _| {
                                            s.session_gen == session_gen
                                                && s.playing_voice_request == request
                                                && s.playing_voice_url.as_deref()
                                                    == Some(u_timer.as_str())
                                        });
                                        if !still_active {
                                            if system::sound::preview_generation() == playback_gen {
                                                system::sound::stop_preview();
                                            }
                                            break;
                                        }
                                        let running = system::sound::preview_generation()
                                            == playback_gen
                                            && system::sound::preview_is_playing();
                                        st_bg.update(cx, |s, cx| {
                                            if !running {
                                                s.playing_voice_url = None;
                                                s.playing_voice_started_at = None;
                                            }
                                            cx.notify();
                                        });
                                        if !running {
                                            break;
                                        }
                                    }
                                    drop(clip);
                                }
                                Ok(Err(e)) => {
                                    st_bg.update(cx, |s, cx| {
                                        if s.session_gen != session_gen
                                            || s.playing_voice_request != request
                                            || s.playing_voice_url.as_deref()
                                                != Some(u_timer.as_str())
                                        {
                                            return;
                                        }
                                        s.playing_voice_url = None;
                                        s.playing_voice_started_at = None;
                                        s.show_toast(e, true, cx);
                                    });
                                }
                                Err(e) => {
                                    st_bg.update(cx, |s, cx| {
                                        if s.session_gen != session_gen
                                            || s.playing_voice_request != request
                                            || s.playing_voice_url.as_deref()
                                                != Some(u_timer.as_str())
                                        {
                                            return;
                                        }
                                        s.playing_voice_url = None;
                                        s.playing_voice_started_at = None;
                                        s.show_toast(e.to_string(), true, cx);
                                    });
                                }
                            }
                        })
                        .detach();
                    }
                })
                .child(icon(
                    if is_playing {
                        IconKind::Pause
                    } else {
                        IconKind::Play
                    },
                    15.0,
                    pal.accent_ink,
                )),
        )
        .child(wave)
        .child(
            div()
                .text_size(px(12.0))
                .font_weight(FontWeight::MEDIUM)
                .min_w(px(72.0))
                .text_color(pal.text2)
                .child(dur_label),
        )
        .into_any_element()
}

// ---------------------------------------------------------------------------
// Location Bubble
// ---------------------------------------------------------------------------

fn render_location_bubble(
    store: &Entity<AppStore>,
    att: &api::Attachment,
    sender_avatar: &str,
    sender_name: &str,
    pal: Palette,
    lang: Lang,
    cx: &mut App,
) -> AnyElement {
    let maps_url = if !att.url.trim().is_empty() {
        att.url.clone()
    } else {
        format!(
            "https://www.google.com/maps/search/?api=1&query={}",
            urlencoding(&att.title)
        )
    };
    let map_src = if !att.thumb.trim().is_empty() {
        att.thumb.clone()
    } else if let Some((lat, lon)) = parse_lat_lon(att) {
        let (tx, ty) = lat_lon_to_tile(lat, lon, 15);
        format!("https://tile.openstreetmap.org/15/{tx}/{ty}.png")
    } else {
        String::new()
    };
    let pin_label = if sender_name.trim().is_empty() {
        t(lang, "Vị trí", "Location").to_string()
    } else {
        sender_name.to_string()
    };
    let seed = hash_u64(&maps_url);
    let open_u = maps_url.clone();
    let copy_addr = att.title.clone();
    let st_copy = store.clone();

    let mut stage = div()
        .id(ElementId::Name(SharedString::from(format!("loc-map-{seed:x}"))))
        .relative()
        .w(px(286.0))
        .h(px(142.0))
        .rounded(px(10.0))
        .overflow_hidden()
        .bg(pal.surface2)
        .cursor_pointer()
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(move |_, _, cx| {
            cx.stop_propagation();
            crate::app::open_external(&open_u);
        });

    if !map_src.is_empty() {
        stage = stage.child(render_async_img(
            store, &map_src, 320, 0, 286.0, 142.0, 10.0, pal, cx,
        ));
    }

    stage = stage
        .child(
            div()
                .absolute()
                .top_0()
                .left_0()
                .right_0()
                .bottom_0()
                .flex()
                .items_center()
                .justify_center()
                .child(
                    div()
                        .p(px(2.5))
                        .rounded_full()
                        .bg(pal.accent)
                        .shadow_md()
                        .child(render_avatar(
                            store,
                            sender_avatar,
                            &pin_label,
                            30.0,
                            false,
                            pal,
                            cx,
                        )),
                ),
        )
        .child(
            div()
                .absolute()
                .bottom(px(6.0))
                .right(px(6.0))
                .px(px(7.0))
                .py(px(2.5))
                .rounded_full()
                .bg(hexa(0x070a10, 0.72))
                .flex()
                .items_center()
                .gap(px(4.0))
                .text_size(px(10.5))
                .font_weight(FontWeight::MEDIUM)
                .text_color(hex(0xffffff))
                .child(icon(IconKind::MapPin, 11.0, hex(0xffffff)))
                .child("Google Maps"),
        );

    let open_u2 = maps_url;
    div()
        .w(px(286.0))
        .max_w_full()
        .flex()
        .flex_col()
        .gap(px(6.0))
        .child(stage)
        .child(
            div()
                .id(ElementId::Name(SharedString::from(format!("loc-meta-{seed:x}"))))
                .flex()
                .items_center()
                .justify_between()
                .gap(px(6.0))
                .cursor_pointer()
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(move |_, _, cx| {
                    cx.stop_propagation();
                    crate::app::open_external(&open_u2);
                })
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.0))
                        .flex()
                        .flex_col()
                        .gap(px(1.0))
                        .child(
                            div()
                                .text_size(px(13.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(pal.text)
                                .child(if att.title.trim().is_empty() {
                                    t(lang, "Vị trí đã chia sẻ", "Shared location").to_string()
                                } else {
                                    att.title.clone()
                                }),
                        )
                        .when(
                            !att.detail.is_empty()
                                && att.detail != att.title
                                && !api::looks_like_raw_json(&att.detail),
                            |el| {
                            el.child(
                                div()
                                    .text_size(px(11.0))
                                    .text_color(pal.muted)
                                    .truncate()
                                    .child(att.detail.clone()),
                            )
                        }),
                )
                .child(
                    div()
                        .id(ElementId::Name(SharedString::from(format!("loc-cp-{seed:x}"))))
                        .size(px(26.0))
                        .rounded(px(7.0))
                        .bg(pal.surface2)
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .hover(move |s| s.bg(pal.surface3))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(move |_, _, cx| {
                            cx.stop_propagation();
                            chat_actions::copy_text(st_copy.clone(), copy_addr.clone(), cx);
                        })
                        .child(icon(IconKind::Copy, 13.0, pal.muted)),
                ),
        )
        .into_any_element()
}

// ---------------------------------------------------------------------------
// Contact / Namecard Bubble
// ---------------------------------------------------------------------------

fn render_contact_bubble(
    store: &Entity<AppStore>,
    msg: &api::Message,
    att: &api::Attachment,
    pal: Palette,
    lang: Lang,
    cx: &mut App,
) -> AnyElement {
    let phone = att.detail.trim().to_string();
    let uid = att.href.trim().to_string();
    let qr_url = att.url.trim().to_string();
    let name = att.title.clone();
    let has_uid = !uid.is_empty() && uid != "0";
    let caption = {
        let c = msg.text.trim();
        if !c.is_empty()
            && !is_placeholder_text(c)
            && !api::looks_like_raw_json(c)
            && c != name.trim()
            && c != phone.as_str()
            && !c.starts_with("[Danh thiếp]")
            && c != "Danh thiếp"
        {
            c.to_string()
        } else {
            String::new()
        }
    };
    let seed = hash_u64(&format!("{}-{}-{}-{}", msg.id, name, uid, phone));

    let st_prof = store.clone();
    let uid_prof = uid.clone();
    let name_prof = name.clone();
    let thumb_prof = att.thumb.clone();
    let person_head = div()
        .id(ElementId::Name(SharedString::from(format!("vc-hd-{seed:x}"))))
        .flex_1()
        .min_w(px(0.0))
        .flex()
        .items_center()
        .gap(px(10.0))
        .when(has_uid, |el| {
            el.cursor_pointer()
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(move |_, _, cx| {
                    cx.stop_propagation();
                    social_actions::open_person_card(
                        st_prof.clone(),
                        api::GroupMember {
                            uid: uid_prof.clone(),
                            name: name_prof.clone(),
                            avatar: thumb_prof.clone(),
                            ..Default::default()
                        },
                        cx,
                    );
                })
        })
        .child(render_avatar(store, &att.thumb, &name, 46.0, false, pal, cx))
        .child(
            div()
                .flex_1()
                .min_w(px(0.0))
                .flex()
                .flex_col()
                .gap(px(2.0))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(4.0))
                        .text_size(px(10.5))
                        .text_color(pal.accent_fg)
                        .font_weight(FontWeight::MEDIUM)
                        .child(icon(IconKind::Contacts, 11.5, pal.accent_fg))
                        .child(t(lang, "Danh thiếp Zalo", "Zalo Contact")),
                )
                .child(
                    div()
                        .text_size(px(13.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(pal.text)
                        .truncate()
                        .child(name),
                )
                .when(!phone.is_empty(), |el| {
                    el.child(
                        div()
                            .text_size(px(12.0))
                            .text_color(pal.muted)
                            .child(phone.clone()),
                    )
                }),
        );

    let mut top = div().flex().items_center().gap(px(10.0)).child(person_head);

    if !qr_url.is_empty() {
        let st_qr = store.clone();
        let q = qr_url.clone();
        top = top.child(
            div()
                .id(ElementId::Name(SharedString::from(format!("vc-qr-{seed:x}"))))
                .cursor_pointer()
                .rounded(px(7.0))
                .bg(hex(0xffffff))
                .p(px(3.0))
                .border_1()
                .border_color(hexa(0x0f172a, 0.08))
                .flex_shrink_0()
                .tooltip(move |window, cx| {
                    Tooltip::new(t(lang, "Xem mã QR danh thiếp", "View contact QR code"))
                        .build(window, cx)
                })
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(move |_, _, cx| {
                    cx.stop_propagation();
                    chat_actions::open_media_lightbox(
                        st_qr.clone(),
                        LightboxItem::photo(q.clone()),
                        cx,
                    );
                })
                .child(render_async_img(store, &qr_url, 128, 0, 56.0, 56.0, 4.0, pal, cx)),
        );
    }

    let mut wrap = div()
        .w(px(292.0))
        .max_w_full()
        .flex()
        .flex_col()
        .gap(px(8.0))
        .child(top);

    if !caption.is_empty() {
        wrap = wrap.child(
            div()
                .text_size(px(12.5))
                .text_color(pal.text2)
                .child(caption),
        );
    }

    if !phone.is_empty() || has_uid {
        let mut acts = div()
            .flex()
            .items_center()
            .gap(px(6.0))
            .pt(px(8.0))
            .border_t_1()
            .border_color(pal.border);

        if !phone.is_empty() {
            let st_cp = store.clone();
            let p = phone;
            acts = acts.child(
                div()
                    .id(ElementId::Name(SharedString::from(format!("vc-cp-{seed:x}"))))
                    .flex_1()
                    .py(px(6.0))
                    .rounded(px(8.0))
                    .bg(pal.surface2)
                    .border_1()
                    .border_color(pal.border)
                    .flex()
                    .items_center()
                    .justify_center()
                    .gap(px(5.0))
                    .text_size(px(12.0))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(pal.text)
                    .cursor_pointer()
                    .hover(move |s| s.bg(pal.surface3))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(move |_, _, cx| {
                        cx.stop_propagation();
                        chat_actions::copy_text(st_cp.clone(), p.clone(), cx);
                    })
                    .child(icon(IconKind::Copy, 12.0, pal.text2))
                    .child(t(lang, "Sao chép SĐT", "Copy phone")),
            );
        }

        if has_uid {
            let st_chat = store.clone();
            let target = uid;
            let hint_name = (!att.title.trim().is_empty()).then(|| att.title.trim().to_string());
            let hint_avatar = (!att.thumb.trim().is_empty()).then(|| att.thumb.trim().to_string());
            acts = acts.child(
                div()
                    .id(ElementId::Name(SharedString::from(format!("vc-msg-{seed:x}"))))
                    .flex_1()
                    .py(px(6.0))
                    .rounded(px(8.0))
                    .bg(pal.accent)
                    .flex()
                    .items_center()
                    .justify_center()
                    .gap(px(5.0))
                    .text_size(px(12.0))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(pal.accent_ink)
                    .cursor_pointer()
                    .hover(move |s| s.bg(pal.accent2))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(move |_, _, cx| {
                        cx.stop_propagation();
                        chat_actions::open_direct_chat_with_hint(
                            st_chat.clone(),
                            target.clone(),
                            hint_name.clone(),
                            hint_avatar.clone(),
                            cx,
                        );
                    })
                    .child(icon(IconKind::Chat, 12.0, pal.accent_ink))
                    .child(t(lang, "Nhắn tin", "Message")),
            );
        }

        wrap = wrap.child(acts);
    }

    wrap.into_any_element()
}

// ---------------------------------------------------------------------------
// Bank Card Bubble (ZInstant `zinstant.bankcard` + QR chuyển khoản từ text)
// ---------------------------------------------------------------------------

fn render_zinstant_bank_bubble(
    store: &Entity<AppStore>,
    att: &api::Attachment,
    pal: Palette,
    lang: Lang,
    cx: &mut App,
) -> AnyElement {
    let fallback_parsed = parse_bank_syntax(&att.detail);
    match resolve_bankcard_for_store(store, &att.url, cx) {
        BankCardLoad::Ready(info) => render_bank_card(store, &info, pal, lang, cx),
        BankCardLoad::Loading => {
            if let Some(info) = fallback_parsed {
                return render_bank_card(store, &info, pal, lang, cx);
            }
            div()
                .w(px(286.0))
                .max_w_full()
                .p(px(10.0))
                .rounded(px(11.0))
                .bg(if pal.is_dark {
                    hexa(0x0b1628, 0.72)
                } else {
                    hex(0xeff6ff)
                })
                .border_1()
                .border_color(hexa(0x0068ff, if pal.is_dark { 0.30 } else { 0.22 }))
                .flex()
                .items_center()
                .gap(px(10.0))
                .child(
                    div()
                        .size(px(34.0))
                        .rounded(px(8.0))
                        .bg(pal.accent_soft)
                        .flex()
                        .items_center()
                        .justify_center()
                        .flex_shrink_0()
                        .text_size(px(11.0))
                        .font_weight(FontWeight::BOLD)
                        .text_color(pal.accent_fg)
                        .child("QR"),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.0))
                        .flex()
                        .flex_col()
                        .gap(px(2.0))
                        .child(
                            div()
                                .text_size(px(13.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(pal.text)
                                .child(t(lang, "Tài khoản ngân hàng", "Bank account")),
                        )
                        .child(
                            div()
                                .text_size(px(11.0))
                                .text_color(pal.muted)
                                .child(t(
                                    lang,
                                    "Đang tải thông tin chuyển khoản…",
                                    "Loading transfer details…",
                                )),
                        ),
                )
                .into_any_element()
        }
        BankCardLoad::Failed => {
            if let Some(info) = fallback_parsed {
                return render_bank_card(store, &info, pal, lang, cx);
            }
            let detail_txt = if !att.detail.trim().is_empty()
                && !api::looks_like_raw_json(att.detail.trim())
            {
                att.detail.trim().to_string()
            } else {
                t(
                    lang,
                    "Không tải được thẻ tài khoản (đã hết hạn hoặc lỗi mạng)",
                    "Could not load bank card details",
                )
                .to_string()
            };
            div()
                .w(px(286.0))
                .max_w_full()
                .p(px(10.0))
                .rounded(px(11.0))
                .bg(pal.surface2)
                .border_1()
                .border_color(pal.border_strong)
                .flex()
                .flex_col()
                .gap(px(3.0))
                .child(
                    div()
                        .text_size(px(13.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(pal.text)
                        .child(t(lang, "Tài khoản ngân hàng", "Bank account")),
                )
                .child(
                    div()
                        .text_size(px(11.5))
                        .text_color(pal.muted)
                        .child(detail_txt),
                )
                .into_any_element()
        }
    }
}

fn render_bank_card(
    store: &Entity<AppStore>,
    bank: &BankCardInfo,
    pal: Palette,
    lang: Lang,
    cx: &mut App,
) -> AnyElement {
    let qr_url = bank.bank_qr_url();
    let seed = hash_u64(&format!("{}-{}-{}", bank.bin, bank.account_no, bank.holder));
    let st_cp = store.clone();
    let st_cp_all = store.clone();
    let acc_copy = bank.account_no.clone();
    let full_copy = if bank.holder.trim().is_empty() {
        format!("{} {}", bank.short_name, bank.account_no)
    } else {
        format!("{} {} - {}", bank.short_name, bank.account_no, bank.holder.trim())
    };

    let card_bg = if pal.is_dark {
        linear_gradient(
            150.0,
            linear_color_stop(hexa(0x0c1b33, 0.92), 0.0),
            linear_color_stop(hexa(0x0a1324, 0.96), 1.0),
        )
    } else {
        linear_gradient(
            150.0,
            linear_color_stop(hex(0xeff6ff), 0.0),
            linear_color_stop(hex(0xe0eeff), 1.0),
        )
    };

    let head = div()
        .flex()
        .items_center()
        .gap(px(8.0))
        .child(
            div()
                .px(px(7.0))
                .py(px(3.0))
                .rounded(px(6.0))
                .bg(pal.accent)
                .text_size(px(10.5))
                .font_weight(FontWeight::BOLD)
                .text_color(pal.accent_ink)
                .flex_shrink_0()
                .child(bank.short_name.clone()),
        )
        .child(
            div()
                .flex_1()
                .min_w(px(0.0))
                .flex()
                .flex_col()
                .gap(px(1.0))
                .child(
                    div()
                        .text_size(px(13.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(pal.text)
                        .truncate()
                        .child(bank.bank_name.clone()),
                )
                .child(
                    div()
                        .text_size(px(10.5))
                        .text_color(pal.muted)
                        .child(t(lang, "Chuyển khoản nhanh QR", "Quick QR Transfer")),
                ),
        );

    let mut body = div()
        .flex()
        .items_center()
        .justify_between()
        .gap(px(10.0))
        .child(
            div()
                .flex_1()
                .min_w(px(0.0))
                .flex()
                .flex_col()
                .gap(px(2.5))
                .child(
                    div()
                        .text_size(px(10.5))
                        .text_color(pal.muted)
                        .child(t(lang, "Số tài khoản", "Account number")),
                )
                .child(
                    div()
                        .text_size(px(15.5))
                        .font_weight(FontWeight::BOLD)
                        .text_color(pal.text)
                        .child(bank.account_no.clone()),
                )
                .when(!bank.holder.trim().is_empty(), |el| {
                    el.child(
                        div()
                            .text_size(px(11.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(pal.text2)
                            .truncate()
                            .child(bank.holder.trim().to_string()),
                    )
                }),
        );

    if !qr_url.is_empty() {
        let st_lb = store.clone();
        let q = qr_url.clone();
        body = body.child(
            div()
                .id(ElementId::Name(SharedString::from(format!("bnk-qr-{seed:x}"))))
                .cursor_pointer()
                .rounded(px(8.0))
                .overflow_hidden()
                .bg(hex(0xffffff))
                .p(px(4.0))
                .border_1()
                .border_color(hexa(0x0f172a, 0.08))
                .flex_shrink_0()
                .tooltip(move |window, cx| {
                    Tooltip::new(t(lang, "Phóng to mã QR để quét", "Enlarge QR code to scan"))
                        .build(window, cx)
                })
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(move |_, _, cx| {
                    cx.stop_propagation();
                    chat_actions::open_media_lightbox(
                        st_lb.clone(),
                        LightboxItem::photo(q.clone()),
                        cx,
                    );
                })
                .child(render_async_img(store, &qr_url, 180, 0, 82.0, 82.0, 5.0, pal, cx)),
        );
    }

    let acts = div()
        .flex()
        .items_center()
        .gap(px(6.0))
        .pt(px(7.0))
        .border_t_1()
        .border_color(hexa(0x0068ff, if pal.is_dark { 0.22 } else { 0.16 }))
        .child(
            div()
                .id(ElementId::Name(SharedString::from(format!("bnk-cp-{seed:x}"))))
                .flex_1()
                .py(px(5.5))
                .px(px(8.0))
                .rounded(px(7.5))
                .bg(pal.accent)
                .flex()
                .items_center()
                .justify_center()
                .gap(px(5.0))
                .text_size(px(11.5))
                .font_weight(FontWeight::MEDIUM)
                .text_color(pal.accent_ink)
                .cursor_pointer()
                .hover(move |s| s.bg(pal.accent2))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(move |_, _, cx| {
                    cx.stop_propagation();
                    chat_actions::copy_text(st_cp.clone(), acc_copy.clone(), cx);
                })
                .child(icon(IconKind::Copy, 11.5, pal.accent_ink))
                .child(t(lang, "Chép STK", "Copy account")),
        )
        .child(
            div()
                .id(ElementId::Name(SharedString::from(format!("bnk-cpa-{seed:x}"))))
                .flex_1()
                .py(px(5.5))
                .px(px(8.0))
                .rounded(px(7.5))
                .bg(if pal.is_dark {
                    hexa(0xffffff, 0.08)
                } else {
                    hexa(0xffffff, 0.85)
                })
                .border_1()
                .border_color(hexa(0x0068ff, if pal.is_dark { 0.24 } else { 0.18 }))
                .flex()
                .items_center()
                .justify_center()
                .gap(px(5.0))
                .text_size(px(11.5))
                .font_weight(FontWeight::MEDIUM)
                .text_color(pal.text)
                .cursor_pointer()
                .hover(move |s| s.bg(pal.accent_soft))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(move |_, _, cx| {
                    cx.stop_propagation();
                    chat_actions::copy_text(st_cp_all.clone(), full_copy.clone(), cx);
                })
                .child(t(lang, "Chép tất cả", "Copy all")),
        );

    div()
        .w(px(300.0))
        .max_w_full()
        .mt(px(2.0))
        .p(px(11.0))
        .rounded(px(12.0))
        .bg(card_bg)
        .border_1()
        .border_color(hexa(0x0068ff, if pal.is_dark { 0.32 } else { 0.24 }))
        .flex()
        .flex_col()
        .gap(px(8.0))
        .child(head)
        .child(body)
        .child(acts)
        .into_any_element()
}

// ---------------------------------------------------------------------------
// Call Bubble (1-1 & Nhóm — hiển thị tên người gọi nhóm, sửa #0013)
// ---------------------------------------------------------------------------

fn render_call_bubble(
    store: &Entity<AppStore>,
    msg: &api::Message,
    att: &api::Attachment,
    is_group: bool,
    pal: Palette,
    lang: Lang,
) -> AnyElement {
    let dl = att.detail.to_lowercase();
    let miss = dl.contains("misscall");
    let is_video = dl.contains("|video");
    let title = if is_group {
        if miss {
            if is_video {
                t(lang, "Cuộc gọi video nhóm nhỡ", "Missed group video call")
            } else {
                t(lang, "Cuộc gọi nhóm nhỡ", "Missed group call")
            }
        } else if is_video {
            t(lang, "Cuộc gọi video nhóm", "Group video call")
        } else {
            t(lang, "Cuộc gọi nhóm", "Group call")
        }
    } else if miss {
        if msg.mine {
            t(lang, "Cuộc gọi nhỡ", "Missed call")
        } else {
            t(lang, "Bạn bị nhỡ", "Missed call")
        }
    } else if is_video {
        if msg.mine {
            t(lang, "Cuộc gọi video đi", "Outgoing video call")
        } else {
            t(lang, "Cuộc gọi video đến", "Incoming video call")
        }
    } else if msg.mine {
        t(lang, "Cuộc gọi thoại đi", "Outgoing voice call")
    } else {
        t(lang, "Cuộc gọi thoại đến", "Incoming voice call")
    };

    let dur = if att.size > 0 {
        mmss(att.size)
    } else {
        String::new()
    };
    let caller = if is_group && !msg.sender.trim().is_empty() {
        msg.sender.trim().to_string()
    } else {
        String::new()
    };
    let ico_kind = if is_group && !is_video {
        IconKind::Users
    } else if is_video {
        IconKind::Video
    } else {
        IconKind::Phone
    };
    let tone = if miss { pal.danger } else { pal.accent_fg };
    let st = store.clone();
    let seed = hash_u64(&format!("{}-{}", msg.id, msg.ts));

    let sub_label = if is_group {
        if is_video {
            t(lang, "Cuộc gọi video nhóm", "Group video call")
        } else {
            t(lang, "Cuộc gọi nhóm", "Group call")
        }
    } else if is_video {
        t(lang, "Cuộc gọi video", "Video call")
    } else {
        t(lang, "Cuộc gọi thoại", "Voice call")
    };

    div()
        .w(px(230.0))
        .flex()
        .flex_col()
        .gap(px(6.0))
        .child(
            div()
                .text_size(px(13.5))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(if miss { pal.danger } else { pal.text })
                .child(title),
        )
        .when(!caller.is_empty(), |el| {
            el.child(
                div()
                    .text_size(px(12.0))
                    .text_color(pal.muted)
                    .child(caller),
            )
        })
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(6.0))
                .text_size(px(12.0))
                .text_color(pal.text2)
                .child(icon(ico_kind, 14.0, tone))
                .child(sub_label)
                .when(!dur.is_empty(), |el| {
                    el.child(
                        div()
                            .text_color(pal.muted)
                            .child(format!("· {dur}")),
                    )
                }),
        )
        .child(
            div()
                .id(ElementId::Name(SharedString::from(format!("call-ag-{seed:x}"))))
                .mt(px(2.0))
                .py(px(6.0))
                .rounded(px(8.0))
                .bg(pal.surface2)
                .border_1()
                .border_color(pal.border_strong)
                .flex()
                .items_center()
                .justify_center()
                .gap(px(6.0))
                .text_size(px(12.5))
                .font_weight(FontWeight::MEDIUM)
                .text_color(pal.accent_fg)
                .cursor_pointer()
                .hover(move |s| s.bg(pal.accent_soft))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(move |_, _, cx| {
                    cx.stop_propagation();
                    call_actions::start_call(st.clone(), is_video, cx);
                })
                .child(icon(
                    if is_video { IconKind::Video } else { IconKind::Phone },
                    13.5,
                    pal.accent_fg,
                ))
                .child(if is_group {
                    t(lang, "Gọi nhóm", "Group call")
                } else {
                    t(lang, "Gọi lại", "Call back")
                }),
        )
        .into_any_element()
}

// ---------------------------------------------------------------------------
// Poll Bubble (đọc trực tiếp `store.poll_cache` + quick vote + Xem chi tiết)
// ---------------------------------------------------------------------------

fn render_poll_bubble(
    store: &Entity<AppStore>,
    initial: api::PollInfo,
    msg: &api::Message,
    bubble_max_w: f32,
    pal: Palette,
    lang: Lang,
    cx: &mut App,
) -> AnyElement {
    let pid = initial.poll_id;
    if pid > 0 {
        let should_fetch = poll_fetched_once()
            .write()
            .map(|mut s| s.insert(pid))
            .unwrap_or(false);
        if should_fetch {
            social_actions::poll_refresh_cache(store.clone(), pid, cx);
        }
    }

    let cur = store
        .read(cx)
        .poll_cache
        .get(&pid)
        .cloned()
        .unwrap_or(initial);
    let total = cur
        .total_votes
        .max(cur.options.iter().map(|o| o.votes).sum::<i64>());
    let creator = poll_creator_of(&msg.raw);
    let empty_extra: HashMap<String, api::UserMini> = HashMap::new();

    // Tự batch-resolve các voter trong bubble bình chọn còn thiếu tên/avatar (chạy đúng 1 lần mỗi UID).
    {
        let mut missing_voters = Vec::new();
        {
            let s = store.read(cx);
            for opt in &cur.options {
                for vuid in opt.voters.iter().take(4) {
                    let (vn, vav) =
                        crate::ui::common::resolve_person_identity(s, vuid, "", &empty_extra);
                    if crate::ui::common::person_needs_profile_fetch(vuid, &vn, &vav) {
                        if let Ok(mut guard) = poll_voter_fetched().lock() {
                            if guard.insert(vuid.clone()) {
                                missing_voters.push(vuid.clone());
                            }
                        }
                    }
                }
            }
        }
        if !missing_voters.is_empty() {
            let st_vf = store.clone();
            cx.spawn(async move |cx: &mut AsyncApp| {
                let fetched = crate::app::spawn_bg(async move {
                    api::resolve_user_profiles_batch(missing_voters).await
                })
                .await
                .unwrap_or_default();
                if !fetched.is_empty() {
                    st_vf.update(cx, |_, cx| cx.notify());
                }
            })
            .detach();
        }
    }

    let modal_state = api::PollModalState {
        poll: cur.clone(),
        msg: msg.clone(),
        creator,
    };

    let st_card = store.clone();
    let st_btn = store.clone();
    let modal_for_card = modal_state.clone();
    let modal_for_btn = modal_state;

    let mut head = div().flex().items_center().flex_wrap().gap(px(6.0)).child(
        div()
            .flex()
            .items_center()
            .gap(px(4.0))
            .text_size(px(11.0))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(if cur.closed { pal.muted } else { pal.accent_fg })
            .child(icon(IconKind::Poll, 12.5, if cur.closed { pal.muted } else { pal.accent_fg }))
            .child(if cur.closed {
                t(lang, "Bình chọn đã khoá", "Poll closed")
            } else {
                t(lang, "Bình chọn nhóm", "Group poll")
            }),
    );
    if cur.allow_multi {
        head = head.child(
            div()
                .px(px(6.0))
                .py(px(1.5))
                .rounded_full()
                .bg(pal.surface2)
                .text_size(px(10.0))
                .text_color(pal.muted)
                .child(t(lang, "Chọn nhiều", "Multiple choice")),
        );
    }
    if cur.is_anonymous {
        head = head.child(
            div()
                .px(px(6.0))
                .py(px(1.5))
                .rounded_full()
                .bg(pal.surface2)
                .text_size(px(10.0))
                .text_color(pal.muted)
                .child(t(lang, "Ẩn danh", "Anonymous")),
        );
    }

    let mut opts_col = div().flex().flex_col().gap(px(5.0));
    for opt in &cur.options {
        let oid = opt.id;
        let voted = opt.voted;
        let pct = if total > 0 {
            ((opt.votes * 100) / total).clamp(0, 100) as f32
        } else {
            0.0
        };
        let st_vote = store.clone();
        let cur_snapshot = cur.clone();
        let can_vote = !cur.closed && cur.poll_id > 0;

        let mut voters_row = div().flex().items_center().pl(px(5.0));
        if !cur.is_anonymous && !opt.voters.is_empty() {
            for (ai, vuid) in opt.voters.iter().take(3).enumerate() {
                let (vname, vav) = crate::ui::common::resolve_person_identity(
                    store.read(cx),
                    vuid,
                    "",
                    &empty_extra,
                );
                voters_row = voters_row.child(
                    div()
                        .when(ai > 0, |el| el.ml(px(-5.0)))
                        .rounded_full()
                        .border_1()
                        .border_color(if voted {
                            hexa(0x0b7cff, 0.45)
                        } else {
                            pal.surface2
                        })
                        .child(render_avatar(store, &vav, &vname, 17.0, false, pal, cx)),
                );
            }
        }

        let bar_w = (290.0 * (pct / 100.0)).clamp(0.0, 290.0);

        opts_col = opts_col.child(
            div()
                .id(ElementId::Name(SharedString::from(format!(
                    "poll-{pid}-opt-{oid}"
                ))))
                .relative()
                .w_full()
                .overflow_hidden()
                .px(px(9.0))
                .py(px(7.0))
                .rounded(px(9.0))
                .bg(pal.surface2)
                .border_1()
                .border_color(if voted { pal.accent2 } else { pal.border })
                .when(can_vote, |el| {
                    el.cursor_pointer()
                        .hover(move |s| s.border_color(pal.accent2))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(move |_, _, cx| {
                            cx.stop_propagation();
                            let mut ids: Vec<i64> = cur_snapshot
                                .options
                                .iter()
                                .filter(|o| o.voted)
                                .map(|o| o.id)
                                .collect();
                            if cur_snapshot.allow_multi {
                                if let Some(pos) = ids.iter().position(|x| *x == oid) {
                                    ids.remove(pos);
                                } else {
                                    ids.push(oid);
                                }
                            } else {
                                ids.clear();
                                if !voted {
                                    ids.push(oid);
                                }
                            }
                            social_actions::poll_vote_now(st_vote.clone(), pid, ids, cx);
                        })
                })
                .child(
                    div()
                        .absolute()
                        .top_0()
                        .bottom_0()
                        .left_0()
                        .w(px(bar_w))
                        .bg(if voted {
                            pal.accent_soft
                        } else if pal.is_dark {
                            hexa(0xffffff, 0.05)
                        } else {
                            hexa(0x0f172a, 0.05)
                        }),
                )
                .child(
                    div()
                        .relative()
                        .flex()
                        .items_center()
                        .gap(px(7.0))
                        .child(
                            div()
                                .size(px(16.0))
                                .rounded_full()
                                .bg(if voted { pal.accent } else { gpui::transparent_black() })
                                .border_1()
                                .border_color(if voted { pal.accent } else { pal.border_strong })
                                .flex()
                                .items_center()
                                .justify_center()
                                .flex_shrink_0()
                                .when(voted, |el| el.child(icon(IconKind::Check, 10.0, pal.accent_ink))),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.0))
                                .text_size(px(12.5))
                                .font_weight(if voted {
                                    FontWeight::SEMIBOLD
                                } else {
                                    FontWeight::NORMAL
                                })
                                .text_color(pal.text)
                                .child(opt.content.clone()),
                        )
                        .child(voters_row)
                        .child(
                            div()
                                .text_size(px(11.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(if voted { pal.accent_fg } else { pal.muted })
                                .child(opt.votes.to_string()),
                        ),
                ),
        );
    }

    let vote_summary = if lang.is_en() {
        if total == 1 {
            "1 vote".to_string()
        } else {
            format!("{total} votes")
        }
    } else {
        format!("{total} lượt bình chọn")
    };

    let has_voted = cur.options.iter().any(|o| o.voted);

    div()
        .id(ElementId::Name(SharedString::from(format!("poll-card-{pid}-{}", msg.ts))))
        .w(px(330.0f32.min(bubble_max_w)))
        .max_w_full()
        .p(px(12.0))
        .rounded(px(14.0))
        .bg(pal.surface)
        .border_1()
        .border_color(pal.border_strong)
        .shadow_sm()
        .cursor_pointer()
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(move |_, _, cx| {
            cx.stop_propagation();
            social_actions::open_poll_detail(st_card.clone(), modal_for_card.clone(), cx);
        })
        .flex()
        .flex_col()
        .gap(px(8.0))
        .child(head)
        .child(
            div()
                .text_size(px(14.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(pal.text)
                .child(cur.question.clone()),
        )
        .child(opts_col)
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .pt(px(4.0))
                .child(
                    div()
                        .text_size(px(11.5))
                        .text_color(pal.muted)
                        .child(vote_summary),
                )
                .child(
                    div()
                        .id(ElementId::Name(SharedString::from(format!(
                            "poll-det-{pid}-{}",
                            msg.ts
                        ))))
                        .px(px(10.0))
                        .py(px(4.5))
                        .rounded(px(8.0))
                        .bg(pal.accent_soft)
                        .text_size(px(12.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(pal.accent_fg)
                        .cursor_pointer()
                        .hover(move |s| s.bg(pal.surface3))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(move |_, _, cx| {
                            cx.stop_propagation();
                            social_actions::open_poll_detail(
                                st_btn.clone(),
                                modal_for_btn.clone(),
                                cx,
                            );
                        })
                        .child(if has_voted && !cur.closed {
                            t(lang, "Đổi lựa chọn", "Change vote")
                        } else {
                            t(lang, "Xem chi tiết", "View details")
                        }),
                ),
        )
        .into_any_element()
}

// ---------------------------------------------------------------------------
// Reminder Bubble Row
// ---------------------------------------------------------------------------

fn render_reminder_row(
    store: &Entity<AppStore>,
    idx: usize,
    msg: &api::Message,
    rem: ReminderDetailState,
    pal: Palette,
    lang: Lang,
) -> AnyElement {
    let st = store.clone();
    let rem_click = rem.clone();
    div()
        .w_full()
        .py(px(6.0))
        .px(px(14.0))
        .flex()
        .items_center()
        .justify_center()
        .child(
            div()
                .id(ElementId::Name(SharedString::from(format!("rem-card-{idx}-{}", msg.ts))))
                .w(px(340.0))
                .max_w_full()
                .p(px(11.0))
                .rounded(px(13.0))
                .bg(pal.surface)
                .border_1()
                .border_color(pal.border_strong)
                .shadow_sm()
                .cursor_pointer()
                .hover(move |s| s.border_color(pal.accent2))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(move |_, _, cx| {
                    cx.stop_propagation();
                    st.update(cx, |s, cx| {
                        s.reminder_detail = Some(rem_click.clone());
                        cx.notify();
                    });
                })
                .flex()
                .items_center()
                .gap(px(10.0))
                .child(
                    div()
                        .size(px(36.0))
                        .rounded(px(10.0))
                        .bg(pal.accent_soft)
                        .flex()
                        .items_center()
                        .justify_center()
                        .flex_shrink_0()
                        .child(icon(IconKind::Clock, 18.0, pal.accent_fg)),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.0))
                        .flex()
                        .flex_col()
                        .gap(px(2.0))
                        .child(
                            div()
                                .text_size(px(11.0))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(pal.accent_fg)
                                .child(rem.repeat_label),
                        )
                        .child(
                            div()
                                .text_size(px(13.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(pal.text)
                                .child(rem.title),
                        )
                        .child(
                            div()
                                .text_size(px(11.5))
                                .text_color(pal.muted)
                                .child(rem.due_text),
                        ),
                )
                .child(
                    div()
                        .px(px(8.0))
                        .py(px(4.0))
                        .rounded(px(7.0))
                        .bg(pal.surface2)
                        .text_size(px(11.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(pal.accent_fg)
                        .child(t(lang, "Xem", "View")),
                ),
        )
        .into_any_element()
}

// ---------------------------------------------------------------------------
// System Note Row (`msginfo.actionlist` / system events)
// ---------------------------------------------------------------------------

fn system_highlights(raw: &str) -> Vec<(String, u8, String)> {
    let t = raw.trim_start();
    let Ok(v) = serde_json::from_str::<Value>(t) else {
        return Vec::new();
    };
    let params = v.get("params").cloned().unwrap_or_default();
    let params = if params.is_object() {
        params
    } else if let Some(s) = params.as_str() {
        serde_json::from_str::<Value>(s).unwrap_or_default()
    } else {
        return Vec::new();
    };
    let arr = params
        .get("highLightsV2")
        .or_else(|| params.pointer("/customMsg/highLightsV2"))
        .and_then(|x| x.as_array())
        .cloned()
        .unwrap_or_default();
    arr.iter()
        .filter_map(|h| {
            let name = h.get("dpn").and_then(|x| x.as_str())?.to_string();
            let ty = h.get("type").and_then(|x| x.as_u64()).unwrap_or(0) as u8;
            let uid = h.get("uid").map(|x| x.to_string()).unwrap_or_default();
            Some((name, ty, uid))
        })
        .collect()
}

fn jump_to_referenced_msg(store: Entity<AppStore>, needle: &str, cx: &mut App) {
    let (lang, target) = {
        let s = store.read(cx);
        let n = needle.trim().to_lowercase();
        let found = if n.is_empty() {
            None
        } else {
            s.messages
                .iter()
                .rev()
                .find(|mm| mm.text.trim().to_lowercase() == n)
                .or_else(|| {
                    s.messages
                        .iter()
                        .rev()
                        .find(|mm| mm.text.trim().to_lowercase().contains(&n))
                })
                .cloned()
        };
        (s.lang(), found)
    };

    if let Some(m) = target {
        chat_actions::jump_to(store, m.id, m.cli_id, m.ts, cx);
    } else {
        store.update(cx, |s, cx| {
            s.show_toast(
                t(
                    lang,
                    "Tin nhắn được nhắc tới không còn trong hội thoại",
                    "Referenced message is no longer in this conversation",
                ),
                false,
                cx,
            );
        });
    }
}

fn render_group_avatar_changed_card(
    store: &Entity<AppStore>,
    avatar_url: &str,
    label: &str,
    chat_w: f32,
    pal: Palette,
    cx: &mut App,
) -> AnyElement {
    let (fallback_avt, gname) = {
        let s = store.read(cx);
        let th = s.active_thread();
        let av = th
            .map(|t| t.avatar.clone())
            .filter(|a| !a.trim().is_empty())
            .unwrap_or_else(|| s.group_info.avatar.clone());
        let nm = th
            .map(|t| t.name.clone())
            .filter(|n| !n.trim().is_empty())
            .unwrap_or_else(|| s.group_info.name.clone());
        (av, nm)
    };
    let effective_avt = if !avatar_url.trim().is_empty() {
        avatar_url
    } else {
        fallback_avt.as_str()
    };
    let card_w = (chat_w - 32.0).clamp(240.0, 360.0);
    div()
        .w_full()
        .py(px(8.0))
        .px(px(16.0))
        .flex()
        .items_center()
        .justify_center()
        .child(
            div()
                .w(px(card_w))
                .max_w_full()
                .px(px(20.0))
                .py(px(16.0))
                .rounded(px(14.0))
                .bg(if pal.is_dark {
                    hexa(0x161d2b, 0.90)
                } else {
                    hexa(0xffffff, 0.96)
                })
                .border_1()
                .border_color(if pal.is_dark {
                    hexa(0xffffff, 0.08)
                } else {
                    hexa(0x0f172a, 0.08)
                })
                .shadow_sm()
                .flex()
                .flex_col()
                .items_center()
                .gap(px(10.0))
                .child(render_avatar(
                    store,
                    effective_avt,
                    &gname,
                    64.0,
                    false,
                    pal,
                    cx,
                ))
                .child(
                    div()
                        .text_size(px(13.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(pal.text)
                        .text_center()
                        .child(label.to_string()),
                ),
        )
        .into_any_element()
}

fn lookup_member_by_display_name(
    store: &Entity<AppStore>,
    name: &str,
    cx: &App,
) -> Option<(String, String)> {
    let target = crate::ui::sidebar::fold_vi_search(name.trim());
    if target.is_empty() {
        return None;
    }
    let s = store.read(cx);
    for m in &s.group_info.members {
        if crate::ui::sidebar::fold_vi_search(&m.name) == target {
            return Some((m.uid.clone(), m.avatar.clone()));
        }
    }
    for f in &s.friends {
        if crate::ui::sidebar::fold_vi_search(&f.name) == target
            || (!f.zalo_name.is_empty()
                && crate::ui::sidebar::fold_vi_search(&f.zalo_name) == target)
        {
            return Some((f.uid.clone(), f.avatar.clone()));
        }
    }
    None
}

fn render_system_note(
    store: &Entity<AppStore>,
    msg: &api::Message,
    chat_w: f32,
    pal: Palette,
    lang: Lang,
    cx: &mut App,
) -> AnyElement {
    let text = if msg.text.trim().is_empty() {
        t(lang, "[Tin nhắn hệ thống]", "[System message]").to_string()
    } else {
        msg.text.clone()
    };
    let hls = system_highlights(&msg.raw);
    let mut segments: Vec<(String, Option<(String, u8, String)>)> = Vec::new();
    let mut pill_avatars: Vec<(String, String)> = Vec::new();
    let mut rest = text;
    for (name, ty, uid) in &hls {
        if name.is_empty() {
            continue;
        }
        if let Some(pos) = rest.find(name.as_str()) {
            if pos > 0 {
                segments.push((rest[..pos].to_string(), None));
            }
            if *ty == 0 && pill_avatars.len() < 3 {
                if let Some((_, av)) = lookup_member_by_display_name(store, name, cx) {
                    pill_avatars.push((name.clone(), av));
                }
            }
            segments.push((name.clone(), Some((name.clone(), *ty, uid.clone()))));
            rest = rest[pos + name.len()..].to_string();
        }
    }
    if !rest.is_empty() {
        segments.push((rest, None));
    }

    let low_text = msg.text.to_lowercase();
    let is_unpin = low_text.contains("bỏ ghim") || low_text.contains("unpinned");
    let is_pin = !is_unpin && (low_text.contains("đã ghim") || low_text.contains("pinned"));
    let is_rem_deleted = msg.kind == "chat.webcontent"
        && (msg.raw.contains("templateId=11397")
            || msg.raw.contains("action.group.create.reminder")
            || low_text.contains("xóa nhắc hẹn"));
    let is_rem_notice = is_rem_deleted || low_text.contains("nhắc hẹn") || low_text.contains("reminder");
    let is_task_notice =
        low_text.contains("nhắc việc") || low_text.contains("giao việc") || low_text.contains("công việc");

    // Nếu payload không có `highLightsV2`, tự tách & tô đậm chuẩn Zalo cho tin ghim và các thông báo nhóm
    // (thêm/xóa thành viên, rời nhóm, đổi tên nhóm, bổ nhiệm phó nhóm…) kèm avatar mini của thành viên.
    if hls.is_empty() {
        let raw_t = msg.text.trim();
        let mut parsed_group = false;
        if is_pin || is_unpin {
            for sep in [
                " đã bỏ ghim tin nhắn ",
                " đã ghim tin nhắn ",
                " unpinned a message ",
                " pinned a message ",
            ] {
                if let Some(p) = raw_t.find(sep) {
                    let actor = raw_t[..p].trim();
                    let snippet = raw_t[p + sep.len()..].trim();
                    if !actor.is_empty() {
                        segments.clear();
                        segments.push((actor.to_string(), Some((actor.to_string(), 2, String::new()))));
                        segments.push((sep.to_string(), None));
                        if !snippet.is_empty() {
                            segments.push((
                                snippet.to_string(),
                                Some((snippet.to_string(), 1, String::new())),
                            ));
                        }
                        parsed_group = true;
                        break;
                    }
                }
            }
        }
        // 1) `<Tên1, Tên2> được bạn thêm vào nhóm.` / `được bạn xóa khỏi nhóm.` / `đã rời khỏi nhóm.` / `đã tham gia nhóm.`
        if !parsed_group {
            for sep in [
                " được bạn thêm vào nhóm",
                " được bạn xóa khỏi nhóm",
                " được bạn xoá khỏi nhóm",
                " được thêm vào nhóm",
                " đã rời khỏi nhóm",
                " đã tham gia nhóm",
                " đã bị ",
                " được ",
            ] {
                if let Some(p) = raw_t.find(sep) {
                    let prefix = raw_t[..p].trim();
                    let suffix = &raw_t[p..];
                    if !prefix.is_empty()
                        && (suffix.contains("vào nhóm")
                            || suffix.contains("khỏi nhóm")
                            || suffix.contains("tham gia nhóm"))
                    {
                        segments.clear();
                        let names: Vec<&str> = prefix.split(", ").collect();
                        for (ni, nm_raw) in names.iter().enumerate() {
                            let nm = nm_raw.trim();
                            if ni > 0 {
                                segments.push((", ".to_string(), None));
                            }
                            if !nm.is_empty() {
                                let (uid, av) = lookup_member_by_display_name(store, nm, cx)
                                    .unwrap_or_default();
                                if pill_avatars.len() < 3 {
                                    pill_avatars.push((nm.to_string(), av));
                                }
                                segments.push((nm.to_string(), Some((nm.to_string(), 0, uid))));
                            }
                        }
                        segments.push((suffix.to_string(), None));
                        parsed_group = true;
                        break;
                    }
                }
            }
        }
        // 2) `<Actor> đổi tên nhóm từ <Old> thành <New>` hoặc `<Actor> đã đổi tên nhóm thành "<New>"`
        if !parsed_group {
            if let Some(p_from) = raw_t.find(" đổi tên nhóm từ ") {
                let actor = raw_t[..p_from].trim();
                let after = &raw_t[p_from + " đổi tên nhóm từ ".len()..];
                if let Some(p_to) = after.rfind(" thành ") {
                    let old_n = after[..p_to].trim();
                    let new_n = after[p_to + " thành ".len()..].trim().trim_end_matches('.');
                    segments.clear();
                    if !actor.is_empty() {
                        let uid = lookup_member_by_display_name(store, actor, cx)
                            .map(|(u, _)| u)
                            .unwrap_or_default();
                        segments.push((actor.to_string(), Some((actor.to_string(), 0, uid))));
                    }
                    segments.push((" đổi tên nhóm từ ".to_string(), None));
                    if !old_n.is_empty() {
                        segments.push((old_n.to_string(), Some((old_n.to_string(), 2, String::new()))));
                    }
                    segments.push((" thành ".to_string(), None));
                    if !new_n.is_empty() {
                        segments.push((new_n.to_string(), Some((new_n.to_string(), 2, String::new()))));
                    }
                    parsed_group = true;
                }
            } else if let Some(p_to) = raw_t.find(" đã đổi tên nhóm thành ") {
                let actor = raw_t[..p_to].trim();
                let new_n = raw_t[p_to + " đã đổi tên nhóm thành ".len()..]
                    .trim()
                    .trim_end_matches('.')
                    .trim_matches('"');
                segments.clear();
                if !actor.is_empty() {
                    segments.push((actor.to_string(), Some((actor.to_string(), 2, String::new()))));
                }
                segments.push((" đã đổi tên nhóm thành ".to_string(), None));
                if !new_n.is_empty() {
                    segments.push((new_n.to_string(), Some((new_n.to_string(), 2, String::new()))));
                }
                parsed_group = true;
            }
        }
        let _ = parsed_group;
    }

    let ref_name = if !is_rem_deleted {
        hls.iter()
            .find(|h| h.1 == 1)
            .map(|h| h.0.clone())
            .or_else(|| {
                if is_pin {
                    segments
                        .iter()
                        .find_map(|(_, h)| h.as_ref().filter(|x| x.1 == 1).map(|x| x.0.clone()))
                } else {
                    None
                }
            })
    } else {
        None
    };

    let seed = hash_u64(&format!("{}-{}", msg.id, msg.ts));
    let mut pill = div()
        .max_w(px((chat_w - 32.0).clamp(240.0, 540.0)))
        .px(px(13.0))
        .py(px(5.0))
        .rounded_full()
        .bg(if pal.is_oled {
            pal.surface2
        } else if pal.is_dark {
            hexa(0x161d2b, 0.82)
        } else {
            hexa(0xffffff, 0.92)
        })
        .border_1()
        .border_color(if pal.is_dark {
            hexa(0xffffff, 0.06)
        } else {
            hexa(0x0f172a, 0.07)
        })
        .flex()
        .flex_wrap()
        .items_center()
        .justify_center()
        .text_size(px(12.0))
        .text_color(pal.muted)
        .when(super::wallpaper::visible(store.read(cx)), |d| {
            d.bg(pal.surface).text_color(pal.text2)
        });

    if !pill_avatars.is_empty() {
        let mut av_strip = div().flex().items_center().mr(px(6.0));
        for (ai, (aname, aurl)) in pill_avatars.iter().enumerate() {
            av_strip = av_strip.child(
                div()
                    .when(ai > 0, |el| el.ml(px(-5.0)))
                    .rounded_full()
                    .border_1()
                    .border_color(if pal.is_dark { pal.surface2 } else { hex(0xffffff) })
                    .child(render_avatar(store, aurl, aname, 18.0, false, pal, cx)),
            );
        }
        pill = pill.child(av_strip);
    } else if is_unpin {
        pill = pill.child(div().mr(px(5.0)).flex().items_center().child(icon(IconKind::PinOff, 13.0, hex(0xf97316))));
    } else if is_pin {
        pill = pill.child(div().mr(px(5.0)).flex().items_center().child(icon(IconKind::Pin, 13.0, hex(0xf97316))));
    } else if is_rem_notice {
        pill = pill.child(div().mr(px(5.0)).flex().items_center().child(icon(IconKind::Clock, 13.0, pal.accent_fg)));
    } else if is_task_notice {
        pill = pill.child(div().mr(px(5.0)).flex().items_center().child(icon(IconKind::Check, 13.0, pal.green)));
    } else if low_text.contains("đổi tên nhóm") || low_text.contains("mô tả nhóm") {
        pill = pill.child(div().mr(px(5.0)).flex().items_center().child(icon(IconKind::Edit, 12.5, pal.muted)));
    } else if low_text.contains("hình nền") {
        pill = pill.child(div().mr(px(5.0)).flex().items_center().child(icon(IconKind::Image, 12.5, pal.muted)));
    }

    for (si, (seg, hl)) in segments.into_iter().enumerate() {
        if let Some((name, ty, uid)) = hl {
            let is_person = ty == 0 && !uid.is_empty() && uid != "0";
            if is_person {
                let st = store.clone();
                let member = api::GroupMember {
                    uid,
                    name: name.clone(),
                    ..Default::default()
                };
                pill = pill.child(
                    div()
                        .id(ElementId::Name(SharedString::from(format!(
                            "sys-hl-{seed:x}-{si}"
                        ))))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(pal.accent_fg)
                        .cursor_pointer()
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(move |_, _, cx| {
                            cx.stop_propagation();
                            social_actions::open_person_card(st.clone(), member.clone(), cx);
                        })
                        .child(name),
                );
            } else {
                pill = pill.child(
                    div()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(pal.text)
                        .child(name),
                );
            }
        } else {
            pill = pill.child(seg);
        }
    }

    if is_rem_deleted {
        let st = store.clone();
        pill = pill.child(
            div()
                .id(ElementId::Name(SharedString::from(format!("sys-new-{seed:x}"))))
                .pl(px(4.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(pal.accent_fg)
                .cursor_pointer()
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(move |_, _, cx| {
                    cx.stop_propagation();
                    st.update(cx, |s, cx| {
                        s.show_info = true;
                        s.info_tab = 2;
                        cx.notify();
                    });
                    social_actions::load_info_now(st.clone(), cx);
                })
                .child(t(lang, "Tạo mới", "Create new")),
        );
    } else if let Some(rn) = ref_name {
        let st = store.clone();
        pill = pill.child(
            div()
                .id(ElementId::Name(SharedString::from(format!("sys-ref-{seed:x}"))))
                .pl(px(4.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(pal.accent_fg)
                .cursor_pointer()
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(move |_, _, cx| {
                    cx.stop_propagation();
                    jump_to_referenced_msg(st.clone(), &rn, cx);
                })
                .child(t(lang, "Xem", "View")),
        );
    }

    div()
        .w_full()
        .py(px(5.0))
        .px(px(16.0))
        .flex()
        .items_center()
        .justify_center()
        .child(pill)
        .into_any_element()
}

// ---------------------------------------------------------------------------
// ZStyle / RTF Document (`m.rtf`)
// ---------------------------------------------------------------------------

fn extract_card_bg_gradient(bg: &str) -> Option<Background> {
    let low = bg.to_ascii_lowercase();
    if low.starts_with("linear-gradient(") {
        let mut colors: Vec<Hsla> = Vec::new();
        for tok in bg.split(|c: char| matches!(c, '(' | ')' | ',' | ' ')) {
            let t = tok.trim();
            if t.starts_with('#') {
                if let Some(c) = parse_hex_color(t) {
                    colors.push(c);
                }
            }
        }
        if colors.len() >= 2 {
            return Some(linear_gradient(
                135.0,
                linear_color_stop(colors[0], 0.0),
                linear_color_stop(*colors.last().unwrap(), 1.0),
            ));
        }
    }
    extract_card_bg_color(bg).map(Into::into)
}

#[allow(clippy::too_many_arguments)]
fn push_rtf_run_into_row(
    mut row: gpui::Div,
    store: &Entity<AppStore>,
    run: &zalo_app::rtf::RtfRun,
    fsz: f32,
    fg: Hsla,
    run_bg: Option<Hsla>,
    pal: Palette,
    seed: u64,
    line_idx: usize,
    tok_idx: &mut usize,
    cx: &mut App,
) -> gpui::Div {
    let line_h = px((fsz * 1.38).round());
    let emoji_px = (fsz * 1.24).round().clamp(16.0, 26.0);
    for part in copy_code::emoji(&run.text) {
        match part {
            api::EmojiPart::Emoji { pos } => {
                row = row.child(render_async_emoji_sprite(store, &pos, emoji_px, pal, cx));
                *tok_idx += 1;
            }
            api::EmojiPart::Text(seg) => {
                for piece in copy_code::urls(&seg) {
                    match piece {
                        TextLinkPart::Plain(plain) => {
                            if plain.is_empty() {
                                continue;
                            }
                            if let Some(el) = copy_code::inline(
                                store, plain, fsz, line_h, fg, seed, line_idx, *tok_idx, cx,
                            ) {
                                row = row.child(el);
                                *tok_idx += 1;
                                continue;
                            }
                            for chunk in plain.split_inclusive(' ') {
                                let mut el = div()
                                    .max_w_full()
                                    .min_w(px(0.0))
                                    .text_size(px(fsz))
                                    .line_height(line_h)
                                    .text_color(fg);
                                if run.bold {
                                    el = el.font_weight(FontWeight::BOLD);
                                }
                                if run.italic {
                                    el = el.italic();
                                }
                                if run.underline {
                                    el = el.underline();
                                }
                                if run.strike {
                                    el = el.line_through();
                                }
                                if let Some(bg) = run_bg {
                                    el = el.px(px(2.5)).rounded(px(4.0)).bg(bg);
                                }
                                row = row.child(el.child(chunk.to_string()));
                            }
                        }
                        TextLinkPart::Url(url) => {
                            let link_key = format!("rtf-lnk-{seed:x}-{line_idx}-{}", *tok_idx);
                            let is_link_hovered = is_hovered_link(&link_key);
                            let link_fg = if is_link_hovered {
                                if pal.is_dark { hex(0x8ecaff) } else { hex(0x0056d6) }
                            } else {
                                pal.accent_fg
                            };
                            let link_hover_bg = pal.accent_soft;
                            for (ci, uchunk) in split_url_wrap_chunks(url).into_iter().enumerate() {
                                let url_owned = url.to_string();
                                let st_hov = store.clone();
                                let lkey_hov = link_key.clone();
                                let link_id = ElementId::Name(SharedString::from(format!(
                                    "rtf-lnk-{seed:x}-{line_idx}-{}-{ci}",
                                    *tok_idx
                                )));
                                let mut el = div()
                                    .id(link_id)
                                    .max_w_full()
                                    .min_w(px(0.0))
                                    .rounded(px(3.0))
                                    .when(is_link_hovered, move |s| s.bg(link_hover_bg))
                                    .text_color(link_fg)
                                    .text_size(px(fsz))
                                    .line_height(line_h)
                                    .underline()
                                    .cursor_pointer()
                                    .on_hover(move |hovered, _window, cx| {
                                        if set_hovered_link(&lkey_hov, ci, *hovered) {
                                            st_hov.update(cx, |_s, cx| cx.notify());
                                        }
                                    })
                                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                        cx.stop_propagation();
                                    })
                                    .on_click(move |_, _, cx| {
                                        cx.stop_propagation();
                                        crate::app::open_external(&url_owned);
                                    });
                                if run.bold {
                                    el = el.font_weight(FontWeight::BOLD);
                                }
                                if run.italic {
                                    el = el.italic();
                                }
                                if run.strike {
                                    el = el.line_through();
                                }
                                row = row.child(el.child(uchunk.to_string()));
                            }
                        }
                    }
                    *tok_idx += 1;
                }
            }
        }
    }
    row
}

/// Mã hoá 1 `RtfRun` thành đoạn HTML an toàn (`<b>`, `<i>`, `<u>`, `<s>`, `<a href="...">`)
/// để dựng bằng `TextView::html(...).selectable(true)` (bôi đen & `Ctrl+C` được).
fn append_rtf_run_html(html: &mut String, run: &zalo_app::rtf::RtfRun, codes: &mut Codes) {
    if run.bold {
        html.push_str("<b>");
    }
    if run.italic {
        html.push_str("<i>");
    }
    if run.underline {
        html.push_str("<u>");
    }
    if run.strike {
        html.push_str("<s>");
    }
    for piece in copy_code::urls(&run.text) {
        match piece {
            TextLinkPart::Plain(p) => codes.append(html, p),
            TextLinkPart::Url(u) => {
                html.push_str("<a href=\"");
                html.push_str(&escape_html_attr(u));
                html.push_str("\">");
                html.push_str(&escape_html_plain(u));
                html.push_str("</a>");
            }
        }
    }
    if run.strike {
        html.push_str("</s>");
    }
    if run.underline {
        html.push_str("</u>");
    }
    if run.italic {
        html.push_str("</i>");
    }
    if run.bold {
        html.push_str("</b>");
    }
}

fn rtf_line_has_inline_emoji(line: &zalo_app::rtf::RtfLine) -> bool {
    line.runs.iter().any(|r| {
        api::tokenize_emoji(&r.text)
            .iter()
            .any(|p| matches!(p, api::EmojiPart::Emoji { .. }))
    })
}

#[allow(clippy::too_many_arguments)]
fn render_rtf_document(
    store: &Entity<AppStore>,
    doc: &zalo_app::rtf::RtfDocument,
    base_font_px: f32,
    inner_text_max_w: f32,
    pal: Palette,
    lang: Lang,
    msg_idx: usize,
    cx: &mut App,
) -> AnyElement {
    let card_bg = doc.card_bg.as_deref().and_then(extract_card_bg_gradient);
    let default_fg = doc
        .card_fg
        .as_deref()
        .and_then(parse_hex_color)
        .unwrap_or_else(|| {
            if card_bg.is_some() {
                hex(0xffffff)
            } else {
                pal.text
            }
        });

    let mut wrap = div()
        .max_w(px(inner_text_max_w))
        .min_w(px(0.0))
        .flex()
        .flex_col()
        .gap(px(3.5));
    if let Some(bg) = card_bg {
        wrap = wrap.p(px(11.0)).rounded(px(11.0)).bg(bg);
    }

    if doc.urgency > 0 {
        let (lbl, badge_bg) = if doc.urgency >= 2 {
            (t(lang, "Khẩn cấp", "Urgent"), pal.danger)
        } else {
            (t(lang, "Quan trọng", "Important"), pal.amber)
        };
        wrap = wrap.child(
            div()
                .flex()
                .items_center()
                .child(
                    div()
                        .px(px(7.0))
                        .py(px(1.5))
                        .rounded_full()
                        .bg(badge_bg)
                        .text_size(px(10.5))
                        .font_weight(FontWeight::BOLD)
                        .text_color(hex(0xffffff))
                        .child(lbl),
                ),
        );
    }

    let seed = {
        let mut h = DefaultHasher::new();
        msg_idx.hash(&mut h);
        doc.lines.len().hash(&mut h);
        for l in &doc.lines {
            for r in &l.runs {
                r.text.hash(&mut h);
            }
        }
        h.finish()
    };

    // Đánh số numbered list THEO DEPTH (indent/16): tăng counter ở level hiện tại,
    // reset các counter level sâu hơn khi xuống dòng mới — nested numbered list
    // đánh `1,2` + `1,2` như Zalo native thay vì tuyến tính 1,2,3,4.
    let mut ord_counters: std::collections::HashMap<u16, usize> =
        std::collections::HashMap::new();
    for (line_idx, line) in doc.lines.iter().enumerate() {
        if line.list == zalo_app::rtf::RtfListKind::Ordered {
            let level = line.indent / 16;
            let entry = ord_counters.entry(level).or_insert(0);
            *entry += 1;
            ord_counters.retain(|&k, _| k <= level);
        } else {
            ord_counters.clear();
        }

        if line.runs.is_empty() {
            wrap = wrap.child(div().h(px(8.0)));
            continue;
        }

        let line_max_w = (inner_text_max_w - line.indent as f32).max(80.0);
        let first_fg = line
            .runs
            .first()
            .and_then(|r| r.color.as_deref())
            .and_then(parse_hex_color)
            .unwrap_or(default_fg);
        let first_fsz = line
            .runs
            .first()
            .and_then(|r| r.font_size)
            .map(|s| s as f32)
            .unwrap_or(base_font_px);
        let uniform_line = !rtf_line_has_inline_emoji(line)
            && line.runs.iter().all(|r| {
                let rfg = r
                    .color
                    .as_deref()
                    .and_then(parse_hex_color)
                    .unwrap_or(default_fg);
                let rfsz = r.font_size.map(|s| s as f32).unwrap_or(base_font_px);
                rfg == first_fg && (rfsz - first_fsz).abs() < 0.1 && r.bg_color.is_none()
            });

        if uniform_line {
            let mut html = String::with_capacity(128);
            let mut plain_acc = String::new();
            let mut codes = Codes::new(store, cx);
            for run in &line.runs {
                append_rtf_run_html(&mut html, run, &mut codes);
                plain_acc.push_str(&run.text);
            }
            let marker_el: Option<(AnyElement, f32)> = match line.list {
                zalo_app::rtf::RtfListKind::Unordered => Some((
                    div()
                        .pr(px(6.0))
                        .flex_shrink_0()
                        .text_size(px(first_fsz))
                        .font_weight(FontWeight::BOLD)
                        .text_color(pal.accent_fg)
                        .child("•")
                        .into_any_element(),
                    16.0,
                )),
                zalo_app::rtf::RtfListKind::Ordered => {
                    let ord_num = ord_counters
                        .get(&(line.indent / 16))
                        .copied()
                        .unwrap_or(0);
                    let marker = format!("{ord_num}.");
                    let mw = estimate_inline_run_px(&marker, first_fsz, 64.0) + 6.0;
                    Some((
                        div()
                            .pr(px(6.0))
                            .flex_shrink_0()
                            .text_size(px(first_fsz))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(pal.accent_fg)
                            .child(marker)
                            .into_any_element(),
                        mw,
                    ))
                }
                zalo_app::rtf::RtfListKind::None => None,
            };
            let marker_w = marker_el.as_ref().map(|(_, w)| *w).unwrap_or(0.0);
            let avail_w = (line_max_w - marker_w).max(60.0);
            let fit_w = estimate_plain_line_px(&plain_acc, first_fsz, avail_w);
            let line_h = px((first_fsz * 1.38).round());
            let tv_id = ElementId::Name(SharedString::from(format!(
                "rtf-tv-{seed:x}-{line_idx}"
            )));
            let tv_box = div()
                .w(px(fit_w))
                .max_w(px(avail_w))
                .min_w(px(0.0))
                .child(
                    codes.bind(TextView::html(tv_id, html), store, None, cx)
                        .selectable(true)
                        .text_size(px(first_fsz))
                        .line_height(line_h)
                        .text_color(first_fg),
                );
            if let Some((marker, _)) = marker_el {
                wrap = wrap.child(
                    div()
                        .pl(px(line.indent as f32))
                        .max_w(px(inner_text_max_w))
                        .min_w(px(0.0))
                        .flex()
                        .items_baseline()
                        .child(marker)
                        .child(tv_box),
                );
            } else {
                wrap = wrap.child(
                    div()
                        .pl(px(line.indent as f32))
                        .max_w(px(inner_text_max_w))
                        .min_w(px(0.0))
                        .child(tv_box),
                );
            }
            continue;
        }

        let mut row = div()
            .flex()
            .flex_wrap()
            .items_baseline()
            .max_w_full()
            .min_w(px(0.0))
            .pl(px(line.indent as f32));

        match line.list {
            zalo_app::rtf::RtfListKind::Unordered => {
                row = row.child(
                    div()
                        .pr(px(6.0))
                        .text_size(px(base_font_px))
                        .font_weight(FontWeight::BOLD)
                        .text_color(pal.accent_fg)
                        .child("•"),
                );
            }
            zalo_app::rtf::RtfListKind::Ordered => {
                row = row.child(
                    div()
                        .pr(px(6.0))
                        .text_size(px(base_font_px))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(pal.accent_fg)
                        .child(format!(
                            "{}.",
                            ord_counters
                                .get(&(line.indent / 16))
                                .copied()
                                .unwrap_or(0)
                        )),
                );
            }
            zalo_app::rtf::RtfListKind::None => {}
        }

        let mut tok_idx = 0usize;
        for (ri, run) in line.runs.iter().enumerate() {
            let fg = run
                .color
                .as_deref()
                .and_then(parse_hex_color)
                .unwrap_or(default_fg);
            let fsz = run.font_size.map(|s| s as f32).unwrap_or(base_font_px);
            let run_bg = run.bg_color.as_deref().and_then(parse_hex_color);
            let run_has_emoji = api::tokenize_emoji(&run.text)
                .iter()
                .any(|p| matches!(p, api::EmojiPart::Emoji { .. }));
            if !run_has_emoji && run_bg.is_none() && !run.text.is_empty() {
                let mut html = String::with_capacity(run.text.len() + 16);
                let mut codes = Codes::new(store, cx);
                append_rtf_run_html(&mut html, run, &mut codes);
                let fit_w = estimate_inline_run_px(&run.text, fsz, line_max_w);
                let line_h = px((fsz * 1.38).round());
                let tv_id = ElementId::Name(SharedString::from(format!(
                    "rtf-run-tv-{seed:x}-{line_idx}-{ri}"
                )));
                row = row.child(
                    div()
                        .w(px(fit_w))
                        .max_w_full()
                        .min_w(px(0.0))
                        .child(
                            codes.bind(TextView::html(tv_id, html), store, None, cx)
                                .selectable(true)
                                .text_size(px(fsz))
                                .line_height(line_h)
                                .text_color(fg),
                        ),
                );
                continue;
            }
            row = push_rtf_run_into_row(
                row,
                store,
                run,
                fsz,
                fg,
                run_bg,
                pal,
                seed,
                line_idx,
                &mut tok_idx,
                cx,
            );
        }

        wrap = wrap.child(row);
    }

    wrap.into_any_element()
}

// ---------------------------------------------------------------------------
// Sprite Emoji & Reaction bất đồng bộ (KHÔNG BAO GIỜ chặn UI thread)
// ---------------------------------------------------------------------------

fn render_async_emoji_sprite(
    store: &Entity<AppStore>,
    pos: &str,
    size_px: f32,
    pal: Palette,
    cx: &mut App,
) -> AnyElement {
    if let Some(cell) = request_emoji_for_store(store, pos, cx) {
        return div()
            .flex()
            .items_center()
            .justify_center()
            .mx(px(1.0))
            .size(px(size_px))
            .flex_shrink_0()
            .child(
                img(ImageSource::Render(cell))
                    .size(px(size_px))
                    .object_fit(ObjectFit::Contain),
            )
            .into_any_element();
    }
    // Chỉ dùng sprite emoji Zalo (không nháy sang font emoji hệ thống trong ~10ms chờ giải mã).
    div()
        .mx(px(1.0))
        .size(px(size_px))
        .rounded_full()
        .bg(hexa(0x94a3b8, if pal.is_dark { 0.10 } else { 0.12 }))
        .flex_shrink_0()
        .into_any_element()
}

/// Escape HTML an toàn để truyền văn bản thuần vào `TextView::html(...).selectable(true)`
/// (cho phép rê chuột bôi đen & `Ctrl+C` copy trực tiếp từng đoạn trong bong bóng chat).
fn escape_html_plain(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    append_escaped_html(&mut out, s);
    out
}

fn append_escaped_html(out: &mut String, s: &str) {
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(ch),
        }
    }
}

fn escape_html_attr(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

/// Dựng HTML cho tin nhắn chứa `@mention` (không có sprite emoji Zalo nội tuyến) để render bằng
/// `TextView::html(...).selectable(true)` — người dùng có thể rê chuột bôi đen chọn bất kỳ đoạn
/// văn bản nào kể cả xuyên qua `@tag`, đồng thời bấm `@tag` vẫn mở thẻ thành viên và bấm URL vẫn mở ngoài.
fn build_mention_rich_html(
    segs: &[MentionSegment],
    member_index: &api::GroupMemberIndex,
    codes: &mut Codes,
) -> (String, std::collections::HashMap<String, api::GroupMember>) {
    let mut html = String::with_capacity(256);
    let mut mention_targets = std::collections::HashMap::new();
    for seg in segs {
        match seg {
            MentionSegment::Text(t) => {
                for (li, line) in t.split('\n').enumerate() {
                    if li > 0 {
                        html.push_str("<br>");
                    }
                    for piece in copy_code::urls(line) {
                        match piece {
                            TextLinkPart::Plain(p) => codes.append(&mut html, p),
                            TextLinkPart::Url(u) => {
                                html.push_str("<a href=\"");
                                html.push_str(&escape_html_attr(u));
                                html.push_str("\">");
                                html.push_str(&escape_html_plain(u));
                                html.push_str("</a>");
                            }
                        }
                    }
                }
            }
            MentionSegment::Mention {
                text: label,
                uid,
                is_all,
            } => {
                let clickable = !*is_all && !uid.is_empty() && uid != "-1";
                if clickable {
                    let href = format!("zalux-mention://{uid}");
                    let member = member_index
                        .resolve(uid, label.trim_start_matches('@'))
                        .cloned()
                        .unwrap_or_else(|| api::GroupMember {
                            uid: uid.clone(),
                            name: label.trim_start_matches('@').to_string(),
                            ..Default::default()
                        });
                    mention_targets.insert(href.clone(), member);
                    html.push_str("<a href=\"");
                    html.push_str(&escape_html_attr(&href));
                    html.push_str("\"><b>");
                    html.push_str(&escape_html_plain(label));
                    html.push_str("</b></a>");
                } else {
                    html.push_str("<b>");
                    html.push_str(&escape_html_plain(label));
                    html.push_str("</b>");
                }
            }
        }
    }
    (html, mention_targets)
}

/// Tách URL dài không khoảng trắng (vd. GitLab MR / Google Docs) thành các đoạn nhỏ theo `/`, `-`, `?`, `&`
/// hoặc tối đa 28 ký tự để `flex_wrap` xuống dòng gọn bên trong bong bóng, không tràn ngang.
fn split_url_wrap_chunks(url: &str) -> Vec<&str> {
    if url.len() <= 28 {
        return vec![url];
    }
    let mut out = Vec::new();
    let mut start = 0usize;
    let mut chars_in_seg = 0usize;
    for (idx, ch) in url.char_indices() {
        chars_in_seg += 1;
        let is_break = matches!(ch, '/' | '?' | '&' | '=' | '#' | '-') && chars_in_seg >= 6;
        if is_break || chars_in_seg >= 28 {
            let end = idx + ch.len_utf8();
            out.push(&url[start..end]);
            start = end;
            chars_in_seg = 0;
        }
    }
    if start < url.len() {
        out.push(&url[start..]);
    }
    out
}

/// Ước lượng độ rộng tự nhiên cho 1 dòng text để `TextView::html` (mặc định giãn `w_full`)
/// co gọn vừa khít nội dung như bong bóng nhắn tin ngắn (vd "Cuộc gọi nhóm đã kết thúc")
/// thay vì bị kéo dài dư thừa sang phải, trong khi vẫn tự bó sát vào `max_inner_w` trên cửa sổ hẹp.
fn estimate_text_em_units(s: &str) -> f32 {
    let mut units = 0.0f32;
    for ch in s.chars() {
        units += match ch {
            ' ' | 'i' | 'l' | 'I' | 'j' | 't' | 'f' | 'r' | '.' | ',' | ':' | ';' | '!' | '\'' => 0.36,
            'm' | 'w' | 'M' | 'W' => 0.90,
            c if c.is_uppercase() => 0.74,
            c if !c.is_ascii() && (c as u32) > 0x2000 => 1.05,
            _ => 0.59,
        };
    }
    units
}

fn estimate_plain_line_px(line: &str, font_px: f32, max_inner_w: f32) -> f32 {
    let units = estimate_text_em_units(line);
    let cap = max_inner_w.clamp(120.0, 514.0);
    (units * font_px + 20.0).clamp(44.0, cap)
}

/// Ước lượng độ rộng sát chữ cho từng inline run (không cộng đệm +20px hay ép sàn 44px
/// như cả dòng đầy đủ, tránh tạo khoảng trống thừa giữa các đoạn khác màu trên cùng một dòng).
fn estimate_inline_run_px(text: &str, font_px: f32, max_w: f32) -> f32 {
    let units = estimate_text_em_units(text);
    let cap = max_w.max(6.0);
    (units * font_px + 3.0).clamp(4.0, cap)
}

/// Dựng 1 dòng văn bản thường hỗ trợ bôi đen chọn chữ bằng chuột + `Ctrl+C`.
#[allow(clippy::too_many_arguments)]
fn render_selectable_plain_line(
    store: &Entity<AppStore>,
    cx: &App,
    id: ElementId,
    line: &str,
    font_px: f32,
    max_inner_w: f32,
    line_h: gpui::Pixels,
    color: Hsla,
) -> AnyElement {
    let mut codes = Codes::new(store, cx);
    let mut html = String::with_capacity(line.len());
    codes.append(&mut html, line);
    let view = TextView::html(id, html);
    let view = if codes.is_empty() {
        view
    } else {
        codes.bind(view, store, None, cx)
    };
    let fit_w = estimate_plain_line_px(line, font_px, max_inner_w);
    div()
        .w(px(fit_w))
        .max_w_full()
        .min_w(px(0.0))
        .child(
            view.selectable(true)
                .text_size(px(font_px))
                .line_height(line_h)
                .text_color(color),
        )
        .into_any_element()
}

/// Đẩy các token emoji + chữ + URL của 1 đoạn inline vào hàng `flex_wrap`.
#[allow(clippy::too_many_arguments)]
fn push_inline_parts_into_row(
    mut row: gpui::Div,
    store: &Entity<AppStore>,
    text_seg: &str,
    font_px: f32,
    line_h: gpui::Pixels,
    emoji_px: f32,
    color: Hsla,
    pal: Palette,
    seed: u64,
    line_idx: usize,
    tok_idx: &mut usize,
    cx: &mut App,
) -> gpui::Div {
    let emoji_parts = copy_code::emoji(text_seg);
    for part in emoji_parts {
        match part {
            api::EmojiPart::Emoji { pos } => {
                row = row.child(render_async_emoji_sprite(store, &pos, emoji_px, pal, cx));
                *tok_idx += 1;
            }
            api::EmojiPart::Text(seg) => {
                for piece in copy_code::urls(&seg) {
                    match piece {
                        TextLinkPart::Plain(plain) => {
                            if !plain.is_empty() {
                                if let Some(el) = copy_code::inline(
                                    store, plain, font_px, line_h, color, seed, line_idx, *tok_idx, cx,
                                ) {
                                    row = row.child(el);
                                    *tok_idx += 1;
                                    continue;
                                }
                                // Gộp nhiều khoảng trắng ASCII liên tiếp thành 1 dấu cách giống trình duyệt
                                // (`white-space: normal` trên chat.zalo.me) để tránh dãn cách chữ kỳ lạ quanh `@mention`.
                                let mut collapsed = String::with_capacity(plain.len());
                                let mut prev_sp = false;
                                for ch in plain.chars() {
                                    if ch == ' ' {
                                        if !prev_sp {
                                            collapsed.push(' ');
                                            prev_sp = true;
                                        }
                                    } else {
                                        collapsed.push(ch);
                                        prev_sp = false;
                                    }
                                }
                                for chunk in collapsed.split_inclusive(' ') {
                                    row = row.child(
                                        div()
                                            .max_w_full()
                                            .min_w(px(0.0))
                                            .text_color(color)
                                            .text_size(px(font_px))
                                            .line_height(line_h)
                                            .child(chunk.to_string()),
                                    );
                                }
                            }
                        }
                        TextLinkPart::Url(url) => {
                            let link_key = format!("bub-lnk-{seed:x}-{line_idx}-{}", *tok_idx);
                            let is_link_hovered = is_hovered_link(&link_key);
                            let link_fg = if is_link_hovered {
                                if pal.is_dark { hex(0x8ecaff) } else { hex(0x0056d6) }
                            } else {
                                pal.accent_fg
                            };
                            let link_hover_bg = pal.accent_soft;
                            for (ci, uchunk) in split_url_wrap_chunks(url).into_iter().enumerate() {
                                let url_owned = url.to_string();
                                let st_hov = store.clone();
                                let lkey_hov = link_key.clone();
                                let link_id = ElementId::Name(SharedString::from(format!(
                                    "bub-link-{seed:x}-{line_idx}-{}-{ci}",
                                    *tok_idx
                                )));
                                row = row.child(
                                    div()
                                        .id(link_id)
                                        .max_w_full()
                                        .min_w(px(0.0))
                                        .rounded(px(3.0))
                                        .when(is_link_hovered, move |s| s.bg(link_hover_bg))
                                        .text_color(link_fg)
                                        .text_size(px(font_px))
                                        .line_height(line_h)
                                        .underline()
                                        .cursor_pointer()
                                        .on_hover(move |hovered, _window, cx| {
                                            if set_hovered_link(&lkey_hov, ci, *hovered) {
                                                st_hov.update(cx, |_s, cx| cx.notify());
                                            }
                                        })
                                        .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                            cx.stop_propagation();
                                        })
                                        .on_click(move |_, _, cx| {
                                            cx.stop_propagation();
                                            crate::app::open_external(&url_owned);
                                        })
                                        .child(uchunk.to_string()),
                                );
                            }
                        }
                    }
                    *tok_idx += 1;
                }
            }
        }
    }
    row
}

/// Dựng văn bản tin nhắn với sprite emoji Zalo bất đồng bộ (`request_emoji_for_store`)
/// + tự phóng to 38px cho tin chỉ gồm 1..=3 emoji + liên kết URL tự xuống dòng + bôi đen chọn copy.
fn render_bubble_rich_text(
    store: &Entity<AppStore>,
    text: &str,
    font_px: f32,
    max_inner_w: f32,
    color: Hsla,
    pal: Palette,
    cx: &mut App,
) -> AnyElement {
    // Tin chỉ gồm 1..=3 emoji/emoticon → phóng to sắc nét 38px.
    if api::emoji_only_count(text).is_some() {
        let mut row = div().flex().items_center().gap(px(4.0)).py(px(2.0));
        for part in api::tokenize_emoji(text.trim()) {
            if let api::EmojiPart::Emoji { pos } = part {
                row = row.child(render_async_emoji_sprite(store, &pos, 38.0, pal, cx));
            }
        }
        return row.into_any_element();
    }

    let seed = hash_u64(text);
    let emoji_px = (font_px * 1.24).round().clamp(16.0, 24.0);
    let line_h = px((font_px * 1.35).round());

    let mut col = div()
        .max_w(px(max_inner_w))
        .min_w(px(0.0))
        .flex()
        .flex_col()
        .gap(px(0.0))
        .text_size(px(font_px))
        .line_height(line_h)
        .text_color(color);

    for (line_idx, line) in text.split('\n').enumerate() {
        if line.is_empty() {
            col = col.child(div().h(px((font_px * 0.48).round())));
            continue;
        }

        let plain = crate::message_code::prose(line);
        let emoji_parts = api::tokenize_emoji(&plain);
        let has_emoji = emoji_parts
            .iter()
            .any(|p| matches!(p, api::EmojiPart::Emoji { .. }));
        let has_url = plain.contains("http://") || plain.contains("https://");

        if !has_emoji && !has_url {
            let line_id = ElementId::Name(SharedString::from(format!("bub-sel-{seed:x}-{line_idx}")));
            col = col.child(render_selectable_plain_line(
                store, cx, line_id, line, font_px, max_inner_w, line_h, color,
            ));
            continue;
        }

        let row = div()
            .flex()
            .flex_wrap()
            .items_center()
            .w_full()
            .max_w_full()
            .min_w(px(0.0))
            .text_size(px(font_px))
            .line_height(line_h);
        let mut tok_idx = 0usize;
        let row = push_inline_parts_into_row(
            row, store, line, font_px, line_h, emoji_px, color, pal, seed, line_idx, &mut tok_idx, cx,
        );
        col = col.child(row);
    }

    col.into_any_element()
}

// ---------------------------------------------------------------------------
// Văn bản kèm @mention bấm mở profile + Emoji sprite bất đồng bộ + Link wrap (#0005)
// ---------------------------------------------------------------------------

static HOVERED_MENTION_KEY: std::sync::OnceLock<std::sync::Mutex<Option<(String, usize)>>> =
    std::sync::OnceLock::new();

fn hovered_mention_key() -> &'static std::sync::Mutex<Option<(String, usize)>> {
    HOVERED_MENTION_KEY.get_or_init(|| std::sync::Mutex::new(None))
}

static HOVERED_LINK_KEY: std::sync::OnceLock<std::sync::Mutex<Option<(String, usize)>>> =
    std::sync::OnceLock::new();

fn hovered_link_key() -> &'static std::sync::Mutex<Option<(String, usize)>> {
    HOVERED_LINK_KEY.get_or_init(|| std::sync::Mutex::new(None))
}

fn is_hovered_link(key: &str) -> bool {
    hovered_link_key()
        .lock()
        .ok()
        .and_then(|g| g.as_ref().map(|(k, _)| k == key))
        .unwrap_or(false)
}

fn set_hovered_link(key: &str, part_idx: usize, hovered: bool) -> bool {
    let Ok(mut g) = hovered_link_key().lock() else {
        return false;
    };
    if hovered {
        let was_same_group = g.as_ref().is_some_and(|(k, _)| k == key);
        *g = Some((key.to_string(), part_idx));
        !was_same_group
    } else if g
        .as_ref()
        .is_some_and(|(k, idx)| k == key && *idx == part_idx)
    {
        *g = None;
        true
    } else {
        false
    }
}

/// Thay tên hiển thị của các đoạn `@mention` thành `@<biệt danh>` bằng tra cứu O(1)
/// từ `AppStore::alias_of` (giữ nguyên `@All` và không sửa dữ liệu tin nhắn gốc).
fn apply_aliases_to_mention_segments(
    store: &AppStore,
    segs: &mut [MentionSegment],
    member_index: &api::GroupMemberIndex,
) {
    if store.user_aliases.is_empty() {
        return;
    }
    for seg in segs.iter_mut() {
        let MentionSegment::Mention { text, uid, is_all } = seg else {
            continue;
        };
        if *is_all {
            continue;
        }
        let raw_name = text.trim_start_matches('@').trim();
        let uid_trimmed = uid.trim();
        let (eff_uid, global) =
            if !uid_trimmed.is_empty() && uid_trimmed != "0" && uid_trimmed != "-1" {
                let g = member_index
                    .get_by_uid(uid_trimmed)
                    .map(|mm| mm.global.as_str())
                    .unwrap_or("");
                (uid_trimmed, g)
            } else if let Some(mm) = member_index.resolve("", raw_name) {
                (mm.uid.trim(), mm.global.as_str())
            } else {
                ("", "")
            };
        if let Some(alias) = store.alias_of(eff_uid, global) {
            *text = format!("@{alias}");
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn render_mention_rich_text(
    store: &Entity<AppStore>,
    text: &str,
    mentions: &[api::MentionSpan],
    member_index: &api::GroupMemberIndex,
    font_px: f32,
    max_inner_w: f32,
    color: Hsla,
    pal: Palette,
    msg_idx: usize,
    cx: &mut App,
) -> AnyElement {
    let mut segs = if !mentions.is_empty() || !text.contains('@') {
        split_mentions(text, mentions, &[])
    } else {
        let s = store.read(cx);
        split_mentions(text, mentions, &s.group_info.members)
    };
    let has_mention = segs
        .iter()
        .any(|s| matches!(s, MentionSegment::Mention { .. }));

    if !has_mention {
        return render_bubble_rich_text(store, text, font_px, max_inner_w, color, pal, cx);
    }

    apply_aliases_to_mention_segments(store.read(cx), &mut segs, member_index);

    let seed = hash_u64(text) ^ (msg_idx as u64 * 131);
    let emoji_px = (font_px * 1.24).round().clamp(16.0, 24.0);
    let line_h = px((font_px * 1.35).round());

    // Nhánh chuẩn (#19): khi tin nhắn có `@mention` nhưng không chứa sprite emoji Zalo nội tuyến,
    // render trọn gói qua `TextView::html(...).selectable(true)` để bôi đen & `Ctrl+C` được bất kỳ
    // đoạn văn bản nào trong tin nhắn (kể cả trên cùng dòng với `@tag` và xuyên nhiều dòng),
    // đồng thời bấm `@tag` vẫn mở thẻ thành viên và bấm URL vẫn mở trình duyệt ngoài.
    let has_inline_emoji = api::tokenize_emoji(&crate::message_code::prose(text))
        .iter()
        .any(|p| matches!(p, api::EmojiPart::Emoji { .. }));
    if !has_inline_emoji {
        let mut codes = Codes::new(store, cx);
        let (html, mention_targets) = build_mention_rich_html(&segs, member_index, &mut codes);
        let display_text: String = segs
            .iter()
            .map(|seg| match seg {
                MentionSegment::Text(t) => t.as_str(),
                MentionSegment::Mention { text, .. } => text.as_str(),
            })
            .collect();
        let fit_w = display_text
            .split('\n')
            .map(|line| estimate_plain_line_px(line, font_px, max_inner_w))
            .fold(44.0f32, f32::max);
        let tv_id = ElementId::Name(SharedString::from(format!("mtn-tv-{msg_idx}-{seed:x}")));
        return div()
            .w(px(fit_w))
            .max_w(px(max_inner_w))
            .min_w(px(0.0))
            .child(
                codes.bind(TextView::html(tv_id, html), store, Some(mention_targets), cx)
                    .selectable(true)
                    .text_size(px(font_px))
                    .line_height(line_h)
                    .text_color(color),
            )
            .into_any_element();
    }

    let mut col = div()
        .max_w(px(max_inner_w))
        .min_w(px(0.0))
        .flex()
        .flex_col()
        .gap(px(0.0))
        .text_size(px(font_px))
        .line_height(line_h)
        .text_color(color);

    let new_row = || {
        div()
            .flex()
            .flex_wrap()
            .items_center()
            .w_full()
            .max_w_full()
            .min_w(px(0.0))
            .text_size(px(font_px))
            .line_height(line_h)
    };

    let mut cur_row = new_row();
    let mut cur_has_content = false;
    // Phân biệt dòng đã đẩy trực tiếp (`render_selectable_plain_line`) với dòng trống thật (`\n\n`)
    // để không bao giờ chèn khe trống giả giữa 2 dòng Enter liên tiếp.
    let mut prev_line_emitted = false;
    let mut line_idx = 0usize;
    let mut tok_idx = 0usize;

    let segs_len = segs.len();
    for (si, seg) in segs.into_iter().enumerate() {
        match seg {
            MentionSegment::Text(t) => {
                let parts: Vec<&str> = t.split('\n').collect();
                for (pi, piece) in parts.iter().enumerate() {
                    if pi > 0 {
                        if cur_has_content {
                            col = col.child(cur_row);
                        } else if !prev_line_emitted {
                            col = col.child(div().h(px((font_px * 0.48).round())));
                        }
                        cur_row = new_row();
                        cur_has_content = false;
                        prev_line_emitted = false;
                        line_idx += 1;
                    }
                    if !piece.is_empty() {
                        // Nếu đoạn nằm trên dòng riêng không có @mention/URL/emoji → dùng TextView selectable!
                        let has_emo = api::tokenize_emoji(piece)
                            .iter()
                            .any(|p| matches!(p, api::EmojiPart::Emoji { .. }));
                        let has_url = piece.contains("http://") || piece.contains("https://");
                        let is_standalone_line =
                            pi > 0 && (pi + 1 < parts.len() || si + 1 == segs_len);
                        if is_standalone_line && !has_emo && !has_url {
                            let lid = ElementId::Name(SharedString::from(format!(
                                "mtn-sel-{seed:x}-{si}-{pi}"
                            )));
                            col = col.child(render_selectable_plain_line(
                                store, cx, lid, piece, font_px, max_inner_w, line_h, color,
                            ));
                            cur_has_content = false;
                            prev_line_emitted = true;
                        } else {
                            cur_row = push_inline_parts_into_row(
                                cur_row,
                                store,
                                piece,
                                font_px,
                                line_h,
                                emoji_px,
                                color,
                                pal,
                                seed ^ (si as u64 * 17),
                                line_idx,
                                &mut tok_idx,
                                cx,
                            );
                            cur_has_content = true;
                            prev_line_emitted = false;
                        }
                    }
                }
            }
            MentionSegment::Mention {
                text: label,
                uid,
                is_all,
            } => {
                let mem_match = member_index
                    .resolve(&uid, label.trim_start_matches('@'))
                    .cloned();
                let clickable_mention = !is_all && !uid.is_empty() && uid != "-1";
                let mention_key = format!("{msg_idx}-{si}");
                let is_mention_hovered = clickable_mention
                    && hovered_mention_key()
                        .lock()
                        .ok()
                        .and_then(|g| g.as_ref().map(|(k, _)| k == &mention_key))
                        .unwrap_or(false);
                let chip_fg = if is_all {
                    pal.amber
                } else if is_mention_hovered {
                    if pal.is_dark {
                        hex(0x9bd2ff)
                    } else {
                        hex(0x0056d6)
                    }
                } else {
                    pal.accent_fg
                };
                // Tách theo từng từ để tên @mention dài tự xuống dòng gọn trong bong bóng hẹp;
                // dùng chung `(mention_key, wi)` để khi rê chuột giữa các từ không bao giờ mất hover,
                // toàn bộ tên đồng loạt sáng + gạch chân rõ ràng.
                for (wi, word) in label.split_inclusive(' ').enumerate() {
                    let st = store.clone();
                    let st_hov = store.clone();
                    let mkey_hov = mention_key.clone();
                    let label_click = label.clone();
                    let uid_click = uid.clone();
                    let mem_click = mem_match.clone();
                    let hover_bg = pal.accent_soft;
                    cur_row = cur_row.child(
                        div()
                            .id(ElementId::Name(SharedString::from(format!(
                                "mtn-{msg_idx}-{si}-{wi}"
                            ))))
                            .max_w_full()
                            .min_w(px(0.0))
                            .rounded(px(3.0))
                            .when(is_mention_hovered, move |el| el.bg(hover_bg))
                            .text_size(px(font_px))
                            .line_height(line_h)
                            .font_weight(if is_all {
                                FontWeight::SEMIBOLD
                            } else {
                                FontWeight::MEDIUM
                            })
                            .text_color(chip_fg)
                            .when(clickable_mention, |el| {
                                el.cursor_pointer()
                                    .on_hover(move |hovered, _window, cx| {
                                        let changed = if let Ok(mut g) = hovered_mention_key().lock() {
                                            if *hovered {
                                                let was_same =
                                                    g.as_ref().is_some_and(|(k, _)| k == &mkey_hov);
                                                *g = Some((mkey_hov.clone(), wi));
                                                !was_same
                                            } else if g.as_ref().is_some_and(|(k, idx)| {
                                                k == &mkey_hov && *idx == wi
                                            }) {
                                                *g = None;
                                                true
                                            } else {
                                                false
                                            }
                                        } else {
                                            false
                                        };
                                        if changed {
                                            st_hov.update(cx, |_s, cx| cx.notify());
                                        }
                                    })
                                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                                    .on_click(move |_, _, cx| {
                                        cx.stop_propagation();
                                        let member = mem_click.clone().unwrap_or_else(|| api::GroupMember {
                                            uid: uid_click.clone(),
                                            name: label_click.trim_start_matches('@').to_string(),
                                            ..Default::default()
                                        });
                                        social_actions::open_person_card(st.clone(), member, cx);
                                    })
                            })
                            .child(word.to_string()),
                    );
                }
                cur_has_content = true;
                prev_line_emitted = false;
            }
        }
    }

    if cur_has_content {
        col = col.child(cur_row);
    }

    col.into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_bankcard_html_extracts_bin_account_bank_and_holder() {
        let html = r#"<div class="bank_card"><span id="bank_bin">970436</span><div class="bank_info">Vietcombank</div><div class="number_text">0123456789</div><div class="account_name">NGUYEN VAN A</div></div>"#;
        let card = parse_bankcard_html(html).expect("bankcard parsed");
        assert_eq!(card.bin, "970436");
        assert_eq!(card.short_name, "VCB");
        assert_eq!(card.bank_name, "Vietcombank");
        assert_eq!(card.account_no, "0123456789");
        assert_eq!(card.holder, "NGUYEN VAN A");
        assert!(card.bank_qr_url().starts_with("data:image/png;base64,"));
    }

    #[test]
    fn parse_bankcard_html_falls_back_to_plain_text_bank_syntax() {
        let html = "<html><body><p>MB Bank</p><p>9988776655</p><p>TRAN VAN B</p></body></html>";
        let card = parse_bankcard_html(html).expect("fallback syntax parsed");
        assert_eq!(card.bin, "970422");
        assert_eq!(card.short_name, "MB");
        assert_eq!(card.account_no, "9988776655");
    }

    #[test]
    fn quote_of_prefers_preparsed_quote_meta_without_reparsing_raw_json() {
        let m = api::Message {
            raw: "not-even-valid-json{{{".into(),
            quote: Some(api::QuoteMeta {
                owner: "Minh".into(),
                owner_id: "100001".into(),
                msg: "".into(),
                msg_id: "m99".into(),
                cli_id: "c99".into(),
                ts: 1_700_000_000_000,
                thumb: "https://example.com/t.jpg".into(),
                media_type: "photo".into(),
            }),
            ..Default::default()
        };
        let q = quote_of(&m).expect("pre-parsed quote used");
        assert_eq!(q.owner, "Minh");
        assert_eq!(q.owner_id, "100001");
        assert_eq!(q.msg_id, "m99");
        assert!(!q.msg.is_empty());
    }

    #[test]
    fn build_mention_rich_html_escapes_text_and_builds_clickable_mention_links() {
        let segs = vec![
            MentionSegment::Text("Chào ".into()),
            MentionSegment::Mention {
                text: "@Nguyễn An".into(),
                uid: "1001".into(),
                is_all: false,
            },
            MentionSegment::Text(" xem <link> https://example.com/a?x=1&y=2\nDòng 2 ".into()),
            MentionSegment::Mention {
                text: "@All".into(),
                uid: "-1".into(),
                is_all: true,
            },
        ];
        let (html, targets) = build_mention_rich_html(&segs, &api::GroupMemberIndex::default(), &mut Codes::default());
        assert!(html.contains("<a href=\"zalux-mention://1001\"><b>@Nguyễn An</b></a>"));
        assert!(html.contains("&lt;link&gt;"));
        assert!(html.contains("<a href=\"https://example.com/a?x=1&amp;y=2\">https://example.com/a?x=1&amp;y=2</a>"));
        assert!(html.contains("<br>Dòng 2 "));
        assert!(html.contains("<b>@All</b>"));
        assert_eq!(targets.get("zalux-mention://1001").unwrap().uid, "1001");
        assert!(!targets.contains_key("zalux-mention://-1"));
    }

    #[test]
    fn voice_timeline_advances_and_clamps_each_bar() {
        let total = Duration::from_secs(6);
        assert_eq!(voice_bar_fill(Duration::ZERO, total, 0), 0.0);
        assert_eq!(voice_bar_fill(Duration::from_secs(3), total, 8), 1.0);
        assert_eq!(voice_bar_fill(Duration::from_secs(3), total, 9), 0.0);
        assert!((voice_bar_fill(Duration::from_millis(1500), total, 4) - 0.5).abs() < 0.001);
        assert_eq!(voice_bar_fill(Duration::from_secs(8), total, 17), 1.0);
        assert_eq!(voice_bar_fill(Duration::from_secs(1), Duration::ZERO, 0), 0.0);
    }

    #[test]
    fn voice_waveform_uses_samples_from_object_or_string_params() {
        let mut samples = vec![0; VOICE_WAVE_BARS];
        samples[VOICE_WAVE_BARS - 1] = 100;
        let params = serde_json::json!({"waveformSamples": samples});
        for params in [params.clone(), Value::String(params.to_string())] {
            let msg = api::Message {
                raw: serde_json::json!({"params": params}).to_string(),
                ..Default::default()
            };
            let heights = voice_waveform_heights(&msg);
            assert_eq!(heights[0], 6.0);
            assert_eq!(heights[VOICE_WAVE_BARS - 1], 22.0);
        }
    }

    #[test]
    fn voice_waveform_handles_empty_or_silent_samples() {
        for samples in [vec![], vec![0; 30]] {
            let msg = api::Message {
                raw: serde_json::json!({"params": {"waveformSamples": samples}}).to_string(),
                ..Default::default()
            };
            let heights = voice_waveform_heights(&msg);
            assert!(heights.iter().all(|h| (6.0..=22.0).contains(h)));
            assert_eq!(heights, voice_waveform_heights(&msg));
        }
    }

    #[test]
    fn voice_duration_reads_nested_milliseconds() {
        for params in [
            serde_json::json!({"duration": 4096}),
            serde_json::json!(r#"{"duration":4096}"#),
        ] {
            let m = api::Message {
                raw: serde_json::json!({"params": params}).to_string(),
                ..Default::default()
            };
            assert_eq!(voice_duration(&m), 5);
            assert_eq!(voice_duration_ms(&m), 4096);
        }
    }

    #[test]
    fn recalled_orig_media_extracts_photo_and_video_from_orig_content() {
        let orig_photo = serde_json::json!({
            "href": "https://f-zalo.zdn.vn/normal.jpg",
            "thumb": "https://f-zalo.zdn.vn/thumb.jpg",
            "params": r#"{"hd":"https://f-zalo.zdn.vn/hd.jpg"}"#,
        })
        .to_string();
        let m_photo = api::Message {
            raw: serde_json::json!({
                "orig_type": "chat.photo",
                "orig_text": "[Ảnh]",
                "orig_content": orig_photo,
            })
            .to_string(),
            ..Default::default()
        };
        assert_eq!(
            recalled_orig_media(&m_photo),
            Some((
                "https://f-zalo.zdn.vn/hd.jpg".to_string(),
                "https://f-zalo.zdn.vn/thumb.jpg".to_string(),
                false,
            ))
        );

        let orig_video = serde_json::json!({
            "href": "https://f-zalo.zdn.vn/clip.mp4",
            "thumb": "https://f-zalo.zdn.vn/clip_thumb.jpg",
        })
        .to_string();
        let m_vid = api::Message {
            raw: serde_json::json!({
                "orig_type": "chat.video.msg",
                "orig_text": "[Video]",
                "orig_content": orig_video,
            })
            .to_string(),
            ..Default::default()
        };
        assert_eq!(
            recalled_orig_media(&m_vid),
            Some((
                "https://f-zalo.zdn.vn/clip.mp4".to_string(),
                "https://f-zalo.zdn.vn/clip_thumb.jpg".to_string(),
                true,
            ))
        );

        // Link preview web (chat.recommended / webchat có OG thumb hoặc chứa chữ "video") không được nhận nhầm là ảnh/video.
        let orig_link = serde_json::json!({
            "href": "https://example.com/watch-video/123",
            "thumb": "https://cdn.example.com/og-preview.jpg",
        })
        .to_string();
        let m_link = api::Message {
            raw: serde_json::json!({
                "orig_type": "chat.recommended",
                "orig_text": "https://example.com/watch-video/123",
                "orig_content": orig_link,
            })
            .to_string(),
            ..Default::default()
        };
        assert_eq!(recalled_orig_media(&m_link), None);
    }

    #[test]
    fn parse_quote_rejects_external_web_href_as_thumb() {
        let v = serde_json::json!({
            "quote": {
                "owner": "Alice",
                "msg": "Check this article",
                "attach": serde_json::json!({
                    "href": "https://news.example.com/article",
                    "thumb": "https://news.example.com/og.jpg",
                    "title": "News"
                }).to_string()
            }
        });
        let q = parse_quote(&v).expect("quote");
        assert!(
            q.thumb.is_empty(),
            "external web URL must not be placed in quote thumb: {}",
            q.thumb
        );
    }

    #[test]
    fn quote_of_masks_e2ee_ciphertext() {
        let ct = "ATMKIQUIDDCO1PXTVuRvcifS6x5OHmnnHcjZN/lR5hh4eWPIExACGAAiIPJq0W17ANeC9LPfht8Mq8T/ZTkMuqVBN0bik/rAZjlG448Sr7Yc4fk=";
        let m = api::Message {
            quote: Some(api::QuoteMeta {
                owner: "Bob".into(),
                msg: ct.into(),
                thumb: ct.into(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let q = quote_of(&m).expect("quote");
        assert!(!q.msg.contains("ATMKIQ"), "E2EE ciphertext must be masked in quote_of: {}", q.msg);
        assert!(q.thumb.is_empty(), "E2EE ciphertext must not leak in quote thumb");

        let raw_v = serde_json::json!({
            "quote": {
                "owner": "Bob",
                "msg": ct,
                "thumb": ct
            }
        });
        let q2 = parse_quote(&raw_v).expect("parse_quote");
        assert!(!q2.msg.contains("ATMKIQ"), "E2EE ciphertext must be masked in parse_quote: {}", q2.msg);
        assert!(q2.thumb.is_empty());
    }

    #[test]
    fn quote_of_hides_raw_zalo_photo_cdn_url_and_uses_thumb() {
        let m = api::Message {
            quote: Some(api::QuoteMeta {
                owner: "Kiên Văn Long".into(),
                msg: "https://photo-stal-3.zdn.vn/gr/589841b657e1fdbfa4f0/2aOboRIm.jpg".into(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let q = quote_of(&m).expect("quote");
        assert!(!q.msg.contains("photo-stal"), "raw CDN URL must not leak: {}", q.msg);
        assert_eq!(q.thumb, "https://photo-stal-3.zdn.vn/gr/589841b657e1fdbfa4f0/2aOboRIm.jpg");
    }

    #[test]
    fn append_rtf_run_html_preserves_styles_and_links() {
        let run = zalo_app::rtf::RtfRun {
            text: "Xem <link> https://zalo.me/test nhé".into(),
            bold: true,
            italic: true,
            underline: false,
            strike: false,
            color: Some("#c62828".into()),
            bg_color: None,
            font_size: None,
        };
        let mut html = String::new();
        append_rtf_run_html(&mut html, &run, &mut Codes::default());
        assert!(html.starts_with("<b><i>"));
        assert!(html.ends_with("</i></b>"));
        assert!(html.contains("&lt;link&gt;"));
        assert!(html.contains("<a href=\"https://zalo.me/test\">https://zalo.me/test</a>"));

        // Inline run ngắn ("A") không được ép sàn 44px như cả dòng đầy đủ.
        let short_w = estimate_inline_run_px("A", 14.0, 300.0);
        assert!(short_w < 20.0, "inline run width should stay tight: {short_w}");
        let long_w = estimate_inline_run_px("Đoạn văn bản rất dài vượt quá khung hiển thị tối đa", 14.0, 120.0);
        assert!((long_w - 120.0).abs() < 0.01);
    }

    #[test]
    fn group_sender_quote_and_mentions_use_o1_user_aliases_and_preserve_self() {
        let mut s = AppStore::new();
        s.my_uid = "u_me".into();
        let mut aliases = std::collections::HashMap::new();
        aliases.insert("u_me".into(), "Biệt danh tự đặt".into());
        aliases.insert("u_dam".into(), "Anh Đam (Admin)".into());
        aliases.insert("u_hung".into(), "Hưng — Web".into());
        s.set_user_aliases(aliases);

        let msg = api::Message {
            sender: "Hoàng Văn Đam".into(),
            sender_uid: "u_dam".into(),
            ..Default::default()
        };
        let empty_idx = api::GroupMemberIndex::default();
        let (_, display_name, _) =
            sender_avatar_for_msg(&s, &msg, true, "", "NhiemVuCheo.Com", &empty_idx);
        assert_eq!(display_name, "Anh Đam (Admin)");

        // Quote của chính mình phải luôn trả "Bạn" kể cả khi map alias có key my_uid.
        assert_eq!(
            resolve_quote_owner_name(&s, "Tôi", "u_me", crate::i18n::Lang::Vi),
            "Bạn"
        );
        assert_eq!(
            resolve_quote_owner_name(&s, "Hưng Trần", "u_hung", crate::i18n::Lang::Vi),
            "Hưng — Web"
        );

        let mut segs = vec![
            MentionSegment::Mention {
                text: "@Hoàng Văn Đam".into(),
                uid: "u_dam".into(),
                is_all: false,
            },
            MentionSegment::Text(" chào anh".into()),
            MentionSegment::Mention {
                text: "@All".into(),
                uid: "-1".into(),
                is_all: true,
            },
        ];
        apply_aliases_to_mention_segments(&s, &mut segs, &empty_idx);
        assert!(matches!(
            &segs[0],
            MentionSegment::Mention { text, .. } if text == "@Anh Đam (Admin)"
        ));
        assert!(matches!(
            &segs[2],
            MentionSegment::Mention { text, is_all: true, .. } if text == "@All"
        ));
    }
}
