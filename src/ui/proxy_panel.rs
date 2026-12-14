//! Ô cấu hình proxy, dùng ở màn đăng nhập (lớp phủ) và tab Cài đặt → Hệ thống.

use gpui::prelude::*;
use gpui::{div, px, Context, Entity, FontWeight, Window};
use gpui_component::input::{Input, InputState};
use zalo_core::proxy;

use crate::app::{AppEvent, AppStore};
use crate::i18n::t;
use crate::system::proxy_store;
use crate::ui::common::action_btn;
use crate::ui::theme::palette;

pub struct ProxyPanelView {
    store: Entity<AppStore>,
    input: Entity<InputState>,
    /// `true`: hiển thị dạng nút nhỏ + lớp phủ (màn đăng nhập).
    overlay: bool,
    open: bool,
    message: Option<(bool, String)>,
}

impl ProxyPanelView {
    pub fn new(
        store: Entity<AppStore>,
        overlay: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let input = cx.new(|cx| {
            InputState::new(window, cx)
                .masked(true)
                .placeholder("socks5://user:pass@host:port")
        });
        Self { store, input, overlay, open: false, message: None }
    }

    fn save(&mut self, disable: bool, window: &mut Window, cx: &mut Context<Self>) {
        let lang = self.store.read(cx).lang();
        let raw = self.input.read(cx).value().trim().to_string();
        let value = if disable {
            None
        } else {
            match proxy::ProxyConfig::parse(&raw) {
                Ok(c) => Some(c.url()),
                Err(e) => {
                    self.message = Some((true, e));
                    cx.notify();
                    return;
                }
            }
        };
        self.message = Some(match proxy_store::save(value.as_deref()) {
            Ok(()) => {
                self.input.update(cx, |i, cx| i.set_value("", window, cx));
                (
                    false,
                    t(
                        lang,
                        "Đã lưu. Thoát và mở lại Zalux để áp dụng.",
                        "Saved. Quit and reopen Zalux to apply.",
                    )
                    .to_string(),
                )
            }
            Err(e) => (true, e.to_string()),
        });
        cx.notify();
    }
}

impl Render for ProxyPanelView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (lang, theme) = {
            let s = self.store.read(cx);
            (s.lang(), s.shell_settings.theme.clone())
        };
        let pal = palette(&theme);
        let status = match proxy::status() {
            None => t(lang, "Đang chạy: kết nối trực tiếp", "Active: direct connection").to_string(),
            Some(Ok(url)) => format!("{} {url}", t(lang, "Đang chạy qua:", "Active proxy:")),
            Some(Err(e)) => format!("{} {e}", t(lang, "Cấu hình sai:", "Invalid config:")),
        };

        if self.overlay && !self.open {
            let this = cx.entity();
            return div()
                .absolute()
                .bottom(px(10.0))
                .right(px(12.0))
                .child(action_btn(
                    "proxy-open",
                    if proxy::is_configured() { "Proxy ✓" } else { "Proxy" },
                    false,
                    false,
                    pal,
                    move |_, cx| {
                        this.update(cx, |v, cx| {
                            v.open = true;
                            cx.notify();
                        })
                    },
                ))
                .into_any_element();
        }

        let small = |text: String| {
            div()
                .text_size(px(11.5))
                .text_color(pal.muted)
                .whitespace_normal()
                .child(text)
        };
        let (save_view, off_view) = (cx.entity(), cx.entity());
        let quit_store = self.store.clone();
        let mut buttons = div()
            .flex()
            .flex_wrap()
            .gap(px(8.0))
            .child(action_btn(
                "proxy-save",
                t(lang, "Lưu", "Save"),
                true,
                false,
                pal,
                move |window, cx| save_view.update(cx, |v, cx| v.save(false, window, cx)),
            ))
            .child(action_btn(
                "proxy-off",
                t(lang, "Tắt proxy", "Disable"),
                false,
                false,
                pal,
                move |window, cx| off_view.update(cx, |v, cx| v.save(true, window, cx)),
            ))
            .child(action_btn(
                "proxy-quit",
                t(lang, "Thoát Zalux", "Quit Zalux"),
                false,
                false,
                pal,
                move |_, cx| quit_store.update(cx, |_, cx| cx.emit(AppEvent::QuitApp)),
            ));
        if self.overlay {
            let this = cx.entity();
            buttons = buttons.child(action_btn(
                "proxy-close",
                t(lang, "Đóng", "Close"),
                false,
                false,
                pal,
                move |_, cx| {
                    this.update(cx, |v, cx| {
                        v.open = false;
                        cx.notify();
                    })
                },
            ));
        }

        let mut card = div()
            .w_full()
            .p(px(14.0))
            .rounded(px(12.0))
            .bg(pal.surface)
            .border_1()
            .border_color(pal.border_strong)
            .flex()
            .flex_col()
            .gap(px(8.0))
            .child(
                div()
                    .text_size(px(13.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(pal.text)
                    .child(t(lang, "Proxy (HTTP hoặc SOCKS5)", "Proxy (HTTP or SOCKS5)")),
            )
            .child(small(status))
            .child(Input::new(&self.input).mask_toggle())
            .child(small(
                t(
                    lang,
                    "Khi bật proxy, gọi thoại/video bị tắt để không lộ IP thật. Mật khẩu proxy được lưu trong tệp chỉ tài khoản của bạn đọc được, không mã hoá.",
                    "Voice/video calls are disabled while a proxy is set. The proxy password is stored unencrypted in a file readable only by your user.",
                )
                .to_string(),
            ))
            .child(buttons);
        if let Some((is_err, msg)) = &self.message {
            card = card.child(
                div()
                    .text_size(px(12.0))
                    .text_color(if *is_err { pal.danger } else { pal.green })
                    .whitespace_normal()
                    .child(msg.clone()),
            );
        }

        if self.overlay {
            div()
                .absolute()
                .inset_0()
                .occlude()
                .bg(pal.bg)
                .flex()
                .items_center()
                .justify_center()
                .p(px(20.0))
                .child(card.max_w(px(360.0)))
                .into_any_element()
        } else {
            card.mb(px(10.0)).into_any_element()
        }
    }
}
