//! Màn khoá ứng dụng (App Lock) — PIN 4/6/8 số + xác thực hệ điều hành.
use super::{
    icons::{icon, IconKind},
    theme::{self, hexa, Palette},
    zoom::px,
};
use crate::app::{
    app_lock::{self, IdleTimer, LockError, Mode, Outcome},
    chat_actions, events, media_cache, spawn_bg, AppEvent, AppStore,
};
use crate::i18n::{t, Lang};
use crate::system::auth::{NativeAuth, SystemAuth};
use gpui::prelude::*;
use gpui::{
    div, ease_out_quint, img, linear_color_stop, linear_gradient, point, Animation,
    AnimationExt as _, AnyElement, App, AsyncApp, BoxShadow, Div, ElementId, Entity, FocusHandle,
    FontWeight, ImageSource, ObjectFit, SharedString, Stateful, Window,
};
use std::time::Duration;

pub fn start(store: Entity<AppStore>, cx: &mut App) {
    submit(&store, cx);
    cx.spawn(async move |cx: &mut AsyncApp| loop {
        cx.background_executor().timer(Duration::from_secs(1)).await;
        cx.update(|cx| {
            if store.read(cx).app_lock.due() {
                lock(&store, cx);
            } else if store.read(cx).app_lock.error.is_some() {
                store.update(cx, |s, cx| {
                    if s.app_lock.expire_cooldown() {
                        cx.notify();
                    }
                });
            }
        });
    })
    .detach();
}

pub fn configure(store: &Entity<AppStore>, cx: &mut App) {
    store.update(cx, |s, cx| {
        let l = &mut s.app_lock;
        if l.mode != Mode::Ready || l.busy {
            return;
        }
        l.enter(if l.enabled {
            Mode::Disable
        } else {
            Mode::Create
        });
        cx.notify();
    });
}

pub fn lock(store: &Entity<AppStore>, cx: &mut App) {
    store.update(cx, |s, cx| {
        let l = &mut s.app_lock;
        l.closed = true;
        if !l.enabled {
            if !l.locked() {
                l.enter(Mode::Ready);
            }
            return;
        }
        l.enter(Mode::Unlock);
        s.emit_incoming_call_window(cx);
        cx.notify();
    });
}

pub fn set_timer(store: &Entity<AppStore>, timer: IdleTimer, cx: &mut App) {
    store.update(cx, |s, cx| {
        if !s.app_lock.begin_timer_save(timer) {
            return;
        }
        cx.notify();
        cx.spawn(async move |this, cx| {
            let saved = matches!(
                spawn_bg(async move { app_lock::save_timer(timer) }).await,
                Ok(Ok(()))
            );
            let _ = this.update(cx, |s, cx| {
                s.app_lock.finish_timer_save(saved.then_some(timer));
                if !saved {
                    s.show_toast(
                        t(
                            s.lang(),
                            "Không lưu được cài đặt tự khoá.",
                            "Could not save auto-lock settings.",
                        ),
                        true,
                        cx,
                    );
                }
                cx.notify();
            });
        })
        .detach();
    });
}

pub fn track(root: Stateful<Div>, store: &Entity<AppStore>, cx: &App) -> Stateful<Div> {
    let keys = store.clone();
    let lock = &store.read(cx).app_lock;
    let track_idle = lock.enabled && lock.timer.enabled;
    let root = root.capture_key_down(move |e, _, cx| {
        if e.keystroke.modifiers == gpui::Modifiers::control()
            && e.keystroke.key.eq_ignore_ascii_case("l")
        {
            cx.stop_propagation();
            keys.update(cx, |s, cx| {
                s.app_lock.shortcut();
                if s.app_lock.locked() {
                    s.emit_incoming_call_window(cx);
                }
                cx.notify();
            });
        } else if track_idle {
            keys.update(cx, |s, _| s.app_lock.activity());
        }
    });
    if !track_idle {
        return root;
    }
    let clicks = store.clone();
    let movement = store.clone();
    let wheel = store.clone();
    root.capture_any_mouse_down(move |_, _, cx| clicks.update(cx, |s, _| s.app_lock.activity()))
        .on_mouse_move(move |_, _, cx| movement.update(cx, |s, _| s.app_lock.activity()))
        .on_scroll(move |_, _, cx| wheel.update(cx, |s, _| s.app_lock.activity()))
}

fn submit(store: &Entity<AppStore>, cx: &mut App) {
    let Some((mode, input)) = store.update(cx, |s, cx| {
        let job = s.app_lock.begin();
        cx.notify();
        job
    }) else {
        return;
    };
    let store = store.clone();
    cx.spawn(async move |cx: &mut AsyncApp| {
        let result = spawn_bg(async move { app_lock::run(mode, input) })
            .await
            .unwrap_or(Outcome::StorageError);
        cx.update(|cx| finish(store, mode, result, cx));
    })
    .detach();
}

fn native_unlock(store: &Entity<AppStore>, cx: &mut App) {
    let Some(timer) = store.update(cx, |s, cx| {
        if !s.app_lock.begin_native() {
            return None;
        }
        cx.notify();
        Some(s.app_lock.timer)
    }) else {
        return;
    };
    let auth = SystemAuth::capture();
    let store = store.clone();
    cx.spawn(async move |cx: &mut AsyncApp| {
        let verified = spawn_bg(async move {
            let task = tokio::task::spawn_blocking(move || auth.verify());
            matches!(
                tokio::time::timeout(Duration::from_secs(100), task).await,
                Ok(Ok(true))
            )
        })
        .await
        .unwrap_or(false);
        let result = if verified {
            Outcome::Ready(Some(timer))
        } else {
            Outcome::NativeFailed
        };
        cx.update(|cx| finish(store, Mode::Unlock, result, cx));
    })
    .detach();
}

fn finish(store: Entity<AppStore>, mode: Mode, result: Outcome, cx: &mut App) {
    let mut boot = false;
    let mut reload = None;
    store.update(cx, |s, cx| {
        s.app_lock.finish(result);
        if s.app_lock.mode == Mode::Ready {
            boot = std::mem::take(&mut s.app_lock.boot_pending);
            if !boot && mode == Mode::Unlock && s.logged_in {
                reload = s.active.clone();
                s.emit_incoming_call_window(cx);
                s.emit_active_call_window(cx);
            }
        }
        cx.notify();
    });
    if boot {
        events::boot_session(store.clone(), cx);
    } else if let Some(tid) = reload {
        chat_actions::load_chat(store.clone(), tid, cx);
    }
}

fn confirm_logout(store: &Entity<AppStore>, cx: &mut App) {
    let start = store.update(cx, |s, cx| {
        let l = &mut s.app_lock;
        if l.mode != Mode::ConfirmLogout || l.busy {
            return false;
        }
        l.busy = true;
        cx.notify();
        true
    });
    if !start {
        return;
    }
    let store = store.clone();
    cx.spawn(async move |cx: &mut AsyncApp| {
        let logged_out = matches!(spawn_bg(crate::api::logout(false)).await, Ok(Ok(())));
        let cleared = logged_out
            && matches!(
                spawn_bg(async {
                    let dir = zalo_app::default_data_dir().map_err(|_| ())?;
                    app_lock::clear_pin_after_logout(&dir)
                })
                .await,
                Ok(Ok(()))
            );
        cx.update(|cx| {
            if logged_out {
                events::reset_session(store.clone(), cx);
            }
            store.update(cx, |s, cx| {
                if logged_out {
                    s.app_lock.boot_pending = false;
                }
                if cleared {
                    s.app_lock.finish(Outcome::Ready(None));
                } else {
                    s.app_lock.busy = false;
                    s.app_lock.enter(Mode::Unlock);
                    s.app_lock.error = Some(LockError::Logout);
                }
                cx.notify();
            });
            if logged_out {
                events::start_qr(store, cx);
            }
        });
    })
    .detach();
}

fn input(store: &Entity<AppStore>, key: &str, cx: &mut App) {
    let key = app_lock::normalize_key(key);
    if key == "enter" {
        submit(store, cx);
        return;
    }
    store.update(cx, |s, cx| {
        let l = &mut s.app_lock;
        if l.busy
            || l.cooling_down()
            || matches!(l.mode, Mode::Loading | Mode::Unavailable | Mode::Ready)
        {
            return;
        }
        if l.mode == Mode::ConfirmLogout {
            if key == "escape" {
                l.enter(Mode::Unlock);
                cx.notify();
            }
            return;
        }
        l.activity();
        match key {
            "escape" if !l.locked() => l.enter(Mode::Ready),
            "backspace" => {
                l.input.pop();
                l.max_shake_seq = 0;
            }
            k if k.len() == 1 && k.as_bytes()[0].is_ascii_digit() => {
                if l.input.len() < app_lock::MAX_PIN {
                    l.input.push_str(k);
                    l.max_shake_seq = 0;
                } else {
                    // Đã đủ 8 số: tăng nhịp rung mỗi lần gõ thêm.
                    l.max_shake_seq = l.max_shake_seq.wrapping_add(1).max(1);
                }
            }
            _ => return,
        }
        l.error = None;
        cx.notify();
    });
}

pub fn render(
    store: &Entity<AppStore>,
    focus: &FocusHandle,
    window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    if !focus.is_focused(window) {
        window.focus(focus, cx);
    }
    let s = store.read(cx);
    let l = &s.app_lock;
    let lang = s.lang();
    let pal = theme::palette(&s.shell_settings.theme);
    let mode = l.mode;
    let mt = mode_tag(mode);
    let logo_img = media_cache::zalux_logo();
    let is_pin_mode = matches!(
        mode,
        Mode::Create | Mode::Confirm | Mode::Disable | Mode::Unlock
    );
    let interactive = is_pin_mode && !l.busy && !l.cooling_down();
    let err_tag: u8 = match l.error {
        None => 0,
        Some(LockError::Mismatch) => 1,
        Some(LockError::Invalid) => 2,
        Some(LockError::Storage) => 3,
        Some(LockError::Native) => 4,
        Some(LockError::Logout) => 5,
    };

    let (title, subtitle) = match mode {
        Mode::Create => (
            t(lang, "Tạo mã PIN", "Create a PIN"),
            t(
                lang,
                "Chọn mã PIN gồm 4, 6 hoặc 8 chữ số để bảo vệ ứng dụng trên thiết bị này.",
                "Choose a 4, 6 or 8-digit PIN to protect this app on this device.",
            ),
        ),
        Mode::Confirm => (
            t(lang, "Nhập lại mã PIN", "Confirm your PIN"),
            t(
                lang,
                "Nhập lại mã PIN vừa tạo để xác nhận.",
                "Re-enter the PIN you just created to confirm.",
            ),
        ),
        Mode::Disable => (
            t(lang, "Tắt khoá ứng dụng", "Turn off app lock"),
            t(
                lang,
                "Nhập mã PIN hiện tại để tắt khoá ứng dụng.",
                "Enter your current PIN to turn off app lock.",
            ),
        ),
        Mode::Unavailable => (
            t(
                lang,
                "Không đọc được cấu hình PIN",
                "Unable to load PIN settings",
            ),
            t(
                lang,
                "Kiểm tra quyền truy cập tệp dữ liệu của Zalux rồi thử lại.",
                "Check file access to the Zalux data folder and try again.",
            ),
        ),
        Mode::ConfirmLogout => (
            t(lang, "Đăng xuất và xoá PIN?", "Log out and remove PIN?"),
            t(
                lang,
                "Bạn cần quét mã QR để đăng nhập lại trên thiết bị này.",
                "You will need to scan a QR code to sign back in on this device.",
            ),
        ),
        Mode::Loading => (
            t(lang, "Zalux đã khoá", "Zalux is locked"),
            t(
                lang,
                "Đang kiểm tra trạng thái khoá…",
                "Checking lock status…",
            ),
        ),
        _ => (
            t(lang, "Zalux đã khoá", "Zalux is locked"),
            t(
                lang,
                "Nhập mã PIN để tiếp tục sử dụng.",
                "Enter your PIN to continue.",
            ),
        ),
    };

    // Thẻ thương hiệu: logo Zalux + chip trạng thái góc phải.
    let logo_el: AnyElement = if let Some(logo) = logo_img {
        img(ImageSource::Render(logo))
            .size(px(26.0))
            .rounded(px(7.0))
            .object_fit(ObjectFit::Cover)
            .into_any_element()
    } else {
        div()
            .size(px(26.0))
            .rounded(px(7.0))
            .bg(pal.accent_soft)
            .border_1()
            .border_color(pal.accent_border)
            .flex()
            .items_center()
            .justify_center()
            .child(icon(IconKind::Lock, 14.0, pal.accent_fg))
            .into_any_element()
    };
    let (chip_icon, chip_label) = if l.locked() {
        (
            IconKind::Lock,
            t(lang, "Đang khoá", "Locked"),
        )
    } else {
        (
            IconKind::Shield,
            t(lang, "Thiết lập PIN", "PIN setup"),
        )
    };
    let brand_row = div()
        .w_full()
        .flex()
        .items_center()
        .justify_between()
        .gap(px(10.0))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(8.0))
                .child(logo_el)
                .child(
                    div()
                        .text_size(px(14.5))
                        .font_weight(FontWeight::BOLD)
                        .text_color(pal.text)
                        .child("Zalux"),
                ),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(4.0))
                .px(px(8.0))
                .py(px(4.0))
                .rounded_full()
                .bg(pal.accent_soft)
                .border_1()
                .border_color(pal.accent_border)
                .child(icon(chip_icon, 10.5, pal.accent_fg))
                .child(
                    div()
                        .text_size(px(10.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(pal.accent_fg)
                        .child(chip_label),
                ),
        );

    let emblem_icon = if matches!(mode, Mode::Unavailable | Mode::ConfirmLogout) {
        IconKind::Shield
    } else {
        IconKind::Lock
    };
    let emblem_core = div()
        .size(px(42.0))
        .rounded(px(13.0))
        .bg(pal.accent_soft)
        .border_1()
        .border_color(pal.accent_border)
        .flex()
        .items_center()
        .justify_center()
        .child(icon(emblem_icon, 20.0, pal.accent_fg));
    let emblem: AnyElement = if mode == Mode::Loading {
        emblem_core
            .with_animation(
                "al-loading-pulse",
                Animation::new(Duration::from_millis(1100))
                    .repeat()
                    .with_easing(|d: f32| {
                        0.45 + 0.55 * (((d * 2.0 * std::f32::consts::PI).sin() * 0.5) + 0.5)
                    }),
                |el, d| el.opacity(d),
            )
            .into_any_element()
    } else {
        emblem_core.into_any_element()
    };

    let mut card = div()
        .id("al-card")
        .relative()
        .flex_shrink_0()
        .w_full()
        .max_w(px(404.0))
        .rounded(px(24.0))
        .bg(pal.surface)
        .border_1()
        .border_color(pal.border_strong)
        .shadow(vec![BoxShadow {
            color: hexa(0x000000, if pal.is_dark { 0.55 } else { 0.16 }),
            offset: point(px(0.0), px(18.0)),
            blur_radius: px(48.0),
            spread_radius: px(0.0),
            inset: false,
        }])
        .px(px(20.0))
        .py(px(16.0))
        .flex()
        .flex_col()
        .items_center()
        .child(brand_row)
        .child(div().mt(px(12.0)).child(emblem))
        .child(
            div()
                .mt(px(8.0))
                .text_size(px(19.0))
                .font_weight(FontWeight::BOLD)
                .text_color(pal.text)
                .text_center()
                .child(title),
        )
        .child(
            div()
                .mt(px(3.0))
                .max_w(px(320.0))
                .text_size(px(12.0))
                .text_color(pal.muted)
                .text_center()
                .child(subtitle),
        );

    if is_pin_mode {
        // Khung 4 → 6 → 8 chấm theo số đã gõ; ô mới mở rộng từ 0, chấm pop, hàng rung khi sai.
        let mut dots_row = div().mt(px(10.0)).h(px(22.0)).flex().items_center();
        for i in 0..app_lock::pin_frame(l.input.len()) {
            let inner: AnyElement = if i < l.input.len() {
                div()
                    .rounded_full()
                    .bg(pal.accent)
                    .with_animation(
                        ("al-dot", i),
                        Animation::new(Duration::from_millis(180)).with_easing(ease_out_back),
                        |el, d| {
                            let sz = 14.0 * (0.62 + 0.38 * d).clamp(0.5, 1.10);
                            el.size(px(sz)).opacity(d.clamp(0.0, 1.0))
                        },
                    )
                    .into_any_element()
            } else {
                div()
                    .size(px(14.0))
                    .rounded_full()
                    .border_1()
                    .border_color(pal.border_strong)
                    .bg(gpui::transparent_black())
                    .into_any_element()
            };
            // Ô rộng 32px = ô 22px + khoảng cách 10px của bản cũ.
            let slot = div()
                .w(px(32.0))
                .h(px(22.0))
                .flex()
                .items_center()
                .justify_center()
                .overflow_hidden()
                .child(inner);
            dots_row = if i < app_lock::PIN_LENGTHS[0] {
                dots_row.child(slot)
            } else {
                dots_row.child(slot.with_animation(
                    ("al-slot", i),
                    Animation::new(Duration::from_millis(220)).with_easing(ease_out_quint()),
                    |el, d| el.w(px(32.0 * d)).opacity(d),
                ))
            };
        }
        let dots_row: AnyElement = if l.error.is_some() {
            dots_row
                .with_animation(
                    ("al-shake", err_tag as usize),
                    Animation::new(Duration::from_millis(340)).with_easing(|d: f32| d),
                    |el, d| {
                        let dx = (d * 4.0 * std::f32::consts::PI).sin() * 9.0 * (1.0 - d);
                        el.ml(px(dx))
                    },
                )
                .into_any_element()
        } else if l.max_shake_seq > 0 {
            dots_row
                .with_animation(
                    ("al-max-shake", l.max_shake_seq),
                    Animation::new(Duration::from_millis(240)).with_easing(|d: f32| d),
                    |el, d| {
                        let dx = (d * 3.0 * std::f32::consts::PI).sin() * 7.5 * (1.0 - d);
                        el.ml(px(dx))
                    },
                )
                .into_any_element()
        } else {
            dots_row.into_any_element()
        };
        card = card.child(dots_row);

        // Vùng thông báo cố định chiều cao để lỗi/busy không đẩy layout.
        let msg_inner: AnyElement = if l.busy {
            let dot = div()
                .size(px(6.0))
                .rounded_full()
                .bg(pal.accent_fg)
                .with_animation(
                    "al-busy-dot",
                    Animation::new(Duration::from_millis(900))
                        .repeat()
                        .with_easing(|d: f32| {
                            0.35 + 0.65
                                * (((d * 2.0 * std::f32::consts::PI).sin() * 0.5) + 0.5)
                        }),
                    |el, d| el.opacity(d),
                );
            div()
                .flex()
                .items_center()
                .gap(px(7.0))
                .text_size(px(11.5))
                .text_color(pal.text2)
                .child(dot)
                .child(t(lang, "Đang kiểm tra…", "Checking…"))
                .into_any_element()
        } else if l.cooling_down() {
            div()
                .px(px(10.0))
                .py(px(4.0))
                .rounded_full()
                .bg(hexa(0xf05d67, if pal.is_dark { 0.14 } else { 0.10 }))
                .border_1()
                .border_color(hexa(0xf05d67, 0.30))
                .text_size(px(11.5))
                .text_color(pal.danger)
                .child(t(
                    lang,
                    "Sai 5 lần. Thử lại sau 30 giây.",
                    "Five attempts. Retry in 30 seconds.",
                ))
                .into_any_element()
        } else if let Some(err) = l.error.as_ref() {
            div()
                .px(px(10.0))
                .py(px(4.0))
                .rounded_full()
                .bg(hexa(0xf05d67, if pal.is_dark { 0.14 } else { 0.10 }))
                .border_1()
                .border_color(hexa(0xf05d67, 0.30))
                .text_size(px(11.5))
                .text_color(pal.danger)
                .child(error_message(lang, err))
                .with_animation(
                    ("al-msg", err_tag as usize),
                    Animation::new(Duration::from_millis(160)).with_easing(ease_out_quint()),
                    |el, d| el.opacity(d),
                )
                .into_any_element()
        } else {
            let hint = match mode {
                Mode::Create => t(
                    lang,
                    "Nhập 4, 6 hoặc 8 chữ số rồi bấm ✓.",
                    "Enter 4, 6 or 8 digits, then press ✓.",
                ),
                Mode::Confirm => t(
                    lang,
                    "Nhập lại đúng mã PIN rồi bấm ✓.",
                    "Re-enter the same PIN, then press ✓.",
                ),
                _ => t(
                    lang,
                    "Nhập PIN rồi bấm ✓ để tiếp tục.",
                    "Enter your PIN, then press ✓ to continue.",
                ),
            };
            div()
                .text_size(px(11.5))
                .text_color(pal.faint)
                .child(hint)
                .into_any_element()
        };
        card = card.child(
            div()
                .mt(px(2.0))
                .h(px(24.0))
                .w_full()
                .flex()
                .items_center()
                .justify_center()
                .child(msg_inner),
        );

        // Bàn phím số 3×4: phím số bo tròn đồng nhất; xoá là nút ghost, xác nhận gradient.
        let digit_key = |key: &'static str| -> AnyElement {
            pad_key(
                store,
                key,
                pal,
                interactive,
                false,
                div()
                    .text_size(px(18.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(key)
                    .into_any_element(),
            )
        };
        let mut keypad = div()
            .mt(px(6.0))
            .w_full()
            .flex()
            .flex_col()
            .gap(px(7.0));
        for keys in [["1", "2", "3"], ["4", "5", "6"], ["7", "8", "9"]] {
            let mut row = div().w_full().flex().items_center().gap(px(8.0));
            for k in keys {
                row = row.child(digit_key(k));
            }
            keypad = keypad.child(row);
        }
        let backspace = pad_ghost_key(
            store,
            "backspace",
            IconKind::Backspace,
            pal,
            interactive,
        );
        let can_submit = interactive && app_lock::pin_complete(l.input.len());
        let confirm_key = pad_key(
            store,
            "enter",
            pal,
            can_submit,
            true,
            icon(IconKind::Check, 19.0, pal.accent_ink),
        );
        keypad = keypad.child(
            div()
                .w_full()
                .flex()
                .items_center()
                .gap(px(8.0))
                .child(backspace)
                .child(digit_key("0"))
                .child(confirm_key),
        );
        card = card.child(keypad);

        // Hàng hành động: OS native auth (Unlock) hoặc Huỷ (setup/disable).
        if mode == Mode::Unlock {
            let auth = store.clone();
            let native_label = if cfg!(target_os = "windows") {
                "Windows Hello"
            } else if cfg!(target_os = "macos") {
                t(lang, "Touch ID hoặc mật khẩu", "Touch ID or password")
            } else {
                t(lang, "Xác thực qua Polkit", "Authenticate with Polkit")
            };
            let native_busy = l.busy;
            let mut native_btn = div()
                .id("al-native-auth")
                .w_full()
                .h(px(40.0))
                .rounded(px(12.0))
                .flex()
                .items_center()
                .justify_center()
                .gap(px(7.0))
                .bg(linear_gradient(
                    135.0,
                    linear_color_stop(pal.accent_grad_start, 0.0),
                    linear_color_stop(pal.accent_grad_end, 1.0),
                ))
                .border_1()
                .border_color(pal.accent_border)
                .text_size(px(13.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(pal.accent_ink)
                .child(icon(IconKind::Shield, 15.0, pal.accent_ink))
                .child(if native_busy {
                    t(lang, "Đang xác thực…", "Authenticating…")
                } else {
                    native_label
                });
            if native_busy {
                native_btn = native_btn.opacity(0.55);
            } else {
                native_btn = native_btn.cursor_pointer().active(|s| s.opacity(0.82)).on_click(
                    move |_, _, cx| {
                        cx.stop_propagation();
                        native_unlock(&auth, cx);
                    },
                );
            }
            card = card.child(div().mt(px(8.0)).w_full().child(native_btn));
            let st = store.clone();
            card = card.child(ghost_text_btn(
                "al-logout",
                IconKind::Logout,
                t(lang, "Đăng xuất khỏi thiết bị", "Log out of this device"),
                pal,
                !l.busy,
                move |cx| {
                    st.update(cx, |s, cx| {
                        if !s.app_lock.busy && s.app_lock.mode == Mode::Unlock {
                            s.app_lock.enter(Mode::ConfirmLogout);
                            cx.notify();
                        }
                    });
                },
            ));
        } else if !l.locked() {
            let st = store.clone();
            card = card.child(ghost_text_btn(
                "al-cancel",
                IconKind::Close,
                t(lang, "Huỷ", "Cancel"),
                pal,
                !l.busy,
                move |cx| {
                    input(&st, "escape", cx);
                },
            ));
        }
    } else if mode == Mode::ConfirmLogout {
        let msg_inner: AnyElement = if l.busy {
            div()
                .flex()
                .items_center()
                .gap(px(7.0))
                .text_size(px(11.5))
                .text_color(pal.text2)
                .child(t(lang, "Đang đăng xuất…", "Logging out…"))
                .into_any_element()
        } else {
            div().into_any_element()
        };
        card = card.child(
            div()
                .mt(px(12.0))
                .h(px(20.0))
                .w_full()
                .flex()
                .items_center()
                .justify_center()
                .child(msg_inner),
        );
        let confirm = store.clone();
        let cancel = store.clone();
        let mut confirm_btn = div()
            .id("al-confirm-logout")
            .flex_1()
            .h(px(40.0))
            .rounded(px(12.0))
            .flex()
            .items_center()
            .justify_center()
            .gap(px(6.0))
            .bg(hexa(0xf05d67, if pal.is_dark { 0.16 } else { 0.10 }))
            .border_1()
            .border_color(hexa(0xf05d67, 0.36))
            .text_size(px(12.5))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(pal.danger)
            .child(icon(IconKind::Logout, 14.0, pal.danger))
            .child(t(lang, "Đăng xuất", "Log out"));
        let mut cancel_btn = div()
            .id("al-cancel-logout")
            .flex_1()
            .h(px(40.0))
            .rounded(px(12.0))
            .flex()
            .items_center()
            .justify_center()
            .bg(pal.surface2)
            .border_1()
            .border_color(pal.border)
            .text_size(px(12.5))
            .font_weight(FontWeight::MEDIUM)
            .text_color(pal.text)
            .child(t(lang, "Huỷ", "Cancel"));
        if l.busy {
            confirm_btn = confirm_btn.opacity(0.55);
            cancel_btn = cancel_btn.opacity(0.55);
        } else {
            confirm_btn = confirm_btn
                .cursor_pointer()
                .hover(move |s| s.bg(hexa(0xf05d67, if pal.is_dark { 0.26 } else { 0.16 })))
                .active(|s| s.opacity(0.8))
                .on_click(move |_, _, cx| {
                    cx.stop_propagation();
                    confirm_logout(&confirm, cx);
                });
            cancel_btn = cancel_btn
                .cursor_pointer()
                .hover(move |s| s.bg(pal.surface3).border_color(pal.border_strong))
                .active(|s| s.opacity(0.8))
                .on_click(move |_, _, cx| {
                    cx.stop_propagation();
                    cancel.update(cx, |s, cx| {
                        if !s.app_lock.busy && s.app_lock.mode == Mode::ConfirmLogout {
                            s.app_lock.enter(Mode::Unlock);
                            cx.notify();
                        }
                    });
                });
        }
        card = card.child(
            div()
                .mt(px(12.0))
                .w_full()
                .flex()
                .items_center()
                .gap(px(8.0))
                .child(cancel_btn)
                .child(confirm_btn),
        );
    } else if mode == Mode::Unavailable {
        let st = store.clone();
        let retry = div()
            .id("al-retry")
            .mt(px(14.0))
            .w_full()
            .h(px(40.0))
            .rounded(px(12.0))
            .flex()
            .items_center()
            .justify_center()
            .gap(px(7.0))
            .bg(linear_gradient(
                135.0,
                linear_color_stop(pal.accent_grad_start, 0.0),
                linear_color_stop(pal.accent_grad_end, 1.0),
            ))
            .border_1()
            .border_color(pal.accent_border)
            .text_size(px(13.0))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(pal.accent_ink)
            .cursor_pointer()
            .active(|s| s.opacity(0.82))
            .on_click(move |_, _, cx| {
                cx.stop_propagation();
                submit(&st, cx);
            })
            .child(icon(IconKind::Refresh, 15.0, pal.accent_ink))
            .child(t(lang, "Thử lại", "Retry"));
        card = card.child(retry);
    }

    // Banner cuộc gọi đang diễn ra / cuộc gọi đến khi màn hình đang khoá.
    if l.locked() {
        let direct = s
            .call_state
            .as_ref()
            .is_some_and(|c| !matches!(c.state.as_str(), "incoming" | "incoming-ended" | "ended"));
        let group = s.group_call.as_ref().is_some_and(|g| {
            !g.incoming() && !matches!(g.state.as_str(), "incoming-ended" | "ended")
        });
        if direct || group {
            let st = store.clone();
            let hangup = div()
                .id("al-hangup")
                .px(px(9.0))
                .py(px(5.0))
                .rounded(px(8.0))
                .bg(hexa(0xf05d67, if pal.is_dark { 0.18 } else { 0.12 }))
                .border_1()
                .border_color(hexa(0xf05d67, 0.36))
                .text_size(px(11.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(pal.danger)
                .cursor_pointer()
                .hover(move |s| s.bg(hexa(0xf05d67, if pal.is_dark { 0.28 } else { 0.18 })))
                .active(|s| s.opacity(0.8))
                .on_click(move |_, _, cx| {
                    cx.stop_propagation();
                    if direct {
                        crate::app::call_actions::call_hangup(st.clone(), cx);
                    } else {
                        crate::app::call_actions::group_hangup(st.clone(), cx);
                    }
                })
                .child(t(lang, "Gác máy", "Hang up"));
            card = card.child(
                div()
                    .mt(px(8.0))
                    .w_full()
                    .px(px(10.0))
                    .py(px(6.0))
                    .rounded(px(12.0))
                    .bg(hexa(0xf59e0b, if pal.is_dark { 0.12 } else { 0.10 }))
                    .border_1()
                    .border_color(hexa(0xf59e0b, 0.32))
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(icon(IconKind::Phone, 14.0, pal.amber))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.0))
                            .text_size(px(11.5))
                            .text_color(pal.text2)
                            .child(t(
                                lang,
                                "Cuộc gọi vẫn đang hoạt động",
                                "Call still active",
                            )),
                    )
                    .child(hangup),
            );
        } else if s.call_state.as_ref().is_some_and(|c| c.state == "incoming")
            || s.group_call.as_ref().is_some_and(|g| g.incoming())
        {
            card = card.child(
                div()
                    .mt(px(8.0))
                    .w_full()
                    .px(px(10.0))
                    .py(px(6.0))
                    .rounded(px(12.0))
                    .bg(pal.accent_soft)
                    .border_1()
                    .border_color(pal.accent_border)
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(icon(IconKind::Phone, 14.0, pal.accent_fg))
                    .child(
                        div()
                            .flex_1()
                            .text_size(px(11.5))
                            .text_color(pal.text2)
                            .child(t(
                                lang,
                                "Mở khoá để nhận cuộc gọi",
                                "Unlock to answer the call",
                            )),
                    ),
            );
        }
    }

    // Hiệu ứng vào thẻ: fade + trồi nhẹ, đổi key theo mode để chuyển bước mượt.
    let card = card.with_animation(
        ("al-card-in", mt as usize),
        Animation::new(Duration::from_millis(220)).with_easing(ease_out_quint()),
        |el, d| el.opacity(d).mt(px((1.0 - d) * 10.0)),
    );

    let trust_hint = div()
        .mt(px(8.0))
        .flex()
        .items_center()
        .gap(px(6.0))
        .text_size(px(10.5))
        .text_color(pal.faint)
        .child(icon(IconKind::Shield, 11.5, pal.faint))
        .child(t(
            lang,
            "Zalux · Dữ liệu được bảo vệ trên thiết bị",
            "Zalux · Data protected on this device",
        ));

    let keys = store.clone();
    div()
        .id("app-lock")
        .track_focus(focus)
        .relative()
        .size_full()
        .bg(pal.bg)
        .font_family(theme::current_ui_font_family())
        .text_size(px(13.0))
        .text_color(pal.text)
        .on_key_down(move |e, _, cx| {
            cx.stop_propagation();
            let k = &e.keystroke;
            if k.modifiers.control && k.key.eq_ignore_ascii_case("q") {
                keys.update(cx, |_, cx| cx.emit(AppEvent::QuitApp));
            } else if !k.modifiers.control && !k.modifiers.alt && !k.modifiers.platform {
                input(&keys, &k.key, cx);
            }
        })
        .child(
            div()
                .absolute()
                .top_0()
                .left_0()
                .right_0()
                .bottom_0()
                .bg(linear_gradient(
                    180.0,
                    linear_color_stop(
                        hexa(
                            pal.accent_rgb,
                            if pal.is_dark { 0.13 } else { 0.07 },
                        ),
                        0.0,
                    ),
                    linear_color_stop(hexa(pal.accent_rgb, 0.0), 1.0),
                )),
        )
        .child(
            div()
                .absolute()
                .top_0()
                .left_0()
                .right_0()
                .bottom_0()
                .bg(linear_gradient(
                    135.0,
                    linear_color_stop(hexa(0x000000, 0.0), 0.30),
                    linear_color_stop(
                        if pal.is_dark {
                            hexa(0x000000, 0.40)
                        } else {
                            hexa(0xffffff, 0.0)
                        },
                        1.0,
                    ),
                )),
        )
        .child(
            div()
                .id("app-lock-scroll")
                .relative()
                .size_full()
                .overflow_y_scroll()
                .px(px(16.0))
                .py(px(8.0))
                .flex()
                .flex_col()
                .items_center()
                .child(
                    div()
                        .my_auto()
                        .w_full()
                        .flex_shrink_0()
                        .flex()
                        .flex_col()
                        .items_center()
                        .child(card)
                        .child(trust_hint),
                ),
        )
        .into_any_element()
}

fn mode_tag(mode: Mode) -> u8 {
    match mode {
        Mode::Loading => 0,
        Mode::Unavailable => 1,
        Mode::Ready => 2,
        Mode::Create => 3,
        Mode::Confirm => 4,
        Mode::Disable => 5,
        Mode::Unlock => 6,
        Mode::ConfirmLogout => 7,
    }
}

fn ease_out_back(delta: f32) -> f32 {
    let c1 = 1.70158_f32;
    let c3 = c1 + 1.0;
    let t = delta - 1.0;
    1.0 + c3 * t * t * t + c1 * t * t
}

fn error_message(lang: Lang, err: &LockError) -> &'static str {
    match err {
        LockError::Mismatch => t(
            lang,
            "Hai lần nhập PIN không khớp.",
            "The PINs do not match.",
        ),
        LockError::Invalid => t(
            lang,
            "Mã PIN không đúng. Vui lòng thử lại.",
            "Incorrect PIN. Please try again.",
        ),
        LockError::Native => t(
            lang,
            "Chưa xác thực được. Bạn có thể nhập PIN.",
            "Could not verify. You can use your PIN.",
        ),
        LockError::Logout => t(
            lang,
            "Chưa xoá được phiên hoặc PIN. Vui lòng thử lại.",
            "Could not clear the session or PIN. Try again.",
        ),
        LockError::Storage => t(
            lang,
            "Kiểm tra lại PIN và quyền lưu tệp.",
            "Check the PIN and file permissions.",
        ),
    }
}

fn pad_key(
    store: &Entity<AppStore>,
    key: &'static str,
    pal: Palette,
    enabled: bool,
    accent: bool,
    child: AnyElement,
) -> AnyElement {
    let st = store.clone();
    let mut btn = div()
        .id(ElementId::Name(SharedString::from(format!("al-key-{key}"))))
        .flex_1()
        .min_w(px(0.0))
        .h(px(42.0))
        .rounded(px(12.0))
        .flex()
        .items_center()
        .justify_center()
        .child(child);
    if accent {
        btn = btn
            .bg(linear_gradient(
                135.0,
                linear_color_stop(pal.accent_grad_start, 0.0),
                linear_color_stop(pal.accent_grad_end, 1.0),
            ))
            .border_1()
            .border_color(pal.accent_border)
            .text_color(pal.accent_ink);
    } else {
        btn = btn
            .bg(pal.surface2)
            .border_1()
            .border_color(pal.border)
            .text_color(pal.text);
    }
    if enabled {
        btn = btn.cursor_pointer().active(|s| s.opacity(0.72));
        if accent {
            btn = btn.hover(move |s| {
                s.bg(linear_gradient(
                    135.0,
                    linear_color_stop(pal.accent_grad_hover_start, 0.0),
                    linear_color_stop(pal.accent_grad_hover_end, 1.0),
                ))
            });
        } else {
            btn = btn.hover(move |s| s.bg(pal.surface3).border_color(pal.border_strong));
        }
        btn = btn.on_click(move |_, _, cx| {
            cx.stop_propagation();
            input(&st, key, cx);
        });
    } else {
        btn = btn.opacity(0.42);
    }
    btn.into_any_element()
}

fn pad_ghost_key(
    store: &Entity<AppStore>,
    key: &'static str,
    kind: IconKind,
    pal: Palette,
    enabled: bool,
) -> AnyElement {
    let st = store.clone();
    let mut btn = div()
        .id(ElementId::Name(SharedString::from(format!("al-key-{key}"))))
        .flex_1()
        .min_w(px(0.0))
        .h(px(42.0))
        .rounded(px(12.0))
        .flex()
        .items_center()
        .justify_center()
        .bg(gpui::transparent_black())
        .child(icon(kind, 19.0, pal.text2));
    if enabled {
        btn = btn
            .cursor_pointer()
            .hover(move |s| s.bg(pal.surface2))
            .active(|s| s.opacity(0.72))
            .on_click(move |_, _, cx| {
                cx.stop_propagation();
                input(&st, key, cx);
            });
    } else {
        btn = btn.opacity(0.35);
    }
    btn.into_any_element()
}

fn ghost_text_btn(
    id: &'static str,
    kind: IconKind,
    label: impl Into<SharedString>,
    pal: Palette,
    enabled: bool,
    on_click: impl Fn(&mut App) + 'static,
) -> AnyElement {
    let mut btn = div()
        .id(id)
        .mt(px(4.0))
        .px(px(10.0))
        .py(px(5.0))
        .rounded(px(8.0))
        .flex()
        .items_center()
        .gap(px(5.0))
        .text_size(px(11.5))
        .font_weight(FontWeight::MEDIUM)
        .text_color(pal.muted)
        .child(icon(kind, 12.5, pal.muted))
        .child(label.into());
    if enabled {
        btn = btn
            .cursor_pointer()
            .hover(move |s| s.text_color(pal.text).bg(pal.surface2))
            .active(|s| s.opacity(0.75))
            .on_click(move |_, _, cx| {
                cx.stop_propagation();
                on_click(cx);
            });
    } else {
        btn = btn.opacity(0.45);
    }
    btn.into_any_element()
}
