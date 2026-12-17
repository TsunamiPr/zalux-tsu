//! Popover & menu chuột phải thuần GPUI render ở tầng gốc cửa sổ (zero overflow clipping — sửa #0001):
//! - `render_message_menu`: menu chuột phải / `⋯` tin nhắn + submenu "Tuỳ chọn khác".
//! - `render_thread_context_menu`: menu chuột phải hội thoại Sidebar + submenu tắt thông báo + thẻ phân loại.
//! - `render_side_context_menu`: menu chuột phải cho Bình chọn / Nhắc hẹn / Tin ghim trong Info panel.
//! - `render_quick_react_bar`: thanh cảm xúc nhanh cá nhân + trình tuỳ chỉnh / sắp xếp / lưới emoji mở rộng.
//! - `render_reaction_detail`: modal chi tiết cảm xúc có bộ lọc theo từng loại cảm xúc.
//! - `render_message_detail`: modal Thông tin tin nhắn (Đã xem / Đã nhận / Chưa xem).

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use gpui::prelude::*;
use crate::ui::zoom::{logical, px};
use gpui::{
    Animation, AnimationExt as _, AnyElement, App, AsyncApp, ElementId, Entity, FontWeight, Hsla,
    MouseButton, SharedString, Window, div,
};

use crate::api;
use crate::app::{
    AppStore, MsgPreviewModalState, ReminderDetailState, SideCtxTarget, SideMediaKind,
    chat_actions, social_actions, spawn_bg,
};
use crate::i18n::t;
use crate::ui::common::{
    clamp_popover_pos, fmt_time, full_datetime, modal_backdrop, modal_header,
    person_needs_profile_fetch, render_avatar, resolve_person_identity,
};
use crate::ui::icons::{IconKind, icon};
use crate::ui::media as m;
use crate::ui::reaction::render_reaction_glyph_for_store;
use crate::ui::theme::{Palette, hex, hexa, palette};

pub const MENU_W: f64 = 244.0;
pub const SUB_W: f64 = 268.0;
pub const BAR_H: f64 = 40.0;
pub const EDGE: f64 = 8.0;
pub const ITEM_H: f64 = 30.0;
pub const SEP_H: f64 = 9.0;
pub const PAD_H: f64 = 12.0;

/// Chiều cao menu ước lượng theo số mục & số đường phân cách.
pub fn menu_h(items: usize, seps: usize) -> f64 {
    PAD_H + items as f64 * ITEM_H + seps as f64 * SEP_H
}

/// Tính vị trí cho submenu ở tầng gốc cửa sổ: tách ngang 6px sang phải (hoặc lật trái nếu tràn phải)
/// và kẹp dọc hoàn toàn trong `[EDGE, vh - sub_h - EDGE]`.
pub fn clamp_submenu_pos(
    menu_x: f64,
    menu_y: f64,
    menu_w: f64,
    anchor_row_idx: usize,
    sub_w: f64,
    sub_h: f64,
    vw: f64,
    vh: f64,
) -> (f32, f32, bool) {
    let gap = 6.0;
    let flip = menu_x + menu_w + gap + sub_w > vw - EDGE;
    let sub_x = if flip {
        (menu_x - sub_w - gap).max(EDGE)
    } else {
        (menu_x + menu_w + gap).min((vw - sub_w - EDGE).max(EDGE))
    };
    let anchor_y = menu_y + PAD_H * 0.5 + anchor_row_idx as f64 * ITEM_H;
    let sub_y = anchor_y.min((vh - sub_h - EDGE).max(EDGE)).max(EDGE);
    (sub_x as f32, sub_y as f32, flip)
}

fn live_viewport(store: &AppStore, window: &Window) -> (f64, f64) {
    let sz = window.viewport_size();
    let vw = logical(sz.width) as f64;
    let vh = logical(sz.height) as f64;
    if vw > 100.0 && vh > 100.0 {
        (vw, vh)
    } else if store.viewport.0 > 100.0 && store.viewport.1 > 100.0 {
        store.viewport
    } else {
        (1280.0, 800.0)
    }
}

fn parse_css_hex_color(raw: &str, fallback: Hsla) -> Hsla {
    let clean = raw.trim().trim_start_matches('#');
    if clean.len() == 6 {
        if let Ok(v) = u32::from_str_radix(clean, 16) {
            return hex(v);
        }
    }
    fallback
}

/// Dựng biểu tượng cảm xúc Zalo bất đồng bộ (sprite 64×64 sắc nét qua `request_emoji_for_store`,
/// fallback Unicode trong lúc chờ giải mã).
fn render_react_glyph(
    store: &Entity<AppStore>,
    code: &str,
    size_px: f32,
    cx: &mut App,
) -> AnyElement {
    render_reaction_glyph_for_store(store, code, size_px, cx)
}

// ---------------------------------------------------------------------------
// Bộ nhớ đệm nhẹ cho ReactionDetail (filter tab + hồ sơ người thả)
// ---------------------------------------------------------------------------

static REACT_FILTER: OnceLock<Mutex<Option<(usize, String)>>> = OnceLock::new();
static REACT_PROFILES: OnceLock<Mutex<HashMap<String, api::UserMini>>> = OnceLock::new();
static REACT_LAST_FETCH: OnceLock<Mutex<String>> = OnceLock::new();

fn get_react_filter(msg_idx: usize) -> String {
    let lock = REACT_FILTER.get_or_init(|| Mutex::new(None));
    lock.lock()
        .ok()
        .and_then(|g| g.clone())
        .filter(|(idx, _)| *idx == msg_idx)
        .map(|(_, code)| code)
        .unwrap_or_default()
}

fn set_react_filter(msg_idx: usize, code: String) {
    let lock = REACT_FILTER.get_or_init(|| Mutex::new(None));
    if let Ok(mut g) = lock.lock() {
        *g = Some((msg_idx, code));
    }
}

pub(crate) fn snapshot_react_profiles() -> HashMap<String, api::UserMini> {
    REACT_PROFILES
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .map(|g| g.clone())
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------
// Model menu theo tầng hội thoại — pure, unit test được
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Default)]
pub struct MenuCtx {
    pub album: bool,
    pub mine: bool,
    pub system: bool,
    pub group: bool,
    pub oa: bool,
    pub pending: bool,
    pub has_ids: bool,
    pub starred: bool,
    pub hidden: bool,
    pub has_reactions: bool,
    pub media: Option<MediaMenu>,
    /// Media đã có bản local đã lưu (`saved_files`) — hiện action "Mở trong thư mục".
    pub has_saved_media: bool,
    /// Toàn bộ ảnh trong cụm album đã có bản local (để thay "Lưu tất cả" bằng "Mở thư mục").
    pub album_all_saved: bool,
    pub poll: Option<api::PollInfo>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MediaMenu {
    pub url: String,
    pub label: &'static str,
    pub name: String,
    pub savable: bool,
}

/// Mục menu chuột phải tin nhắn:
/// - Giữ `forward` (Chuyển tiếp) ngay menu chính để không phụ thuộc nút hover nổi.
/// - Đưa `hidemsg` (Ẩn tin nhắn — thao tác dùng thường xuyên) xuống đáy menu chính;
///   đẩy `delete` (Xóa chỉ ở phía tôi) vào submenu "Tuỳ chọn khác" để tránh bấm nhầm.
pub fn menu_items(ctx: &MenuCtx) -> Vec<&'static str> {
    if ctx.system {
        let mut out = vec!["copy", "detail"];
        if ctx.has_ids && !ctx.pending {
            out.push("delete");
        }
        return out;
    }
    let mut out = vec!["copy"];
    if !ctx.oa {
        out.push("forward");
    }
    out.push("select");
    if ctx.poll.is_some() {
        out.push("copypoll");
    }
    if ctx.media.is_some() {
        // Menu chính chỉ giữ action media cốt lõi; open/copylink chuyển vào submenu
        // "Tuỳ chọn khác" để bớt trùng lặp với hover toolbar.
        if let Some(media) = ctx.media.as_ref().filter(|media| media.savable) {
            if media.label == PHOTO_LABEL {
                if ctx.album {
                    out.push(SAVE_PHOTO_AS);
                    if ctx.album_all_saved {
                        out.push("openfolder");
                    } else {
                        out.push("save");
                        if ctx.has_saved_media {
                            out.push("openfolder");
                        }
                    }
                } else if ctx.has_saved_media {
                    out.push("openfolder");
                } else {
                    out.push(SAVE_PHOTO_AS);
                }
            } else {
                out.push("save");
                if ctx.has_saved_media {
                    out.push("openfolder");
                }
            }
        }
    }
    out.push("detail");
    out.push("more");
    if !ctx.pending {
        out.push("hidemsg");
    }
    out
}

/// Mục trong submenu "Tuỳ chọn khác": lưu docs, mở/copy link media, ghim, đánh dấu,
/// nhắc hẹn, chuyển vào thùng rác, xóa ở phía tôi, thu hồi.
pub fn more_items(ctx: &MenuCtx) -> Vec<&'static str> {
    let mut out = vec!["savedoc"];
    if ctx.media.is_some() {
        out.push("open");
        out.push("copylink");
    }
    if !ctx.oa && ctx.has_ids {
        out.push("pin");
    }
    out.push("star");
    if ctx.has_reactions {
        out.push("viewreact");
    }
    if !ctx.system {
        out.push("remind");
        out.push("trashmsg");
    }
    if ctx.has_ids && !ctx.pending {
        out.push("delete");
    }
    if ctx.mine && !ctx.oa && !ctx.system && ctx.has_ids && !ctx.pending {
        out.push("recall");
    }
    out
}

fn poll_of_msg(m: &api::Message) -> Option<api::PollInfo> {
    let is_poll_kind = m.kind.to_lowercase().contains("poll");
    let raw = m.raw.trim_start();
    if !raw.starts_with('{') {
        return None;
    }
    let v = serde_json::from_str::<serde_json::Value>(raw).ok()?;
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

pub fn media_menu_of(m: &api::Message) -> Option<MediaMenu> {
    if let Some((id, _)) = m.sticker {
        let url = api::sticker_url(id, 130);
        if !url.is_empty() {
            return Some(MediaMenu {
                url,
                label: "sticker",
                name: format!("sticker-{id}"),
                savable: true,
            });
        }
        return None;
    }
    let a = m.attachment.as_ref()?;
    let (url, label, savable) = match a.kind.as_str() {
        "image" | "gif" => (pick_media_url(a), PHOTO_LABEL, true),
        "video" => (pick_media_url(a), "video", true),
        "file" => (pick_media_url(a), "tệp", true),
        "voice" => (pick_media_url(a), "giọng nói", true),
        "link" => (a.url.clone(), "liên kết", false),
        _ => return None,
    };
    if url.is_empty() || !url.starts_with("https://") {
        return None;
    }
    let url = original_media_url(&m.raw).unwrap_or(url);
    let name = media_file_name(a, label, &url);
    Some(MediaMenu {
        url,
        label,
        name,
        savable,
    })
}

fn original_media_url(raw: &str) -> Option<String> {
    let t = raw.trim_start();
    if !t.starts_with('{') {
        return None;
    }
    let v = serde_json::from_str::<serde_json::Value>(t).ok()?;
    for k in ["href", "hdUrl", "rawUrl"] {
        if let Some(s) = v.get(k).and_then(|x| x.as_str()) {
            let s = s.trim();
            if s.starts_with("https://") {
                return Some(s.to_string());
            }
        }
    }
    None
}

fn pick_media_url(a: &api::Attachment) -> String {
    if matches!(a.kind.as_str(), "video" | "image" | "gif") && a.href.starts_with("https://") {
        a.href.clone()
    } else if !a.url.is_empty() {
        a.url.clone()
    } else if a.href.starts_with("https://") {
        a.href.clone()
    } else {
        a.thumb.clone()
    }
}

fn media_file_name(a: &api::Attachment, label: &str, url: &str) -> String {
    let t = a.title.trim();
    if !t.is_empty()
        && !t.starts_with('[')
        && t.rsplit_once('.').is_some_and(|(b, e)| {
            !b.is_empty() && e.len() <= 8 && e.chars().all(|c| c.is_ascii_alphanumeric())
        })
    {
        return t.to_string();
    }
    let seg = url
        .split(['?', '#'])
        .next()
        .unwrap_or("")
        .rsplit('/')
        .next()
        .unwrap_or("");
    if !seg.is_empty()
        && seg.rsplit_once('.').is_some_and(|(b, e)| {
            !b.is_empty() && e.len() <= 8 && e.chars().all(|c| c.is_ascii_alphanumeric())
        })
    {
        return seg.to_string();
    }
    match a.kind.as_str() {
        "video" => "video-zalo.mp4".to_string(),
        "image" => "photo-zalo.jpg".to_string(),
        "voice" => "voice-zalo.m4a".to_string(),
        "sticker" => "sticker-zalo.webp".to_string(),
        _ => match label {
            "video" => "video-zalo.mp4".to_string(),
            "ảnh" => "photo-zalo.jpg".to_string(),
            "giọng nói" => "voice-zalo.m4a".to_string(),
            "sticker" => "sticker-zalo.webp".to_string(),
            _ => format!("{label}-zalo"),
        },
    }
}

// ---------------------------------------------------------------------------
// Primitive dựng mục menu dùng chung (GPUI)
// ---------------------------------------------------------------------------

fn ctx_sep(pal: Palette) -> AnyElement {
    div()
        .w_full()
        .h(px(1.0))
        .my(px(4.0))
        .bg(pal.border)
        .into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn ctx_row(
    id: impl Into<ElementId>,
    kind: IconKind,
    label: impl Into<SharedString>,
    danger: bool,
    has_chevron: bool,
    active: bool,
    pal: Palette,
    on_hover: Option<Box<dyn Fn(&bool, &mut Window, &mut App) + 'static>>,
    on_click: impl Fn(&mut Window, &mut App) + 'static,
) -> AnyElement {
    let fg = if danger {
        pal.danger
    } else if active {
        pal.accent_fg
    } else {
        pal.text
    };
    let ico_color = if danger {
        pal.danger
    } else if active {
        pal.accent_fg
    } else {
        pal.muted
    };
    let bg = if active {
        pal.accent_soft
    } else {
        gpui::transparent_black()
    };
    let hover_bg = if danger {
        hexa(0xf05d67, if pal.is_dark { 0.14 } else { 0.10 })
    } else {
        pal.surface3
    };

    let mut row = div()
        .id(id)
        .w_full()
        .h(px(30.0))
        .px(px(10.0))
        .rounded(px(8.0))
        .bg(bg)
        .flex()
        .items_center()
        .gap(px(9.0))
        .cursor_pointer()
        .hover(move |s| s.bg(hover_bg))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(move |_, window, cx| {
            cx.stop_propagation();
            on_click(window, cx);
        })
        .child(icon(kind, 15.0, ico_color))
        .child(
            div()
                .flex_1()
                .min_w(px(0.0))
                .text_size(px(12.5))
                .font_weight(FontWeight::MEDIUM)
                .text_color(fg)
                .truncate()
                .child(label.into()),
        );

    if has_chevron {
        row = row.child(icon(IconKind::ChevronRight, 13.0, pal.muted));
    }
    if let Some(cb) = on_hover {
        row = row.on_hover(move |hovered, window, cx| cb(hovered, window, cx));
    }

    row.into_any_element()
}

fn ctx_panel(x: f32, y: f32, w: f32, pal: Palette) -> gpui::Div {
    div()
        .absolute()
        .left(px(x))
        .top(px(y))
        .w(px(w))
        .occlude()
        .p(px(6.0))
        .rounded(px(12.0))
        .bg(pal.glass)
        .border_1()
        .border_color(pal.border_strong)
        .shadow_lg()
        .flex()
        .flex_col()
        .gap(px(1.0))
        .on_scroll(|_, _, cx| cx.stop_propagation())
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
}

fn popover_backdrop(
    id: &'static str,
    on_close: impl Fn(&mut Window, &mut App) + Clone + 'static,
) -> gpui::Stateful<gpui::Div> {
    let on_close_r = on_close.clone();
    div()
        .id(id)
        .absolute()
        .top_0()
        .left_0()
        .right_0()
        .bottom_0()
        .occlude()
        .on_scroll(|_, _, cx| cx.stop_propagation())
        .on_mouse_down(MouseButton::Left, move |_, window, cx| {
            cx.stop_propagation();
            on_close(window, cx);
        })
        .on_mouse_down(MouseButton::Right, move |_, window, cx| {
            cx.stop_propagation();
            on_close_r(window, cx);
        })
}

fn close_msg_menu(store: &Entity<AppStore>, cx: &mut App) {
    store.update(cx, |s, cx| {
        s.msg_menu = None;
        s.menu_more = false;
        cx.notify();
    });
}

const PHOTO_LABEL: &str = "ảnh";
const SAVE_PHOTO_AS: &str = "save-photo-as";

fn run_msg_action(
    store: &Entity<AppStore>,
    idx: usize,
    flag: &'static str,
    anchor_x: f64,
    anchor_y: f64,
    cx: &mut App,
) {
    close_msg_menu(store, cx);
    let media = store
        .read(cx)
        .messages
        .get(idx)
        .and_then(media_menu_of);
    match flag {
        "reply" => chat_actions::reply_to_msg(store.clone(), idx, cx),
        "forward" => {
            store.update(cx, |s, cx| {
                s.forward_batch = None;
                s.forward_media = None;
                s.forward_for = Some(idx);
                cx.notify();
            });
        }
        "copy" => chat_actions::copy_msg(store.clone(), idx, cx),
        "select" => chat_actions::enter_select_mode(store.clone(), idx, cx),
        "pin" => chat_actions::pin_msg(store.clone(), idx, cx),
        "star" => chat_actions::star_msg(store.clone(), idx, cx),
        "remind" => chat_actions::remind_msg(store.clone(), idx, cx),
        "todo" => chat_actions::todo_from_msg(store.clone(), idx, cx),
        "recall" => chat_actions::recall_msg(store.clone(), idx, cx),
        "delete" => chat_actions::delete_msg(store.clone(), idx, cx),
        "detail" => chat_actions::open_msg_detail(store.clone(), idx, cx),
        "react" => {
            store.update(cx, |s, cx| {
                s.react_at = (anchor_x, anchor_y);
                s.react_for = Some(idx);
                s.react_more_open = false;
                cx.notify();
            });
        }
        "viewreact" => {
            set_react_filter(idx, String::new());
            store.update(cx, |s, cx| {
                s.react_detail = Some(idx);
                cx.notify();
            });
        }
        "open" => {
            if let Some(mm) = media {
                if mm.savable {
                    chat_actions::open_or_download_file(
                        store.clone(),
                        mm.url,
                        mm.name,
                        String::new(),
                        true,
                        cx,
                    );
                } else {
                    crate::app::open_external(&mm.url);
                }
            }
        }
        "copylink" => {
            if let Some(mm) = media {
                chat_actions::copy_text(store.clone(), mm.url, cx);
            }
        }
        // Mở thư mục chứa bản đã lưu (kiểu file card) — chỉ hiện khi `saved_files`
        // có bản ghi (menu per-photo sau fix #82 follow-up luôn resolve đúng ảnh).
        "openfolder" => {
            if let Some(mm) = media {
                let album_photo = mm.label == "ảnh" && {
                    let s = store.read(cx);
                    let is_group = s.active_thread().is_some_and(|t| t.group);
                    crate::ui::rows::media_run_for_idx(&s.messages, is_group, idx).len() > 1
                };
                if album_photo {
                    // Cụm ảnh: mở thư mục mới nhất trong saved_files của cả cụm.
                    chat_actions::open_saved_media_folder(store.clone(), idx, cx);
                } else if let Some(path) = store.read(cx).saved_files.get(&mm.url).cloned() {
                    crate::app::reveal_in_folder(&path);
                }
            }
        }
        "save" => {
            chat_actions::download_msg_media(store.clone(), idx, cx);
        }
        "savedoc" => {
            let cloud = chat_actions::resolve_cloud_id(store.read(cx));
            match cloud {
                Some(cid) => {
                    chat_actions::forward_many_now(store.clone(), idx, vec![cid], String::new(), cx)
                }
                None => {
                    store.update(cx, |s, cx| {
                        let lang = s.lang();
                        s.show_toast(
                            t(
                                lang,
                                "Chưa tìm thấy hội thoại Cloud / My Documents",
                                "Cloud / My Documents chat not found",
                            ),
                            true,
                            cx,
                        );
                    });
                }
            }
        }
        "hidemsg" => {
            let currently_hidden = store
                .read(cx)
                .messages
                .get(idx)
                .map(|m| m.hidden)
                .unwrap_or(false);
            chat_actions::toggle_msg_hidden_now(store.clone(), idx, !currently_hidden, cx);
        }
        "trashmsg" => {
            chat_actions::trash_msg_now(store.clone(), idx, cx);
        }
        _ => {}
    }
}

// ---------------------------------------------------------------------------
// 1. MessageContextMenu + More Submenu (root layer)
// ---------------------------------------------------------------------------

pub fn render_message_menu(
    store: &Entity<AppStore>,
    window: &mut Window,
    cx: &mut App,
) -> Option<AnyElement> {
    let (lang, pal, idx, raw_x, raw_y, more_open, vp, ctx, album_len) = {
        let s = store.read(cx);
        let (idx, raw_x, raw_y) = s.msg_menu?;
        let m = s.messages.get(idx)?.clone();
        let thread = s.active_thread().cloned();
        let is_group = thread.as_ref().map(|t| t.group).unwrap_or(false);
        let run = crate::ui::rows::media_run_for_idx(&s.messages, is_group, idx);
        let album_len = run.len();
        // Toàn bộ ảnh trong cụm đã có bản local → thay "Lưu tất cả" bằng "Mở thư mục".
        let album_all_saved = album_len > 1
            && run.iter().all(|&i| {
                s.messages
                    .get(i)
                    .and_then(media_menu_of)
                    .is_some_and(|mm| {
                        mm.savable
                            && !mm.url.trim().is_empty()
                            && s.saved_files
                                .get(&mm.url)
                                .is_some_and(|p| !p.trim().is_empty())
                    })
            });
        let has_ids = !m.id.is_empty() && !m.cli_id.is_empty();
        let media = media_menu_of(&m);
        let has_saved_media = media
            .as_ref()
            .map(|mm| s.saved_files.get(&mm.url).is_some_and(|p| !p.is_empty()))
            .unwrap_or(false);
        let ctx = MenuCtx {
            album: album_len > 1,
            mine: m.mine,
            system: crate::ui::rows::is_system(&m),
            group: is_group,
            oa: thread.as_ref().map(|t| t.oa).unwrap_or(false),
            pending: m.pending,
            has_ids,
            starred: m.starred,
            hidden: m.hidden,
            has_reactions: !m.reactions.is_empty(),
            media,
            has_saved_media,
            album_all_saved,
            poll: poll_of_msg(&m),
        };
        (
            s.lang(),
            palette(&s.shell_settings.theme),
            idx,
            raw_x,
            raw_y,
            s.menu_more,
            live_viewport(s, window),
            ctx,
            album_len,
        )
    };

    let items = menu_items(&ctx);
    let seps = usize::from(items.contains(&"hidemsg")) + usize::from(items.contains(&"delete"));
    let est_h = menu_h(items.len(), seps);
    let (mx, my) = clamp_popover_pos(raw_x + 4.0, raw_y + 4.0, MENU_W, est_h, vp);

    let sub_list = more_items(&ctx);
    let sub_has_delete = sub_list.contains(&"delete");
    let sub_has_recall = sub_list.contains(&"recall");
    let sub_seps = usize::from(sub_has_delete || sub_has_recall);
    let sub_h = menu_h(sub_list.len(), sub_seps);
    let more_idx = items
        .iter()
        .position(|f| *f == "more")
        .unwrap_or(items.len().saturating_sub(2));
    let (sub_x, sub_y, _) = clamp_submenu_pos(
        mx as f64,
        my as f64,
        MENU_W,
        more_idx,
        SUB_W,
        sub_h,
        vp.0,
        vp.1,
    );

    let mut panel = ctx_panel(mx, my, MENU_W as f32, pal);

    for flag in &items {
        let st = store.clone();
        // Không đóng/mở submenu theo hover để tránh flicker khi di chuột qua các hàng;
        // submenu chỉ mở/đóng khi click "Tuỳ chọn khác" hoặc click ra ngoài.
        match *flag {
            "reply" => {
                panel = panel.child(ctx_row(
                    "mctx-reply",
                    IconKind::Reply,
                    t(lang, "Trả lời", "Reply"),
                    false,
                    false,
                    false,
                    pal,
                    None,
                    move |_, cx| run_msg_action(&st, idx, "reply", mx as f64, my as f64, cx),
                ));
            }
            "copy" => {
                let is_img_msg = ctx.media.as_ref().is_some_and(|m| m.label == "ảnh");
                panel = panel.child(ctx_row(
                    "mctx-copy",
                    IconKind::Copy,
                    if is_img_msg {
                        t(lang, "Copy hình ảnh", "Copy image")
                    } else {
                        t(lang, "Copy tin nhắn", "Copy message")
                    },
                    false,
                    false,
                    false,
                    pal,
                    None,
                    move |_, cx| run_msg_action(&st, idx, "copy", mx as f64, my as f64, cx),
                ));
            }
            "react" => {
                panel = panel.child(ctx_row(
                    "mctx-react",
                    IconKind::Smile,
                    t(lang, "Thả cảm xúc", "React"),
                    false,
                    false,
                    false,
                    pal,
                    None,
                    move |_, cx| run_msg_action(&st, idx, "react", mx as f64, my as f64, cx),
                ));
            }
            "forward" => {
                panel = panel.child(ctx_row(
                    "mctx-forward",
                    IconKind::Forward,
                    t(lang, "Chuyển tiếp", "Forward"),
                    false,
                    false,
                    false,
                    pal,
                    None,
                    move |_, cx| run_msg_action(&st, idx, "forward", mx as f64, my as f64, cx),
                ));
            }
            "select" => {
                panel = panel.child(ctx_row(
                    "mctx-select",
                    IconKind::CheckSquare,
                    t(lang, "Chọn nhiều tin nhắn", "Select multiple messages"),
                    false,
                    false,
                    false,
                    pal,
                    None,
                    move |_, cx| run_msg_action(&st, idx, "select", mx as f64, my as f64, cx),
                ));
            }
            "copypoll" => {
                let poll = ctx.poll.clone().unwrap_or_default();
                panel = panel.child(ctx_row(
                    "mctx-copypoll",
                    IconKind::Poll,
                    t(lang, "Tạo bình chọn tương tự", "Create similar poll"),
                    false,
                    false,
                    false,
                    pal,
                    None,
                    move |_, cx| {
                        close_msg_menu(&st, cx);
                        social_actions::poll_copy_new(st.clone(), poll.clone(), cx);
                    },
                ));
            }
            SAVE_PHOTO_AS => {
                if let Some(photo) = ctx.media.clone() {
                    let album = ctx.album;
                    panel = panel.child(ctx_row(
                        SAVE_PHOTO_AS,
                        IconKind::Download,
                        if album {
                            t(lang, "Lưu cả cụm vào thư mục…", "Save all to folder…")
                        } else {
                            t(lang, "Lưu ảnh này thành…", "Save this image as…")
                        },
                        false,
                        false,
                        false,
                        pal,
                        None,
                        move |_, cx| {
                            close_msg_menu(&st, cx);
                            if album {
                                // Cụm ảnh: chọn folder rồi lưu TOÀN BỘ cụm vào đó.
                                chat_actions::save_album_to_folder(st.clone(), idx, cx);
                            } else {
                                chat_actions::download_file_save_as(
                                    st.clone(),
                                    photo.url.clone(),
                                    photo.name.clone(),
                                    cx,
                                );
                            }
                        },
                    ));
                }
            }
            "save" => {
                let save_lbl = if album_len > 1 {
                    if lang.is_en() {
                        format!("Save all ({album_len})")
                    } else {
                        format!("Lưu tất cả ({album_len})")
                    }
                } else {
                    t(lang, "Lưu về máy", "Save to device").to_string()
                };
                panel = panel.child(ctx_row(
                    "mctx-save",
                    IconKind::Download,
                    save_lbl,
                    false,
                    false,
                    false,
                    pal,
                    None,
                    move |_, cx| run_msg_action(&st, idx, "save", mx as f64, my as f64, cx),
                ));
            }
            "openfolder" => {
                panel = panel.child(ctx_row(
                    "mctx-openfolder",
                    IconKind::Folder,
                    t(lang, "Mở trong thư mục", "Show in folder"),
                    false,
                    false,
                    false,
                    pal,
                    None,
                    move |_, cx| run_msg_action(&st, idx, "openfolder", mx as f64, my as f64, cx),
                ));
            }
            "remind" => {
                panel = panel.child(ctx_row(
                    "mctx-remind",
                    IconKind::Clock,
                    t(lang, "Nhắc hẹn (+10′)", "Remind (+10m)"),
                    false,
                    false,
                    false,
                    pal,
                    None,
                    move |_, cx| run_msg_action(&st, idx, "remind", mx as f64, my as f64, cx),
                ));
            }
            "todo" => {
                panel = panel.child(ctx_row(
                    "mctx-todo",
                    IconKind::Check,
                    t(lang, "Giao việc từ tin nhắn", "Create To-Do from message"),
                    false,
                    false,
                    false,
                    pal,
                    None,
                    move |_, cx| run_msg_action(&st, idx, "todo", mx as f64, my as f64, cx),
                ));
            }
            "detail" => {
                panel = panel.child(ctx_row(
                    "mctx-detail",
                    IconKind::Info,
                    t(lang, "Xem chi tiết", "View details"),
                    false,
                    false,
                    false,
                    pal,
                    None,
                    move |_, cx| run_msg_action(&st, idx, "detail", mx as f64, my as f64, cx),
                ));
            }
            "more" => {
                let st_mc = store.clone();
                panel = panel.child(ctx_row(
                    "mctx-more",
                    IconKind::MoreHoriz,
                    t(lang, "Tuỳ chọn khác", "More options"),
                    false,
                    true,
                    more_open,
                    pal,
                    None,
                    move |_, cx| {
                        st_mc.update(cx, |s, cx| {
                            s.menu_more = !s.menu_more;
                            cx.notify();
                        });
                    },
                ));
            }
            "hidemsg" => {
                let hide_lbl = if ctx.hidden {
                    if album_len > 1 {
                        if lang.is_en() {
                            format!("Unhide all ({album_len})")
                        } else {
                            format!("Bỏ ẩn tất cả ({album_len})")
                        }
                    } else {
                        t(lang, "Bỏ ẩn tin nhắn", "Unhide message").to_string()
                    }
                } else if album_len > 1 {
                    if lang.is_en() {
                        format!("Hide all ({album_len})")
                    } else {
                        format!("Ẩn tất cả ({album_len})")
                    }
                } else {
                    t(lang, "Ẩn tin nhắn", "Hide message").to_string()
                };
                panel = panel.child(ctx_sep(pal)).child(ctx_row(
                    "mctx-hide",
                    if ctx.hidden {
                        IconKind::Eye
                    } else {
                        IconKind::EyeOff
                    },
                    hide_lbl,
                    false,
                    false,
                    false,
                    pal,
                    None,
                    move |_, cx| run_msg_action(&st, idx, "hidemsg", mx as f64, my as f64, cx),
                ));
            }
            "delete" => {
                let del_lbl = if album_len > 1 {
                    if lang.is_en() {
                        format!("Delete all ({album_len}) for me")
                    } else {
                        format!("Xóa tất cả ({album_len}) ở phía tôi")
                    }
                } else {
                    t(lang, "Xóa chỉ ở phía tôi", "Delete for me only").to_string()
                };
                panel = panel.child(ctx_sep(pal)).child(ctx_row(
                    "mctx-delete",
                    IconKind::Trash,
                    del_lbl,
                    true,
                    false,
                    false,
                    pal,
                    None,
                    move |_, cx| run_msg_action(&st, idx, "delete", mx as f64, my as f64, cx),
                ));
            }
            _ => {}
        }
    }

    let st_bg = store.clone();
    let mut layer = div()
        .absolute()
        .top_0()
        .left_0()
        .right_0()
        .bottom_0()
        .child(popover_backdrop("msg-menu-backdrop", move |_, cx| {
            close_msg_menu(&st_bg, cx);
        }))
        .child(panel.with_animation(
            "msg-menu-enter",
            Animation::new(Duration::from_millis(135)).with_easing(gpui::ease_out_quint()),
            |el, delta| el.opacity(0.25 + 0.75 * delta).mt(px((1.0 - delta) * 4.0)),
        ));

    if more_open {
        let mut sub_panel = ctx_panel(sub_x, sub_y, SUB_W as f32, pal);
        for mflag in &sub_list {
            let st = store.clone();
            match *mflag {
                "savedoc" => {
                    sub_panel = sub_panel.child(ctx_row(
                        "mctx-sub-savedoc",
                        IconKind::Cloud,
                        t(lang, "Lưu vào My Documents", "Save to My Documents"),
                        false,
                        false,
                        false,
                        pal,
                        None,
                        move |_, cx| run_msg_action(&st, idx, "savedoc", mx as f64, my as f64, cx),
                    ));
                }
                "open" => {
                    let media_lbl = match ctx.media.as_ref().map(|mm| mm.label) {
                        Some("ảnh") => t(lang, "ảnh", "photo"),
                        Some("video") => t(lang, "video", "video"),
                        Some("tệp") => t(lang, "tệp", "file"),
                        Some("sticker") => t(lang, "sticker", "sticker"),
                        Some("giọng nói") => t(lang, "giọng nói", "voice message"),
                        Some("liên kết") => t(lang, "liên kết", "link"),
                        _ => t(lang, "media", "media"),
                    };
                    sub_panel = sub_panel.child(ctx_row(
                        "mctx-sub-open",
                        IconKind::ExternalLink,
                        format!("{} {media_lbl}", t(lang, "Mở", "Open")),
                        false,
                        false,
                        false,
                        pal,
                        None,
                        move |_, cx| run_msg_action(&st, idx, "open", mx as f64, my as f64, cx),
                    ));
                }
                "copylink" => {
                    sub_panel = sub_panel.child(ctx_row(
                        "mctx-sub-copylink",
                        IconKind::Link,
                        t(lang, "Copy liên kết", "Copy link"),
                        false,
                        false,
                        false,
                        pal,
                        None,
                        move |_, cx| run_msg_action(&st, idx, "copylink", mx as f64, my as f64, cx),
                    ));
                }
                "pin" => {
                    sub_panel = sub_panel.child(ctx_row(
                        "mctx-sub-pin",
                        IconKind::Pin,
                        t(lang, "Ghim tin nhắn", "Pin message"),
                        false,
                        false,
                        false,
                        pal,
                        None,
                        move |_, cx| run_msg_action(&st, idx, "pin", mx as f64, my as f64, cx),
                    ));
                }
                "star" => {
                    sub_panel = sub_panel.child(ctx_row(
                        "mctx-sub-star",
                        if ctx.starred {
                            IconKind::StarFilled
                        } else {
                            IconKind::Star
                        },
                        if ctx.starred {
                            t(lang, "Bỏ đánh dấu", "Unstar message")
                        } else {
                            t(lang, "Đánh dấu tin nhắn", "Star message")
                        },
                        false,
                        false,
                        false,
                        pal,
                        None,
                        move |_, cx| run_msg_action(&st, idx, "star", mx as f64, my as f64, cx),
                    ));
                }
                "remind" => {
                    sub_panel = sub_panel.child(ctx_row(
                        "mctx-sub-remind",
                        IconKind::Bell,
                        t(lang, "Tạo nhắc hẹn (+10′)", "Create reminder (+10m)"),
                        false,
                        false,
                        false,
                        pal,
                        None,
                        move |_, cx| run_msg_action(&st, idx, "remind", mx as f64, my as f64, cx),
                    ));
                }
                "detail" => {
                    sub_panel = sub_panel.child(ctx_row(
                        "mctx-sub-detail",
                        IconKind::Info,
                        t(lang, "Xem chi tiết", "View details"),
                        false,
                        false,
                        false,
                        pal,
                        None,
                        move |_, cx| run_msg_action(&st, idx, "detail", mx as f64, my as f64, cx),
                    ));
                }
                "trashmsg" => {
                    let trash_lbl = if album_len > 1 {
                        if lang.is_en() {
                            format!("Move all ({album_len}) to Trash")
                        } else {
                            format!("Chuyển tất cả ({album_len}) vào Thùng rác")
                        }
                    } else {
                        t(lang, "Chuyển vào Thùng rác", "Move to Trash").to_string()
                    };
                    sub_panel = sub_panel.child(ctx_row(
                        "mctx-sub-trash",
                        IconKind::Trash,
                        trash_lbl,
                        false,
                        false,
                        false,
                        pal,
                        None,
                        move |_, cx| run_msg_action(&st, idx, "trashmsg", mx as f64, my as f64, cx),
                    ));
                }
                "delete" => {
                    let del_lbl = if album_len > 1 {
                        if lang.is_en() {
                            format!("Delete all ({album_len}) for me")
                        } else {
                            format!("Xóa tất cả ({album_len}) ở phía tôi")
                        }
                    } else {
                        t(lang, "Xóa chỉ ở phía tôi", "Delete for me only").to_string()
                    };
                    sub_panel = sub_panel.child(ctx_sep(pal)).child(ctx_row(
                        "mctx-sub-delete",
                        IconKind::Trash,
                        del_lbl,
                        true,
                        false,
                        false,
                        pal,
                        None,
                        move |_, cx| run_msg_action(&st, idx, "delete", mx as f64, my as f64, cx),
                    ));
                }
                "recall" => {
                    let rec_lbl = if album_len > 1 {
                        if lang.is_en() {
                            format!("Recall all ({album_len})")
                        } else {
                            format!("Thu hồi tất cả ({album_len})")
                        }
                    } else {
                        t(lang, "Thu hồi", "Recall").to_string()
                    };
                    if !sub_has_delete {
                        sub_panel = sub_panel.child(ctx_sep(pal));
                    }
                    sub_panel = sub_panel.child(ctx_row(
                        "mctx-sub-recall",
                        IconKind::RotateCw,
                        rec_lbl,
                        false,
                        false,
                        false,
                        pal,
                        None,
                        move |_, cx| run_msg_action(&st, idx, "recall", mx as f64, my as f64, cx),
                    ));
                }
                _ => {}
            }
        }
        layer = layer.child(sub_panel);
    }

    Some(layer.into_any_element())
}

// ---------------------------------------------------------------------------
// 2. ThreadContextMenu + Mute Duration Submenu (root layer)
// ---------------------------------------------------------------------------

fn close_thread_menu(store: &Entity<AppStore>, cx: &mut App) {
    store.update(cx, |s, cx| {
        s.thread_menu = None;
        s.thread_mute_sub = false;
        cx.notify();
    });
}

pub fn render_thread_context_menu(
    store: &Entity<AppStore>,
    window: &mut Window,
    cx: &mut App,
) -> Option<AnyElement> {
    let (lang, pal, tid, raw_x, raw_y, thread, labels, mute_sub, vp) = {
        let s = store.read(cx);
        let (tid, raw_x, raw_y) = s.thread_menu.clone()?;
        let thread = s.threads.iter().find(|t| t.id == tid)?.clone();
        (
            s.lang(),
            palette(&s.shell_settings.theme),
            tid,
            raw_x,
            raw_y,
            thread,
            s.conv_labels.clone(),
            s.thread_mute_sub,
            live_viewport(s, window),
        )
    };

    let mw = 248.0;
    let est_h = if labels.is_empty() { 340.0 } else { 408.0 };
    let (mx, my) = clamp_popover_pos(raw_x + 2.0, raw_y + 2.0, mw, est_h, vp);

    let mute_row_idx = if labels.is_empty() { 3 } else { 5 };
    let mute_sub_w = 224.0;
    let mute_sub_h = menu_h(4, 0);
    let (sub_x, sub_y, _) = clamp_submenu_pos(
        mx as f64,
        my as f64,
        mw,
        mute_row_idx,
        mute_sub_w,
        mute_sub_h,
        vp.0,
        vp.1,
    );

    let is_other = crate::ui::sidebar::is_other_thread(&thread);
    let mut panel = ctx_panel(mx, my, mw as f32, pal);

    let make_close_mute = |st: Entity<AppStore>| -> Box<dyn Fn(&bool, &mut Window, &mut App) + 'static> {
        Box::new(move |hovered, _, cx| {
            if *hovered && st.read(cx).thread_mute_sub {
                st.update(cx, |s, cx| {
                    s.thread_mute_sub = false;
                    cx.notify();
                });
            }
        })
    };

    // Pin / Unpin
    {
        let st = store.clone();
        let tid_p = tid.clone();
        let pinned = thread.pinned;
        panel = panel.child(ctx_row(
            "tctx-pin",
            if pinned { IconKind::PinOff } else { IconKind::Pin },
            if pinned {
                t(lang, "Bỏ ghim hội thoại", "Unpin conversation")
            } else {
                t(lang, "Ghim hội thoại", "Pin conversation")
            },
            false,
            false,
            false,
            pal,
            Some(make_close_mute(store.clone())),
            move |_, cx| {
                close_thread_menu(&st, cx);
                social_actions::conv_for_thread(st.clone(), tid_p.clone(), "pin", !pinned, cx);
            },
        ));
    }

    // Move to Other / Focused
    {
        let st = store.clone();
        let tid_a = tid.clone();
        let archived = thread.archived;
        panel = panel.child(ctx_row(
            "tctx-archive",
            IconKind::Filter,
            if is_other {
                t(lang, "Chuyển sang Ưu tiên", "Move to Focused")
            } else {
                t(lang, "Chuyển sang Khác", "Move to Other")
            },
            false,
            false,
            false,
            pal,
            Some(make_close_mute(store.clone())),
            move |_, cx| {
                close_thread_menu(&st, cx);
                social_actions::conv_for_thread(
                    st.clone(),
                    tid_a.clone(),
                    "archive",
                    !archived,
                    cx,
                );
            },
        ));
    }

    // Mark read / unread
    {
        let st = store.clone();
        let tid_u = tid.clone();
        let has_unread = thread.unread > 0;
        panel = panel.child(ctx_row(
            "tctx-unread",
            IconKind::Chat,
            if has_unread {
                t(lang, "Đánh dấu đã đọc", "Mark as read")
            } else {
                t(lang, "Đánh dấu chưa đọc", "Mark as unread")
            },
            false,
            false,
            false,
            pal,
            Some(make_close_mute(store.clone())),
            move |_, cx| {
                close_thread_menu(&st, cx);
                social_actions::conv_for_thread(
                    st.clone(),
                    tid_u.clone(),
                    "unread",
                    !has_unread,
                    cx,
                );
            },
        ));
    }

    // Labels block
    if !labels.is_empty() {
        let mut chips = div().flex().flex_wrap().gap(px(5.0)).pt(px(4.0));
        for lb in &labels {
            let on = thread.label_ids.contains(&lb.id);
            let dot_color = parse_css_hex_color(&lb.color, pal.accent);
            let st_l = store.clone();
            let tid_l = tid.clone();
            let is_grp = thread.group;
            let lid = lb.id;
            chips = chips.child(
                div()
                    .id(SharedString::from(format!("tctx-lbl-{lid}")))
                    .px(px(8.0))
                    .py(px(3.0))
                    .rounded_full()
                    .bg(if on { pal.accent_soft } else { pal.surface2 })
                    .border_1()
                    .border_color(if on { pal.accent } else { pal.border })
                    .flex()
                    .items_center()
                    .gap(px(5.0))
                    .cursor_pointer()
                    .hover(move |s| s.bg(pal.surface3))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(move |_, _, cx| {
                        cx.stop_propagation();
                        social_actions::toggle_thread_label_now(
                            st_l.clone(),
                            tid_l.clone(),
                            is_grp,
                            lid,
                            cx,
                        );
                    })
                    .child(div().size(px(8.0)).rounded_full().bg(dot_color).flex_shrink_0())
                    .child(
                        div()
                            .text_size(px(11.5))
                            .font_weight(if on {
                                FontWeight::SEMIBOLD
                            } else {
                                FontWeight::NORMAL
                            })
                            .text_color(if on { pal.accent_fg } else { pal.text2 })
                            .child(lb.text.clone()),
                    ),
            );
        }
        panel = panel.child(ctx_sep(pal)).child(
            div()
                .px(px(8.0))
                .py(px(4.0))
                .flex()
                .flex_col()
                .child(
                    div()
                        .text_size(px(11.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(pal.muted)
                        .child(t(lang, "Phân loại", "Labels")),
                )
                .child(chips),
        );
    }

    panel = panel.child(ctx_sep(pal));

    // Mute / Unmute
    if thread.muted {
        let st = store.clone();
        let tid_m = tid.clone();
        panel = panel.child(ctx_row(
            "tctx-unmute",
            IconKind::Unmute,
            t(lang, "Bật lại thông báo", "Unmute notifications"),
            false,
            false,
            false,
            pal,
            None,
            move |_, cx| {
                close_thread_menu(&st, cx);
                social_actions::mute_thread_duration(
                    st.clone(),
                    tid_m.clone(),
                    false,
                    -1,
                    t(lang, "Đã bật lại thông báo", "Notifications unmuted"),
                    cx,
                );
            },
        ));
    } else {
        let st_h = store.clone();
        let st_c = store.clone();
        panel = panel.child(ctx_row(
            "tctx-mute",
            IconKind::Mute,
            t(lang, "Tắt thông báo", "Mute notifications"),
            false,
            true,
            mute_sub,
            pal,
            Some(Box::new(move |hovered, _, cx| {
                if *hovered && !st_h.read(cx).thread_mute_sub {
                    st_h.update(cx, |s, cx| {
                        s.thread_mute_sub = true;
                        cx.notify();
                    });
                }
            })),
            move |_, cx| {
                st_c.update(cx, |s, cx| {
                    s.thread_mute_sub = !s.thread_mute_sub;
                    cx.notify();
                });
            },
        ));
    }

    // Add to group (1-1) or View info (group/OA/cloud)
    if !thread.group && !thread.oa && !thread.cloud {
        let st = store.clone();
        let tid_g = tid.clone();
        panel = panel.child(ctx_row(
            "tctx-add-group",
            IconKind::UserPlus,
            t(lang, "Thêm vào nhóm", "Add to group"),
            false,
            false,
            false,
            pal,
            Some(make_close_mute(store.clone())),
            move |_, cx| {
                close_thread_menu(&st, cx);
                st.update(cx, |s, cx| {
                    s.add_to_group_for = Some(tid_g.clone());
                    cx.notify();
                });
            },
        ));
    } else {
        let st = store.clone();
        let tid_i = tid.clone();
        panel = panel.child(ctx_row(
            "tctx-info",
            IconKind::Info,
            t(lang, "Xem thông tin hội thoại", "View conversation info"),
            false,
            false,
            false,
            pal,
            Some(make_close_mute(store.clone())),
            move |_, cx| {
                close_thread_menu(&st, cx);
                social_actions::open_thread_profile(st.clone(), tid_i.clone(), cx);
            },
        ));
    }

    // Hide / Unhide
    {
        let st = store.clone();
        let tid_h = tid.clone();
        let name_h = thread.name.clone();
        let hidden = thread.hidden;
        panel = panel.child(ctx_row(
            "tctx-hide",
            if hidden {
                IconKind::Eye
            } else {
                IconKind::EyeOff
            },
            if hidden {
                t(lang, "Bỏ ẩn trò chuyện", "Unhide conversation")
            } else {
                t(lang, "Ẩn trò chuyện", "Hide conversation")
            },
            false,
            false,
            false,
            pal,
            Some(make_close_mute(store.clone())),
            move |_, cx| {
                close_thread_menu(&st, cx);
                if hidden {
                    social_actions::unhide_conv_now(st.clone(), tid_h.clone(), cx);
                } else {
                    st.update(cx, |s, cx| {
                        s.hide_conv_for = Some((tid_h.clone(), name_h.clone()));
                        cx.notify();
                    });
                }
            },
        ));
    }

    panel = panel.child(ctx_sep(pal));

    // Leave group
    if thread.group {
        let st = store.clone();
        let tid_lv = tid.clone();
        let name_lv = thread.name.clone();
        panel = panel.child(ctx_row(
            "tctx-leave",
            IconKind::Logout,
            t(lang, "Rời nhóm", "Leave group"),
            true,
            false,
            false,
            pal,
            Some(make_close_mute(store.clone())),
            move |_, cx| {
                close_thread_menu(&st, cx);
                st.update(cx, |s, cx| {
                    s.confirm_thread_act =
                        Some((tid_lv.clone(), "leave".to_string(), name_lv.clone()));
                    cx.notify();
                });
            },
        ));
    }

    // Delete conversation
    {
        let st = store.clone();
        let tid_d = tid.clone();
        let name_d = thread.name.clone();
        panel = panel.child(ctx_row(
            "tctx-delete",
            IconKind::Trash,
            t(lang, "Xoá hội thoại", "Delete conversation"),
            true,
            false,
            false,
            pal,
            Some(make_close_mute(store.clone())),
            move |_, cx| {
                close_thread_menu(&st, cx);
                st.update(cx, |s, cx| {
                    s.confirm_thread_act =
                        Some((tid_d.clone(), "delete".to_string(), name_d.clone()));
                    cx.notify();
                });
            },
        ));
    }

    let st_bg = store.clone();
    let mut layer = div()
        .absolute()
        .top_0()
        .left_0()
        .right_0()
        .bottom_0()
        .child(popover_backdrop("thread-menu-backdrop", move |_, cx| {
            close_thread_menu(&st_bg, cx);
        }))
        .child(panel.with_animation(
            "thread-menu-enter",
            Animation::new(Duration::from_millis(135)).with_easing(gpui::ease_out_quint()),
            |el, delta| el.opacity(0.25 + 0.75 * delta).mt(px((1.0 - delta) * 4.0)),
        ));

    // Mute duration submenu ở root layer
    if mute_sub && !thread.muted {
        let mut sub_panel = ctx_panel(sub_x, sub_y, mute_sub_w as f32, pal);
        for (i, (vi_lbl, en_lbl, dur)) in [
            ("Trong 1 giờ", "For 1 hour", 3600i64),
            ("Trong 4 giờ", "For 4 hours", 14400i64),
            ("Đến 8:00 sáng", "Until 8:00 AM", 28800i64),
            ("Cho đến khi mở lại", "Until turned back on", -1i64),
        ]
        .iter()
        .enumerate()
        {
            let st_m = store.clone();
            let tid_m = tid.clone();
            let dur_v = *dur;
            sub_panel = sub_panel.child(ctx_row(
                SharedString::from(format!("tctx-mute-dur-{i}")),
                IconKind::Clock,
                t(lang, vi_lbl, en_lbl),
                false,
                false,
                false,
                pal,
                None,
                move |_, cx| {
                    close_thread_menu(&st_m, cx);
                    social_actions::mute_thread_duration(
                        st_m.clone(),
                        tid_m.clone(),
                        true,
                        dur_v,
                        t(lang, "Đã tắt thông báo", "Notifications muted"),
                        cx,
                    );
                },
            ));
        }
        layer = layer.child(sub_panel);
    }

    Some(layer.into_any_element())
}

// ---------------------------------------------------------------------------
// 3. SideContextMenu (Poll / Reminder / Pinned items trong Info panel)
// ---------------------------------------------------------------------------

fn close_side_menu(store: &Entity<AppStore>, cx: &mut App) {
    store.update(cx, |s, cx| {
        s.side_ctx = None;
        cx.notify();
    });
}

pub fn render_side_context_menu(
    store: &Entity<AppStore>,
    window: &mut Window,
    cx: &mut App,
) -> Option<AnyElement> {
    let (lang, pal, menu, vp) = {
        let s = store.read(cx);
        let menu = s.side_ctx.clone()?;
        (
            s.lang(),
            palette(&s.shell_settings.theme),
            menu,
            live_viewport(s, window),
        )
    };

    let mw = 240.0;
    let (item_cnt, sep_cnt) = match &menu.target {
        SideCtxTarget::Poll { .. } => (3, 0),
        SideCtxTarget::Reminder { id, .. } => {
            if id.is_empty() {
                (3, 0)
            } else {
                (4, 1)
            }
        }
        SideCtxTarget::Pinned { id, .. } => {
            if id.is_empty() {
                (2, 0)
            } else {
                (3, 1)
            }
        }
        SideCtxTarget::MediaItem {
            kind,
            url,
            local_path,
            msg_id,
            cli_id,
            ts,
            ..
        } => {
            let mut cnt = 0usize;
            if !msg_id.is_empty() || !cli_id.is_empty() || *ts > 0 {
                cnt += 1;
            }
            if !url.is_empty() {
                cnt += 1; // Sao chép ảnh / Sao chép liên kết
            }
            if !url.is_empty() || !msg_id.is_empty() || !cli_id.is_empty() {
                cnt += 1; // Lưu vào Cloud
            }
            if *kind != SideMediaKind::Link && !url.is_empty() {
                cnt += 1; // Lưu về máy
            }
            if !url.is_empty() || !local_path.is_empty() {
                cnt += 1; // Mở ngoài
            }
            (cnt.max(1), 0)
        }
    };
    let mh = menu_h(item_cnt, sep_cnt);
    let (mx, my) = clamp_popover_pos(menu.x + 2.0, menu.y + 2.0, mw, mh, vp);
    let mut panel = ctx_panel(mx, my, mw as f32, pal);

    match menu.target {
        SideCtxTarget::Poll { poll, ts } => {
            let st1 = store.clone();
            let st2 = store.clone();
            let st3 = store.clone();
            let poll_dup = poll.clone();
            let poll_view = poll;
            panel = panel
                .child(ctx_row(
                    "sctx-poll-jump",
                    IconKind::Search,
                    t(lang, "Tìm lại vị trí", "Jump to message"),
                    false,
                    false,
                    false,
                    pal,
                    None,
                    move |_, cx| {
                        close_side_menu(&st1, cx);
                        chat_actions::jump_to(st1.clone(), String::new(), String::new(), ts, cx);
                    },
                ))
                .child(ctx_row(
                    "sctx-poll-dup",
                    IconKind::Poll,
                    t(lang, "Tạo bình chọn tương tự", "Create similar poll"),
                    false,
                    false,
                    false,
                    pal,
                    None,
                    move |_, cx| {
                        close_side_menu(&st2, cx);
                        social_actions::poll_copy_new(st2.clone(), poll_dup.clone(), cx);
                    },
                ))
                .child(ctx_row(
                    "sctx-poll-view",
                    IconKind::Info,
                    t(lang, "Xem chi tiết", "View details"),
                    false,
                    false,
                    false,
                    pal,
                    None,
                    move |_, cx| {
                        close_side_menu(&st3, cx);
                        social_actions::open_poll_detail(
                            st3.clone(),
                            api::PollModalState {
                                poll: poll_view.clone(),
                                msg: api::Message::default(),
                                creator: String::new(),
                            },
                            cx,
                        );
                    },
                ));
        }
        SideCtxTarget::Reminder {
            id,
            title,
            ts,
            creator,
        } => {
            let st1 = store.clone();
            let st2 = store.clone();
            let st3 = store.clone();
            let id_open = id.clone();
            let title_open = title.clone();
            let title_copy = title;
            panel = panel
                .child(ctx_row(
                    "sctx-rem-view",
                    IconKind::Info,
                    t(lang, "Xem chi tiết", "View details"),
                    false,
                    false,
                    false,
                    pal,
                    None,
                    move |_, cx| {
                        close_side_menu(&st1, cx);
                        st1.update(cx, |s, cx| {
                            let l = s.lang();
                            s.reminder_detail = Some(ReminderDetailState {
                                id: id_open.clone(),
                                title: title_open.clone(),
                                creator: creator.clone(),
                                created_ts: ts,
                                due_text: fmt_time(ts),
                                due_ts: ts,
                                repeat_label: t(l, "Không lặp lại", "Does not repeat").to_string(),
                            });
                            cx.notify();
                        });
                    },
                ))
                .child(ctx_row(
                    "sctx-rem-jump",
                    IconKind::Search,
                    t(lang, "Tìm lại vị trí", "Jump to message"),
                    false,
                    false,
                    false,
                    pal,
                    None,
                    move |_, cx| {
                        close_side_menu(&st2, cx);
                        chat_actions::jump_to(st2.clone(), String::new(), String::new(), ts, cx);
                    },
                ))
                .child(ctx_row(
                    "sctx-rem-copy",
                    IconKind::Copy,
                    t(lang, "Copy nội dung", "Copy content"),
                    false,
                    false,
                    false,
                    pal,
                    None,
                    move |_, cx| {
                        close_side_menu(&st3, cx);
                        chat_actions::copy_text(st3.clone(), title_copy.clone(), cx);
                    },
                ));
            if !id.is_empty() {
                let st4 = store.clone();
                panel = panel.child(ctx_sep(pal)).child(ctx_row(
                    "sctx-rem-del",
                    IconKind::Trash,
                    t(lang, "Xoá nhắc hẹn", "Delete reminder"),
                    true,
                    false,
                    false,
                    pal,
                    None,
                    move |_, cx| {
                        close_side_menu(&st4, cx);
                        social_actions::reminder_remove_now(st4.clone(), id.clone(), cx);
                    },
                ));
            }
        }
        SideCtxTarget::Pinned {
            id,
            msg_id,
            cli_id,
            ts,
            sender,
            title,
        } => {
            let st1 = store.clone();
            let st2 = store.clone();
            let title_jump = title.clone();
            let title_copy = title;
            panel = panel
                .child(ctx_row(
                    "sctx-pin-jump",
                    IconKind::Search,
                    t(lang, "Tìm lại vị trí", "Jump to message"),
                    false,
                    false,
                    false,
                    pal,
                    None,
                    move |_, cx| {
                        close_side_menu(&st1, cx);
                        let url_fb = title_jump
                            .split_whitespace()
                            .find(|w| w.starts_with("http://") || w.starts_with("https://"))
                            .unwrap_or("")
                            .to_string();
                        let fb = MsgPreviewModalState {
                            title: t(lang, "Tin nhắn đã ghim", "Pinned message").to_string(),
                            sender: sender.clone(),
                            body: title_jump.clone(),
                            url: url_fb,
                            ts,
                            hint: t(
                                lang,
                                "Tin ghim nằm trước mốc lịch sử đã đồng bộ trên máy",
                                "Pinned message is older than locally synced history",
                            )
                            .to_string(),
                            restore_item: None,
                        };
                        chat_actions::jump_to_with_preview(
                            st1.clone(),
                            msg_id.clone(),
                            cli_id.clone(),
                            ts,
                            Some(fb),
                            cx,
                        );
                    },
                ))
                .child(ctx_row(
                    "sctx-pin-copy",
                    IconKind::Copy,
                    t(lang, "Copy nội dung", "Copy content"),
                    false,
                    false,
                    false,
                    pal,
                    None,
                    move |_, cx| {
                        close_side_menu(&st2, cx);
                        chat_actions::copy_text(st2.clone(), title_copy.clone(), cx);
                    },
                ));
            if !id.is_empty() {
                let st3 = store.clone();
                panel = panel.child(ctx_sep(pal)).child(ctx_row(
                    "sctx-pin-unpin",
                    IconKind::PinOff,
                    t(lang, "Bỏ ghim", "Unpin"),
                    true,
                    false,
                    false,
                    pal,
                    None,
                    move |_, cx| {
                        close_side_menu(&st3, cx);
                        social_actions::unpin_msg_now(st3.clone(), id.clone(), cx);
                    },
                ));
            }
        }
        SideCtxTarget::MediaItem {
            kind,
            url,
            thumb: _,
            title,
            local_path,
            thread_id,
            msg_id,
            cli_id,
            ts,
            from_lightbox,
        } => {
            let kind_hint = match kind {
                SideMediaKind::Photo => "image",
                SideMediaKind::Video => "video",
                SideMediaKind::File => "file",
                SideMediaKind::Link => "link",
            };
            let name_hint = m::file_name_hint(kind_hint, &title, &url);

            // 1. Nhảy tới tin nhắn gốc (tự đóng Lightbox nếu đang xem toàn màn hình)
            if !msg_id.is_empty() || !cli_id.is_empty() || ts > 0 {
                let st_jump = store.clone();
                let mid_j = msg_id.clone();
                let cid_j = cli_id.clone();
                panel = panel.child(ctx_row(
                    "sctx-media-jump",
                    IconKind::Search,
                    t(lang, "Đi tới tin nhắn gốc", "Jump to message"),
                    false,
                    false,
                    false,
                    pal,
                    None,
                    move |_, cx| {
                        st_jump.update(cx, |s, cx| {
                            s.side_ctx = None;
                            if from_lightbox {
                                s.lightbox = None;
                            }
                            cx.notify();
                        });
                        chat_actions::jump_to(st_jump.clone(), mid_j.clone(), cid_j.clone(), ts, cx);
                    },
                ));
            }

            // 2. Sao chép ảnh (với ảnh) hoặc Sao chép liên kết (với video/tệp/link)
            if !url.is_empty() {
                let st_copy = store.clone();
                let url_copy = url.clone();
                if kind == SideMediaKind::Photo {
                    let rot = m::rot_get(&store.read(cx).media_rot, &url_copy);
                    panel = panel.child(ctx_row(
                        "sctx-media-copy-img",
                        IconKind::Copy,
                        t(lang, "Sao chép ảnh", "Copy image"),
                        false,
                        false,
                        false,
                        pal,
                        None,
                        move |_, cx| {
                            close_side_menu(&st_copy, cx);
                            chat_actions::copy_image_url_now(
                                st_copy.clone(),
                                url_copy.clone(),
                                rot,
                                cx,
                            );
                        },
                    ));
                } else {
                    panel = panel.child(ctx_row(
                        "sctx-media-copy-link",
                        IconKind::Copy,
                        t(lang, "Sao chép liên kết", "Copy link"),
                        false,
                        false,
                        false,
                        pal,
                        None,
                        move |_, cx| {
                            close_side_menu(&st_copy, cx);
                            chat_actions::copy_text(st_copy.clone(), url_copy.clone(), cx);
                        },
                    ));
                }
            }

            // 2b. Chuyển tiếp mục media này tới hội thoại khác (#49)
            if !url.is_empty() || !msg_id.is_empty() || !cli_id.is_empty() {
                let st_fwd = store.clone();
                let tid_f = thread_id.clone();
                let mid_f = msg_id.clone();
                let cid_f = cli_id.clone();
                let url_f = url.clone();
                let name_f = name_hint.clone();
                let is_link_f = kind == SideMediaKind::Link;
                panel = panel.child(ctx_row(
                    "sctx-media-forward",
                    IconKind::Forward,
                    t(lang, "Chuyển tiếp", "Forward"),
                    false,
                    false,
                    false,
                    pal,
                    None,
                    move |_, cx| {
                        chat_actions::open_forward_for_media_item(
                            st_fwd.clone(),
                            tid_f.clone(),
                            mid_f.clone(),
                            cid_f.clone(),
                            url_f.clone(),
                            name_f.clone(),
                            is_link_f,
                            from_lightbox,
                            cx,
                        );
                    },
                ));
            }

            // 3. Lưu vào Cloud (My Documents) — dùng cùng cơ chế forward tin gốc như chuột phải ở chat
            if !url.is_empty() || !msg_id.is_empty() || !cli_id.is_empty() {
                let st_cloud = store.clone();
                let tid_c = thread_id.clone();
                let mid_c = msg_id.clone();
                let cid_c = cli_id.clone();
                let url_c = url.clone();
                let name_c = name_hint.clone();
                panel = panel.child(ctx_row(
                    "sctx-media-cloud",
                    IconKind::Cloud,
                    t(lang, "Lưu vào My Documents", "Save to My Documents"),
                    false,
                    false,
                    false,
                    pal,
                    None,
                    move |_, cx| {
                        close_side_menu(&st_cloud, cx);
                        chat_actions::save_media_item_to_cloud_now(
                            st_cloud.clone(),
                            tid_c.clone(),
                            mid_c.clone(),
                            cid_c.clone(),
                            url_c.clone(),
                            name_c.clone(),
                            cx,
                        );
                    },
                ));
            }

            // 4. Lưu về máy… (với Ảnh / Video / Tệp)
            if kind != SideMediaKind::Link && !url.is_empty() {
                let st_dl = store.clone();
                let url_dl = url.clone();
                let name_dl = name_hint.clone();
                panel = panel.child(ctx_row(
                    "sctx-media-download",
                    IconKind::Download,
                    t(lang, "Lưu về máy…", "Save as…"),
                    false,
                    false,
                    false,
                    pal,
                    None,
                    move |_, cx| {
                        close_side_menu(&st_dl, cx);
                        chat_actions::download_file_save_as(
                            st_dl.clone(),
                            url_dl.clone(),
                            name_dl.clone(),
                            cx,
                        );
                    },
                ));
            }

            // 5. Mở bằng ứng dụng ngoài
            if !url.is_empty() || !local_path.is_empty() {
                let st_open = store.clone();
                let url_open = url;
                let lp_open = local_path;
                let name_open = name_hint;
                panel = panel.child(ctx_row(
                    "sctx-media-open",
                    IconKind::ExternalLink,
                    t(lang, "Mở bằng ứng dụng ngoài", "Open externally"),
                    false,
                    false,
                    false,
                    pal,
                    None,
                    move |_, cx| {
                        close_side_menu(&st_open, cx);
                        if kind == SideMediaKind::File {
                            chat_actions::open_or_download_file(
                                st_open.clone(),
                                url_open.clone(),
                                name_open.clone(),
                                lp_open.clone(),
                                true,
                                cx,
                            );
                        } else if !url_open.is_empty() {
                            crate::app::open_external(&url_open);
                        }
                    },
                ));
            }
        }
    }

    let st_bg = store.clone();
    Some(
        div()
            .absolute()
            .top_0()
            .left_0()
            .right_0()
            .bottom_0()
            .child(popover_backdrop("side-menu-backdrop", move |_, cx| {
                close_side_menu(&st_bg, cx);
            }))
            .child(panel)
            .into_any_element(),
    )
}

// ---------------------------------------------------------------------------
// 4. QuickReactBar + Personalizer / Full Emoji Grid (clamped inside viewport)
// ---------------------------------------------------------------------------

const EXTRA_REACTIONS: &[(&str, &str, &str)] = &[
    ("/-heart", "Tim", "Heart"),
    ("/-strong", "Like", "Like"),
    (":>", "Haha", "Haha"),
    (":o", "Wow", "Wow"),
    (":-((", "Buồn", "Sad"),
    (":-h", "Phẫn nộ", "Angry"),
    (":))", "Cười lăn", "ROFL"),
    (":D", "Cười tươi", "Grin"),
    (":)", "Mỉm cười", "Smile"),
    (";-)", "Nháy mắt", "Wink"),
    (":P", "Lè lưỡi", "Tongue"),
    ("B-)", "Ngầu", "Cool"),
    (":$", "Ngại", "Shy"),
    ("x-)", "Mê mẩn", "In love"),
    (":*", "Hôn", "Kiss"),
    (":')", "Rưng rưng", "Touched"),
    ("/-showlove", "Yêu thích", "Love"),
    ("/-loveu", "Thương", "Care"),
    ("/-rose", "Hoa hồng", "Rose"),
    ("/-fade", "Hoa héo", "Wilted rose"),
    ("/-beer", "Bia", "Beer"),
    ("/-coffee", "Cà phê", "Coffee"),
    ("/-cake", "Bánh kem", "Cake"),
    ("/-bd", "Quà tặng", "Gift"),
    ("/-ok", "OK", "OK"),
    ("/-thanks", "Cảm ơn", "Thanks"),
    (":handclap", "Vỗ tay", "Clap"),
    ("/-v", "Chiến thắng", "Victory"),
    ("/-punch", "Cố lên", "Cheer up"),
    ("/-share", "Chia sẻ", "Share"),
    ("/-weak", "Không thích", "Dislike"),
    ("/-bome", "Bom", "Bomb"),
    ("/-li", "Sét", "Lightning"),
    ("/-shit", "Hài hước", "Funny"),
    (":-bye", "Tạm biệt", "Bye"),
    (":-dig", "Ngạc nhiên", "Surprised"),
];

#[cfg_attr(not(test), allow(dead_code))]
pub fn quick_bar_expanded_h(bar_count: usize) -> f64 {
    const TILE: f64 = 36.0;
    let grid_rows = EXTRA_REACTIONS.len().div_ceil(6);
    let grid_h = grid_rows as f64 * TILE + grid_rows.saturating_sub(1) as f64 * 4.0;
    let chips_rows = bar_count.max(1).div_ceil(4);
    let chips_h = chips_rows as f64 * 32.0 + chips_rows.saturating_sub(1) as f64 * 6.0;
    18.0 + 38.0 + 18.0 + 26.0 + 8.0 + chips_h + 10.0 + grid_h
}

fn close_quick_react(store: &Entity<AppStore>, cx: &mut App) {
    store.update(cx, |s, cx| {
        s.react_for = None;
        s.react_more_open = false;
        cx.notify();
    });
}

#[derive(Clone)]
struct DragQuickReact {
    index: usize,
    code: String,
    store: Entity<AppStore>,
    pal: Palette,
}

struct DragQuickReactGhost {
    code: String,
    store: Entity<AppStore>,
    pal: Palette,
}

impl gpui::Render for DragQuickReactGhost {
    fn render(&mut self, _window: &mut Window, cx: &mut gpui::Context<Self>) -> impl IntoElement {
        div()
            .size(px(40.0))
            .rounded_full()
            .bg(self.pal.glass)
            .border_2()
            .border_color(self.pal.accent)
            .shadow_lg()
            .flex()
            .items_center()
            .justify_center()
            .child(render_react_glyph(&self.store, &self.code, 24.0, cx))
    }
}

pub fn render_quick_react_bar(
    store: &Entity<AppStore>,
    window: &mut Window,
    cx: &mut App,
) -> Option<AnyElement> {
    let (
        lang,
        pal,
        idx,
        more_open,
        raw_x,
        raw_y,
        vp,
        mine_reacted,
        is_mine_msg,
        in_lightbox,
        info_w,
        personal_bar,
        active_spam,
    ) = {
        let s = store.read(cx);
        let idx = s.react_for?;
        let mine_reacted = crate::reaction::my_reaction(&s.messages, idx, &s.my_uid).is_some();
        let is_mine_msg = s.messages.get(idx).map(|m| m.mine).unwrap_or(false);
        let in_lightbox = s.lightbox.is_some();
        let info_w = if s.show_info { 300.0 } else { 0.0 };
        let personal_bar = if s.shell_settings.quick_react_bar.is_empty() {
            crate::system::window_state::default_quick_react_bar()
        } else {
            s.shell_settings.quick_react_bar.clone()
        };
        (
            s.lang(),
            palette(&s.shell_settings.theme),
            idx,
            s.react_more_open,
            s.react_at.0,
            s.react_at.1,
            live_viewport(s, window),
            mine_reacted,
            is_mine_msg,
            in_lightbox,
            info_w,
            personal_bar,
            s.quick_react_code.clone(),
        )
    };

    let bar_len = personal_bar.len();
    let bar_w = if more_open {
        344.0_f64.max(bar_len as f64 * 40.0 + if mine_reacted { 96.0 } else { 62.0 })
    } else {
        (bar_len as f64 * 40.0 + if mine_reacted { 96.0 } else { 62.0 }).max(248.0)
    };
    let compact_h = BAR_H + 14.0;
    let bar_h = if more_open {
        // Chỉ gồm thanh trên cùng (kéo thả trực tiếp) + header + lưới 6 cột (bỏ hàng chip dư ở giữa)
        let grid_rows = (EXTRA_REACTIONS.len() + 5) / 6;
        let grid_h = grid_rows as f64 * 36.0 + grid_rows.saturating_sub(1) as f64 * 4.0;
        16.0 + 38.0 + 17.0 + 28.0 + 8.0 + grid_h
    } else {
        compact_h
    };
    // Căn vị trí sát ngay phía trên bong bóng theo đúng phía trái / phải của tin nhắn:
    // - Tin đi (`mine`): neo sát lề phải khung chat, ngay phía trên bong bóng.
    // - Tin đến (`!mine`): neo sát ngay phía trên bong bóng bên trái.
    let chat_right_edge = (vp.0 - info_w - 18.0).max(EDGE + bar_w);
    let chat_left_edge = if vp.0 < 760.0 { 60.0 + 260.0 + 48.0 } else { 60.0 + 310.0 + 48.0 };
    let desired_x = if in_lightbox {
        raw_x - bar_w * 0.5
    } else if is_mine_msg {
        chat_right_edge - bar_w
    } else {
        (raw_x - bar_w * 0.22).max(chat_left_edge).min(chat_right_edge - bar_w)
    };
    let anchor_h = if more_open { bar_h } else { compact_h };
    let desired_y = if raw_y < EDGE + anchor_h + 12.0 {
        raw_y + 28.0
    } else {
        raw_y - anchor_h - 10.0
    };
    let (bx, by) = clamp_popover_pos(desired_x, desired_y, bar_w, bar_h, vp);

    // Hàng cảm xúc cá nhân trên cùng: nút tròn đều 36×36, emoji căn giữa trọng tâm,
    // viền active cân đối và HỖ TRỢ KÉO THẢ (Drag & Drop) trực tiếp trên thanh!
    let mut top_row = div().flex().items_center().justify_center().gap(px(4.0));
    for (i, code) in personal_bar.iter().enumerate() {
        let is_def =
            crate::reaction::norm_icon(code) == crate::reaction::norm_icon(&active_spam);
        let c_pick = code.clone();
        let c_def = code.clone();
        let c_rm = code.clone();
        let st_pick = store.clone();
        let st_def = store.clone();
        let st_drop = store.clone();
        let st_rm = store.clone();
        let drag_payload = DragQuickReact {
            index: i,
            code: code.clone(),
            store: store.clone(),
            pal,
        };

        let btn = div()
            .id(SharedString::from(format!("qr-btn-{i}")))
            .size(px(36.0))
            .rounded_full()
            .bg(if is_def {
                pal.accent_soft
            } else {
                gpui::transparent_black()
            })
            .border_2()
            .border_color(if is_def {
                pal.accent
            } else {
                gpui::transparent_black()
            })
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .hover(move |s| {
                s.bg(if is_def {
                    hexa(pal.accent_rgb, if pal.is_dark { 0.26 } else { 0.16 })
                } else {
                    pal.surface3
                })
            })
            .on_drag(drag_payload, |drag, _, _, cx| {
                cx.new(|_| DragQuickReactGhost {
                    code: drag.code.clone(),
                    store: drag.store.clone(),
                    pal: drag.pal,
                })
            })
            .drag_over::<DragQuickReact>(move |s, _, _, _| {
                s.bg(pal.accent_soft).border_2().border_color(pal.accent2)
            })
            .on_drop::<DragQuickReact>(move |drag, _, cx| {
                if drag.index != i {
                    chat_actions::reorder_personal_quick_react(st_drop.clone(), drag.index, i, cx);
                }
            })
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_mouse_down(MouseButton::Right, move |_, _, cx| {
                cx.stop_propagation();
                chat_actions::set_quick_react_default_only(st_def.clone(), &c_def, cx);
            })
            .on_click(move |_, _, cx| {
                cx.stop_propagation();
                close_quick_react(&st_pick, cx);
                chat_actions::pick_reaction(st_pick.clone(), idx, &c_pick, cx);
            })
            .child(render_react_glyph(store, code, 22.0, cx));

        // Đặt nút tròn `btn` và badge dấu `×` đỏ là 2 phần tử anh em trong cùng slot `relative`
        // để dấu `×` luôn vẽ đè NỔI TRÊN viền xanh tròn `border_2` (không bao giờ bị viền xanh cắt đè).
        let mut slot = div()
            .relative()
            .size(px(36.0))
            .flex_shrink_0()
            .child(btn);

        if more_open && bar_len > 1 {
            slot = slot.child(
                div()
                    .id(SharedString::from(format!("qr-top-rm-{i}")))
                    .absolute()
                    .top(px(-3.0))
                    .right(px(-3.0))
                    .size(px(15.0))
                    .rounded_full()
                    .bg(pal.danger)
                    .border_1()
                    .border_color(pal.glass)
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(move |_, _, cx| {
                        cx.stop_propagation();
                        chat_actions::toggle_personal_quick_react(st_rm.clone(), &c_rm, cx);
                    })
                    .child(icon(IconKind::Close, 8.5, hex(0xffffff))),
            );
        }

        top_row = top_row.child(slot);
    }

    // Dải phân cách + nút mở rộng (+) tròn đều + nút gỡ (×) tròn đều
    let st_more = store.clone();
    top_row = top_row
        .child(div().w(px(1.0)).h(px(20.0)).mx(px(3.0)).bg(pal.border))
        .child(
            div()
                .id("qr-toggle-more")
                .size(px(32.0))
                .flex_shrink_0()
                .rounded_full()
                .bg(if more_open {
                    pal.accent_soft
                } else {
                    pal.surface2
                })
                .border_1()
                .border_color(if more_open { pal.accent } else { pal.border })
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .hover(move |s| s.bg(pal.surface3))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(move |_, _, cx| {
                    cx.stop_propagation();
                    st_more.update(cx, |s, cx| {
                        s.react_more_open = !s.react_more_open;
                        cx.notify();
                    });
                })
                .child(icon(
                    if more_open {
                        IconKind::ChevronUp
                    } else {
                        IconKind::Plus
                    },
                    14.0,
                    if more_open { pal.accent_fg } else { pal.text2 },
                )),
        );

    if mine_reacted {
        let st_rm = store.clone();
        top_row = top_row.child(
            div()
                .id("qr-remove-mine")
                .size(px(32.0))
                .flex_shrink_0()
                .rounded_full()
                .bg(hexa(0xf05d67, if pal.is_dark { 0.14 } else { 0.10 }))
                .border_1()
                .border_color(hexa(0xf05d67, 0.28))
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .hover(|s| s.bg(hexa(0xf05d67, 0.24)))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(move |_, _, cx| {
                    cx.stop_propagation();
                    close_quick_react(&st_rm, cx);
                    chat_actions::react_to(st_rm.clone(), idx, "", cx);
                })
                .child(icon(IconKind::Close, 13.0, pal.danger)),
        );
    }

    let mut card = div()
        .absolute()
        .left(px(bx))
        .top(px(by))
        .w(px(bar_w as f32))
        .p(px(8.0))
        .rounded(px(if more_open { 14.0 } else { 24.0 }))
        .bg(pal.glass)
        .border_1()
        .border_color(pal.border_strong)
        .shadow_lg()
        .flex()
        .flex_col()
        .gap(px(8.0))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
        .child(top_row);

    if more_open {
        let st_reset = store.clone();
        let st_close = store.clone();
        let ed_head = div()
            .w_full()
            .pt(px(8.0))
            .border_t_1()
            .border_color(pal.border)
            .flex()
            .items_center()
            .justify_between()
            .gap(px(8.0))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(1.0))
                    .child(
                        div()
                            .text_size(px(12.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(pal.text2)
                            .child(format!(
                                "{} ({}/8)",
                                t(lang, "Thanh cảm xúc", "Reaction bar"),
                                personal_bar.len()
                            )),
                    )
                    .child(
                        div()
                            .text_size(px(10.5))
                            .text_color(pal.muted)
                            .child(t(
                                lang,
                                "Kéo thả trực tiếp trên thanh để đổi vị trí",
                                "Drag directly on the top bar to reorder",
                            )),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .child(
                        div()
                            .id("qr-reset-btn")
                            .px(px(8.0))
                            .py(px(3.5))
                            .rounded(px(6.0))
                            .bg(pal.surface2)
                            .border_1()
                            .border_color(pal.border)
                            .text_size(px(11.5))
                            .text_color(pal.text2)
                            .cursor_pointer()
                            .hover(move |s| s.bg(pal.surface3))
                            .on_click(move |_, _, cx| {
                                cx.stop_propagation();
                                chat_actions::reset_personal_quick_react(st_reset.clone(), cx);
                            })
                            .child(t(lang, "Mặc định", "Default")),
                    )
                    .child(
                        div()
                            .id("qr-ed-close")
                            .size(px(24.0))
                            .rounded(px(6.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .cursor_pointer()
                            .hover(move |s| s.bg(pal.surface3))
                            .on_click(move |_, _, cx| {
                                cx.stop_propagation();
                                close_quick_react(&st_close, cx);
                            })
                            .child(icon(IconKind::Close, 13.0, pal.muted)),
                    ),
            );

        // Lưới 6 cột tất cả 36 cảm xúc Zalo (click bật/tắt trên thanh cá nhân, chuột phải đặt mặc định)
        let mut grid_col = div().flex().flex_col().gap(px(4.0));
        for (row_i, chunk) in EXTRA_REACTIONS.chunks(6).enumerate() {
            let mut row = div().flex().items_center().gap(px(4.0));
            for (col_i, (code, _vi, _en)) in chunk.iter().enumerate() {
                let norm_c = crate::reaction::norm_icon(code);
                let in_bar = personal_bar
                    .iter()
                    .any(|x| crate::reaction::norm_icon(x) == norm_c);
                let code_str = *code;
                let st_tog = store.clone();
                let st_def = store.clone();
                let mut tile = div()
                    .id(SharedString::from(format!("qr-ex-{row_i}-{col_i}")))
                    .relative()
                    .flex_1()
                    .h(px(36.0))
                    .rounded(px(8.0))
                    .bg(if in_bar { pal.accent_soft } else { pal.surface2 })
                    .border_1()
                    .border_color(if in_bar { pal.accent } else { pal.border })
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .hover(move |s| s.bg(pal.surface3))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_mouse_down(MouseButton::Right, move |_, _, cx| {
                        cx.stop_propagation();
                        chat_actions::set_quick_react_default_only(st_def.clone(), code_str, cx);
                    })
                    .on_click(move |_, _, cx| {
                        cx.stop_propagation();
                        chat_actions::toggle_personal_quick_react(st_tog.clone(), code_str, cx);
                    })
                    .child(render_react_glyph(store, code_str, 22.0, cx));

                if in_bar {
                    tile = tile.child(
                        div()
                            .absolute()
                            .top(px(2.0))
                            .right(px(2.0))
                            .size(px(13.0))
                            .rounded_full()
                            .bg(pal.accent)
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(icon(IconKind::Check, 8.0, pal.accent_ink)),
                    );
                }
                row = row.child(tile);
            }
            grid_col = grid_col.child(row);
        }

        card = card.child(ed_head).child(grid_col);
    }

    let anim_card = card.with_animation(
        ElementId::Name(SharedString::from(format!("qr-bar-in-{idx}-{more_open}"))),
        Animation::new(Duration::from_millis(140)).with_easing(gpui::ease_out_quint()),
        |el, delta| el.opacity(delta).mt(px((1.0 - delta) * 8.0)),
    );

    let st_bg = store.clone();
    Some(
        div()
            .absolute()
            .top_0()
            .left_0()
            .right_0()
            .bottom_0()
            .child(popover_backdrop("quick-react-backdrop", move |_, cx| {
                close_quick_react(&st_bg, cx);
            }))
            .child(anim_card)
            .into_any_element(),
    )
}

// ---------------------------------------------------------------------------
// 5. ReactionDetail Modal (có tab lọc theo emoji + danh sách người thả)
// ---------------------------------------------------------------------------

pub fn render_reaction_detail(
    store: &Entity<AppStore>,
    _window: &mut Window,
    cx: &mut App,
) -> Option<AnyElement> {
    let (lang, pal, idx, active_id, groups, people, total, missing_uids) = {
        let s = store.read(cx);
        let idx = s.react_detail?;
        let m = s.messages.get(idx)?.clone();
        let active_id = s.active.clone();
        let (peer_name, is_group) = s
            .active_thread()
            .map(|th| (th.name.clone(), th.group))
            .unwrap_or_default();
        let my_uid = s.my_uid.clone();
        let lang = s.lang();
        let groups = crate::reaction::reaction_groups(&m);
        let raw_people = crate::reaction::reaction_people(&m, &my_uid, &peer_name, is_group);
        let total = crate::reaction::reaction_total(&m);
        let extra_map = snapshot_react_profiles();
        let mut missing_uids = Vec::new();
        let people: Vec<(String, String, String, Vec<(String, usize)>)> = raw_people
            .into_iter()
            .map(|p| {
                let (mut name, avatar) = resolve_person_identity(s, &p.uid, &p.name, &extra_map);
                if p.uid == my_uid {
                    let you_lbl = t(lang, "Bạn", "You");
                    if name.is_empty() || api::looks_unresolved_uid_name(&name, &p.uid) {
                        name = you_lbl.to_string();
                    } else if name != you_lbl && !name.contains(&format!("({you_lbl})")) {
                        name = format!("{name} ({you_lbl})");
                    }
                } else if person_needs_profile_fetch(&p.uid, &name, &avatar) {
                    missing_uids.push(p.uid.clone());
                }
                (p.uid, name, avatar, p.counts)
            })
            .collect();
        (
            lang,
            palette(&s.shell_settings.theme),
            idx,
            active_id,
            groups,
            people,
            total,
            missing_uids,
        )
    };

    // Resolve batch hồ sơ người thả còn thiếu tên/avatar ở nền.
    if !missing_uids.is_empty() {
        let mut sorted = missing_uids;
        sorted.sort();
        sorted.dedup();
        let fetch_key = format!(
            "{}:{idx}:{}",
            active_id.as_deref().unwrap_or(""),
            sorted.join(",")
        );
        let should_fetch = {
            let lock = REACT_LAST_FETCH.get_or_init(|| Mutex::new(String::new()));
            if let Ok(mut prev) = lock.lock() {
                if *prev != fetch_key {
                    *prev = fetch_key;
                    true
                } else {
                    false
                }
            } else {
                false
            }
        };
        if should_fetch {
            let st_res = store.clone();
            cx.spawn(async move |cx: &mut AsyncApp| {
                let fetched = spawn_bg(async move { api::resolve_user_profiles_batch(sorted).await })
                    .await
                    .unwrap_or_default();
                if !fetched.is_empty() {
                    let mut changed = false;
                    if let Ok(mut map) = REACT_PROFILES
                        .get_or_init(|| Mutex::new(HashMap::new()))
                        .lock()
                    {
                        for (k, v) in fetched {
                            if map.get(&k) != Some(&v) {
                                map.insert(k, v);
                                changed = true;
                            }
                        }
                    }
                    if changed {
                        st_res.update(cx, |_, cx| cx.notify());
                    }
                }
            })
            .detach();
        }
    }

    let filter_code = get_react_filter(idx);
    let filtered_people: Vec<(String, String, String, Vec<(String, usize)>)> =
        if filter_code.is_empty() {
            people
        } else {
            people
                .into_iter()
                .filter_map(|(u, n, av, counts)| {
                    let matched: Vec<(String, usize)> = counts
                        .into_iter()
                        .filter(|(c, _)| {
                            crate::reaction::norm_icon(c)
                                == crate::reaction::norm_icon(&filter_code)
                        })
                        .collect();
                    if matched.is_empty() {
                        None
                    } else {
                        Some((u, n, av, matched))
                    }
                })
                .collect()
        };

    let st_close_bg = store.clone();
    let st_close_hd = store.clone();

    let mut body = div().flex().flex_col().gap(px(12.0)).p(px(14.0));

    if groups.is_empty() {
        body = body.child(
            div()
                .py(px(28.0))
                .flex()
                .flex_col()
                .items_center()
                .gap(px(8.0))
                .child(icon(IconKind::Smile, 26.0, pal.muted))
                .child(
                    div()
                        .text_size(px(13.0))
                        .text_color(pal.muted)
                        .child(t(lang, "Chưa có cảm xúc", "No reactions yet")),
                ),
        );
    } else {
        // Thanh tab lọc cảm xúc: Tất cả + từng loại cảm xúc
        let st_all = store.clone();
        let all_on = filter_code.is_empty();
        let mut tabs = div().flex().flex_wrap().items_center().gap(px(6.0)).child(
            div()
                .id("rd-tab-all")
                .px(px(10.0))
                .py(px(5.0))
                .rounded_full()
                .bg(if all_on { pal.accent_soft } else { pal.surface2 })
                .border_1()
                .border_color(if all_on { pal.accent } else { pal.border })
                .text_size(px(12.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(if all_on { pal.accent_fg } else { pal.text2 })
                .cursor_pointer()
                .hover(move |s| s.bg(pal.surface3))
                .on_click(move |_, _, cx| {
                    cx.stop_propagation();
                    set_react_filter(idx, String::new());
                    st_all.update(cx, |_, cx| cx.notify());
                })
                .child(format!("{} ({total})", t(lang, "Tất cả", "All"))),
        );

        for (gi, g) in groups.iter().enumerate() {
            let on = !filter_code.is_empty()
                && crate::reaction::norm_icon(&filter_code) == crate::reaction::norm_icon(&g.icon);
            let g_code = g.icon.clone();
            let st_g = store.clone();
            tabs = tabs.child(
                div()
                    .id(SharedString::from(format!("rd-tab-{gi}")))
                    .px(px(9.0))
                    .py(px(4.0))
                    .rounded_full()
                    .bg(if on { pal.accent_soft } else { pal.surface2 })
                    .border_1()
                    .border_color(if on { pal.accent } else { pal.border })
                    .flex()
                    .items_center()
                    .gap(px(5.0))
                    .cursor_pointer()
                    .hover(move |s| s.bg(pal.surface3))
                    .on_click(move |_, _, cx| {
                        cx.stop_propagation();
                        set_react_filter(idx, g_code.clone());
                        st_g.update(cx, |_, cx| cx.notify());
                    })
                    .child(render_react_glyph(store, &g.icon, 18.0, cx))
                    .child(
                        div()
                            .text_size(px(12.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(if on { pal.accent_fg } else { pal.text2 })
                            .child(g.count.to_string()),
                    ),
            );
        }

        let mut list = div()
            .id("rd-people-scroll")
            .max_h(px(320.0))
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap(px(4.0));

        for (pi, (p_uid, p_name, p_avatar, p_counts)) in filtered_people.iter().enumerate() {
            let mut icons_row = div().flex().items_center().gap(px(6.0));
            for (code, cnt) in p_counts {
                let mut pill = div()
                    .flex()
                    .items_center()
                    .gap(px(2.0))
                    .child(render_react_glyph(store, code, 18.0, cx));
                if *cnt > 1 {
                    pill = pill.child(
                        div()
                            .text_size(px(11.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(pal.muted)
                            .child(format!("×{cnt}")),
                    );
                }
                icons_row = icons_row.child(pill);
            }

            let st_p = store.clone();
            let uid_c = p_uid.clone();
            let name_c = p_name.clone();
            let av_c = p_avatar.clone();
            list = list.child(
                div()
                    .id(SharedString::from(format!("rd-person-{pi}")))
                    .w_full()
                    .px(px(8.0))
                    .py(px(6.0))
                    .rounded(px(9.0))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(10.0))
                    .cursor_pointer()
                    .hover(move |s| s.bg(pal.surface2))
                    .on_click(move |_, _, cx| {
                        cx.stop_propagation();
                        if !uid_c.is_empty() && uid_c != "0" {
                            st_p.update(cx, |s, cx| {
                                s.react_detail = None;
                                cx.notify();
                            });
                            social_actions::open_person_card(
                                st_p.clone(),
                                api::GroupMember {
                                    uid: uid_c.clone(),
                                    name: name_c.clone(),
                                    avatar: av_c.clone(),
                                    ..Default::default()
                                },
                                cx,
                            );
                        }
                    })
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(9.0))
                            .min_w(px(0.0))
                            .flex_1()
                            .child(render_avatar(store, p_avatar, p_name, 30.0, false, pal, cx))
                            .child(
                                div()
                                    .text_size(px(13.0))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(pal.text)
                                    .truncate()
                                    .child(p_name.clone()),
                            ),
                    )
                    .child(icons_row),
            );
        }

        body = body.child(tabs).child(list);
    }

    let card = div()
        .w(px(460.0))
        .max_w(px(460.0))
        .rounded(px(14.0))
        .bg(pal.glass)
        .border_1()
        .border_color(pal.border_strong)
        .shadow_lg()
        .flex()
        .flex_col()
        .overflow_hidden()
        .child(modal_header(
            t(lang, "Cảm xúc", "Reactions"),
            pal,
            move |_, cx| {
                st_close_hd.update(cx, |s, cx| {
                    s.react_detail = None;
                    cx.notify();
                });
            },
        ))
        .child(body);

    Some(modal_backdrop(
        "react-detail-backdrop",
        pal,
        move |_, cx| {
            st_close_bg.update(cx, |s, cx| {
                s.react_detail = None;
                cx.notify();
            });
        },
        card,
    ))
}

// ---------------------------------------------------------------------------
// 6. MessageDetail Modal (Seen by / Delivered to / Not seen)
// ---------------------------------------------------------------------------

pub fn render_message_detail(
    store: &Entity<AppStore>,
    _window: &mut Window,
    cx: &mut App,
) -> Option<AnyElement> {
    let (
        lang,
        pal,
        det,
        m,
        is_group,
        is_cloud,
        sender_name,
        sender_avatar,
        report,
    ) = {
        let s = store.read(cx);
        let det = s.msg_detail.clone()?;
        let m = s.messages.get(det.idx)?.clone();
        let thread = s.active_thread().cloned();
        let peer_name = thread.as_ref().map(|t| t.name.clone()).unwrap_or_default();
        let peer_avatar = thread.as_ref().map(|t| t.avatar.clone()).unwrap_or_default();
        let is_group = thread.as_ref().map(|t| t.group).unwrap_or(false);
        let is_cloud = thread.as_ref().map(|t| t.cloud).unwrap_or(false);
        let group_members = if is_group && s.active.as_deref() == Some(s.group_info.id.as_str()) {
            s.group_info.members.clone()
        } else {
            Vec::new()
        };
        let lang = s.lang();
        let report = api::classify_msg_receipts(
            &m,
            &det.entries,
            &s.my_uid,
            &peer_name,
            &peer_avatar,
            is_group,
            &group_members,
        );
        let sender_name = if m.mine {
            let you = t(lang, "Bạn", "You");
            if s.me.name.is_empty() {
                you.to_string()
            } else {
                format!("{} ({you})", s.me.name)
            }
        } else if !m.sender.is_empty() {
            m.sender.clone()
        } else if !peer_name.is_empty() {
            peer_name.clone()
        } else {
            t(lang, "Đối phương", "Recipient").to_string()
        };
        let sender_avatar = if m.mine {
            s.me.avatar.clone()
        } else if is_group {
            group_members
                .iter()
                .find(|gm| {
                    (!m.sender_uid.is_empty() && gm.uid == m.sender_uid)
                        || (!m.sender.is_empty() && gm.name == m.sender)
                })
                .map(|gm| gm.avatar.clone())
                .unwrap_or_default()
        } else {
            peer_avatar
        };
        (
            lang,
            palette(&s.shell_settings.theme),
            det,
            m,
            is_group,
            is_cloud,
            sender_name,
            sender_avatar,
            report,
        )
    };

    let preview = api::preview_text(&m);
    let sent_at = full_datetime(m.ts);
    let (badge_bg, badge_fg, overall_label) = match report.overall {
        "Đã xem" => (
            hexa(0x22c55e, 0.16),
            pal.green,
            t(lang, "Đã xem", "Seen"),
        ),
        "Đã nhận" => (
            pal.accent_soft,
            pal.accent_fg,
            t(lang, "Đã nhận", "Delivered"),
        ),
        "Gửi thất bại" => (
            hexa(0xf05d67, 0.16),
            pal.danger,
            t(lang, "Gửi thất bại", "Failed to send"),
        ),
        "Đang gửi…" => (
            hexa(0xf59e0b, 0.16),
            pal.amber,
            t(lang, "Đang gửi…", "Sending…"),
        ),
        "Đã gửi" => (pal.surface3, pal.text2, t(lang, "Đã gửi", "Sent")),
        other => (pal.surface3, pal.text2, other),
    };

    let render_receipt_group = |prefix: &'static str,
                                kind: IconKind,
                                title: String,
                                empty_msg: &'static str,
                                list: &[api::MsgStatusEntry],
                                cx: &mut App|
     -> AnyElement {
        let mut sec = div().flex().flex_col().gap(px(8.0)).child(
            div()
                .flex()
                .items_center()
                .gap(px(6.0))
                .child(icon(kind, 14.0, pal.muted))
                .child(
                    div()
                        .text_size(px(12.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(pal.text2)
                        .child(title),
                ),
        );

        if list.is_empty() {
            sec = sec.child(
                div()
                    .text_size(px(12.0))
                    .text_color(pal.muted)
                    .child(empty_msg),
            );
        } else {
            let mut grid = div().flex().flex_wrap().gap(px(6.0));
            for (i, u) in list.iter().enumerate() {
                let st_u = store.clone();
                let person = api::GroupMember {
                    uid: u.uid.clone(),
                    global: String::new(),
                    name: u.name.clone(),
                    avatar: u.avatar.clone(),
                    admin: false,
                };
                grid = grid.child(
                    div()
                        .id(SharedString::from(format!("md-{prefix}-{i}")))
                        .px(px(8.0))
                        .py(px(5.0))
                        .rounded(px(9.0))
                        .bg(pal.surface2)
                        .border_1()
                        .border_color(pal.border)
                        .flex()
                        .items_center()
                        .gap(px(7.0))
                        .cursor_pointer()
                        .hover(move |s| s.bg(pal.surface3))
                        .on_click(move |_, _, cx| {
                            cx.stop_propagation();
                            st_u.update(cx, |s, cx| {
                                s.msg_detail = None;
                                s.person_card = Some(person.clone());
                                cx.notify();
                            });
                        })
                        .child(render_avatar(store, &u.avatar, &u.name, 24.0, false, pal, cx))
                        .child(
                            div()
                                .text_size(px(12.5))
                                .text_color(pal.text)
                                .max_w(px(140.0))
                                .truncate()
                                .child(u.name.clone()),
                        ),
                );
            }
            sec = sec.child(grid);
        }
        sec.into_any_element()
    };

    let mut body = div()
        .id("md-body-scroll")
        .max_h(px(460.0))
        .overflow_y_scroll()
        .p(px(16.0))
        .flex()
        .flex_col()
        .gap(px(14.0))
        .child(
            // Preview tin nhắn
            div()
                .p(px(12.0))
                .rounded(px(12.0))
                .bg(pal.surface2)
                .border_1()
                .border_color(pal.border)
                .flex()
                .flex_col()
                .gap(px(8.0))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(9.0))
                        .child(render_avatar(
                            store,
                            &sender_avatar,
                            &sender_name,
                            32.0,
                            false,
                            pal,
                            cx,
                        ))
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.0))
                                .flex()
                                .flex_col()
                                .child(
                                    div()
                                        .text_size(px(13.0))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(pal.text)
                                        .truncate()
                                        .child(sender_name),
                                )
                                .child(
                                    div()
                                        .text_size(px(11.0))
                                        .text_color(pal.muted)
                                        .child(sent_at),
                                ),
                        )
                        .child(
                            div()
                                .px(px(8.0))
                                .py(px(3.0))
                                .rounded_full()
                                .bg(badge_bg)
                                .text_size(px(11.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(badge_fg)
                                .child(overall_label.to_string()),
                        ),
                )
                .child(
                    div()
                        .text_size(px(13.0))
                        .text_color(pal.text2)
                        .child(preview),
                ),
        );

    if det.loading {
        body = body.child(
            div()
                .flex()
                .items_center()
                .gap(px(8.0))
                .text_size(px(12.0))
                .text_color(pal.muted)
                .child(icon(IconKind::Sync, 14.0, pal.accent_fg))
                .child(t(lang, "Đang cập nhật trạng thái…", "Updating status…")),
        );
    } else if det.error.is_some() {
        body = body.child(
            div()
                .px(px(10.0))
                .py(px(7.0))
                .rounded(px(8.0))
                .bg(hexa(0xf59e0b, 0.14))
                .text_size(px(12.0))
                .text_color(pal.amber)
                .child(t(
                    lang,
                    "Chưa thể cập nhật trạng thái lúc này",
                    "Unable to update status right now",
                )),
        );
    }

    if (m.mine || is_group) && !is_cloud {
        body = body
            .child(render_receipt_group(
                "seen",
                IconKind::CheckDouble,
                format!("{} ({})", t(lang, "Đã xem", "Seen"), report.seen.len()),
                t(
                    lang,
                    "Chưa có ai xem tin nhắn này",
                    "No one has seen this message yet",
                ),
                &report.seen,
                cx,
            ))
            .child(render_receipt_group(
                "deliv",
                IconKind::Check,
                format!(
                    "{} ({})",
                    t(lang, "Đã nhận", "Delivered"),
                    report.delivered.len()
                ),
                t(
                    lang,
                    "Không có người nhận đang chờ xem",
                    "No recipients waiting to view",
                ),
                &report.delivered,
                cx,
            ));

        if is_group && !report.unseen.is_empty() {
            body = body.child(render_receipt_group(
                "unseen",
                IconKind::Clock,
                format!(
                    "{} ({})",
                    t(lang, "Chưa xem", "Not seen"),
                    report.unseen.len()
                ),
                "",
                &report.unseen,
                cx,
            ));
        }
    } else if is_cloud {
        body = body.child(
            div()
                .text_size(px(12.5))
                .text_color(pal.muted)
                .child(t(
                    lang,
                    "Cloud của tôi — tin nhắn đồng bộ riêng trên các thiết bị của bạn.",
                    "My Cloud — messages synced privately across your devices.",
                )),
        );
    }

    let st_bg = store.clone();
    let st_hd = store.clone();
    let card = div()
        .w(px(460.0))
        .max_w(px(460.0))
        .rounded(px(14.0))
        .bg(pal.glass)
        .border_1()
        .border_color(pal.border_strong)
        .shadow_lg()
        .flex()
        .flex_col()
        .overflow_hidden()
        .child(modal_header(
            t(lang, "Thông tin tin nhắn", "Message details"),
            pal,
            move |_, cx| {
                st_hd.update(cx, |s, cx| {
                    s.msg_detail = None;
                    cx.notify();
                });
            },
        ))
        .child(body);

    Some(modal_backdrop(
        "msg-detail-backdrop",
        pal,
        move |_, cx| {
            st_bg.update(cx, |s, cx| {
                s.msg_detail = None;
                cx.notify();
            });
        },
        card,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn album_menu_keeps_save_all_and_offers_the_selected_original_photo() {
        let msg = api::Message {
            attachment: Some(api::Attachment {
                kind: "image".into(),
                url: "https://example.com/thumb.jpg".into(),
                href: "https://example.com/second.jpg".into(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let media = media_menu_of(&msg).unwrap();
        assert_eq!(media.url, "https://example.com/second.jpg");
        let mut ctx = MenuCtx { media: Some(media), ..Default::default() };
        assert!(menu_items(&ctx).contains(&SAVE_PHOTO_AS));
        assert!(!menu_items(&ctx).contains(&"save"));
        ctx.album = true;
        assert!(menu_items(&ctx).windows(2).any(|pair| pair == [SAVE_PHOTO_AS, "save"]));
    }

    #[test]
    fn media_menu_replaces_download_with_open_folder_when_saved() {
        let msg = api::Message {
            attachment: Some(api::Attachment {
                kind: "image".into(),
                url: "https://example.com/thumb.jpg".into(),
                href: "https://example.com/original.jpg".into(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let media = media_menu_of(&msg).unwrap();

        // Ảnh đơn chưa lưu: chỉ Save-As, chưa có Mở thư mục.
        let ctx = MenuCtx {
            media: Some(media.clone()),
            ..Default::default()
        };
        let items = menu_items(&ctx);
        assert!(items.contains(&SAVE_PHOTO_AS));
        assert!(!items.contains(&"openfolder"));
        assert!(!items.contains(&"save"));

        // Ảnh đơn đã lưu: chỉ Mở thư mục, bỏ Save-As.
        let ctx = MenuCtx {
            media: Some(media.clone()),
            has_saved_media: true,
            ..Default::default()
        };
        let items = menu_items(&ctx);
        assert!(items.contains(&"openfolder"));
        assert!(!items.contains(&SAVE_PHOTO_AS));

        // Album đã lưu hết: "Lưu tất cả" đổi thành Mở thư mục, vẫn giữ Save-As ảnh click.
        let ctx = MenuCtx {
            media: Some(media),
            has_saved_media: true,
            album: true,
            album_all_saved: true,
            ..Default::default()
        };
        let items = menu_items(&ctx);
        assert!(items.contains(&"openfolder"));
        assert!(!items.contains(&"save"));
        assert!(items.contains(&SAVE_PHOTO_AS));
    }

    #[test]
    fn quick_bar_expanded_h_accounts_for_all_rows() {
        let h8 = quick_bar_expanded_h(8);
        let h1 = quick_bar_expanded_h(1);
        assert!(h8 > 320.0);
        assert!(h8 > h1);
    }

    #[test]
    fn submenu_clamp_flips_left_near_right_edge() {
        let (sx, sy, flip) = clamp_submenu_pos(960.0, 420.0, MENU_W, 6, SUB_W, 228.0, 1200.0, 700.0);
        assert!(flip);
        assert!((sx as f64) + SUB_W <= 960.0 + 0.01);
        assert!((sy as f64) + 228.0 <= 700.0 - EDGE + 0.01);
    }

    #[test]
    fn menu_1v1_and_oa_and_system_items() {
        let ctx = MenuCtx {
            mine: true,
            has_ids: true,
            ..Default::default()
        };
        let items = menu_items(&ctx);
        for req in ["copy", "forward", "select", "detail", "more", "hidemsg"] {
            assert!(items.contains(&req), "missing {req}");
        }
        assert_eq!(items.last().copied(), Some("hidemsg"));
        assert!(!items.contains(&"delete"), "delete moved to more submenu");
        // Menu chính gọn: open/copylink/pin/star/viewreact chuyển vào submenu "Tuỳ chọn khác".
        for moved in ["open", "copylink", "pin", "star", "viewreact"] {
            assert!(!items.contains(&moved), "{moved} should move to more submenu");
        }
        for dedup in ["reply", "react"] {
            assert!(!items.contains(&dedup), "should not duplicate {dedup}");
        }
        let more = more_items(&ctx);
        assert!(more.contains(&"pin"));
        assert!(more.contains(&"star"));
        assert!(more.contains(&"remind"));
        assert!(more.contains(&"trashmsg"));
        assert!(more.contains(&"delete"));
        assert!(more.contains(&"recall"));
        assert!(!more.contains(&"hidemsg"));

        let oa_ctx = MenuCtx {
            mine: true,
            oa: true,
            has_ids: true,
            ..Default::default()
        };
        assert!(!menu_items(&oa_ctx).contains(&"pin"));
        assert!(!more_items(&oa_ctx).contains(&"pin"));
        assert!(!menu_items(&oa_ctx).contains(&"forward"));
        assert!(menu_items(&oa_ctx).contains(&"hidemsg"));
        assert!(more_items(&oa_ctx).contains(&"delete"));
        assert!(!more_items(&oa_ctx).contains(&"recall"));

        let sys_ctx = MenuCtx {
            system: true,
            has_ids: true,
            ..Default::default()
        };
        assert_eq!(menu_items(&sys_ctx), vec!["copy", "detail", "delete"]);

        // Tin nhắn đang chờ gửi (`pending = true`) không hiển thị "Ẩn tin nhắn" / "Xóa" / "Thu hồi".
        let pending_ctx = MenuCtx {
            mine: true,
            pending: true,
            has_ids: false,
            ..Default::default()
        };
        assert!(!menu_items(&pending_ctx).contains(&"hidemsg"));
        assert!(!more_items(&pending_ctx).contains(&"delete"));
        assert!(!more_items(&pending_ctx).contains(&"recall"));
    }
}
