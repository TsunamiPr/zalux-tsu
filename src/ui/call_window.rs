//! Cửa sổ nổi GPUI độc lập cho Cuộc gọi đến (1-1 & Nhóm) — 100% pure GPUI,
//! kết xuất trực tiếp bằng GPU với nền cửa sổ trong suốt:
//! - Cửa sổ trong suốt (`WindowBackgroundAppearance::Transparent`, không bọc `Root` nền đục)
//!   để 4 góc bo tròn `20px` hoàn toàn trong suốt, không còn nền vuông đen phía sau.
//! - Thẻ đứng `328×312` (`328×460` khi mở trả lời nhanh):
//!   - Thanh trên: huy hiệu loại cuộc gọi + nút đóng `×` (`28px`), kéo di chuyển tự do.
//!   - Giữa: avatar tròn `84px` kèm 2 vòng halo xanh dịu nhấp nháy, tên đậm `17px`, `Đang đổ chuông…`.
//!   - Hàng nút chuẩn bản `main`:
//!     - Gọi video 1-1: 3 nút (`Không mở camera` `50px` · `Trả lời video` `54px` xanh lá · `Từ chối` `54px` đỏ).
//!     - Gọi thoại 1-1: 2 nút (`Trả lời` `54px` xanh lá · `Từ chối` `54px` đỏ).
//!     - Gọi nhóm: 2 nút (`Tham gia` `54px` xanh lá · `Từ chối` `54px` đỏ).
//!   - Rê chuột vào nút **Từ chối** (1-1) tự mở danh sách **Từ chối & gửi tin nhắn nhanh**
//!     với độ trễ đóng mượt 220ms khi rời chuột, bấm chọn để từ chối & gửi tin tức thì.

use std::cell::{Cell, RefCell};
use std::time::Duration;

use gpui::prelude::*;
use crate::ui::zoom::px;
use gpui::{
    Animation, AnimationExt as _, App, AsyncApp, BoxShadow, Context, ElementId, Entity,
    FontWeight, MouseButton, SharedString, Subscription, Window, WindowBackgroundAppearance,
    WindowBounds, WindowDecorations, WindowHandle, WindowKind, WindowOptions, div,
    linear_color_stop, linear_gradient, point, size,
};

use crate::app::{AppStore, IncomingPopupState, call_actions};
use crate::i18n::t;
use crate::ui::common::render_avatar;
use crate::ui::icons::{IconKind, icon};
use crate::ui::theme::{hex, hexa, palette};

const POPUP_W: f32 = 348.0;
const CARD_H: f32 = 344.0;
const QR_GAP: f32 = 8.0;
const MAX_QR_ITEMS: usize = 5;

fn qr_popover_height(reply_count: usize) -> f32 {
    let n = reply_count.clamp(1, MAX_QR_ITEMS) as f32;
    // py(10*2) + border(2) + header(22) + n * (item 34 + gap 5) + 14px dự phòng chống cắt đáy
    58.0 + n * 41.0
}

fn incoming_window_height(store: &Entity<AppStore>, popup: &IncomingPopupState, cx: &App) -> f32 {
    #[cfg(not(target_os = "linux"))]
    {
        // Trên Windows/macOS, cửa sổ trong suốt vẫn đổ bóng DWM quanh toàn bộ kích thước HWND:
        // mở đúng chiều cao thẻ chính (`CARD_H`) và chỉ `window.resize()` khi hover mở Nhắn nhanh.
        let _ = (store, popup, cx);
        CARD_H
    }
    #[cfg(target_os = "linux")]
    {
        let s = store.read(cx);
        let count = if !s.shell_settings.quick_reply_enabled {
            0
        } else if !s.shell_settings.quick_replies.is_empty() {
            s.shell_settings.quick_replies.len().min(MAX_QR_ITEMS)
        } else {
            popup.quick_replies.len().min(MAX_QR_ITEMS)
        };
        if count > 0 {
            CARD_H + QR_GAP + qr_popover_height(count)
        } else {
            CARD_H
        }
    }
}

thread_local! {
    static INCOMING_WIN: RefCell<Option<WindowHandle<IncomingCallWindowView>>> = const { RefCell::new(None) };
    static INCOMING_OPENING: Cell<bool> = const { Cell::new(false) };
    static INCOMING_SHOULD_EXIST: Cell<bool> = const { Cell::new(false) };
    static INCOMING_PROGRAMMATIC_CLOSE: Cell<bool> = const { Cell::new(false) };
    static INCOMING_PENDING_POPUP: RefCell<Option<IncomingPopupState>> = const { RefCell::new(None) };
}

/// Kiểm tra cửa sổ nổi cuộc gọi đến có đang mở hay không.
pub fn is_open() -> bool {
    INCOMING_WIN.with(|c| c.borrow().is_some())
}

// ---------------------------------------------------------------------------
// View GPUI cho cửa sổ cuộc gọi đến (`IncomingCallWindowView`)
// ---------------------------------------------------------------------------

pub struct IncomingCallWindowView {
    store: Entity<AppStore>,
    popup: IncomingPopupState,
    show_quick_replies: bool,
    qr_closing: bool,
    qr_anim_gen: u64,
    hover_decline: bool,
    hover_qr: bool,
    qr_leave_gen: u64,
    _store_sub: Subscription,
    _zoom_sub: Subscription,
}

impl IncomingCallWindowView {
    pub fn new(
        store: Entity<AppStore>,
        popup: IncomingPopupState,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let store_sub = cx.observe(&store, |_, _, cx| cx.notify());
        let zoom_sub = cx.subscribe_in(&store, window, |this, store, event, window, cx| {
            if matches!(event, crate::app::AppEvent::ZoomChanged) {
                let height = if this.show_quick_replies {
                    CARD_H + QR_GAP + qr_popover_height(this.current_reply_count(cx))
                } else {
                    incoming_window_height(store, &this.popup, cx)
                };
                window.resize(size(px(POPUP_W), px(height)));
            }
        });
        Self {
            store,
            popup,
            show_quick_replies: false,
            qr_closing: false,
            qr_anim_gen: 0,
            hover_decline: false,
            hover_qr: false,
            qr_leave_gen: 0,
            _store_sub: store_sub,
            _zoom_sub: zoom_sub,
        }
    }

    pub fn set_popup(&mut self, popup: IncomingPopupState, _window: &mut Window, cx: &mut Context<Self>) {
        if self.popup != popup {
            let new_call = self.popup.call_id != popup.call_id;
            self.popup = popup;
            if new_call && (self.show_quick_replies || self.qr_closing) {
                self.show_quick_replies = false;
                self.qr_closing = false;
                self.hover_decline = false;
                self.hover_qr = false;
            }
            cx.notify();
        }
    }

    fn current_reply_count(&self, cx: &App) -> usize {
        let s = self.store.read(cx);
        if !s.shell_settings.quick_reply_enabled {
            0
        } else if !s.shell_settings.quick_replies.is_empty() {
            s.shell_settings.quick_replies.len().min(MAX_QR_ITEMS)
        } else {
            self.popup.quick_replies.len().min(MAX_QR_ITEMS)
        }
    }

    fn set_quick_replies_open(&mut self, open: bool, window: &mut Window, cx: &mut Context<Self>) {
        // Trên Linux giữ nguyên không `window.resize()` để KWin/Wayland không tự căn giữa lại;
        // trên Windows/macOS resize động giữa `CARD_H` và `CARD_H + QR_GAP + qr_h` để không lộ bóng thừa.
        if open {
            if self.show_quick_replies && !self.qr_closing {
                return;
            }
            let cnt = self.current_reply_count(cx);
            if cnt == 0 {
                return;
            }
            #[cfg(not(target_os = "linux"))]
            {
                let h = CARD_H + QR_GAP + qr_popover_height(cnt);
                window.resize(size(px(POPUP_W), px(h)));
            }
            self.show_quick_replies = true;
            self.qr_closing = false;
            self.qr_anim_gen = self.qr_anim_gen.wrapping_add(1);
            cx.notify();
        } else {
            if !self.show_quick_replies || self.qr_closing {
                return;
            }
            self.qr_closing = true;
            let anim_gen = self.qr_anim_gen.wrapping_add(1);
            self.qr_anim_gen = anim_gen;
            cx.notify();
            cx.spawn_in(window, async move |weak, cx| {
                cx.background_executor()
                    .timer(Duration::from_millis(165))
                    .await;
                let _ = weak.update_in(cx, |this, window, cx| {
                    if this.qr_closing && this.qr_anim_gen == anim_gen {
                        this.show_quick_replies = false;
                        this.qr_closing = false;
                        #[cfg(not(target_os = "linux"))]
                        {
                            window.resize(size(px(POPUP_W), px(CARD_H)));
                        }
                        let _ = window;
                        cx.notify();
                    }
                });
            })
            .detach();
        }
    }

    fn on_qr_hover_change(
        &mut self,
        is_decline_btn: bool,
        hovered: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if is_decline_btn {
            self.hover_decline = hovered;
        } else {
            self.hover_qr = hovered;
        }
        if self.hover_decline || self.hover_qr {
            self.qr_leave_gen = self.qr_leave_gen.wrapping_add(1);
            self.set_quick_replies_open(true, window, cx);
        } else {
            let gen = self.qr_leave_gen.wrapping_add(1);
            self.qr_leave_gen = gen;
            cx.spawn_in(window, async move |weak, cx| {
                cx.background_executor()
                    .timer(Duration::from_millis(320))
                    .await;
                let _ = weak.update_in(cx, |this, window, cx| {
                    if this.qr_leave_gen == gen && !this.hover_decline && !this.hover_qr {
                        this.set_quick_replies_open(false, window, cx);
                    }
                });
            })
            .detach();
        }
    }
}

impl Render for IncomingCallWindowView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        super::zoom::sync_rem_size(window, cx);
        let (lang, theme, cfg_qr_enabled, cfg_replies) = {
            let s = self.store.read(cx);
            (
                s.lang(),
                s.shell_settings.theme.clone(),
                s.shell_settings.quick_reply_enabled,
                s.shell_settings.quick_replies.clone(),
            )
        };
        let pal = palette(&theme);
        let p = self.popup.clone();

        let replies: Vec<String> = if !cfg_qr_enabled {
            Vec::new()
        } else if !cfg_replies.is_empty() {
            cfg_replies
        } else {
            p.quick_replies.clone()
        };
        let has_qr = !replies.is_empty();

        let badge_text = if p.is_group {
            if p.video {
                t(lang, "Cuộc gọi video nhóm", "Group video call")
            } else {
                t(lang, "Cuộc gọi nhóm đến", "Incoming group call")
            }
        } else if p.video {
            t(lang, "Cuộc gọi video đến", "Incoming video call")
        } else {
            t(lang, "Cuộc gọi thoại đến", "Incoming voice call")
        };

        let av = render_avatar(&self.store, &p.avatar, &p.name, 84.0, p.is_group, pal, cx);

        let st_close = self.store.clone();
        let is_group_close = p.is_group;

        let st_accept = self.store.clone();
        let is_group_accept = p.is_group;

        let st_nocam = self.store.clone();

        let st_decline = self.store.clone();
        let is_group_decline = p.is_group;

        // Thanh trên cùng (hỗ trợ kéo thả cửa sổ) — khớp 1:1 `.incoming-top` bản `main`
        let top_bar = div()
            .id("inc-win-drag-bar")
            .w_full()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(8.0))
            .cursor_grab()
            .on_mouse_down(MouseButton::Left, |_, window, _| {
                window.start_window_move();
            })
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .px(px(11.0))
                    .py(px(4.0))
                    .rounded_full()
                    .bg(hexa(0xffffff, 0.08))
                    .border_1()
                    .border_color(hexa(0xffffff, 0.12))
                    .child(icon(
                        if p.video {
                            IconKind::Video
                        } else {
                            IconKind::Phone
                        },
                        13.0,
                        hex(0xcfe4ff),
                    ))
                    .child(
                        div()
                            .text_size(px(11.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(hex(0xcfe4ff))
                            .child(badge_text),
                    ),
            )
            .child(
                div()
                    .id("inc-win-close")
                    .size(px(28.0))
                    .rounded_full()
                    .bg(hexa(0xffffff, 0.07))
                    .border_1()
                    .border_color(hexa(0xffffff, 0.10))
                    .hover(|s| s.bg(hexa(0xffffff, 0.18)))
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(move |_, _, cx| {
                        cx.stop_propagation();
                        if is_group_close {
                            call_actions::group_decline(st_close.clone(), cx);
                        } else {
                            call_actions::call_decline(st_close.clone(), cx);
                        }
                    })
                    .child(icon(IconKind::Close, 14.0, hex(0xcfe0f5))),
            );

        // Thân thẻ căn giữa với avatar 84px + 2 vòng halo xanh dịu chuẩn bản `main`
        let caller_block = div()
            .w_full()
            .flex()
            .flex_col()
            .items_center()
            .gap(px(6.0))
            .py(px(2.0))
            .child(
                div()
                    .p(px(5.0))
                    .rounded_full()
                    .bg(hexa(0x2e8fff, 0.14))
                    .with_animation(
                        "inc-caller-halo-outer",
                        Animation::new(Duration::from_millis(1450)).repeat(),
                        |el, delta| {
                            let wave = (delta * std::f32::consts::PI).sin();
                            el.opacity(0.76 + 0.24 * wave)
                        },
                    )
                    .child(
                        div()
                            .p(px(4.0))
                            .rounded_full()
                            .bg(hexa(0x3d9eff, 0.24))
                            .child(av),
                    ),
            )
            .child(
                div()
                    .max_w_full()
                    .px(px(6.0))
                    .pt(px(2.0))
                    .text_size(px(17.0))
                    .font_weight(FontWeight::BOLD)
                    .text_color(hex(0xffffff))
                    .text_center()
                    .truncate()
                    .child(p.name.clone()),
            )
            .child(
                div()
                    .text_size(px(12.5))
                    .text_color(hex(0x8eb7eb))
                    .text_center()
                    .child(t(lang, "Đang đổ chuông…", "Ringing…")),
            );

        // Hàng nút điều khiển cuộc gọi đến:
        // - 1-1 Video: Không mở camera (50px soft) | Trả lời video (54px xanh lá) | Từ chối (54px đỏ, hover mở nhắn nhanh)
        // - 1-1 Thoại: Trả lời (54px xanh lá) | Từ chối (54px đỏ, hover mở nhắn nhanh)
        // - Nhóm: Tham gia (54px xanh lá) | Từ chối (54px đỏ)
        let mut actions = div()
            .w_full()
            .flex()
            .items_start()
            .justify_center()
            .gap(px(22.0));

        if p.video && !p.is_group {
            actions = actions.child(
                div()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(px(6.0))
                    .pt(px(2.0))
                    .child(
                        div()
                            .id("inc-btn-nocam")
                            .size(px(50.0))
                            .rounded_full()
                            .bg(hexa(0xffffff, 0.11))
                            .border_1()
                            .border_color(hexa(0xffffff, 0.16))
                            .hover(|s| s.bg(hexa(0xffffff, 0.22)))
                            .flex()
                            .items_center()
                            .justify_center()
                            .cursor_pointer()
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(move |_, _, cx| {
                                cx.stop_propagation();
                                call_actions::call_accept_opts(st_nocam.clone(), true, cx);
                            })
                            .child(icon(IconKind::CameraOff, 21.0, hex(0xeef5ff))),
                    )
                    .child(
                        div()
                            .text_size(px(11.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(hex(0xb7d2f2))
                            .whitespace_nowrap()
                            .child(t(lang, "Không mở cam", "No camera")),
                    ),
            );
        }

        // Nút Trả lời / Tham gia (54px xanh lá gradient + bóng phát sáng)
        let accept_label = if p.is_group {
            t(lang, "Tham gia", "Join")
        } else if p.video {
            t(lang, "Trả lời video", "Answer video")
        } else {
            t(lang, "Trả lời", "Answer")
        };
        actions = actions.child(
            div()
                .flex()
                .flex_col()
                .items_center()
                .gap(px(6.0))
                .child(
                    div()
                        .id("inc-btn-accept")
                        .size(px(54.0))
                        .rounded_full()
                        .bg(linear_gradient(
                            180.0,
                            linear_color_stop(hex(0x2ee070), 0.0),
                            linear_color_stop(hex(0x15a34a), 1.0),
                        ))
                        .shadow(vec![BoxShadow {
                            color: hexa(0x16a34a, 0.42),
                            offset: point(px(0.0), px(6.0)),
                            blur_radius: px(16.0),
                            spread_radius: px(0.0),
                            inset: false,
                        }])
                        .hover(|s| {
                            s.bg(linear_gradient(
                                180.0,
                                linear_color_stop(hex(0x3df080), 0.0),
                                linear_color_stop(hex(0x19b854), 1.0),
                            ))
                        })
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(move |_, _, cx| {
                            cx.stop_propagation();
                            if is_group_accept {
                                call_actions::group_accept(st_accept.clone(), cx);
                            } else {
                                call_actions::call_accept(st_accept.clone(), cx);
                            }
                        })
                        .child(icon(
                            if p.video {
                                IconKind::Video
                            } else {
                                IconKind::Phone
                            },
                            22.0,
                            hex(0xffffff),
                        )),
                )
                .child(
                    div()
                        .text_size(px(11.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(hex(0xb7d2f2))
                        .whitespace_nowrap()
                        .child(accept_label),
                ),
        );

        // Nút Từ chối (54px đỏ gradient + bóng phát sáng; rê chuột để mở Nhắn nhanh cho cả 1-1 & Nhóm)
        let mut decline_col = div()
            .id("inc-reject-wrap")
            .flex()
            .flex_col()
            .items_center()
            .gap(px(6.0));
        if has_qr {
            decline_col = decline_col
                .on_hover(cx.listener(|this, hovered, window, cx| {
                    this.on_qr_hover_change(true, *hovered, window, cx);
                }))
                .on_mouse_move(cx.listener(|this, _, window, cx| {
                    if !this.hover_decline || !this.show_quick_replies || this.qr_closing {
                        this.on_qr_hover_change(true, true, window, cx);
                    }
                }));
        }
        decline_col = decline_col
            .child(
                div()
                    .id("inc-btn-decline")
                    .size(px(54.0))
                    .rounded_full()
                    .bg(linear_gradient(
                        180.0,
                        linear_color_stop(hex(0xff5663), 0.0),
                        linear_color_stop(hex(0xd92234), 1.0),
                    ))
                    .shadow(vec![BoxShadow {
                        color: hexa(0xd92234, 0.40),
                        offset: point(px(0.0), px(6.0)),
                        blur_radius: px(16.0),
                        spread_radius: px(0.0),
                        inset: false,
                    }])
                    .hover(|s| {
                        s.bg(linear_gradient(
                            180.0,
                            linear_color_stop(hex(0xff6e7a), 0.0),
                            linear_color_stop(hex(0xeb3042), 1.0),
                        ))
                    })
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(move |_, _, cx| {
                        cx.stop_propagation();
                        if is_group_decline {
                            call_actions::group_decline(st_decline.clone(), cx);
                        } else {
                            call_actions::call_decline(st_decline.clone(), cx);
                        }
                    })
                    .child(icon(IconKind::PhoneOff, 22.0, hex(0xffffff))),
            )
            .child(
                div()
                    .text_size(px(11.0))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(hex(0xb7d2f2))
                    .whitespace_nowrap()
                    .child(t(lang, "Từ chối", "Decline")),
            );
        actions = actions.child(decline_col);

        let card = div()
            .w(px(POPUP_W))
            .h(px(CARD_H))
            .flex_shrink_0()
            .px(px(20.0))
            .pt(px(16.0))
            .pb(px(22.0))
            .bg(linear_gradient(
                162.0,
                linear_color_stop(hex(0x142648), 0.0),
                linear_color_stop(hex(0x080f1d), 1.0),
            ))
            .border_1()
            .border_color(hexa(0x76b8ff, 0.36))
            .rounded(px(20.0))
            .overflow_hidden()
            .flex()
            .flex_col()
            .justify_between()
            .gap(px(10.0))
            .child(top_bar)
            .child(caller_block)
            .child(actions);

        let mut stack = div()
            .size_full()
            .font_family(crate::ui::theme::current_ui_font_family())
            .bg(gpui::transparent_black())
            .flex()
            .flex_col()
            .items_start()
            .child(card);
        stack.text_style().font_fallbacks = Some(crate::ui::theme::emoji_font_fallbacks());

        // Popover Từ chối & gửi tin nhắn nhanh tách riêng bên dưới thẻ chính,
        // trượt & mờ mượt 120Hz (thẻ chính giữ nguyên kích thước, không khựng/nhảy bố cục).
        if has_qr && self.show_quick_replies {
            let mut qr_card = div()
                .w(px(POPUP_W))
                .flex_shrink_0()
                .px(px(10.0))
                .py(px(10.0))
                .rounded(px(14.0))
                .bg(hex(0x0e192f))
                .border_1()
                .border_color(hexa(0x76b8ff, 0.34))
                .flex()
                .flex_col()
                .gap(px(5.0))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .px(px(3.0))
                        .pb(px(3.0))
                        .child(icon(IconKind::Chat, 12.0, hex(0x8eb7eb)))
                        .child(
                            div()
                                .text_size(px(10.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(hex(0x8eb7eb))
                                .child(t(
                                    lang,
                                    "Từ chối & gửi tin nhắn nhanh",
                                    "Decline & send quick reply",
                                )),
                        ),
                );

            for (idx, msg) in replies.iter().take(MAX_QR_ITEMS).enumerate() {
                let st_qr = self.store.clone();
                let msg_send = msg.clone();
                qr_card = qr_card.child(
                    div()
                        .id(ElementId::Name(SharedString::from(format!(
                            "inc-qr-item-{idx}"
                        ))))
                        .w_full()
                        .h(px(34.0))
                        .flex_shrink_0()
                        .px(px(11.0))
                        .rounded(px(10.0))
                        .bg(hexa(0xffffff, 0.05))
                        .border_1()
                        .border_color(hexa(0xffffff, 0.08))
                        .hover(|s| {
                            s.bg(hexa(0x3a92ff, 0.24))
                                .border_color(hexa(0x60afff, 0.45))
                        })
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(8.0))
                        .cursor_pointer()
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(move |_, _, cx| {
                            cx.stop_propagation();
                            call_actions::call_decline_with_reply(
                                st_qr.clone(),
                                msg_send.clone(),
                                cx,
                            );
                        })
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_size(px(12.0))
                                .text_color(hex(0xe6f0ff))
                                .child(msg.clone()),
                        )
                        .child(icon(IconKind::Send, 13.0, hex(0x93c5fd))),
                );
            }

            let closing = self.qr_closing;
            let anim_id = ElementId::Name(SharedString::from(format!(
                "inc-qr-anim-{}-{}",
                if closing { "out" } else { "in" },
                self.qr_anim_gen
            )));
            let anim_dur = if closing {
                Duration::from_millis(155)
            } else {
                Duration::from_millis(210)
            };

            // Wrapper cầu nối hover `pt(QR_GAP)` để rê chuột từ nút Từ chối xuống popover không bị rớt hover.
            let qr_bridge = div()
                .id("inc-qr-panel")
                .w(px(POPUP_W))
                .pt(px(QR_GAP))
                .on_hover(cx.listener(|this, hovered, window, cx| {
                    this.on_qr_hover_change(false, *hovered, window, cx);
                }))
                .on_mouse_move(cx.listener(|this, _, window, cx| {
                    if !this.hover_qr {
                        this.on_qr_hover_change(false, true, window, cx);
                    }
                }))
                .child(qr_card.with_animation(
                    anim_id,
                    Animation::new(anim_dur),
                    move |el, delta| {
                        let ease = 1.0 - (1.0 - delta).powi(3);
                        let p = if closing { 1.0 - ease } else { ease };
                        el.opacity(p).mt(px(-10.0 * (1.0 - p)))
                    },
                ));

            stack = stack.child(qr_bridge);
        }

        let _ = window;
        stack
    }
}

// ---------------------------------------------------------------------------
// Trình quản lý vòng đời cửa sổ cuộc gọi đến (`IncomingWindowManager` + `sync_incoming_window`)
// ---------------------------------------------------------------------------

#[derive(Default)]
pub struct IncomingWindowManager {
    pub handle: Option<WindowHandle<IncomingCallWindowView>>,
}

impl IncomingWindowManager {
    pub fn new() -> Self {
        Self { handle: None }
    }

    pub fn sync(
        &mut self,
        store: Entity<AppStore>,
        popup: Option<IncomingPopupState>,
        cx: &mut App,
    ) {
        sync_incoming_window(&mut self.handle, store, popup, cx);
    }

    pub fn is_open(&self) -> bool {
        self.handle.is_some() || is_open()
    }

    pub fn close(&mut self, cx: &mut App) {
        INCOMING_SHOULD_EXIST.with(|f| f.set(false));
        INCOMING_OPENING.with(|f| f.set(false));
        INCOMING_PENDING_POPUP.with(|c| *c.borrow_mut() = None);
        let h = self
            .handle
            .take()
            .or_else(|| INCOMING_WIN.with(|c| c.borrow_mut().take()));
        if let Some(wh) = h {
            INCOMING_PROGRAMMATIC_CLOSE.with(|f| f.set(true));
            let _ = wh.update(cx, |_, window, _| window.remove_window());
            INCOMING_PROGRAMMATIC_CLOSE.with(|f| f.set(false));
        }
    }
}

/// Đồng bộ cửa sổ nổi cuộc gọi đến GPUI (trong suốt 4 góc bo tròn, không dùng `Root` nền đục):
/// - `Some(popup)`: mở cửa sổ nổi `328×312` hoặc cập nhật dữ liệu tại chỗ.
/// - `None`: đóng cửa sổ ngay lập tức một cách an toàn.
pub fn sync_incoming_window(
    handle: &mut Option<WindowHandle<IncomingCallWindowView>>,
    store: Entity<AppStore>,
    popup: Option<IncomingPopupState>,
    cx: &mut App,
) {
    if handle.is_none() {
        if let Some(existing) = INCOMING_WIN.with(|c| *c.borrow()) {
            *handle = Some(existing);
        }
    } else if let Some(h) = *handle {
        INCOMING_WIN.with(|c| {
            if c.borrow().is_none() {
                *c.borrow_mut() = Some(h);
            }
        });
    }

    let Some(popup_state) = popup else {
        INCOMING_SHOULD_EXIST.with(|f| f.set(false));
        INCOMING_OPENING.with(|f| f.set(false));
        INCOMING_PENDING_POPUP.with(|c| *c.borrow_mut() = None);
        let existing = handle
            .take()
            .or_else(|| INCOMING_WIN.with(|c| c.borrow_mut().take()));
        if let Some(wh) = existing {
            INCOMING_PROGRAMMATIC_CLOSE.with(|f| f.set(true));
            let _ = wh.update(cx, |_, window, _| window.remove_window());
            INCOMING_PROGRAMMATIC_CLOSE.with(|f| f.set(false));
        }
        return;
    };

    INCOMING_SHOULD_EXIST.with(|f| f.set(true));
    INCOMING_PENDING_POPUP.with(|c| *c.borrow_mut() = Some(popup_state.clone()));

    if let Some(wh) = *handle {
        let updated = wh.update(cx, |view, window, cx| {
            view.set_popup(popup_state.clone(), window, cx);
        });
        if updated.is_ok() {
            return;
        }
        *handle = None;
        INCOMING_WIN.with(|c| *c.borrow_mut() = None);
    }

    if INCOMING_OPENING.with(|f| f.get()) {
        return;
    }
    INCOMING_OPENING.with(|f| f.set(true));

    let init_h = incoming_window_height(&store, &popup_state, cx);
    let bounds = WindowBounds::centered(None, size(px(POPUP_W), px(init_h)), cx);
    let options = WindowOptions {
        window_bounds: Some(bounds),
        titlebar: None,
        focus: true,
        show: true,
        kind: WindowKind::PopUp,
        is_movable: true,
        is_resizable: false,
        is_minimizable: false,
        window_background: WindowBackgroundAppearance::Transparent,
        window_decorations: Some(WindowDecorations::Client),
        app_id: Some("zalux-r-incoming-call".to_string()),
        ..Default::default()
    };

    let store_open = store.clone();
    let initial_popup = popup_state;
    let open_task = cx.open_window(options, move |window, cx| {
        let store_close = store_open.clone();
        let is_group_close = initial_popup.is_group;
        window.on_window_should_close(cx, move |_window, cx| {
            INCOMING_WIN.with(|c| *c.borrow_mut() = None);
            INCOMING_OPENING.with(|f| f.set(false));
            let prog = INCOMING_PROGRAMMATIC_CLOSE.with(|f| f.get());
            if !prog {
                let still_incoming = {
                    let s = store_close.read(cx);
                    if is_group_close {
                        s.group_call.as_ref().map(|g| g.incoming()).unwrap_or(false)
                    } else {
                        s.call_state
                            .as_ref()
                            .map(|c| c.state == "incoming")
                            .unwrap_or(false)
                    }
                };
                if still_incoming {
                    if is_group_close {
                        call_actions::group_decline(store_close.clone(), cx);
                    } else {
                        call_actions::call_decline(store_close.clone(), cx);
                    }
                }
            }
            true
        });

        cx.new(|cx| IncomingCallWindowView::new(store_open, initial_popup, window, cx))
    });

    cx.spawn(async move |cx: &mut AsyncApp| {
        let res = open_task.await;
        INCOMING_OPENING.with(|f| f.set(false));
        if let Ok(wh) = res {
            let should_exist = INCOMING_SHOULD_EXIST.with(|f| f.get());
            if !should_exist {
                let _ = cx.update(|cx| {
                    INCOMING_PROGRAMMATIC_CLOSE.with(|f| f.set(true));
                    let _ = wh.update(cx, |_, window, _| window.remove_window());
                    INCOMING_PROGRAMMATIC_CLOSE.with(|f| f.set(false));
                });
                return;
            }
            INCOMING_WIN.with(|c| *c.borrow_mut() = Some(wh));
            if let Some(latest) = INCOMING_PENDING_POPUP.with(|c| c.borrow().clone()) {
                let _ = cx.update(|cx| {
                    let _ = wh.update(cx, |view, window, cx| {
                        view.set_popup(latest, window, cx);
                    });
                });
            }
        }
    })
    .detach();
}
