//! Màn hình đăng nhập QR thuần GPUI (400×640).
//!
//! Giao diện đăng nhập mã QR trên GPUI:
//! - Thương hiệu Zalux (`media_cache::zalux_logo()`) + tiêu đề & mô tả song ngữ.
//! - Hiển thị mã QR giải mã trực tiếp từ `data:image/png;base64,...` qua `media_cache::request_image`.
//! - Khung xem trước tài khoản khi người dùng đã quét mã trên điện thoại (`qr_avatar` + `qr_name`).
//! - Trạng thái / thông báo lỗi (`qr_msg` / `qr_err`), nút Huỷ (`cancel_qr`) và Lấy mã mới (`start_qr`).
//! - Chuyển nhanh ngôn ngữ VI / EN ngay trên màn đăng nhập.

use std::sync::Arc;

use gpui::prelude::*;
use crate::ui::zoom::px;
use gpui::{
    AnyElement, App, AsyncApp, Entity, FontWeight, ImageSource, ObjectFit, RenderImage, Window,
    div, img,
};
use serde_json::json;

use crate::app::{AppEvent, AppStore, media_cache, social_actions};
use crate::i18n::{Lang, t};
use crate::system::SystemManager;
use crate::ui::common::{action_btn, render_avatar};
use crate::ui::icons::{IconKind, icon};
use crate::ui::theme::{hex, hexa, palette};

fn decode_qr_image(
    store: &Entity<AppStore>,
    raw: &str,
    cx: &mut App,
) -> Option<Arc<RenderImage>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let src = if trimmed.starts_with("data:image/") {
        trimmed.to_string()
    } else {
        format!("data:image/png;base64,{trimmed}")
    };
    let (tx, rx) = tokio::sync::oneshot::channel::<String>();
    if let Some(hit) = media_cache::request_image(src, 0, 0, move |key| {
        let _ = tx.send(key);
    }) {
        return Some(hit);
    }
    let weak = store.downgrade();
    cx.spawn(async move |cx: &mut AsyncApp| {
        if let Ok(key) = rx.await {
            let _ = weak.update(cx, |s, cx| {
                s.media_cache_rev = s.media_cache_rev.wrapping_add(1);
                cx.emit(AppEvent::MediaCacheUpdated(key));
                cx.notify();
            });
        }
    })
    .detach();
    None
}

/// Dựng toàn bộ màn hình đăng nhập QR (400×640, tự căn giữa khi cửa sổ lớn hơn).
pub fn render_login(store: &Entity<AppStore>, _window: &mut Window, cx: &mut App) -> AnyElement {
    let (lang, theme_name, qr_raw, qr_busy, qr_name, qr_avatar, qr_msg, qr_err) = {
        let s = store.read(cx);
        (
            s.lang(),
            s.shell_settings.theme.clone(),
            s.qr_image.clone(),
            s.qr_busy,
            s.qr_name.clone(),
            s.qr_avatar.clone(),
            s.qr_msg.clone(),
            s.qr_err,
        )
    };
    let pal = palette(&theme_name);
    let has_qr = qr_raw.is_some();
    let qr_render_img = qr_raw
        .as_deref()
        .and_then(|raw| decode_qr_image(store, raw, cx));
    let logo_img = media_cache::zalux_logo();

    // Header thương hiệu Zalux + nút đổi ngôn ngữ gọn góc phải.
    let logo_el: AnyElement = if let Some(logo) = logo_img {
        div()
            .size(px(38.0))
            .rounded(px(10.0))
            .overflow_hidden()
            .bg(pal.surface2)
            .flex_shrink_0()
            .child(
                img(ImageSource::Render(logo))
                    .size(px(38.0))
                    .rounded(px(10.0))
                    .object_fit(ObjectFit::Cover),
            )
            .into_any_element()
    } else {
        div()
            .size(px(38.0))
            .rounded(px(10.0))
            .bg(pal.accent)
            .flex()
            .items_center()
            .justify_center()
            .flex_shrink_0()
            .child(icon(IconKind::Chat, 20.0, pal.accent_ink))
            .into_any_element()
    };

    let next_lang = if lang == Lang::Vi { "en" } else { "vi" };
    let lang_btn_label = if lang == Lang::Vi { "EN" } else { "VI" };
    let st_lang = store.clone();
    let lang_toggle = div()
        .id("login-lang-toggle")
        .px(px(9.0))
        .py(px(4.0))
        .rounded(px(7.0))
        .bg(pal.surface2)
        .border_1()
        .border_color(pal.border)
        .text_size(px(11.5))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(pal.text2)
        .cursor_pointer()
        .hover(move |s| s.bg(pal.surface3))
        .on_click(move |_, _, cx| {
            let next = SystemManager::update_shell_settings(json!({ "lang": next_lang }));
            st_lang.update(cx, |s, cx| {
                s.shell_settings = next;
                cx.notify();
            });
        })
        .child(lang_btn_label);

    let brand_header = div()
        .w_full()
        .flex()
        .items_center()
        .justify_between()
        .gap(px(10.0))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(11.0))
                .child(logo_el)
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(1.0))
                        .child(
                            div()
                                .text_size(px(19.0))
                                .font_weight(FontWeight::BOLD)
                                .text_color(pal.text)
                                .child("Zalux"),
                        )
                        .child(
                            div()
                                .text_size(px(12.0))
                                .text_color(pal.muted)
                                .child(t(
                                    lang,
                                    "Nhắn tin máy tính · thuần Rust",
                                    "Desktop messaging · Pure Rust",
                                )),
                        ),
                ),
        )
        .child(lang_toggle);

    // Khung hiển thị mã QR hoặc trạng thái chờ.
    let qr_inner: AnyElement = if let Some(qr_img) = qr_render_img {
        let mut qr_stack = div()
            .relative()
            .size(px(224.0))
            .rounded(px(16.0))
            .bg(hex(0xffffff))
            .border_1()
            .border_color(pal.border_strong)
            .shadow_md()
            .flex()
            .items_center()
            .justify_center()
            .p(px(12.0))
            .child(
                img(ImageSource::Render(qr_img))
                    .size(px(200.0))
                    .object_fit(ObjectFit::Contain),
            );

        if !qr_avatar.is_empty() || !qr_name.is_empty() {
            let display_name = if qr_name.is_empty() {
                t(lang, "Đã quét mã QR", "QR scanned").to_string()
            } else {
                qr_name.clone()
            };
            qr_stack = qr_stack.child(
                div()
                    .absolute()
                    .bottom(px(8.0))
                    .left(px(8.0))
                    .right(px(8.0))
                    .px(px(10.0))
                    .py(px(7.0))
                    .rounded(px(11.0))
                    .bg(pal.glass)
                    .border_1()
                    .border_color(pal.border_strong)
                    .shadow_md()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(render_avatar(
                        store,
                        &qr_avatar,
                        &display_name,
                        28.0,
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
                                    .text_size(px(12.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(pal.text)
                                    .truncate()
                                    .child(display_name),
                            )
                            .child(
                                div()
                                    .text_size(px(11.0))
                                    .text_color(pal.green)
                                    .child(t(
                                        lang,
                                        "Xác nhận trên điện thoại",
                                        "Confirm on your phone",
                                    )),
                            ),
                    )
                    .child(icon(IconKind::Check, 15.0, pal.green)),
            );
        }

        qr_stack.into_any_element()
    } else {
        let placeholder_text = if qr_busy {
            t(lang, "Đang tạo mã QR…", "Generating QR code…")
        } else {
            t(lang, "Mã QR sẽ hiện ở đây", "QR code will appear here")
        };
        div()
            .size(px(224.0))
            .rounded(px(16.0))
            .bg(pal.surface2)
            .border_1()
            .border_color(pal.border_strong)
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(px(12.0))
            .px(px(18.0))
            .child(
                div()
                    .size(px(44.0))
                    .rounded_full()
                    .bg(pal.accent_soft)
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(icon(
                        if qr_busy {
                            IconKind::Sync
                        } else {
                            IconKind::Refresh
                        },
                        20.0,
                        pal.accent_fg,
                    )),
            )
            .child(
                div()
                    .text_size(px(12.5))
                    .text_color(pal.muted)
                    .text_center()
                    .child(placeholder_text),
            )
            .into_any_element()
    };

    // Dòng trạng thái / lỗi.
    let status_text = if qr_msg.trim().is_empty() {
        if has_qr {
            t(
                lang,
                "Quét mã bằng Zalo trên điện thoại",
                "Scan the QR code with Zalo on your phone",
            )
            .to_string()
        } else {
            t(
                lang,
                "Bấm \"Lấy mã QR\" để bắt đầu đăng nhập",
                "Click \"Get QR code\" to sign in",
            )
            .to_string()
        }
    } else {
        qr_msg
    };

    let status_el = div()
        .w_full()
        .px(px(12.0))
        .py(px(8.0))
        .rounded(px(10.0))
        .bg(if qr_err {
            hexa(0xf05d67, if pal.is_dark { 0.14 } else { 0.10 })
        } else {
            pal.surface2
        })
        .border_1()
        .border_color(if qr_err {
            hexa(0xf05d67, 0.35)
        } else {
            pal.border
        })
        .text_size(px(12.5))
        .text_color(if qr_err { pal.danger } else { pal.text2 })
        .text_center()
        .child(status_text);

    // Hàng nút hành động: Huỷ + Lấy mã QR / Lấy mã mới.
    let mut actions = div()
        .flex()
        .items_center()
        .justify_center()
        .gap(px(10.0))
        .w_full();

    if has_qr {
        let st_cancel = store.clone();
        let cancel_btn = if qr_busy {
            div()
                .px(px(14.0))
                .py(px(8.0))
                .rounded(px(9.0))
                .bg(pal.surface2)
                .border_1()
                .border_color(pal.border)
                .text_size(px(13.0))
                .text_color(pal.faint)
                .opacity(0.6)
                .child(t(lang, "Huỷ", "Cancel"))
                .into_any_element()
        } else {
            action_btn(
                "login-cancel-qr",
                t(lang, "Huỷ", "Cancel"),
                false,
                false,
                pal,
                move |_, cx| {
                    social_actions::cancel_qr(st_cancel.clone(), cx);
                },
            )
        };
        actions = actions.child(cancel_btn);
    }

    let refresh_label = if qr_busy {
        t(lang, "Đang tạo mã…", "Generating…")
    } else if has_qr {
        t(lang, "Lấy mã mới", "New QR code")
    } else {
        t(lang, "Lấy mã QR", "Get QR code")
    };
    let st_start = store.clone();
    let refresh_btn = if qr_busy {
        div()
            .flex()
            .items_center()
            .justify_center()
            .gap(px(6.0))
            .px(px(16.0))
            .py(px(8.0))
            .rounded(px(9.0))
            .bg(pal.accent)
            .text_size(px(13.0))
            .font_weight(FontWeight::MEDIUM)
            .text_color(pal.accent_ink)
            .opacity(0.7)
            .child(icon(IconKind::Sync, 14.0, pal.accent_ink))
            .child(refresh_label)
            .into_any_element()
    } else {
        action_btn(
            "login-refresh-qr",
            refresh_label,
            true,
            false,
            pal,
            move |_, cx| {
                social_actions::start_qr(st_start.clone(), cx);
            },
        )
    };
    actions = actions.child(refresh_btn);

    let hint_el = div()
        .w_full()
        .pt(px(8.0))
        .border_t_1()
        .border_color(pal.border)
        .text_size(px(11.5))
        .line_height(px(17.0))
        .text_color(pal.muted)
        .text_center()
        .child(t(
            lang,
            "Mở Zalo trên điện thoại → biểu tượng quét QR → quét mã này. Nên dùng tài khoản phụ.",
            "Open Zalo on your phone → QR scanner icon → scan this code. Using a secondary account is recommended.",
        ));

    div()
        .id("login-screen")
        .size_full()
        .overflow_y_scroll()
        .bg(pal.bg)
        .flex()
        .flex_col()
        .items_center()
        .p(px(20.0))
        .child(
            div()
                .my_auto()
                .flex_shrink_0()
                .w_full()
                .max_w(px(360.0))
                .rounded(px(18.0))
                .bg(pal.surface)
                .border_1()
                .border_color(pal.border_strong)
                .shadow_lg()
                .p(px(22.0))
                .flex()
                .flex_col()
                .items_center()
                .gap(px(18.0))
                .child(brand_header)
                .child(
                    div()
                        .w_full()
                        .flex()
                        .flex_col()
                        .items_center()
                        .gap(px(14.0))
                        .child(qr_inner)
                        .child(status_el)
                        .child(actions),
                )
                .child(hint_el),
        )
        .into_any_element()
}
