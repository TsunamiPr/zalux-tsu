//! Lớp UI cảm xúc thuần GPUI cho bong bóng tin nhắn:
//! - Bảng vị trí sprite Zalo (`QUICK_REACTIONS`, `REACTION_SPRITE_POS`, `prime_reaction_positions`,
//!   `reaction_sprite_pos`) + render glyph sắc nét off-thread qua `common::request_emoji_for_store`
//!   (fallback Unicode).
//! - `render_reaction_pills`: pill tổng hợp reaction bấm mở modal chi tiết (`react_detail`) +
//!   nút thả nhanh góc tin nhắn (click trái spam cảm xúc mặc định, chuột phải mở popup picker `react_for`).
//! - `render_heart_bursts`: huy hiệu cảm xúc nổi khi người dùng spam reaction trên tin nhắn.
//! - `picker_placement`: hàm tính vị trí neo popover thuần (có unit test).

use std::collections::HashMap;
use std::sync::{OnceLock, RwLock};
use std::time::Duration;

use gpui::prelude::*;
use crate::ui::zoom::{logical, px};
use gpui::{
    Animation, AnimationExt as _, AnyElement, App, BoxShadow, Context, ElementId, Entity,
    FontWeight, Hsla, ImageSource, MouseButton, ObjectFit, Render, SharedString, Window, div, img,
    point,
};

use crate::api;
use crate::app::{AppStore, chat_actions, media_cache};
use crate::i18n::{Lang, t};
use crate::reaction::{
    can_send_reaction, my_reaction, norm_icon, reaction_people, reaction_preview, reaction_total,
};
use crate::ui::theme::{Palette, hex, hexa};

// ---------------------------------------------------------------------------
// Hằng số thời lượng & kích thước popover reaction
// ---------------------------------------------------------------------------

#[allow(dead_code)]
pub const PILL_POP_MS: u64 = 220;
#[allow(dead_code)]
pub const LIKE_PULSE_MS: u64 = 220;
#[allow(dead_code)]
pub const PICKER_ANIM_MS: u64 = 140;

pub const PICKER_W: f64 = 250.0;
pub const PICKER_H: f64 = 46.0;
pub const PICKER_EDGE: f64 = 8.0;
pub const PICKER_GAP: f64 = 8.0;

/// 6 cảm xúc nhanh chuẩn Zalo: mã thô gửi backend + nhãn hiển thị.
pub const QUICK_REACTIONS: &[(&str, &str)] = &[
    ("/-heart", "Thả tim"),
    ("/-strong", "Thả like"),
    (":>", "Haha"),
    (":o", "Wow"),
    (":-(( ", "Buồn"),
    (":-h", "Phẫn nộ"),
];

/// Vị trí sprite mặc định (51 cột × 41 hàng) cho 6 icon reaction Zalo.
pub const REACTION_SPRITE_POS: &[(&str, &str)] = &[
    ("/-heart", "84% 72.5%"),
    ("/-strong", "84% 82.5%"),
    (":>", "82% 7.5%"),
    (":o", "84% 20%"),
    (":-(( ", "84% 2.5%"),
    (":-h", "84% 5%"),
];

fn pos_registry() -> &'static RwLock<HashMap<String, String>> {
    static REGISTRY: OnceLock<RwLock<HashMap<String, String>>> = OnceLock::new();
    REGISTRY.get_or_init(|| {
        let mut map = HashMap::new();
        for (code, pos) in REACTION_SPRITE_POS {
            map.insert(norm_icon(code).to_string(), (*pos).to_string());
        }
        RwLock::new(map)
    })
}

/// Nạp (các) mã cảm xúc từ emoji map runtime (`api::emoji_pack()`).
pub fn prime_reaction_positions(entries: &[api::EmojiEntry]) {
    let Ok(mut map) = pos_registry().write() else {
        return;
    };
    for e in entries {
        let c = norm_icon(&e.code);
        if c.is_empty()
            || e.pos.is_empty()
            || !QUICK_REACTIONS.iter().any(|(q, _)| norm_icon(q) == c)
        {
            continue;
        }
        map.insert(c.to_string(), e.pos.trim().to_string());
    }
}

/// Vị trí sprite hiện hành cho mã cảm xúc (`None` → fallback Unicode).
pub fn reaction_sprite_pos(code: &str) -> Option<String> {
    let c = norm_icon(code);
    if c.is_empty() {
        return None;
    }
    pos_registry().read().ok()?.get(c).cloned()
}

/// Tra vị trí CSS phần trăm sprite Zalo cho bất kỳ mã cảm xúc nào
/// (ưu tiên 6 mã chuẩn trong `pos_registry`, sau đó `api::emoji_pos` cho 36+ mã mở rộng).
fn resolve_reaction_sprite_pos(norm: &str) -> Option<String> {
    reaction_sprite_pos(norm).or_else(|| api::emoji_pos(norm))
}

fn render_fallback_unicode_glyph(norm: &str, size_px: f32) -> AnyElement {
    let uni = api::reaction_emoji(norm);
    let glyph = if uni.is_empty() { "❤️" } else { uni };
    div()
        .size(px(size_px))
        .flex()
        .items_center()
        .justify_center()
        .flex_shrink_0()
        .text_size(px((size_px * 0.84).clamp(11.0, 22.0)))
        .line_height(px(size_px))
        .child(glyph.to_string())
        .into_any_element()
}

/// Dựng 1 biểu tượng cảm xúc bất đồng bộ off-thread qua `common::request_emoji_for_store`
/// (tự động redraw khi sprite 64×64 Zalo giải mã xong, fallback Unicode trong lúc chờ).
pub fn render_reaction_glyph_for_store(
    store: &Entity<AppStore>,
    code: &str,
    size_px: f32,
    cx: &mut App,
) -> AnyElement {
    let norm = norm_icon(code);
    if let Some(pos) = resolve_reaction_sprite_pos(norm) {
        if let Some(cell) = crate::ui::common::request_emoji_for_store(store, &pos, cx) {
            return div()
                .size(px(size_px))
                .flex()
                .items_center()
                .justify_center()
                .flex_shrink_0()
                .child(
                    img(ImageSource::Render(cell))
                        .size(px(size_px))
                        .object_fit(ObjectFit::Contain),
                )
                .into_any_element();
        }
        // Đã có vị trí sprite Zalo: giữ khung chờ nhẹ (không nháy sang font emoji hệ thống).
        return div()
            .size(px(size_px))
            .rounded_full()
            .bg(crate::ui::theme::hexa(0x94a3b8, 0.14))
            .flex_shrink_0()
            .into_any_element();
    }
    render_fallback_unicode_glyph(norm, size_px)
}

/// Dựng 1 biểu tượng cảm xúc không chặn UI (chỉ đọc RAM cache `get_cached_emoji_cell`, fallback Unicode).
#[allow(dead_code)]
pub fn render_reaction_glyph(code: &str, size_px: f32) -> AnyElement {
    let norm = norm_icon(code);
    if let Some(pos) = resolve_reaction_sprite_pos(norm) {
        if let Some(cell) = media_cache::get_cached_emoji_cell(&pos) {
            return div()
                .size(px(size_px))
                .flex()
                .items_center()
                .justify_center()
                .flex_shrink_0()
                .child(
                    img(ImageSource::Render(cell))
                        .size(px(size_px))
                        .object_fit(ObjectFit::Contain),
                )
                .into_any_element();
        }
    }
    render_fallback_unicode_glyph(norm, size_px)
}

// ---------------------------------------------------------------------------
// Placement thuần (neo + clamp + lật) cho popup reaction
// ---------------------------------------------------------------------------

#[cfg_attr(not(test), allow(dead_code))]
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Placement {
    pub x: f64,
    pub y: f64,
    pub flipped_up: bool,
}

#[cfg_attr(not(test), allow(dead_code))]
pub fn picker_placement(anchor: (f64, f64, f64, f64), vw: f64, vh: f64, mine: bool) -> Placement {
    let (ax, ay, aw, ah) = anchor;
    let w = PICKER_W.min((vw - 2.0 * PICKER_EDGE).max(1.0));
    let raw_x = if mine { ax + aw - w } else { ax };
    let x = raw_x.clamp(PICKER_EDGE, (vw - w - PICKER_EDGE).max(PICKER_EDGE));
    let below = ay + ah + PICKER_GAP;
    let fits_below = below + PICKER_H <= vh - PICKER_EDGE;
    let (y, flipped_up) = if fits_below {
        (below, false)
    } else {
        let above = ay - PICKER_H - PICKER_GAP;
        (
            above.clamp(PICKER_EDGE, (vh - PICKER_H - PICKER_EDGE).max(PICKER_EDGE)),
            true,
        )
    };
    Placement { x, y, flipped_up }
}

// ---------------------------------------------------------------------------
// Pill cảm xúc + nút thả nhanh góc bong bóng
// ---------------------------------------------------------------------------

/// Dựng danh sách dòng hiển thị khi hover vào pill cảm xúc:
/// - Nếu người dùng đã thả: `"Bạn"` ở dòng đầu + tối đa 4 người khác.
/// - Nếu người dùng chưa thả: tối đa 5 người.
/// - Nếu còn người ngoài giới hạn: thêm dòng cuối `"và N người khác"`.
pub fn format_reaction_hover_lines(
    other_names: &[String],
    has_self: bool,
    lang: Lang,
) -> Vec<String> {
    let mut lines = Vec::new();
    let max_others = if has_self {
        lines.push(t(lang, "Bạn", "You").to_string());
        4usize
    } else {
        5usize
    };
    for name in other_names.iter().take(max_others) {
        lines.push(name.clone());
    }
    if other_names.len() > max_others {
        let rem = other_names.len() - max_others;
        let more = if lang.is_en() {
            if rem == 1 {
                "and 1 other".to_string()
            } else {
                format!("and {rem} others")
            }
        } else {
            format!("và {rem} người khác")
        };
        lines.push(more);
    }
    lines
}

/// Dựng hàng pill cảm xúc tổng hợp (click mở `react_detail`, hover hiện nhanh danh sách người thả,
/// có hiệu ứng pop 220ms) kèm nút thả nhanh góc dưới-phải bong bóng (click trái spam cảm xúc mặc định,
/// chuột phải mở picker `react_for`).
/// Khi tin nhắn chưa có reaction (`total == 0`), chỉ hiển thị nút thả nhanh khi `is_hovered == true`
/// để `bubbles.rs` có thể bọc `gpui::deferred` vẽ đè sắc nét lên trên bong bóng phía dưới.
pub fn render_reaction_pills(
    store: &Entity<AppStore>,
    msg_idx: usize,
    msg: &api::Message,
    is_hovered: bool,
    pal: Palette,
    cx: &mut App,
) -> Option<(AnyElement, bool)> {
    let can_react = can_send_reaction(msg);
    let total = reaction_total(msg);
    if total == 0 && (!can_react || !is_hovered) {
        return None;
    }

    let (quick_code, has_my_react) = {
        let s = store.read(cx);
        let qc = if s.quick_react_code.trim().is_empty() {
            "/-heart".to_string()
        } else {
            s.quick_react_code.clone()
        };
        let mine_rx = my_reaction(&s.messages, msg_idx, &s.my_uid).is_some();
        (qc, mine_rx)
    };

    let previews = reaction_preview(msg, 3);
    let mut row = div().flex().items_center().gap(px(4.0));

    if total > 0 {
        let st_detail = store.clone();
        let st_tip = store.clone();
        let msg_for_tip = msg.clone();
        let pill_bg = if pal.is_dark { pal.surface2 } else { hex(0xffffff) };
        let pill_hover = pal.surface3;
        let pill_border = if has_my_react {
            pal.accent2
        } else {
            pal.border_strong
        };
        let pill_key = if !msg.id.is_empty() {
            msg.id.clone()
        } else if !msg.cli_id.is_empty() {
            msg.cli_id.clone()
        } else {
            format!("idx-{msg_idx}")
        };
        let pill_id = ElementId::Name(SharedString::from(format!("rx-pill-{pill_key}")));
        let mut pill = div()
            .id(pill_id)
            .flex()
            .items_center()
            .gap(px(3.0))
            .px(px(7.0))
            .py(px(2.5))
            .rounded_full()
            .bg(pill_bg)
            .border_1()
            .border_color(pill_border)
            .shadow_sm()
            .cursor_pointer()
            .hover(move |s| s.bg(pill_hover))
            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
            .on_click(move |_, _, cx| {
                cx.stop_propagation();
                st_detail.update(cx, |s, cx| {
                    s.close_popovers();
                    s.react_detail = Some(msg_idx);
                    cx.notify();
                });
            })
            .tooltip(move |_window, cx| {
                let (saw_self, lines, has_more_row) = {
                    let s = st_tip.read(cx);
                    let lang = s.lang();
                    let (peer_name, is_group) = s
                        .active_thread()
                        .map(|th| (th.name.clone(), th.group))
                        .unwrap_or_default();
                    let extra_map = crate::ui::menu::snapshot_react_profiles();
                    let people = reaction_people(&msg_for_tip, &s.my_uid, &peer_name, is_group);
                    let mut saw_self = has_my_react;
                    let mut seen_uids = std::collections::HashSet::new();
                    let mut others = Vec::new();
                    for p in people {
                        if !s.my_uid.is_empty() && p.uid == s.my_uid {
                            saw_self = true;
                            continue;
                        }
                        let dedup_key = if !p.uid.is_empty() {
                            format!("uid:{}", p.uid)
                        } else {
                            format!("name:{}", p.name.trim())
                        };
                        if !seen_uids.insert(dedup_key) {
                            continue;
                        }
                        let (resolved, _) = crate::ui::common::resolve_person_identity(
                            s,
                            &p.uid,
                            &p.name,
                            &extra_map,
                        );
                        let clean = resolved.trim().to_string();
                        let label = if clean.is_empty() {
                            t(lang, "Người dùng", "User").to_string()
                        } else {
                            clean
                        };
                        others.push(label);
                    }
                    let max_others = if saw_self { 4usize } else { 5usize };
                    let has_more = others.len() > max_others;
                    (
                        saw_self,
                        format_reaction_hover_lines(&others, saw_self, lang),
                        has_more,
                    )
                };
                let bg = if pal.is_dark { pal.surface2 } else { hex(0x1e293b) };
                let border = if pal.is_dark {
                    pal.border_strong
                } else {
                    hexa(0xffffff, 0.14)
                };
                let fg_main = if pal.is_dark { pal.text } else { hex(0xf8fafc) };
                let fg_muted = if pal.is_dark { pal.muted } else { hex(0xcbd5e1) };
                cx.new(|_| ReactionHoverTooltip {
                    lines,
                    has_self: saw_self,
                    has_more_row,
                    bg,
                    border,
                    fg_main,
                    fg_muted,
                })
                .into()
            });

        for code in previews {
            pill = pill.child(render_reaction_glyph_for_store(store, &code, 14.0, cx));
        }
        pill = pill.child(
            div()
                .text_size(px(11.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(if has_my_react {
                    pal.accent_fg
                } else {
                    pal.text2
                })
                .child(total.to_string()),
        );
        // Hiệu ứng pop 220ms mỗi khi tổng số reaction thay đổi (khớp `PILL_POP_MS = 220` trên `main`).
        let anim_pill = pill.with_animation(
            ElementId::Name(SharedString::from(format!("rx-pop-{pill_key}-{total}"))),
            Animation::new(Duration::from_millis(PILL_POP_MS)).with_easing(gpui::ease_out_quint()),
            |el, delta| {
                let lift = (1.0 - delta) * 4.0;
                el.mb(px(lift))
            },
        );
        row = row.child(anim_pill);
    }

    if can_react {
        let st_quick = store.clone();
        let st_ctx = store.clone();
        let btn_id = ElementId::Name(SharedString::from(format!("rx-quick-{msg_idx}")));
        let btn_bg = if has_my_react {
            pal.accent_soft
        } else if pal.is_dark {
            pal.surface2
        } else {
            hex(0xffffff)
        };
        let btn_hover = pal.surface3;
        let btn_border = if has_my_react {
            pal.accent2
        } else {
            pal.border_strong
        };

        let quick_btn = div()
            .id(btn_id)
            .size(px(23.0))
            .rounded_full()
            .bg(btn_bg)
            .border_1()
            .border_color(btn_border)
            .shadow_sm()
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .hover(move |s| s.bg(btn_hover))
            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
            .on_click(move |_, _, cx| {
                cx.stop_propagation();
                chat_actions::spam_quick_reaction(st_quick.clone(), msg_idx, cx);
            })
            .on_mouse_down(MouseButton::Right, move |ev, _, cx| {
                cx.stop_propagation();
                let x = logical(ev.position.x) as f64;
                let y = logical(ev.position.y) as f64;
                st_ctx.update(cx, |s, cx| {
                    s.close_popovers();
                    s.react_at = (x, y);
                    s.react_for = Some(msg_idx);
                    s.react_more_open = false;
                    cx.notify();
                });
            })
            .child(render_reaction_glyph_for_store(store, &quick_code, 13.5, cx));

        row = row.child(quick_btn);
    }

    Some((row.into_any_element(), total > 0))
}

// ---------------------------------------------------------------------------
// Hiệu ứng cảm xúc bay lên khi spam reaction trên tin nhắn (GPUI 120Hz Animation)
// ---------------------------------------------------------------------------

/// Bộ băm nhanh splitmix64 sinh thông số quỹ đạo ngẫu nhiên ổn định theo `seq` của từng hạt.
#[inline]
fn burst_hash(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

#[inline]
fn burst_unit(seq: u64, salt: u64) -> f32 {
    let h = burst_hash(seq.wrapping_mul(31).wrapping_add(salt));
    ((h & 0xffff) as f32) / 65535.0
}

/// Hiển thị chùm cảm xúc bay lên nhiều hạt với quỹ đạo uốn lượn/vòng cung ngẫu nhiên,
/// kích cỡ & tốc độ thay đổi theo từng hạt (mạnh hơn khi bấm nhanh / spam).
pub fn render_heart_bursts(
    store: &Entity<AppStore>,
    msg: &api::Message,
    _pal: Palette,
    cx: &mut App,
) -> Option<AnyElement> {
    let bursts: Vec<(u64, String)> = {
        let s = store.read(cx);
        if s.heart_bursts.is_empty() {
            return None;
        }
        s.heart_bursts
            .iter()
            .filter(|(_, key, _)| {
                (!msg.id.is_empty() && key == &msg.id)
                    || (!msg.cli_id.is_empty() && key == &msg.cli_id)
            })
            .map(|(seq, _, icon)| (*seq, icon.clone()))
            .collect()
    };

    if bursts.is_empty() {
        return None;
    }

    let mut stage = div()
        .absolute()
        .right(px(-14.0))
        .bottom(px(6.0))
        .w(px(140.0))
        .h(px(136.0));

    for (seq, code) in bursts.into_iter().take(18) {
        let u_size = burst_unit(seq, 1);
        let u_dur = burst_unit(seq, 2);
        let u_x0 = burst_unit(seq, 3);
        let u_drift = burst_unit(seq, 4);
        let u_amp = burst_unit(seq, 5);
        let u_height = burst_unit(seq, 6);
        let u_phase = burst_unit(seq, 7);
        let shape = burst_hash(seq ^ 0x55aa) % 4;

        let glyph_sz = (15.0 + u_size * 11.0).round(); // 15..26px
        let dur_ms = (660.0 + u_dur * 500.0) as u64; // 660..1160ms
        let start_x = 18.0 + u_x0 * 44.0; // 18..62px
        let drift_x = (u_drift - 0.5) * 68.0; // -34..+34px tản quạt trái/phải
        let sway_amp = 6.0 + u_amp * 14.0; // biên độ lắc 6..20px
        let max_y = 66.0 + u_height * 54.0; // bay cao 66..120px
        let phase = u_phase * std::f32::consts::TAU;

        let glyph = render_reaction_glyph_for_store(store, &code, glyph_sz, cx);
        let animated = div()
            .absolute()
            .child(glyph)
            .with_animation(
                ElementId::Name(SharedString::from(format!("rx-burst-anim-{seq}"))),
                Animation::new(Duration::from_millis(dur_ms)).with_easing(gpui::ease_out_quint()),
                move |el, delta| {
                    let y = match shape {
                        1 => (delta.powf(0.82)) * max_y,
                        2 => delta * max_y * 1.06,
                        _ => delta * max_y,
                    };
                    let dx = match shape {
                        // 0: Sóng hình sin mềm mại + tản quạt
                        0 => drift_x * delta + (delta * std::f32::consts::TAU + phase).sin() * sway_amp,
                        // 1: Vòng cung pháo hoa bung nhanh rồi mở rộng
                        1 => drift_x * delta.sqrt() + (delta * std::f32::consts::PI).sin() * sway_amp * 0.85,
                        // 2: Xoắn ốc nhanh thu dần biên độ
                        2 => {
                            drift_x * delta * 0.7
                                + (delta * std::f32::consts::TAU * 1.65 + phase).sin()
                                    * sway_amp
                                    * (1.0 - delta * 0.35)
                        }
                        // 3: Lượn chéo + rung nhẹ cuối hành trình
                        _ => drift_x * delta * 1.15 + (delta * std::f32::consts::TAU * 0.85 + phase).cos() * sway_amp * 0.65,
                    };
                    let x_right = (start_x + dx).clamp(0.0, 114.0);
                    let opacity = if delta < 0.16 {
                        (delta / 0.16).clamp(0.15, 1.0)
                    } else if delta < 0.62 {
                        1.0
                    } else {
                        (1.0 - (delta - 0.62) / 0.38).clamp(0.0, 1.0)
                    };
                    el.right(px(x_right)).bottom(px(y)).opacity(opacity)
                },
            );
        stage = stage.child(animated);
    }

    Some(stage.into_any_element())
}

struct ReactionHoverTooltip {
    lines: Vec<String>,
    has_self: bool,
    has_more_row: bool,
    bg: Hsla,
    border: Hsla,
    fg_main: Hsla,
    fg_muted: Hsla,
}

impl Render for ReactionHoverTooltip {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let total_lines = self.lines.len();
        let mut box_el = div()
            .px(px(10.0))
            .py(px(7.0))
            .rounded(px(9.0))
            .bg(self.bg)
            .border_1()
            .border_color(self.border)
            .shadow(vec![BoxShadow {
                color: hexa(0x000000, 0.28),
                offset: point(px(0.0), px(4.0)),
                blur_radius: px(12.0),
                spread_radius: px(0.0),
                inset: false,
            }])
            .flex()
            .flex_col()
            .gap(px(2.0))
            .max_w(px(240.0));

        for (idx, line) in self.lines.iter().enumerate() {
            let is_self_row = self.has_self && idx == 0;
            let is_more_row = self.has_more_row && total_lines > 1 && idx + 1 == total_lines;
            let mut row = div()
                .text_size(px(12.0))
                .line_height(px(16.0))
                .truncate()
                .text_color(if is_more_row { self.fg_muted } else { self.fg_main });
            if is_self_row {
                row = row.font_weight(FontWeight::SEMIBOLD);
            }
            box_el = box_el.child(row.child(line.clone()));
        }
        box_el
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mo_duoi_can_trai_cho_tin_den() {
        let p = picker_placement((100.0, 300.0, 120.0, 40.0), 1200.0, 800.0, false);
        assert_eq!((p.x, p.y.round() as i32), (100.0, 348));
        assert!(!p.flipped_up);
    }

    #[test]
    fn tin_minh_can_phai_popover() {
        let p = picker_placement((1000.0, 300.0, 120.0, 40.0), 1200.0, 800.0, true);
        assert_eq!(p.x, 1000.0 + 120.0 - PICKER_W);
        assert!(!p.flipped_up);
    }

    #[test]
    fn clamp_le_trai_va_phai() {
        let p = picker_placement((-40.0, 300.0, 60.0, 40.0), 1200.0, 800.0, false);
        assert_eq!(p.x, PICKER_EDGE);
        let p = picker_placement((1180.0, 300.0, 40.0, 40.0), 1200.0, 800.0, true);
        assert_eq!(p.x, (1200.0 - PICKER_W - PICKER_EDGE).max(PICKER_EDGE));
    }

    #[test]
    fn flip_len_tren_khi_thieu_cho_duoi() {
        let p = picker_placement((100.0, 770.0, 120.0, 40.0), 1200.0, 800.0, false);
        assert!(p.flipped_up);
        assert_eq!(
            p.y.round() as i32,
            (770.0 - PICKER_H - PICKER_GAP).round() as i32
        );
    }

    #[test]
    fn registry_luu_vit_tri_chuan_hoa_va_loc_ma() {
        let e = |code: &str, pos: &str| api::EmojiEntry {
            code: code.to_string(),
            pos: pos.to_string(),
            index: 0,
        };
        prime_reaction_positions(&[
            e(" :-(( ", "10% 20%"),
            e("/-heart", "30% 40%"),
            e(":party:", "99% 99%"),
            e(":o", ""),
        ]);
        assert_eq!(reaction_sprite_pos(":-((").as_deref(), Some("10% 20%"));
        assert_eq!(reaction_sprite_pos("/-heart").as_deref(), Some("30% 40%"));
        assert_eq!(reaction_sprite_pos(":party:"), None);
        assert_eq!(reaction_sprite_pos(""), None);
    }

    #[test]
    fn hover_lines_self_plus_more_than_four_others() {
        let others: Vec<String> = (1..=6).map(|i| format!("Bạn {i}")).collect();
        let lines = format_reaction_hover_lines(&others, true, Lang::Vi);
        assert_eq!(
            lines,
            vec![
                "Bạn",
                "Bạn 1",
                "Bạn 2",
                "Bạn 3",
                "Bạn 4",
                "và 2 người khác",
            ]
        );
    }

    #[test]
    fn hover_lines_self_plus_exact_four_others() {
        let others: Vec<String> = (1..=4).map(|i| format!("Người {i}")).collect();
        let lines = format_reaction_hover_lines(&others, true, Lang::Vi);
        assert_eq!(
            lines,
            vec!["Bạn", "Người 1", "Người 2", "Người 3", "Người 4"]
        );
    }

    #[test]
    fn hover_lines_no_self_caps_at_five_and_formats_en() {
        let others: Vec<String> = (1..=7).map(|i| format!("User {i}")).collect();
        let lines_vi = format_reaction_hover_lines(&others, false, Lang::Vi);
        assert_eq!(
            lines_vi,
            vec![
                "User 1",
                "User 2",
                "User 3",
                "User 4",
                "User 5",
                "và 2 người khác",
            ]
        );
        let lines_en = format_reaction_hover_lines(&others[..6], false, Lang::En);
        assert_eq!(
            lines_en,
            vec![
                "User 1",
                "User 2",
                "User 3",
                "User 4",
                "User 5",
                "and 1 other",
            ]
        );
        let lines_en_plural = format_reaction_hover_lines(&others, false, Lang::En);
        assert_eq!(lines_en_plural.last().map(String::as_str), Some("and 2 others"));
    }
}
