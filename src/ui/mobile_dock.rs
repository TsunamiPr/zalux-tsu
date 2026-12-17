//! Thanh điều hướng viên nang nổi (Floating Morphing Capsule Dock) cho chế độ cửa sổ hẹp (< 900px).
//!
//! Tuân thủ đúng thông số thiết kế đã chốt:
//! `bottom=12px, marginX=16px, padX=10px, height=54px, archH=5.5px, archW=40px, flat=2.6,
//!  icon=23px, badgeX=+12.5px, badgeY=4.5px, glow=32%`
//!
//! Toàn bộ vật lý lò xo trượt pill + vòm notch + phản lực đẩy mép trái/phải chạy mượt trên
//! `window.request_animation_frame` và tự dừng về 0% CPU ngay khi ổn định.

use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use gpui::prelude::*;
use gpui::{
    Animation, AnimationExt as _, AnyElement, App, BoxShadow, Context, Entity, FontFeatures,
    FontWeight, Hsla, MouseButton, Path, PathBuilder, Point, Pixels, Render, SharedString,
    Subscription, Window, canvas, deferred, div, ease_out_quint, linear_color_stop,
    linear_gradient, point,
};
use gpui_component::tooltip::Tooltip;

use crate::api;
use crate::app::{AppEvent, AppStore, chat_actions, social_actions};
use crate::i18n::t;
use crate::ui::common::render_avatar;
use crate::ui::icons::{IconKind, icon};
use crate::ui::theme::{Palette, hex, hexa, palette};
use crate::ui::zoom::{logical, px};

/// Khoảng cách đáy cửa sổ tới mép dưới capsule.
pub const DOCK_BOTTOM_PX: f32 = 12.0;
/// Khoảng đệm ngang tối thiểu từ 2 mép cửa sổ tới capsule.
pub const DOCK_MARGIN_X_PX: f32 = 16.0;
/// Đệm ngang bên trong capsule tới mép ngoài nút đầu và cuối.
const DOCK_PAD_X_PX: f32 = 10.0;
/// Chiều cao thân capsule (2 đầu bo tròn hoàn toàn `R = 27px`).
const DOCK_HEIGHT_PX: f32 = 54.0;
/// Bề rộng tối đa capsule để khi cửa sổ rộng 600..899px các nút vẫn gọn cân đối.
const DOCK_MAX_WIDTH_PX: f32 = 472.0;
/// Chiều cao cơ bản của vòm notch trên đỉnh capsule.
const ARCH_HEIGHT_PX: f32 = 5.5;
/// Bề rộng chuẩn của vòm notch (sigma = archW * 0.64).
const ARCH_WIDTH_PX: f32 = 40.0;
/// Hệ số phẳng đỉnh super-Gaussian (`exp(-|u|^p)`).
const ARCH_FLAT_EXP: f32 = 2.6;
/// Kích thước icon chuẩn trên dock.
const DOCK_ICON_PX: f32 = 23.0;
/// Bề rộng khung bấm của mỗi nút tab và nút Avatar.
const NAV_BTN_W: f32 = 52.0;
const DIVIDER_W: f32 = 1.0;
const AVATAR_BTN_W: f32 = 50.0;
/// Độ lệch tâm badge tròn so với tâm nút tab (`+12.5px`) và khoảng cách mép trên (`4.5px`).
const BADGE_OFFSET_X: f32 = 12.5;
const BADGE_TOP_Y: f32 = 4.5;
/// Cường độ ánh sáng xanh nhẹ phía dưới vòm notch (`32%`).
const GLOW_STRENGTH: f32 = 0.32;
/// Khoảng đệm trên trong canvas (dành chỗ cho vòm notch + lift khi chuyển tab).
const CANVAS_PAD_TOP: f32 = 14.5;
/// Khoảng thừa ngang 2 bên canvas để phản lực đẩy mép (`pushL`, `pushR`) không bị cắt.
const CANVAS_BLEED_X: f32 = 10.0;

/// Ánh xạ `AppStore.rail_tab` (0=Tin nhắn, 1=Danh bạ, 4=Lịch sử, 2=Thông báo) sang vị trí 0..=3 trên dock.
#[inline]
pub fn rail_tab_to_dock_slot(rail_tab: usize) -> usize {
    match rail_tab {
        0 => 0,
        1 => 1,
        4 => 2,
        2 => 3,
        _ => 0,
    }
}

/// Tính bề rộng capsule theo chiều rộng logical của cửa sổ.
#[inline]
pub fn compute_shell_width(viewport_w: f32) -> f32 {
    (viewport_w - DOCK_MARGIN_X_PX * 2.0).clamp(284.0, DOCK_MAX_WIDTH_PX)
}

/// Tâm ngang (theo toạ độ capsule `0..shell_w`) của 4 nút điều hướng `slot = 0..=3`.
/// Khớp chính xác bố cục flex `justify_between` gồm 4 nút (`52px`) + vách ngăn (`1px`) + Avatar (`50px`).
#[inline]
pub fn slot_center_x(shell_w: f32, slot: usize) -> f32 {
    let fixed_total = NAV_BTN_W * 4.0 + DIVIDER_W + AVATAR_BTN_W;
    let inner_w = (shell_w - DOCK_PAD_X_PX * 2.0).max(fixed_total);
    let gap = ((inner_w - fixed_total) / 5.0).max(0.0);
    let idx = slot.min(3) as f32;
    DOCK_PAD_X_PX + idx * (NAV_BTN_W + gap) + NAV_BTN_W * 0.5
}

#[inline]
fn smoothstep(e0: f32, e1: f32, x: f32) -> f32 {
    let t = ((x - e0) / (e1 - e0).max(0.001)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// Toạ độ Y đường viền trên của capsule tại hoành độ `x` (đã gồm cung tròn 2 đầu và vòm notch super-Gaussian).
pub fn capsule_top_y(
    x: f32,
    x_min: f32,
    x_max: f32,
    top_base: f32,
    cap_h: f32,
    arch_cx: f32,
    arch_h: f32,
) -> f32 {
    let r = cap_h * 0.5;
    let cy = top_base + r;
    let y_pill = if x < x_min + r {
        let dx = (x_min + r) - x;
        cy - (r * r - dx * dx).max(0.0).sqrt()
    } else if x > x_max - r {
        let dx = x - (x_max - r);
        cy - (r * r - dx * dx).max(0.0).sqrt()
    } else {
        top_base
    };
    let sigma = (ARCH_WIDTH_PX * 0.64).max(8.0);
    let u = (x - arch_cx).abs() / sigma;
    let fade = smoothstep(0.0, r * 0.42, x - x_min) * smoothstep(0.0, r * 0.42, x_max - x);
    let bump = if arch_h > 0.0 {
        arch_h * (-u.powf(ARCH_FLAT_EXP)).exp() * fade
    } else {
        0.0
    };
    y_pill - bump
}

/// Dựng tập điểm đường viền kín của capsule (đường cong trên lấy mẫu dày + 2 cung bán nguyệt dưới mượt).
fn sample_capsule_outline(
    x_min: f32,
    x_max: f32,
    top_base: f32,
    cap_h: f32,
    arch_cx: f32,
    arch_h: f32,
) -> Vec<(f32, f32)> {
    let r = cap_h * 0.5;
    let cy = top_base + r;
    let mut pts = Vec::with_capacity(280);

    // 1. Mép trên từ trái sang phải (0.5px ở hai đầu cong, 1.0px ở phần thân thẳng).
    let left_end = x_min + r;
    let right_start = x_max - r;

    let mut x = x_min;
    while x <= left_end {
        pts.push((x, capsule_top_y(x, x_min, x_max, top_base, cap_h, arch_cx, arch_h)));
        x += 0.5;
    }
    x = left_end + 1.0;
    while x < right_start {
        pts.push((x, capsule_top_y(x, x_min, x_max, top_base, cap_h, arch_cx, arch_h)));
        x += 1.0;
    }
    x = right_start;
    while x <= x_max {
        pts.push((x, capsule_top_y(x, x_min, x_max, top_base, cap_h, arch_cx, arch_h)));
        x += 0.5;
    }
    if pts.last().is_none_or(|&(lx, _)| (lx - x_max).abs() > 0.05) {
        pts.push((x_max, cy));
    }

    // 2. Cung bán nguyệt dưới bên phải (góc 0 → PI/2, 16 bước mượt).
    const ARC_STEPS: usize = 16;
    for i in 1..=ARC_STEPS {
        let theta = (i as f32 / ARC_STEPS as f32) * std::f32::consts::FRAC_PI_2;
        pts.push((right_start + r * theta.cos(), cy + r * theta.sin()));
    }

    // 3. Cung bán nguyệt dưới bên trái (góc PI/2 → PI, 16 bước mượt).
    for i in 0..=ARC_STEPS {
        let theta =
            std::f32::consts::FRAC_PI_2 + (i as f32 / ARC_STEPS as f32) * std::f32::consts::FRAC_PI_2;
        pts.push((left_end + r * theta.cos(), cy + r * theta.sin()));
    }

    pts
}

fn build_polygon_path(
    origin: Point<Pixels>,
    ox: f32,
    oy: f32,
    pts: &[(f32, f32)],
    stroke_w: Option<f32>,
) -> Option<Path> {
    let &(x0, y0) = pts.first()?;
    let mut pb = match stroke_w {
        Some(w) => PathBuilder::stroke(px(w)),
        None => PathBuilder::fill(),
    };
    pb.move_to(point(origin.x + px(ox + x0), origin.y + px(oy + y0)));
    for &(x, y) in &pts[1..] {
        pb.line_to(point(origin.x + px(ox + x), origin.y + px(oy + y)));
    }
    pb.close();
    pb.build().ok()
}

/// Vẽ một tầng ánh sáng thấu kính ôm khít bên trong đường cong đỉnh capsule (không bao giờ tràn viền).
#[allow(clippy::too_many_arguments)]
fn build_clipped_glow_lens(
    origin: Point<Pixels>,
    ox: f32,
    x_min: f32,
    x_max: f32,
    top_base: f32,
    cap_h: f32,
    arch_cx: f32,
    arch_h: f32,
    half_span: f32,
    depth: f32,
) -> Option<Path> {
    let left = (arch_cx - half_span).max(x_min + 1.2);
    let right = (arch_cx + half_span).min(x_max - 1.2);
    if right - left < 4.0 {
        return None;
    }
    let bot_limit = top_base + cap_h - 1.2;
    let r = cap_h * 0.5;
    let cy = top_base + r;
    let y_bot_cap = |x: f32| -> f32 {
        if x < x_min + r {
            let dx = (x_min + r) - x;
            cy + (r * r - dx * dx).max(0.0).sqrt() - 1.2
        } else if x > x_max - r {
            let dx = x - (x_max - r);
            cy + (r * r - dx * dx).max(0.0).sqrt() - 1.2
        } else {
            bot_limit
        }
    };

    const STEPS: usize = 36;
    let mut top_pts = Vec::with_capacity(STEPS + 1);
    let mut bot_pts = Vec::with_capacity(STEPS + 1);
    for i in 0..=STEPS {
        let t = i as f32 / STEPS as f32;
        let x = left + (right - left) * t;
        let yt = capsule_top_y(x, x_min, x_max, top_base, cap_h, arch_cx, arch_h) + 0.5;
        let u = ((x - arch_cx) / half_span).clamp(-1.0, 1.0);
        let bell = (1.0 - u * u).max(0.0).sqrt();
        let yb = (yt + depth * bell).min(y_bot_cap(x)).max(yt);
        top_pts.push((x, yt));
        bot_pts.push((x, yb));
    }

    let mut pb = PathBuilder::fill();
    pb.move_to(point(
        origin.x + px(ox + top_pts[0].0),
        origin.y + px(top_pts[0].1),
    ));
    for &(x, y) in &top_pts[1..] {
        pb.line_to(point(origin.x + px(ox + x), origin.y + px(y)));
    }
    for &(x, y) in bot_pts.iter().rev() {
        pb.line_to(point(origin.x + px(ox + x), origin.y + px(y)));
    }
    pb.close();
    pb.build().ok()
}

/// Trạng thái lò xo cho vị trí vòm notch, độ nhấc và phản lực đẩy mép trái/phải.
#[derive(Debug, Clone)]
pub struct DockSpring {
    pub cx: f32,
    pub vx: f32,
    pub target_cx: f32,
    pub lift: f32,
    pub v_lift: f32,
    pub push_l: f32,
    pub v_push_l: f32,
    pub push_r: f32,
    pub v_push_r: f32,
    pub impact_pending: i8,
    pub dest_slot: usize,
}

impl Default for DockSpring {
    fn default() -> Self {
        Self {
            cx: 31.0,
            vx: 0.0,
            target_cx: 31.0,
            lift: 0.0,
            v_lift: 0.0,
            push_l: 0.0,
            v_push_l: 0.0,
            push_r: 0.0,
            v_push_r: 0.0,
            impact_pending: 0,
            dest_slot: 0,
        }
    }
}

impl DockSpring {
    pub fn snap(&mut self, cx: f32, slot: usize) {
        self.cx = cx;
        self.target_cx = cx;
        self.vx = 0.0;
        self.lift = 0.0;
        self.v_lift = 0.0;
        self.push_l = 0.0;
        self.v_push_l = 0.0;
        self.push_r = 0.0;
        self.v_push_r = 0.0;
        self.impact_pending = 0;
        self.dest_slot = slot;
    }

    pub fn transition_to(&mut self, from_slot: usize, to_slot: usize, target_cx: f32) {
        let delta = to_slot as i8 - from_slot as i8;
        self.target_cx = target_cx;
        self.dest_slot = to_slot;
        if delta != 0 {
            self.v_lift += 3.2;
            self.impact_pending = delta;
        }
    }

    /// Tích phân một khung hình vật lý lò xo (`dt` tính bằng giây). Trả về `true` nếu còn đang chuyển động.
    pub fn step(&mut self, dt_raw: f32) -> bool {
        let dt = dt_raw.clamp(0.001, 0.032);
        const K_POS: f32 = 390.0;
        const C_POS: f32 = 25.0;
        self.vx = (self.vx + (self.target_cx - self.cx) * K_POS * dt) * (-C_POS * dt).exp();
        self.cx += self.vx * dt;

        // Kích hoạt phản lực đẩy mép capsule đúng khoảnh khắc pill lướt sát tới đích.
        if self.impact_pending != 0 && (self.target_cx - self.cx).abs() < 26.0 {
            let d = self.impact_pending;
            self.impact_pending = 0;
            let hops = (d.unsigned_abs() as f32).min(3.0);
            if d < 0 {
                let weight = if self.dest_slot == 0 { 1.0 } else { 0.48 };
                self.v_push_l += hops * 34.0 * weight;
            } else {
                let weight = if self.dest_slot == 3 { 0.78 } else { 0.42 };
                self.v_push_r += hops * 22.0 * weight;
            }
        }

        self.v_lift = (self.v_lift - self.lift * 320.0 * dt) * (-16.0 * dt).exp();
        self.lift += self.v_lift * dt;

        const WK: f32 = 240.0;
        const WC: f32 = 11.5;
        self.v_push_l = (self.v_push_l - self.push_l * WK * dt) * (-WC * dt).exp();
        self.push_l = (self.push_l + self.v_push_l * dt).clamp(-2.2, 7.5);

        self.v_push_r = (self.v_push_r - self.push_r * WK * dt) * (-WC * dt).exp();
        self.push_r = (self.push_r + self.v_push_r * dt).clamp(-1.8, 6.0);

        let settled = (self.target_cx - self.cx).abs() < 0.25
            && self.vx.abs() < 2.0
            && self.lift.abs() < 0.005
            && self.v_lift.abs() < 0.02
            && self.push_l.abs() < 0.03
            && self.v_push_l.abs() < 0.15
            && self.push_r.abs() < 0.03
            && self.v_push_r.abs() < 0.15
            && self.impact_pending == 0;

        if settled {
            self.snap(self.target_cx, self.dest_slot);
            false
        } else {
            true
        }
    }
}

fn format_dock_badge(n: i64) -> Option<String> {
    if n <= 0 {
        None
    } else if n > 99 {
        Some("99+".to_string())
    } else {
        Some(n.to_string())
    }
}

/// Entity độc lập quản lý thanh điều hướng viên nang nổi trên chế độ cửa sổ hẹp.
pub struct MobileDockView {
    store: Entity<AppStore>,
    spring: DockSpring,
    initialized: bool,
    last_slot: usize,
    last_shell_w: f32,
    last_tick: Option<Instant>,
    avatar_menu_open: bool,
    avatar_menu_gen: u64,
    avatar_closed_at: Option<Instant>,
    /// Độ hiện của thanh dock: `0.0` = ẩn gọn dưới đáy, `1.0` = nổi ở vị trí chuẩn.
    vis: f32,
    v_vis: f32,
    vis_target: f32,
    scroll_accum: f32,
    dock_hovered: bool,
    peek_hide_seq: u64,
    prev_chat_unread: i64,
    prev_trash_count: i64,
    prev_notif_unread: i64,
    chat_badge_gen: u64,
    trash_badge_gen: u64,
    notif_badge_gen: u64,
    _sub: Subscription,
}

impl MobileDockView {
    pub fn new(store: Entity<AppStore>, cx: &mut Context<Self>) -> Self {
        let (slot, chat_u, trash_c, notif_u) = {
            let s = store.read(cx);
            let trash_c = s.hidden_msgs_cache.iter().filter(|i| i.trashed).count() as i64;
            (
                rail_tab_to_dock_slot(s.rail_tab),
                s.unread_total(),
                trash_c,
                s.unread_notifications_count() as i64,
            )
        };
        let sub = cx.observe(&store, |this, store, cx| {
            let (is_mobile, in_chat, chat_u, trash_c, notif_u) = {
                let s = store.read(cx);
                let trash_c = s.hidden_msgs_cache.iter().filter(|i| i.trashed).count() as i64;
                (
                    s.mobile_layout,
                    s.rail_tab == 0 && s.active.is_some(),
                    s.unread_total(),
                    trash_c,
                    s.unread_notifications_count() as i64,
                )
            };
            if !is_mobile && this.avatar_menu_open {
                this.avatar_menu_open = false;
            }
            let mut incoming = false;
            if chat_u > this.prev_chat_unread {
                this.chat_badge_gen = this.chat_badge_gen.wrapping_add(1);
                incoming = true;
            }
            this.prev_chat_unread = chat_u;
            if trash_c > this.prev_trash_count {
                this.trash_badge_gen = this.trash_badge_gen.wrapping_add(1);
                incoming = true;
            }
            this.prev_trash_count = trash_c;
            if notif_u > this.prev_notif_unread {
                this.notif_badge_gen = this.notif_badge_gen.wrapping_add(1);
                incoming = true;
            }
            this.prev_notif_unread = notif_u;

            if incoming && is_mobile && !in_chat && this.vis_target < 0.5 {
                this.peek_for_activity(cx);
            }
            cx.notify();
        });
        Self {
            store,
            spring: DockSpring::default(),
            initialized: false,
            last_slot: slot,
            last_shell_w: 0.0,
            last_tick: None,
            avatar_menu_open: false,
            avatar_menu_gen: 0,
            avatar_closed_at: None,
            vis: 1.0,
            v_vis: 0.0,
            vis_target: 1.0,
            scroll_accum: 0.0,
            dock_hovered: false,
            peek_hide_seq: 0,
            prev_chat_unread: chat_u,
            prev_trash_count: trash_c,
            prev_notif_unread: notif_u,
            chat_badge_gen: 0,
            trash_badge_gen: 0,
            notif_badge_gen: 0,
            _sub: sub,
        }
    }

    pub fn close_avatar_menu(&mut self, cx: &mut Context<Self>) -> bool {
        if self.avatar_menu_open {
            self.avatar_menu_open = false;
            self.avatar_closed_at = Some(Instant::now());
            cx.notify();
            true
        } else {
            false
        }
    }

    pub fn is_avatar_menu_open(&self) -> bool {
        self.avatar_menu_open
    }

    /// Gọi khi vào khung chat mobile: cất dock về `0.0` để lúc Back ra sẽ trượt nổi từ dưới lên.
    pub fn reset_hidden_for_chat(&mut self, cx: &mut Context<Self>) {
        let changed = self.vis > 0.001 || self.vis_target > 0.001 || self.avatar_menu_open;
        self.vis = 0.0;
        self.v_vis = 0.0;
        self.vis_target = 0.0;
        self.scroll_accum = 0.0;
        self.dock_hovered = false;
        self.peek_hide_seq = self.peek_hide_seq.wrapping_add(1);
        self.avatar_menu_open = false;
        if changed {
            cx.notify();
        }
    }

    /// Hiện dock mượt từ dưới đáy lên (khi bấm Back từ hội thoại, cuộn lên hoặc rê sát mép đáy).
    pub fn reveal_from_bottom(&mut self, from_zero: bool, cx: &mut Context<Self>) {
        if from_zero {
            self.vis = 0.0;
            self.v_vis = 0.0;
        }
        self.scroll_accum = 0.0;
        self.peek_hide_seq = self.peek_hide_seq.wrapping_add(1);
        if (self.vis_target - 1.0).abs() > 0.001 || self.vis < 0.999 {
            self.vis_target = 1.0;
            self.last_tick = Some(Instant::now());
            cx.notify();
        }
    }

    /// Khi dock đang ẩn mà có tin nhắn/thông báo mới: tự trồi lên ~2.6 giây cho thấy badge nảy rồi thu xuống lại.
    fn peek_for_activity(&mut self, cx: &mut Context<Self>) {
        self.vis_target = 1.0;
        self.scroll_accum = 0.0;
        self.last_tick = Some(Instant::now());
        self.peek_hide_seq = self.peek_hide_seq.wrapping_add(1);
        let seq = self.peek_hide_seq;
        cx.spawn(async move |weak, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(2600))
                .await;
            let _ = weak.update(cx, |this, cx| {
                if this.peek_hide_seq == seq
                    && !this.dock_hovered
                    && !this.avatar_menu_open
                    && this.vis_target > 0.5
                {
                    this.vis_target = 0.0;
                    this.last_tick = Some(Instant::now());
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Xử lý tín hiệu cuộn dọc trên danh sách mobile (`dy < 0`: cuộn xuống xem tin cũ → ẩn dock; `dy > 0`: cuộn lên → hiện dock).
    /// Khi `can_hide == false` (danh sách trống/ngắn không có thanh cuộn), chỉ cho phép cuộn lên để hiện lại dock nếu đang ẩn.
    pub fn handle_list_scroll(&mut self, dy: f32, can_hide: bool, cx: &mut Context<Self>) {
        if dy.abs() < 0.5 {
            return;
        }
        // Đổi chiều cuộn → reset bộ tích luỹ ngay để phản hồi tức thì không bị trễ.
        if (dy < 0.0 && self.scroll_accum > 0.0) || (dy > 0.0 && self.scroll_accum < 0.0) {
            self.scroll_accum = 0.0;
        }
        self.scroll_accum = (self.scroll_accum + dy).clamp(-120.0, 120.0);

        if can_hide && self.scroll_accum <= -18.0 && self.vis_target > 0.5 {
            self.vis_target = 0.0;
            self.avatar_menu_open = false;
            self.scroll_accum = 0.0;
            self.peek_hide_seq = self.peek_hide_seq.wrapping_add(1);
            self.last_tick = Some(Instant::now());
            cx.notify();
        } else if self.scroll_accum >= 12.0 && self.vis_target < 0.5 {
            self.vis_target = 1.0;
            self.scroll_accum = 0.0;
            self.peek_hide_seq = self.peek_hide_seq.wrapping_add(1);
            self.last_tick = Some(Instant::now());
            cx.notify();
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn render_nav_btn(
        id: &'static str,
        tooltip: &'static str,
        kind: IconKind,
        active: bool,
        badge: Option<String>,
        badge_bg: Hsla,
        badge_ring: Hsla,
        badge_bounce_gen: u64,
        reduce_motion: bool,
        pal: Palette,
        on_click: impl Fn(&mut Window, &mut App) + 'static,
    ) -> AnyElement {
        let icon_color = if active {
            if pal.is_dark {
                hex(0xffffff)
            } else {
                pal.accent_fg
            }
        } else {
            pal.muted
        };
        let icon_sz = if active { DOCK_ICON_PX + 1.5 } else { DOCK_ICON_PX };
        let icon_y = if active { -1.5 } else { 0.0 };

        let mut btn = div()
            .id(id)
            .relative()
            .w(px(NAV_BTN_W))
            .h(px(48.0))
            .rounded_full()
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .tooltip(move |window, cx| Tooltip::new(tooltip).build(window, cx))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(move |_, window, cx| {
                cx.stop_propagation();
                on_click(window, cx);
            })
            .child(
                div()
                    .mt(px(icon_y))
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(icon(kind, icon_sz, icon_color)),
            );

        if let Some(label) = badge {
            let badge_w_est = match label.len() {
                1 => 18.5,
                2 => 22.0,
                _ => 27.0,
            };
            // Căn tâm badge đúng tại `center + BADGE_OFFSET_X` (`+12.5px`) khớp mép trên-phải của nét icon.
            let left_px = NAV_BTN_W * 0.5 + BADGE_OFFSET_X - badge_w_est * 0.5;
            let pill = div()
                .min_w(px(18.5))
                .h(px(18.5))
                .px(px(5.0))
                .rounded_full()
                .bg(badge_bg)
                .border(px(1.5))
                .border_color(badge_ring)
                .shadow(vec![BoxShadow {
                    color: hexa(0x000000, 0.28),
                    offset: point(px(0.0), px(2.0)),
                    blur_radius: px(6.0),
                    spread_radius: px(0.0),
                    inset: false,
                }])
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(10.5))
                .line_height(px(11.0))
                .font_weight(FontWeight::EXTRA_BOLD)
                .font_features(FontFeatures(vec![("tnum".into(), 1)].into()))
                .text_color(hex(0xffffff))
                .child(label);

            let badge_wrap: AnyElement = if !reduce_motion && badge_bounce_gen > 0 {
                div()
                    .absolute()
                    .top(px(BADGE_TOP_Y))
                    .left(px(left_px))
                    .child(pill)
                    .with_animation(
                        SharedString::from(format!("{id}-bounce-{badge_bounce_gen}")),
                        Animation::new(Duration::from_millis(460)),
                        move |el, t| {
                            let hop = if t < 0.24 {
                                let u = t / 0.24;
                                -5.0 * (u * std::f32::consts::FRAC_PI_2).sin()
                            } else if t < 0.56 {
                                let u = (t - 0.24) / 0.32;
                                -5.0 * (1.0 - u) + 1.2 * (u * std::f32::consts::PI).sin()
                            } else {
                                let u = (t - 0.56) / 0.44;
                                -1.8 * (u * std::f32::consts::PI).sin() * (1.0 - u)
                            };
                            el.top(px(BADGE_TOP_Y + hop))
                        },
                    )
                    .into_any_element()
            } else {
                div()
                    .absolute()
                    .top(px(BADGE_TOP_Y))
                    .left(px(left_px))
                    .child(pill)
                    .into_any_element()
            };

            btn = btn.child(badge_wrap);
        }

        btn.into_any_element()
    }
}

impl Render for MobileDockView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (
            lang,
            pal,
            my_uid,
            avatar,
            me_name,
            current_tab,
            total_unread,
            unseen_notifs,
            trash_count,
            drop_primary,
            has_update_notice,
            has_blocking_modal,
        ) = {
            let s = self.store.read(cx);
            let pal = palette(&s.shell_settings.theme);
            let avatar = if s.me.avatar.is_empty() {
                s.qr_avatar.clone()
            } else {
                s.me.avatar.clone()
            };
            let trash_count = s
                .hidden_msgs_cache
                .iter()
                .filter(|item| item.trashed)
                .count() as i64;
            let has_blocking_modal = s.has_blocking_modal();
            (
                s.lang(),
                pal,
                s.my_uid.clone(),
                avatar,
                s.me.name.clone(),
                s.rail_tab,
                s.unread_total(),
                s.unread_notifications_count() as i64,
                trash_count,
                s.shell_settings.sidebar_droplet_color == "primary",
                s.update_state.has_update_notice(),
                has_blocking_modal,
            )
        };
        if has_blocking_modal && self.avatar_menu_open {
            self.avatar_menu_open = false;
        }

        let reduce_motion = cx.reduce_motion();
        let vw = logical(window.viewport_size().width);
        let shell_w = compute_shell_width(vw);
        let active_slot = rail_tab_to_dock_slot(current_tab);
        let target_cx = slot_center_x(shell_w, active_slot);

        let now = Instant::now();
        let mut animating = false;
        if !self.initialized || (shell_w - self.last_shell_w).abs() > 0.5 || reduce_motion {
            self.spring.snap(target_cx, active_slot);
            self.vis = self.vis_target;
            self.v_vis = 0.0;
            self.initialized = true;
            self.last_slot = active_slot;
            self.last_shell_w = shell_w;
            self.last_tick = None;
        } else {
            if active_slot != self.last_slot {
                self.spring.transition_to(self.last_slot, active_slot, target_cx);
                self.last_slot = active_slot;
                self.vis_target = 1.0;
                self.scroll_accum = 0.0;
                self.peek_hide_seq = self.peek_hide_seq.wrapping_add(1);
                self.last_tick = Some(now);
            } else {
                self.spring.target_cx = target_cx;
            }
            if let Some(prev) = self.last_tick {
                let dt = now.saturating_duration_since(prev).as_secs_f32().clamp(0.001, 0.032);
                let notch_moving = self.spring.step(dt);

                // Lò xo trồi/ẩn dock mượt (`vis`: 0.0 ẩn dưới đáy <-> 1.0 nổi trên danh sách).
                let (vk, vc) = if self.vis_target > 0.5 {
                    (280.0_f32, 23.0_f32)
                } else {
                    (310.0_f32, 27.0_f32)
                };
                self.v_vis = (self.v_vis + (self.vis_target - self.vis) * vk * dt) * (-vc * dt).exp();
                self.vis = (self.vis + self.v_vis * dt).clamp(-0.02, 1.04);
                let vis_moving = (self.vis_target - self.vis).abs() > 0.004 || self.v_vis.abs() > 0.02;
                if !vis_moving {
                    self.vis = self.vis_target;
                    self.v_vis = 0.0;
                }

                if notch_moving || vis_moving {
                    self.last_tick = Some(now);
                    animating = true;
                } else {
                    self.last_tick = None;
                }
            }
        }

        if animating {
            let entity = cx.entity().clone();
            window.on_next_frame(move |_, cx| {
                entity.update(cx, |_, cx| cx.notify());
            });
        }

        // Khi dock đang ẩn hẳn (do cuộn xuống): tháo vùng bấm capsule để không cản dòng cuối,
        // chỉ giữ dải cảm biến mảnh 14px ở sát mép đáy để rê chuột vào là dock trồi lên lại
        // (tắt cảm biến khi đang mở modal chặn toàn màn hình).
        if self.vis <= 0.01 && self.vis_target < 0.5 {
            if has_blocking_modal {
                return div().id("mobile-dock-bottom-sensor-idle");
            }
            let view_reveal = cx.entity().clone();
            return div()
                .id("mobile-dock-bottom-sensor")
                .absolute()
                .left_0()
                .right_0()
                .bottom_0()
                .h(px(14.0))
                .on_hover(move |hovered, _, cx| {
                    if *hovered {
                        view_reveal.update(cx, |this, cx| this.reveal_from_bottom(false, cx));
                    }
                });
        }

        let badge_bg = if drop_primary {
            pal.accent
        } else {
            hex(0xf04452)
        };
        let badge_ring = if pal.is_oled {
            hex(0x090b10)
        } else if pal.is_dark {
            hex(0x151d2b)
        } else {
            hex(0xffffff)
        };

        // Chụp tham số lò xo cho lớp vẽ GPUI canvas.
        let s_cx = self.spring.cx;
        let s_vx = self.spring.vx;
        let s_lift = self.spring.lift;
        let s_push_l = self.spring.push_l;
        let s_push_r = self.spring.push_r;
        let arch_cx = s_cx - s_push_l * 0.30 + s_push_r * 0.30;
        let arch_h = ARCH_HEIGHT_PX + (s_lift * 0.6).clamp(0.0, 1.4);

        let capsule_canvas = canvas(
            |_, _, _| {},
            move |bounds, _, window, _| {
                let origin = bounds.origin;
                let ox = CANVAS_BLEED_X;
                let x_min = -s_push_l;
                let x_max = shell_w + s_push_r;

                let outline = sample_capsule_outline(
                    x_min,
                    x_max,
                    CANVAS_PAD_TOP,
                    DOCK_HEIGHT_PX,
                    arch_cx,
                    arch_h,
                );

                // 1. Bóng đổ mềm bám theo đúng hình dạng capsule (kể cả khi vòm notch nhô lên).
                let shadow_alpha_outer = if pal.is_dark { 0.34 } else { 0.11 };
                let shadow_alpha_inner = if pal.is_dark { 0.24 } else { 0.08 };
                if let Some(sh1) = build_polygon_path(origin, ox, 5.5, &outline, None) {
                    window.paint_path(sh1, hexa(0x000000, shadow_alpha_outer));
                }
                if let Some(sh2) = build_polygon_path(origin, ox, 2.5, &outline, None) {
                    window.paint_path(sh2, hexa(0x000000, shadow_alpha_inner));
                }

                // 2. Thân kính bán trong suốt (Dark / OLED / Light).
                let fill_col = if pal.is_oled {
                    hexa(0x090b10, 0.93)
                } else if pal.is_dark {
                    hexa(0x151d2b, 0.88)
                } else {
                    hexa(0xffffff, 0.94)
                };
                if let Some(fill_path) = build_polygon_path(origin, ox, 0.0, &outline, None) {
                    window.paint_path(fill_path, fill_col);
                }

                // 3. Ánh sáng xanh loang mịn ôm sát dưới đỉnh vòm notch:
                // 24 lớp thấu kính đồng tâm siêu mảnh, mỗi lớp mờ dần xuống 0% bằng GPU linear_gradient
                // để triệt tiêu hoàn toàn vệt vòng bậc mà vẫn cắt gọn 100% bên trong đường bao capsule.
                let glow_op = GLOW_STRENGTH
                    * if pal.is_oled {
                        1.06
                    } else if pal.is_dark {
                        1.0
                    } else {
                        0.72
                    };
                const GLOW_LAYERS: usize = 24;
                let max_span = ARCH_WIDTH_PX + 20.0;
                let min_span = ARCH_WIDTH_PX * 0.28;
                let max_depth = 41.0_f32;
                let min_depth = 8.0_f32;
                for i in 0..GLOW_LAYERS {
                    // t = 0 (lớp rộng ngoài cùng) -> 1 (lõi sáng sát đỉnh vòm)
                    let t = i as f32 / (GLOW_LAYERS - 1) as f32;
                    let span = max_span + (min_span - max_span) * t;
                    let depth = max_depth + (min_depth - max_depth) * t;
                    // Mỗi lớp chỉ cộng alpha rất nhỏ (~1.2–2.2%), chồng đều tạo dải loang radial mượt.
                    let layer_a = (glow_op * (0.042 + 0.048 * t * t)).clamp(0.0, 0.045);
                    let base_col = if t > 0.45 { pal.accent_fg } else { pal.accent };
                    if let Some(lens) = build_clipped_glow_lens(
                        origin,
                        ox,
                        x_min,
                        x_max,
                        CANVAS_PAD_TOP,
                        DOCK_HEIGHT_PX,
                        arch_cx,
                        arch_h,
                        span,
                        depth,
                    ) {
                        window.paint_path(
                            lens,
                            linear_gradient(
                                180.0,
                                linear_color_stop(base_col.alpha(layer_a), 0.0),
                                linear_color_stop(base_col.alpha(0.0), 1.0),
                            ),
                        );
                    }
                }

                // 4. Viền specular nổi sắc nét trên cả Dark / OLED / Light.
                let (top_stroke, bot_stroke, stroke_w) = if pal.is_dark {
                    (hexa(0xffffff, 0.28), hexa(0xffffff, 0.12), 1.05)
                } else {
                    (hexa(0x0f172a, 0.20), hexa(0x0f172a, 0.13), 1.15)
                };
                if let Some(rim_path) =
                    build_polygon_path(origin, ox, 0.0, &outline, Some(stroke_w))
                {
                    window.paint_path(
                        rim_path,
                        linear_gradient(
                            180.0,
                            linear_color_stop(top_stroke, 0.0),
                            linear_color_stop(bot_stroke, 1.0),
                        ),
                    );
                }
            },
        )
        .absolute()
        .left(px(-CANVAS_BLEED_X))
        .top(px(-CANVAS_PAD_TOP))
        .w(px(shell_w + CANVAS_BLEED_X * 2.0))
        .h(px(DOCK_HEIGHT_PX + CANVAS_PAD_TOP + 8.0));

        // Bong bóng active trượt mượt theo lò xo & co giãn theo tốc độ (stretch).
        let ind_h = (DOCK_HEIGHT_PX - 11.0).max(36.0);
        let stretch = 1.0 + (s_vx.abs() / 1600.0).min(0.20);
        let ind_w = 50.0 * stretch;
        let ind_left = s_cx - ind_w * 0.5 - s_push_l * 0.25 + s_push_r * 0.25;
        let ind_top = ((DOCK_HEIGHT_PX - ind_h) * 0.5).round() - 1.2 - (s_lift * 0.85).clamp(0.0, 1.8);
        let (pill_bg, pill_border) = if pal.is_dark {
            (hexa(0xffffff, 0.11), hexa(0xffffff, 0.18))
        } else {
            (hexa(pal.accent_rgb, 0.11), hexa(pal.accent_rgb, 0.22))
        };
        let active_pill = div()
            .absolute()
            .left(px(ind_left))
            .top(px(ind_top))
            .w(px(ind_w))
            .h(px(ind_h))
            .rounded_full()
            .bg(pill_bg)
            .border_1()
            .border_color(pill_border);

        // 4 nút điều hướng theo đúng thứ tự thuận tay: Tin nhắn · Danh bạ · Lịch sử · Thông báo.
        let view_close_0 = cx.entity().clone();
        let st0 = self.store.clone();
        let tab_chat = Self::render_nav_btn(
            "mdock-tab-chat",
            t(lang, "Tin nhắn", "Messages"),
            IconKind::Chat,
            active_slot == 0,
            format_dock_badge(total_unread),
            badge_bg,
            badge_ring,
            self.chat_badge_gen,
            reduce_motion,
            pal,
            move |_, cx| {
                view_close_0.update(cx, |this, cx| {
                    this.close_avatar_menu(cx);
                });
                static LAST_CLICK: OnceLock<Mutex<Option<Instant>>> = OnceLock::new();
                let now = Instant::now();
                let is_double = LAST_CLICK
                    .get_or_init(|| Mutex::new(None))
                    .lock()
                    .map(|mut g| {
                        let d = g.is_some_and(|t0| now.duration_since(t0) <= Duration::from_millis(380));
                        *g = if d { None } else { Some(now) };
                        d
                    })
                    .unwrap_or(false);
                st0.update(cx, |s, cx| {
                    let was_chat = s.rail_tab == 0;
                    s.chat_menu = false;
                    s.show_info = false;
                    s.rail_tab = 0;
                    if was_chat && is_double {
                        s.stranger_filter = false;
                        cx.emit(AppEvent::ScrollSidebarTop);
                    }
                    cx.notify();
                });
            },
        );

        let view_close_1 = cx.entity().clone();
        let st1 = self.store.clone();
        let tab_contacts = Self::render_nav_btn(
            "mdock-tab-contacts",
            t(lang, "Danh bạ", "Contacts"),
            IconKind::Users,
            active_slot == 1,
            None,
            badge_bg,
            badge_ring,
            0,
            reduce_motion,
            pal,
            move |_, cx| {
                view_close_1.update(cx, |this, cx| {
                    this.close_avatar_menu(cx);
                });
                st1.update(cx, |s, cx| {
                    s.chat_menu = false;
                    s.show_info = false;
                    s.rail_tab = 1;
                    cx.notify();
                });
                social_actions::load_contacts_now(st1.clone(), cx);
                social_actions::load_friend_requests_now(st1.clone(), cx);
            },
        );

        let view_close_2 = cx.entity().clone();
        let st4 = self.store.clone();
        let tab_history = Self::render_nav_btn(
            "mdock-tab-history",
            t(lang, "Lịch sử & Đã xoá", "History & Trash"),
            IconKind::History,
            active_slot == 2,
            format_dock_badge(trash_count),
            badge_bg,
            badge_ring,
            self.trash_badge_gen,
            reduce_motion,
            pal,
            move |_, cx| {
                view_close_2.update(cx, |this, cx| {
                    this.close_avatar_menu(cx);
                });
                st4.update(cx, |s, cx| {
                    s.chat_menu = false;
                    s.show_info = false;
                    s.rail_tab = 4;
                    cx.notify();
                });
                chat_actions::refresh_hidden_msgs_now(st4.clone(), cx);
            },
        );

        let view_close_3 = cx.entity().clone();
        let st2 = self.store.clone();
        let tab_notifs = Self::render_nav_btn(
            "mdock-tab-notifs",
            t(lang, "Thông báo", "Notifications"),
            IconKind::Bell,
            active_slot == 3,
            format_dock_badge(unseen_notifs),
            badge_bg,
            badge_ring,
            self.notif_badge_gen,
            reduce_motion,
            pal,
            move |_, cx| {
                view_close_3.update(cx, |this, cx| {
                    this.close_avatar_menu(cx);
                });
                st2.update(cx, |s, cx| {
                    s.chat_menu = false;
                    s.show_info = false;
                    s.rail_tab = 2;
                    cx.notify();
                });
                social_actions::load_notifications_now(st2.clone(), cx);
            },
        );

        // Vách ngăn dọc mảnh giữa nhóm điều hướng và Avatar.
        let divider = div()
            .w(px(DIVIDER_W))
            .h(px(26.0))
            .flex_shrink_0()
            .bg(pal.border);

        // Nút Avatar (thay cho bánh răng Cài đặt): có chấm xanh online + chấm cập nhật nếu có.
        let display_name = if me_name.trim().is_empty() {
            "Zalux".to_string()
        } else {
            me_name.clone()
        };
        let av_open = self.avatar_menu_open;
        let av_ring_col = if av_open {
            pal.accent_fg
        } else if pal.is_dark {
            hexa(0xffffff, 0.36)
        } else {
            hexa(0x0f172a, 0.16)
        };
        let avatar_tip = SharedString::from(display_name.clone());
        let mut avatar_btn = div()
            .id("mdock-avatar-btn")
            .relative()
            .w(px(AVATAR_BTN_W))
            .h(px(50.0))
            .rounded_full()
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .tooltip(move |window, cx| Tooltip::new(avatar_tip.clone()).build(window, cx))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(|this, _, _, cx| {
                cx.stop_propagation();
                if this
                    .avatar_closed_at
                    .take()
                    .is_some_and(|at| at.elapsed() < Duration::from_millis(260))
                {
                    return;
                }
                this.avatar_menu_open = !this.avatar_menu_open;
                if this.avatar_menu_open {
                    this.avatar_menu_gen = this.avatar_menu_gen.wrapping_add(1);
                }
                cx.notify();
            }))
            .child(
                div()
                    .relative()
                    .size(px(36.0))
                    .rounded_full()
                    .border(px(1.5))
                    .border_color(av_ring_col)
                    .flex()
                    .items_center()
                    .justify_center()
                    .when(av_open, |d| {
                        d.shadow(vec![BoxShadow {
                            color: pal.accent_soft,
                            offset: point(px(0.0), px(0.0)),
                            blur_radius: px(0.0),
                            spread_radius: px(3.0),
                            inset: false,
                        }])
                    })
                    .child(render_avatar(&self.store, &avatar, &display_name, 33.0, false, pal, cx))
                    // Chấm xanh online rõ nét ở góc dưới phải.
                    .child(
                        div()
                            .absolute()
                            .right(px(-1.0))
                            .bottom(px(-1.0))
                            .size(px(10.5))
                            .rounded_full()
                            .bg(hex(0x22c55e))
                            .border(px(1.8))
                            .border_color(badge_ring),
                    ),
            );

        if has_update_notice {
            avatar_btn = avatar_btn.child(
                div()
                    .absolute()
                    .top(px(5.0))
                    .right(px(5.0))
                    .size(px(8.0))
                    .rounded_full()
                    .bg(pal.accent)
                    .border_1()
                    .border_color(badge_ring),
            );
        }

        // Popup Avatar nổi phía trên nút Avatar (Thông tin cá nhân / Cài đặt) có đóng khi bấm ra ngoài.
        let mut capsule = div()
            .id("mobile-capsule-shell")
            .relative()
            .w(px(shell_w))
            .h(px(DOCK_HEIGHT_PX))
            .px(px(DOCK_PAD_X_PX))
            .rounded_full()
            .occlude()
            .on_hover(cx.listener(|this, hovered: &bool, _, _| {
                this.dock_hovered = *hovered;
                if *hovered {
                    this.peek_hide_seq = this.peek_hide_seq.wrapping_add(1);
                }
            }))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_scroll(|_, _, cx| cx.stop_propagation())
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .child(capsule_canvas)
            .child(active_pill)
            .child(tab_chat)
            .child(tab_contacts)
            .child(tab_history)
            .child(tab_notifs)
            .child(divider)
            .child(avatar_btn);

        if av_open {
            let pop_bg = if pal.is_oled {
                hexa(0x0b0d12, 0.96)
            } else if pal.is_dark {
                hexa(0x161e2c, 0.96)
            } else {
                hexa(0xffffff, 0.97)
            };
            let pop_border = if pal.is_dark {
                hexa(0xffffff, 0.18)
            } else {
                pal.border_strong
            };
            let pop_hover = if pal.is_dark {
                hexa(0xffffff, 0.09)
            } else {
                hexa(pal.accent_rgb, 0.09)
            };

            let st_profile = self.store.clone();
            let view_profile = cx.entity().clone();
            let uid_p = my_uid;
            let name_p = me_name;
            let av_p = avatar;

            let st_settings = self.store.clone();
            let view_settings = cx.entity().clone();
            let view_out = cx.entity().clone();

            let pop_card = div()
                .id("mdock-avatar-popover")
                .absolute()
                .right(px(0.0))
                .bottom(px(DOCK_HEIGHT_PX + 10.0))
                .w(px(218.0))
                .p(px(6.0))
                .rounded(px(15.0))
                .bg(pop_bg)
                .border_1()
                .border_color(pop_border)
                .shadow(vec![BoxShadow {
                    color: hexa(0x000000, if pal.is_dark { 0.52 } else { 0.16 }),
                    offset: point(px(0.0), px(12.0)),
                    blur_radius: px(32.0),
                    spread_radius: px(0.0),
                    inset: false,
                }])
                .occlude()
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_mouse_down_out(move |_, _, cx| {
                    view_out.update(cx, |this, cx| {
                        this.close_avatar_menu(cx);
                    });
                })
                .flex()
                .flex_col()
                .child(
                    div()
                        .px(px(9.0))
                        .pt(px(6.0))
                        .pb(px(8.0))
                        .mb(px(4.0))
                        .border_b_1()
                        .border_color(pal.line_soft)
                        .flex()
                        .flex_col()
                        .gap(px(1.5))
                        .child(
                            div()
                                .text_size(px(12.5))
                                .font_weight(FontWeight::BOLD)
                                .text_color(pal.text)
                                .truncate()
                                .child(display_name),
                        )
                        .child(
                            div()
                                .text_size(px(11.0))
                                .text_color(pal.muted)
                                .child(t(lang, "Đang hoạt động", "Active now")),
                        ),
                )
                .child(
                    div()
                        .id("mdock-menu-profile")
                        .w_full()
                        .px(px(9.0))
                        .py(px(8.0))
                        .rounded(px(10.0))
                        .flex()
                        .items_center()
                        .gap(px(9.0))
                        .cursor_pointer()
                        .hover(move |s| s.bg(pop_hover))
                        .on_click(move |_, _, cx| {
                            cx.stop_propagation();
                            view_profile.update(cx, |this, cx| {
                                this.close_avatar_menu(cx);
                            });
                            social_actions::open_person_card(
                                st_profile.clone(),
                                api::GroupMember {
                                    uid: uid_p.clone(),
                                    name: name_p.clone(),
                                    avatar: av_p.clone(),
                                    ..Default::default()
                                },
                                cx,
                            );
                        })
                        .child(icon(IconKind::Users, 15.5, pal.accent_fg))
                        .child(
                            div()
                                .text_size(px(12.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(pal.text)
                                .child(t(lang, "Thông tin cá nhân", "My profile")),
                        ),
                )
                .child(
                    div()
                        .id("mdock-menu-settings")
                        .w_full()
                        .px(px(9.0))
                        .py(px(8.0))
                        .rounded(px(10.0))
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(8.0))
                        .cursor_pointer()
                        .hover(move |s| s.bg(pop_hover))
                        .on_click(move |_, _, cx| {
                            cx.stop_propagation();
                            view_settings.update(cx, |this, cx| {
                                this.close_avatar_menu(cx);
                            });
                            st_settings.update(cx, |s, cx| {
                                s.close_popovers();
                                s.settings_target_tab = if s.update_state.has_update_notice() {
                                    Some(4)
                                } else {
                                    None
                                };
                                s.settings_open = true;
                                cx.notify();
                            });
                        })
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(9.0))
                                .child(icon(IconKind::Settings, 15.5, pal.accent_fg))
                                .child(
                                    div()
                                        .text_size(px(12.5))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(pal.text)
                                        .child(t(lang, "Cài đặt", "Settings")),
                                ),
                        )
                        .when(has_update_notice, |d| {
                            d.child(
                                div()
                                    .px(px(6.0))
                                    .py(px(1.5))
                                    .rounded_full()
                                    .bg(pal.accent_soft)
                                    .text_size(px(10.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(pal.accent_fg)
                                    .child(t(lang, "Mới", "New")),
                            )
                        }),
                );

            let pop_animated: AnyElement = if reduce_motion {
                pop_card.into_any_element()
            } else {
                pop_card
                    .with_animation(
                        ("mdock-avatar-pop-in", self.avatar_menu_gen),
                        Animation::new(Duration::from_millis(165)).with_easing(ease_out_quint()),
                        |el, t| {
                            el.opacity(0.2 + 0.8 * t)
                                .bottom(px(DOCK_HEIGHT_PX + 4.0 + 6.0 * t))
                        },
                    )
                    .into_any_element()
            };

            capsule = capsule.child(deferred(pop_animated).with_priority(30));
        }

        // Bọc căn giữa nổi phía trên danh sách (trượt êm theo `vis`: -76px -> +12px).
        let vis_clamped = self.vis.clamp(0.0, 1.04);
        let bottom_y = -76.0 + (DOCK_BOTTOM_PX + 76.0) * vis_clamped;
        let stage_opacity = (self.vis * 1.15).clamp(0.0, 1.0);
        div()
            .id("mobile-dock-stage")
            .absolute()
            .left(px(DOCK_MARGIN_X_PX))
            .right(px(DOCK_MARGIN_X_PX))
            .bottom(px(bottom_y))
            .opacity(stage_opacity)
            .flex()
            .justify_center()
            .child(capsule)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slot_centers_match_416px_spec_and_stay_ordered() {
        let w = compute_shell_width(416.0);
        assert_eq!(w, 384.0);
        let c0 = slot_center_x(w, 0);
        let c1 = slot_center_x(w, 1);
        let c2 = slot_center_x(w, 2);
        let c3 = slot_center_x(w, 3);
        assert!((c0 - (DOCK_PAD_X_PX + NAV_BTN_W * 0.5)).abs() < 0.01);
        assert!(c0 < c1 && c1 < c2 && c2 < c3);
        assert!(c3 < w - AVATAR_BTN_W - DOCK_PAD_X_PX);
    }

    #[test]
    fn capsule_width_clamps_to_max_on_wide_narrow_windows() {
        assert_eq!(compute_shell_width(860.0), DOCK_MAX_WIDTH_PX);
        assert_eq!(compute_shell_width(520.0), DOCK_MAX_WIDTH_PX);
        assert_eq!(compute_shell_width(240.0), 284.0);
    }

    #[test]
    fn arch_bumps_top_curve_smoothly_and_fades_at_caps() {
        let w = 384.0;
        let cx = slot_center_x(w, 1);
        let peak = capsule_top_y(cx, 0.0, w, CANVAS_PAD_TOP, DOCK_HEIGHT_PX, cx, ARCH_HEIGHT_PX);
        let flat = capsule_top_y(
            w * 0.8,
            0.0,
            w,
            CANVAS_PAD_TOP,
            DOCK_HEIGHT_PX,
            cx,
            ARCH_HEIGHT_PX,
        );
        assert!(peak < CANVAS_PAD_TOP - 4.0);
        assert!((flat - CANVAS_PAD_TOP).abs() < 0.1);
        // Hai đầu mút bán nguyệt giữ nguyên tâm tròn (không vỡ hình).
        let left_edge = capsule_top_y(0.0, 0.0, w, CANVAS_PAD_TOP, DOCK_HEIGHT_PX, 31.0, ARCH_HEIGHT_PX);
        assert!((left_edge - (CANVAS_PAD_TOP + DOCK_HEIGHT_PX * 0.5)).abs() < 0.01);
    }

    #[test]
    fn spring_fires_left_wall_recoil_and_settles_cleanly() {
        let w = compute_shell_width(416.0);
        let mut s = DockSpring::default();
        s.snap(slot_center_x(w, 3), 3);
        s.transition_to(3, 0, slot_center_x(w, 0));

        let mut max_push_l = 0.0f32;
        let mut settled = false;
        for _ in 0..240 {
            let running = s.step(0.016);
            max_push_l = max_push_l.max(s.push_l);
            if !running {
                settled = true;
                break;
            }
        }
        assert!(max_push_l > 0.5, "expected elastic left wall push, got {max_push_l}");
        assert!(settled, "spring must settle cleanly to 0% CPU");
        assert!((s.cx - slot_center_x(w, 0)).abs() < 0.01);
        assert_eq!(s.push_l, 0.0);
    }

    #[test]
    fn blocking_modal_detects_all_overlay_modals_including_wallpaper_and_logout() {
        let mut s = AppStore::new();
        s.app_lock.mode = crate::app::app_lock::Mode::Ready;
        assert!(!s.has_blocking_modal());

        s.logout_confirm = true;
        assert!(s.has_blocking_modal());
        s.logout_confirm = false;

        s.sync_open = true;
        assert!(s.has_blocking_modal());
        s.sync_open = false;

        s.wallpaper.editor = Some(Default::default());
        assert!(s.has_blocking_modal());
        s.wallpaper.editor = None;

        s.group_popup_open = true;
        assert!(s.has_blocking_modal());
    }
}
