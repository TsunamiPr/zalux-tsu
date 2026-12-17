//! Thanh danh sách bên trái (Sidebar 320px, thu gọn 260px khi viewport < 760px) thuần GPUI 120Hz.
//!
//! Cấu trúc các phân vùng trên thanh danh sách:
//! - Tab 0 (`Tin nhắn`): Ô tìm kiếm + biểu tượng kính lúp đổi màu hổ phách (`pal.amber`)
//!   chỉ khi hội thoại ẩn có tin mới, chế độ Tìm kiếm (phạm vi Tất cả / Liên hệ / Nhóm / Tin nhắn,
//!   lọc nhanh Nhắc bạn / Biểu cảm, Tìm gần đây, mở khoá PIN 4 số chuẩn riêng tư Zalo, tải thêm lô 20),
//!   tab `Ưu tiên`/`Khác`, nút `Phân loại` (chip `Chưa đọc` + `conv_labels`), mục gộp
//!   `Tin nhắn từ người lạ` và danh sách hội thoại ảo hoá 120Hz (`uniform_list`, 66px/hàng).
//! - Tab 1 (`Danh bạ`): Điều hướng 4 mục (Bạn bè · Nhóm · Lời mời · Tìm SĐT) + tạo nhóm.
//! - Tab 2 (`Thông báo`): Trung tâm thông báo hợp nhất (Nhắc hẹn · Kết bạn · Cuộc gọi ·
//!   Hoạt động), đánh dấu đã xem tất cả, làm mới, Đồng ý / Từ chối lời mời kết bạn trực tiếp.
//! - Tab 4 (`Thùng rác / Tin ẩn`): Danh sách tin trong Thùng rác và Tin nhắn ẩn, xem trước,
//!   tải/mở tệp đính kèm và nút Khôi phục.
//! - Dải tiến trình đồng bộ lịch sử ở đáy sidebar khi `sync_progress.running`.

use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui::prelude::*;
use crate::ui::zoom::{logical, px};
use gpui::{
    Animation, AnimationExt as _, AnyElement, App, AsyncApp, BoxShadow, Context, ElementId, Entity,
    Focusable, FontWeight, Hsla, ImageSource, MouseButton, ObjectFit, ScrollHandle, ScrollStrategy,
    SharedString, Subscription, UniformListScrollHandle, WeakEntity, Window, div, img,
    point, relative, uniform_list,
};
use gpui_component::Sizable as _;
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::tooltip::Tooltip;

use crate::api;
use crate::app::{
    AppEvent, AppStore, MsgPreviewModalState, chat_actions, media_cache, social_actions, spawn_bg,
};
use crate::i18n::{Lang, t};
use crate::ui::common::{
    count_badge, fmt_rel_time, pill_badge, render_avatar, render_group_avatar,
    render_inline_preview_text, vertical_scrollbar, vertical_scrollbar_auto,
};
use crate::ui::icons::{IconKind, icon};
use crate::ui::theme::{Palette, hex, hexa, palette};

/// Chiều cao cố định mỗi dòng hội thoại trong `uniform_list` (khớp `.thread` + dòng reaction thứ 3).
const THREAD_ROW_HEIGHT_PX: f32 = 66.0;
const SIDEBAR_WIDTH_PX: f32 = 320.0;
const SIDEBAR_COMPACT_WIDTH_PX: f32 = 260.0;

// ---------------------------------------------------------------------------
// Các hàm thuần xử lý danh sách hội thoại, người lạ, xem trước (parity 100%)
// ---------------------------------------------------------------------------

/// Loại dòng xem trước khi tin cuối không phải text: `(icon_key, nhãn_vi)`.
pub fn preview_parts(last: &str) -> Option<(&'static str, &'static str)> {
    match last.trim() {
        "[Sticker]" => Some(("sticker", "Sticker")),
        "[Ảnh]" | "[Hình ảnh]" => Some(("image", "Ảnh")),
        "[GIF]" => Some(("image", "GIF")),
        "[Video]" => Some(("video", "Video")),
        "[Tệp]" => Some(("file", "Tệp")),
        "[Tin nhắn thoại]" => Some(("mic", "Tin nhắn thoại")),
        "[Vị trí]" => Some(("pin-map", "Vị trí")),
        "[Danh thiếp]" => Some(("users", "Danh thiếp")),
        "[Cuộc gọi]" => Some(("phone", "Cuộc gọi")),
        "[Liên kết]" => Some(("link", "Liên kết")),
        "[Tin nhắn mã hoá đầu cuối]" => Some(("lock", "Tin nhắn được mã hoá đầu cuối")),
        "[Tin nhắn]" => Some(("message", "Tin nhắn")),
        _ => None,
    }
}

fn preview_icon_kind(key: &str) -> IconKind {
    match key {
        "sticker" => IconKind::Sticker,
        "image" => IconKind::Image,
        "video" => IconKind::Video,
        "file" => IconKind::File,
        "mic" => IconKind::Mic,
        "pin-map" => IconKind::MapPin,
        "users" => IconKind::Users,
        "phone" => IconKind::Phone,
        "link" => IconKind::Link,
        "lock" => IconKind::Lock,
        _ => IconKind::Chat,
    }
}

fn localize_preview(last: &str, lang: Lang) -> Option<&'static str> {
    if !lang.is_en() {
        return None;
    }
    match last.trim() {
        "[Sticker]" => Some("[Sticker]"),
        "[Ảnh]" | "[Hình ảnh]" => Some("[Photo]"),
        "[GIF]" => Some("[GIF]"),
        "[Video]" => Some("[Video]"),
        "[Tệp]" => Some("[File]"),
        "[Tin nhắn thoại]" => Some("[Voice message]"),
        "[Vị trí]" => Some("[Location]"),
        "[Danh thiếp]" => Some("[Contact card]"),
        "[Cuộc gọi]" => Some("[Call]"),
        "[Liên kết]" => Some("[Link]"),
        "[Tin nhắn mã hoá đầu cuối]" => Some("End-to-end encrypted message"),
        "[Tin nhắn]" => Some("[Message]"),
        _ => None,
    }
}

/// Phân loại tab danh sách hội thoại: Khác = chỉ các hội thoại đã chuyển sang mục Khác (`archivedchat`).
/// Tắt thông báo (`muted`) vẫn nằm ở tab Ưu tiên (có icon chuông tắt), không bị đẩy sang Khác.
pub fn is_other_thread(t: &api::Thread) -> bool {
    t.archived
}

/// Chuẩn hoá chữ thường + bỏ dấu tiếng Việt (hỗ trợ cả NFC lẫn NFD combining marks)
/// cho tìm kiếm tên hội thoại/bạn bè trên sidebar và mọi hộp thoại modal.
pub fn fold_vi_search(s: &str) -> String {
    s.chars()
        .filter(|c| {
            !matches!(
                *c,
                '\u{0300}'..='\u{036f}' | '\u{1ab0}'..='\u{1aff}' | '\u{1dc0}'..='\u{1dff}'
            )
        })
        .flat_map(|c| c.to_lowercase())
        .map(|c| match c {
            'à' | 'á' | 'ạ' | 'ả' | 'ã' | 'â' | 'ầ' | 'ấ' | 'ậ' | 'ẩ' | 'ẫ' | 'ă' | 'ằ' | 'ắ'
            | 'ặ' | 'ẳ' | 'ẵ' => 'a',
            'è' | 'é' | 'ẹ' | 'ẻ' | 'ẽ' | 'ê' | 'ề' | 'ế' | 'ệ' | 'ể' | 'ễ' => 'e',
            'ì' | 'í' | 'ị' | 'ỉ' | 'ĩ' => 'i',
            'ò' | 'ó' | 'ọ' | 'ỏ' | 'õ' | 'ô' | 'ồ' | 'ố' | 'ộ' | 'ổ' | 'ỗ' | 'ơ' | 'ờ' | 'ớ'
            | 'ợ' | 'ở' | 'ỡ' => 'o',
            'ù' | 'ú' | 'ụ' | 'ủ' | 'ũ' | 'ư' | 'ừ' | 'ứ' | 'ự' | 'ử' | 'ữ' => 'u',
            'ỳ' | 'ý' | 'ỵ' | 'ỷ' | 'ỹ' => 'y',
            'đ' | 'ð' => 'd',
            other => other,
        })
        .collect()
}

/// Kiểm tra một hội thoại có khớp từ khoá tìm kiếm không:
/// - Khớp trực tiếp tên/tin cuối (có dấu hoặc không dấu tiếng Việt).
/// - Với hội thoại Cloud (`th.cloud`), luôn khớp thêm các bí danh quen thuộc
///   (`My Documents`, `My Document`, `Cloud của tôi`, `My Cloud`, `Truyền File`).
pub fn thread_matches_search_query(th: &api::Thread, q_lower: &str, include_last: bool) -> bool {
    if q_lower.is_empty() {
        return true;
    }
    if th.name.to_lowercase().contains(q_lower)
        || (include_last && th.last.to_lowercase().contains(q_lower))
    {
        return true;
    }
    let q_fold = fold_vi_search(q_lower);
    if fold_vi_search(&th.name).contains(&q_fold)
        || (include_last && fold_vi_search(&th.last).contains(&q_fold))
    {
        return true;
    }
    if th.cloud {
        const CLOUD_ALIASES: &[&str] = &[
            "my documents",
            "my document",
            "cloud cua toi",
            "my cloud",
            "truyen file",
        ];
        if CLOUD_ALIASES.iter().any(|a| a.contains(&q_fold)) {
            return true;
        }
    }
    false
}

fn search_thread_rank(th: &api::Thread, q_lower: &str) -> (u8, u8, u8, std::cmp::Reverse<i64>) {
    let q_fold = fold_vi_search(q_lower);
    let name_fold = fold_vi_search(&th.name);
    let name_matches = !q_fold.is_empty() && name_fold.contains(&q_fold);
    let is_personal = !th.group && !th.oa && !th.cloud;

    let whole_word = name_matches
        && (name_fold == q_fold
            || name_fold
                .split(|c: char| !c.is_alphanumeric())
                .any(|w| w == q_fold));

    let tier = if name_matches {
        if !th.oa && !th.cloud {
            0
        } else if !th.oa {
            1
        } else {
            2
        }
    } else if is_personal {
        3
    } else {
        4
    };

    // Hội thoại đã từng nhắn tin (`last_ts > 0`) luôn đứng trước hội thoại "Chưa có tin nhắn".
    let no_activity = u8::from(th.last_ts <= 0);
    // Khớp trọn từ (`quân`) ưu tiên trước khớp một phần (`quang`), nhưng trong cùng mức
    // thì sắp theo thời gian nhắn gần đây nhất (`Reverse(last_ts)`).
    let match_bucket = if whole_word { 0 } else { 1 };

    (tier, no_activity, match_bucket, std::cmp::Reverse(th.last_ts))
}

/// Hội thoại có hoạt động thực sự để hiển thị trên danh sách Tin nhắn sidebar
/// (không đổ hàng trăm bạn bè / nhóm chưa từng nhắn tin hay dòng ma `last == ""`).
pub fn is_active_conversation(t: &api::Thread, active_id: Option<&str>) -> bool {
    t.pinned
        || t.unread > 0
        || t.cloud
        || !t.last.trim().is_empty()
        || active_id.is_some_and(|aid| aid == t.id)
}

/// Hội thoại 1-1 từ người chưa có trong danh bạ và mình CHƯA từng nhắn tin/trả lời
/// (gom vào mục "Tin nhắn từ người lạ"). Khi mình đã gửi tin nhắn (`has_my_msg` / `last_mine`),
/// hội thoại tự động rời khỏi "Người lạ" để hiển thị ở danh sách chính.
pub fn is_stranger_thread(t: &api::Thread) -> bool {
    !t.is_friend
        && !t.has_my_msg
        && !t.last_mine
        && !t.group
        && !t.oa
        && !t.cloud
        && !t.pinned
        && !t.archived
        && !t.hidden
}

/// Mục hiển thị trên danh sách hội thoại sidebar (hội thoại lẻ hoặc nhóm Tin nhắn từ người lạ).
#[derive(Clone, PartialEq, Debug)]
pub enum SidebarEntry {
    Thread(api::Thread),
    StrangersGroup {
        count: usize,
        unread: i64,
        last_ts: i64,
    },
}

/// Dựng danh sách mục hiển thị cho tab `Ưu tiên`, `Khác` hoặc bộ lọc `Người lạ`, `Chưa đọc`, `Nhóm`, `Thẻ`.
pub fn build_sidebar_entries(
    visible_pool: &[api::Thread],
    tab_other: bool,
    stranger_mode: bool,
    only_unread: bool,
    only_groups: bool,
    active_label: Option<i64>,
) -> Vec<SidebarEntry> {
    let matches_filters = |t: &api::Thread| -> bool {
        (!only_unread || t.unread > 0)
            && (!only_groups || t.group)
            && active_label
                .map(|lid| t.label_ids.contains(&lid))
                .unwrap_or(true)
    };

    if stranger_mode {
        let mut s_rows: Vec<api::Thread> = visible_pool
            .iter()
            .filter(|t| is_stranger_thread(t) && matches_filters(t))
            .cloned()
            .collect();
        s_rows.sort_by(|a, b| b.last_ts.cmp(&a.last_ts));
        return s_rows.into_iter().map(SidebarEntry::Thread).collect();
    }

    if tab_other {
        return visible_pool
            .iter()
            .filter(|t| is_other_thread(t) && matches_filters(t))
            .cloned()
            .map(SidebarEntry::Thread)
            .collect();
    }

    // Khi lọc theo Nhóm hoặc Thẻ phân loại: quét cả hội thoại Ưu tiên lẫn Khác để không sót nhóm/thẻ.
    if only_groups || active_label.is_some() {
        return visible_pool
            .iter()
            .filter(|t| matches_filters(t))
            .cloned()
            .map(SidebarEntry::Thread)
            .collect();
    }

    if only_unread {
        return visible_pool
            .iter()
            .filter(|t| !is_other_thread(t) && matches_filters(t))
            .cloned()
            .map(SidebarEntry::Thread)
            .collect();
    }

    let mut stranger_rows: Vec<&api::Thread> = Vec::new();
    let mut entries: Vec<SidebarEntry> = Vec::new();
    for t in visible_pool.iter().filter(|t| !is_other_thread(t)) {
        if is_stranger_thread(t) {
            stranger_rows.push(t);
        } else {
            entries.push(SidebarEntry::Thread(t.clone()));
        }
    }

    if !stranger_rows.is_empty() {
        let count = stranger_rows.len();
        let stranger_last_ts = stranger_rows
            .iter()
            .map(|t| t.last_ts)
            .max()
            .unwrap_or(0);
        let stranger_unread: i64 = stranger_rows
            .iter()
            .filter(|t| !t.muted)
            .map(|t| t.unread.max(0))
            .sum();
        let insert_idx = entries
            .iter()
            .position(|e| match e {
                SidebarEntry::Thread(t) => !t.pinned && t.last_ts < stranger_last_ts,
                SidebarEntry::StrangersGroup { .. } => false,
            })
            .unwrap_or(entries.len());
        entries.insert(
            insert_idx,
            SidebarEntry::StrangersGroup {
                count,
                unread: stranger_unread,
                last_ts: stranger_last_ts,
            },
        );
    }

    entries
}

/// Đẩy các hội thoại đang có bản nháp (nhập chữ hoặc dán ảnh/tệp dở dang) lên đầu danh sách,
/// sắp xếp theo thời gian chỉnh sửa nháp mới nhất giảm dần; giữ nguyên thứ tự tương đối của các mục còn lại.
pub fn promote_draft_entries(
    entries: &mut Vec<SidebarEntry>,
    draft_timestamps: &HashMap<String, i64>,
) {
    if draft_timestamps.is_empty() || entries.len() <= 1 {
        return;
    }
    let mut drafted: Vec<(i64, usize, SidebarEntry)> = Vec::new();
    let mut rest: Vec<SidebarEntry> = Vec::with_capacity(entries.len());
    for (idx, entry) in entries.drain(..).enumerate() {
        let draft_ts = match &entry {
            SidebarEntry::Thread(t) => draft_timestamps.get(&t.id).copied(),
            SidebarEntry::StrangersGroup { .. } => None,
        };
        if let Some(ts) = draft_ts {
            drafted.push((ts, idx, entry));
        } else {
            rest.push(entry);
        }
    }
    if drafted.is_empty() {
        *entries = rest;
        return;
    }
    drafted.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    entries.reserve(drafted.len() + rest.len());
    entries.extend(drafted.into_iter().map(|(_, _, e)| e));
    entries.extend(rest);
}

fn format_draft_preview(draft: &crate::app::ThreadDraft, lang: Lang) -> String {
    let text = draft
        .text
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let att_count = draft.pending_attachments.len();
    if att_count > 0 {
        let all_images = draft.pending_attachments.iter().all(|a| a.is_image);
        let tag = if all_images {
            if att_count == 1 {
                t(lang, "[Ảnh]", "[Photo]").to_string()
            } else if lang.is_en() {
                format!("[{att_count} photos]")
            } else {
                format!("[{att_count} ảnh]")
            }
        } else if att_count == 1 {
            t(lang, "[Tệp]", "[File]").to_string()
        } else if lang.is_en() {
            format!("[{att_count} attachments]")
        } else {
            format!("[{att_count} ảnh/tệp]")
        };
        if text.is_empty() {
            tag
        } else {
            format!("{tag} {text}")
        }
    } else {
        text
    }
}

fn resolve_label_colors(label_ids: &[i64], map: &HashMap<i64, String>) -> Vec<String> {
    label_ids
        .iter()
        .filter_map(|lid| map.get(lid).cloned())
        .take(3)
        .collect()
}

fn parse_hex_color(raw: &str, fallback: Hsla) -> Hsla {
    let s = raw.trim().trim_start_matches('#');
    let parsed = if s.len() == 6 {
        u32::from_str_radix(s, 16).ok()
    } else if s.len() == 3 {
        let bytes: Vec<u8> = s.bytes().collect();
        let expanded = format!(
            "{0}{0}{1}{1}{2}{2}",
            bytes[0] as char, bytes[1] as char, bytes[2] as char
        );
        u32::from_str_radix(&expanded, 16).ok()
    } else {
        None
    };
    parsed.map(hex).unwrap_or(fallback)
}

fn short_sender_name(full: &str) -> String {
    let trimmed = full.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    trimmed
        .split_whitespace()
        .last()
        .unwrap_or(trimmed)
        .to_string()
}

fn format_unread_pill(n: i64) -> String {
    if n > 99 {
        "99+".to_string()
    } else if n > 5 {
        "5+".to_string()
    } else {
        n.to_string()
    }
}

fn format_tab_unread(n: i64) -> String {
    if n > 99 {
        "99+".to_string()
    } else {
        n.to_string()
    }
}

fn push_recent_search(store: &mut AppStore, tid: String) {
    let tid = tid.trim().to_string();
    if tid.is_empty() {
        return;
    }
    store.recent_searches.retain(|x| x != &tid);
    store.recent_searches.insert(0, tid);
    store.recent_searches.truncate(10);
    store.recent_searches_loaded = true;
    store.recent_searches_version = store.recent_searches_version.wrapping_add(1);
    api::save_recent_searches(&store.recent_searches);
}

fn remove_recent_search(store: &mut AppStore, tid: &str) {
    store.recent_searches.retain(|x| x != tid);
    store.recent_searches_loaded = true;
    store.recent_searches_version = store.recent_searches_version.wrapping_add(1);
    api::save_recent_searches(&store.recent_searches);
}

fn clear_recent_searches(store: &mut AppStore) {
    store.recent_searches.clear();
    store.recent_searches_loaded = true;
    store.recent_searches_version = store.recent_searches_version.wrapping_add(1);
    api::save_recent_searches(&store.recent_searches);
}

/// Chỉ trả đúng các hội thoại người dùng thực sự đã tìm kiếm (`recent_ids`), không tự điền
/// thêm hội thoại mới nhảy tin từ danh sách `all` vào mục "Tìm gần đây".
fn resolve_recent_search_threads<'a>(
    recent_ids: &[String],
    all: &'a [api::Thread],
) -> Vec<&'a api::Thread> {
    let mut recents = Vec::new();
    for rid in recent_ids {
        if let Some(th) = all.iter().find(|x| &x.id == rid && !x.hidden) {
            recents.push(th);
        }
    }
    recents
}

fn is_four_digit_pin(q: &str) -> bool {
    q.len() == 4 && q.chars().all(|c| c.is_ascii_digit())
}

/// Kiểm tra xem chuỗi tìm kiếm đã đủ độ dài số điện thoại chuẩn để tự động tra cứu ngay không cần bấm
/// (chuẩn Zalo: số VN 10 chữ số bắt đầu bằng `0`, hoặc `84`/`+84` + 9 chữ số = 11 số, hoặc số quốc tế 10–11 số).
fn is_auto_phone_query(q: &str) -> Option<String> {
    let digits = looks_like_phone_query(q)?;
    if (digits.starts_with('0') && digits.len() == 10)
        || (digits.starts_with("84") && digits.len() == 11)
        || (!digits.starts_with('0') && (10..=11).contains(&digits.len()))
    {
        Some(digits)
    } else {
        None
    }
}

/// Kiểm tra xem chuỗi tìm kiếm có phải là số điện thoại hợp lệ (9–12 chữ số, chấp nhận khoảng trắng/`-`/`.`/`+`) hay không.
fn looks_like_phone_query(q: &str) -> Option<String> {
    let trimmed = q.trim();
    if trimmed.is_empty() {
        return None;
    }
    let body = trimmed.strip_prefix('+').unwrap_or(trimmed);
    if !body
        .chars()
        .all(|c| c.is_ascii_digit() || matches!(c, ' ' | '-' | '.' | '(' | ')'))
    {
        return None;
    }
    let digits: String = body.chars().filter(|c| c.is_ascii_digit()).collect();
    if (9..=12).contains(&digits.len()) {
        Some(digits)
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// Thực thể GPUI `SidebarView`
// ---------------------------------------------------------------------------

/// Thực thể GPUI quản lý toàn bộ cột Sidebar (Tìm kiếm, Hội thoại ảo hoá 120Hz,
/// Danh bạ, Thông báo và Thùng rác / Tin ẩn).
pub struct SidebarView {
    store: Entity<AppStore>,
    search_input: Entity<InputState>,
    recalled_search_input: Entity<InputState>,
    thread_scroll: UniformListScrollHandle,
    scroll_top_gen: u64,
    search_scroll: ScrollHandle,
    notif_scroll: ScrollHandle,
    trash_scroll: ScrollHandle,
    trash_sub_tab: usize,
    clear_trash_confirm: bool,
    clear_trash_gen: u64,
    clear_trash_closed_at: Option<Instant>,
    pending_perm_del_key: Option<String>,
    recalled_filter_kind: usize,
    notif_filter: usize,
    search_seq: u64,
    search_loading: bool,
    search_cursor: usize,
    search_quick_targets: Vec<(String, bool)>,
    phone_lookup_seq: u64,
    phone_lookup_query: String,
    phone_lookup_loading: bool,
    phone_lookup_result: Option<api::UserProfileDetail>,
    phone_lookup_error: String,
    last_search_sync: String,
    last_recalled_search: String,
    last_search_open: bool,
    last_drawer_open: bool,
    last_drawer_open_set: bool,
    last_filter_key: (bool, bool, bool, bool, Option<i64>),
    last_lang: Lang,
    _subscriptions: Vec<Subscription>,
}

impl SidebarView {
    pub fn new(store: Entity<AppStore>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let lang = store.read(cx).lang();
        let initial_search = store.read(cx).search.clone();
        let initial_search_open = store.read(cx).search_open;

        let search_ph = t(lang, "Tìm kiếm", "Search");
        let search_input = cx.new(|cx| InputState::new(window, cx).placeholder(search_ph));
        if !initial_search.is_empty() {
            search_input.update(cx, |st, cx| st.set_value(initial_search.clone(), window, cx));
        }
        let rec_ph = t(
            lang,
            "Tìm hội thoại, nội dung thu hồi…",
            "Search chat or recalled text…",
        );
        let recalled_search_input = cx.new(|cx| InputState::new(window, cx).placeholder(rec_ph));

        let mut subscriptions = Vec::new();
        subscriptions.push(cx.observe(&store, |_this, _store, cx| {
            cx.notify();
        }));
        subscriptions.push(cx.subscribe(&store, |this, _store, ev: &AppEvent, cx| {
            if matches!(ev, AppEvent::ScrollSidebarTop) {
                this.smooth_scroll_threads_to_top(cx);
            }
        }));
        subscriptions.push(cx.subscribe_in(
            &search_input,
            window,
            Self::on_search_input_event,
        ));
        // Bắt thêm thay đổi văn bản trực tiếp trong lúc đang gõ IME tiếng Việt (preedit/marked text
        // không phát `InputEvent::Change` nhưng vẫn cập nhật `state.value()` + gọi `cx.notify()`).
        subscriptions.push(cx.observe(&search_input, |this, inp, cx| {
            let val = inp.read(cx).value().to_string();
            if val != this.last_search_sync {
                this.apply_search_query_change(val, cx);
            }
        }));
        subscriptions.push(cx.subscribe_in(
            &recalled_search_input,
            window,
            |_this, _state, ev: &InputEvent, _window, cx| {
                if matches!(ev, InputEvent::Change | InputEvent::PressEnter { .. }) {
                    cx.notify();
                }
            },
        ));
        subscriptions.push(cx.observe(&recalled_search_input, |this, inp, cx| {
            let val = inp.read(cx).value().to_string();
            if val != this.last_recalled_search {
                this.last_recalled_search = val;
                cx.notify();
            }
        }));

        Self {
            store,
            search_input,
            recalled_search_input,
            thread_scroll: UniformListScrollHandle::new(),
            scroll_top_gen: 0,
            search_scroll: ScrollHandle::new(),
            notif_scroll: ScrollHandle::new(),
            trash_scroll: ScrollHandle::new(),
            trash_sub_tab: 0,
            clear_trash_confirm: false,
            clear_trash_gen: 0,
            clear_trash_closed_at: None,
            pending_perm_del_key: None,
            recalled_filter_kind: 0,
            notif_filter: 0,
            search_seq: 0,
            search_loading: false,
            search_cursor: 0,
            search_quick_targets: Vec::new(),
            phone_lookup_seq: 0,
            phone_lookup_query: String::new(),
            phone_lookup_loading: false,
            phone_lookup_result: None,
            phone_lookup_error: String::new(),
            last_search_sync: initial_search,
            last_recalled_search: String::new(),
            last_search_open: initial_search_open,
            last_drawer_open: false,
            last_drawer_open_set: false,
            last_filter_key: (false, false, false, false, None),
            last_lang: lang,
            _subscriptions: subscriptions,
        }
    }

    /// Cuộn mượt danh sách hội thoại về đầu (ease-out bậc 3 ~220ms ở 120Hz),
    /// tự dừng ngay nếu người dùng cuộn tay hoặc bấm lại giữa chừng.
    fn smooth_scroll_threads_to_top(&mut self, cx: &mut Context<Self>) {
        self.scroll_top_gen = self.scroll_top_gen.wrapping_add(1);
        let gen = self.scroll_top_gen;
        let start_y = logical(self.thread_scroll.0.borrow().base_handle.offset().y);
        if start_y >= -0.5 {
            self.thread_scroll.scroll_to_item(0, ScrollStrategy::Top);
            cx.notify();
            return;
        }
        let started = Instant::now();
        let duration_ms = 220.0_f32;
        cx.spawn(async move |weak, cx: &mut AsyncApp| {
            let mut expected_y = start_y;
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(8))
                    .await;
                let elapsed_ms = started.elapsed().as_secs_f32() * 1000.0;
                let t = (elapsed_ms / duration_ms).clamp(0.0, 1.0);
                let ease = 1.0 - (1.0 - t).powi(3);
                let next_y = if t >= 1.0 { 0.0 } else { start_y * (1.0 - ease) };
                let keep_going = weak
                    .update(cx, |this, cx| {
                        if this.scroll_top_gen != gen {
                            return false;
                        }
                        let cur_y =
                            logical(this.thread_scroll.0.borrow().base_handle.offset().y);
                        if (cur_y - expected_y).abs() > 4.0 {
                            return false;
                        }
                        this.thread_scroll
                            .0
                            .borrow_mut()
                            .base_handle
                            .set_offset(point(px(0.0), px(next_y)));
                        expected_y = next_y;
                        cx.notify();
                        t < 1.0
                    })
                    .unwrap_or(false);
                if !keep_going {
                    break;
                }
            }
        })
        .detach();
    }

    fn on_search_input_event(
        &mut self,
        state: &Entity<InputState>,
        event: &InputEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            InputEvent::Focus => {
                let (need_contacts, need_recents, sess_gen, load_ver) =
                    self.store.update(cx, |s, cx| {
                        s.search_open = true;
                        let need_r = !s.recent_searches_loaded && s.logged_in;
                        if need_r {
                            s.recent_searches_loaded = true;
                        }
                        cx.notify();
                        (
                            s.friends.is_empty(),
                            need_r,
                            s.session_gen,
                            s.recent_searches_version,
                        )
                    });
                if need_contacts {
                    social_actions::load_contacts_now(self.store.clone(), cx);
                }
                if need_recents {
                    let store_c = self.store.clone();
                    cx.spawn(async move |_this, cx: &mut AsyncApp| {
                        let loaded = spawn_bg(async move {
                            tokio::task::spawn_blocking(api::load_recent_searches)
                                .await
                                .unwrap_or_default()
                        })
                        .await
                        .unwrap_or_default();
                        if !loaded.is_empty() {
                            store_c.update(cx, |s, cx| {
                                if !s.logged_in
                                    || s.session_gen != sess_gen
                                    || s.recent_searches_version != load_ver
                                {
                                    return;
                                }
                                for id in loaded {
                                    if !s.recent_searches.iter().any(|x| x == &id) {
                                        s.recent_searches.push(id);
                                    }
                                }
                                s.recent_searches.truncate(10);
                                cx.notify();
                            });
                        }
                    })
                    .detach();
                }
            }
            InputEvent::Change => {
                let val = state.read(cx).value().to_string();
                if val != self.last_search_sync {
                    self.apply_search_query_change(val, cx);
                }
            }
            InputEvent::PressEnter { .. } => {
                // Nếu vừa gõ đúng mã PIN 4 chữ số trực tiếp trên thanh tìm kiếm → nhấn Enter mở ngay hội thoại ẩn.
                let q = state.read(cx).value().trim().to_string();
                if is_four_digit_pin(&q) {
                    let pre_matched = {
                        let s = self.store.read(cx);
                        if s.pin_check_query.trim() == q {
                            Some(
                                s.threads
                                    .iter()
                                    .find(|th| {
                                        th.hidden
                                            && th.pin_protected
                                            && !s.unlocked_hidden.contains(&th.id)
                                            && s.pin_matched_tids.contains(&th.id)
                                    })
                                    .map(|th| th.id.clone()),
                            )
                        } else {
                            None
                        }
                    };
                    match pre_matched {
                        Some(Some(tid)) => {
                            self.store.update(cx, |s, cx| {
                                s.unlocked_hidden.insert(tid.clone());
                                cx.notify();
                            });
                            self.close_search(_window, cx);
                            chat_actions::select_thread(self.store.clone(), tid, cx);
                        }
                        Some(None) => {}
                        None => {
                            // Người dùng nhấn Enter trước khi debounce nền kịp xong → xác thực trên spawn_blocking.
                            let (sess_gen, candidates): (u64, Vec<String>) = {
                                let s = self.store.read(cx);
                                (
                                    s.session_gen,
                                    s.threads
                                        .iter()
                                        .filter(|th| {
                                            th.hidden
                                                && th.pin_protected
                                                && !s.unlocked_hidden.contains(&th.id)
                                        })
                                        .map(|th| th.id.clone())
                                        .collect(),
                                )
                            };
                            if !candidates.is_empty() {
                                let store = self.store.clone();
                                cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
                                    let q_bg = q.clone();
                                    let found = spawn_bg(async move {
                                        tokio::task::spawn_blocking(move || {
                                            candidates
                                                .into_iter()
                                                .find(|tid| api::verify_thread_pin(tid, &q_bg))
                                        })
                                        .await
                                        .ok()
                                        .flatten()
                                    })
                                    .await
                                    .ok()
                                    .flatten();
                                    if let Some(tid) = found {
                                        let accepted = store.update(cx, |s, cx| {
                                            if !s.logged_in
                                                || s.session_gen != sess_gen
                                                || s.search.trim() != q
                                            {
                                                return false;
                                            }
                                            s.unlocked_hidden.insert(tid.clone());
                                            s.search_open = false;
                                            s.search.clear();
                                            s.pin_check_query.clear();
                                            s.pin_matched_tids.clear();
                                            s.pin_check_gen = s.pin_check_gen.wrapping_add(1);
                                            s.search_scope = 0;
                                            s.search_msg_filter = None;
                                            s.global_msg_search_hits.clear();
                                            s.global_msg_search_limit = 20;
                                            cx.notify();
                                            true
                                        });
                                        if accepted {
                                            let _ = this.update(cx, |view, cx| {
                                                view.search_seq = view.search_seq.wrapping_add(1);
                                                view.search_loading = false;
                                                cx.notify();
                                            });
                                            cx.update(|cx| {
                                                chat_actions::select_thread(store, tid, cx);
                                            });
                                        }
                                    }
                                })
                                .detach();
                            }
                        }
                    }
                    return;
                }
                // Nếu người dùng gõ số điện thoại (9–12 chữ số) và nhấn Enter khi chưa có kết quả khớp cục bộ:
                // gọi API chính thức `find_user_by_phone` (tôn trọng cài đặt quyền riêng tư Zalo).
                if let Some(phone_digits) = looks_like_phone_query(&q) {
                    if self.search_quick_targets.is_empty()
                        && !self.phone_lookup_loading
                        && self.phone_lookup_query != phone_digits
                    {
                        self.trigger_sidebar_phone_lookup(phone_digits, cx);
                        return;
                    }
                }
                // Nhấn Enter mở nhanh kết quả đang chọn bằng phím mũi tên (mặc định mục đầu tiên).
                if let Some((target_id, is_friend_only)) = self
                    .search_quick_targets
                    .get(self.search_cursor)
                    .or_else(|| self.search_quick_targets.first())
                    .cloned()
                {
                    self.store.update(cx, |s, _| {
                        push_recent_search(s, target_id.clone());
                    });
                    self.close_search(_window, cx);
                    if is_friend_only {
                        social_actions::open_direct_chat(self.store.clone(), target_id, cx);
                    } else {
                        chat_actions::select_thread(self.store.clone(), target_id, cx);
                    }
                }
            }
            InputEvent::Blur => {}
        }
    }

    /// Chạy tìm kiếm tin nhắn toàn cục qua Tokio blocking pool (`spawn_bg`),
    /// tuyệt đối không chặn luồng UI 120Hz của GPUI.
    fn trigger_global_msg_search(&mut self, raw_query: String, cx: &mut Context<Self>) {
        let q = raw_query.trim().to_string();
        self.search_seq = self.search_seq.wrapping_add(1);
        let seq = self.search_seq;
        if q.is_empty() {
            self.search_loading = false;
            self.store.update(cx, |s, cx| {
                s.global_msg_search_hits.clear();
                cx.notify();
            });
            return;
        }

        self.search_loading = true;
        cx.notify();
        let store = self.store.clone();
        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            // Debounce 160ms để không bắn dồn 8-10 truy vấn SQLite khi người dùng đang gõ cụm từ.
            cx.background_executor()
                .timer(Duration::from_millis(160))
                .await;
            let still_current = this
                .update(cx, |view, _| view.search_seq == seq)
                .unwrap_or(false);
            if !still_current {
                return;
            }
            let q_bg = q.clone();
            let hits = spawn_bg(async move {
                tokio::task::spawn_blocking(move || api::search_messages_global(&q_bg, 80))
                    .await
                    .unwrap_or_default()
            })
            .await
            .unwrap_or_default();

            let still_fresh = this
                .update(cx, |view, cx| {
                    if view.search_seq != seq {
                        return false;
                    }
                    view.search_loading = false;
                    cx.notify();
                    true
                })
                .unwrap_or(false);

            if still_fresh {
                store.update(cx, |s, cx| {
                    s.global_msg_search_hits = hits;
                    cx.notify();
                });
            }
        })
        .detach();
    }

    /// Lọc nhanh toàn bộ tin nhắn cục bộ theo `"mentions"` (Nhắc bạn) hoặc `"reactions"` (Biểu cảm).
    fn trigger_global_msg_filter(&mut self, mode: Option<&'static str>, cx: &mut Context<Self>) {
        self.search_seq = self.search_seq.wrapping_add(1);
        let seq = self.search_seq;
        let (own_uid, own_name) = self.store.update(cx, |s, cx| {
            s.search_msg_filter = mode;
            s.global_msg_search_limit = 20;
            if mode.is_none() {
                s.global_msg_search_hits.clear();
            }
            cx.notify();
            let uid = if !s.me.uid.is_empty() {
                s.me.uid.clone()
            } else {
                s.my_uid.clone()
            };
            (uid, s.me.name.clone())
        });

        let Some(mode_str) = mode else {
            self.search_loading = false;
            cx.notify();
            return;
        };

        self.search_loading = true;
        cx.notify();
        let store = self.store.clone();
        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            let hits = spawn_bg(async move {
                tokio::task::spawn_blocking(move || {
                    api::filter_messages_global(mode_str, &own_uid, &own_name, 60)
                })
                .await
                .unwrap_or_default()
            })
            .await
            .unwrap_or_default();

            let still_fresh = this
                .update(cx, |view, cx| {
                    if view.search_seq != seq {
                        return false;
                    }
                    view.search_loading = false;
                    cx.notify();
                    true
                })
                .unwrap_or(false);

            if still_fresh {
                store.update(cx, |s, cx| {
                    s.global_msg_search_hits = hits;
                    cx.notify();
                });
            }
        })
        .detach();
    }

    /// Tự động tra cứu tài khoản Zalo theo SĐT sau debounce 320ms khi người dùng nhập đủ chữ số (chuẩn Zalo).
    fn apply_search_query_change(&mut self, val: String, cx: &mut Context<Self>) {
        self.last_search_sync = val.clone();
        self.search_cursor = 0;
        if looks_like_phone_query(&val).as_deref() != Some(self.phone_lookup_query.as_str()) {
            self.phone_lookup_seq = self.phone_lookup_seq.wrapping_add(1);
            self.phone_lookup_query.clear();
            self.phone_lookup_loading = false;
            self.phone_lookup_result = None;
            self.phone_lookup_error.clear();
        }
        if let Some(auto_digits) = is_auto_phone_query(&val) {
            if self.phone_lookup_query != auto_digits {
                self.schedule_sidebar_phone_lookup(auto_digits, cx);
            }
        }
        let trimmed_empty = val.trim().is_empty();
        if trimmed_empty {
            self.search_quick_targets.clear();
        }
        self.store.update(cx, |s, cx| {
            s.search = val.clone();
            if trimmed_empty {
                s.pin_check_query.clear();
                s.pin_matched_tids.clear();
                s.pin_check_gen = s.pin_check_gen.wrapping_add(1);
            } else {
                s.search_open = true;
                s.search_msg_filter = None;
            }
            s.global_msg_search_limit = 20;
            cx.notify();
        });
        crate::app::social_actions::schedule_pin_search_verify(
            self.store.clone(),
            val.clone(),
            cx,
        );
        if trimmed_empty {
            self.search_seq = self.search_seq.wrapping_add(1);
            self.search_loading = false;
            self.store.update(cx, |s, cx| {
                s.global_msg_search_hits.clear();
                cx.notify();
            });
        } else {
            self.trigger_global_msg_search(val, cx);
        }
    }

    fn schedule_sidebar_phone_lookup(&mut self, phone_digits: String, cx: &mut Context<Self>) {
        self.phone_lookup_seq = self.phone_lookup_seq.wrapping_add(1);
        let seq = self.phone_lookup_seq;
        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            cx.background_executor()
                .timer(Duration::from_millis(320))
                .await;
            let _ = this.update(cx, |view, cx| {
                if view.phone_lookup_seq != seq {
                    return;
                }
                let cur = view.search_input.read(cx).value().to_string();
                if is_auto_phone_query(&cur).as_deref() == Some(phone_digits.as_str())
                    && view.phone_lookup_query != phone_digits
                {
                    view.trigger_sidebar_phone_lookup(phone_digits, cx);
                }
            });
        })
        .detach();
    }

    fn trigger_sidebar_phone_lookup(&mut self, phone_digits: String, cx: &mut Context<Self>) {
        if phone_digits.is_empty() {
            return;
        }
        let (logged_in, sess_gen) = {
            let s = self.store.read(cx);
            (s.logged_in, s.session_gen)
        };
        if !logged_in {
            return;
        }
        self.phone_lookup_seq = self.phone_lookup_seq.wrapping_add(1);
        let seq = self.phone_lookup_seq;
        self.phone_lookup_query = phone_digits.clone();
        self.phone_lookup_loading = true;
        self.phone_lookup_result = None;
        self.phone_lookup_error.clear();
        cx.notify();

        let store = self.store.clone();
        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            let phone_bg = phone_digits.clone();
            let res = spawn_bg(async move { api::find_user_by_phone(&phone_bg).await }).await;
            let _ = this.update(cx, |view, cx| {
                let s = store.read(cx);
                if !s.logged_in
                    || s.session_gen != sess_gen
                    || view.phone_lookup_seq != seq
                    || view.phone_lookup_query != phone_digits
                {
                    return;
                }
                view.phone_lookup_loading = false;
                match res {
                    Ok(Ok(user)) => {
                        view.phone_lookup_result = Some(user);
                        view.phone_lookup_error.clear();
                    }
                    Ok(Err(err)) => {
                        view.phone_lookup_result = None;
                        view.phone_lookup_error = err;
                    }
                    Err(err) => {
                        view.phone_lookup_result = None;
                        view.phone_lookup_error = err.to_string();
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn close_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.search_seq = self.search_seq.wrapping_add(1);
        self.search_loading = false;
        self.search_cursor = 0;
        self.search_quick_targets.clear();
        self.phone_lookup_seq = self.phone_lookup_seq.wrapping_add(1);
        self.phone_lookup_query.clear();
        self.phone_lookup_loading = false;
        self.phone_lookup_result = None;
        self.phone_lookup_error.clear();
        self.last_search_sync.clear();
        self.search_input.update(cx, |st, cx| {
            st.set_value("", window, cx);
        });
        self.store.update(cx, |s, cx| {
            s.search_open = false;
            s.search.clear();
            s.pin_check_query.clear();
            s.pin_matched_tids.clear();
            s.pin_check_gen = s.pin_check_gen.wrapping_add(1);
            s.search_scope = 0;
            s.search_msg_filter = None;
            s.global_msg_search_hits.clear();
            s.global_msg_search_limit = 20;
            cx.notify();
        });
    }

    fn clear_search_query(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.search_seq = self.search_seq.wrapping_add(1);
        self.search_loading = false;
        self.search_cursor = 0;
        self.search_quick_targets.clear();
        self.last_search_sync.clear();
        self.search_input.update(cx, |st, cx| {
            st.set_value("", window, cx);
        });
        self.store.update(cx, |s, cx| {
            s.search.clear();
            s.pin_check_query.clear();
            s.pin_matched_tids.clear();
            s.pin_check_gen = s.pin_check_gen.wrapping_add(1);
            s.global_msg_search_hits.clear();
            s.global_msg_search_limit = 20;
            cx.notify();
        });
    }

    // -----------------------------------------------------------------------
    // Rail Tab 0: Tin nhắn + Chế độ Tìm kiếm
    // -----------------------------------------------------------------------

    fn render_threads_pane(
        &mut self,
        pal: Palette,
        lang: Lang,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (
            q_raw,
            search_open,
            search_scope,
            only_unread,
            only_groups,
            active_label,
            stranger_mode,
            filter_open,
            tab_other,
            loading,
            has_hidden_unread,
            active_id,
            labels,
            all_threads,
            draft_timestamps,
        ) = {
            let s = self.store.read(cx);
            let draft_timestamps: HashMap<String, i64> = s
                .thread_drafts
                .iter()
                .filter(|(_, d)| !d.is_empty())
                .map(|(k, d)| (k.clone(), d.updated_at))
                .collect();
            (
                s.search.clone(),
                s.search_open,
                s.search_scope,
                s.only_unread,
                s.only_groups,
                s.label_filter,
                s.stranger_filter,
                s.side_filter_open,
                s.side_tab == 1,
                s.loading_threads,
                s.has_hidden_unread(),
                s.active.clone(),
                s.conv_labels.clone(),
                s.threads.clone(),
                draft_timestamps,
            )
        };

        let q = q_raw.trim().to_lowercase();
        let in_search_mode = search_open || !q.is_empty();

        // Đặt lại cuộn lên đỉnh khi đổi tab / bộ lọc.
        let cur_filter_key = (tab_other, stranger_mode, only_unread, only_groups, active_label);
        if self.last_filter_key != cur_filter_key {
            self.last_filter_key = cur_filter_key;
            self.thread_scroll.scroll_to_item(0, ScrollStrategy::Top);
        }

        let label_color_map: HashMap<i64, String> = labels
            .iter()
            .map(|lb| (lb.id, lb.color.clone()))
            .collect();

        // Chuẩn Zalo gốc: hội thoại đã ẩn KHÔNG BAO GIỜ hiện trong danh sách sidebar,
        // chỉ hiện hội thoại có hoạt động thực sự (ghim / chưa đọc / Cloud / có tin cuối / đang mở / có nháp).
        let visible_pool: Vec<api::Thread> = all_threads
            .iter()
            .filter(|th| {
                !th.hidden
                    && (is_active_conversation(th, active_id.as_deref())
                        || draft_timestamps.contains_key(&th.id))
            })
            .cloned()
            .collect();

        let unread_prior: i64 = visible_pool
            .iter()
            .filter(|th| !th.muted && !is_other_thread(th))
            .map(|th| th.unread.max(0))
            .sum();
        let unread_other: i64 = visible_pool
            .iter()
            .filter(|th| !th.muted && is_other_thread(th))
            .map(|th| th.unread.max(0))
            .sum();

        // --- Thanh tìm kiếm trên cùng (emil-design-eng: 1 khối liền mạch, chỉ quầng sáng nhẹ ở icon kính lúp khi có tin ẩn mới) ---
        let search_icon_el: AnyElement = if has_hidden_unread {
            div()
                .size(px(22.0))
                .rounded_full()
                .bg(hexa(0xf59e0b, if pal.is_dark { 0.16 } else { 0.14 }))
                .shadow(vec![BoxShadow {
                    color: hexa(0xf59e0b, if pal.is_dark { 0.52 } else { 0.38 }),
                    offset: point(px(0.0), px(0.0)),
                    blur_radius: px(8.0),
                    spread_radius: px(0.0),
                    inset: false,
                }])
                .flex()
                .items_center()
                .justify_center()
                .flex_shrink_0()
                .child(icon(IconKind::Search, 13.5, pal.amber))
                .into_any_element()
        } else {
            div()
                .size(px(20.0))
                .flex()
                .items_center()
                .justify_center()
                .flex_shrink_0()
                .child(icon(IconKind::Search, 14.0, pal.faint))
                .into_any_element()
        };

        let mut search_box = div()
            .id("sidebar-search-box")
            .flex_1()
            .min_w_0()
            .h(px(32.0))
            .px(px(8.0))
            .rounded(px(7.0))
            .bg(pal.surface2)
            .border_1()
            .border_color(if in_search_mode {
                pal.accent
            } else {
                pal.border
            })
            .flex()
            .items_center()
            .gap(px(6.0))
            .cursor_text()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    let fh = this.search_input.focus_handle(cx);
                    window.focus(&fh, cx);
                }),
            )
            .on_key_down(cx.listener(|this, ev: &gpui::KeyDownEvent, window, cx| {
                let key = ev.keystroke.key.as_str();
                match key {
                    "down" => {
                        let len = this.search_quick_targets.len();
                        if len > 0 {
                            cx.stop_propagation();
                            this.search_cursor = (this.search_cursor + 1).min(len - 1);
                            cx.notify();
                        }
                    }
                    "up" => {
                        if !this.search_quick_targets.is_empty() {
                            cx.stop_propagation();
                            this.search_cursor = this.search_cursor.saturating_sub(1);
                            cx.notify();
                        }
                    }
                    "escape" => {
                        if this.store.read(cx).search_open {
                            cx.stop_propagation();
                            this.close_search(window, cx);
                        }
                    }
                    _ => {}
                }
            }))
            .child(search_icon_el)
            .child(
                div().flex_1().min_w_0().child(
                    Input::new(&self.search_input)
                        .appearance(false)
                        .bordered(false)
                        .focus_bordered(false)
                        .bg(gpui::transparent_black())
                        .px(px(0.0))
                        .small(),
                ),
            );

        if !q_raw.is_empty() {
            search_box = search_box.child(
                div()
                    .id("sidebar-search-clear")
                    .size(px(20.0))
                    .rounded_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .flex_shrink_0()
                    .cursor_pointer()
                    .hover(move |s| s.bg(pal.surface3))
                    .tooltip(move |window, cx| {
                        Tooltip::new(t(lang, "Xoá từ khoá", "Clear search")).build(window, cx)
                    })
                    .on_click(cx.listener(|this, _, window, cx| {
                        cx.stop_propagation();
                        this.clear_search_query(window, cx);
                    }))
                    .child(icon(IconKind::Close, 12.0, pal.muted)),
            );
        }

        let mut top_row = div()
            .w_full()
            .flex()
            .items_center()
            .gap(px(6.0))
            .child(search_box);

        if in_search_mode {
            top_row = top_row.child(
                div()
                    .id("sidebar-search-close")
                    .px(px(9.0))
                    .h(px(32.0))
                    .rounded(px(8.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .flex_shrink_0()
                    .text_size(px(12.5))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(pal.text2)
                    .cursor_pointer()
                    .hover(move |s| s.bg(pal.surface3).text_color(pal.text))
                    .on_click(cx.listener(|this, _, window, cx| {
                        cx.stop_propagation();
                        this.close_search(window, cx);
                    }))
                    .child(t(lang, "Đóng", "Close")),
            );
        } else {
            let st_add = self.store.clone();
            let add_friend_btn = div()
                .id("sidebar-add-friend")
                .size(px(32.0))
                .rounded(px(8.0))
                .flex()
                .items_center()
                .justify_center()
                .flex_shrink_0()
                .cursor_pointer()
                .hover(move |s| s.bg(pal.surface3))
                .tooltip(move |window, cx| {
                    Tooltip::new(t(lang, "Thêm bạn", "Add friend")).build(window, cx)
                })
                .on_click(move |_, _, cx| {
                    cx.stop_propagation();
                    st_add.update(cx, |s, cx| {
                        s.rail_tab = 1;
                        s.contacts_tab = 3;
                        cx.notify();
                    });
                })
                .child(icon(IconKind::UserPlus, 16.0, pal.text2));

            let st_grp = self.store.clone();
            let create_group_btn = div()
                .id("sidebar-create-group")
                .size(px(32.0))
                .rounded(px(8.0))
                .flex()
                .items_center()
                .justify_center()
                .flex_shrink_0()
                .cursor_pointer()
                .hover(move |s| s.bg(pal.surface3))
                .tooltip(move |window, cx| {
                    Tooltip::new(t(lang, "Tạo nhóm chat", "Create group")).build(window, cx)
                })
                .on_click(move |_, _, cx| {
                    cx.stop_propagation();
                    let need_contacts = st_grp.read(cx).friends.is_empty();
                    if need_contacts {
                        social_actions::load_contacts_now(st_grp.clone(), cx);
                    }
                    st_grp.update(cx, |s, cx| {
                        s.create_group_open = true;
                        cx.notify();
                    });
                })
                .child(icon(IconKind::Users, 16.0, pal.text2));

            top_row = top_row.child(add_friend_btn).child(create_group_btn);
        }

        // --- Header tabs (Search scope hoặc Ưu tiên / Khác + Phân loại) ---
        let mut head = div()
            .w_full()
            .flex_shrink_0()
            .px(px(11.0))
            .pt(px(10.0))
            .pb(px(6.0))
            .border_b_1()
            .border_color(pal.line_soft)
            .flex()
            .flex_col()
            .gap(px(8.0))
            .child(top_row);

        if in_search_mode {
            if !q.is_empty() {
                let mut scope_bar = div()
                    .w_full()
                    .flex()
                    .items_center()
                    .gap(px(4.0));
                for (sc_idx, sc_lbl) in [
                    (0usize, t(lang, "Tất cả", "All")),
                    (1, t(lang, "Liên hệ", "Contacts")),
                    (2, t(lang, "Nhóm", "Groups")),
                    (3, t(lang, "Tin nhắn", "Messages")),
                ] {
                    let active = search_scope == sc_idx;
                    let st = self.store.clone();
                    scope_bar = scope_bar.child(
                        div()
                            .id(ElementId::Name(SharedString::from(format!(
                                "search-scope-{sc_idx}"
                            ))))
                            .px(px(10.0))
                            .py(px(5.0))
                            .rounded_full()
                            .bg(if active {
                                pal.accent_soft
                            } else {
                                gpui::transparent_black()
                            })
                            .border_1()
                            .border_color(if active {
                                hexa(pal.accent_rgb, 0.26)
                            } else {
                                gpui::transparent_black()
                            })
                            .text_size(px(12.0))
                            .font_weight(if active {
                                FontWeight::SEMIBOLD
                            } else {
                                FontWeight::MEDIUM
                            })
                            .text_color(if active {
                                if pal.is_dark { hex(0xf3f8ff) } else { pal.accent_fg }
                            } else {
                                pal.muted
                            })
                            .cursor_pointer()
                            .hover(move |s| {
                                if active {
                                    s
                                } else {
                                    s.bg(pal.surface2).text_color(pal.text)
                                }
                            })
                            .on_click(move |_, _, cx| {
                                cx.stop_propagation();
                                st.update(cx, |s, cx| {
                                    s.search_scope = sc_idx;
                                    cx.notify();
                                });
                            })
                            .child(sc_lbl),
                    );
                }
                head = head.child(scope_bar);
            }
        } else {
            let prior_active = !tab_other && !stranger_mode;
            let other_active = tab_other && !stranger_mode;
            let st_p = self.store.clone();
            let mut tab_prior = div()
                .id("side-tab-prior")
                .h(px(28.0))
                .flex()
                .items_center()
                .gap(px(5.0))
                .px(px(11.0))
                .rounded_full()
                .bg(if prior_active {
                    pal.accent_soft
                } else {
                    gpui::transparent_black()
                })
                .border_1()
                .border_color(if prior_active {
                    hexa(pal.accent_rgb, 0.26)
                } else {
                    gpui::transparent_black()
                })
                .text_size(px(12.5))
                .font_weight(if prior_active {
                    FontWeight::SEMIBOLD
                } else {
                    FontWeight::MEDIUM
                })
                .text_color(if prior_active {
                    if pal.is_dark { hex(0xf3f8ff) } else { pal.accent_fg }
                } else {
                    pal.muted
                })
                .cursor_pointer()
                .hover(move |s| {
                    if prior_active {
                        s
                    } else {
                        s.bg(pal.surface2).text_color(pal.text)
                    }
                })
                .on_click(move |_, _, cx| {
                    cx.stop_propagation();
                    st_p.update(cx, |s, cx| {
                        s.side_tab = 0;
                        s.stranger_filter = false;
                        cx.notify();
                    });
                })
                .child(t(lang, "Ưu tiên", "Focused"));
            if unread_prior > 0 {
                tab_prior = tab_prior.child(count_badge(
                    format_tab_unread(unread_prior),
                    pal.badge,
                    hex(0xffffff),
                    true,
                ));
            }

            let st_o = self.store.clone();
            let mut tab_other_btn = div()
                .id("side-tab-other")
                .h(px(28.0))
                .flex()
                .items_center()
                .gap(px(5.0))
                .px(px(11.0))
                .rounded_full()
                .bg(if other_active {
                    pal.accent_soft
                } else {
                    gpui::transparent_black()
                })
                .border_1()
                .border_color(if other_active {
                    hexa(pal.accent_rgb, 0.26)
                } else {
                    gpui::transparent_black()
                })
                .text_size(px(12.5))
                .font_weight(if other_active {
                    FontWeight::SEMIBOLD
                } else {
                    FontWeight::MEDIUM
                })
                .text_color(if other_active {
                    if pal.is_dark { hex(0xf3f8ff) } else { pal.accent_fg }
                } else {
                    pal.muted
                })
                .cursor_pointer()
                .hover(move |s| {
                    if other_active {
                        s
                    } else {
                        s.bg(pal.surface2).text_color(pal.text)
                    }
                })
                .on_click(move |_, _, cx| {
                    cx.stop_propagation();
                    st_o.update(cx, |s, cx| {
                        s.side_tab = 1;
                        s.stranger_filter = false;
                        cx.notify();
                    });
                })
                .child(t(lang, "Khác", "Other"));
            if unread_other > 0 {
                tab_other_btn = tab_other_btn.child(count_badge(
                    format_tab_unread(unread_other),
                    pal.badge,
                    hex(0xffffff),
                    true,
                ));
            }

            let has_active_filter = only_unread || only_groups || active_label.is_some();
            let filter_lit = filter_open || has_active_filter;
            let active_label_obj = active_label.and_then(|lid| labels.iter().find(|l| l.id == lid));
            let (filter_btn_label, active_tint) = if let Some(lb) = active_label_obj {
                (lb.text.clone(), parse_hex_color(&lb.color, pal.accent))
            } else if only_unread && only_groups {
                (t(lang, "Chưa đọc·Nhóm", "Unread·Grp").to_string(), pal.accent)
            } else if only_unread {
                (t(lang, "Chưa đọc", "Unread").to_string(), pal.accent)
            } else if only_groups {
                (t(lang, "Nhóm", "Groups").to_string(), pal.accent)
            } else {
                (t(lang, "Phân loại", "Filter").to_string(), pal.accent)
            };
            let mut active_bg = active_tint;
            active_bg.a = if pal.is_dark { 0.22 } else { 0.14 };
            let mut active_bd = active_tint;
            active_bd.a = 0.44;
            let filter_fg = if has_active_filter {
                if pal.is_dark { hex(0xf3f8ff) } else { active_tint }
            } else if filter_open {
                pal.accent_fg
            } else {
                pal.muted
            };
            let tooltip_text = if has_active_filter {
                if lang.is_en() {
                    format!("Filtering: {filter_btn_label} (click × to clear)")
                } else {
                    format!("Đang lọc: {filter_btn_label} (bấm × để xoá lọc)")
                }
            } else {
                t(lang, "Phân loại & lọc hội thoại", "Filter & labels").to_string()
            };

            let st_f = self.store.clone();
            let st_f_clear = self.store.clone();
            let left_icon_slot: AnyElement = if has_active_filter {
                div()
                    .id("side-filter-quick-clear")
                    .size(px(18.0))
                    .rounded_full()
                    .bg(active_tint)
                    .flex()
                    .items_center()
                    .justify_center()
                    .flex_shrink_0()
                    .cursor_pointer()
                    .tooltip(move |window, cx| {
                        Tooltip::new(t(lang, "Xoá nhanh bộ lọc", "Clear active filter"))
                            .build(window, cx)
                    })
                    .hover(|s| s.opacity(0.82))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(move |_, _, cx| {
                        cx.stop_propagation();
                        st_f_clear.update(cx, |s, cx| {
                            s.only_unread = false;
                            s.only_groups = false;
                            s.label_filter = None;
                            s.side_filter_open = false;
                            cx.notify();
                        });
                    })
                    .child(icon(IconKind::Close, 10.0, hex(0xffffff)))
                    .into_any_element()
            } else {
                div()
                    .size(px(18.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .flex_shrink_0()
                    .child(icon(
                        IconKind::Filter,
                        13.0,
                        if filter_open { pal.accent_fg } else { pal.muted },
                    ))
                    .into_any_element()
            };

            let filter_btn = div()
                .id("side-filter-toggle")
                .w(px(96.0))
                .h(px(28.0))
                .flex_shrink_0()
                .flex()
                .items_center()
                .gap(px(5.0))
                .px(px(6.0))
                .rounded_full()
                .tooltip(move |window, cx| Tooltip::new(tooltip_text.clone()).build(window, cx))
                .bg(if has_active_filter {
                    active_bg
                } else if filter_open {
                    pal.accent_soft
                } else {
                    gpui::transparent_black()
                })
                .border_1()
                .border_color(if has_active_filter {
                    active_bd
                } else if filter_open {
                    hexa(pal.accent_rgb, 0.28)
                } else {
                    gpui::transparent_black()
                })
                .text_size(px(12.0))
                .font_weight(if filter_lit {
                    FontWeight::SEMIBOLD
                } else {
                    FontWeight::MEDIUM
                })
                .text_color(filter_fg)
                .cursor_pointer()
                .hover(move |s| {
                    if has_active_filter {
                        s.opacity(0.92)
                    } else {
                        s.bg(pal.surface2).text_color(pal.text)
                    }
                })
                .on_click(move |_, _, cx| {
                    cx.stop_propagation();
                    st_f.update(cx, |s, cx| {
                        s.side_filter_open = !s.side_filter_open;
                        cx.notify();
                    });
                })
                .child(left_icon_slot)
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .child(filter_btn_label),
                );

            let mut tabs_row = div()
                .w_full()
                .flex()
                .items_center()
                .gap(px(5.0))
                .child(tab_prior)
                .child(tab_other_btn);

            if stranger_mode {
                let st_back = self.store.clone();
                tabs_row = tabs_row.child(
                    div()
                        .id("side-stranger-pill")
                        .flex()
                        .items_center()
                        .gap(px(4.0))
                        .px(px(8.0))
                        .py(px(4.0))
                        .rounded_full()
                        .bg(hexa(0xf59e0b, 0.16))
                        .border_1()
                        .border_color(hexa(0xf59e0b, 0.36))
                        .text_size(px(11.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(pal.amber)
                        .cursor_pointer()
                        .on_click(move |_, _, cx| {
                            cx.stop_propagation();
                            st_back.update(cx, |s, cx| {
                                s.stranger_filter = false;
                                cx.notify();
                            });
                        })
                        .child(t(lang, "Người lạ", "Strangers"))
                        .child("×"),
                );
            }

            tabs_row = tabs_row.child(div().flex_1()).child(filter_btn);
            head = head.child(tabs_row);
        }

        // --- Thân danh sách: Search Mode HOẶC danh sách hội thoại ảo hoá ---
        let body: AnyElement = if in_search_mode {
            let results = self.render_search_results(
                q,
                search_scope,
                &all_threads,
                &label_color_map,
                pal,
                lang,
                cx,
            );
            div()
                .relative()
                .flex_1()
                .min_h(px(0.0))
                .w_full()
                .overflow_hidden()
                .flex()
                .flex_col()
                .child(results)
                .child(vertical_scrollbar_auto(
                    "sidebar-search-scrollbar",
                    &self.search_scroll,
                    pal,
                ))
                .into_any_element()
        } else {
            let mut entries = build_sidebar_entries(
                &visible_pool,
                tab_other,
                stranger_mode,
                only_unread,
                only_groups,
                active_label,
            );
            promote_draft_entries(&mut entries, &draft_timestamps);

            let mut list_col = div().flex_1().min_h_0().w_full().flex().flex_col();

            // Header quay lại khi đang ở bên trong "Tin nhắn từ người lạ"
            if stranger_mode {
                let st_back = self.store.clone();
                let stranger_count = entries.len();
                list_col = list_col.child(
                    div()
                        .id("stranger-back-header")
                        .w_full()
                        .px(px(12.0))
                        .py(px(8.0))
                        .bg(pal.surface)
                        .border_b_1()
                        .border_color(pal.border)
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .cursor_pointer()
                        .hover(move |s| s.bg(pal.surface2))
                        .on_click(move |_, _, cx| {
                            cx.stop_propagation();
                            st_back.update(cx, |s, cx| {
                                s.stranger_filter = false;
                                cx.notify();
                            });
                        })
                        .child(icon(IconKind::ChevronLeft, 16.0, pal.accent_fg))
                        .child(
                            div()
                                .flex_1()
                                .text_size(px(13.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(pal.text)
                                .child(format!(
                                    "{} ({stranger_count})",
                                    t(lang, "Tin nhắn từ người lạ", "Stranger messages")
                                )),
                        ),
                );
            }

            if entries.is_empty() {
                let empty_el = if loading && visible_pool.is_empty() {
                    render_skeleton_rows(7, pal)
                } else {
                    render_threads_empty_state(
                        stranger_mode,
                        tab_other,
                        visible_pool.is_empty(),
                        pal,
                        lang,
                    )
                };
                list_col = list_col.child(empty_el);
            } else {
                let mobile_pad = self.store.read(cx).mobile_layout;
                let real_count = entries.len();
                let item_count = real_count + usize::from(mobile_pad);
                let entries_rc = Rc::new(entries);
                let labels_rc = Rc::new(label_color_map);
                let store_for_list = self.store.clone();
                let active_for_list = active_id.clone();

                let vlist = uniform_list(
                    "sidebar-threads-uniform-list",
                    item_count,
                    move |range, _window, cx| {
                        let mut out = Vec::with_capacity(range.len());
                        for idx in range {
                            if idx >= real_count {
                                out.push(div().w_full().h(px(THREAD_ROW_HEIGHT_PX)).into_any_element());
                                continue;
                            }
                            let Some(entry) = entries_rc.get(idx) else {
                                continue;
                            };
                            match entry {
                                SidebarEntry::Thread(th) => {
                                    let is_active =
                                        active_for_list.as_deref() == Some(th.id.as_str());
                                    let t_labels =
                                        resolve_label_colors(&th.label_ids, &labels_rc);
                                    out.push(render_thread_row(
                                        &store_for_list,
                                        th,
                                        is_active,
                                        &t_labels,
                                        "th",
                                        false,
                                        pal,
                                        lang,
                                        cx,
                                    ));
                                }
                                SidebarEntry::StrangersGroup {
                                    count,
                                    unread,
                                    last_ts,
                                } => {
                                    out.push(render_strangers_group_row(
                                        &store_for_list,
                                        *count,
                                        *unread,
                                        *last_ts,
                                        pal,
                                        lang,
                                    ));
                                }
                            }
                        }
                        out
                    },
                )
                .track_scroll(&self.thread_scroll)
                .flex_1()
                .w_full()
                .h_full();

                let sidebar_scrollbar =
                    vertical_scrollbar("sidebar-threads-scrollbar", &self.thread_scroll, pal);

                list_col = list_col.child(
                    div()
                        .relative()
                        .flex_1()
                        .min_h(px(0.0))
                        .w_full()
                        .overflow_hidden()
                        .child(vlist)
                        .child(sidebar_scrollbar),
                );
            }

            list_col.into_any_element()
        };

        div()
            .relative()
            .flex_1()
            .min_h_0()
            .w_full()
            .flex()
            .flex_col()
            .child(head)
            .child(body)
            .into_any_element()
    }

    #[allow(clippy::too_many_arguments)]
    fn render_search_results(
        &mut self,
        q: String,
        scope: usize,
        all: &[api::Thread],
        label_color_map: &HashMap<i64, String>,
        pal: Palette,
        lang: Lang,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (
            friends,
            active_msg_filter,
            recent_ids,
            unlocked_hidden,
            active_id,
            global_hits,
            global_limit,
            pin_query_matches,
            pin_matched_tids,
        ) = {
            let s = self.store.read(cx);
            let pq_ok = is_four_digit_pin(&q) && s.pin_check_query.trim() == q;
            (
                s.friends.clone(),
                s.search_msg_filter,
                s.recent_searches.clone(),
                s.unlocked_hidden.clone(),
                s.active.clone(),
                s.global_msg_search_hits.clone(),
                s.global_msg_search_limit.max(20),
                pq_ok,
                if pq_ok {
                    s.pin_matched_tids.clone()
                } else {
                    HashSet::new()
                },
            )
        };

        let is_unlocked = |tid: &str| unlocked_hidden.contains(tid);
        let hidden_uids: HashSet<String> = all
            .iter()
            .filter(|th| th.hidden && !is_unlocked(&th.id))
            .map(|th| th.id.clone())
            .collect();

        let mut scroll = div()
            .id("sidebar-search-scroll")
            .flex_1()
            .min_h_0()
            .w_full()
            .overflow_y_scroll()
            .track_scroll(&self.search_scroll)
            .flex()
            .flex_col()
            .pb(px(if self.store.read(cx).mobile_layout { 88.0 } else { 14.0 }));

        // --- Trường hợp 1: Chưa nhập từ khoá -> Lọc nhanh (Nhắc bạn / Biểu cảm) & Tìm gần đây ---
        if q.is_empty() {
            self.search_quick_targets.clear();
            self.search_cursor = 0;
            let mentions_on = active_msg_filter == Some("mentions");
            let reacts_on = active_msg_filter == Some("reactions");

            let filter_section = div()
                .w_full()
                .px(px(12.0))
                .py(px(10.0))
                .border_b_1()
                .border_color(pal.border)
                .flex()
                .flex_col()
                .gap(px(8.0))
                .child(section_title(t(lang, "Lọc tin nhắn", "Filter messages"), pal))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .child(
                            div()
                                .id("search-quick-mentions")
                                .px(px(10.0))
                                .py(px(5.0))
                                .rounded_full()
                                .bg(if mentions_on {
                                    pal.accent_soft
                                } else {
                                    pal.surface2
                                })
                                .border_1()
                                .border_color(if mentions_on {
                                    pal.accent
                                } else {
                                    pal.border
                                })
                                .text_size(px(12.0))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(if mentions_on {
                                    pal.accent_fg
                                } else {
                                    pal.text2
                                })
                                .cursor_pointer()
                                .hover(move |s| s.bg(pal.surface3))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    cx.stop_propagation();
                                    let cur = this.store.read(cx).search_msg_filter;
                                    let next = if cur == Some("mentions") {
                                        None
                                    } else {
                                        Some("mentions")
                                    };
                                    this.trigger_global_msg_filter(next, cx);
                                }))
                                .child(t(lang, "Nhắc bạn", "Mentions")),
                        )
                        .child(
                            div()
                                .id("search-quick-reactions")
                                .px(px(10.0))
                                .py(px(5.0))
                                .rounded_full()
                                .bg(if reacts_on {
                                    pal.accent_soft
                                } else {
                                    pal.surface2
                                })
                                .border_1()
                                .border_color(if reacts_on {
                                    pal.accent
                                } else {
                                    pal.border
                                })
                                .text_size(px(12.0))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(if reacts_on {
                                    pal.accent_fg
                                } else {
                                    pal.text2
                                })
                                .cursor_pointer()
                                .hover(move |s| s.bg(pal.surface3))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    cx.stop_propagation();
                                    let cur = this.store.read(cx).search_msg_filter;
                                    let next = if cur == Some("reactions") {
                                        None
                                    } else {
                                        Some("reactions")
                                    };
                                    this.trigger_global_msg_filter(next, cx);
                                }))
                                .child(t(lang, "Biểu cảm", "Reactions")),
                        ),
                );

            if let Some(mode) = active_msg_filter {
                scroll = scroll.child(filter_section);
                let visible_filtered: Vec<&(String, api::Message)> = global_hits
                    .iter()
                    .filter(|(tid, _)| is_unlocked(tid) || !hidden_uids.contains(tid))
                    .collect();
                let title_lbl = if mode == "mentions" {
                    format!(
                        "{} ({})",
                        t(lang, "Tin nhắn nhắc bạn", "Messages mentioning you"),
                        visible_filtered.len()
                    )
                } else {
                    format!(
                        "{} ({})",
                        t(lang, "Tin nhắn có biểu cảm", "Messages with reactions"),
                        visible_filtered.len()
                    )
                };
                scroll = scroll.child(div().px(px(12.0)).pt(px(10.0)).pb(px(4.0)).child(section_title(title_lbl, pal)));

                if self.search_loading && visible_filtered.is_empty() {
                    scroll = scroll.child(render_skeleton_rows(4, pal));
                } else if visible_filtered.is_empty() {
                    scroll = scroll.child(centered_note(
                        t(
                            lang,
                            "Chưa có tin nhắn phù hợp trong bộ nhớ cục bộ",
                            "No matching messages in local cache",
                        ),
                        pal,
                    ));
                } else {
                    let shown_n = global_limit.min(visible_filtered.len());
                    for (i, (tid, msg)) in visible_filtered.iter().take(shown_n).enumerate() {
                        scroll = scroll.child(self.render_msg_search_hit_row(
                            i,
                            tid,
                            msg,
                            all,
                            true,
                            pal,
                            lang,
                            cx,
                        ));
                    }
                    if shown_n < visible_filtered.len() {
                        let remain = visible_filtered.len() - shown_n;
                        scroll = scroll.child(self.render_load_more_hits_btn(
                            shown_n,
                            visible_filtered.len(),
                            remain,
                            pal,
                            lang,
                        ));
                    }
                }
                return scroll.into_any_element();
            }

            // Tìm gần đây: chỉ hiển thị các hội thoại người dùng thực sự từng tìm
            // (ẩn hoàn toàn hội thoại ẩn chưa mở khoá, không tự chèn hội thoại vừa có tin mới).
            let recents = resolve_recent_search_threads(&recent_ids, all);

            let mut hdr = div()
                .px(px(12.0))
                .pt(px(10.0))
                .pb(px(4.0))
                .flex()
                .items_center()
                .justify_between()
                .child(section_title(t(lang, "Tìm gần đây", "Recent"), pal));
            if !recents.is_empty() {
                hdr = hdr.child(
                    div()
                        .id("sr-recent-clear-all")
                        .px(px(6.0))
                        .py(px(2.0))
                        .rounded(px(5.0))
                        .text_size(px(11.5))
                        .text_color(pal.muted)
                        .cursor_pointer()
                        .hover(move |s| s.bg(pal.surface2).text_color(pal.text))
                        .on_click(cx.listener(|this, _, _, cx| {
                            cx.stop_propagation();
                            this.store.update(cx, |s, cx| {
                                clear_recent_searches(s);
                                cx.notify();
                            });
                        }))
                        .child(t(lang, "Xoá tất cả", "Clear all")),
                );
            }
            scroll = scroll.child(hdr);

            if recents.is_empty() {
                scroll = scroll.child(centered_note(
                    t(
                        lang,
                        "Nhập tên, SĐT hoặc nội dung tin nhắn để tìm",
                        "Enter a name, phone number, or message text to search",
                    ),
                    pal,
                ));
            } else {
                for th in recents {
                    let tid = th.id.clone();
                    let mcount = th.member;
                    let av = render_avatar(
                        &self.store,
                        &th.avatar,
                        &th.name,
                        34.0,
                        false,
                        pal,
                        cx,
                    );
                    let mut av_box = div().relative().flex_shrink_0().child(av);
                    if th.group && mcount > 0 {
                        av_box = av_box.child(
                            div()
                                .absolute()
                                .bottom(px(-2.0))
                                .right(px(-3.0))
                                .px(px(4.0))
                                .py(px(1.0))
                                .rounded_full()
                                .bg(pal.surface3)
                                .border_1()
                                .border_color(pal.bg2)
                                .text_size(px(9.5))
                                .font_weight(FontWeight::BOLD)
                                .text_color(pal.text2)
                                .child(mcount.to_string()),
                        );
                    }

                    let tid_rm = th.id.clone();
                    scroll = scroll.child(
                        div()
                            .id(ElementId::Name(SharedString::from(format!(
                                "sr-recent-{}",
                                th.id
                            ))))
                            .w_full()
                            .px(px(12.0))
                            .py(px(7.0))
                            .flex()
                            .items_center()
                            .gap(px(10.0))
                            .cursor_pointer()
                            .hover(move |s| s.bg(pal.surface2))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                cx.stop_propagation();
                                let tid_sel = tid.clone();
                                this.store.update(cx, |s, _| {
                                    push_recent_search(s, tid_sel.clone());
                                });
                                this.close_search(window, cx);
                                chat_actions::select_thread(this.store.clone(), tid_sel, cx);
                            }))
                            .child(av_box)
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_size(px(13.0))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(pal.text)
                                    .truncate()
                                    .child(th.name.clone()),
                            )
                            .child(
                                div()
                                    .id(ElementId::Name(SharedString::from(format!(
                                        "sr-recent-rm-{}",
                                        th.id
                                    ))))
                                    .size(px(22.0))
                                    .rounded_full()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .flex_shrink_0()
                                    .cursor_pointer()
                                    .hover(move |s| s.bg(pal.surface3))
                                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                        cx.stop_propagation()
                                    })
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        cx.stop_propagation();
                                        let id_del = tid_rm.clone();
                                        this.store.update(cx, |s, cx| {
                                            remove_recent_search(s, &id_del);
                                            cx.notify();
                                        });
                                    }))
                                    .child(icon(IconKind::Close, 11.5, pal.muted)),
                            ),
                    );
                }
            }

            scroll = scroll.child(filter_section);
            return scroll.into_any_element();
        }

        // --- Trường hợp 2: Có từ khoá tìm kiếm ---
        // QUY TẮC RIÊNG TƯ ZALO:
        // - Hội thoại ẩn KHÔNG BAO GIỜ hiện trong tìm kiếm hội thoại / bạn bè / tin nhắn
        //   trừ khi đã nằm trong `store.unlocked_hidden`.
        // - Gõ đúng mã PIN 4 chữ số → kết quả Argon2id chạy nền (`schedule_pin_search_verify`)
        //   được đọc tức thì ở 120Hz qua `s.pin_check_query` & `s.pin_matched_tids` → hiện mục riêng `Hội thoại ẩn (N)`.
        let pin_unlock_matches: Vec<&api::Thread> = if pin_query_matches {
            all.iter()
                .filter(|th| {
                    th.hidden
                        && th.pin_protected
                        && !is_unlocked(&th.id)
                        && pin_matched_tids.contains(&th.id)
                })
                .collect()
        } else {
            Vec::new()
        };

        let mut matched_threads: Vec<&api::Thread> = if scope != 3 {
            all.iter()
                .filter(|th| thread_matches_search_query(th, &q, true))
                .filter(|th| match scope {
                    1 => !th.group,
                    2 => th.group,
                    _ => true,
                })
                .filter(|th| !th.hidden || is_unlocked(&th.id))
                .collect()
        } else {
            Vec::new()
        };
        matched_threads.sort_by_key(|th| search_thread_rank(th, &q));

        let q_fold = fold_vi_search(&q);
        let matched_friends: Vec<&api::FriendItem> = if scope == 0 || scope == 1 {
            friends
                .iter()
                .filter(|f| {
                    (fold_vi_search(&f.name).contains(&q_fold)
                        || (!f.zalo_name.is_empty()
                            && fold_vi_search(&f.zalo_name).contains(&q_fold))
                        || f.uid.contains(&q))
                        && !matched_threads.iter().any(|th| th.id == f.uid)
                        && !hidden_uids.contains(&f.uid)
                })
                .take(10)
                .collect()
        } else {
            Vec::new()
        };

        let matched_msgs: Vec<&(String, api::Message)> = if scope == 0 || scope == 3 {
            global_hits
                .iter()
                .filter(|(tid, _)| is_unlocked(tid) || !hidden_uids.contains(tid))
                .collect()
        } else {
            Vec::new()
        };

        let msg_total = matched_msgs.len();
        let msg_shown = global_limit.min(msg_total);
        let has_more_msgs = msg_shown < msg_total;

        let phone_candidate = if scope == 0 || scope == 1 {
            looks_like_phone_query(&q)
        } else {
            None
        };

        let nothing = matched_threads.is_empty()
            && matched_friends.is_empty()
            && matched_msgs.is_empty()
            && pin_unlock_matches.is_empty()
            && phone_candidate.is_none()
            && !self.search_loading;

        // 0) Tìm tài khoản Zalo qua số điện thoại chính thức (`/api/friend/profile/get`, #33)
        if let Some(phone_digits) = phone_candidate {
            let searched_same = self.phone_lookup_query == phone_digits;
            let mut phone_sec = div()
                .flex_shrink_0()
                .px(px(12.0))
                .pt(px(10.0))
                .pb(px(8.0))
                .border_b_1()
                .border_color(pal.border)
                .flex()
                .flex_col()
                .gap(px(6.0))
                .child(section_title(
                    t(lang, "Tìm qua số điện thoại", "Find by phone number"),
                    pal,
                ));

            if searched_same && self.phone_lookup_loading {
                phone_sec = phone_sec.child(
                    div()
                        .px(px(10.0))
                        .py(px(8.0))
                        .rounded(px(10.0))
                        .bg(pal.surface2)
                        .text_size(px(12.5))
                        .text_color(pal.muted)
                        .child(t(
                            lang,
                            "Đang tìm tài khoản Zalo…",
                            "Looking up Zalo account…",
                        )),
                );
            } else if searched_same && self.phone_lookup_result.is_some() {
                if let Some(ref u) = self.phone_lookup_result {
                    let uid_card = u.uid.clone();
                    let name_card = if u.name.trim().is_empty() {
                        u.zalo_name.clone()
                    } else {
                        u.name.clone()
                    };
                    let av_card = u.avatar.clone();
                    let av = render_avatar(
                        &self.store,
                        &av_card,
                        &name_card,
                        38.0,
                        u.online,
                        pal,
                        cx,
                    );
                    let uid_chat = uid_card.clone();
                    let name_chat = name_card.clone();
                    let av_chat = av_card.clone();
                    let st_card = self.store.clone();
                    let st_chat = self.store.clone();
                    let sub_lbl = if u.is_friend {
                        t(lang, "Bạn bè", "Friend")
                    } else {
                        t(lang, "Người dùng Zalo", "Zalo user")
                    };
                    phone_sec = phone_sec.child(
                        div()
                            .id("sr-phone-result")
                            .w_full()
                            .px(px(10.0))
                            .py(px(8.0))
                            .rounded(px(10.0))
                            .bg(pal.surface2)
                            .border_1()
                            .border_color(pal.border)
                            .flex()
                            .items_center()
                            .gap(px(10.0))
                            .cursor_pointer()
                            .hover(move |s| s.bg(pal.surface3))
                            .on_click(move |_, _, cx| {
                                cx.stop_propagation();
                                st_card.update(cx, |s, cx| {
                                    s.person_card = Some(api::GroupMember {
                                        uid: uid_card.clone(),
                                        global: String::new(),
                                        name: name_card.clone(),
                                        avatar: av_card.clone(),
                                        admin: false,
                                    });
                                    cx.notify();
                                });
                            })
                            .child(av)
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .gap(px(2.0))
                                    .child(
                                        div()
                                            .text_size(px(13.0))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(pal.text)
                                            .truncate()
                                            .child(name_chat.clone()),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(11.5))
                                            .text_color(pal.muted)
                                            .truncate()
                                            .child(sub_lbl),
                                    ),
                            )
                            .child(
                                div()
                                    .id("sr-phone-chat-btn")
                                    .px(px(9.0))
                                    .py(px(5.0))
                                    .rounded(px(7.0))
                                    .bg(pal.accent_soft)
                                    .border_1()
                                    .border_color(pal.accent)
                                    .text_size(px(11.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(pal.accent_fg)
                                    .cursor_pointer()
                                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                        cx.stop_propagation()
                                    })
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        cx.stop_propagation();
                                        let uid_open = uid_chat.clone();
                                        api::seed_user_mini(&uid_open, "", &name_chat, &av_chat);
                                        this.close_search(window, cx);
                                        social_actions::open_direct_chat(
                                            st_chat.clone(),
                                            uid_open,
                                            cx,
                                        );
                                    }))
                                    .child(t(lang, "Nhắn tin", "Message")),
                            ),
                    );
                }
            } else {
                let digits_go = phone_digits.clone();
                let label = if lang.is_en() {
                    format!("Search Zalo account for \"{q}\"")
                } else {
                    format!("Tìm tài khoản Zalo cho số \"{q}\"")
                };
                phone_sec = phone_sec.child(
                    div()
                        .id("sr-phone-lookup-btn")
                        .w_full()
                        .px(px(10.0))
                        .py(px(8.0))
                        .rounded(px(10.0))
                        .bg(pal.accent_soft)
                        .border_1()
                        .border_color(hexa(pal.accent_rgb, 0.28))
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .cursor_pointer()
                        .hover(move |s| s.bg(pal.surface3))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.trigger_sidebar_phone_lookup(digits_go.clone(), cx);
                        }))
                        .child(icon(IconKind::Phone, 15.0, pal.accent_fg))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_size(px(12.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(pal.accent_fg)
                                .truncate()
                                .child(label),
                        )
                        .child(icon(IconKind::ChevronRight, 12.0, pal.accent_fg)),
                );
                if searched_same && !self.phone_lookup_error.is_empty() {
                    phone_sec = phone_sec.child(
                        div()
                            .px(px(4.0))
                            .text_size(px(11.5))
                            .text_color(pal.danger)
                            .child(self.phone_lookup_error.clone()),
                    );
                }
            }
            scroll = scroll.child(phone_sec);
        }

        // 1) Mục ưu tiên nếu vừa nhập đúng PIN 4 số: Hội thoại ẩn (N)
        if !pin_unlock_matches.is_empty() {
            scroll = scroll.child(
                div()
                    .flex_shrink_0()
                    .px(px(12.0))
                    .pt(px(10.0))
                    .pb(px(4.0))
                    .child(section_title(
                        format!(
                            "{} ({})",
                            t(lang, "Hội thoại ẩn", "Hidden conversations"),
                            pin_unlock_matches.len()
                        ),
                        pal,
                    )),
            );

            for th in pin_unlock_matches {
                let tid = th.id.clone();
                let av = render_avatar(
                    &self.store,
                    &th.avatar,
                    &th.name,
                    40.0,
                    false,
                    pal,
                    cx,
                );
                scroll = scroll.child(
                    div()
                        .id(ElementId::Name(SharedString::from(format!(
                            "sr-pin-{}",
                            th.id
                        ))))
                        .w_full()
                        .flex_shrink_0()
                        .px(px(12.0))
                        .py(px(9.0))
                        .flex()
                        .items_center()
                        .gap(px(10.0))
                        .bg(hexa(0xf59e0b, if pal.is_dark { 0.08 } else { 0.07 }))
                        .border_b_1()
                        .border_color(pal.border)
                        .cursor_pointer()
                        .hover(move |s| {
                            s.bg(hexa(0xf59e0b, if pal.is_dark { 0.16 } else { 0.14 }))
                        })
                        .on_click(cx.listener(move |this, _, window, cx| {
                            cx.stop_propagation();
                            let tid_unlock = tid.clone();
                            this.store.update(cx, |s, cx| {
                                s.unlocked_hidden.insert(tid_unlock.clone());
                                cx.notify();
                            });
                            this.close_search(window, cx);
                            chat_actions::select_thread(this.store.clone(), tid_unlock, cx);
                        }))
                        .child(av)
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .gap(px(3.0))
                                .child(
                                    div()
                                        .w_full()
                                        .flex()
                                        .items_center()
                                        .justify_between()
                                        .gap(px(6.0))
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .text_size(px(13.5))
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(pal.text)
                                                .truncate()
                                                .child(th.name.clone()),
                                        )
                                        .child(pill_badge(
                                            t(lang, "Đã ẩn", "Hidden"),
                                            hexa(0xf59e0b, 0.22),
                                            pal.amber,
                                        )),
                                )
                                .child(
                                    div()
                                        .text_size(px(11.5))
                                        .text_color(pal.muted)
                                        .truncate()
                                        .child(t(
                                            lang,
                                            "Đang xem — rời hội thoại là phải nhập mã lại",
                                            "Unlocked temporarily — PIN required again after leaving",
                                        )),
                                ),
                        ),
                );
            }
        }

        if nothing {
            let msg = if lang.is_en() {
                format!("No results found for \"{q}\"")
            } else {
                format!("Không tìm thấy kết quả cho \"{q}\"")
            };
            scroll = scroll.child(centered_note(msg, pal));
            return scroll.into_any_element();
        }

        // Cập nhật danh sách mục tiêu chọn nhanh bằng phím mũi tên Lên/Xuống + Enter.
        let mut quick_targets: Vec<(String, bool)> = Vec::new();
        for th in matched_threads.iter().take(30) {
            quick_targets.push((th.id.clone(), false));
        }
        for f in &matched_friends {
            quick_targets.push((f.uid.clone(), true));
        }
        self.search_quick_targets = quick_targets;
        if self.search_quick_targets.is_empty() {
            self.search_cursor = 0;
        } else if self.search_cursor >= self.search_quick_targets.len() {
            self.search_cursor = self.search_quick_targets.len() - 1;
        }
        let kb_cursor = self.search_cursor;
        let mut quick_idx = 0usize;

        // 2) Hội thoại khớp
        if !matched_threads.is_empty() {
            scroll = scroll.child(
                div()
                    .flex_shrink_0()
                    .px(px(12.0))
                    .pt(px(10.0))
                    .pb(px(4.0))
                    .child(section_title(
                        format!(
                            "{} ({})",
                            t(lang, "Hội thoại", "Conversations"),
                            matched_threads.len()
                        ),
                        pal,
                    )),
            );
            for th in matched_threads.iter().take(30) {
                let is_active =
                    quick_idx == kb_cursor || active_id.as_deref() == Some(th.id.as_str());
                quick_idx += 1;
                let t_labels = resolve_label_colors(&th.label_ids, label_color_map);
                let row = render_thread_row(
                    &self.store,
                    th,
                    is_active,
                    &t_labels,
                    "sr-th",
                    true,
                    pal,
                    lang,
                    cx,
                );
                scroll = scroll.child(row);
            }
        }

        // 3) Bạn bè khớp
        if !matched_friends.is_empty() {
            scroll = scroll.child(
                div()
                    .flex_shrink_0()
                    .px(px(12.0))
                    .pt(px(10.0))
                    .pb(px(4.0))
                    .child(section_title(
                        format!(
                            "{} ({})",
                            t(lang, "Bạn bè", "Friends"),
                            matched_friends.len()
                        ),
                        pal,
                    )),
            );
            for f in matched_friends {
                let is_kb_sel = quick_idx == kb_cursor;
                quick_idx += 1;
                let uid = f.uid.clone();
                let av = render_avatar(
                    &self.store,
                    &f.avatar,
                    &f.name,
                    38.0,
                    f.online,
                    pal,
                    cx,
                );
                let sub = if f.status.trim().is_empty() {
                    t(lang, "Bạn bè", "Friend").to_string()
                } else {
                    f.status.clone()
                };
                scroll = scroll.child(
                    div()
                        .id(ElementId::Name(SharedString::from(format!(
                            "sr-friend-{}",
                            f.uid
                        ))))
                        .w_full()
                        .flex_shrink_0()
                        .px(px(12.0))
                        .py(px(8.0))
                        .flex()
                        .items_center()
                        .gap(px(10.0))
                        .when(is_kb_sel, |el| el.bg(pal.accent_soft))
                        .cursor_pointer()
                        .hover(move |s| s.bg(pal.surface2))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            cx.stop_propagation();
                            let uid_open = uid.clone();
                            this.store.update(cx, |s, _| {
                                push_recent_search(s, uid_open.clone());
                            });
                            this.close_search(window, cx);
                            social_actions::open_direct_chat(this.store.clone(), uid_open, cx);
                        }))
                        .child(av)
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .gap(px(2.0))
                                .child(
                                    div()
                                        .text_size(px(13.5))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(pal.text)
                                        .truncate()
                                        .child(f.name.clone()),
                                )
                                .child(
                                    div()
                                        .text_size(px(12.0))
                                        .text_color(pal.muted)
                                        .truncate()
                                        .child(sub),
                                ),
                        ),
                );
            }
        }

        // 4) Tin nhắn toàn cục khớp (tải nền + phân lô 20)
        if scope == 0 || scope == 3 {
            if self.search_loading && matched_msgs.is_empty() {
                scroll = scroll.child(
                    div()
                        .flex_shrink_0()
                        .px(px(12.0))
                        .pt(px(10.0))
                        .pb(px(4.0))
                        .child(section_title(
                            t(lang, "Đang tìm tin nhắn…", "Searching messages…"),
                            pal,
                        )),
                );
            } else if !matched_msgs.is_empty() {
                scroll = scroll.child(
                    div()
                        .flex_shrink_0()
                        .px(px(12.0))
                        .pt(px(10.0))
                        .pb(px(4.0))
                        .child(section_title(
                            format!("{} ({msg_total})", t(lang, "Tin nhắn", "Messages")),
                            pal,
                        )),
                );
                for (i, (tid, msg)) in matched_msgs.iter().take(msg_shown).enumerate() {
                    scroll = scroll.child(self.render_msg_search_hit_row(
                        i,
                        tid,
                        msg,
                        all,
                        false,
                        pal,
                        lang,
                        cx,
                    ));
                }
                if has_more_msgs {
                    let remain = msg_total - msg_shown;
                    scroll = scroll.child(self.render_load_more_hits_btn(
                        msg_shown,
                        msg_total,
                        remain,
                        pal,
                        lang,
                    ));
                }
            }
        }

        scroll.into_any_element()
    }

    #[allow(clippy::too_many_arguments)]
    fn render_msg_search_hit_row(
        &self,
        idx: usize,
        tid: &str,
        msg: &api::Message,
        all: &[api::Thread],
        include_reacts: bool,
        pal: Palette,
        lang: Lang,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let tinfo = all.iter().find(|x| x.id == tid);
        let tname = tinfo
            .map(|x| x.name.clone())
            .unwrap_or_else(|| tid.to_string());
        let tavatar = tinfo.map(|x| x.avatar.clone()).unwrap_or_default();
        let ttime = fmt_rel_time(msg.ts, lang);

        let react_prefix = if include_reacts {
            msg.reactions
                .iter()
                .take(3)
                .map(|r| r.emoji.as_str())
                .collect::<Vec<_>>()
                .join(" ")
        } else {
            String::new()
        };
        let body_text = if msg.text.trim().is_empty() {
            t(lang, "[Nội dung]", "[Content]").to_string()
        } else {
            msg.text.clone()
        };
        let snippet = if !react_prefix.is_empty() {
            format!("{react_prefix} · {body_text}")
        } else {
            body_text
        };

        let av = render_avatar(&self.store, &tavatar, &tname, 38.0, false, pal, cx);
        let tid_owned = tid.to_string();
        let mid = msg.id.clone();
        let cid = msg.cli_id.clone();
        let ts = msg.ts;

        div()
            .id(ElementId::Name(SharedString::from(format!(
                "sr-msg-{idx}-{tid}-{ts}"
            ))))
            .w_full()
            .flex_shrink_0()
            .px(px(12.0))
            .py(px(8.0))
            .flex()
            .items_center()
            .gap(px(10.0))
            .cursor_pointer()
            .hover(move |s| s.bg(pal.surface2))
            .on_click(cx.listener(move |this, _, window, cx| {
                cx.stop_propagation();
                let tid_sel = tid_owned.clone();
                let mid2 = mid.clone();
                let cid2 = cid.clone();
                this.store.update(cx, |s, _| {
                    push_recent_search(s, tid_sel.clone());
                });
                this.close_search(window, cx);
                chat_actions::select_thread_for_jump(this.store.clone(), tid_sel, cx);
                let st_jump = this.store.clone();
                cx.spawn(async move |_this, cx: &mut AsyncApp| {
                    cx.background_executor()
                        .timer(Duration::from_millis(100))
                        .await;
                    cx.update(|cx| {
                        chat_actions::jump_to(st_jump, mid2, cid2, ts, cx);
                    });
                })
                .detach();
            }))
            .child(av)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(6.0))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_size(px(13.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(pal.text)
                                    .truncate()
                                    .child(tname),
                            )
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .text_size(px(11.0))
                                    .text_color(pal.faint)
                                    .child(ttime),
                            ),
                    )
                    .child(
                        div().w_full().flex().items_center().child(
                            render_inline_preview_text(
                                &self.store,
                                &snippet,
                                12.0,
                                pal.muted,
                                FontWeight::NORMAL,
                                cx,
                            ),
                        ),
                    ),
            )
            .into_any_element()
    }

    fn render_load_more_hits_btn(
        &self,
        shown: usize,
        total: usize,
        remain: usize,
        pal: Palette,
        lang: Lang,
    ) -> AnyElement {
        let lbl = if lang.is_en() {
            format!("Load more ({remain} left · {shown}/{total})")
        } else {
            format!("Tải thêm ({remain} còn lại · {shown}/{total})")
        };
        let st = self.store.clone();
        div()
            .flex_shrink_0()
            .px(px(12.0))
            .py(px(8.0))
            .child(
                div()
                    .id("search-load-more-msgs")
                    .w_full()
                    .py(px(7.0))
                    .rounded(px(8.0))
                    .bg(pal.surface2)
                    .border_1()
                    .border_color(pal.border)
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(12.0))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(pal.accent_fg)
                    .cursor_pointer()
                    .hover(move |s| s.bg(pal.surface3))
                    .on_click(move |_, _, cx| {
                        cx.stop_propagation();
                        st.update(cx, |s, cx| {
                            s.global_msg_search_limit = s.global_msg_search_limit.saturating_add(20);
                            cx.notify();
                        });
                    })
                    .child(lbl),
            )
            .into_any_element()
    }

    // -----------------------------------------------------------------------
    // Rail Tab 1: Danh bạ / Bạn bè (Contacts Sidebar)
    // -----------------------------------------------------------------------

    fn render_contacts_sidebar(
        &self,
        pal: Palette,
        lang: Lang,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (tab, friends_count, groups_count, incoming_count, sent_count, loading) = {
            let s = self.store.read(cx);
            (
                s.contacts_tab,
                s.friends.len(),
                s.threads.iter().filter(|th| th.group).count(),
                s.incoming_reqs.iter().filter(|r| r.incoming).count(),
                s.sent_reqs.len(),
                s.friends_loading || s.reqs_loading,
            )
        };

        let st_ref = self.store.clone();
        let header = div()
            .w_full()
            .px(px(14.0))
            .py(px(12.0))
            .border_b_1()
            .border_color(pal.border)
            .flex()
            .items_center()
            .justify_between()
            .gap(px(8.0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(9.0))
                    .min_w_0()
                    .child(icon(IconKind::Users, 18.0, pal.accent_fg))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .min_w_0()
                            .child(
                                div()
                                    .text_size(px(15.0))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(pal.text)
                                    .child(t(lang, "Danh bạ", "Contacts")),
                            )
                            .child(
                                div()
                                    .text_size(px(11.5))
                                    .text_color(pal.muted)
                                    .child(format!(
                                        "{friends_count} {} · {groups_count} {}",
                                        t(lang, "bạn bè", "friends"),
                                        t(lang, "nhóm", "groups")
                                    )),
                            ),
                    ),
            )
            .child(
                div()
                    .id("contacts-side-refresh")
                    .size(px(30.0))
                    .rounded(px(8.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .hover(move |s| s.bg(pal.surface3))
                    .on_click(move |_, _, cx| {
                        cx.stop_propagation();
                        if !loading {
                            social_actions::load_contacts_force(st_ref.clone(), cx);
                        }
                    })
                    .child(icon(
                        IconKind::Refresh,
                        15.0,
                        if loading { pal.accent_fg } else { pal.text2 },
                    )),
            );

        let nav_item = |id: &'static str,
                        idx: usize,
                        kind: IconKind,
                        label: &'static str,
                        badge: Option<(String, bool)>| {
            let active = tab == idx;
            let st = self.store.clone();
            let mut row = div()
                .id(id)
                .w_full()
                .px(px(12.0))
                .py(px(10.0))
                .rounded(px(9.0))
                .bg(if active {
                    pal.accent_soft
                } else {
                    gpui::transparent_black()
                })
                .flex()
                .items_center()
                .gap(px(10.0))
                .cursor_pointer()
                .hover(move |s| {
                    if active {
                        s
                    } else {
                        s.bg(pal.surface2)
                    }
                })
                .on_click(move |_, _, cx| {
                    cx.stop_propagation();
                    st.update(cx, |s, cx| {
                        s.contacts_tab = idx;
                        if s.compact_layout || s.collapsed_drawer_open {
                            s.compact_sidebar_open = false;
                            s.collapsed_drawer_open = false;
                        }
                        cx.notify();
                    });
                    if idx == 0 {
                        social_actions::load_contacts_now(st.clone(), cx);
                    } else if idx == 2 {
                        social_actions::load_friend_requests_now(st.clone(), cx);
                    }
                })
                .child(icon(
                    kind,
                    17.0,
                    if active { pal.accent_fg } else { pal.text2 },
                ))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_size(px(13.0))
                        .font_weight(if active {
                            FontWeight::SEMIBOLD
                        } else {
                            FontWeight::MEDIUM
                        })
                        .text_color(if active { pal.accent_fg } else { pal.text })
                        .truncate()
                        .child(label),
                );
            if let Some((txt, is_red)) = badge {
                row = row.child(count_badge(
                    txt,
                    if is_red { pal.badge } else { pal.surface3 },
                    if is_red { hex(0xffffff) } else { pal.muted },
                    is_red,
                ));
            }
            row
        };

        let req_badge = if incoming_count > 0 {
            Some((incoming_count.to_string(), true))
        } else if sent_count > 0 {
            Some((sent_count.to_string(), false))
        } else {
            None
        };

        let st_grp = self.store.clone();
        let create_group_btn = div()
            .id("contacts-side-create-group")
            .w_full()
            .py(px(9.0))
            .rounded(px(9.0))
            .bg(pal.accent)
            .flex()
            .items_center()
            .justify_center()
            .gap(px(6.0))
            .text_size(px(13.0))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(pal.accent_ink)
            .cursor_pointer()
            .hover(move |s| s.bg(pal.accent2))
            .on_click(move |_, _, cx| {
                cx.stop_propagation();
                if st_grp.read(cx).friends.is_empty() {
                    social_actions::load_contacts_now(st_grp.clone(), cx);
                }
                st_grp.update(cx, |s, cx| {
                    s.create_group_open = true;
                    cx.notify();
                });
            })
            .child(icon(IconKind::Plus, 15.0, pal.accent_ink))
            .child(t(lang, "Tạo nhóm mới", "Create new group"));

        div()
            .flex_1()
            .min_h_0()
            .w_full()
            .flex()
            .flex_col()
            .child(header)
            .child(
                div()
                    .flex_1()
                    .p(px(10.0))
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .child(nav_item(
                        "cnav-friends",
                        0,
                        IconKind::Users,
                        t(lang, "Danh sách bạn bè", "Friends list"),
                        (friends_count > 0).then(|| (friends_count.to_string(), false)),
                    ))
                    .child(nav_item(
                        "cnav-groups",
                        1,
                        IconKind::Chat,
                        t(lang, "Danh sách nhóm", "Groups list"),
                        (groups_count > 0).then(|| (groups_count.to_string(), false)),
                    ))
                    .child(nav_item(
                        "cnav-requests",
                        2,
                        IconKind::UserPlus,
                        t(lang, "Lời mời kết bạn", "Friend requests"),
                        req_badge,
                    ))
                    .child(nav_item(
                        "cnav-search-phone",
                        3,
                        IconKind::Search,
                        t(lang, "Tìm & Thêm bạn (SĐT)", "Find & Add friend (Phone)"),
                        None,
                    )),
            )
            .child(div().p(px(12.0)).border_t_1().border_color(pal.border).child(create_group_btn))
            .into_any_element()
    }

    // -----------------------------------------------------------------------
    // Rail Tab 2: Trung tâm Thông báo (Notification Center)
    // -----------------------------------------------------------------------

    fn render_notifications_pane(
        &mut self,
        pal: Palette,
        lang: Lang,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (loading, all, unread_cnt) = {
            let s = self.store.read(cx);
            (
                s.notifs_loading,
                s.notifications.clone(),
                s.unread_notifications_count(),
            )
        };
        let active_f = self.notif_filter;

        let rows: Vec<&api::NotificationItem> = all
            .iter()
            .filter(|n| match active_f {
                1 => n.kind == "reminder",
                2 => n.kind == "friend_req" || n.kind == "friend",
                3 => n.kind == "call",
                4 => n.kind == "activity" || n.kind == "unread",
                _ => true,
            })
            .collect();

        let count_rem = all.iter().filter(|n| n.kind == "reminder").count();
        let count_fr = all
            .iter()
            .filter(|n| n.kind == "friend_req" || n.kind == "friend")
            .count();
        let count_call = all.iter().filter(|n| n.kind == "call").count();
        let count_act = all
            .iter()
            .filter(|n| n.kind == "activity" || n.kind == "unread")
            .count();

        let st_mark = self.store.clone();
        let st_ref = self.store.clone();
        let mut head = div()
            .w_full()
            .flex_shrink_0()
            .px(px(12.0))
            .py(px(11.0))
            .border_b_1()
            .border_color(pal.border)
            .flex()
            .flex_col()
            .gap(px(9.0))
            .child(
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(9.0))
                            .child(icon(IconKind::Bell, 18.0, pal.accent_fg))
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .child(
                                        div()
                                            .text_size(px(15.0))
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(pal.text)
                                            .child(t(lang, "Thông báo", "Notifications")),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(11.5))
                                            .text_color(if unread_cnt > 0 {
                                                pal.accent_fg
                                            } else {
                                                pal.muted
                                            })
                                            .child(if unread_cnt > 0 {
                                                format!(
                                                    "{} {} · {} {}",
                                                    unread_cnt,
                                                    t(lang, "chưa xem", "unread"),
                                                    all.len(),
                                                    t(lang, "sự kiện", "events")
                                                )
                                            } else {
                                                format!(
                                                    "{} · {} {}",
                                                    t(lang, "Đã xem tất cả", "All caught up"),
                                                    all.len(),
                                                    t(lang, "sự kiện", "events")
                                                )
                                            }),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(4.0))
                            .child(
                                div()
                                    .id("notifs-mark-all-read")
                                    .size(px(30.0))
                                    .rounded(px(8.0))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .cursor_pointer()
                                    .hover(move |s| s.bg(pal.surface3))
                                    .on_click(move |_, _, cx| {
                                        cx.stop_propagation();
                                        st_mark.update(cx, |s, cx| {
                                            let l = s.lang();
                                            s.mark_all_notifs_read();
                                            s.show_toast(
                                                t(
                                                    l,
                                                    "Đã đánh dấu tất cả thông báo là đã xem",
                                                    "Marked all notifications as read",
                                                ),
                                                false,
                                                cx,
                                            );
                                            cx.notify();
                                        });
                                    })
                                    .child(icon(IconKind::CheckDouble, 15.0, pal.text2)),
                            )
                            .child(
                                div()
                                    .id("notifs-refresh")
                                    .size(px(30.0))
                                    .rounded(px(8.0))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .cursor_pointer()
                                    .hover(move |s| s.bg(pal.surface3))
                                    .on_click(move |_, _, cx| {
                                        cx.stop_propagation();
                                        if !loading {
                                            social_actions::load_notifications_now(
                                                st_ref.clone(),
                                                cx,
                                            );
                                        }
                                    })
                                    .child(icon(
                                        IconKind::Refresh,
                                        15.0,
                                        if loading { pal.accent_fg } else { pal.text2 },
                                    )),
                            ),
                    ),
            );

        let chips: [(usize, &str, usize); 5] = [
            (0, t(lang, "Tất cả", "All"), all.len()),
            (1, t(lang, "Nhắc hẹn", "Reminders"), count_rem),
            (2, t(lang, "Kết bạn", "Friends"), count_fr),
            (3, t(lang, "Cuộc gọi", "Calls"), count_call),
            (4, t(lang, "Hoạt động", "Activity"), count_act),
        ];

        let mut chip_bar = div().w_full().flex().flex_wrap().items_center().gap(px(5.0));
        for (idx, lbl, cnt) in chips {
            let active = active_f == idx;
            let text = if cnt > 0 && idx > 0 {
                format!("{lbl} ({cnt})")
            } else {
                lbl.to_string()
            };
            chip_bar = chip_bar.child(
                div()
                    .id(ElementId::Name(SharedString::from(format!("nf-chip-{idx}"))))
                    .px(px(8.0))
                    .py(px(4.0))
                    .rounded_full()
                    .bg(if active {
                        pal.accent_soft
                    } else {
                        pal.surface2
                    })
                    .border_1()
                    .border_color(if active { pal.accent } else { pal.border })
                    .text_size(px(11.5))
                    .font_weight(if active {
                        FontWeight::SEMIBOLD
                    } else {
                        FontWeight::MEDIUM
                    })
                    .text_color(if active { pal.accent_fg } else { pal.text2 })
                    .cursor_pointer()
                    .hover(move |s| s.bg(pal.surface3))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.notif_filter = idx;
                        cx.notify();
                    }))
                    .child(text),
            );
        }
        head = head.child(chip_bar);

        let mobile_pb = if self.store.read(cx).mobile_layout { 88.0 } else { 8.0 };
        let mut list = div()
            .id("sidebar-notifs-scroll")
            .flex_1()
            .min_h_0()
            .w_full()
            .overflow_y_scroll()
            .track_scroll(&self.notif_scroll)
            .flex()
            .flex_col()
            .p(px(8.0))
            .pb(px(mobile_pb))
            .gap(px(6.0));

        if loading && rows.is_empty() {
            list = list.child(render_skeleton_rows(5, pal));
        } else if rows.is_empty() {
            let empty_title = match active_f {
                1 => t(lang, "Chưa có nhắc hẹn nào", "No reminders yet"),
                2 => t(
                    lang,
                    "Chưa có lời mời hoặc hoạt động kết bạn",
                    "No friend requests or updates",
                ),
                3 => t(
                    lang,
                    "Chưa có lịch sử cuộc gọi gần đây",
                    "No recent call history",
                ),
                4 => t(
                    lang,
                    "Chưa có bình chọn hay nhắc tên mới",
                    "No new polls or mentions",
                ),
                _ => t(lang, "Chưa có thông báo mới", "No new notifications"),
            };
            list = list.child(render_icon_empty_state(
                IconKind::Bell,
                empty_title,
                t(
                    lang,
                    "Nhắc hẹn, lời mời kết bạn, cuộc gọi nhỡ, bình chọn nhóm và tin nhắc tên sẽ tự tổng hợp tại đây.",
                    "Reminders, friend requests, missed calls, group polls, and mentions will appear here.",
                ),
                pal,
            ));
        } else {
            for item in rows {
                let is_unread = self.store.read(cx).is_notif_unread(item);
                list = list.child(self.render_notif_card(item, is_unread, pal, lang, cx));
            }
        }

        div()
            .flex_1()
            .min_h_0()
            .w_full()
            .flex()
            .flex_col()
            .child(head)
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h(px(0.0))
                    .w_full()
                    .overflow_hidden()
                    .flex()
                    .flex_col()
                    .child(list)
                    .child(vertical_scrollbar(
                        "sidebar-notifs-scrollbar",
                        &self.notif_scroll,
                        pal,
                    )),
            )
            .into_any_element()
    }

    fn render_notif_card(
        &self,
        item: &api::NotificationItem,
        is_unread: bool,
        pal: Palette,
        lang: Lang,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let kind_icon = match item.kind.as_str() {
            "friend_req" | "friend" => IconKind::UserPlus,
            "reminder" => IconKind::Clock,
            "call" => IconKind::Phone,
            "unread" => IconKind::Chat,
            _ => IconKind::Info,
        };
        let (tag_bg, tag_fg) = if !is_unread {
            (pal.surface2, pal.muted)
        } else {
            match item.kind.as_str() {
                "call" if item.missed => (hexa(0xf05d67, 0.18), pal.danger),
                "friend_req" | "unread" => (pal.accent_soft, pal.accent_fg),
                "reminder" => (hexa(0xf59e0b, 0.18), pal.amber),
                _ => (pal.surface3, pal.text2),
            }
        };
        let badge_lbl = match item.kind.as_str() {
            "friend_req" => t(lang, "Lời mời", "Request"),
            "friend" => t(lang, "Bạn mới", "New friend"),
            "reminder" => t(lang, "Nhắc hẹn", "Reminder"),
            "call" if item.missed => t(lang, "Gọi nhỡ", "Missed call"),
            "call" => t(lang, "Cuộc gọi", "Call"),
            "unread" => t(lang, "Chưa đọc", "Unread"),
            _ => t(lang, "Hoạt động", "Activity"),
        };
        let is_fresh = is_unread;
        let when = fmt_rel_time(
            if item.due_ts > 0 {
                item.due_ts
            } else {
                item.ts
            },
            lang,
        );

        let left_av: AnyElement = if !item.avatar.is_empty() || !item.thread_name.is_empty() {
            render_avatar(
                &self.store,
                &item.avatar,
                &item.thread_name,
                38.0,
                false,
                pal,
                cx,
            )
        } else {
            div()
                .size(px(38.0))
                .rounded_full()
                .bg(pal.surface3)
                .flex()
                .items_center()
                .justify_center()
                .flex_shrink_0()
                .child(icon(kind_icon, 16.0, pal.accent_fg))
                .into_any_element()
        };

        let left_wrap = div()
            .relative()
            .flex_shrink_0()
            .child(left_av)
            .child(
                div()
                    .absolute()
                    .bottom(px(-2.0))
                    .right(px(-2.0))
                    .size(px(16.0))
                    .rounded_full()
                    .bg(pal.surface2)
                    .border_1()
                    .border_color(pal.bg2)
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(icon(kind_icon, 9.5, tag_fg)),
            );

        let mut top_row = div()
            .w_full()
            .flex()
            .items_center()
            .gap(px(5.0))
            .child(pill_badge(badge_lbl, tag_bg, tag_fg));

        if !item.thread_name.is_empty() && item.kind != "unread" && item.kind != "friend_req" {
            top_row = top_row.child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_size(px(11.5))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(pal.muted)
                    .truncate()
                    .child(item.thread_name.clone()),
            );
        } else {
            top_row = top_row.child(div().flex_1());
        }
        if !when.is_empty() {
            top_row = top_row.child(
                div()
                    .flex_shrink_0()
                    .text_size(px(10.5))
                    .text_color(if is_fresh { pal.accent_fg } else { pal.faint })
                    .child(when),
            );
        }
        if is_fresh {
            top_row = top_row.child(
                div()
                    .size(px(7.5))
                    .rounded(px(3.75))
                    .flex_shrink_0()
                    .bg(pal.accent),
            );
        }

        let mut main_col = div()
            .flex_1()
            .min_w_0()
            .flex()
            .flex_col()
            .gap(px(3.0))
            .child(top_row)
            .child(
                div()
                    .text_size(px(13.0))
                    .font_weight(if is_fresh {
                        FontWeight::BOLD
                    } else {
                        FontWeight::MEDIUM
                    })
                    .text_color(if is_fresh { pal.text } else { pal.muted })
                    .truncate()
                    .child(item.title.clone()),
            );

        if !item.body.trim().is_empty() {
            main_col = main_col.child(
                div()
                    .text_size(px(12.0))
                    .text_color(if is_fresh { pal.text2 } else { pal.faint })
                    .truncate()
                    .child(item.body.clone()),
            );
        }

        if item.kind == "friend_req" && !item.action_uid.is_empty() {
            let st_acc = self.store.clone();
            let uid_acc = item.action_uid.clone();
            let name_acc = item.thread_name.clone();
            let st_rej = self.store.clone();
            let uid_rej = item.action_uid.clone();

            main_col = main_col.child(
                div()
                    .pt(px(4.0))
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .child(
                        div()
                            .id(ElementId::Name(SharedString::from(format!(
                                "nf-acc-{}",
                                item.id
                            ))))
                            .px(px(10.0))
                            .py(px(4.0))
                            .rounded(px(7.0))
                            .bg(pal.accent)
                            .text_size(px(11.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(pal.accent_ink)
                            .cursor_pointer()
                            .hover(move |s| s.bg(pal.accent2))
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(move |_, _, cx| {
                                cx.stop_propagation();
                                social_actions::accept_friend_now(
                                    st_acc.clone(),
                                    uid_acc.clone(),
                                    name_acc.clone(),
                                    cx,
                                );
                            })
                            .child(t(lang, "Đồng ý", "Accept")),
                    )
                    .child(
                        div()
                            .id(ElementId::Name(SharedString::from(format!(
                                "nf-rej-{}",
                                item.id
                            ))))
                            .px(px(10.0))
                            .py(px(4.0))
                            .rounded(px(7.0))
                            .bg(pal.surface3)
                            .text_size(px(11.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(pal.text2)
                            .cursor_pointer()
                            .hover(move |s| s.bg(pal.surface2))
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(move |_, _, cx| {
                                cx.stop_propagation();
                                social_actions::reject_friend_now(
                                    st_rej.clone(),
                                    uid_rej.clone(),
                                    cx,
                                );
                            })
                            .child(t(lang, "Từ chối", "Decline")),
                    ),
            );
        }

        let item_click = item.clone();
        let st_click = self.store.clone();
        div()
            .id(ElementId::Name(SharedString::from(format!(
                "notif-card-{}",
                item.id
            ))))
            .w_full()
            .p(px(10.0))
            .rounded(px(10.0))
            .bg(if is_fresh {
                if pal.is_dark {
                    hexa(pal.accent_rgb, 0.13)
                } else {
                    hexa(pal.accent_rgb, 0.08)
                }
            } else {
                pal.surface
            })
            .border_1()
            .border_color(if is_fresh {
                if pal.is_dark {
                    pal.accent_border
                } else {
                    hexa(pal.accent_rgb, 0.28)
                }
            } else {
                pal.line_soft
            })
            .when(!is_fresh, |el| el.opacity(0.76))
            .flex()
            .items_start()
            .gap(px(10.0))
            .cursor_pointer()
            .hover(move |s| s.bg(pal.surface2))
            .on_click(move |_, _, cx| {
                cx.stop_propagation();
                st_click.update(cx, |s, cx| {
                    s.mark_notif_read(&item_click.id);
                    if !item_click.thread_id.is_empty() {
                        s.mark_thread_notifs_read(&item_click.thread_id);
                    }
                    cx.notify();
                });
                if item_click.kind == "friend_req" {
                    st_click.update(cx, |s, cx| {
                        s.rail_tab = 1;
                        s.contacts_tab = 2;
                        cx.notify();
                    });
                    social_actions::load_friend_requests_now(st_click.clone(), cx);
                } else if !item_click.thread_id.is_empty() {
                    let tid = item_click.thread_id.clone();
                    let mid = item_click.msg_id.clone();
                    let cid = item_click.cli_id.clone();
                    let ts = item_click.ts;
                    let is_rem = item_click.kind == "reminder";
                    let has_jump = !mid.is_empty() || !cid.is_empty() || ts > 0;
                    st_click.update(cx, |s, cx| {
                        s.rail_tab = 0;
                        cx.notify();
                    });
                    if is_rem {
                        chat_actions::select_thread(st_click.clone(), tid, cx);
                        st_click.update(cx, |s, cx| {
                            s.show_info = true;
                            s.info_tab = 2;
                            cx.notify();
                        });
                    } else if has_jump {
                        chat_actions::select_thread_for_jump(st_click.clone(), tid, cx);
                        let fb = MsgPreviewModalState {
                            title: item_click.title.clone(),
                            sender: item_click.thread_name.clone(),
                            body: item_click.body.clone(),
                            url: item_click
                                .body
                                .split_whitespace()
                                .find(|w| w.starts_with("http://") || w.starts_with("https://"))
                                .unwrap_or("")
                                .to_string(),
                            ts,
                            hint: t(
                                lang,
                                "Thông báo nằm ngoài trang lịch sử đã tải của hội thoại",
                                "Notification is outside loaded conversation history",
                            )
                            .to_string(),
                            restore_item: None,
                        };
                        let st_j = st_click.clone();
                        cx.spawn(async move |cx: &mut AsyncApp| {
                            cx.background_executor()
                                .timer(Duration::from_millis(140))
                                .await;
                            cx.update(|cx| {
                                chat_actions::jump_to_with_preview(
                                    st_j,
                                    mid,
                                    cid,
                                    ts,
                                    Some(fb),
                                    cx,
                                );
                            });
                        })
                        .detach();
                    } else {
                        chat_actions::select_thread(st_click.clone(), tid, cx);
                    }
                }
            })
            .child(left_wrap)
            .child(main_col)
            .into_any_element()
    }

    // -----------------------------------------------------------------------
    // Rail Tab 4: Thùng rác / Tin nhắn ẩn
    // -----------------------------------------------------------------------

    fn render_trash_pane(
        &mut self,
        pal: Palette,
        lang: Lang,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (
            all_threads,
            cache,
            recalled_all,
            recalled_total,
            recalled_has_more,
            recalled_loading,
            saved_files,
            unlocked_hidden,
        ) = {
            let s = self.store.read(cx);
            (
                s.threads.clone(),
                s.hidden_msgs_cache.clone(),
                s.recalled_msgs.clone(),
                s.recalled_total,
                s.recalled_has_more,
                s.recalled_loading,
                s.saved_files.clone(),
                s.unlocked_hidden.clone(),
            )
        };
        let rec_query_raw = self
            .recalled_search_input
            .read(cx)
            .value()
            .trim()
            .to_string();
        let rec_query = fold_vi_search(&rec_query_raw);
        let rec_filter = self.recalled_filter_kind;
        let locked_hidden_tids: HashSet<&str> = all_threads
            .iter()
            .filter(|th| th.hidden && !unlocked_hidden.contains(&th.id))
            .map(|th| th.id.as_str())
            .collect();
        let hidden_recalled_n = recalled_all
            .iter()
            .filter(|x| locked_hidden_tids.contains(x.thread_id.as_str()))
            .count();
        let recalled_msgs: Vec<api::HiddenMsgItem> = recalled_all
            .iter()
            .filter(|x| {
                if locked_hidden_tids.contains(x.thread_id.as_str()) {
                    return false;
                }
                let kind_ok = match rec_filter {
                    1 => x.file_url.is_empty() && x.media_url.is_empty(),
                    2 => {
                        !x.media_url.is_empty()
                            || matches!(x.orig_type.as_str(), "chat.photo" | "chat.video.msg")
                    }
                    3 => {
                        !x.file_url.is_empty()
                            || matches!(x.orig_type.as_str(), "share.file" | "chat.file")
                    }
                    _ => true,
                };
                if !kind_ok {
                    return false;
                }
                if rec_query.is_empty() {
                    return true;
                }
                let tname = all_threads
                    .iter()
                    .find(|t| t.id == x.thread_id)
                    .map(|t| t.name.as_str())
                    .filter(|n| !n.trim().is_empty())
                    .unwrap_or_else(|| x.thread_name.trim());
                fold_vi_search(tname).contains(&rec_query)
                    || fold_vi_search(&x.sender).contains(&rec_query)
                    || fold_vi_search(&x.text).contains(&rec_query)
                    || fold_vi_search(&x.file_title).contains(&rec_query)
            })
            .cloned()
            .collect();
        let trashed_msgs: Vec<api::HiddenMsgItem> = cache
            .iter()
            .filter(|x| {
                (x.trashed || x.hidden) && !locked_hidden_tids.contains(x.thread_id.as_str())
            })
            .cloned()
            .collect();
        let mut hidden_threads: Vec<api::Thread> = all_threads
            .iter()
            .filter(|th| th.hidden)
            .cloned()
            .collect();
        hidden_threads.sort_by(|a, b| b.last_ts.cmp(&a.last_ts));
        let trashed_only_count = trashed_msgs.iter().filter(|x| x.trashed).count();
        let trash_total = trashed_msgs.len() + hidden_threads.len();
        if trashed_only_count == 0 {
            self.clear_trash_confirm = false;
        }
        let cur_sub = self.trash_sub_tab;
        let showing = if cur_sub == 0 {
            &recalled_msgs
        } else {
            &trashed_msgs
        };
        let visible_recalled_loaded = recalled_all.len().saturating_sub(hidden_recalled_n);
        let recalled_badge_n = recalled_total
            .saturating_sub(hidden_recalled_n)
            .max(visible_recalled_loaded);

        let count_lbl = format!(
            "{} {} · {} {}",
            recalled_badge_n,
            t(lang, "thu hồi", "recalled"),
            trash_total,
            t(lang, "rác", "trash")
        );

        let st_ref = self.store.clone();
        let header = div()
            .w_full()
            .flex_shrink_0()
            .px(px(12.0))
            .py(px(11.0))
            .border_b_1()
            .border_color(pal.border)
            .flex()
            .flex_col()
            .gap(px(9.0))
            .child(
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .items_center()
                            .gap(px(9.0))
                            .child(div().flex_shrink_0().child(icon(
                                if cur_sub == 0 {
                                    IconKind::History
                                } else {
                                    IconKind::Trash
                                },
                                18.0,
                                pal.accent_fg,
                            )))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .child(
                                        div()
                                            .text_size(px(15.0))
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(pal.text)
                                            .truncate()
                                            .child(if cur_sub == 0 {
                                                t(lang, "Tin nhắn thu hồi", "Recalled messages")
                                            } else {
                                                t(lang, "Thùng rác", "Trash")
                                            }),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(11.5))
                                            .text_color(pal.muted)
                                            .truncate()
                                            .child(count_lbl),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.0))
                            .flex_shrink_0()
                            .when(cur_sub == 1 && trashed_only_count > 0, |el| {
                                let open = self.clear_trash_confirm;
                                let gen = self.clear_trash_gen;
                                let st_clr = self.store.clone();
                                let btn = div()
                                    .id("trash-clear-all")
                                    .h(px(28.0))
                                    .px(px(8.0))
                                    .rounded(px(8.0))
                                    .bg(if open {
                                        hexa(0xf05d67, 0.22)
                                    } else {
                                        hexa(0xf05d67, 0.12)
                                    })
                                    .border_1()
                                    .border_color(if open {
                                        hexa(0xf05d67, 0.45)
                                    } else {
                                        hexa(0xf05d67, 0.28)
                                    })
                                    .flex()
                                    .items_center()
                                    .gap(px(4.5))
                                    .text_size(px(11.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(pal.danger)
                                    .cursor_pointer()
                                    .hover(move |s| s.bg(hexa(0xf05d67, 0.22)))
                                    .when(!open, |b| {
                                        b.tooltip(move |window, cx| {
                                            Tooltip::new(t(
                                                lang,
                                                "Xoá hẳn toàn bộ tin trong thùng rác",
                                                "Permanently delete all trash items",
                                            ))
                                            .build(window, cx)
                                        })
                                    })
                                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                        cx.stop_propagation();
                                    })
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        cx.stop_propagation();
                                        if this.clear_trash_closed_at.take().is_some_and(|at| {
                                            at.elapsed() < Duration::from_millis(300)
                                        }) {
                                            return;
                                        }
                                        this.clear_trash_confirm = !this.clear_trash_confirm;
                                        if this.clear_trash_confirm {
                                            this.clear_trash_gen =
                                                this.clear_trash_gen.wrapping_add(1);
                                        }
                                        cx.notify();
                                    }))
                                    .child(icon(IconKind::Trash, 12.0, pal.danger))
                                    .child(t(lang, "Dọn sạch", "Clear"));

                                let mut wrap = div().relative().flex_shrink_0().child(btn);
                                if open {
                                    let popover = div()
                                        .id("trash-clear-popover")
                                        .absolute()
                                        .top(px(34.0))
                                        .right(px(-36.0))
                                        .w(px(236.0))
                                        .p(px(11.0))
                                        .rounded(px(12.0))
                                        .bg(pal.glass)
                                        .border_1()
                                        .border_color(pal.border_strong)
                                        .shadow(vec![BoxShadow {
                                            color: hexa(
                                                0x000000,
                                                if pal.is_dark { 0.44 } else { 0.16 },
                                            ),
                                            offset: point(px(0.0), px(8.0)),
                                            blur_radius: px(22.0),
                                            spread_radius: px(0.0),
                                            inset: false,
                                        }])
                                        .occlude()
                                        .flex()
                                        .flex_col()
                                        .gap(px(9.0))
                                        .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                            cx.stop_propagation();
                                        })
                                        .on_mouse_down(MouseButton::Right, |_, _, cx| {
                                            cx.stop_propagation();
                                        })
                                        .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                                            if this.clear_trash_confirm {
                                                this.clear_trash_confirm = false;
                                                this.clear_trash_closed_at = Some(Instant::now());
                                                cx.notify();
                                            }
                                        }))
                                        .child(
                                            div()
                                                .flex()
                                                .flex_col()
                                                .gap(px(3.0))
                                                .child(
                                                    div()
                                                        .text_size(px(12.5))
                                                        .font_weight(FontWeight::SEMIBOLD)
                                                        .text_color(pal.text)
                                                        .child(if lang.is_en() {
                                                            format!(
                                                                "Delete {trashed_only_count} items permanently?"
                                                            )
                                                        } else {
                                                            format!(
                                                                "Xoá hẳn {trashed_only_count} tin trong thùng rác?"
                                                            )
                                                        }),
                                                )
                                                .child(
                                                    div()
                                                        .text_size(px(11.0))
                                                        .text_color(pal.muted)
                                                        .child(t(
                                                            lang,
                                                            "Không thể khôi phục sau khi xoá. Tin nhắn ẩn vẫn được giữ lại.",
                                                            "Cannot be undone. Hidden messages will be kept.",
                                                        )),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .flex()
                                                .items_center()
                                                .justify_end()
                                                .gap(px(6.0))
                                                .child(
                                                    div()
                                                        .id("trash-clear-cancel")
                                                        .px(px(10.0))
                                                        .py(px(5.0))
                                                        .rounded(px(7.0))
                                                        .bg(pal.surface2)
                                                        .border_1()
                                                        .border_color(pal.border)
                                                        .text_size(px(11.5))
                                                        .font_weight(FontWeight::MEDIUM)
                                                        .text_color(pal.text2)
                                                        .cursor_pointer()
                                                        .hover(move |s| s.bg(pal.surface3))
                                                        .on_click(cx.listener(|this, _, _, cx| {
                                                            cx.stop_propagation();
                                                            this.clear_trash_confirm = false;
                                                            cx.notify();
                                                        }))
                                                        .child(t(lang, "Huỷ", "Cancel")),
                                                )
                                                .child(
                                                    div()
                                                        .id("trash-clear-confirm")
                                                        .px(px(10.0))
                                                        .py(px(5.0))
                                                        .rounded(px(7.0))
                                                        .bg(pal.danger)
                                                        .text_size(px(11.5))
                                                        .font_weight(FontWeight::SEMIBOLD)
                                                        .text_color(hex(0xffffff))
                                                        .cursor_pointer()
                                                        .hover(|s| s.opacity(0.9))
                                                        .on_click(cx.listener(
                                                            move |this, _, _, cx| {
                                                                cx.stop_propagation();
                                                                this.clear_trash_confirm = false;
                                                                chat_actions::clear_all_trashed_msgs_now(
                                                                    st_clr.clone(),
                                                                    cx,
                                                                );
                                                                cx.notify();
                                                            },
                                                        ))
                                                        .child(t(lang, "Xoá hẳn", "Delete")),
                                                ),
                                        )
                                        .with_animation(
                                            ("trash-clear-pop", gen),
                                            Animation::new(Duration::from_millis(160))
                                                .with_easing(|t| 1.0 - (1.0 - t).powi(4)),
                                            |el, delta| {
                                                el.opacity(delta).mt(px((1.0 - delta) * -6.0))
                                            },
                                        );
                                    wrap = wrap.child(gpui::deferred(popover).with_priority(30));
                                }
                                el.child(wrap)
                            })
                            .child(
                                div()
                                    .id("trash-refresh-btn")
                                    .size(px(30.0))
                                    .rounded(px(8.0))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .cursor_pointer()
                                    .hover(move |s| s.bg(pal.surface3))
                                    .tooltip(move |window, cx| {
                                        Tooltip::new(t(
                                            lang,
                                            "Quét lại tin thu hồi & thùng rác",
                                            "Rescan recalled & trash",
                                        ))
                                        .build(window, cx)
                                    })
                                    .on_click(move |_, _, cx| {
                                        cx.stop_propagation();
                                        chat_actions::refresh_hidden_msgs_now(st_ref.clone(), cx);
                                    })
                                    .child(icon(IconKind::Refresh, 15.0, pal.text2)),
                            ),
                    ),
            )
            .child(
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .child(
                        div()
                            .id("trash-sub-0")
                            .flex_1()
                            .py(px(6.0))
                            .px(px(6.0))
                            .rounded(px(8.0))
                            .bg(if cur_sub == 0 {
                                pal.accent_soft
                            } else {
                                pal.surface2
                            })
                            .flex()
                            .items_center()
                            .justify_center()
                            .gap(px(5.0))
                            .text_size(px(12.0))
                            .font_weight(if cur_sub == 0 {
                                FontWeight::SEMIBOLD
                            } else {
                                FontWeight::MEDIUM
                            })
                            .text_color(if cur_sub == 0 {
                                pal.accent_fg
                            } else {
                                pal.muted
                            })
                            .cursor_pointer()
                            .hover(move |s| s.bg(pal.surface3))
                            .on_click(cx.listener(|this, _, _, cx| {
                                cx.stop_propagation();
                                this.trash_sub_tab = 0;
                                this.clear_trash_confirm = false;
                                cx.notify();
                            }))
                            .child(icon(
                                IconKind::History,
                                13.0,
                                if cur_sub == 0 { pal.accent_fg } else { pal.muted },
                            ))
                            .child(format!(
                                "{} ({})",
                                t(lang, "Thu hồi", "Recalled"),
                                recalled_badge_n
                            )),
                    )
                    .child(
                        div()
                            .id("trash-sub-1")
                            .flex_1()
                            .py(px(6.0))
                            .px(px(6.0))
                            .rounded(px(8.0))
                            .bg(if cur_sub == 1 {
                                pal.accent_soft
                            } else {
                                pal.surface2
                            })
                            .flex()
                            .items_center()
                            .justify_center()
                            .gap(px(5.0))
                            .text_size(px(12.0))
                            .font_weight(if cur_sub == 1 {
                                FontWeight::SEMIBOLD
                            } else {
                                FontWeight::MEDIUM
                            })
                            .text_color(if cur_sub == 1 {
                                pal.accent_fg
                            } else {
                                pal.muted
                            })
                            .cursor_pointer()
                            .hover(move |s| s.bg(pal.surface3))
                            .on_click(cx.listener(|this, _, _, cx| {
                                cx.stop_propagation();
                                this.trash_sub_tab = 1;
                                cx.notify();
                            }))
                            .child(icon(
                                IconKind::Trash,
                                13.0,
                                if cur_sub == 1 { pal.accent_fg } else { pal.muted },
                            ))
                            .child(format!(
                                "{} ({})",
                                t(lang, "Thùng rác", "Trash"),
                                trash_total
                            )),
                    ),
            )
            .when(cur_sub == 0, |el| {
                let chip = |id: &'static str, lbl: &'static str, kind: usize| {
                    let active = rec_filter == kind;
                    div()
                        .id(id)
                        .px(px(8.0))
                        .py(px(3.0))
                        .rounded_full()
                        .bg(if active { pal.accent_soft } else { pal.surface2 })
                        .border_1()
                        .border_color(if active { pal.accent } else { pal.border })
                        .text_size(px(11.0))
                        .font_weight(if active {
                            FontWeight::SEMIBOLD
                        } else {
                            FontWeight::MEDIUM
                        })
                        .text_color(if active { pal.accent_fg } else { pal.muted })
                        .cursor_pointer()
                        .hover(move |s| s.bg(pal.surface3))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.recalled_filter_kind = kind;
                            cx.notify();
                        }))
                        .child(lbl)
                };
                el.child(
                    div()
                        .w_full()
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .px(px(8.0))
                        .py(px(3.0))
                        .rounded(px(8.0))
                        .bg(pal.surface2)
                        .border_1()
                        .border_color(pal.border)
                        .child(icon(IconKind::Search, 13.0, pal.muted))
                        .child(
                            div().flex_1().min_w_0().child(
                                Input::new(&self.recalled_search_input)
                                    .appearance(false)
                                    .bordered(false)
                                    .cleanable(true),
                            ),
                        ),
                )
                .child(
                    div()
                        .w_full()
                        .flex()
                        .items_center()
                        .flex_wrap()
                        .gap(px(5.0))
                        .child(chip("rec-flt-all", t(lang, "Tất cả", "All"), 0))
                        .child(chip("rec-flt-txt", t(lang, "Văn bản", "Text"), 1))
                        .child(chip("rec-flt-med", t(lang, "Ảnh/Video", "Media"), 2))
                        .child(chip("rec-flt-file", t(lang, "Tệp", "Files"), 3)),
                )
            });

        let scroll_handle_chk = self.trash_scroll.clone();
        let st_lazy = self.store.clone();
        let mobile_pb = if self.store.read(cx).mobile_layout { 88.0 } else { 8.0 };
        let mut list = div()
            .id("sidebar-trash-scroll")
            .flex_1()
            .min_h_0()
            .w_full()
            .overflow_y_scroll()
            .track_scroll(&self.trash_scroll)
            .on_scroll(move |_ev, _window, cx| {
                if cur_sub != 0 {
                    return;
                }
                let max_y = logical(scroll_handle_chk.max_offset().y);
                let cur_y = (-logical(scroll_handle_chk.offset().y)).max(0.0);
                if max_y > 0.0 && (max_y - cur_y) < 180.0 {
                    let should = {
                        let s = st_lazy.read(cx);
                        s.recalled_has_more && !s.recalled_loading
                    };
                    if should {
                        chat_actions::load_recalled_page(st_lazy.clone(), false, cx);
                    }
                }
            })
            .flex()
            .flex_col()
            .p(px(8.0))
            .pb(px(mobile_pb))
            .gap(px(6.0));

        let is_empty = if cur_sub == 0 {
            showing.is_empty()
        } else {
            showing.is_empty() && hidden_threads.is_empty()
        };

        if is_empty {
            let (ico, title, sub) = if cur_sub == 0 {
                (
                    IconKind::History,
                    t(lang, "Chưa có tin nhắn thu hồi", "No recalled messages"),
                    t(
                        lang,
                        "Các tin nhắn đã thu hồi có lưu nội dung gốc từ capture sẽ tự động hiển thị tại đây. Bấm để mở thẳng hội thoại gốc.",
                        "Recalled messages with locally captured content appear here. Click any item to jump to its conversation.",
                    ),
                )
            } else {
                (
                    IconKind::Trash,
                    t(lang, "Thùng rác trống", "Trash is empty"),
                    t(
                        lang,
                        "Chuột phải tin nhắn → Ẩn tin nhắn, hoặc Tuỳ chọn khác → Xóa chỉ ở phía tôi / Chuyển vào Thùng rác.",
                        "Right-click a message → Hide message, or More options → Delete for me / Move to Trash.",
                    ),
                )
            };
            list = list.child(render_icon_empty_state(ico, title, sub, pal));
        } else {
            // Hội thoại đã ẩn (nằm trong tab Thùng rác & Ẩn để vẫn mở lại được khi cần)
            if cur_sub == 1 && !hidden_threads.is_empty() {
                list = list.child(
                    div()
                        .px(px(4.0))
                        .pt(px(2.0))
                        .pb(px(2.0))
                        .text_size(px(11.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(pal.muted)
                        .child(format!(
                            "{} ({})",
                            t(lang, "Hội thoại đã ẩn", "Hidden conversations"),
                            hidden_threads.len()
                        )),
                );
                for (hidx, th) in hidden_threads.iter().enumerate() {
                    let is_locked = th.pin_protected && !unlocked_hidden.contains(&th.id);
                    let tid_open = th.id.clone();
                    let st_open = self.store.clone();
                    let av = if th.group {
                        render_group_avatar(
                            &self.store,
                            &th.avatar,
                            &th.name,
                            &th.member_avatars,
                            th.member,
                            34.0,
                            pal.surface,
                            pal,
                            cx,
                        )
                    } else {
                        render_avatar(&self.store, &th.avatar, &th.name, 34.0, false, pal, cx)
                    };
                    let sub_line = if is_locked {
                        t(
                            lang,
                            "Bảo vệ bằng mã PIN · Bấm để nhập PIN tìm mở",
                            "PIN protected · Click to enter PIN in search",
                        )
                        .to_string()
                    } else if th.last.trim().is_empty() {
                        t(lang, "Bấm để mở hội thoại gốc", "Click to open original chat")
                            .to_string()
                    } else {
                        th.last.chars().take(72).collect()
                    };

                    list = list.child(
                        div()
                            .id(ElementId::Name(SharedString::from(format!(
                                "hidden-thread-card-{hidx}-{}",
                                th.id
                            ))))
                            .w_full()
                            .p(px(9.0))
                            .rounded(px(10.0))
                            .bg(pal.surface)
                            .border_1()
                            .border_color(pal.border)
                            .flex()
                            .items_center()
                            .gap(px(9.0))
                            .cursor_pointer()
                            .hover(move |s| s.bg(pal.surface2))
                            .on_click(move |_, _, cx| {
                                cx.stop_propagation();
                                if is_locked {
                                    st_open.update(cx, |s, cx| {
                                        s.rail_tab = 0;
                                        s.search_open = true;
                                        s.show_toast(
                                            t(
                                                lang,
                                                "Nhập mã PIN 4 số vào ô Tìm kiếm để mở hội thoại ẩn",
                                                "Enter your 4-digit PIN in Search to open this hidden chat",
                                            ),
                                            false,
                                            cx,
                                        );
                                        cx.notify();
                                    });
                                } else {
                                    st_open.update(cx, |s, cx| {
                                        s.rail_tab = 0;
                                        s.compact_sidebar_open = false;
                                        s.collapsed_drawer_open = false;
                                        cx.notify();
                                    });
                                    chat_actions::select_thread(st_open.clone(), tid_open.clone(), cx);
                                }
                            })
                            .child(av)
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .gap(px(2.0))
                                    .child(
                                        div()
                                            .w_full()
                                            .flex()
                                            .items_center()
                                            .justify_between()
                                            .gap(px(6.0))
                                            .child(
                                                div()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .text_size(px(13.0))
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(pal.text)
                                                    .truncate()
                                                    .child(th.name.clone()),
                                            )
                                            .child(pill_badge(
                                                if is_locked {
                                                    t(lang, "Khoá PIN", "PIN")
                                                } else {
                                                    t(lang, "Hội thoại ẩn", "Hidden")
                                                },
                                                pal.surface3,
                                                pal.muted,
                                            )),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(11.5))
                                            .text_color(pal.muted)
                                            .truncate()
                                            .child(sub_line),
                                    ),
                            ),
                    );
                }
                if !showing.is_empty() {
                    list = list.child(
                        div()
                            .px(px(4.0))
                            .pt(px(6.0))
                            .pb(px(2.0))
                            .text_size(px(11.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(pal.muted)
                            .child(format!(
                                "{} ({})",
                                t(lang, "Tin nhắn trong thùng rác", "Trashed messages"),
                                showing.len()
                            )),
                    );
                }
            }

            for (idx, item) in showing.iter().enumerate() {
                if locked_hidden_tids.contains(item.thread_id.as_str()) {
                    continue;
                }
                let tname = all_threads
                    .iter()
                    .find(|x| x.id == item.thread_id)
                    .map(|x| x.name.trim())
                    .filter(|n| !n.is_empty())
                    .map(str::to_string)
                    .or_else(|| {
                        let tn = item.thread_name.trim();
                        (!tn.is_empty()).then(|| tn.to_string())
                    })
                    .unwrap_or_else(|| item.thread_id.clone());
                let snippet: String = if !item.file_title.is_empty() {
                    format!("{} {}", t(lang, "[Tệp]", "[File]"), item.file_title)
                } else if !item.text.trim().is_empty() {
                    item.text.chars().take(110).collect()
                } else if !item.media_url.is_empty() {
                    if item.media_is_video {
                        t(lang, "[Video đã thu hồi]", "[Recalled video]").to_string()
                    } else {
                        t(lang, "[Ảnh đã thu hồi]", "[Recalled photo]").to_string()
                    }
                } else {
                    match item.orig_type.as_str() {
                        "chat.photo" => t(lang, "[Ảnh đã thu hồi]", "[Recalled photo]").to_string(),
                        "chat.video.msg" => t(lang, "[Video đã thu hồi]", "[Recalled video]").to_string(),
                        "chat.voice" => t(lang, "[Tin thoại đã thu hồi]", "[Recalled voice]").to_string(),
                        "chat.sticker" => t(lang, "[Sticker đã thu hồi]", "[Recalled sticker]").to_string(),
                        "share.file" | "chat.file" => t(lang, "[Tệp đã thu hồi]", "[Recalled file]").to_string(),
                        _ => t(lang, "[Nội dung]", "[Content]").to_string(),
                    }
                };
                let who_fb = if item.sender.is_empty() {
                    tname.clone()
                } else {
                    item.sender.clone()
                };
                let body_fb = if item.text.trim().is_empty() {
                    snippet.clone()
                } else {
                    item.text.clone()
                };

                let item_jump = item.clone();
                let item_restore = item.clone();
                let st_main = self.store.clone();
                let st_restore = self.store.clone();

                let mut col_main = div()
                    .id(ElementId::Name(SharedString::from(format!(
                        "trash-item-main-{cur_sub}-{idx}-{}",
                        item.ts
                    ))))
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .cursor_pointer()
                    .on_click(move |_, _, cx| {
                        cx.stop_propagation();
                        let locked = {
                            let s = st_main.read(cx);
                            s.threads.iter().any(|th| {
                                th.id == item_jump.thread_id
                                    && th.hidden
                                    && !s.unlocked_hidden.contains(&th.id)
                            })
                        };
                        if locked {
                            return;
                        }
                        let mid = item_jump.msg_id.clone();
                        let cid = item_jump.cli_id.clone();
                        let ts = item_jump.ts;
                        let fb = MsgPreviewModalState {
                            title: if cur_sub == 0 {
                                t(lang, "Tin nhắn đã thu hồi (capture)", "Recalled message (captured)")
                                    .to_string()
                            } else if item_jump.trashed {
                                t(lang, "Tin trong Thùng rác", "Trashed message").to_string()
                            } else {
                                t(lang, "Tin nhắn đã ẩn", "Hidden message").to_string()
                            },
                            sender: who_fb.clone(),
                            body: body_fb.clone(),
                            url: item_jump.media_url.clone(),
                            ts,
                            hint: if cur_sub == 0 {
                                t(
                                    lang,
                                    "Nội dung gốc được lưu cục bộ trước khi tin nhắn bị thu hồi",
                                    "Original content captured locally before the message was recalled",
                                )
                                .to_string()
                            } else {
                                t(
                                    lang,
                                    "Bấm Khôi phục để đưa tin nhắn hiển thị trở lại và cuộn tới đúng vị trí trong hội thoại",
                                    "Click Restore to bring this message back and jump to it in chat",
                                )
                                .to_string()
                            },
                            restore_item: if cur_sub == 1 {
                                Some(item_jump.clone())
                            } else {
                                None
                            },
                        };
                        if cur_sub == 1 && item_jump.trashed {
                            st_main.update(cx, |s, cx| {
                                s.msg_preview_modal = Some(fb);
                                cx.notify();
                            });
                        } else {
                            // Trỏ thẳng về hội thoại gốc và nhảy + nháy sáng đúng tin nhắn đã thu hồi / ẩn.
                            st_main.update(cx, |s, cx| {
                                s.rail_tab = 0;
                                s.compact_sidebar_open = false;
                                s.collapsed_drawer_open = false;
                                if item_jump.hidden {
                                    s.reveal_hidden_msgs = true;
                                }
                                cx.notify();
                            });
                            chat_actions::select_thread_for_jump(
                                st_main.clone(),
                                item_jump.thread_id.clone(),
                                cx,
                            );
                            let st_j = st_main.clone();
                            cx.spawn(async move |cx: &mut AsyncApp| {
                                cx.background_executor()
                                    .timer(Duration::from_millis(160))
                                    .await;
                                cx.update(|cx| {
                                    chat_actions::jump_to_with_preview(
                                        st_j,
                                        mid,
                                        cid,
                                        ts,
                                        Some(fb),
                                        cx,
                                    );
                                });
                            })
                            .detach();
                        }
                    })
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(6.0))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_size(px(13.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(pal.text)
                                    .truncate()
                                    .child(tname),
                            )
                            .child(if cur_sub == 0 {
                                pill_badge(
                                    t(lang, "Thu hồi", "Recalled"),
                                    hexa(0xf59e0b, 0.16),
                                    hex(0xf59e0b),
                                )
                            } else if item.trashed {
                                pill_badge(
                                    t(lang, "Thùng rác", "Trash"),
                                    hexa(0xf05d67, 0.16),
                                    pal.danger,
                                )
                            } else {
                                pill_badge(
                                    t(lang, "Đã ẩn", "Hidden"),
                                    pal.surface3,
                                    pal.muted,
                                )
                            }),
                    )
                    .child(
                        div()
                            .text_size(px(12.5))
                            .text_color(pal.text2)
                            .truncate()
                            .child(snippet),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.0))
                            .text_size(px(11.0))
                            .text_color(pal.faint)
                            .when(!item.sender.trim().is_empty() && !item.mine, |el| {
                                el.child(item.sender.clone()).child("·")
                            })
                            .when(item.mine, |el| el.child(t(lang, "Bạn", "You")).child("·"))
                            .child(fmt_rel_time(item.ts, lang)),
                    );

                if !item.media_url.is_empty() {
                    let m_url = item.media_url.clone();
                    let m_thumb = item.media_thumb.clone();
                    let m_vid = item.media_is_video;
                    let m_tid = item.thread_id.clone();
                    let m_mid = item.msg_id.clone();
                    let m_cid = item.cli_id.clone();
                    let st_lb = self.store.clone();
                    col_main = col_main.child(
                        div()
                            .id(ElementId::Name(SharedString::from(format!(
                                "trash-media-{cur_sub}-{idx}"
                            ))))
                            .mt(px(2.0))
                            .px(px(8.0))
                            .py(px(4.0))
                            .rounded(px(7.0))
                            .bg(pal.surface2)
                            .border_1()
                            .border_color(pal.border)
                            .flex()
                            .items_center()
                            .gap(px(5.0))
                            .cursor_pointer()
                            .hover(move |s| s.bg(pal.surface3))
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(move |_, _, cx| {
                                cx.stop_propagation();
                                let locked = {
                                    let s = st_lb.read(cx);
                                    s.threads.iter().any(|th| {
                                        th.id == m_tid
                                            && th.hidden
                                            && !s.unlocked_hidden.contains(&th.id)
                                    })
                                };
                                if locked {
                                    return;
                                }
                                let mut lb_item = crate::app::LightboxItem::media(
                                    m_url.clone(),
                                    m_thumb.clone(),
                                    m_vid,
                                );
                                lb_item.thread_id = m_tid.clone();
                                lb_item.msg_id = m_mid.clone();
                                lb_item.cli_id = m_cid.clone();
                                chat_actions::open_media_lightbox(st_lb.clone(), lb_item, cx);
                            })
                            .child(icon(
                                if m_vid { IconKind::Play } else { IconKind::Image },
                                12.0,
                                pal.accent_fg,
                            ))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_size(px(11.5))
                                    .text_color(pal.accent_fg)
                                    .truncate()
                                    .child(if m_vid {
                                        t(lang, "Mở video đã thu hồi", "Open recalled video")
                                    } else {
                                        t(lang, "Mở ảnh đã thu hồi", "Open recalled photo")
                                    }),
                            ),
                    );
                }

                if !item.file_url.is_empty() {
                    let f_url = item.file_url.clone();
                    let f_title = item.file_title.clone();
                    let saved_local = saved_files.get(&f_url).cloned().unwrap_or_default();
                    let has_local = !saved_local.is_empty();
                    let st_dl = self.store.clone();
                    col_main = col_main.child(
                        div()
                            .id(ElementId::Name(SharedString::from(format!(
                                "trash-file-{cur_sub}-{idx}"
                            ))))
                            .mt(px(2.0))
                            .px(px(8.0))
                            .py(px(4.0))
                            .rounded(px(7.0))
                            .bg(pal.surface2)
                            .border_1()
                            .border_color(pal.border)
                            .flex()
                            .items_center()
                            .gap(px(5.0))
                            .cursor_pointer()
                            .hover(move |s| s.bg(pal.surface3))
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(move |_, _, cx| {
                                cx.stop_propagation();
                                chat_actions::open_or_download_file(
                                    st_dl.clone(),
                                    f_url.clone(),
                                    f_title.clone(),
                                    saved_local.clone(),
                                    true,
                                    cx,
                                );
                            })
                            .child(icon(
                                if has_local {
                                    IconKind::File
                                } else {
                                    IconKind::Download
                                },
                                12.0,
                                pal.accent_fg,
                            ))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_size(px(11.5))
                                    .text_color(pal.accent_fg)
                                    .truncate()
                                    .child(item.file_title.clone()),
                            ),
                    );
                }

                let mut card = div()
                    .w_full()
                    .p(px(10.0))
                    .rounded(px(10.0))
                    .bg(pal.surface)
                    .border_1()
                    .border_color(pal.border)
                    .flex()
                    .items_start()
                    .gap(px(8.0))
                    .hover(move |s| s.bg(pal.surface2))
                    .child(col_main);

                if cur_sub == 1 {
                    let st_perm_del = self.store.clone();
                    let item_perm_del = item.clone();
                    let mut btn_col = div()
                        .flex()
                        .flex_col()
                        .items_end()
                        .gap(px(4.0))
                        .flex_shrink_0();
                    let restore_btn = div()
                        .id(ElementId::Name(SharedString::from(format!(
                            "trash-restore-{cur_sub}-{idx}-{}",
                            item.ts
                        ))))
                        .px(px(8.0))
                        .py(px(5.0))
                        .rounded(px(7.0))
                        .bg(pal.accent_soft)
                        .flex()
                        .items_center()
                        .gap(px(4.0))
                        .flex_shrink_0()
                        .text_size(px(11.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(pal.accent_fg)
                        .cursor_pointer()
                        .hover(move |s| s.bg(pal.surface3))
                        .on_click(move |_, _, cx| {
                            cx.stop_propagation();
                            let locked = {
                                let s = st_restore.read(cx);
                                s.threads.iter().any(|th| {
                                    th.id == item_restore.thread_id
                                        && th.hidden
                                        && !s.unlocked_hidden.contains(&th.id)
                                })
                            };
                            if locked {
                                return;
                            }
                            chat_actions::restore_hidden_msg_now(
                                st_restore.clone(),
                                item_restore.clone(),
                                cx,
                            );
                        })
                        .child(icon(IconKind::RotateCw, 12.0, pal.accent_fg))
                        .child(t(lang, "Khôi phục", "Restore"));
                    btn_col = btn_col.child(restore_btn);
                    if item.trashed {
                        let del_key = format!(
                            "{}:{}:{}:{}",
                            item.thread_id, item.msg_id, item.cli_id, item.ts
                        );
                        let is_armed = self.pending_perm_del_key.as_deref() == Some(del_key.as_str());
                        let del_key_click = del_key.clone();
                        let view_del = cx.entity().clone();
                        let view_del_out = cx.entity().clone();
                        let mut perm_btn = div()
                            .id(ElementId::Name(SharedString::from(format!(
                                "trash-perm-del-{cur_sub}-{idx}-{}",
                                item.ts
                            ))))
                            .px(px(8.0))
                            .py(px(4.0))
                            .rounded(px(7.0))
                            .bg(if is_armed {
                                pal.danger
                            } else {
                                hexa(0xf05d67, 0.12)
                            })
                            .flex()
                            .items_center()
                            .gap(px(4.0))
                            .flex_shrink_0()
                            .text_size(px(11.0))
                            .font_weight(if is_armed {
                                FontWeight::SEMIBOLD
                            } else {
                                FontWeight::MEDIUM
                            })
                            .text_color(if is_armed { hex(0xffffff) } else { pal.danger })
                            .cursor_pointer()
                            .hover(move |s| {
                                if is_armed {
                                    s.bg(hexa(0xf05d67, 0.90))
                                } else {
                                    s.bg(hexa(0xf05d67, 0.22))
                                }
                            })
                            .on_click(move |_, _, cx| {
                                cx.stop_propagation();
                                let locked = {
                                    let s = st_perm_del.read(cx);
                                    s.threads.iter().any(|th| {
                                        th.id == item_perm_del.thread_id
                                            && th.hidden
                                            && !s.unlocked_hidden.contains(&th.id)
                                    })
                                };
                                if locked {
                                    return;
                                }
                                if !is_armed {
                                    view_del.update(cx, |this, cx| {
                                        this.pending_perm_del_key = Some(del_key_click.clone());
                                        cx.notify();
                                    });
                                    return;
                                }
                                view_del.update(cx, |this, cx| {
                                    this.pending_perm_del_key = None;
                                    cx.notify();
                                });
                                chat_actions::permanently_delete_trashed_msg_now(
                                    st_perm_del.clone(),
                                    item_perm_del.clone(),
                                    cx,
                                );
                            })
                            .child(icon(
                                IconKind::Trash,
                                11.5,
                                if is_armed { hex(0xffffff) } else { pal.danger },
                            ))
                            .child(if is_armed {
                                t(lang, "Xác nhận?", "Confirm?")
                            } else {
                                t(lang, "Xoá hẳn", "Delete")
                            });
                        if is_armed {
                            let expected_key = del_key;
                            perm_btn = perm_btn.on_mouse_down_out(move |_, _, cx| {
                                view_del_out.update(cx, |this, cx| {
                                    if this.pending_perm_del_key.as_deref()
                                        == Some(expected_key.as_str())
                                    {
                                        this.pending_perm_del_key = None;
                                        cx.notify();
                                    }
                                });
                            });
                        }
                        btn_col = btn_col.child(perm_btn);
                    }
                    card = card.child(btn_col);
                }

                list = list.child(card);
            }

            // Lazy-load footer ở cuối danh sách tin nhắn thu hồi
            if cur_sub == 0 && (recalled_has_more || recalled_loading) {
                let st_more = self.store.clone();
                let loaded_cnt = recalled_all.len();
                let more_lbl = if recalled_loading {
                    t(lang, "Đang tải thêm tin thu hồi…", "Loading more recalled…").to_string()
                } else {
                    format!(
                        "{} ({loaded_cnt}/{recalled_badge_n})",
                        t(lang, "Tải thêm tin thu hồi", "Load more recalled")
                    )
                };
                list = list.child(
                    div()
                        .id("recalled-load-more-btn")
                        .w_full()
                        .mt(px(2.0))
                        .py(px(8.0))
                        .rounded(px(9.0))
                        .bg(pal.surface2)
                        .border_1()
                        .border_color(pal.border)
                        .flex()
                        .items_center()
                        .justify_center()
                        .gap(px(6.0))
                        .text_size(px(12.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(if recalled_loading { pal.muted } else { pal.accent_fg })
                        .when(!recalled_loading, |el| {
                            el.cursor_pointer()
                                .hover(move |s| s.bg(pal.surface3))
                                .on_click(move |_, _, cx| {
                                    cx.stop_propagation();
                                    chat_actions::load_recalled_page(st_more.clone(), false, cx);
                                })
                        })
                        .child(more_lbl),
                );
            }
        }

        div()
            .flex_1()
            .min_h_0()
            .w_full()
            .flex()
            .flex_col()
            .child(header)
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h(px(0.0))
                    .w_full()
                    .overflow_hidden()
                    .flex()
                    .flex_col()
                    .child(list)
                    .child(vertical_scrollbar(
                        "sidebar-trash-scrollbar",
                        &self.trash_scroll,
                        pal,
                    )),
            )
            .into_any_element()
    }

    /// Trả về `true` nếu danh sách đang hiển thị trên mobile thực sự có nội dung cuộn dọc (`max_offset > 1px`).
    pub fn active_mobile_list_scrollable(&self, cx: &App) -> bool {
        let s = self.store.read(cx);
        let max_y = match s.rail_tab {
            2 => logical(self.notif_scroll.max_offset().y),
            4 => logical(self.trash_scroll.max_offset().y),
            _ if s.search_open && !s.search.trim().is_empty() => {
                logical(self.search_scroll.max_offset().y)
            }
            _ => logical(self.thread_scroll.0.borrow().base_handle.max_offset().y),
        };
        max_y > 1.0
    }

    /// Trả về `true` nếu sidebar đang mở popover cục bộ (xác nhận dọn thùng rác / xoá hẳn).
    pub fn has_open_popover(&self) -> bool {
        self.clear_trash_confirm || self.pending_perm_del_key.is_some()
    }

    /// Đóng popover xác nhận cục bộ trong sidebar khi nhấn `Escape`.
    pub fn handle_escape(&mut self, cx: &mut Context<Self>) -> bool {
        if self.clear_trash_confirm {
            self.clear_trash_confirm = false;
            cx.notify();
            return true;
        }
        if self.pending_perm_del_key.is_some() {
            self.pending_perm_del_key = None;
            cx.notify();
            return true;
        }
        false
    }
}

impl Render for SidebarView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (lang, pal, rail_tab, sync_prog, store_search, store_search_open, viewport, compact_layout, store_drawer_open) = {
            let s = self.store.read(cx);
            (
                s.lang(),
                palette(&s.shell_settings.theme),
                s.rail_tab,
                s.sync_progress.clone(),
                s.search.clone(),
                s.search_open,
                s.viewport,
                s.compact_layout,
                s.collapsed_drawer_open,
            )
        };

        if rail_tab != 4 {
            self.clear_trash_confirm = false;
            self.pending_perm_del_key = None;
        }

        if store_search_open && !self.last_search_open {
            let fh = self.search_input.focus_handle(cx);
            window.focus(&fh, cx);
        }
        // Drawer hover đóng/mở lại tháo input khỏi cây element → mất focus; khi search
        // vẫn bật thì refocus mỗi lần drawer vừa mở lại (transition false→true).
        if store_search_open && store_drawer_open && !self.last_drawer_open && self.last_drawer_open_set {
            let fh = self.search_input.focus_handle(cx);
            window.focus(&fh, cx);
        }
        if self.last_drawer_open != store_drawer_open || !self.last_drawer_open_set {
            self.last_drawer_open = store_drawer_open;
            self.last_drawer_open_set = true;
        }
        self.last_search_open = store_search_open;

        // Đồng bộ placeholder khi người dùng đổi ngôn ngữ VI/EN.
        if self.last_lang != lang {
            self.last_lang = lang;
            let search_ph = t(lang, "Tìm kiếm", "Search");
            self.search_input
                .update(cx, |st, cx| st.set_placeholder(search_ph, window, cx));
        }

        // Đồng bộ ngược nếu `store.search` bị xoá từ bên ngoài (vd đăng xuất / reset).
        if store_search != self.last_search_sync {
            self.last_search_sync = store_search.clone();
            self.search_input
                .update(cx, |st, cx| st.set_value(store_search, window, cx));
        }

        let main_pane: AnyElement = match rail_tab {
            1 => self.render_contacts_sidebar(pal, lang, cx),
            2 => self.render_notifications_pane(pal, lang, cx),
            4 => self.render_trash_pane(pal, lang, cx),
            _ => self.render_threads_pane(pal, lang, window, cx),
        };

        let live_vw = logical(window.viewport_size().width) as f64;
        let effective_vw = if live_vw > 100.0 { live_vw } else { viewport.0 };
        let is_mobile = effective_vw > 100.0 && effective_vw < crate::ui::MOBILE_BP;
        let sidebar_w = compute_sidebar_width(compact_layout, effective_vw);

        let mut root = div()
            .id("main-sidebar")
            .w(px(sidebar_w))
            .h_full()
            .flex_shrink_0()
            .bg(pal.bg2)
            .when(!is_mobile, |d| {
                d.border_r_1().border_color(if compact_layout {
                    pal.border_strong
                } else {
                    pal.line_soft
                })
            })
            .flex()
            .flex_col()
            .overflow_hidden()
            .child(main_pane);

        // Dải tiến trình đồng bộ lịch sử ở mép dưới cột danh sách hội thoại.
        if sync_prog.running {
            let strip_lbl = if sync_prog.messages > 0 {
                if lang.is_en() {
                    format!(
                        "Syncing · {} msgs ({}%)",
                        sync_prog.messages, sync_prog.percent
                    )
                } else {
                    format!(
                        "Đang đồng bộ · {} tin ({}%)",
                        sync_prog.messages, sync_prog.percent
                    )
                }
            } else if !sync_prog.status.trim().is_empty() {
                sync_prog.status.clone()
            } else {
                t(lang, "Đang đồng bộ tin nhắn…", "Syncing messages…").to_string()
            };
            let pct = (sync_prog.percent as f32 / 100.0).clamp(0.04, 1.0);
            let st_sync = self.store.clone();
            root = root.child(
                div()
                    .id("sidebar-sync-strip")
                    .w_full()
                    .flex_shrink_0()
                    .px(px(12.0))
                    .py(px(8.0))
                    .bg(pal.surface)
                    .border_t_1()
                    .border_color(pal.border)
                    .flex()
                    .flex_col()
                    .gap(px(5.0))
                    .cursor_pointer()
                    .hover(move |s| s.bg(pal.surface2))
                    .on_click(move |_, _, cx| {
                        cx.stop_propagation();
                        st_sync.update(cx, |s, cx| {
                            s.sync_open = true;
                            cx.notify();
                        });
                    })
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.0))
                            .child(icon(IconKind::Sync, 13.0, pal.accent_fg))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_size(px(11.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(pal.text2)
                                    .truncate()
                                    .child(strip_lbl),
                            ),
                    )
                    .child(
                        div()
                            .w_full()
                            .h(px(4.0))
                            .rounded_full()
                            .bg(pal.surface3)
                            .overflow_hidden()
                            .child(
                                div()
                                    .h_full()
                                    .w(relative(pct))
                                    .rounded_full()
                                    .bg(pal.accent),
                            ),
                    ),
            );
        }

        root
    }
}

// ---------------------------------------------------------------------------
// Các thành phần con tái sử dụng cho dòng hội thoại & trạng thái rỗng
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn render_thread_row(
    store: &Entity<AppStore>,
    thread: &api::Thread,
    active: bool,
    label_colors: &[String],
    id_prefix: &'static str,
    from_search: bool,
    pal: Palette,
    lang: Lang,
    cx: &mut App,
) -> AnyElement {
    let tid = thread.id.clone();
    let time = fmt_rel_time(thread.last_ts, lang);

    let sender_prefix = if thread.last.is_empty() || thread.oa {
        String::new()
    } else if thread.last_mine {
        t(lang, "Bạn: ", "You: ").to_string()
    } else if thread.group && !thread.last_sender.is_empty() {
        format!("{}: ", short_sender_name(&thread.last_sender))
    } else {
        String::new()
    };

    // Chống trùng lặp tiền tố người gửi (vd "Bạn: Bạn: ..." ở My Documents / 1-1
    // hoặc "Vinh: Võ Như Vinh: ..." ở nhóm) — gọt sạch TRƯỚC khi nhận diện `preview_parts`
    // để icon loại tin (`[Ảnh]`, `[Tệp]`...) luôn đồng nhất trước và sau khi bấm chọn hội thoại.
    let stripped_last = {
        let mut p = thread.last.clone();
        if !sender_prefix.is_empty() {
            loop {
                let mut stripped = false;
                for pat in ["Bạn: ", "You: ", "Bạn:", "You:"] {
                    if let Some(rest) = p.strip_prefix(pat) {
                        p = rest.trim_start().to_string();
                        stripped = true;
                        break;
                    }
                }
                if !stripped && thread.group && !thread.last_sender.is_empty() {
                    let full_s = thread.last_sender.trim();
                    let short_s = short_sender_name(full_s);
                    for name in [full_s, short_s.as_str()] {
                        if !name.is_empty() {
                            let pref_sp = format!("{name}: ");
                            let pref_raw = format!("{name}:");
                            if let Some(rest) = p
                                .strip_prefix(&pref_sp)
                                .or_else(|| p.strip_prefix(&pref_raw))
                            {
                                p = rest.trim_start().to_string();
                                stripped = true;
                                break;
                            }
                        }
                    }
                }
                if !stripped {
                    break;
                }
            }
        }
        p
    };

    let is_e2ee_preview = stripped_last == "[Tin nhắn mã hoá đầu cuối]"
        || api::is_e2ee_ciphertext(&stripped_last);
    let preview_icon = if is_e2ee_preview {
        Some(IconKind::Lock)
    } else {
        preview_parts(&stripped_last).map(|(ic, _)| preview_icon_kind(ic))
    };
    let preview = if stripped_last.is_empty() {
        if thread.group {
            t(lang, "Nhóm", "Group").to_string()
        } else {
            t(lang, "Chưa có tin nhắn", "No messages yet").to_string()
        }
    } else if is_e2ee_preview {
        t(
            lang,
            "Tin nhắn được mã hoá đầu cuối",
            "End-to-end encrypted message",
        )
        .to_string()
    } else if let Some(loc) = localize_preview(&stripped_last, lang) {
        loc.to_string()
    } else {
        stripped_last
    };

    let is_online = !thread.group
        && !thread.oa
        && !thread.cloud
        && matches!(thread.presence.as_str(), "online" | "1");
    let has_unread = thread.unread > 0 && !active;

    let avatar_el = render_thread_avatar(store, thread, is_online, pal, cx);
    let avatar_btn = div().flex_shrink_0().child(avatar_el);

    // Hàng 1: Tên (13.5px) + OA/Ghim + Thời gian (10.5px faint) khớp 1:1 `.tname`/`.ttime` trên `main`
    let name_color = if (active || has_unread) && pal.is_dark {
        hex(0xffffff)
    } else if pal.is_dark {
        hex(0xdde6f5)
    } else {
        pal.text
    };
    let mut name_row = div()
        .w_full()
        .flex()
        .items_center()
        .gap(px(5.0))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_size(px(13.5))
                .font_weight(if has_unread {
                    FontWeight::BOLD
                } else {
                    FontWeight::MEDIUM
                })
                .text_color(name_color)
                .truncate()
                .child(thread.name.clone()),
        );

    if thread.oa {
        name_row = name_row.child(
            div()
                .px(px(4.0))
                .py(px(1.0))
                .rounded(px(4.0))
                .bg(hexa(0xf59e0b, 0.16))
                .text_size(px(9.5))
                .font_weight(FontWeight::BOLD)
                .text_color(pal.amber)
                .flex_shrink_0()
                .child("OA"),
        );
    }
    if thread.pinned {
        name_row = name_row.child(icon(IconKind::Pin, 11.5, pal.accent_fg));
    }
    if !time.is_empty() {
        name_row = name_row.child(
            div()
                .flex_shrink_0()
                .text_size(px(10.5))
                .text_color(if has_unread { pal.accent_fg } else { pal.faint })
                .child(time),
        );
    }

    // Hàng 2: Chấm nhãn phân loại + Icon loại tin + Nội dung xem trước (12.5px) + Mute/Hidden + Huy hiệu chưa đọc
    let mut sub_row = div().w_full().flex().items_center().gap(px(5.0));

    for col in label_colors {
        sub_row = sub_row.child(
            div()
                .size(px(7.0))
                .rounded_full()
                .flex_shrink_0()
                .bg(parse_hex_color(col, pal.accent)),
        );
    }

    let active_draft = store
        .read(cx)
        .thread_drafts
        .get(&thread.id)
        .filter(|d| !d.is_empty())
        .cloned();

    if let Some(draft) = active_draft {
        sub_row = sub_row.child(
            div()
                .flex_shrink_0()
                .text_size(px(12.5))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(pal.danger)
                .child(t(lang, "Chưa gửi:", "Draft:")),
        );
        let draft_preview = format_draft_preview(&draft, lang);
        sub_row = sub_row.child(render_inline_preview_text(
            store,
            &draft_preview,
            12.5,
            pal.text2,
            FontWeight::NORMAL,
            cx,
        ));
    } else {
        if let Some(ico) = preview_icon {
            sub_row = sub_row.child(icon(ico, 12.0, pal.muted));
        }

        let preview_full = if sender_prefix.is_empty() {
            preview
        } else {
            format!("{sender_prefix}{preview}")
        };
        sub_row = sub_row.child(render_inline_preview_text(
            store,
            &preview_full,
            12.5,
            if has_unread { pal.text2 } else { pal.muted },
            if has_unread {
                FontWeight::MEDIUM
            } else {
                FontWeight::NORMAL
            },
            cx,
        ));
    }

    if thread.muted {
        sub_row = sub_row.child(icon(IconKind::Mute, 12.0, pal.faint));
    }
    if thread.hidden {
        sub_row = sub_row.child(icon(IconKind::EyeOff, 12.0, pal.amber));
    }
    let has_mention = has_unread && store.read(cx).thread_has_unread_mention(thread);
    if has_mention {
        let mention_tip = t(lang, "Bạn được nhắc tên", "You were mentioned");
        sub_row = sub_row.child(
            div()
                .id(ElementId::Name(SharedString::from(format!(
                    "{id_prefix}-mention-{}",
                    thread.id
                ))))
                .min_w(px(18.0))
                .h(px(18.0))
                .px(px(4.0))
                .rounded_full()
                .bg(pal.accent)
                .flex()
                .items_center()
                .justify_center()
                .flex_shrink_0()
                .text_size(px(10.5))
                .font_weight(FontWeight::BOLD)
                .text_color(hex(0xffffff))
                .tooltip(move |window, cx| Tooltip::new(mention_tip).build(window, cx))
                .child("@"),
        );
    }
    if has_unread {
        let unread_label = format_unread_pill(thread.unread);
        let (bg, fg) = if thread.muted {
            (pal.surface3, pal.muted)
        } else {
            (pal.badge, hex(0xffffff))
        };
        sub_row = sub_row.child(count_badge(unread_label, bg, fg, !thread.muted));
    }

    let mut meta_col = div()
        .flex_1()
        .min_w_0()
        .flex()
        .flex_col()
        .justify_center()
        .gap(px(2.0))
        .child(name_row)
        .child(sub_row);

    // Hàng 3 (tùy chọn): Reaction mới nhất (chỉ hiện khi chưa mở xem hội thoại đó)
    if let Some((ricon, rwho)) = thread.last_reaction.as_ref().filter(|_| !active) {
        meta_col = meta_col.child(
            div()
                .w_full()
                .flex()
                .items_center()
                .gap(px(4.0))
                .child(render_mini_reaction_glyph(store, ricon, cx))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_size(px(11.0))
                        .text_color(pal.muted)
                        .truncate()
                        .child(rwho.clone()),
                ),
        );
    }

    let row_bg = if active {
        pal.accent_soft
    } else {
        gpui::transparent_black()
    };
    let row_border = if active {
        if pal.is_dark {
            hexa(pal.accent_rgb, 0.28)
        } else {
            hexa(pal.accent_rgb, 0.24)
        }
    } else {
        gpui::transparent_black()
    };
    let hover_bg = if active {
        pal.accent_soft
    } else if pal.is_dark {
        hexa(0xffffff, 0.045)
    } else {
        pal.surface2
    };

    let st_left = store.clone();
    let tid_left = tid.clone();
    let st_right = store.clone();
    let tid_right = tid.clone();

    div()
        .w_full()
        .h(px(THREAD_ROW_HEIGHT_PX))
        .flex_shrink_0()
        .overflow_hidden()
        .px(px(7.0))
        .py(px(1.0))
        .child(
            div()
                .id(ElementId::Name(SharedString::from(format!(
                    "{id_prefix}-{tid}"
                ))))
                .w_full()
                .h_full()
                .overflow_hidden()
                .px(px(9.0))
                .rounded(px(11.0))
                .bg(row_bg)
                .border_1()
                .border_color(row_border)
                .flex()
                .items_center()
                .gap(px(10.0))
                .cursor_pointer()
                .hover(move |s| s.bg(hover_bg))
                .on_click(move |_, _, cx| {
                    cx.stop_propagation();
                    st_left.update(cx, |s, cx| {
                        s.thread_menu = None;
                        if from_search {
                            push_recent_search(s, tid_left.clone());
                            s.search_open = false;
                            s.search.clear();
                            s.pin_check_query.clear();
                            s.pin_matched_tids.clear();
                            s.pin_check_gen = s.pin_check_gen.wrapping_add(1);
                            s.search_scope = 0;
                            s.search_msg_filter = None;
                            s.global_msg_search_hits.clear();
                            s.global_msg_search_limit = 20;
                            cx.notify();
                        }
                    });
                    chat_actions::select_thread(st_left.clone(), tid_left.clone(), cx);
                })
                .on_mouse_down(MouseButton::Right, move |ev, _, cx| {
                    cx.stop_propagation();
                    let x = logical(ev.position.x) as f64;
                    let y = logical(ev.position.y) as f64;
                    st_right.update(cx, |s, cx| {
                        s.thread_mute_sub = false;
                        s.thread_menu = Some((tid_right.clone(), x, y));
                        cx.notify();
                    });
                })
                .child(avatar_btn)
                .child(meta_col),
        )
        .into_any_element()
}

fn render_thread_avatar(
    store: &Entity<AppStore>,
    thread: &api::Thread,
    is_online: bool,
    pal: Palette,
    cx: &mut App,
) -> AnyElement {
    let avatar_src = thread.avatar.trim();
    let has_group_stack = thread.group
        && avatar_src.is_empty()
        && thread.member_avatars.iter().any(|u| !u.trim().is_empty());

    let core_el: AnyElement = if thread.cloud && avatar_src.is_empty() {
        div()
            .size(px(44.0))
            .rounded_full()
            .bg(pal.accent)
            .flex()
            .items_center()
            .justify_center()
            .child(icon(IconKind::Cloud, 22.0, hex(0xffffff)))
            .into_any_element()
    } else if has_group_stack {
        render_group_avatar(
            store,
            avatar_src,
            &thread.name,
            &thread.member_avatars,
            thread.member,
            44.0,
            pal.bg2,
            pal,
            cx,
        )
    } else {
        render_avatar(
            store,
            avatar_src,
            if thread.oa && avatar_src.is_empty() {
                "OA"
            } else {
                &thread.name
            },
            44.0,
            is_online,
            pal,
            cx,
        )
    };

    let mut wrap = div()
        .relative()
        .size(px(44.0))
        .flex_shrink_0()
        .child(core_el);

    if !is_online {
        if thread.oa {
            wrap = wrap.child(
                div()
                    .absolute()
                    .bottom(px(-1.0))
                    .right(px(-1.0))
                    .size(px(16.0))
                    .rounded_full()
                    .bg(pal.amber)
                    .border_2()
                    .border_color(pal.bg2)
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(icon(IconKind::Check, 9.0, hex(0xffffff))),
            );
        } else if thread.group && !has_group_stack {
            wrap = wrap.child(
                div()
                    .absolute()
                    .bottom(px(-1.0))
                    .right(px(-1.0))
                    .size(px(16.0))
                    .rounded_full()
                    .bg(pal.surface3)
                    .border_2()
                    .border_color(pal.bg2)
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(icon(IconKind::Users, 9.0, pal.text2)),
            );
        } else if thread.cloud && !avatar_src.is_empty() {
            wrap = wrap.child(
                div()
                    .absolute()
                    .bottom(px(-1.0))
                    .right(px(-1.0))
                    .size(px(16.0))
                    .rounded_full()
                    .bg(pal.accent)
                    .border_2()
                    .border_color(pal.bg2)
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(icon(IconKind::Cloud, 9.0, hex(0xffffff))),
            );
        }
    }

    wrap.into_any_element()
}

fn render_strangers_group_row(
    store: &Entity<AppStore>,
    count: usize,
    unread: i64,
    last_ts: i64,
    pal: Palette,
    lang: Lang,
) -> AnyElement {
    let time = fmt_rel_time(last_ts, lang);
    let st = store.clone();

    let mut sub_row = div().w_full().flex().items_center().gap(px(6.0)).child(
        div()
            .flex_1()
            .min_w_0()
            .text_size(px(12.0))
            .text_color(if unread > 0 { pal.text2 } else { pal.muted })
            .truncate()
            .child(format!(
                "{count} · {}",
                t(lang, "Chưa có trong danh bạ", "Not in contacts")
            )),
    );
    if unread > 0 {
        sub_row = sub_row.child(count_badge(
            format_unread_pill(unread),
            pal.badge,
            hex(0xffffff),
            true,
        ));
    }

    let hover_bg = if pal.is_dark {
        hexa(0xffffff, 0.045)
    } else {
        pal.surface2
    };

    div()
        .w_full()
        .h(px(THREAD_ROW_HEIGHT_PX))
        .px(px(7.0))
        .py(px(1.0))
        .child(
            div()
                .id("sidebar-strangers-group-row")
                .w_full()
                .h_full()
                .px(px(9.0))
                .rounded(px(11.0))
                .border_1()
                .border_color(gpui::transparent_black())
                .flex()
                .items_center()
                .gap(px(10.0))
                .cursor_pointer()
                .hover(move |s| s.bg(hover_bg))
                .on_click(move |_, _, cx| {
                    cx.stop_propagation();
                    st.update(cx, |s, cx| {
                        s.thread_menu = None;
                        s.stranger_filter = true;
                        cx.notify();
                    });
                })
                .child(
                    div()
                        .size(px(44.0))
                        .rounded_full()
                        .bg(hexa(0xf59e0b, 0.16))
                        .border_1()
                        .border_color(hexa(0xf59e0b, 0.35))
                        .flex()
                        .items_center()
                        .justify_center()
                        .flex_shrink_0()
                        .child(icon(IconKind::Users, 20.0, pal.amber)),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .justify_center()
                        .gap(px(2.0))
                        .child(
                            div()
                                .w_full()
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap(px(6.0))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .text_size(px(14.0))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(pal.text)
                                        .truncate()
                                        .child(t(lang, "Tin nhắn từ người lạ", "Stranger messages")),
                                )
                                .children((!time.is_empty()).then(|| {
                                    div()
                                        .flex_shrink_0()
                                        .text_size(px(11.0))
                                        .text_color(pal.muted)
                                        .child(time)
                                })),
                        )
                        .child(sub_row),
                ),
        )
        .into_any_element()
}

fn render_mini_reaction_glyph(
    store: &Entity<AppStore>,
    code: &str,
    cx: &mut App,
) -> AnyElement {
    crate::ui::reaction::render_reaction_glyph_for_store(store, code, 14.0, cx)
}

fn filter_chip_el(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    dot_color: Option<Hsla>,
    active: bool,
    pal: Palette,
    on_click: impl Fn(&mut Window, &mut App) + 'static,
) -> AnyElement {
    let mut chip = div()
        .id(id)
        .px(px(8.0))
        .py(px(4.0))
        .rounded_full()
        .bg(if active {
            pal.accent_soft
        } else {
            pal.surface2
        })
        .border_1()
        .border_color(if active { pal.accent } else { pal.border })
        .flex()
        .items_center()
        .gap(px(5.0))
        .text_size(px(11.5))
        .font_weight(if active {
            FontWeight::SEMIBOLD
        } else {
            FontWeight::MEDIUM
        })
        .text_color(if active { pal.accent_fg } else { pal.text2 })
        .cursor_pointer()
        .hover(move |s| s.bg(pal.surface3))
        .on_click(move |_, window, cx| {
            cx.stop_propagation();
            on_click(window, cx);
        });

    if let Some(c) = dot_color {
        chip = chip.child(div().size(px(7.0)).rounded_full().bg(c).flex_shrink_0());
    }
    chip.child(label.into()).into_any_element()
}

fn section_title(label: impl Into<SharedString>, pal: Palette) -> AnyElement {
    div()
        .text_size(px(11.5))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(pal.muted)
        .child(label.into())
        .into_any_element()
}

fn centered_note(label: impl Into<SharedString>, pal: Palette) -> AnyElement {
    div()
        .w_full()
        .px(px(16.0))
        .py(px(28.0))
        .text_size(px(12.5))
        .text_color(pal.muted)
        .text_center()
        .child(label.into())
        .into_any_element()
}

fn render_skeleton_rows(count: usize, pal: Palette) -> AnyElement {
    let mut col = div().w_full().flex().flex_col().p(px(10.0)).gap(px(10.0));
    for _ in 0..count {
        col = col.child(
            div()
                .w_full()
                .flex()
                .items_center()
                .gap(px(10.0))
                .child(div().size(px(42.0)).rounded_full().bg(pal.surface2).flex_shrink_0())
                .child(
                    div()
                        .flex_1()
                        .flex()
                        .flex_col()
                        .gap(px(6.0))
                        .child(div().w(px(130.0)).h(px(11.0)).rounded(px(5.0)).bg(pal.surface2))
                        .child(div().w_full().h(px(9.0)).rounded(px(5.0)).bg(pal.surface)),
                ),
        );
    }
    col.into_any_element()
}

fn render_threads_empty_state(
    stranger_mode: bool,
    tab_other: bool,
    no_threads_at_all: bool,
    pal: Palette,
    lang: Lang,
) -> AnyElement {
    let title = if stranger_mode {
        t(lang, "Không có tin nhắn từ người lạ", "No stranger messages")
    } else if no_threads_at_all {
        t(lang, "Chưa có hội thoại", "No conversations yet")
    } else if tab_other {
        t(lang, "Không có tin nhắn khác", "No other messages")
    } else {
        t(lang, "Không có hội thoại khớp", "No matching conversations")
    };
    let sub = if stranger_mode {
        t(
            lang,
            "Tin nhắn từ người chưa có trong danh bạ sẽ xuất hiện ở đây.",
            "Messages from people not in your contacts will appear here.",
        )
    } else if tab_other {
        t(
            lang,
            "Hội thoại chuyển sang Khác sẽ xuất hiện ở đây.",
            "Archived conversations will appear here.",
        )
    } else if no_threads_at_all {
        t(
            lang,
            "Bắt đầu trò chuyện mới hoặc đồng bộ lịch sử từ điện thoại.",
            "Start a new chat or sync history from your phone.",
        )
    } else {
        t(
            lang,
            "Thử xoá bộ lọc chưa đọc hoặc thẻ phân loại hiện tại.",
            "Try clearing the unread or label filter.",
        )
    };

    let logo_el: AnyElement = if let Some(logo) = media_cache::zalux_logo() {
        img(ImageSource::Render(logo))
            .size(px(44.0))
            .rounded(px(11.0))
            .object_fit(ObjectFit::Cover)
            .opacity(0.8)
            .into_any_element()
    } else {
        div()
            .size(px(44.0))
            .rounded(px(11.0))
            .bg(pal.surface2)
            .flex()
            .items_center()
            .justify_center()
            .child(icon(IconKind::Chat, 22.0, pal.faint))
            .into_any_element()
    };

    div()
        .w_full()
        .flex_1()
        .px(px(22.0))
        .py(px(36.0))
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .gap(px(10.0))
        .child(logo_el)
        .child(
            div()
                .text_size(px(13.5))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(pal.text2)
                .text_center()
                .child(title),
        )
        .child(
            div()
                .text_size(px(12.0))
                .text_color(pal.muted)
                .text_center()
                .child(sub),
        )
        .into_any_element()
}

fn render_icon_empty_state(
    kind: IconKind,
    title: &'static str,
    sub: &'static str,
    pal: Palette,
) -> AnyElement {
    div()
        .w_full()
        .px(px(20.0))
        .py(px(42.0))
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .gap(px(10.0))
        .child(
            div()
                .size(px(46.0))
                .rounded_full()
                .bg(pal.surface2)
                .flex()
                .items_center()
                .justify_center()
                .child(icon(kind, 22.0, pal.faint)),
        )
        .child(
            div()
                .text_size(px(13.5))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(pal.text2)
                .text_center()
                .child(title),
        )
        .child(
            div()
                .text_size(px(12.0))
                .text_color(pal.muted)
                .text_center()
                .child(sub),
        )
        .into_any_element()
}

/// Tính bề rộng cột Sidebar nhất quán giữa `SidebarView` và overlay bộ lọc trên `RootShell`.
pub(crate) fn compute_sidebar_width(compact_layout: bool, effective_vw: f64) -> f32 {
    if effective_vw > 100.0 && effective_vw < crate::ui::MOBILE_BP {
        effective_vw as f32
    } else if compact_layout {
        (effective_vw as f32 - 64.0 - 44.0).clamp(SIDEBAR_COMPACT_WIDTH_PX, 324.0)
    } else if effective_vw < 1060.0 {
        286.0
    } else {
        SIDEBAR_WIDTH_PX
    }
}

/// Dropdown Phân loại nổi trên tầng `RootShell` (backdrop toàn cửa sổ chặn cả chuột trái/phải,
/// nằm DƯỚI mọi Context Menu & Modal toàn cục để không bao giờ đè lên Modal/Menu khác).
pub(crate) fn render_side_filter_overlay(
    store: &Entity<AppStore>,
    left_px: f32,
    top_px: f32,
    width_px: f32,
    cx: &mut App,
) -> Option<AnyElement> {
    let (
        pal,
        lang,
        open,
        only_unread,
        only_groups,
        active_label,
        labels,
    ) = {
        let s = store.read(cx);
        let in_search = s.search_open || !s.search.trim().is_empty();
        let show = s.rail_tab == 0 && !in_search && s.side_filter_open;
        if !show {
            return None;
        }
        (
            palette(&s.shell_settings.theme),
            s.lang(),
            show,
            s.only_unread,
            s.only_groups,
            s.label_filter,
            s.conv_labels.clone(),
        )
    };
    if !open {
        return None;
    }

    let st_backdrop_l = store.clone();
    let st_backdrop_r = store.clone();
    let st_all = store.clone();
    let st_unr = store.clone();
    let st_grp_f = store.clone();
    let st_mgr = store.clone();
    let all_on = !only_unread && !only_groups && active_label.is_none();

    let quick_row = div()
        .w_full()
        .flex()
        .flex_wrap()
        .items_center()
        .gap(px(6.0))
        .child(filter_chip_el(
            "filter-chip-all",
            t(lang, "Tất cả", "All"),
            None,
            all_on,
            pal,
            move |_, cx| {
                st_all.update(cx, |s, cx| {
                    s.only_unread = false;
                    s.only_groups = false;
                    s.label_filter = None;
                    s.side_filter_open = false;
                    cx.notify();
                });
            },
        ))
        .child(filter_chip_el(
            "filter-chip-unread",
            t(lang, "Chưa đọc", "Unread"),
            None,
            only_unread,
            pal,
            move |_, cx| {
                st_unr.update(cx, |s, cx| {
                    s.only_unread = !s.only_unread;
                    cx.notify();
                });
            },
        ))
        .child(filter_chip_el(
            "filter-chip-groups",
            t(lang, "Nhóm", "Groups"),
            None,
            only_groups,
            pal,
            move |_, cx| {
                st_grp_f.update(cx, |s, cx| {
                    s.only_groups = !s.only_groups;
                    cx.notify();
                });
            },
        ));

    let mut labels_list = div()
        .id("side-filter-labels-scroll")
        .w_full()
        .max_h(px(210.0))
        .overflow_y_scroll()
        .flex()
        .flex_col()
        .gap(px(3.0));

    if labels.is_empty() {
        labels_list = labels_list.child(
            div()
                .py(px(10.0))
                .px(px(6.0))
                .text_size(px(12.0))
                .text_color(pal.muted)
                .child(t(
                    lang,
                    "Chưa có thẻ phân loại nào",
                    "No classification labels yet",
                )),
        );
    } else {
        for lb in &labels {
            let lid = lb.id;
            let lb_on = active_label == Some(lid);
            let dot_color = parse_hex_color(&lb.color, pal.accent);
            let st_lb = store.clone();
            let mut row_bg = dot_color;
            row_bg.a = if pal.is_dark { 0.18 } else { 0.12 };
            labels_list = labels_list.child(
                div()
                    .id(ElementId::Name(SharedString::from(format!(
                        "filter-dd-lb-{lid}"
                    ))))
                    .w_full()
                    .px(px(9.0))
                    .py(px(7.0))
                    .rounded(px(8.0))
                    .bg(if lb_on {
                        row_bg
                    } else {
                        gpui::transparent_black()
                    })
                    .flex()
                    .items_center()
                    .gap(px(9.0))
                    .cursor_pointer()
                    .hover(move |s| s.bg(if lb_on { row_bg } else { pal.surface2 }))
                    .on_click(move |_, _, cx| {
                        cx.stop_propagation();
                        st_lb.update(cx, |s, cx| {
                            s.label_filter = if s.label_filter == Some(lid) {
                                None
                            } else {
                                Some(lid)
                            };
                            s.side_filter_open = false;
                            cx.notify();
                        });
                    })
                    .child(
                        div()
                            .size(px(9.0))
                            .rounded_full()
                            .bg(dot_color)
                            .flex_shrink_0(),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_size(px(12.5))
                            .font_weight(if lb_on {
                                FontWeight::SEMIBOLD
                            } else {
                                FontWeight::MEDIUM
                            })
                            .text_color(pal.text)
                            .truncate()
                            .child(lb.text.clone()),
                    )
                    .when(lb_on, |el| el.child(icon(IconKind::Check, 13.0, dot_color))),
            );
        }
    }

    let footer_mgr = div()
        .id("filter-dd-manage-labels")
        .w_full()
        .px(px(12.0))
        .py(px(9.0))
        .border_t_1()
        .border_color(pal.border)
        .bg(pal.surface2)
        .flex()
        .items_center()
        .gap(px(8.0))
        .cursor_pointer()
        .hover(move |s| s.bg(pal.surface3))
        .on_click(move |_, _, cx| {
            cx.stop_propagation();
            st_mgr.update(cx, |s, cx| {
                s.side_filter_open = false;
                s.label_manager_open = true;
                cx.notify();
            });
        })
        .child(icon(IconKind::Edit, 13.0, pal.accent_fg))
        .child(
            div()
                .flex_1()
                .text_size(px(12.5))
                .font_weight(FontWeight::MEDIUM)
                .text_color(pal.accent_fg)
                .child(t(lang, "Quản lý thẻ phân loại", "Manage labels")),
        )
        .child(icon(IconKind::ChevronRight, 12.0, pal.muted));

    let dropdown_card = div()
        .id("side-filter-dropdown-card")
        .absolute()
        .top(px(top_px))
        .left(px(left_px))
        .w(px(width_px))
        .rounded(px(12.0))
        .bg(pal.glass)
        .border_1()
        .border_color(pal.border_strong)
        .shadow_lg()
        .overflow_hidden()
        .occlude()
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
        .flex()
        .flex_col()
        .child(
            div()
                .px(px(11.0))
                .pt(px(10.0))
                .pb(px(9.0))
                .border_b_1()
                .border_color(pal.border)
                .flex()
                .flex_col()
                .gap(px(6.0))
                .child(
                    div()
                        .text_size(px(10.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(pal.muted)
                        .child(t(lang, "Lọc nhanh", "Quick filters")),
                )
                .child(quick_row),
        )
        .child(
            div()
                .px(px(8.0))
                .py(px(8.0))
                .flex()
                .flex_col()
                .gap(px(5.0))
                .child(
                    div()
                        .px(px(4.0))
                        .text_size(px(10.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(pal.muted)
                        .child(t(lang, "Thẻ phân loại", "Labels")),
                )
                .child(labels_list),
        )
        .child(footer_mgr)
        .with_animation(
            "side-filter-dropdown-enter",
            Animation::new(Duration::from_millis(160)).with_easing(|t| 1.0 - (1.0 - t).powi(4)),
            |el, delta| el.opacity(delta).mt(px((1.0 - delta) * -6.0)),
        );

    Some(
        div()
            .absolute()
            .top_0()
            .left_0()
            .right_0()
            .bottom_0()
            .child(
                div()
                    .id("side-filter-backdrop")
                    .absolute()
                    .top_0()
                    .left_0()
                    .right_0()
                    .bottom_0()
                    .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                        cx.stop_propagation();
                        st_backdrop_l.update(cx, |s, cx| {
                            s.side_filter_open = false;
                            cx.notify();
                        });
                    })
                    .on_mouse_down(MouseButton::Right, move |_, _, cx| {
                        cx.stop_propagation();
                        st_backdrop_r.update(cx, |s, cx| {
                            s.side_filter_open = false;
                            cx.notify();
                        });
                    }),
            )
            .child(dropdown_card)
            .into_any_element(),
    )
}

// ---------------------------------------------------------------------------
// Kiểm thử đơn vị bộ lọc hội thoại & mã PIN ẩn trò chuyện
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn thread(hidden: bool, muted: bool, archived: bool) -> api::Thread {
        api::Thread {
            hidden,
            muted,
            archived,
            ..Default::default()
        }
    }

    #[test]
    fn uu_tien_khac_phan_loai_dung() {
        assert!(!is_other_thread(&thread(false, false, false)));
        // Tắt thông báo KHÔNG đẩy sang Khác — chỉ archived mới vào Khác.
        assert!(!is_other_thread(&thread(false, true, false)));
        assert!(is_other_thread(&thread(false, false, true)));
        assert!(is_other_thread(&thread(true, true, true)));
    }

    #[test]
    fn sidebar_chi_hien_hoi_thoai_co_hoat_dong_hoac_ghim() {
        let idle_friend = api::Thread {
            id: "u1".into(),
            name: "Bạn chưa nhắn".into(),
            ..Default::default()
        };
        assert!(!is_active_conversation(&idle_friend, None));
        assert!(is_active_conversation(&idle_friend, Some("u1")));

        let pinned_only = api::Thread {
            id: "u2".into(),
            pinned: true,
            ..Default::default()
        };
        assert!(is_active_conversation(&pinned_only, None));

        let phantom = api::Thread {
            id: "u3".into(),
            last_ts: 1700000000000,
            last: "   ".into(),
            ..Default::default()
        };
        assert!(!is_active_conversation(&phantom, None));
        assert!(is_active_conversation(&phantom, Some("u3")));

        let real_msg = api::Thread {
            id: "u3b".into(),
            last_ts: 1700000000000,
            last: "Xin chào".into(),
            ..Default::default()
        };
        assert!(is_active_conversation(&real_msg, None));

        let unread_only = api::Thread {
            id: "u3c".into(),
            unread: 2,
            ..Default::default()
        };
        assert!(is_active_conversation(&unread_only, None));

        let cloud = api::Thread {
            id: "u4".into(),
            cloud: true,
            ..Default::default()
        };
        assert!(is_active_conversation(&cloud, None));
        assert!(thread_matches_search_query(&cloud, "my document", true));
        assert!(thread_matches_search_query(&cloud, "my documents", true));
        assert!(thread_matches_search_query(&cloud, "cloud cua toi", true));
        assert!(thread_matches_search_query(&cloud, "truyen file", true));
        assert!(!thread_matches_search_query(&cloud, "nguyen van a", true));
    }

    #[test]
    fn phan_loai_nguoi_la_chinh_xac() {
        let stranger = api::Thread {
            id: "s1".into(),
            last: "Chào bạn".into(),
            ..Default::default()
        };
        assert!(is_stranger_thread(&stranger));

        assert!(!is_stranger_thread(&api::Thread {
            is_friend: true,
            ..stranger.clone()
        }));
        assert!(!is_stranger_thread(&api::Thread {
            group: true,
            ..stranger.clone()
        }));
        assert!(!is_stranger_thread(&api::Thread {
            oa: true,
            ..stranger.clone()
        }));
        assert!(!is_stranger_thread(&api::Thread {
            cloud: true,
            ..stranger.clone()
        }));
        assert!(!is_stranger_thread(&api::Thread {
            pinned: true,
            ..stranger.clone()
        }));
        assert!(!is_stranger_thread(&api::Thread {
            archived: true,
            ..stranger.clone()
        }));
        assert!(!is_stranger_thread(&api::Thread {
            hidden: true,
            ..stranger.clone()
        }));
    }

    #[test]
    fn nhom_nguoi_la_chen_dung_vi_tri_sau_ghim_theo_thoi_gian() {
        let pinned_old = api::Thread {
            id: "p1".into(),
            is_friend: true,
            pinned: true,
            last: "Ghim".into(),
            last_ts: 100,
            ..Default::default()
        };
        let friend_new = api::Thread {
            id: "f1".into(),
            is_friend: true,
            last: "Mới".into(),
            last_ts: 500,
            ..Default::default()
        };
        let stranger_a = api::Thread {
            id: "s1".into(),
            is_friend: false,
            last: "Lạ 1".into(),
            last_ts: 400,
            unread: 2,
            ..Default::default()
        };
        let stranger_b = api::Thread {
            id: "s2".into(),
            is_friend: false,
            last: "Lạ 2".into(),
            last_ts: 250,
            unread: 1,
            ..Default::default()
        };
        let friend_old = api::Thread {
            id: "f2".into(),
            is_friend: true,
            last: "Cũ".into(),
            last_ts: 200,
            ..Default::default()
        };

        let pool = vec![
            pinned_old.clone(),
            friend_new.clone(),
            stranger_a.clone(),
            stranger_b.clone(),
            friend_old.clone(),
        ];

        let entries = build_sidebar_entries(&pool, false, false, false, false, None);
        assert_eq!(entries.len(), 4);
        assert_eq!(entries[0], SidebarEntry::Thread(pinned_old.clone()));
        assert_eq!(entries[1], SidebarEntry::Thread(friend_new.clone()));
        assert_eq!(
            entries[2],
            SidebarEntry::StrangersGroup {
                count: 2,
                unread: 3,
                last_ts: 400,
            }
        );
        assert_eq!(entries[3], SidebarEntry::Thread(friend_old.clone()));

        let unsorted_pool = vec![
            pinned_old.clone(),
            stranger_b.clone(),
            friend_new.clone(),
            stranger_a.clone(),
        ];
        let stranger_only = build_sidebar_entries(&unsorted_pool, false, true, false, false, None);
        assert_eq!(
            stranger_only,
            vec![
                SidebarEntry::Thread(stranger_a.clone()),
                SidebarEntry::Thread(stranger_b.clone()),
            ]
        );

        let newest_stranger = api::Thread {
            id: "s3".into(),
            is_friend: false,
            last: "Mới nhất".into(),
            last_ts: 999,
            unread: 1,
            ..Default::default()
        };
        let top_entries = build_sidebar_entries(
            &[pinned_old.clone(), friend_new.clone(), newest_stranger],
            false,
            false,
            false,
            false,
            None,
        );
        assert_eq!(top_entries.len(), 3);
        assert_eq!(top_entries[0], SidebarEntry::Thread(pinned_old));
        assert_eq!(
            top_entries[1],
            SidebarEntry::StrangersGroup {
                count: 1,
                unread: 1,
                last_ts: 999,
            }
        );
        assert_eq!(top_entries[2], SidebarEntry::Thread(friend_new));

        let unread_entries = build_sidebar_entries(&pool, false, false, true, false, None);
        assert_eq!(
            unread_entries,
            vec![
                SidebarEntry::Thread(stranger_a),
                SidebarEntry::Thread(stranger_b),
            ]
        );

        let grp_thread = api::Thread {
            id: "g1".into(),
            group: true,
            last: "Hello group".into(),
            last_ts: 500,
            label_ids: vec![2],
            ..Default::default()
        };
        let dm_thread = api::Thread {
            id: "u1".into(),
            is_friend: true,
            last: "Hi".into(),
            last_ts: 600,
            label_ids: vec![1],
            ..Default::default()
        };
        let grp_only = build_sidebar_entries(
            &[dm_thread.clone(), grp_thread.clone()],
            false,
            false,
            false,
            true,
            None,
        );
        assert_eq!(grp_only, vec![SidebarEntry::Thread(grp_thread.clone())]);
        let label_only = build_sidebar_entries(
            &[dm_thread, grp_thread.clone()],
            false,
            false,
            false,
            false,
            Some(2),
        );
        assert_eq!(label_only, vec![SidebarEntry::Thread(grp_thread)]);
    }

    #[test]
    fn preview_placeholder_co_icon_dung_loai() {
        assert_eq!(preview_parts("[Sticker]"), Some(("sticker", "Sticker")));
        assert_eq!(preview_parts("[Ảnh]"), Some(("image", "Ảnh")));
        assert_eq!(preview_parts(" [GIF] "), Some(("image", "GIF")));
        assert_eq!(preview_parts("[Tệp]"), Some(("file", "Tệp")));
        assert_eq!(
            preview_parts("[Tin nhắn thoại]"),
            Some(("mic", "Tin nhắn thoại"))
        );
        assert_eq!(preview_parts("Xin chào"), None);
        assert_eq!(preview_parts(""), None);
    }

    #[test]
    fn muted_strangers_do_not_add_to_stranger_unread_count() {
        let s_muted = api::Thread {
            id: "sm1".into(),
            is_friend: false,
            last: "Hi".into(),
            last_ts: 200,
            unread: 4,
            muted: true,
            ..Default::default()
        };
        let s_normal = api::Thread {
            id: "sn1".into(),
            is_friend: false,
            last: "Yo".into(),
            last_ts: 100,
            unread: 2,
            muted: false,
            ..Default::default()
        };

        let entries = build_sidebar_entries(&[s_muted, s_normal], false, false, false, false, None);
        assert!(matches!(
            entries[0],
            SidebarEntry::StrangersGroup {
                count: 2,
                unread: 2,
                last_ts: 200,
            }
        ));
    }

    #[test]
    fn pin_format_validation_strict_four_digits() {
        assert!(is_four_digit_pin("1234"));
        assert!(is_four_digit_pin("0000"));
        assert!(!is_four_digit_pin("123"));
        assert!(!is_four_digit_pin("12345"));
        assert!(!is_four_digit_pin("12a4"));
    }

    #[test]
    fn promote_draft_entries_moves_active_drafts_to_top_by_recency() {
        let pinned = api::Thread {
            id: "pinned".into(),
            pinned: true,
            last: "hello".into(),
            last_ts: 100,
            ..Default::default()
        };
        let newest = api::Thread {
            id: "newest".into(),
            is_friend: true,
            last: "tin moi".into(),
            last_ts: 900,
            ..Default::default()
        };
        let older_a = api::Thread {
            id: "g_ios".into(),
            group: true,
            last: "tin cu".into(),
            last_ts: 300,
            ..Default::default()
        };
        let older_b = api::Thread {
            id: "g_music".into(),
            group: true,
            last: "nhac".into(),
            last_ts: 200,
            ..Default::default()
        };

        let mut entries = vec![
            SidebarEntry::Thread(pinned.clone()),
            SidebarEntry::Thread(newest.clone()),
            SidebarEntry::Thread(older_a.clone()),
            SidebarEntry::Thread(older_b.clone()),
        ];

        let mut drafts = HashMap::new();
        drafts.insert("g_ios".to_string(), 1000);
        drafts.insert("g_music".to_string(), 2000);
        promote_draft_entries(&mut entries, &drafts);

        assert_eq!(
            entries,
            vec![
                SidebarEntry::Thread(older_b),
                SidebarEntry::Thread(older_a),
                SidebarEntry::Thread(pinned),
                SidebarEntry::Thread(newest),
            ]
        );
    }

    #[test]
    fn format_draft_preview_handles_text_and_pasted_images() {
        let mut d = crate::app::ThreadDraft {
            text: "  hello\nworld  ".to_string(),
            ..Default::default()
        };
        assert_eq!(format_draft_preview(&d, Lang::Vi), "hello world");

        d.pending_attachments.push(crate::app::PendingAttachment {
            path: "a.png".into(),
            name: "a.png".into(),
            preview_url: "a.png".into(),
            is_image: true,
        });
        assert_eq!(format_draft_preview(&d, Lang::Vi), "[Ảnh] hello world");

        d.text.clear();
        assert_eq!(format_draft_preview(&d, Lang::Vi), "[Ảnh]");
        assert_eq!(format_draft_preview(&d, Lang::En), "[Photo]");
    }

    #[test]
    fn recent_search_threads_only_includes_actual_searches() {
        let mut t1 = api::Thread::default();
        t1.id = "u1".into();
        t1.name = "Alice".into();
        let mut t2 = api::Thread::default();
        t2.id = "g1".into();
        t2.name = "Active Group".into();
        let mut hidden = api::Thread::default();
        hidden.id = "h1".into();
        hidden.name = "Secret".into();
        hidden.hidden = true;

        let all = vec![t1, t2, hidden];
        // Chưa tìm gì -> danh sách Tìm gần đây phải rỗng, không tự lấy hội thoại đang có tin mới.
        assert!(resolve_recent_search_threads(&[], &all).is_empty());

        // Chỉ trả đúng hội thoại đã tìm và không bị ẩn.
        let picked = resolve_recent_search_threads(&["u1".into(), "h1".into()], &all);
        assert_eq!(picked.len(), 1);
        assert_eq!(picked[0].id, "u1");
    }

    #[test]
    fn stranger_thread_exits_strangers_once_user_has_messaged() {
        let incoming_only = api::Thread {
            id: "s_in".into(),
            is_friend: false,
            last_mine: false,
            has_my_msg: false,
            ..Default::default()
        };
        assert!(is_stranger_thread(&incoming_only));

        let replied_last_mine = api::Thread {
            id: "s_mine".into(),
            is_friend: false,
            last_mine: true,
            has_my_msg: false,
            ..Default::default()
        };
        assert!(!is_stranger_thread(&replied_last_mine));

        // Đã từng nhắn tin qua lại (dù tin cuối là của đối phương) -> không quay lại Người lạ.
        let replied_earlier = api::Thread {
            id: "s_hist".into(),
            is_friend: false,
            last_mine: false,
            has_my_msg: true,
            ..Default::default()
        };
        assert!(!is_stranger_thread(&replied_earlier));
    }

    #[test]
    fn search_ranking_orders_personal_and_group_name_matches_by_recent_activity() {
        let group_new = api::Thread {
            id: "g1".into(),
            name: "Cộng Đồng MMO Việt Nam".into(),
            group: true,
            last_ts: 9000,
            ..Default::default()
        };
        let group_last_only = api::Thread {
            id: "g2".into(),
            name: "Cloud247.vn".into(),
            group: true,
            last: "Nam: Check Proxy".into(),
            last_ts: 9500,
            ..Default::default()
        };
        let oa_match = api::Thread {
            id: "oa1".into(),
            name: "Vietnam Post".into(),
            oa: true,
            last_ts: 8000,
            ..Default::default()
        };
        let person_old = api::Thread {
            id: "u1".into(),
            name: "Nguyễn Hoài Nam".into(),
            is_friend: true,
            last_ts: 1000,
            ..Default::default()
        };
        let mut list = vec![&group_last_only, &group_new, &oa_match, &person_old];
        list.sort_by_key(|th| search_thread_rank(th, "nam"));
        let ids: Vec<&str> = list.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(ids, vec!["g1", "u1", "oa1", "g2"]);

        // Cùng khớp cá nhân: người nhắn gần đây nhất đứng trước người chưa có tin nhắn (`last_ts == 0`),
        // và khớp trọn từ (`quân`) đứng trước khớp một phần (`quang`).
        let quan_empty = api::Thread {
            id: "u_empty".into(),
            name: "Quân".into(),
            is_friend: true,
            last_ts: 0,
            ..Default::default()
        };
        let quan_recent = api::Thread {
            id: "u_recent".into(),
            name: "Quân - web".into(),
            is_friend: false,
            last_ts: 5000,
            ..Default::default()
        };
        let quan_older = api::Thread {
            id: "u_older".into(),
            name: "Anh Quân Phạm".into(),
            is_friend: true,
            last_ts: 4000,
            ..Default::default()
        };
        let quang_newest = api::Thread {
            id: "u_quang".into(),
            name: "Phạm Quang Huy".into(),
            is_friend: true,
            last_ts: 6000,
            ..Default::default()
        };
        let mut qlist = vec![&quan_empty, &quang_newest, &quan_older, &quan_recent];
        qlist.sort_by_key(|th| search_thread_rank(th, "quân"));
        let qids: Vec<&str> = qlist.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(qids, vec!["u_recent", "u_older", "u_quang", "u_empty"]);
    }

    #[test]
    fn phone_query_detector_accepts_vn_numbers_and_rejects_pins_or_names() {
        assert_eq!(
            looks_like_phone_query("0912 345 678").as_deref(),
            Some("0912345678")
        );
        assert_eq!(
            looks_like_phone_query("+84 912-345-678").as_deref(),
            Some("84912345678")
        );
        assert_eq!(looks_like_phone_query("1234"), None);
        assert_eq!(looks_like_phone_query("09123abc78"), None);
        assert_eq!(looks_like_phone_query("Nguyễn An"), None);
        assert_eq!(
            is_auto_phone_query("0346849351").as_deref(),
            Some("0346849351")
        );
        assert_eq!(
            is_auto_phone_query("+84 346 849 351").as_deref(),
            Some("84346849351")
        );
        assert_eq!(is_auto_phone_query("034684935"), None);
    }

    #[test]
    fn fold_vi_search_handles_nfc_nfd_and_d_stroke() {
        assert_eq!(fold_vi_search("Anh Tú Atus"), "anh tu atus");
        assert_eq!(fold_vi_search("Đô La"), "do la");
        assert_eq!(fold_vi_search("Mẹ Tú Tôm"), "me tu tom");
        // NFD decomposed Vietnamese (`u` + combining acute, `o` + combining circumflex)
        assert_eq!(fold_vi_search("Tu\u{0301}"), "tu");
        assert_eq!(fold_vi_search("Đo\u{0302} La"), "do la");
        assert!(fold_vi_search("Anh Tú Atus").contains(&fold_vi_search("tú")));
        assert!(fold_vi_search("Anh Tú Atus").contains(&fold_vi_search("tu\u{0301}")));
        assert!(fold_vi_search("Đô La").contains(&fold_vi_search("đô")));
    }
}
