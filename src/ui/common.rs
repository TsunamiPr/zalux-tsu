//! Widget & hàm định dạng dùng chung cho toàn bộ giao diện GPUI của Zalux:
//! - Định dạng thời gian, kích thước tệp, thời lượng, chữ cái đầu avatar, màu avatar theo seed.
//! - Phân tách `@mention` chuẩn UTF-16 & bộ phân tách URL + mã emoji Zalo.
//! - Thành phần GPUI tái sử dụng: `render_avatar`, `render_async_img`, `render_sticker_img`,
//!   `render_rich_text`, `pill_badge`, `modal_backdrop`, `modal_header`, `action_btn`,
//!   `icon_btn`, `toast_banner`, `clamp_popover_pos`.

use std::collections::HashMap;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use gpui::prelude::*;
use crate::ui::zoom::px;
use gpui::{
    Animation, AnimationExt as _, AnyElement, App, AsyncApp, BoxShadow, Div, ElementId, Entity,
    FontWeight, Hsla, ImageSource, MouseButton, ObjectFit, RenderImage, SharedString, Window, div,
    ease_out_quint, img, point,
};
use gpui_component::scroll::{Scrollbar, ScrollbarHandle, ScrollbarMode};
use time::format_description::FormatItem;
use time::macros::format_description;
use time::{OffsetDateTime, UtcOffset};

use crate::api;
use crate::app::{AppEvent, AppStore, media_cache};
use crate::i18n::{self, Lang};
use crate::ui::icons::{IconKind, icon};
use crate::ui::theme::{Palette, hex, hexa};

#[allow(unused_imports)]
pub use crate::ui::media::{MediaKind, MediaSrc, media_src};

/// Thanh cuộn dọc chuẩn đồng bộ sáng/tối dùng chung cho mọi khung danh sách GPUI
/// (`ScrollHandle`, `ListState`, `UniformListScrollHandle`).
pub fn vertical_scrollbar<H: ScrollbarHandle + Clone>(
    id: impl Into<ElementId>,
    scroll_handle: &H,
    pal: Palette,
) -> Scrollbar {
    let thumb_bg = if pal.is_dark {
        hexa(0x94a3b8, 0.34)
    } else {
        hexa(0x64748b, 0.30)
    };
    let thumb_hover = if pal.is_dark {
        hexa(0xcbd5e1, 0.56)
    } else {
        hexa(0x475569, 0.52)
    };
    let thumb_active = if pal.is_dark {
        hexa(0xe2e8f0, 0.72)
    } else {
        hexa(0x334155, 0.68)
    };
    Scrollbar::vertical(scroll_handle)
        .id(id)
        .mode(ScrollbarMode::Always)
        .styles(move |styles| {
            styles
                .track(|s| s.bg(gpui::transparent_black()))
                .thumb(move |s| s.bg(thumb_bg))
                .thumb_hover(move |s| s.bg(thumb_hover))
                .thumb_active(move |s| s.bg(thumb_active))
        })
}

/// Thanh cuộn dọc tự ẩn (`ScrollbarMode::Scrolling`) dành cho các panel hẹp
/// (Sidebar tìm kiếm, Info panel, Picker) để giao diện gọn gàng hơn khi không cuộn.
pub fn vertical_scrollbar_auto<H: ScrollbarHandle + Clone>(
    id: impl Into<ElementId>,
    scroll_handle: &H,
    pal: Palette,
) -> Scrollbar {
    vertical_scrollbar(id, scroll_handle, pal).mode(ScrollbarMode::Scrolling)
}

#[allow(dead_code)]
pub const EMOJIS: &[&str] = &[
    "😀", "😄", "😁", "😆", "😅", "😂", "🙂", "😉", "😊", "😍", "🥰", "😘", "😋", "😎", "🤓", "🤔",
    "😐", "😴", "😢", "😭", "😡", "🤯", "🥳", "😇", "🤗", "🤭", "🫡", "🙃", "😌", "😏", "👍", "👎",
    "👏", "🙏", "🤝", "💪", "✌️", "👌", "🤙", "🫶", "❤️", "🧡", "💛", "💚", "💙", "💜", "🖤", "💔",
    "💯", "🔥", "✨", "🎉", "🎁", "☕", "🍺", "🍜", "🌸", "🌙", "⭐", "✅",
];

const HM: &[FormatItem<'static>] = format_description!("[hour]:[minute]");
const DM: &[FormatItem<'static>] = format_description!("[day]/[month]");
const DMY: &[FormatItem<'static>] = format_description!("[day]/[month]/[year]");

// ---------------------------------------------------------------------------
// Thời gian, kích thước, thời lượng & định dạng chuỗi thuần
// ---------------------------------------------------------------------------

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn local_offset() -> UtcOffset {
    static OFF: OnceLock<UtcOffset> = OnceLock::new();
    *OFF.get_or_init(|| UtcOffset::current_local_offset().unwrap_or(UtcOffset::UTC))
}

fn at(ts_ms: i64) -> Option<OffsetDateTime> {
    OffsetDateTime::from_unix_timestamp(ts_ms / 1000)
        .ok()
        .map(|d| d.to_offset(local_offset()))
}

/// Giờ ngắn `HH:MM` cho bong bóng tin nhắn.
pub fn fmt_time(ts_ms: i64) -> String {
    if ts_ms <= 0 {
        return String::new();
    }
    at(ts_ms).and_then(|d| d.format(HM).ok()).unwrap_or_default()
}

/// Ngày giờ đầy đủ `HH:MM:SS · dd/mm/yyyy` cho modal Thông tin tin nhắn.
pub fn full_datetime(ts_ms: i64) -> String {
    if ts_ms <= 0 {
        return "—".into();
    }
    let Some(d) = at(ts_ms) else {
        return "—".into();
    };
    format!(
        "{:02}:{:02}:{:02} · {:02}/{:02}/{:04}",
        d.hour(),
        d.minute(),
        d.second(),
        d.day(),
        u8::from(d.month()),
        d.year()
    )
}

/// Thời gian tương đối cho danh sách hội thoại:
/// hôm nay → `HH:MM`, hôm qua → `Hôm qua`/`Yesterday`, cùng năm → `dd/mm`, năm khác → `dd/mm/yyyy`.
pub fn fmt_rel_time(ts_ms: i64, lang: Lang) -> String {
    if ts_ms <= 0 {
        return String::new();
    }
    let Some(d) = at(ts_ms) else {
        return String::new();
    };
    let now = OffsetDateTime::now_utc().to_offset(local_offset());
    let today = now.date();
    if d.date() == today {
        d.format(HM).unwrap_or_default()
    } else if d.date() == today.previous_day().unwrap_or(today) {
        i18n::t(lang, "Hôm qua", "Yesterday").to_string()
    } else if d.year() == now.year() {
        d.format(DM).unwrap_or_default()
    } else {
        d.format(DMY).unwrap_or_default()
    }
}

/// Nhãn ngăn cách ngày trong khung chat: `Hôm nay` / `Hôm qua` / `dd/mm` / `dd/mm/yyyy`.
pub fn fmt_day_sep(ts_ms: i64, lang: Lang) -> String {
    if ts_ms <= 0 {
        return String::new();
    }
    let Some(d) = at(ts_ms) else {
        return String::new();
    };
    let now = OffsetDateTime::now_utc().to_offset(local_offset());
    let today = now.date();
    if d.date() == today {
        i18n::t(lang, "Hôm nay", "Today").to_string()
    } else if d.date() == today.previous_day().unwrap_or(today) {
        i18n::t(lang, "Hôm qua", "Yesterday").to_string()
    } else if d.year() == now.year() {
        d.format(DM).unwrap_or_default()
    } else {
        d.format(DMY).unwrap_or_default()
    }
}

/// Ngày theo giờ cục bộ `(year, month, day)` — dùng so sánh cùng ngày cho divider.
pub fn day_of(ts_ms: i64) -> (i32, u32, u32) {
    match at(ts_ms) {
        Some(d) => (d.year(), d.month() as u32, d.day() as u32),
        None => (0, 0, 0),
    }
}

/// Định dạng kích thước tệp (`B`, `KB`, `MB`, `GB`).
pub fn fmt_size(bytes: i64) -> String {
    if bytes <= 0 {
        return String::new();
    }
    let b = bytes as f64;
    if b < 1024.0 {
        format!("{bytes} B")
    } else if b < 1024.0 * 1024.0 {
        format!("{:.0} KB", b / 1024.0)
    } else if b < 1024.0 * 1024.0 * 1024.0 {
        format!("{:.1} MB", b / (1024.0 * 1024.0))
    } else {
        format!("{:.2} GB", b / (1024.0 * 1024.0 * 1024.0))
    }
}

/// Định dạng thời lượng (cuộc gọi, tin thoại, video): `MM:SS` hoặc `H:MM:SS`.
pub fn fmt_dur(secs: u64) -> String {
    let h = secs / 3600;
    let m = (secs % 3600) / 60;
    let s = secs % 60;
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m:02}:{s:02}")
    }
}

/// Nhãn trạng thái trực tuyến theo ngôn ngữ.
pub fn presence_text(presence: &str, lang: Lang) -> &'static str {
    match presence {
        "online" | "1" => i18n::t(lang, "Đang hoạt động", "Online"),
        "Vừa mới truy cập" => i18n::t(lang, "Vừa mới truy cập", "Just seen"),
        "offline" | "0" => "",
        _ => "",
    }
}

/// Kiểm tra chuỗi có phải nhãn giữ chỗ thay thế cho tin không phải văn bản thuần hay không.
pub fn is_placeholder_text(text: &str) -> bool {
    matches!(
        text.trim(),
        "" | "[Ảnh]"
            | "[Hình ảnh]"
            | "[GIF]"
            | "[Sticker]"
            | "[Video]"
            | "[Tệp]"
            | "[Tin nhắn thoại]"
            | "[Vị trí]"
            | "[Tin nhắn]"
            | "[Danh thiếp]"
    )
}

/// Chữ cái đầu cho avatar fallback theo chuẩn Zalo: ký tự đầu **tên** (từ cuối cùng —
/// tên tiếng Việt), viết hoa; tên rỗng → `?`.
pub fn initials(name: &str) -> String {
    let t = name.trim();
    if t.is_empty() {
        return "?".to_string();
    }
    let parts: Vec<&str> = t.split_whitespace().collect();
    let last = parts.last().copied().unwrap_or("?");
    let ch = last
        .chars()
        .find(|c| c.is_alphanumeric())
        .or_else(|| t.chars().find(|c| c.is_alphanumeric()))
        .unwrap_or('?');
    ch.to_uppercase().collect()
}

/// Fallback avatar theo loại thread: OA thiếu ảnh → `"OA"`, còn lại lấy `initials(name)`.
#[cfg_attr(not(test), allow(dead_code))]
pub fn avatar_fallback_text(name: &str, oa: bool) -> String {
    if oa {
        "OA".to_string()
    } else {
        initials(name)
    }
}

/// Màu nền avatar xác định theo `seed` (tên / uid), đảm bảo tương phản tốt với chữ trắng.
pub fn avatar_bg(seed: &str) -> Hsla {
    const PALETTE: &[u32] = &[
        0x2563eb, // xanh dương Zalo
        0x0891b2, // xanh ngọc đậm
        0x059669, // lục bảo
        0x16a34a, // xanh lá
        0xd97706, // hổ phách
        0xea580c, // cam ấm
        0xdc2626, // đỏ san hô
        0xdb2777, // hồng cánh sen
        0x7c3aed, // tím violet
        0x4f46e5, // chàm indigo
    ];
    let mut h: u64 = 0xcbf29ce484222325;
    for b in seed.trim().as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    hex(PALETTE[(h as usize) % PALETTE.len()])
}

/// Nhãn sĩ số hiển thị ở ô thứ 4 của avatar nhóm xếp chồng (`stack-4`).
pub fn group_stack_count_label(member_count: i64, avatar_len: usize) -> String {
    let n = if member_count > 0 {
        member_count
    } else {
        avatar_len as i64
    };
    if n > 99 {
        "99+".to_string()
    } else {
        n.to_string()
    }
}

// ---------------------------------------------------------------------------
// Phân tách @mention (UTF-16 an toàn cho tiếng Việt & emoji surrogate pair)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MentionSegment {
    Text(String),
    Mention {
        text: String,
        uid: String,
        is_all: bool,
    },
}

fn utf16_to_byte_start(boundaries: &[(usize, usize)], u16_off: usize) -> Option<usize> {
    let total_u16 = boundaries.last().map(|x| x.0).unwrap_or(0);
    if u16_off >= total_u16 {
        return None;
    }
    match boundaries.binary_search_by_key(&u16_off, |&(u, _)| u) {
        Ok(i) => Some(boundaries[i].1),
        Err(i) => Some(boundaries[i.saturating_sub(1)].1),
    }
}

fn utf16_to_byte_end(boundaries: &[(usize, usize)], u16_off: usize) -> usize {
    let total_u16 = boundaries.last().map(|x| x.0).unwrap_or(0);
    let clamped = u16_off.min(total_u16);
    match boundaries.binary_search_by_key(&clamped, |&(u, _)| u) {
        Ok(i) => boundaries[i].1,
        Err(i) => boundaries
            .get(i)
            .or_else(|| boundaries.last())
            .map(|x| x.1)
            .unwrap_or(0),
    }
}

fn is_mention_boundary_before(text: &str, at_byte: usize) -> bool {
    if at_byte == 0 {
        return true;
    }
    match text[..at_byte].chars().next_back() {
        None => true,
        Some(ch) => !ch.is_alphanumeric() && ch != '_' && ch != '.',
    }
}

fn is_mention_boundary_after(text: &str, end_byte: usize) -> bool {
    if end_byte >= text.len() {
        return true;
    }
    match text[end_byte..].chars().next() {
        None => true,
        Some(ch) => !ch.is_alphanumeric() && ch != '_',
    }
}

/// Tách văn bản tin nhắn thành các đoạn văn bản thường và thẻ `@mention`.
pub fn split_mentions(
    text: &str,
    mentions: &[api::MentionSpan],
    members: &[api::GroupMember],
) -> Vec<MentionSegment> {
    if text.is_empty() {
        return Vec::new();
    }

    if !mentions.is_empty() {
        let mut boundaries: Vec<(usize, usize)> = Vec::with_capacity(text.chars().count() + 1);
        let mut u16_pos = 0usize;
        for (byte_idx, ch) in text.char_indices() {
            boundaries.push((u16_pos, byte_idx));
            u16_pos += ch.len_utf16();
        }
        boundaries.push((u16_pos, text.len()));

        let mut resolved: Vec<(usize, usize, String)> = Vec::with_capacity(mentions.len());
        for sp in mentions {
            if sp.len == 0 {
                continue;
            }
            let Some(start_b) = utf16_to_byte_start(&boundaries, sp.pos) else {
                continue;
            };
            let end_u16 = sp.pos.saturating_add(sp.len);
            let end_b = utf16_to_byte_end(&boundaries, end_u16);
            if start_b < end_b && end_b <= text.len() {
                resolved.push((start_b, end_b, sp.uid.clone()));
            }
        }
        resolved.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| b.1.cmp(&a.1)));

        if !resolved.is_empty() {
            let mut out = Vec::new();
            let mut cursor = 0usize;
            for (start_b, end_b, uid) in resolved {
                if start_b < cursor {
                    continue;
                }
                if start_b > cursor {
                    out.push(MentionSegment::Text(text[cursor..start_b].to_string()));
                }
                let slice = &text[start_b..end_b];
                let is_all = uid == "-1" || slice.eq_ignore_ascii_case("@all");
                out.push(MentionSegment::Mention {
                    text: slice.to_string(),
                    uid,
                    is_all,
                });
                cursor = end_b;
            }
            if cursor < text.len() {
                out.push(MentionSegment::Text(text[cursor..].to_string()));
            }
            return out;
        }
    }

    if !text.contains('@') {
        return vec![MentionSegment::Text(text.to_string())];
    }

    let mut sorted_members: Vec<(&str, &str)> = members
        .iter()
        .filter_map(|m| {
            let name = m.name.trim();
            (!name.is_empty() && !m.uid.trim().is_empty()).then_some((name, m.uid.trim()))
        })
        .collect();
    sorted_members.sort_by(|a, b| b.0.len().cmp(&a.0.len()));

    let mut out = Vec::new();
    let mut plain_start = 0usize;
    let mut scan = 0usize;
    let plain = crate::message_code::prose(text);
    while let Some(rel) = plain[scan..].find('@') {
        let at_idx = scan + rel;
        if !is_mention_boundary_before(text, at_idx) {
            scan = at_idx + 1;
            continue;
        }
        let after_at = at_idx + 1;
        let rest = &text[after_at..];

        let mut matched: Option<(usize, String, bool)> = None;
        for &(name, uid) in &sorted_members {
            if rest.starts_with(name) {
                let end_b = after_at + name.len();
                if is_mention_boundary_after(text, end_b) {
                    matched = Some((end_b, uid.to_string(), false));
                    break;
                }
            }
        }
        if rest.len() >= 3 && rest.is_char_boundary(3) && rest[..3].eq_ignore_ascii_case("all") {
            let end_b = after_at + 3;
            let all_better = matched.as_ref().map_or(true, |(m_end, _, _)| end_b > *m_end);
            if all_better && is_mention_boundary_after(text, end_b) {
                matched = Some((end_b, "-1".to_string(), true));
            }
        }

        if let Some((end_b, uid, is_all)) = matched {
            if at_idx > plain_start {
                out.push(MentionSegment::Text(text[plain_start..at_idx].to_string()));
            }
            out.push(MentionSegment::Mention {
                text: text[at_idx..end_b].to_string(),
                uid,
                is_all,
            });
            plain_start = end_b;
            scan = end_b;
        } else {
            scan = after_at;
        }
    }
    if plain_start < text.len() {
        out.push(MentionSegment::Text(text[plain_start..].to_string()));
    }
    if out.is_empty() {
        out.push(MentionSegment::Text(text.to_string()));
    }
    out
}

/// Tra cứu tên & avatar dùng chung từ mọi nguồn sẵn có trên `AppStore`.
pub fn resolve_person_identity(
    store: &AppStore,
    uid: &str,
    hint_name: &str,
    extra: &HashMap<String, api::UserMini>,
) -> (String, String) {
    let key = uid.trim();
    let mut name = String::new();
    let mut avatar = String::new();

    let take_name = |dst: &mut String, cand: &str| {
        if dst.is_empty() && !api::looks_unresolved_uid_name(cand, key) {
            *dst = cand.trim().to_string();
        }
    };
    let take_av = |dst: &mut String, cand: &str| {
        let a = cand.trim();
        if dst.is_empty() && !a.is_empty() && !a.ends_with("/default") {
            *dst = a.to_string();
        }
    };

    if !key.is_empty() && key == store.my_uid.as_str() {
        take_name(&mut name, &store.me.name);
        take_av(&mut avatar, &store.me.avatar);
    }
    // Alias thắng mọi nguồn tên gốc.
    let alias = store.alias_of(key, "").or_else(|| {
        store
            .group_info
            .members
            .iter()
            .find(|m| m.uid == key || m.global == key)
            .and_then(|m| store.alias_of(&m.uid, &m.global))
    });
    if let Some(al) = alias {
        take_name(&mut name, al);
    }
    // Ưu tiên tên gợi nhớ (alias) đã hợp nhất trên `store.threads` / `store.friends`
    // trước các nguồn tên gốc (`extra`, `cached_user_mini`, `group_info.members`).
    if name.is_empty() || avatar.is_empty() {
        if let Some(t) = store.threads.iter().find(|t| t.id == key && !t.group) {
            take_name(&mut name, &t.name);
            take_av(&mut avatar, &t.avatar);
        }
    }
    if name.is_empty() || avatar.is_empty() {
        if let Some(f) = store.friends.iter().find(|f| f.uid == key) {
            take_name(&mut name, &f.name);
            take_av(&mut avatar, &f.avatar);
        }
    }
    if name.is_empty() || avatar.is_empty() {
        if let Some(ex) = extra.get(key) {
            take_name(&mut name, &ex.name);
            take_av(&mut avatar, &ex.avatar);
        }
    }
    if name.is_empty() || avatar.is_empty() {
        if let Some(c) = api::cached_user_mini(key) {
            take_name(&mut name, &c.name);
            take_av(&mut avatar, &c.avatar);
        }
    }
    if name.is_empty() || avatar.is_empty() {
        if let Some(gm) = store
            .group_info
            .members
            .iter()
            .find(|m| m.uid == key || m.global == key)
        {
            take_name(&mut name, &gm.name);
            take_av(&mut avatar, &gm.avatar);
        }
    }
    if name.is_empty() {
        take_name(&mut name, hint_name);
    }
    if name.is_empty() {
        let fallback = hint_name.trim();
        name = if !fallback.is_empty() {
            fallback.to_string()
        } else if key.len() > 8 {
            format!("{}…", &key[..6])
        } else {
            key.to_string()
        };
    }
    (name, avatar)
}

pub fn person_needs_profile_fetch(uid: &str, name: &str, avatar: &str) -> bool {
    let key = uid.trim();
    if key.is_empty() || key == "0" {
        return false;
    }
    api::looks_unresolved_uid_name(name, key) || avatar.trim().is_empty()
}

// ---------------------------------------------------------------------------
// Cầu nối tải ảnh / sticker bất đồng bộ từ `media_cache` về `AppStore`
// ---------------------------------------------------------------------------

static MEDIA_NOTIFY_SCHEDULED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
static MEDIA_NOTIFY_DIRTY: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

fn schedule_media_notify(store: &Entity<AppStore>, key: String, cx: &mut AsyncApp) {
    MEDIA_NOTIFY_DIRTY.store(true, std::sync::atomic::Ordering::SeqCst);
    if MEDIA_NOTIFY_SCHEDULED
        .compare_exchange(
            false,
            true,
            std::sync::atomic::Ordering::SeqCst,
            std::sync::atomic::Ordering::Relaxed,
        )
        .is_err()
    {
        return;
    }
    let weak = store.downgrade();
    cx.spawn(async move |cx: &mut AsyncApp| {
        loop {
            MEDIA_NOTIFY_DIRTY.store(false, std::sync::atomic::Ordering::SeqCst);
            cx.background_executor()
                .timer(std::time::Duration::from_millis(24))
                .await;
            let _ = weak.update(cx, |s, cx| {
                s.media_cache_rev = s.media_cache_rev.wrapping_add(1);
                cx.emit(AppEvent::MediaCacheUpdated(key.clone()));
                cx.notify();
            });
            if !MEDIA_NOTIFY_DIRTY.load(std::sync::atomic::Ordering::SeqCst) {
                MEDIA_NOTIFY_SCHEDULED.store(false, std::sync::atomic::Ordering::SeqCst);
                if !MEDIA_NOTIFY_DIRTY.load(std::sync::atomic::Ordering::SeqCst) {
                    break;
                }
                if MEDIA_NOTIFY_SCHEDULED
                    .compare_exchange(
                        false,
                        true,
                        std::sync::atomic::Ordering::SeqCst,
                        std::sync::atomic::Ordering::Relaxed,
                    )
                    .is_err()
                {
                    break;
                }
            }
        }
    })
    .detach();
}

pub fn request_image_for_store(
    store: &Entity<AppStore>,
    src: &str,
    width_hint: u32,
    rot: u32,
    cx: &mut App,
) -> Option<Arc<RenderImage>> {
    let src = src.trim();
    if src.is_empty() {
        return None;
    }
    if let Some(hit) = media_cache::get_cached(src, width_hint, rot) {
        return Some(hit);
    }
    if media_cache::is_in_fail_backoff(src, width_hint, rot, false) {
        return None;
    }
    let (tx, rx) = tokio::sync::oneshot::channel::<String>();
    if let Some(hit) = media_cache::request_image(src.to_string(), width_hint, rot, move |key| {
        let _ = tx.send(key);
    }) {
        return Some(hit);
    }
    let store_c = store.clone();
    cx.spawn(async move |cx: &mut AsyncApp| {
        if let Ok(key) = rx.await {
            schedule_media_notify(&store_c, key, cx);
        }
    })
    .detach();
    None
}

pub fn request_avatar_image_for_store(
    store: &Entity<AppStore>,
    src: &str,
    width_hint: u32,
    cx: &mut App,
) -> Option<Arc<RenderImage>> {
    let src = src.trim();
    if src.is_empty() {
        return None;
    }
    if let Some(hit) = media_cache::get_cached_avatar(src, width_hint) {
        return Some(hit);
    }
    if media_cache::is_in_fail_backoff(src, width_hint, 0, true) {
        return None;
    }
    let (tx, rx) = tokio::sync::oneshot::channel::<String>();
    if let Some(hit) = media_cache::request_avatar_image(src.to_string(), width_hint, move |key| {
        let _ = tx.send(key);
    }) {
        return Some(hit);
    }
    let store_c = store.clone();
    cx.spawn(async move |cx: &mut AsyncApp| {
        if let Ok(key) = rx.await {
            schedule_media_notify(&store_c, key, cx);
        }
    })
    .detach();
    None
}

/// Tải bất đồng bộ ô emoji Zalo (`pos` dạng `"12.00% 45.00%"`) kèm coalesce `media_cache_rev`.
pub fn request_emoji_for_store(
    store: &Entity<AppStore>,
    pos: &str,
    cx: &mut App,
) -> Option<Arc<RenderImage>> {
    let pos = pos.trim();
    if pos.is_empty() {
        return None;
    }
    if let Some(hit) = media_cache::get_cached_emoji_cell(pos) {
        return Some(hit);
    }
    if media_cache::is_emoji_in_fail_backoff(pos) {
        return None;
    }
    let (tx, rx) = tokio::sync::oneshot::channel::<String>();
    if let Some(hit) = media_cache::request_emoji_cell(pos.to_string(), move |key| {
        let _ = tx.send(key);
    }) {
        return Some(hit);
    }
    let store_c = store.clone();
    cx.spawn(async move |cx: &mut AsyncApp| {
        if let Ok(key) = rx.await {
            schedule_media_notify(&store_c, key, cx);
        }
    })
    .detach();
    None
}

fn request_sticker_frames_for_store(
    store: &Entity<AppStore>,
    sticker_id: i64,
    size: u32,
    cx: &mut App,
) -> Option<Arc<media_cache::StickerFrames>> {
    if sticker_id <= 0 {
        return None;
    }
    if let Some(hit) = media_cache::get_cached_sticker_frames(sticker_id, size) {
        return Some(hit);
    }
    let (tx, rx) = tokio::sync::oneshot::channel::<String>();
    if let Some(hit) = media_cache::request_sticker_frames(sticker_id, size, move |key| {
        let _ = tx.send(key);
    }) {
        return Some(hit);
    }
    let store_c = store.clone();
    cx.spawn(async move |cx: &mut AsyncApp| {
        if let Ok(key) = rx.await {
            schedule_media_notify(&store_c, key, cx);
        }
    })
    .detach();
    None
}

#[derive(Clone, Debug)]
struct StickerPlaySession {
    started_at: std::time::Instant,
    frame_count: usize,
    delay_ms: u32,
    loops: u32,
}

static STICKER_PLAYS: std::sync::OnceLock<std::sync::Mutex<HashMap<String, StickerPlaySession>>> =
    std::sync::OnceLock::new();
static STICKER_SEEN_ONCE: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<String>>> =
    std::sync::OnceLock::new();
static STICKER_TICKER_ACTIVE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

fn sticker_plays() -> &'static std::sync::Mutex<HashMap<String, StickerPlaySession>> {
    STICKER_PLAYS.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

fn ensure_sticker_ticker(store: &Entity<AppStore>, cx: &mut App) {
    if STICKER_TICKER_ACTIVE
        .compare_exchange(
            false,
            true,
            std::sync::atomic::Ordering::SeqCst,
            std::sync::atomic::Ordering::Relaxed,
        )
        .is_err()
    {
        return;
    }
    let weak = store.downgrade();
    cx.spawn(async move |cx: &mut AsyncApp| {
        loop {
            let (any_active, next_ms) = sticker_plays()
                .lock()
                .map(|mut map| {
                    let now = std::time::Instant::now();
                    let mut min_delay = 90u32;
                    map.retain(|_, sess| {
                        let total_ms =
                            (sess.frame_count as u64) * (sess.delay_ms as u64) * (sess.loops as u64);
                        let alive = now.duration_since(sess.started_at).as_millis() < total_ms as u128;
                        if alive {
                            min_delay = min_delay.min(sess.delay_ms.max(45));
                        }
                        alive
                    });
                    (!map.is_empty(), min_delay)
                })
                .unwrap_or((false, 90));
            if !any_active {
                STICKER_TICKER_ACTIVE.store(false, std::sync::atomic::Ordering::SeqCst);
                let _ = weak.update(cx, |s, cx| {
                    s.media_cache_rev = s.media_cache_rev.wrapping_add(1);
                    cx.notify();
                });
                break;
            }
            cx.background_executor()
                .timer(std::time::Duration::from_millis(next_ms as u64))
                .await;
            let alive_store = weak
                .update(cx, |s, cx| {
                    s.media_cache_rev = s.media_cache_rev.wrapping_add(1);
                    cx.notify();
                })
                .is_ok();
            if !alive_store {
                STICKER_TICKER_ACTIVE.store(false, std::sync::atomic::Ordering::SeqCst);
                break;
            }
        }
    })
    .detach();
}

fn start_sticker_loops(
    instance_key: String,
    frame_count: usize,
    delay_ms: u32,
    loops: u32,
    store: &Entity<AppStore>,
    cx: &mut App,
) {
    if frame_count <= 1 || loops == 0 {
        return;
    }
    if let Ok(mut map) = sticker_plays().lock() {
        if map.len() > 64 {
            map.clear();
        }
        map.insert(
            instance_key,
            StickerPlaySession {
                started_at: std::time::Instant::now(),
                frame_count,
                delay_ms: delay_ms.max(45),
                loops,
            },
        );
    }
    ensure_sticker_ticker(store, cx);
}

fn stop_sticker_loop(instance_key: &str) {
    if let Ok(mut map) = sticker_plays().lock() {
        map.remove(instance_key);
    }
}

fn is_sticker_playing(instance_key: &str) -> bool {
    let Ok(map) = sticker_plays().lock() else {
        return false;
    };
    let Some(sess) = map.get(instance_key) else {
        return false;
    };
    let elapsed_ms = std::time::Instant::now()
        .duration_since(sess.started_at)
        .as_millis() as u64;
    let total_ms = (sess.frame_count as u64) * (sess.delay_ms as u64) * (sess.loops as u64);
    elapsed_ms < total_ms
}

static PICKER_HOVERED_STICKER: std::sync::OnceLock<std::sync::Mutex<Option<String>>> =
    std::sync::OnceLock::new();

fn picker_hovered_sticker() -> &'static std::sync::Mutex<Option<String>> {
    PICKER_HOVERED_STICKER.get_or_init(|| std::sync::Mutex::new(None))
}

fn current_sticker_frame_idx(instance_key: &str, frame_count: usize) -> usize {
    if frame_count <= 1 {
        return 0;
    }
    let Ok(map) = sticker_plays().lock() else {
        return 0;
    };
    let Some(sess) = map.get(instance_key) else {
        return 0;
    };
    let elapsed_ms = std::time::Instant::now()
        .duration_since(sess.started_at)
        .as_millis() as u64;
    let total_ms = (sess.frame_count as u64) * (sess.delay_ms as u64) * (sess.loops as u64);
    if elapsed_ms >= total_ms || sess.delay_ms == 0 {
        return 0;
    }
    let step = (elapsed_ms / sess.delay_ms as u64) as usize;
    step % frame_count
}

// ---------------------------------------------------------------------------
// Thành phần GPUI tái sử dụng
// ---------------------------------------------------------------------------

/// Dựng ảnh đại diện tròn (hỗ trợ tải ảnh bất đồng bộ qua `media_cache` với khoá thống nhất `128px`
/// giúp triệt tiêu hoàn toàn hiện tượng nhấp nháy/tải lại khi chuyển vùng hiển thị).
pub fn render_avatar(
    store: &Entity<AppStore>,
    url: &str,
    name: &str,
    size_px: f32,
    online: bool,
    pal: Palette,
    cx: &mut App,
) -> AnyElement {
    let clean_url = url.trim();
    let usable_url = !clean_url.is_empty() && !clean_url.ends_with("/default");
    // Dùng bucket `128px` cho avatar nhỏ (< 64px: Rail, Sidebar, Header, Bong bóng)
    // và bucket `256px` cho avatar lớn (>= 64px: thẻ hồ sơ 84px @2x = 168px) để ảnh luôn sắc nét (#38).
    let bucket = if size_px >= 64.0 { 256 } else { 128 };
    let loaded = if usable_url {
        request_avatar_image_for_store(store, clean_url, bucket, cx)
    } else {
        None
    };

    let letter = initials(name);
    // Khi đang tải ảnh thật (usable_url = true): dùng nền trầm Zalo `#21405f` / `#bcd7ff` giống `main`
    // để không lóe màu cầu vồng trước khi ảnh hiện ra.
    let (bg, fg) = if usable_url {
        if pal.is_dark {
            (hex(0x21405f), hex(0xbcd7ff))
        } else {
            (hex(0xe2ecf8), hex(0x1e40af))
        }
    } else {
        (
            avatar_bg(if name.trim().is_empty() { clean_url } else { name }),
            hex(0xffffff),
        )
    };
    let font_px = (size_px * 0.42).clamp(9.0, 26.0);
    let dot_sz = (size_px * 0.27).clamp(8.0, 14.0);

    let circle = if let Some(arc_img) = loaded {
        div()
            .size(px(size_px))
            .rounded_full()
            .overflow_hidden()
            .bg(bg)
            .child(
                img(ImageSource::Render(arc_img))
                    .size(px(size_px))
                    .rounded_full()
                    .object_fit(ObjectFit::Cover),
            )
    } else {
        div()
            .size(px(size_px))
            .rounded_full()
            .bg(bg)
            .flex()
            .items_center()
            .justify_center()
            .text_color(fg)
            .text_size(px(font_px))
            .font_weight(FontWeight::SEMIBOLD)
            .child(letter)
    };

    let mut wrap = div()
        .relative()
        .flex_shrink_0()
        .size(px(size_px))
        .child(circle);

    if online {
        // Dùng bo góc bằng đúng nửa kích thước + bỏ BoxShadow blur để chấm xanh luôn tròn đều,
        // không bị shader shadow của GPUI tạo quầng vuông lỗi quanh chấm nhỏ.
        wrap = wrap.child(
            div()
                .absolute()
                .bottom(px(-1.0))
                .right(px(-1.0))
                .size(px(dot_sz))
                .rounded(px(dot_sz * 0.5))
                .bg(pal.green)
                .border_2()
                .border_color(pal.bg2),
        );
    }

    wrap.into_any_element()
}

/// Avatar nhóm xếp chồng tự động theo số thành viên
/// (`stack-2` chéo 62%, `stack-3` tam giác 56%, `stack-4` 4 ô 55% có viền cắt & huy hiệu sĩ số).
#[allow(clippy::too_many_arguments)]
pub fn render_group_avatar(
    store: &Entity<AppStore>,
    src: &str,
    name: &str,
    member_avatars: &[String],
    member_count: i64,
    size_px: f32,
    ring_color: Hsla,
    pal: Palette,
    cx: &mut App,
) -> AnyElement {
    let clean_src = src.trim();
    if !clean_src.is_empty() && !clean_src.ends_with("/default") {
        return render_avatar(store, clean_src, name, size_px, false, pal, cx);
    }

    let avatars: Vec<&str> = member_avatars
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty() && !s.ends_with("/default"))
        .collect();
    if avatars.is_empty() {
        return render_avatar(store, "", name, size_px, false, pal, cx);
    }

    let cell_bg = if pal.is_dark {
        pal.surface2
    } else {
        hex(0xe8eef6)
    };
    let make_cell = |url_opt: Option<&str>, cell_sz: f32, cx: &mut App| -> Div {
        let inner = if let Some(u) = url_opt {
            render_avatar(store, u, name, (cell_sz - 3.0).max(12.0), false, pal, cx)
        } else {
            div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .text_size(px((cell_sz * 0.42).clamp(8.5, 13.0)))
                .font_weight(FontWeight::BOLD)
                .text_color(pal.muted)
                .child(initials(name))
                .into_any_element()
        };
        div()
            .absolute()
            .size(px(cell_sz))
            .rounded_full()
            .overflow_hidden()
            .bg(cell_bg)
            .border(px(1.5))
            .border_color(ring_color)
            .flex()
            .items_center()
            .justify_center()
            .child(inner)
    };

    let mut wrap = div()
        .relative()
        .size(px(size_px))
        .flex_shrink_0();

    if member_count >= 4 || avatars.len() >= 4 {
        // stack-4: 55% mỗi ô; thứ tự vẽ c3 (z=1) -> c1 (z=2) -> c2 (z=3) -> c4 count (z=4)
        let cell_sz = (size_px * 0.55).round();
        let count_lbl = group_stack_count_label(member_count, avatars.len());
        let c3 = make_cell(avatars.get(2).copied(), cell_sz, cx).bottom_0().left_0();
        let c1 = make_cell(avatars.first().copied(), cell_sz, cx).top_0().left_0();
        let c2 = make_cell(avatars.get(1).copied(), cell_sz, cx).top_0().right_0();
        let c4 = div()
            .absolute()
            .bottom_0()
            .right_0()
            .size(px(cell_sz))
            .rounded_full()
            .bg(if pal.is_dark { hex(0x232d40) } else { hex(0xe2e8f0) })
            .border(px(1.5))
            .border_color(ring_color)
            .flex()
            .items_center()
            .justify_center()
            .text_size(px((size_px * 0.22).clamp(8.5, 11.0)))
            .font_weight(FontWeight::BOLD)
            .text_color(if pal.is_dark { hex(0xdce6f7) } else { hex(0x334155) })
            .child(count_lbl);
        wrap = wrap.child(c3).child(c1).child(c2).child(c4);
    } else if avatars.len() == 3 || member_count == 3 {
        // stack-3: tam giác 56%; c2 (BL, z=1) -> c3 (BR, z=2) -> c1 (Top-Center left 22%, z=3)
        let cell_sz = (size_px * 0.56).round();
        let top_left = (size_px * 0.22).round();
        let c2 = make_cell(avatars.get(1).copied(), cell_sz, cx).bottom_0().left_0();
        let c3 = make_cell(avatars.get(2).copied(), cell_sz, cx).bottom_0().right_0();
        let c1 = make_cell(avatars.first().copied(), cell_sz, cx)
            .top_0()
            .left(px(top_left));
        wrap = wrap.child(c2).child(c3).child(c1);
    } else {
        // stack-2: 2 vòng tròn chéo 62%; c1 (TL, z=1) -> c2 (BR, z=2)
        let cell_sz = (size_px * 0.62).round();
        let c1 = make_cell(avatars.first().copied(), cell_sz, cx).top_0().left_0();
        wrap = wrap.child(c1);
        if member_count >= 2 || avatars.len() >= 2 {
            let c2 = make_cell(avatars.get(1).copied(), cell_sz, cx)
                .bottom_0()
                .right_0();
            wrap = wrap.child(c2);
        }
    }

    wrap.into_any_element()
}

/// Dựng ảnh tải bất đồng bộ từ URL / file / data-URI qua `media_cache` với góc bo tròn và xoay.
#[allow(clippy::too_many_arguments)]
pub fn render_async_img(
    store: &Entity<AppStore>,
    src: &str,
    width_hint: u32,
    rot: u32,
    w: f32,
    h: f32,
    radius: f32,
    pal: Palette,
    cx: &mut App,
) -> AnyElement {
    let loaded = request_image_for_store(store, src, width_hint, rot, cx);
    if let Some(arc_img) = loaded {
        div()
            .w(px(w))
            .h(px(h))
            .rounded(px(radius))
            .overflow_hidden()
            .bg(pal.surface2)
            .flex_shrink_0()
            .child(
                img(ImageSource::Render(arc_img))
                    .w(px(w))
                    .h(px(h))
                    .rounded(px(radius))
                    .object_fit(ObjectFit::Cover),
            )
            .into_any_element()
    } else {
        let ico_sz = (w.min(h) * 0.28).clamp(14.0, 28.0);
        div()
            .w(px(w))
            .h(px(h))
            .rounded(px(radius))
            .bg(pal.surface2)
            .border_1()
            .border_color(pal.border)
            .flex()
            .items_center()
            .justify_center()
            .flex_shrink_0()
            .child(icon(IconKind::Image, ico_sz, pal.faint))
            .into_any_element()
    }
}

/// Dựng ảnh bìa tràn ngang (`w_full`, `h`) bo 2 góc trên trực tiếp trên texture `img`
/// (GPUI `overflow_hidden` chỉ cắt hình chữ nhật nên cần bo trực tiếp trên `img` để mép trên
/// không bị vuông góc chồm ra ngoài viền modal).
pub fn render_async_cover_img(
    store: &Entity<AppStore>,
    src: &str,
    width_hint: u32,
    h: f32,
    top_radius: f32,
    pal: Palette,
    cx: &mut App,
) -> AnyElement {
    let loaded = request_image_for_store(store, src, width_hint, 0, cx);
    if let Some(arc_img) = loaded {
        div()
            .w_full()
            .h(px(h))
            .rounded_t(px(top_radius))
            .overflow_hidden()
            .bg(pal.surface2)
            .flex_shrink_0()
            .child(
                img(ImageSource::Render(arc_img))
                    .w_full()
                    .h(px(h))
                    .rounded_t(px(top_radius))
                    .object_fit(ObjectFit::Cover),
            )
            .into_any_element()
    } else {
        div()
            .w_full()
            .h(px(h))
            .rounded_t(px(top_radius))
            .bg(pal.surface2)
            .flex_shrink_0()
            .into_any_element()
    }
}

/// Dựng sticker tương tác (không bao giờ hiện nền/badge khi hover ở cả sáng & tối;
/// sticker động tự chạy 1 lượt khi mới lên và chạy đúng 3 lượt mượt mỗi khi rê chuột vào).
pub fn render_sticker_img_interactive(
    store: &Entity<AppStore>,
    instance_key: &str,
    sticker_id: i64,
    size_px: f32,
    pal: Palette,
    cx: &mut App,
) -> AnyElement {
    const STICKER_CDN_SIZE: u32 = 130;
    let loaded = request_sticker_frames_for_store(store, sticker_id, STICKER_CDN_SIZE, cx);
    if let Some(sf) = loaded {
        let frame_count = sf.frames.len();
        if frame_count > 1 {
            // Lần đầu sticker động vừa tải xong: chạy 1 lượt cho sinh động rồi nghỉ ở khung 0.
            let first_seen = STICKER_SEEN_ONCE
                .get_or_init(|| std::sync::Mutex::new(std::collections::HashSet::new()))
                .lock()
                .map(|mut set| {
                    if set.len() > 512 {
                        set.clear();
                    }
                    set.insert(instance_key.to_string())
                })
                .unwrap_or(false);
            if first_seen {
                start_sticker_loops(
                    instance_key.to_string(),
                    frame_count,
                    sf.delay_ms,
                    1,
                    store,
                    cx,
                );
            }
        }
        let frame_idx = current_sticker_frame_idx(instance_key, frame_count);
        let frame_img = sf.frames[frame_idx.min(frame_count - 1)].clone();
        let hover_key = instance_key.to_string();
        let hover_store = store.clone();
        let hover_delay = sf.delay_ms;

        // Bọc `.overflow_hidden()` và đặt `img` rộng hơn `4px` lệch `-2px` mỗi cạnh:
        // khớp đúng `STICKER_ATLAS_PAD = 2px` trong `media_cache.rs`, giúp GPU scissor cắt sạch
        // mép tràn atlas ở cả 4 cạnh (triệt tiêu vạch dọc/ngang 1px) mà không mất chi tiết sticker.
        div()
            .id(ElementId::Name(SharedString::from(format!(
                "stk-anim-{instance_key}"
            ))))
            .relative()
            .size(px(size_px))
            .overflow_hidden()
            .flex_shrink_0()
            .when(frame_count > 1, |el| {
                el.on_hover(move |hovered, _window, cx| {
                    if *hovered {
                        start_sticker_loops(
                            hover_key.clone(),
                            frame_count,
                            hover_delay,
                            3,
                            &hover_store,
                            cx,
                        );
                        hover_store.update(cx, |s, cx| {
                            s.media_cache_rev = s.media_cache_rev.wrapping_add(1);
                            cx.notify();
                        });
                    }
                })
            })
            .child(
                img(ImageSource::Render(frame_img))
                    .absolute()
                    .top(px(-2.0))
                    .left(px(-2.0))
                    .size(px(size_px + 4.0))
                    .object_fit(ObjectFit::Contain),
            )
            .into_any_element()
    } else {
        let ico_sz = (size_px * 0.28).clamp(18.0, 28.0);
        div()
            .size(px(size_px))
            .flex()
            .items_center()
            .justify_center()
            .flex_shrink_0()
            .child(icon(IconKind::Sticker, ico_sz, pal.faint))
            .into_any_element()
    }
}

/// Dựng sticker trong khung chọn Sticker (Picker):
/// - Mặc định hiển thị ảnh tĩnh nhẹ (không tải đồng loạt hàng chục sprite khi mới mở bộ).
/// - Khi rê chuột vào: tự động nạp sprite động (nếu có) và chạy hoạt ảnh mượt trong lúc hover,
///   rời chuột sẽ dừng gọn về khung đầu; cắt mép chống tràn atlas ở cả 4 cạnh.
pub fn render_picker_sticker_img(
    store: &Entity<AppStore>,
    instance_key: &str,
    sticker_id: i64,
    static_src: &str,
    size_px: f32,
    pal: Palette,
    cx: &mut App,
) -> AnyElement {
    const STICKER_CDN_SIZE: u32 = 130;
    let is_hovered = picker_hovered_sticker()
        .lock()
        .ok()
        .and_then(|g| g.clone())
        .is_some_and(|k| k == instance_key);

    let cached_sf = if is_hovered {
        request_sticker_frames_for_store(store, sticker_id, STICKER_CDN_SIZE, cx)
    } else {
        media_cache::get_cached_sticker_frames(sticker_id, STICKER_CDN_SIZE)
    };

    let (rendered_img, pad_px): (Option<Arc<RenderImage>>, f32) = if let Some(sf) = cached_sf {
        let frame_count = sf.frames.len();
        if is_hovered && frame_count > 1 && !is_sticker_playing(instance_key) {
            start_sticker_loops(
                instance_key.to_string(),
                frame_count,
                sf.delay_ms,
                12,
                store,
                cx,
            );
        }
        let frame_idx = if is_hovered {
            current_sticker_frame_idx(instance_key, frame_count)
        } else {
            0
        };
        (Some(sf.frames[frame_idx.min(frame_count - 1)].clone()), 2.0)
    } else {
        (request_image_for_store(store, static_src, STICKER_CDN_SIZE, 0, cx), 1.0)
    };

    let hover_key = instance_key.to_string();
    let hover_store = store.clone();
    let base = div()
        .id(ElementId::Name(SharedString::from(format!(
            "stk-pick-{instance_key}"
        ))))
        .relative()
        .size(px(size_px))
        .overflow_hidden()
        .flex_shrink_0()
        .on_hover(move |hovered, _window, cx| {
            if *hovered {
                if let Ok(mut g) = picker_hovered_sticker().lock() {
                    *g = Some(hover_key.clone());
                }
                if let Some(sf) =
                    request_sticker_frames_for_store(&hover_store, sticker_id, STICKER_CDN_SIZE, cx)
                {
                    if sf.frames.len() > 1 {
                        start_sticker_loops(
                            hover_key.clone(),
                            sf.frames.len(),
                            sf.delay_ms,
                            12,
                            &hover_store,
                            cx,
                        );
                    }
                }
                hover_store.update(cx, |s, cx| {
                    s.media_cache_rev = s.media_cache_rev.wrapping_add(1);
                    cx.notify();
                });
            } else {
                let mut cleared = false;
                if let Ok(mut g) = picker_hovered_sticker().lock() {
                    if g.as_deref() == Some(hover_key.as_str()) {
                        *g = None;
                        cleared = true;
                    }
                }
                stop_sticker_loop(&hover_key);
                if cleared {
                    hover_store.update(cx, |s, cx| {
                        s.media_cache_rev = s.media_cache_rev.wrapping_add(1);
                        cx.notify();
                    });
                }
            }
        });

    if let Some(arc_img) = rendered_img {
        base.child(
            img(ImageSource::Render(arc_img))
                .absolute()
                .top(px(-pad_px))
                .left(px(-pad_px))
                .size(px(size_px + pad_px * 2.0))
                .object_fit(ObjectFit::Contain),
        )
        .into_any_element()
    } else {
        let ico_sz = (size_px * 0.34).clamp(14.0, 26.0);
        base.flex()
            .items_center()
            .justify_center()
            .rounded(px(10.0))
            .bg(pal.surface2)
            .child(icon(IconKind::Sticker, ico_sz, pal.faint))
            .into_any_element()
    }
}

/// Dựng sticker (giữ nguyên chữ ký cho Picker / Preview / Sticker suggestions).
pub fn render_sticker_img(
    store: &Entity<AppStore>,
    sticker_id: i64,
    size_px: f32,
    pal: Palette,
    cx: &mut App,
) -> AnyElement {
    let key = format!("generic-{sticker_id}");
    render_sticker_img_interactive(store, &key, sticker_id, size_px, pal, cx)
}

// ---------------------------------------------------------------------------
// Văn bản giàu định dạng: mã emoji Zalo + liên kết URL bấm được
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TextLinkPart<'a> {
    Plain(&'a str),
    Url(&'a str),
}

fn is_url_char(c: char) -> bool {
    !c.is_whitespace() && !matches!(c, '<' | '>' | '"' | '\'' | '`' | '{' | '}' | '|')
}

/// Tách chuỗi thành các đoạn văn bản thường và liên kết `http://` / `https://`.
/// Cắt bỏ dấu câu cuối câu (`.,;:!?`) nhưng vẫn giữ ngoặc tròn cân bằng trong URL.
pub fn split_urls(text: &str) -> Vec<TextLinkPart<'_>> {
    if text.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut cursor = 0usize;
    let bytes = text.as_bytes();
    let mut i = 0usize;

    while i < bytes.len() {
        let rest = &text[i..];
        let is_http = rest.starts_with("https://") || rest.starts_with("http://");
        if is_http {
            let prefix_len = if rest.starts_with("https://") { 8 } else { 7 };
            let mut end = i + prefix_len;
            for (rel, ch) in text[end..].char_indices() {
                if !is_url_char(ch) {
                    break;
                }
                end = i + prefix_len + rel + ch.len_utf8();
            }

            // Gọt dấu câu kết thúc câu nhưng giữ cặp ngoặc cân bằng trong URL.
            let mut trimmed_end = end;
            while trimmed_end > i + prefix_len {
                let last_ch = match text[..trimmed_end].chars().next_back() {
                    Some(c) => c,
                    None => break,
                };
                let strip = match last_ch {
                    '.' | ',' | ';' | ':' | '!' | '?' => true,
                    ')' => {
                        let candidate = &text[i..trimmed_end];
                        let opens = candidate.chars().filter(|&c| c == '(').count();
                        let closes = candidate.chars().filter(|&c| c == ')').count();
                        closes > opens
                    }
                    ']' => {
                        let candidate = &text[i..trimmed_end];
                        let opens = candidate.chars().filter(|&c| c == '[').count();
                        let closes = candidate.chars().filter(|&c| c == ']').count();
                        closes > opens
                    }
                    _ => false,
                };
                if strip {
                    trimmed_end -= last_ch.len_utf8();
                } else {
                    break;
                }
            }

            if trimmed_end > i + prefix_len {
                if i > cursor {
                    out.push(TextLinkPart::Plain(&text[cursor..i]));
                }
                out.push(TextLinkPart::Url(&text[i..trimmed_end]));
                cursor = trimmed_end;
                i = trimmed_end;
                continue;
            }
        }
        let step = rest.chars().next().map(|c| c.len_utf8()).unwrap_or(1);
        i += step;
    }

    if cursor < text.len() {
        out.push(TextLinkPart::Plain(&text[cursor..]));
    }
    out
}

fn hash_text_seed(text: &str) -> u64 {
    let mut h = DefaultHasher::new();
    text.hash(&mut h);
    h.finish()
}

/// Dựng văn bản tin nhắn có nhúng sprite emoji Zalo (`api::tokenize_emoji`) và tự động
/// nhận diện liên kết `http://` / `https://` (gồm `meet.google.com`, v.v.) thành liên kết bấm được.
pub fn render_rich_text(text: &str, font_px: f32, color: Hsla, pal: Palette) -> AnyElement {
    let seed = hash_text_seed(text);
    let emoji_px = (font_px * 1.28).round().clamp(16.0, 26.0);
    let line_h = px((font_px * 1.46).round());

    let mut col = div()
        .flex()
        .flex_col()
        .gap(px(2.0))
        .text_size(px(font_px))
        .line_height(line_h)
        .text_color(color);

    for (line_idx, line) in text.split('\n').enumerate() {
        if line.is_empty() {
            col = col.child(div().h(px((font_px * 0.75).round())));
            continue;
        }

        let emoji_parts = api::tokenize_emoji(line);
        let has_emoji = emoji_parts
            .iter()
            .any(|p| matches!(p, api::EmojiPart::Emoji { .. }));
        let has_url = line.contains("http://") || line.contains("https://");

        // Đường nhanh: dòng thuần chữ không có emoji/URL → để GPUI tự wrap mượt theo từ.
        if !has_emoji && !has_url {
            col = col.child(
                div()
                    .w_full()
                    .text_size(px(font_px))
                    .line_height(line_h)
                    .text_color(color)
                    .child(line.to_string()),
            );
            continue;
        }

        let mut row = div()
            .flex()
            .flex_wrap()
            .items_center()
            .w_full()
            .text_size(px(font_px))
            .line_height(line_h);

        let mut tok_idx = 0usize;
        for part in emoji_parts {
            match part {
                api::EmojiPart::Emoji { pos } => {
                    if let Some(cell) = media_cache::emoji_cell_image(&pos) {
                        row = row.child(
                            div()
                                .flex()
                                .items_center()
                                .justify_center()
                                .mx(px(1.0))
                                .size(px(emoji_px))
                                .flex_shrink_0()
                                .child(
                                    img(ImageSource::Render(cell))
                                        .size(px(emoji_px))
                                        .object_fit(ObjectFit::Contain),
                                ),
                        );
                    }
                    tok_idx += 1;
                }
                api::EmojiPart::Text(seg) => {
                    for piece in split_urls(&seg) {
                        match piece {
                            TextLinkPart::Plain(plain) => {
                                if !plain.is_empty() {
                                    // Tách theo khoảng trắng để `flex_wrap` xuống dòng tự nhiên
                                    // khi xen kẽ URL hoặc emoji trên cùng dòng.
                                    for chunk in plain.split_inclusive(' ') {
                                        row = row.child(
                                            div()
                                                .text_color(color)
                                                .text_size(px(font_px))
                                                .line_height(line_h)
                                                .child(chunk.to_string()),
                                        );
                                    }
                                }
                            }
                            TextLinkPart::Url(url) => {
                                let url_owned = url.to_string();
                                let link_id = ElementId::Name(SharedString::from(format!(
                                    "rich-link-{seed:x}-{line_idx}-{tok_idx}"
                                )));
                                let link_fg = pal.accent_fg;
                                let link_hover_bg = pal.accent_soft;
                                row = row.child(
                                    div()
                                        .id(link_id)
                                        .px(px(2.0))
                                        .rounded(px(4.0))
                                        .text_color(link_fg)
                                        .text_size(px(font_px))
                                        .line_height(line_h)
                                        .underline()
                                        .cursor_pointer()
                                        .hover(move |s| s.bg(link_hover_bg))
                                        .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                            cx.stop_propagation();
                                        })
                                        .on_click(move |_, _, cx| {
                                            cx.stop_propagation();
                                            crate::app::open_external(&url_owned);
                                        })
                                        .child(url.to_string()),
                                );
                            }
                        }
                        tok_idx += 1;
                    }
                }
            }
        }

        col = col.child(row);
    }

    col.into_any_element()
}

/// Dựng văn bản xem trước 1 dòng duy nhất (sidebar hội thoại, thanh ghim, trích dẫn trả lời):
/// - Tự gộp mọi ký tự xuống dòng `\r`/`\n`/`\t` thành 1 khoảng trắng để KHÔNG BAO GIỜ tràn hàng.
/// - Nhận diện & hiển thị sprite emoji Zalo sắc nét (cả mã Zalo `/-heart`, `:))` lẫn Unicode emoji `🔥`, `📢`, `❤️`).
pub fn render_inline_preview_text(
    store: &Entity<AppStore>,
    text: &str,
    font_px: f32,
    color: Hsla,
    weight: FontWeight,
    cx: &mut App,
) -> AnyElement {
    let flat: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.is_empty() {
        return div().flex_1().min_w(px(0.0)).into_any_element();
    }
    let parts = api::tokenize_emoji(&flat);
    let has_emoji = parts
        .iter()
        .any(|p| matches!(p, api::EmojiPart::Emoji { .. }));
    if !has_emoji {
        return div()
            .flex_1()
            .min_w(px(0.0))
            .text_size(px(font_px))
            .font_weight(weight)
            .text_color(color)
            .truncate()
            .child(flat)
            .into_any_element();
    }

    let emo_px = (font_px + 2.5).clamp(13.5, 18.0);
    let mut row = div()
        .flex_1()
        .min_w(px(0.0))
        .overflow_hidden()
        .flex()
        .items_center()
        .whitespace_nowrap()
        .text_size(px(font_px))
        .font_weight(weight)
        .text_color(color);

    for part in parts {
        match part {
            api::EmojiPart::Emoji { pos } => {
                if let Some(cell) = request_emoji_for_store(store, &pos, cx) {
                    row = row.child(
                        div()
                            .size(px(emo_px))
                            .mx(px(1.0))
                            .flex_shrink_0()
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(
                                img(ImageSource::Render(cell))
                                    .size(px(emo_px))
                                    .object_fit(ObjectFit::Contain),
                            ),
                    );
                }
            }
            api::EmojiPart::Text(seg) => {
                if !seg.is_empty() {
                    row = row.child(
                        div()
                            .flex_shrink_0()
                            .whitespace_nowrap()
                            .text_size(px(font_px))
                            .font_weight(weight)
                            .text_color(color)
                            .child(seg),
                    );
                }
            }
        }
    }

    row.into_any_element()
}

/// Huy hiệu dạng viên thuốc nhỏ gọn (nhãn chữ, trạng thái, thẻ phân loại).
pub fn pill_badge(label: impl Into<SharedString>, bg: Hsla, fg: Hsla) -> Div {
    div()
        .flex()
        .items_center()
        .justify_center()
        .px(px(7.0))
        .py(px(2.0))
        .rounded_full()
        .bg(bg)
        .text_color(fg)
        .text_size(px(11.0))
        .font_weight(FontWeight::SEMIBOLD)
        .whitespace_nowrap()
        .child(label.into())
}

/// Huy hiệu đếm số tròn (`17×17px` tròn đều cho 1 chữ số, chỉ mở rộng
/// ngang khi 2+ chữ số như `12`, `5+`, `99+`, không bao giờ kéo cao nút cha).
/// Khi `glow = true`, thêm bóng phát sáng đỏ tinh tế cho huy hiệu tin chưa đọc.
pub fn count_badge(label: impl Into<SharedString>, bg: Hsla, fg: Hsla, glow: bool) -> Div {
    let text: SharedString = label.into();
    let is_single = text.chars().count() <= 1;
    let mut d = div()
        .flex_shrink_0()
        .h(px(17.0))
        .min_w(px(17.0))
        .rounded_full()
        .bg(bg)
        .flex()
        .items_center()
        .justify_center()
        .text_color(fg)
        .text_size(px(10.0))
        .line_height(px(10.0))
        .font_weight(FontWeight::BOLD)
        .whitespace_nowrap();
    if is_single {
        d = d.w(px(17.0));
    } else {
        d = d.px(px(5.0));
    }
    if glow {
        d = d.shadow(vec![BoxShadow {
            color: hexa(0xe84855, 0.36),
            offset: point(px(0.0), px(1.5)),
            blur_radius: px(5.0),
            spread_radius: px(0.0),
            inset: false,
        }]);
    }
    d.child(text)
}

/// Nền tối che toàn cửa sổ cho hộp thoại modal; bấm ra ngoài sẽ gọi `on_close`.
/// Gắn `.occlude()` + chặn scroll xuyên xuống khung chat + hiệu ứng mở nhanh 160ms ease-out.
pub fn modal_backdrop(
    id: impl Into<ElementId>,
    pal: Palette,
    on_close: impl Fn(&mut Window, &mut App) + 'static,
    content: impl IntoElement,
) -> AnyElement {
    let id_el: ElementId = id.into();
    let anim_id = SharedString::from(format!("modal-enter-{id_el:?}"));
    div()
        .id(id_el)
        .absolute()
        .top_0()
        .left_0()
        .right_0()
        .bottom_0()
        .occlude()
        .bg(pal.overlay)
        .flex()
        .items_center()
        .justify_center()
        .p(px(16.0))
        .on_scroll(|_, _, cx| {
            cx.stop_propagation();
        })
        .on_click(move |_, window, cx| {
            cx.stop_propagation();
            on_close(window, cx);
        })
        .child(
            div()
                .occlude()
                .max_h_full()
                .max_w_full()
                .flex()
                .items_center()
                .justify_center()
                .on_scroll(|_, _, cx| {
                    cx.stop_propagation();
                })
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .on_mouse_up(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .child(content)
                .with_animation(
                    anim_id,
                    Animation::new(Duration::from_millis(160)).with_easing(ease_out_quint()),
                    |el, delta| el.opacity(0.25 + 0.75 * delta).mt(px((1.0 - delta) * 8.0)),
                ),
        )
        .into_any_element()
}

/// Thanh tiêu đề chuẩn của hộp thoại modal: tiêu đề đậm bên trái + nút đóng bên phải.
pub fn modal_header(
    title: impl Into<SharedString>,
    pal: Palette,
    on_close: impl Fn(&mut Window, &mut App) + 'static,
) -> Div {
    let title_str: SharedString = title.into();
    let close_id = ElementId::Name(SharedString::from(format!(
        "modal-close-{:x}",
        hash_text_seed(title_str.as_ref())
    )));
    div()
        .flex()
        .items_center()
        .justify_between()
        .w_full()
        .px(px(16.0))
        .py(px(12.0))
        .border_b_1()
        .border_color(pal.border)
        .child(
            div()
                .text_size(px(15.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(pal.text)
                .truncate()
                .child(title_str),
        )
        .child(
            div()
                .id(close_id)
                .size(px(28.0))
                .rounded(px(7.0))
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .hover(move |s| s.bg(pal.surface3))
                .on_click(move |_, window, cx| {
                    cx.stop_propagation();
                    on_close(window, cx);
                })
                .child(icon(IconKind::Close, 16.0, pal.muted)),
        )
}

/// Nút hành động chuẩn (hỗ trợ biến thể `primary`, `danger`, hoặc phụ `surface2`).
pub fn action_btn(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    primary: bool,
    danger: bool,
    pal: Palette,
    on_click: impl Fn(&mut Window, &mut App) + 'static,
) -> AnyElement {
    let (bg, bg_hover, fg, border) = if danger {
        if primary {
            (pal.danger, hexa(0xd92d20, 0.90), hex(0xffffff), pal.danger)
        } else {
            (
                hexa(0xf05d67, if pal.is_dark { 0.14 } else { 0.10 }),
                hexa(0xf05d67, if pal.is_dark { 0.24 } else { 0.18 }),
                pal.danger,
                hexa(0xf05d67, 0.30),
            )
        }
    } else if primary {
        (pal.accent, pal.accent2, pal.accent_ink, pal.accent)
    } else {
        (pal.surface2, pal.surface3, pal.text, pal.border)
    };

    div()
        .id(id)
        .flex()
        .items_center()
        .justify_center()
        .px(px(13.0))
        .py(px(7.0))
        .rounded(px(9.0))
        .bg(bg)
        .border_1()
        .border_color(border)
        .text_color(fg)
        .text_size(px(13.0))
        .font_weight(FontWeight::MEDIUM)
        .whitespace_nowrap()
        .cursor_pointer()
        .hover(move |s| s.bg(bg_hover))
        .on_click(move |_, window, cx| {
            cx.stop_propagation();
            on_click(window, cx);
        })
        .child(label.into())
        .into_any_element()
}

/// Nút biểu tượng vuông bo tròn với trạng thái active & hover đồng nhất.
pub fn icon_btn(
    id: impl Into<ElementId>,
    kind: IconKind,
    size: f32,
    active: bool,
    pal: Palette,
    on_click: impl Fn(&mut Window, &mut App) + 'static,
) -> AnyElement {
    let btn_sz = (size + 14.0).max(28.0);
    let bg = if active {
        pal.accent_soft
    } else {
        hexa(0x000000, 0.0)
    };
    let hover_bg = if active {
        pal.accent_soft
    } else {
        pal.hover_subtle
    };
    let ico_color = if active { pal.accent_fg } else { pal.muted };

    div()
        .id(id)
        .size(px(btn_sz))
        .rounded(px(9.0))
        .bg(bg)
        .flex()
        .items_center()
        .justify_center()
        .flex_shrink_0()
        .cursor_pointer()
        .hover(move |s| s.bg(hover_bg))
        .on_click(move |_, window, cx| {
            cx.stop_propagation();
            on_click(window, cx);
        })
        .child(icon(kind, size, ico_color))
        .into_any_element()
}

/// Thông báo nổi toast ở mép dưới giữa cửa sổ với hiệu ứng trồi lên 160ms ease-out.
pub fn toast_banner(text: &str, error: bool, pal: Palette) -> AnyElement {
    if text.trim().is_empty() {
        return div().into_any_element();
    }
    let border = if error {
        hexa(0xf05d67, 0.48)
    } else {
        pal.border_strong
    };
    let indicator = if error { pal.danger } else { pal.green };
    let anim_id = SharedString::from(format!("toast-in-{:x}", hash_text_seed(text)));

    div()
        .absolute()
        .bottom(px(20.0))
        .left_0()
        .right_0()
        .flex()
        .justify_center()
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(8.0))
                .px(px(14.0))
                .py(px(9.0))
                .rounded(px(11.0))
                .bg(pal.glass)
                .border_1()
                .border_color(border)
                .shadow_lg()
                .max_w(px(460.0))
                .overflow_hidden()
                .child(div().size(px(8.0)).rounded_full().bg(indicator).flex_shrink_0())
                .child(
                    div()
                        .min_w_0()
                        .flex_1()
                        .overflow_hidden()
                        .text_size(px(13.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(pal.text)
                        .child(text.to_string()),
                )
                .with_animation(
                    anim_id,
                    Animation::new(Duration::from_millis(160)).with_easing(ease_out_quint()),
                    |el, delta| el.opacity(0.15 + 0.85 * delta).mb(px(-(1.0 - delta) * 8.0)),
                ),
        )
        .into_any_element()
}

/// Kẹp toạ độ popover / context menu vào trong khung nhìn `vp = (vw, vh)` với lề an toàn,
/// tự động lật ngược lên trên / sang trái nếu vượt mép phải hoặc mép dưới (sửa lỗi #0001).
pub fn clamp_popover_pos(x: f64, y: f64, pop_w: f64, pop_h: f64, vp: (f64, f64)) -> (f32, f32) {
    const MARGIN: f64 = 8.0;
    let vw = if vp.0.is_finite() && vp.0 > 0.0 {
        vp.0
    } else {
        1180.0
    };
    let vh = if vp.1.is_finite() && vp.1 > 0.0 {
        vp.1
    } else {
        780.0
    };
    let pw = pop_w.max(0.0);
    let ph = pop_h.max(0.0);

    let mut cx = if x.is_finite() { x } else { MARGIN };
    let mut cy = if y.is_finite() { y } else { MARGIN };

    if cx + pw + MARGIN > vw && cx - pw >= MARGIN {
        cx -= pw;
    }
    if cy + ph + MARGIN > vh && cy - ph >= MARGIN {
        cy -= ph;
    }

    let max_x = (vw - pw - MARGIN).max(MARGIN);
    let max_y = (vh - ph - MARGIN).max(MARGIN);
    let clamped_x = cx.clamp(MARGIN, max_x);
    let clamped_y = cy.clamp(MARGIN, max_y);
    (clamped_x as f32, clamped_y as f32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initials_vietnamese_and_fallback() {
        assert_eq!(initials("Nguyễn Văn An"), "A");
        assert_eq!(initials("Trần Minh Đức"), "Đ");
        assert_eq!(initials("  "), "?");
        assert_eq!(avatar_fallback_text("Zalo OA", true), "OA");
        assert_eq!(avatar_fallback_text("Nhóm ABC", false), "A");
    }

    #[test]
    fn fmt_size_and_dur_clean() {
        assert_eq!(fmt_size(0), "");
        assert_eq!(fmt_size(512), "512 B");
        assert_eq!(fmt_size(2048), "2 KB");
        assert_eq!(fmt_size(3 * 1024 * 1024), "3.0 MB");
        assert_eq!(fmt_dur(5), "00:05");
        assert_eq!(fmt_dur(125), "02:05");
        assert_eq!(fmt_dur(3661), "1:01:01");
    }

    #[test]
    fn split_urls_detects_meet_and_trims_punctuation() {
        let parts = split_urls("Vào họp https://meet.google.com/abc-defg-hij, nhanh nhé!");
        assert_eq!(
            parts,
            vec![
                TextLinkPart::Plain("Vào họp "),
                TextLinkPart::Url("https://meet.google.com/abc-defg-hij"),
                TextLinkPart::Plain(", nhanh nhé!"),
            ]
        );

        let wiki = split_urls("Xem (https://en.wikipedia.org/wiki/Rust_(programming_language)).");
        assert_eq!(
            wiki,
            vec![
                TextLinkPart::Plain("Xem ("),
                TextLinkPart::Url("https://en.wikipedia.org/wiki/Rust_(programming_language)"),
                TextLinkPart::Plain(")."),
            ]
        );
    }

    #[test]
    fn clamp_popover_keeps_inside_viewport() {
        let (x, y) = clamp_popover_pos(1150.0, 760.0, 240.0, 300.0, (1180.0, 780.0));
        assert!(x >= 8.0 && x + 240.0 <= 1180.0 - 8.0 + 0.01);
        assert!(y >= 8.0 && y + 300.0 <= 780.0 - 8.0 + 0.01);

        let (x2, y2) = clamp_popover_pos(-50.0, -20.0, 200.0, 150.0, (1000.0, 700.0));
        assert_eq!(x2, 8.0);
        assert_eq!(y2, 8.0);
    }

    #[test]
    fn avatar_bg_is_deterministic() {
        assert_eq!(avatar_bg("Nguyễn Văn A"), avatar_bg("Nguyễn Văn A"));
    }
}
