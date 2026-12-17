//! Thanh trạng thái cuộc gọi gọn nhẹ trong cửa sổ chính & các modal gọi nhóm (100% GPUI).
//!
//! - [`render_call_bar`]: thanh banner nổi phía trên khung chat khi đang có cuộc gọi 1-1 hoặc nhóm
//!   (đang đổ chuông / đang kết nối / đang gọi / đang thu nhỏ), hiển thị đồng hồ thời lượng,
//!   tắt/bật micro, loa, camera, mời thêm thành viên (nhóm), mở rộng/đưa cửa sổ cuộc gọi lên trước
//!   và nút kết thúc.
//! - [`GroupCallPickModalView`]: chọn thành viên nhóm trước khi bắt đầu cuộc gọi nhóm (có chuyển đổi thoại/video).
//! - [`GroupCallInviteModalView`]: mời thêm thành viên vào cuộc gọi nhóm đang diễn ra.

use std::collections::HashSet;
use std::time::Duration;

use gpui::prelude::*;
use crate::ui::zoom::{logical, px};
use gpui::{
    Animation, AnimationExt as _, AnyElement, App, BoxShadow, Context, ElementId, Entity,
    FontWeight, MouseButton, MouseMoveEvent, MouseUpEvent, SharedString, Subscription, Window,
    div, linear_color_stop, linear_gradient, point,
};
use gpui_component::Sizable as _;
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::tooltip::Tooltip;

use crate::app::{AppStore, CallUi, GroupUi, call_actions, social_actions};
use crate::i18n::{Lang, t};
use crate::ui::common::{
    action_btn, fmt_dur, modal_backdrop, modal_header, now_ms, render_avatar,
};
use crate::ui::icons::{IconKind, icon};
use crate::ui::theme::{Palette, hex, hexa, palette};

fn elapsed_label(started_ms: i64) -> String {
    if started_ms <= 0 {
        return String::new();
    }
    let secs = ((now_ms() - started_ms).max(0) / 1000) as u64;
    fmt_dur(secs)
}

// ---------------------------------------------------------------------------
// Thanh trạng thái cuộc gọi trong cửa sổ chính (`render_call_bar`)
// ---------------------------------------------------------------------------

pub fn render_call_bar(
    store: &Entity<AppStore>,
    _window: &mut Window,
    cx: &mut App,
) -> Option<AnyElement> {
    let (lang, theme, call_opt, grp_opt) = {
        let s = store.read(cx);
        (
            s.lang(),
            s.shell_settings.theme.clone(),
            s.call_state.clone(),
            s.group_call.clone(),
        )
    };
    let pal = palette(&theme);

    if let Some(call) = call_opt {
        let ended = call.state == "ended" || call.state == "incoming-ended";
        if !ended && call.state == "incoming" && !crate::ui::call_window::is_open() {
            return Some(render_incoming_1v1_bar(store, &call, lang, pal, cx));
        }
    }

    if let Some(grp) = grp_opt {
        let ended = grp.state == "ended" || grp.state == "incoming-ended";
        if !ended && grp.incoming() && !crate::ui::call_window::is_open() {
            return Some(render_incoming_group_bar(store, &grp, lang, pal, cx));
        }
    }

    None
}

// ---------------------------------------------------------------------------
// Tab nổi cuộc gọi neo mép phải khung chat (`CallPillView`):
// - Bình thường gọn gàng sát mép phải (58px: tay nắm 3 chấm + avatar 32px + chấm xanh).
// - Rê chuột vào trượt bung ra mượt 120Hz hiện tên, thời lượng, nút Mời (nhóm), Micro, Kết thúc.
// - Kéo lên/xuống tự do dọc mép phải khung chat; bấm để quay lại cửa sổ cuộc gọi.
// ---------------------------------------------------------------------------

const PILL_COLLAPSED_W: f32 = 58.0;
const PILL_EXPANDED_1V1_W: f32 = 286.0;
const PILL_EXPANDED_GRP_W: f32 = 322.0;

pub struct CallPillView {
    store: Entity<AppStore>,
    top_y: f32,
    hovered: bool,
    hover_gen: u64,
    dragging: bool,
    drag_start_mouse_y: f32,
    drag_start_top_y: f32,
    drag_moved: bool,
    _sub: Subscription,
}

impl CallPillView {
    pub fn new(store: Entity<AppStore>, cx: &mut Context<Self>) -> Self {
        let sub = cx.observe(&store, |_, _, cx| cx.notify());
        // Nhịp cập nhật đồng hồ 1s chỉ khi đang có cuộc gọi hoạt động.
        let store_tick = store.clone();
        cx.spawn(async move |weak, cx| loop {
            cx.background_executor()
                .timer(Duration::from_secs(1))
                .await;
            let active = cx.update(|cx| {
                let s = store_tick.read(cx);
                let c_act = s.call_state.as_ref().is_some_and(|c| {
                    !matches!(c.state.as_str(), "incoming" | "ended" | "incoming-ended")
                });
                let g_act = s.group_call.as_ref().is_some_and(|g| {
                    !g.incoming() && !matches!(g.state.as_str(), "ended" | "incoming-ended")
                });
                c_act || g_act
            });
            if active {
                if weak.update(cx, |_, cx| cx.notify()).is_err() {
                    break;
                }
            }
        })
        .detach();

        Self {
            store,
            top_y: 68.0,
            hovered: false,
            hover_gen: 0,
            dragging: false,
            drag_start_mouse_y: 0.0,
            drag_start_top_y: 68.0,
            drag_moved: false,
            _sub: sub,
        }
    }

    fn pill_action_btn(
        id: &'static str,
        ico: IconKind,
        icon_size: f32,
        tip: &'static str,
        active_off: bool,
        danger: bool,
        on_click: impl Fn(&mut Window, &mut App) + 'static,
    ) -> AnyElement {
        let (bg, hover_bg, fg) = if danger {
            (hex(0xe83e4c), hex(0xf25260), hex(0xffffff))
        } else if active_off {
            (hexa(0xf05d67, 0.24), hexa(0xf05d67, 0.36), hex(0xffb8be))
        } else {
            (hexa(0xffffff, 0.10), hexa(0xffffff, 0.22), hex(0xeef3fb))
        };

        div()
            .id(id)
            .size(px(30.0))
            .rounded_full()
            .bg(bg)
            .flex()
            .items_center()
            .justify_center()
            .flex_shrink_0()
            .cursor_pointer()
            .hover(move |s| s.bg(hover_bg))
            .tooltip(move |window, cx| Tooltip::new(tip).build(window, cx))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(move |_, window, cx| {
                cx.stop_propagation();
                on_click(window, cx);
            })
            .child(icon(ico, icon_size, fg))
            .into_any_element()
    }
}

impl Render for CallPillView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (lang, theme, call_opt, grp_opt) = {
            let s = self.store.read(cx);
            (
                s.lang(),
                s.shell_settings.theme.clone(),
                s.call_state.clone(),
                s.group_call.clone(),
            )
        };
        let pal = palette(&theme);

        enum ActivePill {
            OneToOne(CallUi),
            Group(GroupUi),
        }

        let active_pill = if let Some(c) = call_opt {
            if !matches!(c.state.as_str(), "incoming" | "ended" | "incoming-ended") {
                Some(ActivePill::OneToOne(c))
            } else {
                None
            }
        } else if let Some(g) = grp_opt {
            if !g.incoming() && !matches!(g.state.as_str(), "ended" | "incoming-ended") {
                Some(ActivePill::Group(g))
            } else {
                None
            }
        } else {
            None
        };

        let Some(pill_kind) = active_pill else {
            if self.dragging || self.hovered {
                self.dragging = false;
                self.hovered = false;
            }
            return div().into_any_element();
        };

        let vp_h = logical(window.viewport_size().height).max(300.0);
        let max_y = (vp_h - 68.0).max(68.0);
        self.top_y = self.top_y.clamp(12.0, max_y);

        let is_group = matches!(pill_kind, ActivePill::Group(_));
        let expanded_w = if is_group {
            PILL_EXPANDED_GRP_W
        } else {
            PILL_EXPANDED_1V1_W
        };
        let expanded = self.hovered || self.dragging;

        let (name, avatar, sub_text, muted) = match &pill_kind {
            ActivePill::OneToOne(c) => {
                let dur = elapsed_label(c.started_ms);
                let state_txt = match c.state.as_str() {
                    "calling" => t(lang, "Đang gọi…", "Calling…"),
                    "connecting" => t(lang, "Đang kết nối…", "Connecting…"),
                    "connected" => t(lang, "Đang gọi", "In call"),
                    other => other,
                };
                let sub = if dur.is_empty() {
                    state_txt.to_string()
                } else {
                    format!("{state_txt} · {dur}")
                };
                (c.name.clone(), c.avatar.clone(), sub, c.muted)
            }
            ActivePill::Group(g) => {
                let dur = elapsed_label(g.started_ms);
                let active_cnt = g
                    .members
                    .iter()
                    .filter(|m| m.me || !matches!(m.call_state, 0 | 4))
                    .count()
                    .max(g.count.max(0) as usize);
                let count_lbl = if active_cnt > 0 {
                    if lang.is_en() {
                        if active_cnt == 1 {
                            "1 participant".to_string()
                        } else {
                            format!("{active_cnt} participants")
                        }
                    } else {
                        format!("{active_cnt} người")
                    }
                } else {
                    t(lang, "Cuộc gọi nhóm", "Group call").to_string()
                };
                let sub = if dur.is_empty() {
                    count_lbl
                } else {
                    format!("{count_lbl} · {dur}")
                };
                (g.name.clone(), g.avatar.clone(), sub, g.muted)
            }
        };

        let av = render_avatar(&self.store, &avatar, &name, 32.0, is_group, pal, cx);

        // Tay nắm 3 chấm dọc (`call-pill-grip` giống hệt `main`)
        let grip = div()
            .flex()
            .flex_col()
            .gap(px(2.5))
            .px(px(2.0))
            .py(px(4.0))
            .opacity(if self.dragging { 0.9 } else { 0.55 })
            .flex_shrink_0()
            .child(div().size(px(3.0)).rounded_full().bg(hex(0x9ec3ef)))
            .child(div().size(px(3.0)).rounded_full().bg(hex(0x9ec3ef)))
            .child(div().size(px(3.0)).rounded_full().bg(hex(0x9ec3ef)));

        // Avatar 32px + chấm xanh live phát sáng (`call-pill-av` + `call-pill-dot`)
        let av_wrap = div()
            .relative()
            .flex_shrink_0()
            .child(av)
            .child(
                div()
                    .absolute()
                    .right(px(-1.0))
                    .bottom(px(-1.0))
                    .size(px(9.0))
                    .rounded_full()
                    .bg(hex(0x22c55e))
                    .border_2()
                    .border_color(hex(0x0d172a))
                    .shadow(vec![BoxShadow {
                        color: hexa(0x22c55e, 0.85),
                        offset: point(px(0.0), px(0.0)),
                        blur_radius: px(6.0),
                        spread_radius: px(0.0),
                        inset: false,
                    }]),
            );

        let meta = div()
            .w(px(140.0))
            .flex_shrink_0()
            .flex()
            .flex_col()
            .min_w_0()
            .pr(px(4.0))
            .child(
                div()
                    .text_size(px(12.5))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(hex(0xffffff))
                    .truncate()
                    .child(name),
            )
            .child(
                div()
                    .text_size(px(11.0))
                    .text_color(pal.accent_fg)
                    .truncate()
                    .child(sub_text),
            );

        let st_inv = self.store.clone();
        let st_mute = self.store.clone();
        let st_end = self.store.clone();

        let mut row = div()
            .flex()
            .items_center()
            .gap(px(7.0))
            .pl(px(8.0))
            .pr(px(10.0))
            .py(px(6.0))
            .child(grip)
            .child(av_wrap)
            .child(meta);

        if is_group {
            row = row.child(Self::pill_action_btn(
                "callpill-grp-invite",
                IconKind::UserPlus,
                15.0,
                t(lang, "Mời thêm thành viên vào cuộc gọi", "Invite more members to the call"),
                false,
                false,
                move |_, cx| {
                    st_inv.update(cx, |s, cx| {
                        s.group_call_invite_open = true;
                        cx.notify();
                    });
                    social_actions::load_info_now(st_inv.clone(), cx);
                },
            ));
        }

        row = row
            .child(Self::pill_action_btn(
                "callpill-mute",
                if muted { IconKind::MicOff } else { IconKind::Mic },
                15.0,
                if muted {
                    t(lang, "Bật micro", "Unmute microphone")
                } else {
                    t(lang, "Tắt micro", "Mute microphone")
                },
                muted,
                false,
                move |_, cx| {
                    if is_group {
                        call_actions::group_toggle_mute(st_mute.clone(), cx);
                    } else {
                        call_actions::call_toggle_mute(st_mute.clone(), cx);
                    }
                },
            ))
            .child(Self::pill_action_btn(
                "callpill-end",
                IconKind::PhoneOff,
                16.0,
                if is_group {
                    t(lang, "Rời cuộc gọi nhóm", "Leave group call")
                } else {
                    t(lang, "Kết thúc cuộc gọi", "End call")
                },
                false,
                true,
                move |_, cx| {
                    if is_group {
                        call_actions::group_hangup(st_end.clone(), cx);
                    } else {
                        call_actions::call_hangup(st_end.clone(), cx);
                    }
                },
            ));

        let pill_tip = if is_group {
            t(
                lang,
                "Kéo lên/xuống dọc mép phải · Bấm để quay lại cuộc gọi nhóm",
                "Drag up/down along right edge · Click to return to group call",
            )
        } else {
            t(
                lang,
                "Kéo lên/xuống dọc mép phải · Bấm để quay lại cuộc gọi",
                "Drag up/down along right edge · Click to return to call",
            )
        };

        let pill_box = div()
            .id("call-edge-pill")
            .h(px(46.0))
            .rounded_l_full()
            .rounded_r(px(0.0))
            .bg(linear_gradient(
                135.0,
                linear_color_stop(hexa(0x101c30, 0.96), 0.0),
                linear_color_stop(hexa(0x0a111e, 0.98), 1.0),
            ))
            .border_1()
            .border_r_0()
            .border_color(hexa(0x3f9bff, if expanded { 0.56 } else { 0.42 }))
            .shadow(vec![
                BoxShadow {
                    color: hexa(0x000000, if expanded { 0.62 } else { 0.52 }),
                    offset: point(px(-8.0), px(10.0)),
                    blur_radius: px(if expanded { 34.0 } else { 26.0 }),
                    spread_radius: px(0.0),
                    inset: false,
                },
                BoxShadow {
                    color: hexa(0x0b7cff, if expanded { 0.30 } else { 0.22 }),
                    offset: point(px(0.0), px(0.0)),
                    blur_radius: px(18.0),
                    spread_radius: px(0.0),
                    inset: false,
                },
            ])
            .overflow_hidden()
            .flex()
            .items_center()
            .when(self.dragging, |d| d.cursor_ns_resize())
            .when(!self.dragging, |d| d.cursor_pointer())
            .tooltip(move |window, cx| Tooltip::new(pill_tip).build(window, cx))
            .on_hover(cx.listener(|this, hov, _, cx| {
                if this.hovered != *hov {
                    this.hovered = *hov;
                    this.hover_gen = this.hover_gen.wrapping_add(1);
                    cx.notify();
                }
            }))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, ev: &gpui::MouseDownEvent, _, cx| {
                    cx.stop_propagation();
                    this.dragging = true;
                    this.drag_start_mouse_y = logical(ev.position.y);
                    this.drag_start_top_y = this.top_y;
                    this.drag_moved = false;
                    cx.notify();
                }),
            )
            .child(row);

        let animated_pill = if self.dragging {
            pill_box.w(px(expanded_w)).into_any_element()
        } else if self.hover_gen == 0 && !expanded {
            pill_box.w(px(PILL_COLLAPSED_W)).into_any_element()
        } else {
            let anim_id = ElementId::Name(SharedString::from(format!(
                "call-pill-slide-{}-{}",
                if expanded { "open" } else { "close" },
                self.hover_gen
            )));
            let from_w = if expanded { PILL_COLLAPSED_W } else { expanded_w };
            let to_w = if expanded { expanded_w } else { PILL_COLLAPSED_W };
            pill_box
                .with_animation(
                    anim_id,
                    Animation::new(Duration::from_millis(210)),
                    move |el, delta| {
                        let ease = 1.0 - (1.0 - delta).powi(3);
                        let cur_w = from_w + (to_w - from_w) * ease;
                        el.w(px(cur_w))
                    },
                )
                .into_any_element()
        };

        let anchor = div()
            .absolute()
            .right_0()
            .top(px(self.top_y))
            .child(animated_pill);

        if self.dragging {
            // Lớp bắt chuột toàn cửa sổ trong lúc kéo dọc mép phải để kéo nhanh không bao giờ rớt.
            let st_focus = self.store.clone();
            div()
                .id("call-pill-drag-capture")
                .absolute()
                .inset_0()
                .cursor_ns_resize()
                .on_mouse_move(cx.listener(|this, ev: &MouseMoveEvent, window, cx| {
                    if !this.dragging {
                        return;
                    }
                    let dy = logical(ev.position.y) - this.drag_start_mouse_y;
                    if dy.abs() > 4.0 {
                        this.drag_moved = true;
                    }
                    let vp_h = logical(window.viewport_size().height).max(300.0);
                    let max_y = (vp_h - 68.0).max(68.0);
                    this.top_y = (this.drag_start_top_y + dy).clamp(12.0, max_y);
                    cx.notify();
                }))
                .on_mouse_up(
                    MouseButton::Left,
                    cx.listener(move |this, _ev: &MouseUpEvent, _, cx| {
                        let was_click = this.dragging && !this.drag_moved;
                        this.dragging = false;
                        this.drag_moved = false;
                        if was_click {
                            st_focus.update(cx, |s, cx| {
                                if is_group {
                                    if let Some(g) = s.group_call.as_mut() {
                                        g.minimized = false;
                                    }
                                } else if let Some(c) = s.call_state.as_mut() {
                                    c.minimized = false;
                                }
                                s.emit_active_call_window(cx);
                                cx.notify();
                            });
                            crate::ui::active_call_window::focus_window(cx);
                        }
                        cx.notify();
                    }),
                )
                .child(anchor)
                .into_any_element()
        } else {
            anchor.into_any_element()
        }
    }
}

fn bar_pill_btn(
    id: &'static str,
    ico: IconKind,
    active_off: bool,
    danger: bool,
    on_click: impl Fn(&mut Window, &mut App) + 'static,
) -> AnyElement {
    let (bg, hover_bg, fg) = if danger {
        (hex(0xe53945), hex(0xf0525e), hex(0xffffff))
    } else if active_off {
        (hexa(0xf05d67, 0.25), hexa(0xf05d67, 0.36), hex(0xffb4ba))
    } else {
        (hexa(0xffffff, 0.14), hexa(0xffffff, 0.24), hex(0xffffff))
    };

    div()
        .id(id)
        .size(px(30.0))
        .rounded_full()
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
        .child(icon(ico, 15.0, fg))
        .into_any_element()
}

fn render_incoming_1v1_bar(
    store: &Entity<AppStore>,
    call: &CallUi,
    lang: Lang,
    pal: Palette,
    cx: &mut App,
) -> AnyElement {
    let av = render_avatar(store, &call.avatar, &call.name, 32.0, false, pal, cx);
    let sub = if call.video {
        t(lang, "Cuộc gọi video đến · Đang đổ chuông…", "Incoming video call · Ringing…")
    } else {
        t(lang, "Cuộc gọi thoại đến · Đang đổ chuông…", "Incoming voice call · Ringing…")
    };

    let st_acc = store.clone();
    let st_nocam = store.clone();
    let st_dec = store.clone();

    let mut controls = div().flex().items_center().gap(px(6.0)).flex_shrink_0();
    if call.video {
        controls = controls.child(bar_pill_btn(
            "callbar-inc-nocam",
            IconKind::CameraOff,
            false,
            false,
            move |_, cx| call_actions::call_accept_opts(st_nocam.clone(), true, cx),
        ));
    }
    controls = controls
        .child(
            div()
                .id("callbar-inc-accept")
                .px(px(12.0))
                .py(px(5.0))
                .rounded_full()
                .bg(hex(0x16a34a))
                .hover(|s| s.bg(hex(0x22c55e)))
                .text_color(hex(0xffffff))
                .text_size(px(12.5))
                .font_weight(FontWeight::SEMIBOLD)
                .flex()
                .items_center()
                .gap(px(5.0))
                .cursor_pointer()
                .on_click(move |_, _, cx| {
                    cx.stop_propagation();
                    call_actions::call_accept(st_acc.clone(), cx);
                })
                .child(icon(
                    if call.video {
                        IconKind::Video
                    } else {
                        IconKind::Phone
                    },
                    14.0,
                    hex(0xffffff),
                ))
                .child(t(lang, "Trả lời", "Answer")),
        )
        .child(bar_pill_btn(
            "callbar-inc-decline",
            IconKind::PhoneOff,
            false,
            true,
            move |_, cx| call_actions::call_decline(st_dec.clone(), cx),
        ));

    div()
        .id("call-bar-incoming-1v1")
        .w_full()
        .px(px(14.0))
        .py(px(8.0))
        .bg(hex(0x0f2544))
        .border_b_1()
        .border_color(hexa(0x60a8ff, 0.35))
        .flex()
        .items_center()
        .justify_between()
        .gap(px(12.0))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(10.0))
                .min_w_0()
                .child(av)
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .min_w_0()
                        .child(
                            div()
                                .text_size(px(13.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(hex(0xffffff))
                                .truncate()
                                .child(call.name.clone()),
                        )
                        .child(
                            div()
                                .text_size(px(11.5))
                                .text_color(hex(0x9ec5fe))
                                .truncate()
                                .child(sub),
                        ),
                ),
        )
        .child(controls)
        .into_any_element()
}

fn render_incoming_group_bar(
    store: &Entity<AppStore>,
    grp: &GroupUi,
    lang: Lang,
    pal: Palette,
    cx: &mut App,
) -> AnyElement {
    let av = render_avatar(store, &grp.avatar, &grp.name, 32.0, false, pal, cx);
    let sub = if grp.video {
        t(
            lang,
            "Cuộc gọi video nhóm đến · Đang đổ chuông…",
            "Incoming group video call · Ringing…",
        )
    } else {
        t(
            lang,
            "Cuộc gọi nhóm đến · Đang đổ chuông…",
            "Incoming group call · Ringing…",
        )
    };

    let st_acc = store.clone();
    let st_dec = store.clone();

    div()
        .id("call-bar-incoming-grp")
        .w_full()
        .px(px(14.0))
        .py(px(8.0))
        .bg(hex(0x0f2544))
        .border_b_1()
        .border_color(hexa(0x60a8ff, 0.35))
        .flex()
        .items_center()
        .justify_between()
        .gap(px(12.0))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(10.0))
                .min_w_0()
                .child(av)
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .min_w_0()
                        .child(
                            div()
                                .text_size(px(13.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(hex(0xffffff))
                                .truncate()
                                .child(grp.name.clone()),
                        )
                        .child(
                            div()
                                .text_size(px(11.5))
                                .text_color(hex(0x9ec5fe))
                                .truncate()
                                .child(sub),
                        ),
                ),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(6.0))
                .flex_shrink_0()
                .child(
                    div()
                        .id("callbar-ginc-accept")
                        .px(px(12.0))
                        .py(px(5.0))
                        .rounded_full()
                        .bg(hex(0x16a34a))
                        .hover(|s| s.bg(hex(0x22c55e)))
                        .text_color(hex(0xffffff))
                        .text_size(px(12.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .flex()
                        .items_center()
                        .gap(px(5.0))
                        .cursor_pointer()
                        .on_click(move |_, _, cx| {
                            cx.stop_propagation();
                            call_actions::group_accept(st_acc.clone(), cx);
                        })
                        .child(icon(IconKind::Video, 14.0, hex(0xffffff)))
                        .child(t(lang, "Tham gia", "Join")),
                )
                .child(bar_pill_btn(
                    "callbar-ginc-decline",
                    IconKind::PhoneOff,
                    false,
                    true,
                    move |_, cx| call_actions::group_decline(st_dec.clone(), cx),
                )),
        )
        .into_any_element()
}

#[allow(dead_code)]
fn render_active_1v1_bar(
    store: &Entity<AppStore>,
    call: &CallUi,
    lang: Lang,
    pal: Palette,
    cx: &mut App,
) -> AnyElement {
    let av = render_avatar(store, &call.avatar, &call.name, 30.0, false, pal, cx);
    let dur = elapsed_label(call.started_ms);
    let state_txt = match call.state.as_str() {
        "calling" => t(lang, "Đang gọi…", "Calling…"),
        "connecting" => t(lang, "Đang kết nối…", "Connecting…"),
        "connected" => t(lang, "Đang gọi", "In call"),
        other => other,
    };
    let sub = if dur.is_empty() {
        state_txt.to_string()
    } else {
        format!("{state_txt} · {dur}")
    };

    let st_focus = store.clone();
    let st_expand = store.clone();
    let st_mute = store.clone();
    let st_spk = store.clone();
    let st_cam = store.clone();
    let st_end = store.clone();
    let show_cam = call.video || call.cam_on;

    let mut ctrls = div()
        .flex()
        .items_center()
        .gap(px(6.0))
        .flex_shrink_0()
        .child(bar_pill_btn(
            "callbar-1v1-mute",
            if call.muted {
                IconKind::MicOff
            } else {
                IconKind::Mic
            },
            call.muted,
            false,
            move |_, cx| call_actions::call_toggle_mute(st_mute.clone(), cx),
        ))
        .child(bar_pill_btn(
            "callbar-1v1-spk",
            if call.speaker_off {
                IconKind::VolumeOff
            } else {
                IconKind::Volume
            },
            call.speaker_off,
            false,
            move |_, cx| call_actions::call_toggle_speaker(st_spk.clone(), cx),
        ));

    if show_cam {
        ctrls = ctrls.child(bar_pill_btn(
            "callbar-1v1-cam",
            if call.cam_on {
                IconKind::Video
            } else {
                IconKind::CameraOff
            },
            !call.cam_on,
            false,
            move |_, cx| call_actions::call_toggle_camera(st_cam.clone(), cx),
        ));
    }

    ctrls = ctrls
        .child(bar_pill_btn(
            "callbar-1v1-expand",
            IconKind::Maximize,
            false,
            false,
            move |_, cx| {
                st_expand.update(cx, |s, cx| {
                    if let Some(c) = s.call_state.as_mut() {
                        c.minimized = false;
                    }
                    s.emit_active_call_window(cx);
                    cx.notify();
                });
                crate::ui::active_call_window::focus_window(cx);
            },
        ))
        .child(bar_pill_btn(
            "callbar-1v1-end",
            IconKind::PhoneOff,
            false,
            true,
            move |_, cx| call_actions::call_hangup(st_end.clone(), cx),
        ));

    div()
        .id("call-bar-active-1v1")
        .w_full()
        .px(px(14.0))
        .py(px(7.0))
        .bg(hex(0x0d281f))
        .border_b_1()
        .border_color(hexa(0x22c55e, 0.35))
        .flex()
        .items_center()
        .justify_between()
        .gap(px(12.0))
        .child(
            div()
                .id("call-bar-1v1-focus-area")
                .flex_1()
                .min_w_0()
                .flex()
                .items_center()
                .gap(px(10.0))
                .cursor_pointer()
                .on_click(move |_, _, cx| {
                    st_focus.update(cx, |s, cx| {
                        if let Some(c) = s.call_state.as_mut() {
                            c.minimized = false;
                        }
                        s.emit_active_call_window(cx);
                        cx.notify();
                    });
                    crate::ui::active_call_window::focus_window(cx);
                })
                .child(div().size(px(8.0)).rounded_full().bg(hex(0x22c55e)).flex_shrink_0())
                .child(av)
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .min_w_0()
                        .child(
                            div()
                                .text_size(px(13.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(hex(0xffffff))
                                .truncate()
                                .child(call.name.clone()),
                        )
                        .child(
                            div()
                                .text_size(px(11.5))
                                .text_color(hex(0x86efac))
                                .truncate()
                                .child(sub),
                        ),
                ),
        )
        .child(ctrls)
        .into_any_element()
}

#[allow(dead_code)]
fn render_active_group_bar(
    store: &Entity<AppStore>,
    grp: &GroupUi,
    lang: Lang,
    pal: Palette,
    cx: &mut App,
) -> AnyElement {
    let av = render_avatar(store, &grp.avatar, &grp.name, 30.0, false, pal, cx);
    let dur = elapsed_label(grp.started_ms);
    let active_cnt = grp
        .members
        .iter()
        .filter(|m| m.me || !matches!(m.call_state, 0 | 4))
        .count()
        .max(grp.count.max(0) as usize);

    let count_lbl = if active_cnt > 0 {
        if lang.is_en() {
            if active_cnt == 1 {
                "1 participant".to_string()
            } else {
                format!("{active_cnt} participants")
            }
        } else {
            format!("{active_cnt} người")
        }
    } else {
        t(lang, "Cuộc gọi nhóm", "Group call").to_string()
    };
    let sub = if dur.is_empty() {
        count_lbl
    } else {
        format!("{count_lbl} · {dur}")
    };

    let st_focus = store.clone();
    let st_expand = store.clone();
    let st_inv = store.clone();
    let st_mute = store.clone();
    let st_spk = store.clone();
    let st_cam = store.clone();
    let st_end = store.clone();

    div()
        .id("call-bar-active-grp")
        .w_full()
        .px(px(14.0))
        .py(px(7.0))
        .bg(hex(0x0d281f))
        .border_b_1()
        .border_color(hexa(0x22c55e, 0.35))
        .flex()
        .items_center()
        .justify_between()
        .gap(px(12.0))
        .child(
            div()
                .id("call-bar-grp-focus-area")
                .flex_1()
                .min_w_0()
                .flex()
                .items_center()
                .gap(px(10.0))
                .cursor_pointer()
                .on_click(move |_, _, cx| {
                    st_focus.update(cx, |s, cx| {
                        if let Some(g) = s.group_call.as_mut() {
                            g.minimized = false;
                        }
                        s.emit_active_call_window(cx);
                        cx.notify();
                    });
                    crate::ui::active_call_window::focus_window(cx);
                })
                .child(div().size(px(8.0)).rounded_full().bg(hex(0x22c55e)).flex_shrink_0())
                .child(av)
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .min_w_0()
                        .child(
                            div()
                                .text_size(px(13.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(hex(0xffffff))
                                .truncate()
                                .child(grp.name.clone()),
                        )
                        .child(
                            div()
                                .text_size(px(11.5))
                                .text_color(hex(0x86efac))
                                .truncate()
                                .child(sub),
                        ),
                ),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(6.0))
                .flex_shrink_0()
                .child(bar_pill_btn(
                    "callbar-grp-invite",
                    IconKind::UserPlus,
                    false,
                    false,
                    move |_, cx| {
                        st_inv.update(cx, |s, cx| {
                            s.group_call_invite_open = true;
                            cx.notify();
                        });
                        social_actions::load_info_now(st_inv.clone(), cx);
                    },
                ))
                .child(bar_pill_btn(
                    "callbar-grp-mute",
                    if grp.muted {
                        IconKind::MicOff
                    } else {
                        IconKind::Mic
                    },
                    grp.muted,
                    false,
                    move |_, cx| call_actions::group_toggle_mute(st_mute.clone(), cx),
                ))
                .child(bar_pill_btn(
                    "callbar-grp-spk",
                    if grp.speaker_off {
                        IconKind::VolumeOff
                    } else {
                        IconKind::Volume
                    },
                    grp.speaker_off,
                    false,
                    move |_, cx| call_actions::group_toggle_speaker(st_spk.clone(), cx),
                ))
                .child(bar_pill_btn(
                    "callbar-grp-cam",
                    if grp.cam_on {
                        IconKind::Video
                    } else {
                        IconKind::CameraOff
                    },
                    !grp.cam_on,
                    false,
                    move |_, cx| call_actions::group_toggle_camera(st_cam.clone(), cx),
                ))
                .child(bar_pill_btn(
                    "callbar-grp-expand",
                    IconKind::Maximize,
                    false,
                    false,
                    move |_, cx| {
                        st_expand.update(cx, |s, cx| {
                            if let Some(g) = s.group_call.as_mut() {
                                g.minimized = false;
                            }
                            s.emit_active_call_window(cx);
                            cx.notify();
                        });
                        crate::ui::active_call_window::focus_window(cx);
                    },
                ))
                .child(bar_pill_btn(
                    "callbar-grp-end",
                    IconKind::PhoneOff,
                    false,
                    true,
                    move |_, cx| call_actions::group_hangup(st_end.clone(), cx),
                )),
        )
        .into_any_element()
}

// ---------------------------------------------------------------------------
// Modal chọn thành viên trước khi bắt đầu cuộc gọi nhóm (`GroupCallPickModalView`)
// ---------------------------------------------------------------------------

pub struct GroupCallPickModalView {
    store: Entity<AppStore>,
    search_input: Entity<InputState>,
    selected: HashSet<String>,
    video_mode: bool,
    was_open: bool,
    auto_selected_gid: String,
    last_search_query: String,
    last_lang: Lang,
    _subscriptions: Vec<Subscription>,
}

impl GroupCallPickModalView {
    pub fn new(store: Entity<AppStore>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let lang = store.read(cx).lang();
        let search_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(t(lang, "Tìm thành viên…", "Search members…"))
        });

        let mut subs = Vec::new();
        subs.push(cx.observe(&store, |this, store, cx| {
            if !store.read(cx).group_call_pick_open {
                this.was_open = false;
                this.auto_selected_gid.clear();
                this.selected.clear();
                this.last_search_query.clear();
            }
            cx.notify();
        }));
        subs.push(
            cx.subscribe_in(&search_input, window, |_this, _inp, _ev: &InputEvent, _w, cx| {
                cx.notify();
            }),
        );
        subs.push(cx.observe(&search_input, |this, inp, cx| {
            let cur = inp.read(cx).value().to_string();
            if cur != this.last_search_query {
                this.last_search_query = cur;
                cx.notify();
            }
        }));

        Self {
            store,
            search_input,
            selected: HashSet::new(),
            video_mode: true,
            was_open: false,
            auto_selected_gid: String::new(),
            last_search_query: String::new(),
            last_lang: lang,
            _subscriptions: subs,
        }
    }
}

impl Render for GroupCallPickModalView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (open, lang, theme, info, my_uid) = {
            let s = self.store.read(cx);
            (
                s.group_call_pick_open,
                s.lang(),
                s.shell_settings.theme.clone(),
                s.group_info.clone(),
                s.my_uid.clone(),
            )
        };

        if !open {
            self.was_open = false;
            return div().into_any_element();
        }

        if !self.was_open {
            self.was_open = true;
            self.auto_selected_gid.clear();
            self.selected.clear();
            self.video_mode = true;
            self.search_input
                .update(cx, |st, cx| st.set_value("", window, cx));
        }

        if self.last_lang != lang {
            self.last_lang = lang;
            self.search_input.update(cx, |st, cx| {
                st.set_placeholder(t(lang, "Tìm thành viên…", "Search members…"), window, cx);
            });
        }

        let members: Vec<_> = info
            .members
            .iter()
            .filter(|m| !m.uid.trim().is_empty() && m.uid != my_uid)
            .cloned()
            .collect();

        // Mặc định chọn sẵn tối đa 7 thành viên khi thông tin nhóm đã nạp.
        if !members.is_empty() && self.auto_selected_gid != info.id {
            self.auto_selected_gid = info.id.clone();
            self.selected = members.iter().take(7).map(|m| m.uid.clone()).collect();
        }

        let pal = palette(&theme);
        let q = crate::ui::sidebar::fold_vi_search(self.search_input.read(cx).value().trim());
        let filtered: Vec<_> = members
            .into_iter()
            .filter(|m| q.is_empty() || crate::ui::sidebar::fold_vi_search(&m.name).contains(&q))
            .collect();

        let title = if info.name.is_empty() {
            t(lang, "Gọi nhóm", "Group call").to_string()
        } else {
            format!("{} {}", t(lang, "Gọi nhóm", "Group call"), info.name)
        };

        let st_close_bg = self.store.clone();
        let st_close_hdr = self.store.clone();
        let st_close_btn = self.store.clone();

        let mut list = div()
            .id("group-call-pick-list")
            .max_h(px(280.0))
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap(px(4.0));

        if filtered.is_empty() {
            list = list.child(
                div()
                    .py(px(18.0))
                    .text_center()
                    .text_size(px(12.5))
                    .text_color(pal.muted)
                    .child(t(
                        lang,
                        "Đang tải danh sách thành viên nhóm…",
                        "Loading group members…",
                    )),
            );
        } else {
            for m in filtered {
                let is_on = self.selected.contains(&m.uid);
                let uid_toggle = m.uid.clone();
                let uid_key = m.uid.clone();
                let av = render_avatar(&self.store, &m.avatar, &m.name, 30.0, false, pal, cx);
                list = list.child(
                    div()
                        .id(ElementId::Name(SharedString::from(format!(
                            "gcp-row-{uid_key}"
                        ))))
                        .flex()
                        .items_center()
                        .gap(px(10.0))
                        .px(px(10.0))
                        .py(px(7.0))
                        .rounded(px(9.0))
                        .bg(if is_on { pal.accent_soft } else { pal.surface2 })
                        .cursor_pointer()
                        .hover(move |s| {
                            s.bg(if is_on { pal.accent_soft } else { pal.surface3 })
                        })
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if !this.selected.remove(&uid_toggle) {
                                this.selected.insert(uid_toggle.clone());
                            }
                            cx.notify();
                        }))
                        .child(pick_checkbox(is_on, pal))
                        .child(av)
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_size(px(13.5))
                                .text_color(pal.text)
                                .truncate()
                                .child(m.name.clone()),
                        ),
                );
            }
        }

        let can_call = !self.selected.is_empty();
        let video_mode = self.video_mode;

        let mode_row = div()
            .flex()
            .items_center()
            .gap(px(8.0))
            .child(
                div()
                    .id("gcp-mode-video")
                    .flex_1()
                    .flex()
                    .items_center()
                    .justify_center()
                    .gap(px(6.0))
                    .py(px(7.0))
                    .rounded(px(9.0))
                    .bg(if video_mode {
                        pal.accent_soft
                    } else {
                        pal.surface2
                    })
                    .border_1()
                    .border_color(if video_mode { pal.accent } else { pal.border })
                    .text_color(if video_mode {
                        pal.accent_fg
                    } else {
                        pal.text2
                    })
                    .text_size(px(12.5))
                    .font_weight(FontWeight::MEDIUM)
                    .cursor_pointer()
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.video_mode = true;
                        cx.notify();
                    }))
                    .child(icon(
                        IconKind::Video,
                        14.0,
                        if video_mode {
                            pal.accent_fg
                        } else {
                            pal.muted
                        },
                    ))
                    .child(t(lang, "Gọi video", "Video call")),
            )
            .child(
                div()
                    .id("gcp-mode-audio")
                    .flex_1()
                    .flex()
                    .items_center()
                    .justify_center()
                    .gap(px(6.0))
                    .py(px(7.0))
                    .rounded(px(9.0))
                    .bg(if !video_mode {
                        pal.accent_soft
                    } else {
                        pal.surface2
                    })
                    .border_1()
                    .border_color(if !video_mode { pal.accent } else { pal.border })
                    .text_color(if !video_mode {
                        pal.accent_fg
                    } else {
                        pal.text2
                    })
                    .text_size(px(12.5))
                    .font_weight(FontWeight::MEDIUM)
                    .cursor_pointer()
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.video_mode = false;
                        cx.notify();
                    }))
                    .child(icon(
                        IconKind::Phone,
                        14.0,
                        if !video_mode {
                            pal.accent_fg
                        } else {
                            pal.muted
                        },
                    ))
                    .child(t(lang, "Gọi thoại", "Voice call")),
            );

        let dialog = div()
            .w(px(420.0))
            .max_w(px(460.0))
            .rounded(px(16.0))
            .bg(pal.surface)
            .border_1()
            .border_color(pal.border_strong)
            .shadow_lg()
            .flex()
            .flex_col()
            .child(modal_header(title, pal, move |_, cx| {
                st_close_hdr.update(cx, |s, cx| {
                    s.group_call_pick_open = false;
                    cx.notify();
                });
            }))
            .child(
                div()
                    .p(px(16.0))
                    .flex()
                    .flex_col()
                    .gap(px(10.0))
                    .child(mode_row)
                    .child(Input::new(&self.search_input).small().cleanable(true))
                    .child(list),
            )
            .child(
                div()
                    .px(px(16.0))
                    .py(px(12.0))
                    .border_t_1()
                    .border_color(pal.border)
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .child(
                        div()
                            .text_size(px(12.0))
                            .text_color(pal.muted)
                            .child(format!(
                                "{} {} {}",
                                t(lang, "Đã chọn", "Selected"),
                                self.selected.len(),
                                t(lang, "thành viên", "members")
                            )),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .child(action_btn(
                                "gcp-cancel",
                                t(lang, "Huỷ", "Cancel"),
                                false,
                                false,
                                pal,
                                move |_, cx| {
                                    st_close_btn.update(cx, |s, cx| {
                                        s.group_call_pick_open = false;
                                        cx.notify();
                                    });
                                },
                            ))
                            .child(
                                div()
                                    .id("gcp-start")
                                    .flex()
                                    .items_center()
                                    .gap(px(6.0))
                                    .px(px(14.0))
                                    .py(px(7.0))
                                    .rounded(px(9.0))
                                    .bg(if can_call { pal.accent } else { pal.surface3 })
                                    .text_color(if can_call {
                                        pal.accent_ink
                                    } else {
                                        pal.muted
                                    })
                                    .text_size(px(13.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .when(can_call, |el| {
                                        el.cursor_pointer()
                                            .hover(move |s| s.bg(pal.accent2))
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                let ids: Vec<String> =
                                                    this.selected.iter().cloned().collect();
                                                let video = this.video_mode;
                                                this.store.update(cx, |s, cx| {
                                                    s.group_call_pick_open = false;
                                                    cx.notify();
                                                });
                                                call_actions::start_group_call_from_pick(
                                                    this.store.clone(),
                                                    video,
                                                    ids,
                                                    cx,
                                                );
                                            }))
                                    })
                                    .child(icon(
                                        if video_mode {
                                            IconKind::Video
                                        } else {
                                            IconKind::Phone
                                        },
                                        14.0,
                                        if can_call { pal.accent_ink } else { pal.muted },
                                    ))
                                    .child(if video_mode {
                                        t(lang, "Gọi video", "Video call")
                                    } else {
                                        t(lang, "Gọi thoại", "Voice call")
                                    }),
                            ),
                    ),
            );

        modal_backdrop(
            "group-call-pick-backdrop",
            pal,
            move |_, cx| {
                st_close_bg.update(cx, |s, cx| {
                    s.group_call_pick_open = false;
                    cx.notify();
                });
            },
            dialog,
        )
    }
}

// ---------------------------------------------------------------------------
// Modal mời thêm thành viên vào cuộc gọi nhóm đang diễn ra (`GroupCallInviteModalView`)
// ---------------------------------------------------------------------------

pub struct GroupCallInviteModalView {
    store: Entity<AppStore>,
    search_input: Entity<InputState>,
    selected: HashSet<String>,
    was_open: bool,
    last_search_query: String,
    last_lang: Lang,
    _subscriptions: Vec<Subscription>,
}

impl GroupCallInviteModalView {
    pub fn new(store: Entity<AppStore>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let lang = store.read(cx).lang();
        let search_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(t(lang, "Tìm thành viên…", "Search members…"))
        });

        let mut subs = Vec::new();
        subs.push(cx.observe(&store, |this, store, cx| {
            if !store.read(cx).group_call_invite_open {
                this.was_open = false;
                this.selected.clear();
                this.last_search_query.clear();
            }
            cx.notify();
        }));
        subs.push(
            cx.subscribe_in(&search_input, window, |_this, _inp, _ev: &InputEvent, _w, cx| {
                cx.notify();
            }),
        );
        subs.push(cx.observe(&search_input, |this, inp, cx| {
            let cur = inp.read(cx).value().to_string();
            if cur != this.last_search_query {
                this.last_search_query = cur;
                cx.notify();
            }
        }));

        Self {
            store,
            search_input,
            selected: HashSet::new(),
            was_open: false,
            last_search_query: String::new(),
            last_lang: lang,
            _subscriptions: subs,
        }
    }
}

impl Render for GroupCallInviteModalView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (open, lang, theme, members, in_call) = {
            let s = self.store.read(cx);
            let in_call: HashSet<String> = s
                .group_call
                .as_ref()
                .map(|g| g.members.iter().map(|m| m.id.clone()).collect())
                .unwrap_or_default();
            (
                s.group_call_invite_open,
                s.lang(),
                s.shell_settings.theme.clone(),
                s.group_info.members.clone(),
                in_call,
            )
        };

        if !open {
            self.was_open = false;
            return div().into_any_element();
        }

        if !self.was_open {
            self.was_open = true;
            self.selected.clear();
            self.search_input
                .update(cx, |st, cx| st.set_value("", window, cx));
        }

        if self.last_lang != lang {
            self.last_lang = lang;
            self.search_input.update(cx, |st, cx| {
                st.set_placeholder(t(lang, "Tìm thành viên…", "Search members…"), window, cx);
            });
        }

        let pal = palette(&theme);
        let q = crate::ui::sidebar::fold_vi_search(self.search_input.read(cx).value().trim());
        let options: Vec<_> = members
            .into_iter()
            .filter(|m| !in_call.contains(&m.uid) && !in_call.contains(&m.global))
            .filter(|m| q.is_empty() || crate::ui::sidebar::fold_vi_search(&m.name).contains(&q))
            .collect();

        let st_close_bg = self.store.clone();
        let st_close_hdr = self.store.clone();
        let st_close_btn = self.store.clone();

        let mut list = div()
            .id("group-call-invite-list")
            .max_h(px(280.0))
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap(px(4.0));

        if options.is_empty() {
            list = list.child(
                div()
                    .py(px(18.0))
                    .text_center()
                    .text_size(px(12.5))
                    .text_color(pal.muted)
                    .child(t(
                        lang,
                        "Tất cả thành viên đã ở trong cuộc gọi.",
                        "All members are already in the call.",
                    )),
            );
        } else {
            for m in options {
                let is_on = self.selected.contains(&m.uid);
                let uid_toggle = m.uid.clone();
                let uid_key = m.uid.clone();
                let av = render_avatar(&self.store, &m.avatar, &m.name, 30.0, false, pal, cx);
                list = list.child(
                    div()
                        .id(ElementId::Name(SharedString::from(format!(
                            "gci-row-{uid_key}"
                        ))))
                        .flex()
                        .items_center()
                        .gap(px(10.0))
                        .px(px(10.0))
                        .py(px(7.0))
                        .rounded(px(9.0))
                        .bg(if is_on { pal.accent_soft } else { pal.surface2 })
                        .cursor_pointer()
                        .hover(move |s| {
                            s.bg(if is_on { pal.accent_soft } else { pal.surface3 })
                        })
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if !this.selected.remove(&uid_toggle) {
                                this.selected.insert(uid_toggle.clone());
                            }
                            cx.notify();
                        }))
                        .child(pick_checkbox(is_on, pal))
                        .child(av)
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_size(px(13.5))
                                .text_color(pal.text)
                                .truncate()
                                .child(m.name.clone()),
                        ),
                );
            }
        }

        let can_invite = !self.selected.is_empty();
        let dialog = div()
            .w(px(420.0))
            .max_w(px(460.0))
            .rounded(px(16.0))
            .bg(pal.surface)
            .border_1()
            .border_color(pal.border_strong)
            .shadow_lg()
            .flex()
            .flex_col()
            .child(modal_header(
                t(lang, "Mời vào cuộc gọi nhóm", "Invite to group call"),
                pal,
                move |_, cx| {
                    st_close_hdr.update(cx, |s, cx| {
                        s.group_call_invite_open = false;
                        cx.notify();
                    });
                },
            ))
            .child(
                div()
                    .p(px(16.0))
                    .flex()
                    .flex_col()
                    .gap(px(10.0))
                    .child(Input::new(&self.search_input).small().cleanable(true))
                    .child(list),
            )
            .child(
                div()
                    .px(px(16.0))
                    .py(px(12.0))
                    .border_t_1()
                    .border_color(pal.border)
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .child(
                        div()
                            .text_size(px(12.0))
                            .text_color(pal.muted)
                            .child(format!(
                                "{} {} {}",
                                t(lang, "Đã chọn", "Selected"),
                                self.selected.len(),
                                t(lang, "người", "people")
                            )),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .child(action_btn(
                                "gci-cancel",
                                t(lang, "Huỷ", "Cancel"),
                                false,
                                false,
                                pal,
                                move |_, cx| {
                                    st_close_btn.update(cx, |s, cx| {
                                        s.group_call_invite_open = false;
                                        cx.notify();
                                    });
                                },
                            ))
                            .child(
                                div()
                                    .id("gci-submit")
                                    .px(px(14.0))
                                    .py(px(7.0))
                                    .rounded(px(9.0))
                                    .bg(if can_invite {
                                        pal.accent
                                    } else {
                                        pal.surface3
                                    })
                                    .text_color(if can_invite {
                                        pal.accent_ink
                                    } else {
                                        pal.muted
                                    })
                                    .text_size(px(13.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .when(can_invite, |el| {
                                        el.cursor_pointer()
                                            .hover(move |s| s.bg(pal.accent2))
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                let ids: Vec<String> =
                                                    this.selected.iter().cloned().collect();
                                                if ids.is_empty() {
                                                    return;
                                                }
                                                this.store.update(cx, |s, cx| {
                                                    s.group_call_invite_open = false;
                                                    cx.notify();
                                                });
                                                call_actions::group_invite_call_members(
                                                    this.store.clone(),
                                                    ids,
                                                    cx,
                                                );
                                            }))
                                    })
                                    .child(t(lang, "Mời vào cuộc gọi", "Invite to call")),
                            ),
                    ),
            );

        modal_backdrop(
            "group-call-invite-backdrop",
            pal,
            move |_, cx| {
                st_close_bg.update(cx, |s, cx| {
                    s.group_call_invite_open = false;
                    cx.notify();
                });
            },
            dialog,
        )
    }
}

fn pick_checkbox(checked: bool, pal: Palette) -> AnyElement {
    div()
        .size(px(18.0))
        .rounded(px(5.0))
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_center()
        .bg(if checked { pal.accent } else { hexa(0, 0.0) })
        .border_1()
        .border_color(if checked { pal.accent } else { pal.border_strong })
        .when(checked, |el| el.child(icon(IconKind::Check, 11.0, hex(0xffffff))))
        .into_any_element()
}
