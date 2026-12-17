//! Hồ sơ cá nhân & bộ hàm thuần trích xuất thông tin hội thoại (GPUI).
//!
//! - Cung cấp các kiểu và hàm trích xuất dữ liệu hội thoại (`ProfileKind`,
//!   `HistoryItem`, `LinkItem`, `identity_sub`, `message_preview`, `history_items`,
//!   `is_user_shared_link`, `extract_links`, `urls_in`, `link_label`, `media_grid`,
//!   `person_sub`) và re-export `photo_is_video`.
//! - Cung cấp `ProfileModalView` (GPUI `Entity` triển khai `Render`) để xem & chỉnh
//!   sửa hồ sơ cá nhân: đổi ảnh đại diện (`social_actions::upload_own_avatar_now`),
//!   tên hiển thị, giới tính Nam/Nữ, ngày sinh (`social_actions::update_own_profile_now`),
//!   cùng lối tắt Đồng bộ, Thiết lập và Đăng xuất.

use gpui::prelude::*;
use crate::ui::zoom::px;
use gpui::{
    AnyElement, App, AsyncApp, Context, Entity, FontWeight, Render, SharedString, Subscription,
    Window, div,
};
use gpui_component::input::{Input, InputEvent, InputState};

use crate::api;
use crate::app::{AppStore, call_actions, social_actions, spawn_bg};
use crate::i18n::t;
use crate::ui::common::{action_btn, modal_backdrop, modal_header, render_avatar};
use crate::ui::icons::{IconKind, icon};
use crate::ui::theme::{Palette, hexa, palette};

#[allow(unused_imports)]
pub use crate::app::types::photo_is_video;

// ---------------------------------------------------------------------------
// Kiểu dữ liệu & hàm thuần phân tích hồ sơ hội thoại
// ---------------------------------------------------------------------------

/// Loại profile: ảnh hưởng section + action (OA không gọi, nhóm có member…).
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum ProfileKind {
    User,
    Group,
    Oa,
}

impl ProfileKind {
    pub fn of_thread(t: &api::Thread) -> Self {
        if t.oa {
            ProfileKind::Oa
        } else if t.group {
            ProfileKind::Group
        } else {
            ProfileKind::User
        }
    }
}

/// Một dòng trong "Lịch sử tin nhắn" của panel.
#[allow(dead_code)]
#[derive(Clone, PartialEq, Debug)]
pub struct HistoryItem {
    /// Preview text: text thô hoặc placeholder "[Ảnh]"/"[Sticker]"…
    pub label: String,
    /// "Bạn" với tin mình; tên người gửi với nhóm; rỗng với 1-1.
    pub who: String,
    pub ts: i64,
    /// Index tin gốc trong `messages` — để nhảy tới khi bấm.
    pub idx: usize,
}

/// Link trích từ tin nhắn (preview link như Zalo).
#[derive(Clone, PartialEq, Debug)]
pub struct LinkItem {
    pub url: String,
    /// Nhãn gọn: host + path rút ngắn.
    pub label: String,
}

/// Dòng phụ dưới tên: presence 1-1 → "N thành viên" nhóm → nhãn OA → ID.
#[cfg_attr(not(test), allow(dead_code))]
pub fn identity_sub(t: &api::Thread, group_total: i64) -> String {
    let lang = crate::i18n::current();
    match ProfileKind::of_thread(t) {
        ProfileKind::Oa => crate::i18n::t(lang, "Tài khoản Zalo OA", "Zalo Official Account").to_string(),
        ProfileKind::Group => {
            if group_total > 0 {
                format!("{group_total} {}", crate::i18n::t(lang, "thành viên", "members"))
            } else {
                crate::i18n::t(lang, "Nhóm", "Group").to_string()
            }
        }
        ProfileKind::User => {
            let presence = crate::ui::common::presence_text(&t.presence, lang);
            if !presence.is_empty() {
                presence.to_string()
            } else if t.presence.starts_with("Truy cập")
                || t.presence.starts_with("Active ")
                || t.presence.starts_with("Last seen ")
            {
                t.presence.clone()
            } else {
                crate::i18n::t(lang, "Tài khoản Zalo", "Zalo Account").to_string()
            }
        }
    }
}

/// Preview text của tin: text thô, nếu không thì suy từ attachment/sticker.
#[allow(dead_code)]
pub fn message_preview(m: &api::Message) -> String {
    let text = m.text.trim();
    if !text.is_empty() {
        return text.to_string();
    }
    if m.sticker.is_some() {
        return "[Sticker]".to_string();
    }
    match m.attachment.as_ref() {
        Some(a) => match a.kind.as_str() {
            "image" | "gif" => crate::i18n::tr("[Ảnh]", "[Photo]").to_string(),
            "video" => "[Video]".to_string(),
            "file" => crate::i18n::tr("[Tệp]", "[File]").to_string(),
            "voice" => crate::i18n::tr("[Tin nhắn thoại]", "[Voice message]").to_string(),
            "location" => crate::i18n::tr("[Vị trí]", "[Location]").to_string(),
            _ => crate::i18n::tr("[Tin nhắn]", "[Message]").to_string(),
        },
        None => crate::i18n::tr("[Tin nhắn]", "[Message]").to_string(),
    }
}

/// N tin mới nhất (giữ thứ tự cũ → mới, mốc `idx` gốc) để panel "Lịch sử".
#[allow(dead_code)]
pub fn history_items(messages: &[api::Message], limit: usize, is_group: bool) -> Vec<HistoryItem> {
    let start = messages.len().saturating_sub(limit);
    messages
        .iter()
        .enumerate()
        .skip(start)
        .map(|(idx, m)| {
            let who = if m.mine {
                crate::i18n::tr("Bạn", "You").to_string()
            } else if is_group {
                if m.sender.is_empty() {
                    "?".to_string()
                } else {
                    m.sender.clone()
                }
            } else {
                String::new()
            };
            HistoryItem {
                label: message_preview(m),
                who,
                ts: m.ts,
                idx,
            }
        })
        .collect()
}

/// Lọc bỏ các đường dẫn nội bộ / hệ thống Zalo khỏi thư viện **Link** của sidebar.
pub fn is_user_shared_link(url: &str) -> bool {
    let u = url.trim();
    if !(u.starts_with("http://") || u.starts_with("https://")) {
        return false;
    }
    let low = u.to_ascii_lowercase();
    let after_scheme = low
        .strip_prefix("https://")
        .or_else(|| low.strip_prefix("http://"))
        .unwrap_or(&low);
    let (host_port, path) = match after_scheme.find('/') {
        Some(i) => (&after_scheme[..i], &after_scheme[i..]),
        None => (after_scheme, ""),
    };
    let host = host_port
        .split(':')
        .next()
        .unwrap_or(host_port)
        .trim_start_matches("www.");

    let blocked_host_prefix = [
        "zgif",
        "res-zalo.",
        "zinst",
        "qr-talk.",
        "photo-stal",
        "file-stal",
        "f-stal",
        "zalo-api.",
        "s120-ava-talk",
        "s240-ava-talk",
        "ava-grp-talk",
        "broadcast.api.zaloapp.com",
    ];
    if blocked_host_prefix.iter().any(|p| host.starts_with(p)) {
        return false;
    }
    if host.ends_with(".dlfl.vn") || host == "dlfl.vn" {
        return false;
    }
    if host == "zaloapp.com" && (path.is_empty() || path == "/") {
        return false;
    }
    let path_clean = path.split('?').next().unwrap_or(path);
    if (host.ends_with(".zdn.vn") || host.ends_with(".zadn.vn"))
        && (path_clean.ends_with(".gif")
            || path_clean.ends_with(".png")
            || path_clean.ends_with(".jpg")
            || path_clean.ends_with(".jpeg")
            || path_clean.ends_with(".webp")
            || path_clean.ends_with(".js")
            || path_clean.ends_with(".css"))
    {
        return false;
    }
    true
}

/// Trích URL http(s) trong text tin nhắn từ mới → cũ, dedupe, giới hạn `cap`.
pub fn extract_links(messages: &[api::Message], cap: usize) -> Vec<LinkItem> {
    if cap == 0 {
        return Vec::new();
    }
    let mut out: Vec<LinkItem> = Vec::new();
    for m in messages.iter().rev() {
        if out.len() >= cap {
            break;
        }
        if matches!(
            m.kind.as_str(),
            "chat.gif"
                | "chat.ecard"
                | "chat.doodle"
                | "chat.sticker"
                | "chat.photo"
                | "chat.video.msg"
                | "share.file"
        ) {
            continue;
        }
        for url in urls_in(&m.text) {
            if !is_user_shared_link(&url) {
                continue;
            }
            if out.iter().any(|l| l.url == url) {
                continue;
            }
            out.push(LinkItem {
                label: link_label(&url),
                url,
            });
            if out.len() >= cap {
                break;
            }
        }
    }
    out
}

/// Tất cả URL http(s) trong một chuỗi (an toàn UTF-8).
pub fn urls_in(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut starts: Vec<usize> = text
        .match_indices("http://")
        .chain(text.match_indices("https://"))
        .map(|(i, _)| i)
        .collect();
    starts.sort_unstable();
    starts.dedup();
    for start in starts {
        let mut end = start;
        while end < text.len() {
            let Some(c) = text.get(end..).and_then(|s| s.chars().next()) else {
                break;
            };
            if c.is_whitespace() || matches!(c, '<' | '>' | '"' | '\'' | ')' | ']') {
                break;
            }
            end += c.len_utf8();
        }
        let mut url = text.get(start..end).unwrap_or("").to_string();
        while url.ends_with('.') || url.ends_with(',') || url.ends_with(';') {
            url.pop();
        }
        let scheme_len = if url.starts_with("https://") { 8 } else { 7 };
        let body = url.get(scheme_len..).unwrap_or("");
        if body.is_empty() || body.chars().all(|c| c == '/') {
            continue;
        }
        if !out.contains(&url) {
            out.push(url);
        }
    }
    out
}

/// Nhãn gọn cho link: host + path rút ngắn 32 ký tự.
pub fn link_label(url: &str) -> String {
    let no_scheme = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .unwrap_or(url);
    let host_end = no_scheme.find('/').unwrap_or(no_scheme.len());
    let (host, path) = no_scheme.split_at(host_end);
    let path = path.trim_end_matches('/');
    if path.is_empty() {
        host.to_string()
    } else {
        let mut shown: String = path.chars().take(32).collect();
        if path.chars().count() > 32 {
            shown.push('…');
        }
        format!("{host}{shown}")
    }
}

/// Ảnh để lưới panel: chỉ ô có ảnh thật (url/thumb), loại trùng URL.
#[allow(dead_code)]
pub fn media_grid(media: &api::Media, cap: usize) -> Vec<api::MediaPhoto> {
    if cap == 0 {
        return Vec::new();
    }
    let mut out: Vec<api::MediaPhoto> = Vec::new();
    for p in &media.photos {
        let src = if p.thumb.is_empty() {
            p.url.clone()
        } else {
            p.thumb.clone()
        };
        if src.is_empty() || out.iter().any(|x| x.thumb == src || x.url == p.url) {
            continue;
        }
        out.push(p.clone());
        if out.len() >= cap {
            break;
        }
    }
    out
}

/// Dòng phụ của card người: chính mình → "Đây là bạn", admin → "Quản trị nhóm", còn lại → Thành viên.
#[cfg_attr(not(test), allow(dead_code))]
pub fn person_sub(uid: &str, admin: bool, me_uid: &str) -> String {
    if !me_uid.is_empty() && uid == me_uid {
        crate::i18n::tr("Đây là bạn", "This is you").to_string()
    } else if admin {
        crate::i18n::tr("Quản trị nhóm", "Group admin").to_string()
    } else {
        crate::i18n::tr("Thành viên", "Member").to_string()
    }
}

// ---------------------------------------------------------------------------
// Modal Hồ sơ cá nhân (GPUI Entity + gpui_component::input::InputState)
// ---------------------------------------------------------------------------

pub struct ProfileModalView {
    store: Entity<AppStore>,
    name_input: Entity<InputState>,
    dob_input: Entity<InputState>,
    gender: i64,
    synced_open: bool,
    last_synced_uid: String,
    last_synced_name: String,
    _subs: Vec<Subscription>,
}

impl ProfileModalView {
    pub fn new(store: Entity<AppStore>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let (init_name, init_dob, init_gender, lang) = {
            let s = store.read(cx);
            (
                s.me.name.clone(),
                s.me.sdob.clone(),
                if s.me.gender == 1 { 1 } else { 0 },
                s.lang(),
            )
        };

        let name_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(t(lang, "Nhập tên hiển thị…", "Enter display name…"))
                .default_value(init_name)
        });
        let dob_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("1996-05-20")
                .default_value(init_dob)
        });

        let mut subs = Vec::new();
        subs.push(cx.observe(&store, |this, store, cx| {
            if !store.read(cx).profile_modal_open {
                this.synced_open = false;
                this.last_synced_uid.clear();
                this.last_synced_name.clear();
            }
            cx.notify();
        }));
        subs.push(
            cx.subscribe_in(&name_input, window, |this, _, ev: &InputEvent, _, cx| {
                if matches!(ev, InputEvent::PressEnter { .. }) {
                    this.save_profile(cx);
                }
            }),
        );
        subs.push(
            cx.subscribe_in(&dob_input, window, |this, _, ev: &InputEvent, _, cx| {
                if matches!(ev, InputEvent::PressEnter { .. }) {
                    this.save_profile(cx);
                }
            }),
        );

        Self {
            store,
            name_input,
            dob_input,
            gender: init_gender,
            synced_open: false,
            last_synced_uid: String::new(),
            last_synced_name: String::new(),
            _subs: subs,
        }
    }

    fn sync_from_store_if_opened(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (uid, name, dob, gender, lang) = {
            let s = self.store.read(cx);
            (
                s.me.uid.clone(),
                s.me.name.clone(),
                s.me.sdob.clone(),
                if s.me.gender == 1 { 1 } else { 0 },
                s.lang(),
            )
        };
        let late_load = self.last_synced_uid.is_empty()
            && (!uid.is_empty() || (self.last_synced_name.is_empty() && !name.is_empty()));
        if self.synced_open && !late_load {
            return;
        }
        self.gender = gender;
        self.name_input.update(cx, |inp, cx| {
            inp.set_placeholder(
                t(lang, "Nhập tên hiển thị…", "Enter display name…"),
                window,
                cx,
            );
            inp.set_value(name.clone(), window, cx);
        });
        self.dob_input.update(cx, |inp, cx| {
            inp.set_value(dob, window, cx);
        });
        self.last_synced_uid = uid;
        self.last_synced_name = name;
        self.synced_open = true;
    }

    fn save_profile(&mut self, cx: &mut Context<Self>) {
        let name = self.name_input.read(cx).value().trim().to_string();
        let dob = self.dob_input.read(cx).value().trim().to_string();
        let gender = self.gender;
        if name.is_empty() {
            self.store.update(cx, |s, cx| {
                let lang = s.lang();
                s.show_toast(
                    t(
                        lang,
                        "Tên hiển thị không được để trống",
                        "Display name cannot be empty",
                    ),
                    true,
                    cx,
                );
            });
            return;
        }
        social_actions::update_own_profile_now(self.store.clone(), name, gender, dob, cx);
    }

    fn pick_and_upload_avatar(&mut self, cx: &mut Context<Self>) {
        let store = self.store.clone();
        let lang = store.read(cx).lang();
        let title = t(lang, "Chọn ảnh đại diện cá nhân", "Choose profile photo").to_string();
        cx.spawn(async move |_this, cx: &mut AsyncApp| {
            let picked = spawn_bg(async move {
                crate::app::pick_files_native(&title, true, false).await
            })
            .await;
            if let Ok(files) = picked {
                if let Some(path) = files.into_iter().next() {
                    let st = store.clone();
                    let _ = cx.update(|cx| {
                        st.update(cx, |s, cx| {
                            let l = s.lang();
                            s.show_toast(
                                t(l, "Đang tải ảnh đại diện lên…", "Uploading profile photo…"),
                                false,
                                cx,
                            );
                        });
                        social_actions::upload_own_avatar_now(st, path, 1.0, 0.0, 0.0, cx);
                    });
                }
            }
        })
        .detach();
    }

    fn close(&mut self, cx: &mut Context<Self>) {
        self.synced_open = false;
        self.last_synced_uid.clear();
        self.last_synced_name.clear();
        self.store.update(cx, |s, cx| {
            s.profile_modal_open = false;
            cx.notify();
        });
    }
}

fn info_row(label: &'static str, value: String, pal: Palette) -> AnyElement {
    div()
        .w_full()
        .flex()
        .items_center()
        .justify_between()
        .gap(px(12.0))
        .py(px(6.0))
        .border_b_1()
        .border_color(pal.border)
        .child(
            div()
                .text_size(px(12.5))
                .text_color(pal.muted)
                .child(label),
        )
        .child(
            div()
                .text_size(px(12.5))
                .font_weight(FontWeight::MEDIUM)
                .text_color(pal.text)
                .truncate()
                .child(SharedString::from(value)),
        )
        .into_any_element()
}

fn gender_chip(
    id: &'static str,
    label: &'static str,
    selected: bool,
    pal: Palette,
    on_click: impl Fn(&mut Window, &mut App) + 'static,
) -> AnyElement {
    let (bg, border, fg) = if selected {
        (pal.accent_soft, pal.accent, pal.accent_fg)
    } else {
        (pal.surface2, pal.border, pal.text2)
    };
    div()
        .id(id)
        .flex_1()
        .py(px(7.0))
        .px(px(12.0))
        .rounded(px(9.0))
        .bg(bg)
        .border_1()
        .border_color(border)
        .flex()
        .items_center()
        .justify_center()
        .gap(px(6.0))
        .text_size(px(13.0))
        .font_weight(if selected {
            FontWeight::SEMIBOLD
        } else {
            FontWeight::MEDIUM
        })
        .text_color(fg)
        .cursor_pointer()
        .hover(move |s| {
            if selected {
                s.bg(pal.accent_soft)
            } else {
                s.bg(pal.surface3)
            }
        })
        .on_click(move |_, window, cx| {
            cx.stop_propagation();
            on_click(window, cx);
        })
        .when(selected, |d| d.child(icon(IconKind::Check, 13.0, fg)))
        .child(label)
        .into_any_element()
}

impl Render for ProfileModalView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let is_open = self.store.read(cx).profile_modal_open;
        if !is_open {
            self.synced_open = false;
            self.last_synced_uid.clear();
            self.last_synced_name.clear();
            return div().into_any_element();
        }
        self.sync_from_store_if_opened(window, cx);

        let (lang, pal, me, avatar, uid) = {
            let s = self.store.read(cx);
            let avatar = if s.me.avatar.is_empty() {
                s.qr_avatar.clone()
            } else {
                s.me.avatar.clone()
            };
            let uid = if s.me.uid.is_empty() {
                s.my_uid.clone()
            } else {
                s.me.uid.clone()
            };
            (
                s.lang(),
                palette(&s.shell_settings.theme),
                s.me.clone(),
                avatar,
                uid,
            )
        };

        let display_name = if me.name.trim().is_empty() {
            t(lang, "Tài khoản Zalo", "Zalo Account").to_string()
        } else {
            me.name.clone()
        };

        let view_close = cx.entity();
        let close_header_store = self.store.clone();

        let on_upload_avatar = cx.listener(|this, _, _, cx| {
            this.pick_and_upload_avatar(cx);
        });
        let on_save = cx.listener(|this, _, _, cx| {
            this.save_profile(cx);
        });
        let view_male = cx.entity();
        let view_female = cx.entity();

        let st_sync = self.store.clone();
        let st_storage = self.store.clone();
        let st_settings = self.store.clone();
        let st_logout = self.store.clone();
        let st_close_btn = self.store.clone();

        let mut info_rows = div().w_full().flex().flex_col();
        let mut has_meta = false;
        if !me.phone.trim().is_empty() {
            has_meta = true;
            info_rows = info_rows.child(info_row(
                t(lang, "Điện thoại", "Phone"),
                me.phone.clone(),
                pal,
            ));
        }
        if !uid.trim().is_empty() {
            has_meta = true;
            info_rows = info_rows.child(info_row("Zalo ID", uid.clone(), pal));
        }
        if !me.status.trim().is_empty() {
            has_meta = true;
            info_rows = info_rows.child(info_row(
                t(lang, "Giới thiệu", "Bio"),
                me.status.clone(),
                pal,
            ));
        }

        let card = div()
            .w(px(440.0))
            .max_w(px(460.0))
            .max_h(px(660.0))
            .rounded(px(16.0))
            .bg(pal.surface)
            .border_1()
            .border_color(pal.border_strong)
            .shadow_lg()
            .overflow_hidden()
            .flex()
            .flex_col()
            .child(modal_header(
                t(lang, "Hồ sơ cá nhân", "My Profile"),
                pal,
                move |_, cx| {
                    close_header_store.update(cx, |s, cx| {
                        s.profile_modal_open = false;
                        cx.notify();
                    });
                },
            ))
            .child(
                div()
                    .id("profile-modal-scroll")
                    .flex_1()
                    .overflow_y_scroll()
                    .p(px(18.0))
                    .flex()
                    .flex_col()
                    .gap(px(16.0))
                    // Hero banner + Avatar + Upload button
                    .child(
                        div()
                            .w_full()
                            .p(px(14.0))
                            .rounded(px(14.0))
                            .bg(pal.surface2)
                            .border_1()
                            .border_color(pal.border)
                            .flex()
                            .items_center()
                            .gap(px(14.0))
                            .child(render_avatar(
                                &self.store,
                                &avatar,
                                &display_name,
                                68.0,
                                true,
                                pal,
                                cx,
                            ))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.0))
                                    .flex()
                                    .flex_col()
                                    .gap(px(6.0))
                                    .child(
                                        div()
                                            .text_size(px(16.0))
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(pal.text)
                                            .truncate()
                                            .child(display_name),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(12.0))
                                            .text_color(pal.green)
                                            .child(t(lang, "Đang hoạt động", "Online")),
                                    )
                                    .child(
                                        div()
                                            .id("profile-upload-avatar")
                                            .mt(px(2.0))
                                            .px(px(10.0))
                                            .py(px(5.0))
                                            .rounded(px(8.0))
                                            .bg(pal.accent_soft)
                                            .border_1()
                                            .border_color(hexa(0x0b7cff, 0.28))
                                            .flex()
                                            .items_center()
                                            .gap(px(6.0))
                                            .w(px(156.0))
                                            .justify_center()
                                            .cursor_pointer()
                                            .hover(move |s| s.bg(hexa(0x0b7cff, 0.24)))
                                            .on_click(on_upload_avatar)
                                            .child(icon(IconKind::Camera, 13.0, pal.accent_fg))
                                            .child(
                                                div()
                                                    .text_size(px(12.0))
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(pal.accent_fg)
                                                    .child(t(
                                                        lang,
                                                        "Đổi ảnh đại diện",
                                                        "Change photo",
                                                    )),
                                            ),
                                    ),
                            ),
                    )
                    // Metadata summary
                    .when(has_meta, |d| {
                        d.child(
                            div()
                                .w_full()
                                .px(px(12.0))
                                .py(px(4.0))
                                .rounded(px(12.0))
                                .bg(pal.surface2)
                                .border_1()
                                .border_color(pal.border)
                                .child(info_rows),
                        )
                    })
                    // Edit form
                    .child(
                        div()
                            .w_full()
                            .p(px(14.0))
                            .rounded(px(12.0))
                            .bg(pal.surface2)
                            .border_1()
                            .border_color(pal.border)
                            .flex()
                            .flex_col()
                            .gap(px(10.0))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(6.0))
                                    .child(icon(IconKind::Edit, 14.0, pal.accent_fg))
                                    .child(
                                        div()
                                            .text_size(px(13.0))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(pal.text)
                                            .child(t(
                                                lang,
                                                "Chỉnh sửa thông tin",
                                                "Edit profile",
                                            )),
                                    ),
                            )
                            // Display name
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(px(5.0))
                                    .child(
                                        div()
                                            .text_size(px(12.0))
                                            .text_color(pal.muted)
                                            .child(t(lang, "Tên hiển thị", "Display name")),
                                    )
                                    .child(Input::new(&self.name_input).w_full()),
                            )
                            // Gender toggle
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(px(5.0))
                                    .child(
                                        div()
                                            .text_size(px(12.0))
                                            .text_color(pal.muted)
                                            .child(t(lang, "Giới tính", "Gender")),
                                    )
                                    .child(
                                        div()
                                            .w_full()
                                            .flex()
                                            .items_center()
                                            .gap(px(8.0))
                                            .child(gender_chip(
                                                "profile-gender-male",
                                                t(lang, "Nam", "Male"),
                                                self.gender == 0,
                                                pal,
                                                move |_, cx| {
                                                    view_male.update(cx, |this, cx| {
                                                        this.gender = 0;
                                                        cx.notify();
                                                    });
                                                },
                                            ))
                                            .child(gender_chip(
                                                "profile-gender-female",
                                                t(lang, "Nữ", "Female"),
                                                self.gender == 1,
                                                pal,
                                                move |_, cx| {
                                                    view_female.update(cx, |this, cx| {
                                                        this.gender = 1;
                                                        cx.notify();
                                                    });
                                                },
                                            )),
                                    ),
                            )
                            // Birthday
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(px(5.0))
                                    .child(
                                        div()
                                            .text_size(px(12.0))
                                            .text_color(pal.muted)
                                            .child(t(
                                                lang,
                                                "Ngày sinh (YYYY-MM-DD)",
                                                "Birthday (YYYY-MM-DD)",
                                            )),
                                    )
                                    .child(Input::new(&self.dob_input).w_full()),
                            )
                            // Save / Cancel buttons
                            .child(
                                div()
                                    .mt(px(4.0))
                                    .w_full()
                                    .flex()
                                    .items_center()
                                    .justify_end()
                                    .gap(px(8.0))
                                    .child(action_btn(
                                        "profile-close-btn",
                                        t(lang, "Đóng", "Close"),
                                        false,
                                        false,
                                        pal,
                                        move |_, cx| {
                                            st_close_btn.update(cx, |s, cx| {
                                                s.profile_modal_open = false;
                                                cx.notify();
                                            });
                                        },
                                    ))
                                    .child(
                                        div()
                                            .id("profile-save-btn")
                                            .px(px(14.0))
                                            .py(px(7.0))
                                            .rounded(px(9.0))
                                            .bg(pal.accent)
                                            .text_color(pal.accent_ink)
                                            .text_size(px(13.0))
                                            .font_weight(FontWeight::MEDIUM)
                                            .cursor_pointer()
                                            .hover(move |s| s.bg(pal.accent2))
                                            .on_click(on_save)
                                            .child(t(lang, "Lưu thay đổi", "Save changes")),
                                    ),
                            ),
                    )
                    // Account & data quick actions
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .flex_col()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .text_size(px(12.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(pal.muted)
                                    .child(t(lang, "Tài khoản & dữ liệu", "Account & data")),
                            )
                            .child(
                                div()
                                    .w_full()
                                    .flex()
                                    .flex_wrap()
                                    .items_center()
                                    .gap(px(8.0))
                                    .child({
                                        let fg = pal.accent_fg;
                                        div()
                                            .id("profile-open-sync")
                                            .px(px(11.0))
                                            .py(px(7.0))
                                            .rounded(px(9.0))
                                            .bg(hexa(0x0b7cff, if pal.is_dark { 0.14 } else { 0.08 }))
                                            .border_1()
                                            .border_color(hexa(0x0b7cff, 0.24))
                                            .flex()
                                            .items_center()
                                            .gap(px(6.0))
                                            .text_size(px(12.5))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(fg)
                                            .cursor_pointer()
                                            .hover(move |s| s.bg(hexa(0x0b7cff, if pal.is_dark { 0.22 } else { 0.14 })))
                                            .on_click(move |_, _, cx| {
                                                cx.stop_propagation();
                                                st_sync.update(cx, |s, cx| {
                                                    s.profile_modal_open = false;
                                                    s.sync_open = true;
                                                    cx.notify();
                                                });
                                                call_actions::sync_check(st_sync.clone(), cx);
                                            })
                                            .child(icon(IconKind::Cloud, 13.5, fg))
                                            .child(t(lang, "Đồng bộ tin nhắn", "Sync messages"))
                                    })
                                    .child({
                                        let fg = if pal.is_dark {
                                            crate::ui::theme::hex(0xa78bfa)
                                        } else {
                                            crate::ui::theme::hex(0x6d28d9)
                                        };
                                        div()
                                            .id("profile-open-storage")
                                            .px(px(11.0))
                                            .py(px(7.0))
                                            .rounded(px(9.0))
                                            .bg(hexa(0x8b5cf6, if pal.is_dark { 0.14 } else { 0.08 }))
                                            .border_1()
                                            .border_color(hexa(0x8b5cf6, 0.26))
                                            .flex()
                                            .items_center()
                                            .gap(px(6.0))
                                            .text_size(px(12.5))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(fg)
                                            .cursor_pointer()
                                            .hover(move |s| s.bg(hexa(0x8b5cf6, if pal.is_dark { 0.22 } else { 0.15 })))
                                            .on_click(move |_, _, cx| {
                                                cx.stop_propagation();
                                                st_storage.update(cx, |s, cx| {
                                                    s.profile_modal_open = false;
                                                    s.storage_modal_open = true;
                                                    cx.notify();
                                                });
                                            })
                                            .child(icon(IconKind::PieChart, 13.5, fg))
                                            .child(t(lang, "Dung lượng", "Storage"))
                                    })
                                    .child(
                                        div()
                                            .id("profile-open-settings")
                                            .px(px(11.0))
                                            .py(px(7.0))
                                            .rounded(px(9.0))
                                            .bg(pal.surface2)
                                            .border_1()
                                            .border_color(pal.border)
                                            .flex()
                                            .items_center()
                                            .gap(px(6.0))
                                            .text_size(px(12.5))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(pal.text)
                                            .cursor_pointer()
                                            .hover(move |s| s.bg(pal.surface3))
                                            .on_click(move |_, _, cx| {
                                                cx.stop_propagation();
                                                st_settings.update(cx, |s, cx| {
                                                    s.profile_modal_open = false;
                                                    s.settings_open = true;
                                                    cx.notify();
                                                });
                                            })
                                            .child(icon(IconKind::Settings, 13.5, pal.muted))
                                            .child(t(lang, "Thiết lập Zalux", "Zalux Settings")),
                                    )
                                    .child(
                                        div()
                                            .id("profile-open-logout")
                                            .px(px(11.0))
                                            .py(px(7.0))
                                            .rounded(px(9.0))
                                            .bg(hexa(0xf05d67, if pal.is_dark { 0.14 } else { 0.08 }))
                                            .border_1()
                                            .border_color(hexa(0xf05d67, 0.28))
                                            .flex()
                                            .items_center()
                                            .gap(px(6.0))
                                            .text_size(px(12.5))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(pal.danger)
                                            .cursor_pointer()
                                            .hover(|s| s.bg(hexa(0xf05d67, 0.20)))
                                            .on_click(move |_, _, cx| {
                                                cx.stop_propagation();
                                                st_logout.update(cx, |s, cx| {
                                                    s.profile_modal_open = false;
                                                    s.logout_confirm = true;
                                                    cx.notify();
                                                });
                                            })
                                            .child(icon(IconKind::Logout, 13.5, pal.danger))
                                            .child(t(lang, "Đăng xuất", "Log out")),
                                    ),
                            ),
                    ),
            );

        modal_backdrop(
            "profile-modal-backdrop",
            pal,
            move |_, cx| {
                view_close.update(cx, |this, cx| this.close(cx));
            },
            card,
        )
    }
}

/// Hàm tiện ích nhúng `ProfileModalView` vào cây giao diện gốc (`src/ui/mod.rs`).
pub fn render_profile_modal(view: &Entity<ProfileModalView>) -> AnyElement {
    view.clone().into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(text: &str, mine: bool, sender: &str, ts: i64) -> api::Message {
        api::Message {
            text: text.to_string(),
            mine,
            sender: sender.to_string(),
            ts,
            ..Default::default()
        }
    }

    fn thread(group: bool, oa: bool, presence: &str, id: &str) -> api::Thread {
        api::Thread {
            group,
            oa,
            presence: presence.to_string(),
            id: id.to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn identity_sub_theo_loai_thread() {
        assert_eq!(
            identity_sub(&thread(false, false, "1", "999"), 0),
            "Đang hoạt động"
        );
        assert_eq!(
            identity_sub(&thread(false, false, "", "999"), 0),
            "Tài khoản Zalo"
        );
        assert_eq!(
            identity_sub(&thread(true, false, "", "g1"), 5),
            "5 thành viên"
        );
        assert_eq!(identity_sub(&thread(true, false, "", "g1"), 0), "Nhóm");
        assert_eq!(
            identity_sub(&thread(false, true, "1", "oa"), 0),
            "Tài khoản Zalo OA"
        );
    }

    #[test]
    fn links_trich_tu_text_dedupe_moi_nhat_truoc() {
        let messages = vec![
            msg("xem https://zalo.me/blog/chao-moi-nguoi nhé", false, "", 1),
            msg(
                "https://zalo.me/blog/chao-moi-nguoi và https://zdn.vn/a",
                false,
                "",
                2,
            ),
            msg("không có link", false, "", 3),
        ];
        let links = extract_links(&messages, 10);
        assert_eq!(links.len(), 2);
        assert_eq!(links[0].url, "https://zalo.me/blog/chao-moi-nguoi");
        assert_eq!(links[1].url, "https://zdn.vn/a");
        assert_eq!(links[0].label, "zalo.me/blog/chao-moi-nguoi");
    }

    #[test]
    fn video_badge_va_person_sub() {
        assert!(photo_is_video("chat.video.msg"));
        assert!(!photo_is_video("chat.photo"));
        assert!(!photo_is_video(""));
        assert_eq!(person_sub("u1", true, "u1"), "Đây là bạn");
        assert_eq!(person_sub("u2", true, "u1"), "Quản trị nhóm");
        assert_eq!(person_sub("u3", false, "u1"), "Thành viên");
    }
}
