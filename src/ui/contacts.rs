//! Không gian Danh bạ / Bạn bè & các hộp thoại Tạo nhóm / Mời thành viên (100% GPUI).
//!
//! Cấu trúc thành phần giao diện:
//! - [`ContactsPaneView`]: 4 tab (0 Danh sách bạn bè A-Z/Online + tìm kiếm + mở chat + gọi thoại/video +
//!   thêm vào nhóm + hồ sơ + chặn + huỷ kết bạn; 1 Danh sách nhóm + sĩ số + mở chat + rời nhóm;
//!   2 Lời mời kết bạn: Đã nhận [Đồng ý/Từ chối], Đã gửi [Thu hồi], Gợi ý [Kết bạn], kèm tìm theo SĐT;
//!   3 Tìm & Thêm bạn bằng SĐT độc lập).
//! - [`CreateGroupModalView`]: tạo nhóm mới (`/api/group/create/v2`, tối thiểu 2 thành viên).
//! - [`InviteMembersModalView`]: mời bạn bè ngoài nhóm vào nhóm đang mở (`/api/group/invite/v2`).

use std::collections::HashSet;
use std::rc::Rc;
use std::time::Duration;

use gpui::prelude::*;
use crate::ui::zoom::{logical, px};
use gpui::{
    Animation, AnimationExt as _, AnyElement, App, BoxShadow, Context, ElementId, Entity,
    FontWeight, ListAlignment, ListState, MouseButton, ScrollHandle, ScrollStrategy, SharedString,
    Subscription, UniformListScrollHandle, Window, div, ease_out_quint, list, point,
    uniform_list,
};
use gpui_component::Sizable as _;
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::tooltip::Tooltip;

use crate::api;
use crate::app::{AppStore, call_actions, social_actions, spawn_bg};
use crate::i18n::{Lang, t};
use crate::ui::common::{
    action_btn, count_badge, fmt_rel_time, icon_btn, modal_backdrop, modal_header, render_avatar,
    render_group_avatar, vertical_scrollbar,
};
use crate::ui::icons::{IconKind, icon};
use crate::ui::theme::{Palette, hex, hexa, palette};

// ---------------------------------------------------------------------------
// Sidebar Danh bạ (tuỳ chọn cho cột sidebar trái khi rail_tab == 1)
// ---------------------------------------------------------------------------

pub fn render_contacts_sidebar(
    store: &Entity<AppStore>,
    pal: Palette,
    cx: &mut App,
) -> AnyElement {
    let s = store.read(cx);
    let lang = s.lang();
    let tab = s.contacts_tab;
    let friends_count = s.friends.len();
    let groups_count = s.threads.iter().filter(|th| th.group).count();
    let incoming_count = s.incoming_reqs.iter().filter(|r| r.incoming).count();
    let sent_count = s.sent_reqs.len();
    let loading = s.friends_loading || s.reqs_loading;

    let st_reload = store.clone();
    let st_create = store.clone();

    let nav_row = |idx: usize,
                   ico: IconKind,
                   label: &'static str,
                   badge: Option<(usize, bool)>|
     -> AnyElement {
        let active = tab == idx;
        let st = store.clone();
        let bg = if active { pal.accent_soft } else { hexa(0, 0.0) };
        let fg = if active { pal.accent_fg } else { pal.text };
        let ico_fg = if active { pal.accent_fg } else { pal.muted };
        let mut row = div()
            .id(ElementId::Name(SharedString::from(format!(
                "contacts-side-tab-{idx}"
            ))))
            .w_full()
            .flex()
            .items_center()
            .gap(px(10.0))
            .px(px(12.0))
            .py(px(10.0))
            .rounded(px(10.0))
            .bg(bg)
            .cursor_pointer()
            .hover(move |s| s.bg(if active { pal.accent_soft } else { pal.surface2 }))
            .on_click(move |_, _, cx| {
                st.update(cx, |s, cx| {
                    s.contacts_tab = idx;
                    cx.notify();
                });
                if idx == 0 {
                    social_actions::load_contacts_now(st.clone(), cx);
                } else if idx == 2 {
                    social_actions::load_friend_requests_now(st.clone(), cx);
                }
            })
            .child(icon(ico, 17.0, ico_fg))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_size(px(13.5))
                    .font_weight(if active {
                        FontWeight::SEMIBOLD
                    } else {
                        FontWeight::MEDIUM
                    })
                    .text_color(fg)
                    .child(label),
            );
        if let Some((cnt, is_alert)) = badge.filter(|(n, _)| *n > 0) {
            row = row.child(count_badge(
                cnt.to_string(),
                if is_alert { pal.badge } else { pal.surface3 },
                if is_alert { hex(0xffffff) } else { pal.muted },
                is_alert,
            ));
        }
        row.into_any_element()
    };

    div()
        .size_full()
        .flex()
        .flex_col()
        .bg(pal.bg2)
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .px(px(14.0))
                .py(px(12.0))
                .border_b_1()
                .border_color(pal.border)
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(10.0))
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
                .child(icon_btn(
                    "contacts-side-reload",
                    IconKind::Refresh,
                    15.0,
                    loading,
                    pal,
                    move |_, cx| {
                        social_actions::load_contacts_force(st_reload.clone(), cx);
                    },
                )),
        )
        .child(
            div()
                .flex_1()
                .flex()
                .flex_col()
                .gap(px(4.0))
                .p(px(10.0))
                .child(nav_row(
                    0,
                    IconKind::Users,
                    t(lang, "Danh sách bạn bè", "Friends list"),
                    Some((friends_count, false)),
                ))
                .child(nav_row(
                    1,
                    IconKind::Chat,
                    t(lang, "Danh sách nhóm", "Groups list"),
                    Some((groups_count, false)),
                ))
                .child(nav_row(
                    2,
                    IconKind::UserPlus,
                    t(lang, "Lời mời kết bạn", "Friend requests"),
                    if incoming_count > 0 {
                        Some((incoming_count, true))
                    } else {
                        Some((sent_count, false))
                    },
                ))
                .child(nav_row(
                    3,
                    IconKind::Search,
                    t(lang, "Tìm & Thêm bạn (SĐT)", "Find & Add friend (Phone)"),
                    None,
                )),
        )
        .child(
            div()
                .p(px(12.0))
                .border_t_1()
                .border_color(pal.border)
                .child(
                    div()
                        .id("contacts-side-create-group")
                        .w_full()
                        .flex()
                        .items_center()
                        .justify_center()
                        .gap(px(6.0))
                        .py(px(9.0))
                        .px(px(12.0))
                        .rounded(px(10.0))
                        .bg(pal.accent)
                        .text_color(pal.accent_ink)
                        .text_size(px(13.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .cursor_pointer()
                        .hover(move |s| s.bg(pal.accent2))
                        .on_click(move |_, _, cx| {
                            let need_load = st_create.read(cx).friends.is_empty();
                            st_create.update(cx, |s, cx| {
                                s.create_group_open = true;
                                cx.notify();
                            });
                            if need_load {
                                social_actions::load_contacts_now(st_create.clone(), cx);
                            }
                        })
                        .child(icon(IconKind::UserPlus, 15.0, pal.accent_ink))
                        .child(t(lang, "Tạo nhóm mới", "Create new group")),
                ),
        )
        .into_any_element()
}

// ---------------------------------------------------------------------------
// Khung chính Danh bạ (`ContactsPaneView`)
// ---------------------------------------------------------------------------

enum FriendListItem {
    Letter(String),
    Friend(api::FriendItem),
}

pub struct ContactsPaneView {
    store: Entity<AppStore>,
    search_input: Entity<InputState>,
    phone_input: Entity<InputState>,
    greeting_input: Entity<InputState>,
    friends_list_state: ListState,
    groups_scroll: UniformListScrollHandle,
    reqs_scroll: ScrollHandle,
    cached_friends_key: (usize, String, bool, bool),
    cached_friends: Rc<Vec<FriendListItem>>,
    cached_friends_count: usize,
    cached_groups_key: (usize, String),
    cached_groups: Rc<Vec<api::Thread>>,
    only_online: bool,
    sort_az: bool,
    friend_more_menu: Option<(api::FriendItem, f32, f32)>,
    friend_more_gen: u64,
    suggestions_limit: usize,
    phone_searching: bool,
    phone_found: Option<api::UserProfileDetail>,
    phone_error: String,
    last_search_query: String,
    last_lang: Lang,
    _subscriptions: Vec<Subscription>,
}

impl ContactsPaneView {
    /// Trả về `true` nếu tab Danh bạ hiện tại thực sự có nội dung cuộn dọc (`max_offset > 1px`).
    pub fn active_mobile_list_scrollable(&self, cx: &App) -> bool {
        let tab = self.store.read(cx).contacts_tab;
        let max_y = match tab {
            0 => logical(self.friends_list_state.max_offset_for_scrollbar().y),
            1 => logical(self.groups_scroll.0.borrow().base_handle.max_offset().y),
            2 => logical(self.reqs_scroll.max_offset().y),
            _ => 0.0,
        };
        max_y > 1.0
    }

    pub fn new(store: Entity<AppStore>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let lang = store.read(cx).lang();
        let search_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(t(
                lang,
                "Tìm bạn bè hoặc nhóm theo tên…",
                "Search friends or groups by name…",
            ))
        });
        let phone_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(t(
                lang,
                "Nhập số điện thoại (vd: 09xxxxxxxx)…",
                "Enter phone number (e.g. 09xxxxxxxx)…",
            ))
        });
        let greeting_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(t(lang, "Lời chào kết bạn…", "Greeting message…"))
                .default_value(t(
                    lang,
                    "Xin chào, mình muốn kết bạn với bạn!",
                    "Hi, I'd like to add you as a friend!",
                ))
        });

        let mut subs = Vec::new();
        subs.push(cx.observe(&store, |_, _, cx| cx.notify()));
        subs.push(cx.subscribe(&store, |this, _, event, _| {
            if matches!(event, crate::app::AppEvent::ZoomChanged) {
                this.friends_list_state.remeasure();
            }
        }));
        subs.push(
            cx.subscribe_in(&search_input, window, |_this, _inp, _ev: &InputEvent, _w, cx| {
                cx.notify();
            }),
        );
        // Hỗ trợ lọc trực tiếp khi đang gõ IME tiếng Việt (preedit không phát InputEvent::Change).
        subs.push(cx.observe(&search_input, |this, inp, cx| {
            let cur = inp.read(cx).value().to_string();
            if cur != this.last_search_query {
                this.last_search_query = cur;
                cx.notify();
            }
        }));
        subs.push(
            cx.subscribe_in(&phone_input, window, |this, _inp, ev: &InputEvent, _w, cx| {
                if matches!(ev, InputEvent::PressEnter { .. }) {
                    this.trigger_phone_search(cx);
                } else {
                    cx.notify();
                }
            }),
        );
        subs.push(
            cx.subscribe_in(&greeting_input, window, |_this, _inp, _ev: &InputEvent, _w, cx| {
                cx.notify();
            }),
        );

        // Nạp danh bạ lần đầu nếu chưa có dữ liệu.
        if store.read(cx).friends.is_empty() && !store.read(cx).friends_loading {
            social_actions::load_contacts_now(store.clone(), cx);
        }

        Self {
            store,
            search_input,
            phone_input,
            greeting_input,
            friends_list_state: ListState::new(0, ListAlignment::Top, px(280.0)),
            groups_scroll: UniformListScrollHandle::new(),
            reqs_scroll: ScrollHandle::new(),
            cached_friends_key: (usize::MAX, String::new(), false, true),
            cached_friends: Rc::new(Vec::new()),
            cached_friends_count: 0,
            cached_groups_key: (usize::MAX, String::new()),
            cached_groups: Rc::new(Vec::new()),
            only_online: false,
            sort_az: true,
            friend_more_menu: None,
            friend_more_gen: 0,
            suggestions_limit: 18,
            phone_searching: false,
            phone_found: None,
            phone_error: String::new(),
            last_search_query: String::new(),
            last_lang: lang,
            _subscriptions: subs,
        }
    }

    fn sync_placeholders(&mut self, lang: Lang, window: &mut Window, cx: &mut Context<Self>) {
        if self.last_lang == lang {
            return;
        }
        self.last_lang = lang;
        self.search_input.update(cx, |st, cx| {
            st.set_placeholder(
                t(
                    lang,
                    "Tìm bạn bè hoặc nhóm theo tên…",
                    "Search friends or groups by name…",
                ),
                window,
                cx,
            );
        });
        self.phone_input.update(cx, |st, cx| {
            st.set_placeholder(
                t(
                    lang,
                    "Nhập số điện thoại (vd: 09xxxxxxxx)…",
                    "Enter phone number (e.g. 09xxxxxxxx)…",
                ),
                window,
                cx,
            );
        });
        self.greeting_input.update(cx, |st, cx| {
            st.set_placeholder(t(lang, "Lời chào kết bạn…", "Greeting message…"), window, cx);
        });
    }

    fn trigger_phone_search(&mut self, cx: &mut Context<Self>) {
        let phone = self.phone_input.read(cx).value().trim().to_string();
        if phone.is_empty() || self.phone_searching {
            return;
        }
        self.phone_searching = true;
        self.phone_error.clear();
        self.phone_found = None;
        cx.notify();

        cx.spawn(async move |this, cx| {
            let res = spawn_bg(async move { api::find_user_by_phone(&phone).await }).await;
            let _ = this.update(cx, |view, cx| {
                view.phone_searching = false;
                match res {
                    Ok(Ok(user)) => view.phone_found = Some(user),
                    Ok(Err(err)) => view.phone_error = err,
                    Err(err) => view.phone_error = err.to_string(),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn render_top_bar(&self, pal: Palette, lang: Lang, cx: &mut Context<Self>) -> AnyElement {
        let s = self.store.read(cx);
        let tab = s.contacts_tab;
        let query = crate::ui::sidebar::fold_vi_search(self.search_input.read(cx).value().trim());
        let only_online = self.only_online;
        let online_cnt = s.friends.iter().filter(|f| f.online).count();
        let shown_friends = s
            .friends
            .iter()
            .filter(|f| !only_online || f.online)
            .filter(|f| {
                query.is_empty()
                    || crate::ui::sidebar::fold_vi_search(&f.name).contains(&query)
                    || (!f.zalo_name.is_empty()
                        && crate::ui::sidebar::fold_vi_search(&f.zalo_name).contains(&query))
            })
            .count();
        let groups_cnt = s
            .threads
            .iter()
            .filter(|th| th.group)
            .filter(|th| {
                query.is_empty() || crate::ui::sidebar::fold_vi_search(&th.name).contains(&query)
            })
            .count();
        let incoming_cnt = s.incoming_reqs.iter().filter(|r| r.incoming).count();
        let sent_cnt = s.sent_reqs.len();
        let friends_loading = s.friends_loading;
        let reqs_loading = s.reqs_loading;

        let (hdr_ico, hdr_title, hdr_sub) = match tab {
            0 => (
                IconKind::Users,
                t(lang, "Danh sách bạn bè", "Friends list").to_string(),
                format!(
                    "{shown_friends} {} · {online_cnt} {}",
                    t(lang, "hiển thị", "shown"),
                    t(lang, "đang hoạt động", "online")
                ),
            ),
            1 => (
                IconKind::Chat,
                format!("{} ({groups_cnt})", t(lang, "Danh sách nhóm", "Groups list")),
                t(
                    lang,
                    "Nhóm đã tham gia đồng bộ từ Zalo",
                    "Joined groups synced from Zalo",
                )
                .to_string(),
            ),
            2 => (
                IconKind::UserPlus,
                t(lang, "Lời mời kết bạn", "Friend requests").to_string(),
                format!(
                    "{incoming_cnt} {} · {sent_cnt} {}",
                    t(lang, "đã nhận", "received"),
                    t(lang, "đã gửi", "sent")
                ),
            ),
            _ => (
                IconKind::Search,
                t(
                    lang,
                    "Tìm & Thêm bạn bằng số điện thoại",
                    "Find & Add friend by phone number",
                )
                .to_string(),
                t(
                    lang,
                    "Nhập số điện thoại Việt Nam (vd: 09xxxxxxxx)",
                    "Enter phone number (e.g. 09xxxxxxxx)",
                )
                .to_string(),
            ),
        };

        let right_action: Option<AnyElement> = match tab {
            0 => {
                let st_mgr = self.store.clone();
                let st_refresh = self.store.clone();
                Some(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .flex_shrink_0()
                        .child(
                            div()
                                .id("contacts-top-manage-friends")
                                .h(px(32.0))
                                .px(px(11.0))
                                .rounded(px(9.0))
                                .bg(pal.accent_soft)
                                .border_1()
                                .border_color(hexa(0x3f9bff, 0.30))
                                .flex()
                                .items_center()
                                .gap(px(6.0))
                                .cursor_pointer()
                                .text_size(px(12.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(pal.accent_fg)
                                .hover(move |s| s.bg(pal.surface3))
                                .on_click(move |_, _, cx| {
                                    cx.stop_propagation();
                                    st_mgr.update(cx, |s, cx| {
                                        s.close_popovers();
                                        s.contact_manager_open = Some(0);
                                        cx.notify();
                                    });
                                })
                                .child(icon(IconKind::Users, 14.5, pal.accent_fg))
                                .child(t(lang, "Quản lý bạn bè", "Manage friends")),
                        )
                        .child(contact_tip_icon_btn(
                            "contacts-top-refresh",
                            IconKind::Refresh,
                            15.5,
                            if friends_loading {
                                t(lang, "Đang tải lại…", "Refreshing…")
                            } else {
                                t(lang, "Làm mới danh sách bạn", "Refresh friends")
                            },
                            false,
                            pal,
                            move |_, _, cx| {
                                social_actions::load_contacts_force(st_refresh.clone(), cx);
                            },
                        ))
                        .into_any_element(),
                )
            }
            1 => {
                let st_mgr = self.store.clone();
                let st_refresh = self.store.clone();
                Some(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .flex_shrink_0()
                        .child(
                            div()
                                .id("contacts-top-manage-groups")
                                .h(px(32.0))
                                .px(px(11.0))
                                .rounded(px(9.0))
                                .bg(pal.accent_soft)
                                .border_1()
                                .border_color(hexa(0x3f9bff, 0.30))
                                .flex()
                                .items_center()
                                .gap(px(6.0))
                                .cursor_pointer()
                                .text_size(px(12.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(pal.accent_fg)
                                .hover(move |s| s.bg(pal.surface3))
                                .on_click(move |_, _, cx| {
                                    cx.stop_propagation();
                                    st_mgr.update(cx, |s, cx| {
                                        s.close_popovers();
                                        s.contact_manager_open = Some(1);
                                        cx.notify();
                                    });
                                })
                                .child(icon(IconKind::Users, 14.5, pal.accent_fg))
                                .child(t(lang, "Quản lý nhóm", "Manage groups")),
                        )
                        .child(contact_tip_icon_btn(
                            "contacts-groups-refresh",
                            IconKind::Refresh,
                            15.5,
                            t(lang, "Làm mới danh sách nhóm", "Refresh groups"),
                            false,
                            pal,
                            move |_, _, cx| {
                                social_actions::load_contacts_force(st_refresh.clone(), cx);
                            },
                        ))
                        .into_any_element(),
                )
            }
            2 => {
                let st_req_refresh = self.store.clone();
                Some(contact_tip_icon_btn(
                    "contacts-reqs-refresh",
                    IconKind::Refresh,
                    15.5,
                    if reqs_loading {
                        t(lang, "Đang tải…", "Loading…")
                    } else {
                        t(lang, "Làm mới lời mời kết bạn", "Refresh requests")
                    },
                    false,
                    pal,
                    move |_, _, cx| {
                        social_actions::load_friend_requests_now(st_req_refresh.clone(), cx);
                    },
                ))
            }
            _ => None,
        };

        div()
            .h(px(58.0))
            .flex_shrink_0()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(12.0))
            .px(px(20.0))
            .bg(pal.glass)
            .border_b_1()
            .border_color(pal.border)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(11.0))
                    .min_w_0()
                    .child(icon(hdr_ico, 18.0, pal.accent_fg))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .min_w_0()
                            .child(
                                div()
                                    .text_size(px(15.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(pal.text)
                                    .truncate()
                                    .child(hdr_title),
                            )
                            .child(
                                div()
                                    .text_size(px(11.5))
                                    .text_color(pal.muted)
                                    .truncate()
                                    .child(hdr_sub),
                            ),
                    ),
            )
            .when_some(right_action, |el, btn| el.child(btn))
            .into_any_element()
    }

    fn render_friends_tab(
        &mut self,
        pal: Palette,
        lang: Lang,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (loading, total_friends, online_cnt) = {
            let s = self.store.read(cx);
            (
                s.friends_loading,
                s.friends.len(),
                s.friends.iter().filter(|f| f.online).count(),
            )
        };
        let query = crate::ui::sidebar::fold_vi_search(self.search_input.read(cx).value().trim());
        let only_online = self.only_online;
        let sort_az = self.sort_az;

        // Cache danh sách bạn bè đã lọc/sắp xếp & ảo hoá bằng `gpui::list` để >500 bạn cuộn 120Hz không lag.
        let key = (total_friends, query.clone(), only_online, sort_az);
        if self.cached_friends_key != key {
            let all = self.store.read(cx).friends.clone();
            let mut rows: Vec<api::FriendItem> = all
                .into_iter()
                .filter(|f| !only_online || f.online)
                .filter(|f| {
                    query.is_empty()
                        || crate::ui::sidebar::fold_vi_search(&f.name).contains(&query)
                        || (!f.zalo_name.is_empty()
                            && crate::ui::sidebar::fold_vi_search(&f.zalo_name).contains(&query))
                })
                .collect();
            rows.sort_by(|a, b| {
                if sort_az {
                    a.name.to_lowercase().cmp(&b.name.to_lowercase())
                } else {
                    b.online
                        .cmp(&a.online)
                        .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
                }
            });
            self.cached_friends_count = rows.len();
            let mut flat = Vec::with_capacity(rows.len() + 28);
            let mut last_letter = String::new();
            for f in rows {
                if sort_az {
                    let letter = f
                        .name
                        .trim()
                        .chars()
                        .next()
                        .map(|c| c.to_uppercase().to_string())
                        .unwrap_or_else(|| "#".to_string());
                    if letter != last_letter {
                        last_letter = letter.clone();
                        flat.push(FriendListItem::Letter(letter));
                    }
                }
                flat.push(FriendListItem::Friend(f));
            }
            let flat_len = flat.len();
            self.cached_friends = Rc::new(flat);
            self.cached_friends_key = key;
            self.friends_list_state.reset(flat_len);
        }

        let shown_count = self.cached_friends_count;

        let chip = |id: &'static str, label: String, active: bool, pal: Palette| {
            div()
                .id(id)
                .px(px(11.0))
                .py(px(6.0))
                .rounded_full()
                .bg(if active { pal.accent_soft } else { pal.surface2 })
                .border_1()
                .border_color(if active { pal.accent } else { pal.border })
                .text_color(if active { pal.accent_fg } else { pal.text2 })
                .text_size(px(12.5))
                .font_weight(if active {
                    FontWeight::SEMIBOLD
                } else {
                    FontWeight::MEDIUM
                })
                .cursor_pointer()
                .hover(move |s| s.bg(if active { pal.accent_soft } else { pal.surface3 }))
                .child(label)
        };

        let toolbar = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(8.0))
            .px(px(20.0))
            .py(px(12.0))
            .border_b_1()
            .border_color(pal.line_soft)
            .child(
                div()
                    .flex_1()
                    .min_w(px(200.0))
                    .child(Input::new(&self.search_input).small().cleanable(true)),
            )
            .child(
                chip(
                    "friends-chip-all",
                    format!("{} ({})", t(lang, "Tất cả", "All"), shown_count),
                    !only_online,
                    pal,
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    this.only_online = false;
                    cx.notify();
                })),
            )
            .child(
                chip(
                    "friends-chip-online",
                    format!("{} ({online_cnt})", t(lang, "Đang hoạt động", "Online")),
                    only_online,
                    pal,
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    this.only_online = true;
                    cx.notify();
                })),
            )
            .child(
                chip(
                    "friends-chip-sort",
                    if sort_az {
                        t(lang, "Tên A → Z", "Name A → Z").to_string()
                    } else {
                        t(lang, "Online trước", "Online first").to_string()
                    },
                    false,
                    pal,
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    this.sort_az = !this.sort_az;
                    cx.notify();
                })),
            );

        let view_entity = cx.entity().clone();
        let body: AnyElement = if loading && shown_count == 0 {
            empty_notice(
                t(
                    lang,
                    "Đang tải danh sách bạn bè từ Zalo…",
                    "Loading friends list from Zalo…",
                ),
                pal,
            )
        } else if shown_count == 0 {
            empty_notice(
                t(
                    lang,
                    "Không tìm thấy bạn bè phù hợp",
                    "No matching friends found",
                ),
                pal,
            )
        } else {
            let items_rc = self.cached_friends.clone();
            let total_friends_items = items_rc.len();
            let mobile_pad = self.store.read(cx).mobile_layout;
            let store_item = self.store.clone();
            let vlist = list(self.friends_list_state.clone(), move |ix, _window, cx| {
                let Some(entry) = items_rc.get(ix) else {
                    return div().into_any_element();
                };
                let is_last_mobile = mobile_pad && ix + 1 == total_friends_items;
                match entry {
                    FriendListItem::Letter(letter) => div()
                        .w_full()
                        .px(px(22.0))
                        .pt(px(12.0))
                        .pb(px(4.0))
                        .text_size(px(11.5))
                        .font_weight(FontWeight::BOLD)
                        .text_color(pal.accent_fg)
                        .child(letter.clone())
                        .into_any_element(),
                    FriendListItem::Friend(f) => {
                        let av = render_avatar(&store_item, &f.avatar, &f.name, 40.0, f.online, pal, cx);
                        let sub = if f.online {
                            t(lang, "Đang hoạt động", "Online").to_string()
                        } else if !f.sdob.is_empty() {
                            format!("{}: {}", t(lang, "Sinh nhật", "Birthday"), f.sdob)
                        } else {
                            t(lang, "Bạn bè", "Friend").to_string()
                        };
                        let sub_color = if f.online { pal.green } else { pal.muted };

                        let st_chat = store_item.clone();
                        let uid_chat = f.uid.clone();

                        let st_audio = store_item.clone();
                        let uid_audio = f.uid.clone();
                        let name_audio = f.name.clone();
                        let av_audio = f.avatar.clone();

                        let st_video = store_item.clone();
                        let uid_video = f.uid.clone();
                        let name_video = f.name.clone();
                        let av_video = f.avatar.clone();

                        let st_info = store_item.clone();
                        let info_member = api::GroupMember {
                            uid: f.uid.clone(),
                            name: f.name.clone(),
                            avatar: f.avatar.clone(),
                            ..Default::default()
                        };

                        let view_more = view_entity.clone();
                        let friend_more = f.clone();
                        let uid_key = f.uid.clone();

                        div()
                            .w_full()
                            .px(px(14.0))
                            .py(px(3.5))
                            .when(is_last_mobile, |d| d.pb(px(88.0)))
                            .child(
                                div()
                                    .id(ElementId::Name(SharedString::from(format!(
                                        "friend-row-{uid_key}"
                                    ))))
                                    .min_h(px(56.0))
                                    .flex()
                                    .items_center()
                                    .gap(px(11.0))
                                    .px(px(12.0))
                                    .py(px(8.0))
                                    .rounded(px(12.0))
                                    .bg(pal.surface)
                                    .border_1()
                                    .border_color(pal.border)
                                    .cursor_pointer()
                                    .hover(move |s| s.bg(pal.surface2))
                                    .on_click(move |_, _, cx| {
                                        cx.stop_propagation();
                                        social_actions::open_person_card(
                                            st_info.clone(),
                                            info_member.clone(),
                                            cx,
                                        );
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
                                                    .text_size(px(13.5))
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(pal.text)
                                                    .truncate()
                                                    .child(f.name.clone()),
                                            )
                                            .child(
                                                div()
                                                    .text_size(px(11.5))
                                                    .text_color(sub_color)
                                                    .truncate()
                                                    .child(sub),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .id(ElementId::Name(SharedString::from(format!(
                                                "fr-acts-{uid_key}"
                                            ))))
                                            .flex()
                                            .items_center()
                                            .gap(px(4.0))
                                            .flex_shrink_0()
                                            .on_click(|_, _, cx| cx.stop_propagation())
                                            .child(contact_tip_icon_btn(
                                                ElementId::Name(SharedString::from(format!(
                                                    "fr-chat-{uid_key}"
                                                ))),
                                                IconKind::Chat,
                                                15.5,
                                                t(lang, "Nhắn tin", "Message"),
                                                true,
                                                pal,
                                                move |_, _, cx| {
                                                    social_actions::open_direct_chat(
                                                        st_chat.clone(),
                                                        uid_chat.clone(),
                                                        cx,
                                                    );
                                                },
                                            ))
                                            .child(contact_tip_icon_btn(
                                                ElementId::Name(SharedString::from(format!(
                                                    "fr-call-{uid_key}"
                                                ))),
                                                IconKind::Phone,
                                                15.5,
                                                t(lang, "Gọi thoại", "Voice call"),
                                                false,
                                                pal,
                                                move |_, _, cx| {
                                                    call_actions::start_call_with_peer(
                                                        st_audio.clone(),
                                                        uid_audio.clone(),
                                                        name_audio.clone(),
                                                        av_audio.clone(),
                                                        false,
                                                        cx,
                                                    );
                                                },
                                            ))
                                            .child(contact_tip_icon_btn(
                                                ElementId::Name(SharedString::from(format!(
                                                    "fr-vcall-{uid_key}"
                                                ))),
                                                IconKind::Video,
                                                15.5,
                                                t(lang, "Gọi video", "Video call"),
                                                false,
                                                pal,
                                                move |_, _, cx| {
                                                    call_actions::start_call_with_peer(
                                                        st_video.clone(),
                                                        uid_video.clone(),
                                                        name_video.clone(),
                                                        av_video.clone(),
                                                        true,
                                                        cx,
                                                    );
                                                },
                                            ))
                                            .child(contact_tip_icon_btn(
                                                ElementId::Name(SharedString::from(format!(
                                                    "fr-more-{uid_key}"
                                                ))),
                                                IconKind::MoreHoriz,
                                                16.0,
                                                t(lang, "Tuỳ chọn khác", "More options"),
                                                false,
                                                pal,
                                                move |ev, _, cx| {
                                                    let x = logical(ev.position.x);
                                                    let y = logical(ev.position.y);
                                                    let f_open = friend_more.clone();
                                                    view_more.update(cx, |this, cx| {
                                                        let same = this
                                                            .friend_more_menu
                                                            .as_ref()
                                                            .is_some_and(|(cur, _, _)| cur.uid == f_open.uid);
                                                        if same {
                                                            this.friend_more_menu = None;
                                                        } else {
                                                            this.friend_more_menu = Some((f_open, x, y));
                                                            this.friend_more_gen =
                                                                this.friend_more_gen.wrapping_add(1);
                                                        }
                                                        cx.notify();
                                                    });
                                                },
                                            )),
                                    ),
                            )
                            .into_any_element()
                    }
                }
            })
            .w_full()
            .h_full();

            div()
                .relative()
                .flex_1()
                .min_h_0()
                .w_full()
                .overflow_hidden()
                .child(vlist)
                .child(vertical_scrollbar(
                    "contacts-friends-scrollbar",
                    &self.friends_list_state,
                    pal,
                ))
                .into_any_element()
        };

        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .child(toolbar)
            .child(body)
            .into_any_element()
    }

    fn render_groups_tab(
        &mut self,
        pal: Palette,
        lang: Lang,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let query = crate::ui::sidebar::fold_vi_search(self.search_input.read(cx).value().trim());
        let threads_len = self.store.read(cx).threads.len();
        let gkey = (threads_len, query.clone());
        if self.cached_groups_key != gkey {
            let groups: Vec<api::Thread> = self
                .store
                .read(cx)
                .threads
                .iter()
                .filter(|th| th.group)
                .filter(|th| {
                    query.is_empty()
                        || crate::ui::sidebar::fold_vi_search(&th.name).contains(&query)
                })
                .cloned()
                .collect();
            self.cached_groups = Rc::new(groups);
            self.cached_groups_key = gkey;
            self.groups_scroll.scroll_to_item(0, ScrollStrategy::Top);
        }
        let groups_len = self.cached_groups.len();

        let toolbar = div()
            .flex()
            .items_center()
            .gap(px(10.0))
            .px(px(20.0))
            .py(px(12.0))
            .border_b_1()
            .border_color(pal.line_soft)
            .child(
                div()
                    .flex_1()
                    .child(Input::new(&self.search_input).small().cleanable(true)),
            )
            .child(
                div()
                    .text_size(px(12.0))
                    .text_color(pal.muted)
                    .child(format!(
                        "{} {}",
                        groups_len,
                        t(lang, "nhóm", "groups")
                    )),
            );

        let body: AnyElement = if groups_len == 0 {
            empty_notice(
                t(lang, "Chưa có nhóm nào khớp", "No matching groups"),
                pal,
            )
        } else {
            let groups_rc = self.cached_groups.clone();
            let mobile_pad = self.store.read(cx).mobile_layout;
            let store_item = self.store.clone();
            let vlist = uniform_list(
                "contacts-groups-list",
                groups_len + usize::from(mobile_pad),
                move |range, _window, cx| {
                range
                    .map(|ix| {
                let Some(g) = groups_rc.get(ix) else {
                    return div().h(px(64.0)).into_any_element();
                };
                let av = render_group_avatar(
                    &store_item,
                    &g.avatar,
                    &g.name,
                    &g.member_avatars,
                    g.member,
                    40.0,
                    pal.surface,
                    pal,
                    cx,
                );
                let sub = if g.member > 0 {
                    format!("{} {}", g.member, t(lang, "thành viên", "members"))
                } else {
                    t(lang, "Nhóm trò chuyện", "Group chat").to_string()
                };

                let gid_open = g.id.clone();
                let st_open = store_item.clone();
                let gid_leave = g.id.clone();
                let gname_leave = g.name.clone();
                let st_leave = store_item.clone();
                let gid_key = g.id.clone();

                div()
                    .w_full()
                    .h(px(64.0))
                    .px(px(16.0))
                    .py(px(4.0))
                    .child(
                        div()
                            .id(ElementId::Name(SharedString::from(format!(
                                "group-row-{gid_key}"
                            ))))
                            .h(px(56.0))
                            .flex()
                            .items_center()
                            .gap(px(12.0))
                            .px(px(14.0))
                            .py(px(8.0))
                            .rounded(px(12.0))
                            .bg(pal.surface)
                            .border_1()
                            .border_color(pal.border)
                            .hover(move |s| s.bg(pal.surface2))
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
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(pal.text)
                                            .truncate()
                                            .child(g.name.clone()),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(11.5))
                                            .text_color(pal.muted)
                                            .truncate()
                                            .child(sub),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(8.0))
                                    .flex_shrink_0()
                                    .child(action_btn(
                                        ElementId::Name(SharedString::from(format!(
                                            "grp-open-{gid_key}"
                                        ))),
                                        t(lang, "Mở nhóm", "Open group"),
                                        true,
                                        false,
                                        pal,
                                        move |_, cx| {
                                            social_actions::open_direct_chat(
                                                st_open.clone(),
                                                gid_open.clone(),
                                                cx,
                                            );
                                        },
                                    ))
                                    .child(action_btn(
                                        ElementId::Name(SharedString::from(format!(
                                            "grp-leave-{gid_key}"
                                        ))),
                                        t(lang, "Rời nhóm", "Leave group"),
                                        false,
                                        true,
                                        pal,
                                        move |_, cx| {
                                            social_actions::group_leave_now(
                                                st_leave.clone(),
                                                gid_leave.clone(),
                                                gname_leave.clone(),
                                                cx,
                                            );
                                        },
                                    )),
                            ),
                    )
                    .into_any_element()
                    })
                    .collect()
            })
            .track_scroll(&self.groups_scroll)
            .w_full()
            .h_full();

            div()
                .relative()
                .flex_1()
                .min_h_0()
                .w_full()
                .overflow_hidden()
                .child(vlist)
                .child(vertical_scrollbar(
                    "contacts-groups-scrollbar",
                    &self.groups_scroll,
                    pal,
                ))
                .into_any_element()
        };

        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .child(toolbar)
            .child(body)
            .into_any_element()
    }

    fn render_find_by_phone_card(
        &self,
        pal: Palette,
        lang: Lang,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let searching = self.phone_searching;
        let err = self.phone_error.clone();
        let found = self.phone_found.clone();

        let mut card = div()
            .flex()
            .flex_col()
            .gap(px(12.0))
            .p(px(16.0))
            .rounded(px(14.0))
            .bg(pal.surface)
            .border_1()
            .border_color(pal.border)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(icon(IconKind::Search, 16.0, pal.accent_fg))
                    .child(
                        div()
                            .text_size(px(14.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(pal.text)
                            .child(t(
                                lang,
                                "Tìm & Thêm bạn bằng số điện thoại",
                                "Find & Add friend by phone number",
                            )),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        div()
                            .flex_1()
                            .child(Input::new(&self.phone_input).small().cleanable(true)),
                    )
                    .child(
                        div()
                            .id("contacts-phone-search-btn")
                            .px(px(14.0))
                            .py(px(7.0))
                            .rounded(px(9.0))
                            .bg(pal.accent)
                            .text_color(pal.accent_ink)
                            .text_size(px(13.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .cursor_pointer()
                            .hover(move |s| s.bg(pal.accent2))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.trigger_phone_search(cx);
                            }))
                            .child(if searching {
                                t(lang, "Đang tìm…", "Searching…")
                            } else {
                                t(lang, "Tìm kiếm", "Search")
                            }),
                    ),
            );

        if !err.is_empty() {
            card = card.child(
                div()
                    .px(px(12.0))
                    .py(px(8.0))
                    .rounded(px(9.0))
                    .bg(hexa(0xf05d67, 0.14))
                    .border_1()
                    .border_color(hexa(0xf05d67, 0.35))
                    .text_size(px(12.5))
                    .text_color(pal.danger)
                    .child(err),
            );
        }

        if let Some(u) = found {
            let av = render_avatar(&self.store, &u.avatar, &u.name, 58.0, u.online, pal, cx);
            let mut meta_parts = Vec::new();
            if u.gender == 1 {
                meta_parts.push(t(lang, "Nữ", "Female").to_string());
            } else if u.gender == 0 {
                meta_parts.push(t(lang, "Nam", "Male").to_string());
            }
            if !u.sdob.is_empty() {
                meta_parts.push(u.sdob.clone());
            }
            if !u.phone.is_empty() {
                meta_parts.push(u.phone.clone());
            }
            let meta_line = meta_parts.join(" · ");

            let st_msg = self.store.clone();
            let uid_msg = u.uid.clone();

            let mut user_box = div()
                .flex()
                .flex_col()
                .gap(px(10.0))
                .p(px(14.0))
                .rounded(px(12.0))
                .bg(pal.surface2)
                .border_1()
                .border_color(pal.border)
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(12.0))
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
                                        .text_size(px(15.0))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(pal.text)
                                        .truncate()
                                        .child(u.name.clone()),
                                )
                                .child(
                                    div()
                                        .text_size(px(12.0))
                                        .text_color(pal.muted)
                                        .truncate()
                                        .child(meta_line),
                                ),
                        ),
                );

            if u.is_friend {
                user_box = user_box.child(
                    div().flex().justify_end().child(action_btn(
                        "phone-found-chat-now",
                        t(lang, "Nhắn tin ngay", "Message now"),
                        true,
                        false,
                        pal,
                        move |_, cx| {
                            social_actions::open_direct_chat(st_msg.clone(), uid_msg.clone(), cx);
                        },
                    )),
                );
            } else {
                let st_req = self.store.clone();
                let uid_req = u.uid.clone();
                let name_req = u.name.clone();
                let greeting_val = self.greeting_input.read(cx).value().to_string();

                user_box = user_box
                    .child(Input::new(&self.greeting_input).small())
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_end()
                            .gap(px(8.0))
                            .child(action_btn(
                                "phone-found-msg",
                                t(lang, "Nhắn tin", "Message"),
                                false,
                                false,
                                pal,
                                move |_, cx| {
                                    social_actions::open_direct_chat(
                                        st_msg.clone(),
                                        uid_msg.clone(),
                                        cx,
                                    );
                                },
                            ))
                            .child(action_btn(
                                "phone-found-send-req",
                                t(lang, "Gửi lời mời kết bạn", "Send friend request"),
                                true,
                                false,
                                pal,
                                move |_, cx| {
                                    social_actions::send_friend_req_now(
                                        st_req.clone(),
                                        uid_req.clone(),
                                        name_req.clone(),
                                        greeting_val.clone(),
                                        cx,
                                    );
                                },
                            )),
                    );
            }

            card = card.child(user_box);
        }

        card.into_any_element()
    }

    fn render_friend_more_popup(
        &self,
        f: &api::FriendItem,
        click_x: f32,
        click_y: f32,
        window: &Window,
        pal: Palette,
        lang: Lang,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let vp = window.viewport_size();
        let vw = logical(vp.width).max(360.0);
        let vh = logical(vp.height).max(400.0);
        let side_w = if vw < 900.0 {
            0.0
        } else if vw < 1060.0 {
            286.0
        } else {
            320.0
        };
        let pane_x = 64.0 + side_w;
        let pane_w = (vw - pane_x).max(260.0);
        let menu_w = 196.0f32;
        let menu_h = 166.0f32;

        let rel_x = (click_x - pane_x - menu_w + 18.0).clamp(10.0, (pane_w - menu_w - 10.0).max(10.0));
        let rel_y = if click_y + menu_h + 14.0 > vh {
            (click_y - menu_h - 8.0).max(10.0)
        } else {
            (click_y + 8.0).min((vh - menu_h - 10.0).max(10.0))
        };

        let make_item = |id: &'static str,
                         ico: IconKind,
                         label: &'static str,
                         danger: bool,
                         on_click: Box<dyn Fn(&mut App) + 'static>| {
            let fg = if danger { pal.danger } else { pal.text };
            let ico_fg = if danger { pal.danger } else { pal.muted };
            let hover_bg = if danger {
                hexa(0xf05d67, 0.14)
            } else {
                pal.surface3
            };
            div()
                .id(id)
                .w_full()
                .px(px(10.0))
                .py(px(8.0))
                .rounded(px(8.0))
                .flex()
                .items_center()
                .gap(px(9.0))
                .text_size(px(12.5))
                .font_weight(FontWeight::MEDIUM)
                .text_color(fg)
                .cursor_pointer()
                .hover(move |s| s.bg(hover_bg))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    this.friend_more_menu = None;
                    cx.notify();
                    on_click(cx);
                }))
                .child(icon(ico, 14.5, ico_fg))
                .child(label)
        };

        let st_grp = self.store.clone();
        let uid_grp = f.uid.clone();

        let st_prof = self.store.clone();
        let member_prof = api::GroupMember {
            uid: f.uid.clone(),
            global: f.uid.clone(),
            name: f.name.clone(),
            avatar: f.avatar.clone(),
            admin: false,
        };

        let st_block = self.store.clone();
        let uid_block = f.uid.clone();

        let st_unfriend = self.store.clone();
        let uid_unfriend = f.uid.clone();
        let name_unfriend = f.name.clone();

        let menu = div()
            .id("friend-more-popup-card")
            .absolute()
            .left(px(rel_x))
            .top(px(rel_y))
            .w(px(menu_w))
            .p(px(5.0))
            .rounded(px(12.0))
            .bg(pal.glass)
            .border_1()
            .border_color(pal.border_strong)
            .shadow(vec![BoxShadow {
                color: hexa(0x000000, if pal.is_dark { 0.48 } else { 0.16 }),
                offset: point(px(0.0), px(8.0)),
                blur_radius: px(24.0),
                spread_radius: px(0.0),
                inset: false,
            }])
            .occlude()
            .flex()
            .flex_col()
            .gap(px(2.0))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(make_item(
                "fmenu-add-grp",
                IconKind::UserPlus,
                t(lang, "Thêm vào nhóm", "Add to group"),
                false,
                Box::new(move |cx| {
                    st_grp.update(cx, |s, cx| {
                        s.add_to_group_for = Some(uid_grp.clone());
                        cx.notify();
                    });
                }),
            ))
            .child(make_item(
                "fmenu-profile",
                IconKind::Info,
                t(lang, "Xem hồ sơ", "View profile"),
                false,
                Box::new(move |cx| {
                    social_actions::open_person_card(st_prof.clone(), member_prof.clone(), cx);
                }),
            ))
            .child(make_item(
                "fmenu-block",
                IconKind::Shield,
                t(lang, "Chặn người này", "Block contact"),
                false,
                Box::new(move |cx| {
                    social_actions::block_friend_now(st_block.clone(), uid_block.clone(), true, cx);
                }),
            ))
            .child(div().my(px(2.0)).h(px(1.0)).w_full().bg(pal.border))
            .child(make_item(
                "fmenu-unfriend",
                IconKind::Trash,
                t(lang, "Huỷ kết bạn", "Unfriend"),
                true,
                Box::new(move |cx| {
                    social_actions::remove_friend_now(
                        st_unfriend.clone(),
                        uid_unfriend.clone(),
                        name_unfriend.clone(),
                        cx,
                    );
                }),
            ))
            .with_animation(
                ("friend-more-popup-in", self.friend_more_gen),
                Animation::new(Duration::from_millis(160)).with_easing(ease_out_quint()),
                |el, delta| el.opacity(0.2 + 0.8 * delta).mt(px(-(1.0 - delta) * 6.0)),
            );

        div()
            .id("friend-more-popup-scrim")
            .absolute()
            .top_0()
            .left_0()
            .right_0()
            .bottom_0()
            .occlude()
            .on_scroll(|_, _, cx| cx.stop_propagation())
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    cx.stop_propagation();
                    this.friend_more_menu = None;
                    cx.notify();
                }),
            )
            .child(menu)
            .into_any_element()
    }

    fn render_requests_tab(
        &self,
        pal: Palette,
        lang: Lang,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let s = self.store.read(cx);
        let loading = s.reqs_loading;
        let incoming: Vec<api::FriendRequest> = s
            .incoming_reqs
            .iter()
            .filter(|r| r.incoming)
            .cloned()
            .collect();
        let suggestions: Vec<api::FriendRequest> = s
            .incoming_reqs
            .iter()
            .filter(|r| !r.incoming)
            .cloned()
            .collect();
        let sent = s.sent_reqs.clone();

        let vw = logical(window.viewport_size().width);
        let is_mobile_req = vw > 100.0 && vw < crate::ui::MOBILE_BP as f32;
        let side_w = if is_mobile_req {
            0.0
        } else if vw > 100.0 && vw < 1060.0 {
            286.0
        } else {
            320.0
        };
        let rail_w = if is_mobile_req { 0.0 } else { 64.0 };
        let pane_w = if vw > 100.0 {
            (vw - rail_w - side_w).max(280.0)
        } else {
            780.0
        };
        let compact_cards = pane_w < 620.0;
        let card_w = if compact_cards {
            (pane_w - 32.0).clamp(240.0, 560.0)
        } else {
            286.0
        };

        let summary_pill = |label: String, highlight: bool| {
            div()
                .px(px(10.0))
                .py(px(4.5))
                .rounded_full()
                .bg(if highlight { pal.accent_soft } else { pal.surface2 })
                .border_1()
                .border_color(if highlight { pal.accent } else { pal.border })
                .text_size(px(11.5))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(if highlight { pal.accent_fg } else { pal.text2 })
                .whitespace_nowrap()
                .child(label)
        };

        let card_btn = |id: ElementId,
                        ico: IconKind,
                        label: &'static str,
                        primary: bool,
                        pal: Palette,
                        on_click: Box<dyn Fn(&mut Window, &mut App) + 'static>|
         -> AnyElement {
            let (bg, hover_bg, fg, border) = if primary {
                (pal.accent, pal.accent2, pal.accent_ink, pal.accent)
            } else {
                (pal.surface2, pal.surface3, pal.text, pal.border)
            };
            div()
                .id(id)
                .flex_1()
                .h(px(32.0))
                .px(px(10.0))
                .rounded(px(8.0))
                .bg(bg)
                .border_1()
                .border_color(border)
                .flex()
                .items_center()
                .justify_center()
                .gap(px(5.0))
                .text_size(px(12.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(fg)
                .whitespace_nowrap()
                .cursor_pointer()
                .hover(move |s| s.bg(hover_bg))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(move |_, window, cx| {
                    cx.stop_propagation();
                    on_click(window, cx);
                })
                .child(icon(ico, 13.0, fg))
                .child(label)
                .into_any_element()
        };

        let mut scroller = div()
            .id("friend-reqs-scroll")
            .flex_1()
            .min_h_0()
            .w_full()
            .overflow_y_scroll()
            .track_scroll(&self.reqs_scroll)
            .p(px(if compact_cards { 14.0 } else { 20.0 }))
            .flex()
            .flex_col()
            .gap(px(18.0))
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(6.0))
                    .child(summary_pill(
                        format!("{} ({})", t(lang, "Đã nhận", "Received"), incoming.len()),
                        !incoming.is_empty(),
                    ))
                    .child(summary_pill(
                        format!("{} ({})", t(lang, "Đã gửi", "Sent"), sent.len()),
                        false,
                    ))
                    .child(summary_pill(
                        format!(
                            "{} ({})",
                            t(lang, "Có thể bạn quen", "Suggestions"),
                            suggestions.len()
                        ),
                        false,
                    )),
            );

        // 1. Lời mời đã nhận (lưới thẻ nhiều cột tự co giãn)
        let mut inc_sec = div()
            .flex()
            .flex_col()
            .gap(px(10.0))
            .child(section_title(
                format!(
                    "{} ({})",
                    t(lang, "Lời mời đã nhận", "Received requests"),
                    incoming.len()
                ),
                pal,
            ));
        if incoming.is_empty() {
            inc_sec = inc_sec.child(
                div()
                    .p(px(14.0))
                    .rounded(px(12.0))
                    .bg(pal.surface)
                    .border_1()
                    .border_color(pal.line_soft)
                    .text_size(px(12.5))
                    .text_color(pal.muted)
                    .child(if loading {
                        t(
                            lang,
                            "Đang kiểm tra lời mời…",
                            "Checking friend requests…",
                        )
                    } else {
                        t(
                            lang,
                            "Không có lời mời kết bạn nào đang chờ",
                            "No pending friend requests",
                        )
                    }),
            );
        } else {
            let mut grid = div().flex().flex_wrap().gap(px(10.0));
            for r in incoming {
                let av = render_avatar(&self.store, &r.avatar, &r.name, 46.0, false, pal, cx);
                let when = fmt_rel_time(r.ts, lang);
                let uid_key = r.uid.clone();
                let uid_acc = r.uid.clone();
                let name_acc = r.name.clone();
                let st_acc = self.store.clone();
                let uid_rej = r.uid.clone();
                let st_rej = self.store.clone();
                let st_prof = self.store.clone();
                let prof_member = api::GroupMember {
                    uid: r.uid.clone(),
                    name: r.name.clone(),
                    avatar: r.avatar.clone(),
                    ..Default::default()
                };

                let mut card = div()
                    .w(px(card_w))
                    .max_w_full()
                    .flex()
                    .flex_col()
                    .gap(px(10.0))
                    .p(px(13.0))
                    .rounded(px(13.0))
                    .bg(pal.surface)
                    .border_1()
                    .border_color(pal.border)
                    .child(
                        div()
                            .id(ElementId::Name(SharedString::from(format!(
                                "req-in-head-{uid_key}"
                            ))))
                            .flex()
                            .items_center()
                            .gap(px(10.0))
                            .cursor_pointer()
                            .on_click(move |_, _, cx| {
                                social_actions::open_person_card(
                                    st_prof.clone(),
                                    prof_member.clone(),
                                    cx,
                                );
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
                                            .text_size(px(13.5))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(pal.text)
                                            .truncate()
                                            .child(r.name.clone()),
                                    )
                                    .when(!when.is_empty(), |el| {
                                        el.child(
                                            div()
                                                .text_size(px(11.5))
                                                .text_color(pal.muted)
                                                .child(when),
                                        )
                                    }),
                            ),
                    );
                if !r.msg.trim().is_empty() {
                    card = card.child(
                        div()
                            .px(px(10.0))
                            .py(px(8.0))
                            .rounded(px(8.0))
                            .bg(pal.surface2)
                            .border_1()
                            .border_color(pal.line_soft)
                            .text_size(px(12.0))
                            .text_color(pal.text2)
                            .child(r.msg.clone()),
                    );
                }
                card = card.child(
                    div()
                        .mt_auto()
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .child(card_btn(
                            ElementId::Name(SharedString::from(format!("req-rej-{uid_key}"))),
                            IconKind::Close,
                            t(lang, "Từ chối", "Decline"),
                            false,
                            pal,
                            Box::new(move |_, cx| {
                                social_actions::reject_friend_now(
                                    st_rej.clone(),
                                    uid_rej.clone(),
                                    cx,
                                );
                            }),
                        ))
                        .child(card_btn(
                            ElementId::Name(SharedString::from(format!("req-acc-{uid_key}"))),
                            IconKind::Check,
                            t(lang, "Đồng ý", "Accept"),
                            true,
                            pal,
                            Box::new(move |_, cx| {
                                social_actions::accept_friend_now(
                                    st_acc.clone(),
                                    uid_acc.clone(),
                                    name_acc.clone(),
                                    cx,
                                );
                            }),
                        )),
                );
                grid = grid.child(card);
            }
            inc_sec = inc_sec.child(grid);
        }
        scroller = scroller.child(inc_sec);

        // 2. Lời mời đã gửi (lưới thẻ nhiều cột chuẩn `main`)
        let mut sent_sec = div()
            .flex()
            .flex_col()
            .gap(px(10.0))
            .child(section_title(
                format!(
                    "{} ({})",
                    t(lang, "Lời mời đã gửi", "Sent requests"),
                    sent.len()
                ),
                pal,
            ));
        if sent.is_empty() {
            sent_sec = sent_sec.child(
                div()
                    .p(px(14.0))
                    .rounded(px(12.0))
                    .bg(pal.surface)
                    .border_1()
                    .border_color(pal.line_soft)
                    .text_size(px(12.5))
                    .text_color(pal.muted)
                    .child(t(
                        lang,
                        "Bạn chưa có lời mời kết bạn nào đang chờ phản hồi",
                        "You have no pending sent requests",
                    )),
            );
        } else {
            let mut grid = div().flex().flex_wrap().gap(px(10.0));
            for r in sent {
                let av = render_avatar(&self.store, &r.avatar, &r.name, 46.0, false, pal, cx);
                let when = fmt_rel_time(r.ts, lang);
                let sub = if when.is_empty() {
                    t(lang, "Đã gửi lời mời", "Request sent").to_string()
                } else {
                    format!("{} · {when}", t(lang, "Đã gửi", "Sent"))
                };
                let uid_key = r.uid.clone();
                let uid_undo = r.uid.clone();
                let st_undo = self.store.clone();
                let st_prof = self.store.clone();
                let prof_member = api::GroupMember {
                    uid: r.uid.clone(),
                    name: r.name.clone(),
                    avatar: r.avatar.clone(),
                    ..Default::default()
                };

                let mut card = div()
                    .w(px(card_w))
                    .max_w_full()
                    .flex()
                    .flex_col()
                    .gap(px(10.0))
                    .p(px(13.0))
                    .rounded(px(13.0))
                    .bg(pal.surface)
                    .border_1()
                    .border_color(pal.border)
                    .child(
                        div()
                            .id(ElementId::Name(SharedString::from(format!(
                                "req-sent-head-{uid_key}"
                            ))))
                            .flex()
                            .items_center()
                            .gap(px(10.0))
                            .cursor_pointer()
                            .on_click(move |_, _, cx| {
                                social_actions::open_person_card(
                                    st_prof.clone(),
                                    prof_member.clone(),
                                    cx,
                                );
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
                                            .text_size(px(13.5))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(pal.text)
                                            .truncate()
                                            .child(r.name.clone()),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(11.5))
                                            .text_color(pal.muted)
                                            .child(sub),
                                    ),
                            ),
                    );
                if !r.msg.trim().is_empty() {
                    card = card.child(
                        div()
                            .px(px(10.0))
                            .py(px(8.0))
                            .rounded(px(8.0))
                            .bg(pal.surface2)
                            .border_1()
                            .border_color(pal.line_soft)
                            .text_size(px(12.0))
                            .text_color(pal.text2)
                            .child(r.msg.clone()),
                    );
                }
                card = card.child(
                    div().mt_auto().flex().items_center().child(card_btn(
                        ElementId::Name(SharedString::from(format!("req-undo-{uid_key}"))),
                        IconKind::Close,
                        t(lang, "Thu hồi lời mời", "Withdraw request"),
                        false,
                        pal,
                        Box::new(move |_, cx| {
                            social_actions::undo_friend_req_now(
                                st_undo.clone(),
                                uid_undo.clone(),
                                cx,
                            );
                        }),
                    )),
                );
                grid = grid.child(card);
            }
            sent_sec = sent_sec.child(grid);
        }
        scroller = scroller.child(sent_sec);

        // 3. Gợi ý kết bạn ("Có thể bạn quen" — hiển thị phân trang + nút Xem thêm / Xem tất cả)
        if !suggestions.is_empty() {
            let total_sg = suggestions.len();
            let shown_sg = self.suggestions_limit.min(total_sg);
            let remaining_sg = total_sg.saturating_sub(shown_sg);

            let mut sg_sec = div()
                .flex()
                .flex_col()
                .gap(px(10.0))
                .child(
                    div()
                        .w_full()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .justify_between()
                        .gap(px(8.0))
                        .child(section_title(
                            format!(
                                "{} ({total_sg})",
                                t(lang, "Có thể bạn quen", "People you may know"),
                            ),
                            pal,
                        ))
                        .child(
                            div()
                                .text_size(px(11.5))
                                .text_color(pal.muted)
                                .child(format!(
                                    "{} {shown_sg}/{total_sg}",
                                    t(lang, "Đang hiển thị", "Showing")
                                )),
                        ),
                );
            let mut grid = div().flex().flex_wrap().gap(px(10.0));
            for r in suggestions.into_iter().take(shown_sg) {
                let av = render_avatar(&self.store, &r.avatar, &r.name, 46.0, false, pal, cx);
                let uid_key = r.uid.clone();
                let uid_add = r.uid.clone();
                let name_add = r.name.clone();
                let st_add = self.store.clone();
                let st_prof = self.store.clone();
                let prof_member = api::GroupMember {
                    uid: r.uid.clone(),
                    name: r.name.clone(),
                    avatar: r.avatar.clone(),
                    ..Default::default()
                };
                let greet = t(
                    lang,
                    "Xin chào, mình muốn kết bạn!",
                    "Hi, I'd like to connect!",
                )
                .to_string();

                grid = grid.child(
                    div()
                        .w(px(card_w))
                        .max_w_full()
                        .flex()
                        .flex_col()
                        .gap(px(10.0))
                        .p(px(13.0))
                        .rounded(px(13.0))
                        .bg(pal.surface)
                        .border_1()
                        .border_color(pal.border)
                        .child(
                            div()
                                .id(ElementId::Name(SharedString::from(format!(
                                    "req-sg-head-{uid_key}"
                                ))))
                                .flex()
                                .items_center()
                                .gap(px(10.0))
                                .cursor_pointer()
                                .on_click(move |_, _, cx| {
                                    social_actions::open_person_card(
                                        st_prof.clone(),
                                        prof_member.clone(),
                                        cx,
                                    );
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
                                                .text_size(px(13.5))
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(pal.text)
                                                .truncate()
                                                .child(r.name.clone()),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(11.5))
                                                .text_color(pal.muted)
                                                .child(t(lang, "Gợi ý kết bạn", "Friend suggestion")),
                                        ),
                                ),
                        )
                        .child(
                            div().mt_auto().flex().items_center().child(card_btn(
                                ElementId::Name(SharedString::from(format!("req-sg-{uid_key}"))),
                                IconKind::UserPlus,
                                t(lang, "Kết bạn", "Add friend"),
                                true,
                                pal,
                                Box::new(move |_, cx| {
                                    social_actions::send_friend_req_now(
                                        st_add.clone(),
                                        uid_add.clone(),
                                        name_add.clone(),
                                        greet.clone(),
                                        cx,
                                    );
                                }),
                            )),
                        ),
                );
            }
            sg_sec = sg_sec.child(grid);
            if remaining_sg > 0 {
                let next_step = remaining_sg.min(18);
                sg_sec = sg_sec.child(
                    div()
                        .w_full()
                        .pt(px(4.0))
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .justify_center()
                        .gap(px(8.0))
                        .child(
                            div()
                                .id("req-sg-load-more")
                                .px(px(14.0))
                                .py(px(8.0))
                                .rounded_full()
                                .bg(pal.accent_soft)
                                .border_1()
                                .border_color(pal.accent)
                                .flex()
                                .items_center()
                                .gap(px(6.0))
                                .text_size(px(12.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(pal.accent_fg)
                                .cursor_pointer()
                                .hover(move |s| s.bg(pal.surface3))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.suggestions_limit = this.suggestions_limit.saturating_add(18);
                                    cx.notify();
                                }))
                                .child(icon(IconKind::ChevronDown, 14.0, pal.accent_fg))
                                .child(format!(
                                    "{} +{next_step} ({} {remaining_sg})",
                                    t(lang, "Xem thêm", "Load more"),
                                    t(lang, "còn", "left"),
                                )),
                        )
                        .when(remaining_sg > 18, |el| {
                            el.child(
                                div()
                                    .id("req-sg-load-all")
                                    .px(px(12.0))
                                    .py(px(8.0))
                                    .rounded_full()
                                    .bg(pal.surface2)
                                    .border_1()
                                    .border_color(pal.border)
                                    .text_size(px(12.0))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(pal.text2)
                                    .cursor_pointer()
                                    .hover(move |s| s.bg(pal.surface3))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.suggestions_limit = total_sg;
                                        cx.notify();
                                    }))
                                    .child(format!(
                                        "{} ({total_sg})",
                                        t(lang, "Xem tất cả", "Show all")
                                    )),
                            )
                        }),
                );
            }
            scroller = scroller.child(sg_sec);
        }
        if is_mobile_req {
            scroller = scroller.child(div().h(px(88.0)).flex_shrink_0());
        }

        div()
            .relative()
            .flex_1()
            .min_h_0()
            .w_full()
            .overflow_hidden()
            .flex()
            .flex_col()
            .child(scroller)
            .child(vertical_scrollbar(
                "contacts-reqs-scrollbar",
                &self.reqs_scroll,
                pal,
            ))
            .into_any_element()
    }

    fn render_phone_tab(&self, pal: Palette, lang: Lang, cx: &mut Context<Self>) -> AnyElement {
        let mobile_pb = if self.store.read(cx).mobile_layout {
            96.0
        } else {
            20.0
        };
        div()
            .id("phone-find-scroll")
            .flex_1()
            .overflow_y_scroll()
            .p(px(20.0))
            .pb(px(mobile_pb))
            .child(
                div()
                    .w_full()
                    .max_w(px(480.0))
                    .child(self.render_find_by_phone_card(pal, lang, cx)),
            )
            .into_any_element()
    }
}

impl Render for ContactsPaneView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (lang, theme, tab) = {
            let s = self.store.read(cx);
            (s.lang(), s.shell_settings.theme.clone(), s.contacts_tab)
        };
        self.sync_placeholders(lang, window, cx);
        let pal = palette(&theme);

        let body = match tab {
            0 => self.render_friends_tab(pal, lang, cx),
            1 => self.render_groups_tab(pal, lang, cx),
            2 => self.render_requests_tab(pal, lang, window, cx),
            _ => self.render_phone_tab(pal, lang, cx),
        };

        let more_popup = if tab == 0 {
            self.friend_more_menu.as_ref().map(|(f, x, y)| {
                self.render_friend_more_popup(f, *x, *y, window, pal, lang, cx)
            })
        } else {
            None
        };

        div()
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .bg(pal.chat_bg)
            .child(self.render_top_bar(pal, lang, cx))
            .child(body)
            .when_some(more_popup, |el, p| el.child(p))
    }
}

// ---------------------------------------------------------------------------
// Modal Tạo nhóm mới (`CreateGroupModalView`)
// ---------------------------------------------------------------------------

pub struct CreateGroupModalView {
    store: Entity<AppStore>,
    name_input: Entity<InputState>,
    search_input: Entity<InputState>,
    selected: HashSet<String>,
    list_scroll: ScrollHandle,
    last_search_fold: String,
    was_open: bool,
    last_lang: Lang,
    _subscriptions: Vec<Subscription>,
}

impl CreateGroupModalView {
    pub fn new(store: Entity<AppStore>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let lang = store.read(cx).lang();
        let name_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(t(
                lang,
                "Nhập tên nhóm (tuỳ chọn)…",
                "Enter group name (optional)…",
            ))
        });
        let search_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(t(
                lang,
                "Tìm bạn bè để thêm vào nhóm…",
                "Search friends to add…",
            ))
        });

        let mut subs = Vec::new();
        subs.push(cx.observe(&store, |this, store, cx| {
            let open = store.read(cx).create_group_open;
            if !open {
                let was_open = this.was_open;
                this.was_open = false;
                this.selected.clear();
                this.last_search_fold.clear();
                if !was_open {
                    return;
                }
            }
            cx.notify();
        }));
        subs.push(
            cx.subscribe_in(&search_input, window, |this, inp, _ev: &InputEvent, _w, cx| {
                let fold = crate::ui::sidebar::fold_vi_search(inp.read(cx).value().trim());
                this.last_search_fold = fold;
                cx.notify();
            }),
        );
        // Chỉ re-render khi chuỗi đã bỏ dấu đổi và không đang gõ dấu IME preedit tiếng Việt.
        subs.push(cx.observe(&search_input, |this, inp, cx| {
            let st = inp.read(cx);
            if st.is_composing() {
                return;
            }
            let fold = crate::ui::sidebar::fold_vi_search(st.value().trim());
            if fold != this.last_search_fold {
                this.last_search_fold = fold;
                cx.notify();
            }
        }));

        Self {
            store,
            name_input,
            search_input,
            selected: HashSet::new(),
            list_scroll: ScrollHandle::new(),
            last_search_fold: String::new(),
            was_open: false,
            last_lang: lang,
            _subscriptions: subs,
        }
    }
}

impl Render for CreateGroupModalView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (open, lang, theme, mut friends, friends_loading, threads) = {
            let s = self.store.read(cx);
            (
                s.create_group_open,
                s.lang(),
                s.shell_settings.theme.clone(),
                s.friends.clone(),
                s.friends_loading,
                s.threads.clone(),
            )
        };

        if !open {
            self.was_open = false;
            return div().into_any_element();
        }

        let freshly_opened = !self.was_open;
        if freshly_opened {
            self.was_open = true;
            self.selected.clear();
            self.last_search_fold.clear();
            self.name_input
                .update(cx, |st, cx| st.set_value("", window, cx));
            self.search_input
                .update(cx, |st, cx| st.set_value("", window, cx));
            let search_in = self.search_input.clone();
            cx.defer_in(window, move |_, window, cx| {
                search_in.update(cx, |st, cx| st.focus(window, cx));
            });
            if friends.is_empty() && !friends_loading {
                let st_load = self.store.clone();
                cx.defer(move |cx| {
                    social_actions::load_contacts_now(st_load, cx);
                });
            }
        }

        if self.last_lang != lang {
            self.last_lang = lang;
            self.name_input.update(cx, |st, cx| {
                st.set_placeholder(
                    t(
                        lang,
                        "Nhập tên nhóm (tuỳ chọn)…",
                        "Enter group name (optional)…",
                    ),
                    window,
                    cx,
                );
            });
            self.search_input.update(cx, |st, cx| {
                st.set_placeholder(
                    t(
                        lang,
                        "Tìm bạn bè để thêm vào nhóm…",
                        "Search friends to add…",
                    ),
                    window,
                    cx,
                );
            });
        }

        // Bổ sung các liên hệ cá nhân (không ẩn bằng PIN) từ hội thoại gần đây nếu danh bạ chưa có/đang nạp.
        let mut seen_uids: HashSet<String> = friends.iter().map(|f| f.uid.clone()).collect();
        for th in threads {
            if !th.group
                && !th.oa
                && !th.cloud
                && !th.hidden
                && !th.id.trim().is_empty()
                && seen_uids.insert(th.id.clone())
            {
                friends.push(api::FriendItem {
                    uid: th.id,
                    name: th.name,
                    avatar: th.avatar,
                    online: th.presence == "online",
                    ..Default::default()
                });
            }
        }

        let pal = palette(&theme);
        let total_friends = friends.len();
        let selected_friends: Vec<api::FriendItem> = friends
            .iter()
            .filter(|f| self.selected.contains(&f.uid))
            .cloned()
            .collect();
        let q_raw = if freshly_opened {
            String::new()
        } else {
            self.search_input.read(cx).value().trim().to_string()
        };
        let q_fold = crate::ui::sidebar::fold_vi_search(&q_raw);
        let has_letters = q_raw.chars().any(|c| c.is_alphabetic());
        let q_digits: String = if has_letters {
            String::new()
        } else {
            q_raw.chars().filter(|c| c.is_ascii_digit()).collect()
        };
        let mut rows: Vec<api::FriendItem> = friends
            .into_iter()
            .filter(|f| {
                if q_fold.is_empty() {
                    return true;
                }
                if crate::ui::sidebar::fold_vi_search(&f.name).contains(&q_fold)
                    || (!f.zalo_name.is_empty()
                        && crate::ui::sidebar::fold_vi_search(&f.zalo_name).contains(&q_fold))
                {
                    return true;
                }
                if !q_digits.is_empty() && !f.phone.trim().is_empty() {
                    let p_digits: String =
                        f.phone.chars().filter(|c| c.is_ascii_digit()).collect();
                    if p_digits.contains(&q_digits) {
                        return true;
                    }
                }
                false
            })
            .collect();
        rows.sort_by_key(|f| crate::ui::sidebar::fold_vi_search(&f.name));
        let count = self.selected.len();

        let st_close_bg = self.store.clone();
        let st_close_hdr = self.store.clone();
        let st_close_btn = self.store.clone();

        const MAX_PICKER_ROWS: usize = 400;
        let list: AnyElement = if rows.is_empty() {
            let empty_msg = if total_friends == 0 && friends_loading {
                t(lang, "Đang tải danh sách bạn bè…", "Loading friends list…")
            } else if !q_fold.is_empty() {
                t(
                    lang,
                    "Không tìm thấy bạn bè phù hợp",
                    "No matching friends found",
                )
            } else {
                t(lang, "Chưa có bạn bè trong danh bạ", "No friends in contacts")
            };
            div()
                .id("create-group-friend-list")
                .h(px(310.0))
                .py(px(28.0))
                .text_center()
                .text_size(px(12.5))
                .text_color(pal.muted)
                .child(empty_msg)
                .into_any_element()
        } else {
            let total_matches = rows.len();
            let mut scroll_col = div()
                .id("create-group-friend-list")
                .size_full()
                .overflow_y_scroll()
                .track_scroll(&self.list_scroll)
                .flex()
                .flex_col()
                .gap(px(4.0));
            for f in rows.into_iter().take(MAX_PICKER_ROWS) {
                let is_on = self.selected.contains(&f.uid);
                let uid_toggle = f.uid.clone();
                let uid_key = f.uid.clone();
                let av = render_avatar(&self.store, &f.avatar, &f.name, 34.0, f.online, pal, cx);
                let sub = (!f.zalo_name.trim().is_empty()
                    && f.zalo_name.trim() != f.name.trim())
                .then(|| f.zalo_name.clone());
                scroll_col = scroll_col.child(
                    div()
                        .id(ElementId::Name(SharedString::from(format!(
                            "cg-row-{uid_key}"
                        ))))
                        .min_h(px(56.0))
                        .flex()
                        .items_center()
                        .gap(px(10.0))
                        .px(px(10.0))
                        .py(px(8.0))
                        .rounded(px(10.0))
                        .bg(if is_on { pal.accent_soft } else { pal.surface2 })
                        .border_1()
                        .border_color(if is_on { pal.accent } else { pal.border })
                        .cursor_pointer()
                        .hover(move |s| {
                            s.bg(if is_on { pal.accent_soft } else { pal.surface3 })
                        })
                        .on_mouse_down(MouseButton::Left, |_, _, cx| {
                            cx.stop_propagation();
                        })
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            if !this.selected.remove(&uid_toggle) {
                                this.selected.insert(uid_toggle.clone());
                            }
                            cx.notify();
                        }))
                        .child(checkbox_circle(is_on, pal))
                        .child(av)
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .child(
                                    div()
                                        .text_size(px(13.0))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(pal.text)
                                        .truncate()
                                        .child(f.name.clone()),
                                )
                                .when_some(sub, |el, zn| {
                                    el.child(
                                        div()
                                            .text_size(px(11.0))
                                            .text_color(pal.muted)
                                            .truncate()
                                            .child(zn),
                                    )
                                }),
                        ),
                );
            }
            if total_matches > MAX_PICKER_ROWS {
                scroll_col = scroll_col.child(
                    div()
                        .py(px(8.0))
                        .text_center()
                        .text_size(px(11.5))
                        .text_color(pal.muted)
                        .child(t(
                            lang,
                            "Còn nhiều bạn bè khác, hãy nhập tên để thu hẹp.",
                            "More contacts match, type a name to narrow down.",
                        )),
                );
            }
            div()
                .relative()
                .h(px(310.0))
                .w_full()
                .overflow_hidden()
                .child(scroll_col)
                .child(vertical_scrollbar(
                    "create-group-scrollbar",
                    &self.list_scroll,
                    pal,
                ))
                .into_any_element()
        };

        let mut picked_col = div()
            .id("cg-picked-scroll")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap(px(5.0));
        if selected_friends.is_empty() {
            picked_col = picked_col.child(
                div()
                    .py(px(28.0))
                    .px(px(10.0))
                    .text_center()
                    .text_size(px(12.0))
                    .text_color(pal.muted)
                    .child(t(
                        lang,
                        "Chọn tối thiểu 2 bạn bè ở cột bên trái",
                        "Pick at least 2 friends on the left",
                    )),
            );
        } else {
            for f in &selected_friends {
                let uid_rm = f.uid.clone();
                let view_rm = cx.entity().clone();
                let av_sm = render_avatar(&self.store, &f.avatar, &f.name, 24.0, false, pal, cx);
                picked_col = picked_col.child(
                    div()
                        .id(ElementId::Name(SharedString::from(format!(
                            "cg-sel-{}",
                            f.uid
                        ))))
                        .w_full()
                        .px(px(8.0))
                        .py(px(5.0))
                        .rounded(px(8.0))
                        .bg(pal.surface2)
                        .border_1()
                        .border_color(pal.border)
                        .flex()
                        .items_center()
                        .gap(px(7.0))
                        .child(av_sm)
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_size(px(12.0))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(pal.text)
                                .truncate()
                                .child(f.name.clone()),
                        )
                        .child(
                            div()
                                .id(ElementId::Name(SharedString::from(format!(
                                    "cg-sel-rm-{}",
                                    f.uid
                                ))))
                                .size(px(20.0))
                                .rounded_full()
                                .flex()
                                .items_center()
                                .justify_center()
                                .flex_shrink_0()
                                .cursor_pointer()
                                .hover(move |s| s.bg(pal.surface3))
                                .on_click(move |_, _, cx| {
                                    let u = uid_rm.clone();
                                    view_rm.update(cx, |this, cx| {
                                        this.selected.remove(&u);
                                        cx.notify();
                                    });
                                })
                                .child(icon(IconKind::Close, 11.0, pal.muted)),
                        ),
                );
            }
        }
        let view_clr_all = cx.entity().clone();
        let right_panel = div()
            .w(px(220.0))
            .flex_shrink_0()
            .pl(px(12.0))
            .border_l_1()
            .border_color(pal.border)
            .flex()
            .flex_col()
            .gap(px(8.0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(px(12.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(pal.text2)
                            .child(format!("{} ({count})", t(lang, "Đã chọn", "Selected"))),
                    )
                    .when(count > 0, |el| {
                        el.child(
                            div()
                                .id("cg-clear-all")
                                .px(px(6.0))
                                .py(px(2.0))
                                .rounded(px(5.0))
                                .text_size(px(11.0))
                                .text_color(pal.accent_fg)
                                .cursor_pointer()
                                .hover(move |s| s.bg(pal.accent_soft))
                                .on_click(move |_, _, cx| {
                                    view_clr_all.update(cx, |this, cx| {
                                        this.selected.clear();
                                        cx.notify();
                                    });
                                })
                                .child(t(lang, "Xoá hết", "Clear")),
                        )
                    }),
            )
            .child(picked_col);

        let can_submit = count >= 2;
        let dialog = div()
            .w(px(660.0))
            .max_w(px(680.0))
            .rounded(px(14.0))
            .bg(pal.glass)
            .border_1()
            .border_color(pal.border_strong)
            .shadow_lg()
            .overflow_hidden()
            .flex()
            .flex_col()
            .child(modal_header(
                t(lang, "Tạo nhóm trò chuyện mới", "Create new group chat"),
                pal,
                move |_, cx| {
                    st_close_hdr.update(cx, |s, cx| {
                        s.create_group_open = false;
                        cx.notify();
                    });
                },
            ))
            .child(
                div()
                    .p(px(16.0))
                    .flex()
                    .flex_col()
                    .gap(px(12.0))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(10.0))
                            .child(
                                div()
                                    .size(px(36.0))
                                    .rounded_full()
                                    .bg(pal.accent_soft)
                                    .border_1()
                                    .border_color(pal.accent)
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .flex_shrink_0()
                                    .child(icon(IconKind::Users, 16.0, pal.accent_fg)),
                            )
                            .child(div().flex_1().min_w_0().child(Input::new(&self.name_input).small())),
                    )
                    .child(
                        div()
                            .h(px(356.0))
                            .flex()
                            .gap(px(12.0))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .gap(px(8.0))
                                    .child(Input::new(&self.search_input).small().cleanable(true))
                                    .child(list),
                            )
                            .child(right_panel),
                    ),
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
                    .gap(px(10.0))
                    .child(
                        div()
                            .text_size(px(12.0))
                            .text_color(pal.muted)
                            .child(format!(
                                "{} {count} {}",
                                t(lang, "Đã chọn", "Selected"),
                                t(lang, "thành viên (tối thiểu 2)", "members (minimum 2)")
                            )),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .child(action_btn(
                                "cg-cancel",
                                t(lang, "Huỷ", "Cancel"),
                                false,
                                false,
                                pal,
                                move |_, cx| {
                                    st_close_btn.update(cx, |s, cx| {
                                        s.create_group_open = false;
                                        cx.notify();
                                    });
                                },
                            ))
                            .child(
                                div()
                                    .id("cg-submit")
                                    .px(px(14.0))
                                    .py(px(7.0))
                                    .rounded(px(9.0))
                                    .bg(if can_submit {
                                        pal.accent
                                    } else {
                                        pal.surface3
                                    })
                                    .text_color(if can_submit {
                                        pal.accent_ink
                                    } else {
                                        pal.muted
                                    })
                                    .text_size(px(13.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .when(can_submit, |el| {
                                        el.cursor_pointer()
                                            .hover(move |s| s.bg(pal.accent2))
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                let gname = this
                                                    .name_input
                                                    .read(cx)
                                                    .value()
                                                    .trim()
                                                    .to_string();
                                                let members: Vec<String> =
                                                    this.selected.iter().cloned().collect();
                                                social_actions::create_group_now(
                                                    this.store.clone(),
                                                    gname,
                                                    members,
                                                    cx,
                                                );
                                            }))
                                    })
                                    .child(t(lang, "Tạo nhóm", "Create group")),
                            ),
                    ),
            );

        modal_backdrop(
            "create-group-modal-backdrop",
            pal,
            move |_, cx| {
                st_close_bg.update(cx, |s, cx| {
                    s.create_group_open = false;
                    cx.notify();
                });
            },
            dialog,
        )
    }
}

// ---------------------------------------------------------------------------
// Modal Thêm thành viên vào nhóm (`InviteMembersModalView`)
// ---------------------------------------------------------------------------

pub struct InviteMembersModalView {
    store: Entity<AppStore>,
    search_input: Entity<InputState>,
    selected: HashSet<String>,
    list_scroll: ScrollHandle,
    last_search_fold: String,
    was_open: bool,
    last_lang: Lang,
    _subscriptions: Vec<Subscription>,
}

impl InviteMembersModalView {
    pub fn new(store: Entity<AppStore>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let lang = store.read(cx).lang();
        let search_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(t(
                lang,
                "Tìm bạn bè để mời…",
                "Search friends to invite…",
            ))
        });

        let mut subs = Vec::new();
        subs.push(cx.observe(&store, |this, store, cx| {
            let open = store.read(cx).invite_group_open;
            if !open {
                let was_open = this.was_open;
                this.was_open = false;
                this.selected.clear();
                this.last_search_fold.clear();
                if !was_open {
                    return;
                }
            }
            cx.notify();
        }));
        subs.push(
            cx.subscribe_in(&search_input, window, |this, inp, _ev: &InputEvent, _w, cx| {
                let fold = crate::ui::sidebar::fold_vi_search(inp.read(cx).value().trim());
                this.last_search_fold = fold;
                cx.notify();
            }),
        );
        subs.push(cx.observe(&search_input, |this, inp, cx| {
            let st = inp.read(cx);
            if st.is_composing() {
                return;
            }
            let fold = crate::ui::sidebar::fold_vi_search(st.value().trim());
            if fold != this.last_search_fold {
                this.last_search_fold = fold;
                cx.notify();
            }
        }));

        Self {
            store,
            search_input,
            selected: HashSet::new(),
            list_scroll: ScrollHandle::new(),
            last_search_fold: String::new(),
            was_open: false,
            last_lang: lang,
            _subscriptions: subs,
        }
    }
}

impl Render for InviteMembersModalView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (open, lang, theme, mut friends, friends_loading, existing, active_gid, threads) = {
            let s = self.store.read(cx);
            let existing: HashSet<String> =
                s.group_info.members.iter().map(|m| m.uid.clone()).collect();
            (
                s.invite_group_open,
                s.lang(),
                s.shell_settings.theme.clone(),
                s.friends.clone(),
                s.friends_loading,
                existing,
                s.active.clone().unwrap_or_default(),
                s.threads.clone(),
            )
        };

        if !open {
            self.was_open = false;
            return div().into_any_element();
        }

        let freshly_opened = !self.was_open;
        if freshly_opened {
            self.was_open = true;
            self.selected.clear();
            self.last_search_fold.clear();
            self.search_input
                .update(cx, |st, cx| st.set_value("", window, cx));
            let search_in = self.search_input.clone();
            cx.defer_in(window, move |_, window, cx| {
                search_in.update(cx, |st, cx| st.focus(window, cx));
            });
            if friends.is_empty() && !friends_loading {
                let st_load = self.store.clone();
                cx.defer(move |cx| {
                    social_actions::load_contacts_now(st_load, cx);
                });
            }
        }

        if self.last_lang != lang {
            self.last_lang = lang;
            self.search_input.update(cx, |st, cx| {
                st.set_placeholder(
                    t(lang, "Tìm bạn bè để mời…", "Search friends to invite…"),
                    window,
                    cx,
                );
            });
        }

        let mut seen_uids: HashSet<String> = friends.iter().map(|f| f.uid.clone()).collect();
        for th in threads {
            if !th.group
                && !th.oa
                && !th.cloud
                && !th.hidden
                && !th.id.trim().is_empty()
                && seen_uids.insert(th.id.clone())
            {
                friends.push(api::FriendItem {
                    uid: th.id,
                    name: th.name,
                    avatar: th.avatar,
                    online: th.presence == "online",
                    ..Default::default()
                });
            }
        }

        let pal = palette(&theme);
        let total_friends = friends.len();
        let selected_friends: Vec<api::FriendItem> = friends
            .iter()
            .filter(|f| self.selected.contains(&f.uid))
            .cloned()
            .collect();
        let q_raw = if freshly_opened {
            String::new()
        } else {
            self.search_input.read(cx).value().trim().to_string()
        };
        let q_fold = crate::ui::sidebar::fold_vi_search(&q_raw);
        let has_letters = q_raw.chars().any(|c| c.is_alphabetic());
        let q_digits: String = if has_letters {
            String::new()
        } else {
            q_raw.chars().filter(|c| c.is_ascii_digit()).collect()
        };
        let mut rows: Vec<api::FriendItem> = friends
            .into_iter()
            .filter(|f| !existing.contains(&f.uid))
            .filter(|f| {
                if q_fold.is_empty() {
                    return true;
                }
                if crate::ui::sidebar::fold_vi_search(&f.name).contains(&q_fold)
                    || (!f.zalo_name.is_empty()
                        && crate::ui::sidebar::fold_vi_search(&f.zalo_name).contains(&q_fold))
                {
                    return true;
                }
                if !q_digits.is_empty() && !f.phone.trim().is_empty() {
                    let p_digits: String =
                        f.phone.chars().filter(|c| c.is_ascii_digit()).collect();
                    if p_digits.contains(&q_digits) {
                        return true;
                    }
                }
                false
            })
            .collect();
        rows.sort_by_key(|f| crate::ui::sidebar::fold_vi_search(&f.name));
        let count = self.selected.len();

        let st_close_bg = self.store.clone();
        let st_close_hdr = self.store.clone();
        let st_close_btn = self.store.clone();

        const MAX_PICKER_ROWS: usize = 400;
        let list: AnyElement = if rows.is_empty() {
            let empty_msg = if total_friends == 0 && friends_loading {
                t(lang, "Đang tải danh sách bạn bè…", "Loading friends list…")
            } else if !q_fold.is_empty() {
                t(
                    lang,
                    "Không tìm thấy bạn bè phù hợp",
                    "No matching friends found",
                )
            } else {
                t(
                    lang,
                    "Không còn bạn bè nào ngoài nhóm",
                    "No other friends outside this group",
                )
            };
            div()
                .id("invite-members-friend-list")
                .h(px(310.0))
                .py(px(28.0))
                .text_center()
                .text_size(px(12.5))
                .text_color(pal.muted)
                .child(empty_msg)
                .into_any_element()
        } else {
            let mut scroll_col = div()
                .id("invite-members-friend-list")
                .size_full()
                .overflow_y_scroll()
                .track_scroll(&self.list_scroll)
                .flex()
                .flex_col()
                .gap(px(4.0));
            let overflow = rows.len() > MAX_PICKER_ROWS;
            for f in rows.into_iter().take(MAX_PICKER_ROWS) {
                let is_on = self.selected.contains(&f.uid);
                let uid_toggle = f.uid.clone();
                let uid_key = f.uid.clone();
                let av = render_avatar(&self.store, &f.avatar, &f.name, 34.0, f.online, pal, cx);
                let sub = (!f.zalo_name.trim().is_empty()
                    && f.zalo_name.trim() != f.name.trim())
                .then(|| f.zalo_name.clone());
                scroll_col = scroll_col.child(
                    div()
                        .id(ElementId::Name(SharedString::from(format!(
                            "inv-row-{uid_key}"
                        ))))
                        .min_h(px(56.0))
                        .flex()
                        .items_center()
                        .gap(px(10.0))
                        .px(px(10.0))
                        .py(px(8.0))
                        .rounded(px(10.0))
                        .bg(if is_on { pal.accent_soft } else { pal.surface2 })
                        .border_1()
                        .border_color(if is_on { pal.accent } else { pal.border })
                        .cursor_pointer()
                        .hover(move |s| {
                            s.bg(if is_on { pal.accent_soft } else { pal.surface3 })
                        })
                        .on_mouse_down(MouseButton::Left, |_, _, cx| {
                            cx.stop_propagation();
                        })
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            if !this.selected.remove(&uid_toggle) {
                                this.selected.insert(uid_toggle.clone());
                            }
                            cx.notify();
                        }))
                        .child(checkbox_circle(is_on, pal))
                        .child(av)
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .child(
                                    div()
                                        .text_size(px(13.0))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(pal.text)
                                        .truncate()
                                        .child(f.name.clone()),
                                )
                                .when_some(sub, |el, zn| {
                                    el.child(
                                        div()
                                            .text_size(px(11.0))
                                            .text_color(pal.muted)
                                            .truncate()
                                            .child(zn),
                                    )
                                }),
                        ),
                );
            }
            if overflow {
                scroll_col = scroll_col.child(
                    div()
                        .py(px(8.0))
                        .text_center()
                        .text_size(px(11.0))
                        .text_color(pal.faint)
                        .child(t(
                            lang,
                            "Còn nhiều liên hệ khác, hãy gõ tên để thu hẹp.",
                            "More contacts match, type a name to narrow down.",
                        )),
                );
            }
            div()
                .relative()
                .h(px(310.0))
                .w_full()
                .overflow_hidden()
                .child(scroll_col)
                .child(vertical_scrollbar(
                    "invite-members-scrollbar",
                    &self.list_scroll,
                    pal,
                ))
                .into_any_element()
        };

        let mut picked_col = div()
            .id("inv-picked-scroll")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap(px(5.0));
        if selected_friends.is_empty() {
            picked_col = picked_col.child(
                div()
                    .py(px(28.0))
                    .px(px(10.0))
                    .text_center()
                    .text_size(px(12.0))
                    .text_color(pal.muted)
                    .child(t(
                        lang,
                        "Chọn bạn bè cần mời ở cột bên trái",
                        "Pick friends to invite on the left",
                    )),
            );
        } else {
            for f in &selected_friends {
                let uid_rm = f.uid.clone();
                let view_rm = cx.entity().clone();
                let av_sm = render_avatar(&self.store, &f.avatar, &f.name, 24.0, false, pal, cx);
                picked_col = picked_col.child(
                    div()
                        .id(ElementId::Name(SharedString::from(format!(
                            "inv-sel-{}",
                            f.uid
                        ))))
                        .w_full()
                        .px(px(8.0))
                        .py(px(5.0))
                        .rounded(px(8.0))
                        .bg(pal.surface2)
                        .border_1()
                        .border_color(pal.border)
                        .flex()
                        .items_center()
                        .gap(px(7.0))
                        .child(av_sm)
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_size(px(12.0))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(pal.text)
                                .truncate()
                                .child(f.name.clone()),
                        )
                        .child(
                            div()
                                .id(ElementId::Name(SharedString::from(format!(
                                    "inv-sel-rm-{}",
                                    f.uid
                                ))))
                                .size(px(20.0))
                                .rounded_full()
                                .flex()
                                .items_center()
                                .justify_center()
                                .flex_shrink_0()
                                .cursor_pointer()
                                .hover(move |s| s.bg(pal.surface3))
                                .on_click(move |_, _, cx| {
                                    let u = uid_rm.clone();
                                    view_rm.update(cx, |this, cx| {
                                        this.selected.remove(&u);
                                        cx.notify();
                                    });
                                })
                                .child(icon(IconKind::Close, 11.0, pal.muted)),
                        ),
                );
            }
        }
        let view_clr_inv = cx.entity().clone();
        let right_panel = div()
            .w(px(220.0))
            .flex_shrink_0()
            .pl(px(12.0))
            .border_l_1()
            .border_color(pal.border)
            .flex()
            .flex_col()
            .gap(px(8.0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(px(12.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(pal.text2)
                            .child(format!("{} ({count})", t(lang, "Đã chọn", "Selected"))),
                    )
                    .when(count > 0, |el| {
                        el.child(
                            div()
                                .id("inv-clear-all")
                                .px(px(6.0))
                                .py(px(2.0))
                                .rounded(px(5.0))
                                .text_size(px(11.0))
                                .text_color(pal.accent_fg)
                                .cursor_pointer()
                                .hover(move |s| s.bg(pal.accent_soft))
                                .on_click(move |_, _, cx| {
                                    view_clr_inv.update(cx, |this, cx| {
                                        this.selected.clear();
                                        cx.notify();
                                    });
                                })
                                .child(t(lang, "Xoá hết", "Clear")),
                        )
                    }),
            )
            .child(picked_col);

        let can_submit = count > 0 && !active_gid.is_empty();
        let dialog = div()
            .w(px(660.0))
            .max_w(px(680.0))
            .rounded(px(14.0))
            .bg(pal.glass)
            .border_1()
            .border_color(pal.border_strong)
            .shadow_lg()
            .overflow_hidden()
            .flex()
            .flex_col()
            .child(modal_header(
                t(lang, "Thêm thành viên vào nhóm", "Add members to group"),
                pal,
                move |_, cx| {
                    st_close_hdr.update(cx, |s, cx| {
                        s.invite_group_open = false;
                        cx.notify();
                    });
                },
            ))
            .child(
                div()
                    .p(px(16.0))
                    .h(px(380.0))
                    .flex()
                    .gap(px(12.0))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(8.0))
                            .child(Input::new(&self.search_input).small().cleanable(true))
                            .child(list),
                    )
                    .child(right_panel),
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
                    .gap(px(10.0))
                    .child(
                        div()
                            .text_size(px(12.0))
                            .text_color(pal.muted)
                            .child(format!(
                                "{} {count} {}",
                                t(lang, "Đã chọn", "Selected"),
                                t(lang, "người", "people")
                            )),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .child(action_btn(
                                "inv-cancel",
                                t(lang, "Huỷ", "Cancel"),
                                false,
                                false,
                                pal,
                                move |_, cx| {
                                    st_close_btn.update(cx, |s, cx| {
                                        s.invite_group_open = false;
                                        cx.notify();
                                    });
                                },
                            ))
                            .child(
                                div()
                                    .id("inv-submit")
                                    .px(px(14.0))
                                    .py(px(7.0))
                                    .rounded(px(9.0))
                                    .bg(if can_submit {
                                        pal.accent
                                    } else {
                                        pal.surface3
                                    })
                                    .text_color(if can_submit {
                                        pal.accent_ink
                                    } else {
                                        pal.muted
                                    })
                                    .text_size(px(13.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .when(can_submit, |el| {
                                        let gid = active_gid.clone();
                                        el.cursor_pointer()
                                            .hover(move |s| s.bg(pal.accent2))
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                let members: Vec<String> =
                                                    this.selected.iter().cloned().collect();
                                                social_actions::invite_members_now(
                                                    this.store.clone(),
                                                    gid.clone(),
                                                    members,
                                                    cx,
                                                );
                                            }))
                                    })
                                    .child(t(lang, "Thêm vào nhóm", "Add to group")),
                            ),
                    ),
            );

        modal_backdrop(
            "invite-members-modal-backdrop",
            pal,
            move |_, cx| {
                st_close_bg.update(cx, |s, cx| {
                    s.invite_group_open = false;
                    cx.notify();
                });
            },
            dialog,
        )
    }
}

// ---------------------------------------------------------------------------
// Hỗ trợ dựng widget nhỏ nội bộ
// ---------------------------------------------------------------------------

fn section_title(text: String, pal: Palette) -> AnyElement {
    div()
        .text_size(px(13.5))
        .font_weight(FontWeight::BOLD)
        .text_color(pal.text)
        .child(text)
        .into_any_element()
}

fn empty_notice(text: &'static str, pal: Palette) -> AnyElement {
    div()
        .flex_1()
        .flex()
        .items_center()
        .justify_center()
        .p(px(32.0))
        .child(
            div()
                .text_size(px(13.5))
                .text_color(pal.muted)
                .child(text),
        )
        .into_any_element()
}

fn checkbox_circle(checked: bool, pal: Palette) -> AnyElement {
    div()
        .size(px(20.0))
        .rounded_full()
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_center()
        .bg(if checked { pal.accent } else { hexa(0, 0.0) })
        .border_1()
        .border_color(if checked { pal.accent } else { pal.border_strong })
        .when(checked, |el| el.child(icon(IconKind::Check, 12.0, hex(0xffffff))))
        .into_any_element()
}

fn contact_tip_icon_btn(
    id: impl Into<ElementId>,
    kind: IconKind,
    size: f32,
    tooltip: &'static str,
    primary: bool,
    pal: Palette,
    on_click: impl Fn(&gpui::MouseDownEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let (bg, hover_bg, fg) = if primary {
        (pal.accent, pal.accent2, pal.accent_ink)
    } else {
        (gpui::transparent_black(), pal.surface3, pal.muted)
    };
    div()
        .id(id)
        .size(px(32.0))
        .rounded(px(9.0))
        .bg(bg)
        .flex()
        .items_center()
        .justify_center()
        .flex_shrink_0()
        .cursor_pointer()
        .hover(move |s| s.bg(hover_bg))
        .tooltip(move |window, cx| Tooltip::new(tooltip).build(window, cx))
        .on_mouse_down(MouseButton::Left, move |ev, window, cx| {
            cx.stop_propagation();
            on_click(ev, window, cx);
        })
        .child(icon(kind, size, fg))
        .into_any_element()
}
