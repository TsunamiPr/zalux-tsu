//! Hộp thoại "Gửi danh thiếp": chọn một người bạn (tìm theo tên/SĐT, lọc theo phân loại, nhóm A–Z)
//! rồi gửi danh thiếp của họ vào hội thoại đang mở, kèm tuỳ chọn gửi kèm số điện thoại (nếu Zalo
//! hiển thị SĐT của liên hệ đó).
//!
//! Chỉ liệt kê bạn bè của mình, không tra cứu người lạ, nên không đi vòng qua thiết lập riêng tư
//! của người khác.

use std::collections::HashMap;

use gpui::prelude::*;
use crate::ui::zoom::px;
use gpui::{
    AnyElement, Context, ElementId, Entity, FontWeight, SharedString, Subscription, Window, div,
};
use gpui_component::Sizable as _;
use gpui_component::input::{Input, InputEvent, InputState};

use crate::api::{self, FriendItem};
use crate::app::{AppStore, chat_actions, spawn_bg};
use crate::i18n::{Lang, t};
use crate::ui::common::{action_btn, modal_backdrop, modal_header, render_avatar};
use crate::ui::icons::{IconKind, icon};
use crate::ui::sidebar::fold_vi_search;
use crate::ui::theme::{Palette, hexa, palette};

/// Số dòng tối đa dựng cùng lúc để cuộn mượt khi danh bạ rất lớn (tìm kiếm sẽ thu hẹp lại).
const MAX_ROWS: usize = 400;

pub struct SendCardModalView {
    store: Entity<AppStore>,
    search_input: Entity<InputState>,
    selected: Option<String>,
    label: Option<i64>,
    include_phone: bool,
    phone_toggled_by_user: bool,
    /// Cache kết quả tra cứu hồ sơ (`uid` -> `Some(phone)` nếu Zalo trả SĐT, `None` nếu không có).
    phone_overrides: HashMap<String, Option<String>>,
    probing_uid: Option<String>,
    last_session_gen: u64,
    was_open: bool,
    last_lang: Lang,
    _subscriptions: Vec<Subscription>,
}

/// Chữ cái nhóm A–Z (bỏ dấu); ký tự khác chữ cái gom vào `#`.
fn group_letter(name: &str) -> char {
    let folded = fold_vi_search(name);
    match folded.chars().find(|c| !c.is_whitespace()) {
        Some(c) if c.is_ascii_alphabetic() => c.to_ascii_uppercase(),
        _ => '#',
    }
}

/// Lọc + sắp xếp danh sách bạn bè theo tên (bỏ dấu), hỗ trợ tìm theo tên/SĐT và lọc phân loại.
fn filter_friends(
    friends: &[FriendItem],
    query: &str,
    label_uids: Option<&[String]>,
) -> Vec<FriendItem> {
    let q = fold_vi_search(query.trim());
    let has_letters = query.chars().any(|c| c.is_alphabetic());
    let q_digits: String = if has_letters {
        String::new()
    } else {
        query.chars().filter(|c| c.is_ascii_digit()).collect()
    };
    let mut out: Vec<FriendItem> = friends
        .iter()
        .filter(|f| !f.uid.trim().is_empty())
        .filter(|f| {
            label_uids.is_none_or(|uids| {
                uids.iter()
                    .any(|u| u == &f.uid || u.strip_prefix('u') == Some(f.uid.as_str()))
            })
        })
        .filter(|f| {
            if q.is_empty() {
                return true;
            }
            if fold_vi_search(&f.name).contains(&q) || fold_vi_search(&f.zalo_name).contains(&q) {
                return true;
            }
            if !q_digits.is_empty() && !f.phone.trim().is_empty() {
                let p_digits: String = f.phone.chars().filter(|c| c.is_ascii_digit()).collect();
                if p_digits.contains(&q_digits) {
                    return true;
                }
            }
            false
        })
        .cloned()
        .collect();
    out.sort_by_key(|f| fold_vi_search(&f.name));
    out
}

/// Rút SĐT hợp lệ của `uid` từ danh sách bạn bè hoặc cache tra cứu hồ sơ.
fn resolve_contact_phone(
    uid: &str,
    friends: &[FriendItem],
    overrides: &HashMap<String, Option<String>>,
) -> Option<String> {
    if let Some(f) = friends.iter().find(|f| f.uid == uid) {
        let p = f.phone.trim();
        if !p.is_empty() {
            return Some(p.to_string());
        }
    }
    overrides
        .get(uid)
        .and_then(|opt| opt.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn checkbox(checked: bool, disabled: bool, pal: Palette) -> AnyElement {
    div()
        .size(px(16.0))
        .rounded(px(4.0))
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_center()
        .border_1()
        .border_color(if disabled {
            pal.border
        } else if checked {
            pal.accent
        } else {
            pal.border_strong
        })
        .bg(if disabled {
            pal.surface2
        } else if checked {
            pal.accent
        } else {
            hexa(0, 0.0)
        })
        .when(checked && !disabled, |el| {
            el.child(icon(IconKind::Check, 11.0, pal.accent_ink))
        })
        .into_any_element()
}

fn radio(checked: bool, pal: Palette) -> AnyElement {
    div()
        .size(px(18.0))
        .rounded_full()
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_center()
        .border_1()
        .border_color(if checked { pal.accent } else { pal.border_strong })
        .when(checked, |el| {
            el.child(div().size(px(10.0)).rounded_full().bg(pal.accent))
        })
        .into_any_element()
}

impl SendCardModalView {
    pub fn new(store: Entity<AppStore>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let (lang, sess_gen) = {
            let s = store.read(cx);
            (s.lang(), s.session_gen)
        };
        let search_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(t(
                lang,
                "Tìm danh thiếp theo tên hoặc SĐT",
                "Search contact by name or phone",
            ))
        });
        let mut subs = Vec::new();
        subs.push(cx.observe(&store, |this, store, cx| {
            let (open, cur_gen) = {
                let s = store.read(cx);
                (s.send_card_open, s.session_gen)
            };
            let sess_changed = cur_gen != this.last_session_gen;
            if sess_changed {
                this.last_session_gen = cur_gen;
                this.phone_overrides.clear();
                this.probing_uid = None;
            }
            if !open {
                let was_open = this.was_open;
                this.was_open = false;
                this.selected = None;
                this.label = None;
                this.include_phone = false;
                this.phone_toggled_by_user = false;
                this.probing_uid = None;
                if !was_open && !sess_changed {
                    return;
                }
            }
            cx.notify();
        }));
        subs.push(
            cx.subscribe_in(&search_input, window, |_this, _inp, _ev: &InputEvent, _w, cx| {
                cx.notify();
            }),
        );
        Self {
            store,
            search_input,
            selected: None,
            label: None,
            include_phone: false,
            phone_toggled_by_user: false,
            phone_overrides: HashMap::new(),
            probing_uid: None,
            last_session_gen: sess_gen,
            was_open: false,
            last_lang: lang,
            _subscriptions: subs,
        }
    }

    /// Chọn một người bạn: mặc định bật "Gửi kèm SĐT" nếu có SĐT; nếu danh bạ chưa có trường
    /// `phone`, gọi nhẹ `user_profile` một lần để đồng bộ (tuân thủ quyền riêng tư Zalo).
    fn select_contact(&mut self, uid: String, cx: &mut Context<Self>) {
        self.selected = Some(uid.clone());
        self.phone_toggled_by_user = false;
        let friends = self.store.read(cx).friends.clone();
        if resolve_contact_phone(&uid, &friends, &self.phone_overrides).is_some() {
            self.include_phone = true;
            self.probing_uid = None;
            cx.notify();
            return;
        }
        self.include_phone = false;
        if self.phone_overrides.contains_key(&uid) {
            self.probing_uid = None;
            cx.notify();
            return;
        }
        self.probing_uid = Some(uid.clone());
        let sess_gen = self.store.read(cx).session_gen;
        cx.spawn(async move |this, cx| {
            let uid_bg = uid.clone();
            let fetched = spawn_bg(async move {
                api::user_profile(&uid_bg).await.map(|p| {
                    let s = p.phone.trim().to_string();
                    (!s.is_empty()).then_some(s)
                })
            })
            .await
            .unwrap_or_else(|e| Err(e.to_string()));
            let _ = this.update(cx, |this, cx| {
                if this.store.read(cx).session_gen != sess_gen {
                    return;
                }
                if this.probing_uid.as_deref() == Some(uid.as_str()) {
                    this.probing_uid = None;
                }
                // Chỉ cache khi tra cứu thành công (`Ok`); lỗi mạng tạm thời sẽ cho phép thử lại ở lần chọn sau.
                if let Ok(phone_opt) = fetched {
                    let has_phone = phone_opt.is_some();
                    this.phone_overrides.insert(uid.clone(), phone_opt);
                    if this.selected.as_deref() == Some(uid.as_str())
                        && !this.phone_toggled_by_user
                    {
                        this.include_phone = has_phone;
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn close(store: &Entity<AppStore>, cx: &mut gpui::App) {
        store.update(cx, |s, cx| {
            s.send_card_open = false;
            cx.notify();
        });
    }
}

impl Render for SendCardModalView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (open, lang, theme, friends, friends_loading, labels) = {
            let s = self.store.read(cx);
            (
                s.send_card_open,
                s.lang(),
                s.shell_settings.theme.clone(),
                s.friends.clone(),
                s.friends_loading,
                s.conv_labels.clone(),
            )
        };
        if !open {
            self.was_open = false;
            return div().into_any_element();
        }
        if !self.was_open {
            self.was_open = true;
            self.selected = None;
            self.label = None;
            self.include_phone = false;
            self.phone_toggled_by_user = false;
            self.probing_uid = None;
            self.search_input
                .update(cx, |st, cx| st.set_value("", window, cx));
            let input = self.search_input.clone();
            cx.defer_in(window, move |_, window, cx| {
                input.update(cx, |st, cx| st.focus(window, cx));
            });
        }
        if self.last_lang != lang {
            self.last_lang = lang;
            self.search_input.update(cx, |st, cx| {
                st.set_placeholder(
                    t(
                        lang,
                        "Tìm danh thiếp theo tên hoặc SĐT",
                        "Search contact by name or phone",
                    ),
                    window,
                    cx,
                );
            });
        }

        let pal = palette(&theme);
        let query = self.search_input.read(cx).value().to_string();
        let label_uids: Option<Vec<String>> = self
            .label
            .and_then(|id| labels.iter().find(|l| l.id == id))
            .map(|l| l.conversations.clone());
        let rows = filter_friends(&friends, &query, label_uids.as_deref());
        let total_matches = rows.len();

        // Hàng chip phân loại: "Tất cả" + các nhãn của tôi.
        let mut chips = div().flex().flex_wrap().items_center().gap(px(6.0));
        let chip = |id: SharedString,
                    text: String,
                    active: bool,
                    target: Option<i64>,
                    cx: &mut Context<Self>|
         -> AnyElement {
            div()
                .id(ElementId::Name(id))
                .px(px(11.0))
                .py(px(4.0))
                .rounded_full()
                .text_size(px(12.0))
                .font_weight(FontWeight::MEDIUM)
                .cursor_pointer()
                .bg(if active { pal.accent } else { pal.surface2 })
                .text_color(if active { pal.accent_ink } else { pal.text2 })
                .hover(move |s| s.bg(if active { pal.accent2 } else { pal.surface3 }))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.label = target;
                    cx.notify();
                }))
                .child(text)
                .into_any_element()
        };
        chips = chips.child(chip(
            "sc-chip-all".into(),
            t(lang, "Tất cả", "All").to_string(),
            self.label.is_none(),
            None,
            cx,
        ));
        for l in labels.iter().filter(|l| !l.text.trim().is_empty()) {
            chips = chips.child(chip(
                format!("sc-chip-{}", l.id).into(),
                l.text.clone(),
                self.label == Some(l.id),
                Some(l.id),
                cx,
            ));
        }

        let mut list = div()
            .id("send-card-list")
            .h(px(320.0))
            .overflow_y_scroll()
            .flex()
            .flex_col();
        if rows.is_empty() {
            let empty_msg = if friends.is_empty() && friends_loading {
                t(lang, "Đang tải danh sách bạn bè…", "Loading contacts…")
            } else {
                t(lang, "Không tìm thấy người phù hợp.", "No matching contacts.")
            };
            let show_retry = friends.is_empty() && !friends_loading && query.trim().is_empty();
            let st_retry = self.store.clone();
            list = list.child(
                div()
                    .py(px(28.0))
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(px(10.0))
                    .child(
                        div()
                            .text_center()
                            .text_size(px(12.5))
                            .text_color(pal.muted)
                            .child(empty_msg),
                    )
                    .when(show_retry, |el| {
                        el.child(
                            div()
                                .id("sc-retry-friends")
                                .px(px(12.0))
                                .py(px(5.0))
                                .rounded(px(8.0))
                                .bg(pal.surface2)
                                .border_1()
                                .border_color(pal.border)
                                .text_size(px(12.0))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(pal.accent_fg)
                                .cursor_pointer()
                                .hover(move |s| s.bg(pal.surface3))
                                .on_click(move |_, _, cx| {
                                    cx.stop_propagation();
                                    crate::app::social_actions::load_contacts_now(
                                        st_retry.clone(),
                                        cx,
                                    );
                                })
                                .child(t(lang, "Tải lại danh bạ", "Reload contacts")),
                        )
                    }),
            );
        } else {
            let mut last_letter: Option<char> = None;
            for f in rows.into_iter().take(MAX_ROWS) {
                let letter = group_letter(&f.name);
                if last_letter != Some(letter) {
                    last_letter = Some(letter);
                    list = list.child(
                        div()
                            .px(px(6.0))
                            .pt(px(10.0))
                            .pb(px(4.0))
                            .text_size(px(12.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(pal.text)
                            .child(letter.to_string()),
                    );
                }
                let is_on = self.selected.as_deref() == Some(f.uid.as_str());
                let uid_click = f.uid.clone();
                let row_phone = {
                    let p = f.phone.trim();
                    if !p.is_empty() {
                        Some(p.to_string())
                    } else {
                        self.phone_overrides.get(&f.uid).and_then(|o| o.clone())
                    }
                };
                let sub = if let Some(ph) = row_phone {
                    Some(ph)
                } else if !f.zalo_name.trim().is_empty() && f.zalo_name.trim() != f.name.trim() {
                    Some(f.zalo_name.clone())
                } else {
                    None
                };
                let av = render_avatar(&self.store, &f.avatar, &f.name, 36.0, false, pal, cx);
                list = list.child(
                    div()
                        .id(ElementId::Name(SharedString::from(format!("sc-row-{}", f.uid))))
                        .flex()
                        .items_center()
                        .gap(px(12.0))
                        .px(px(8.0))
                        .py(px(6.0))
                        .rounded(px(9.0))
                        .cursor_pointer()
                        .bg(if is_on { pal.accent_soft } else { hexa(0, 0.0) })
                        .hover(move |s| s.bg(if is_on { pal.accent_soft } else { pal.hover_subtle }))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.select_contact(uid_click.clone(), cx);
                        }))
                        .child(radio(is_on, pal))
                        .child(av)
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .child(
                                    div()
                                        .text_size(px(13.5))
                                        .text_color(pal.text)
                                        .truncate()
                                        .child(f.name.clone()),
                                )
                                .when_some(sub, |el, sub| {
                                    el.child(
                                        div()
                                            .text_size(px(11.5))
                                            .text_color(pal.muted)
                                            .truncate()
                                            .child(sub),
                                    )
                                }),
                        ),
                );
            }
            if total_matches > MAX_ROWS {
                list = list.child(
                    div()
                        .py(px(10.0))
                        .text_center()
                        .text_size(px(11.5))
                        .text_color(pal.muted)
                        .child(t(
                            lang,
                            "Còn nhiều người khác, hãy nhập tên để thu hẹp.",
                            "More contacts match, type a name to narrow down.",
                        )),
                );
            }
        }

        let selected_phone = self
            .selected
            .as_deref()
            .and_then(|uid| resolve_contact_phone(uid, &friends, &self.phone_overrides));
        let is_probing = self.selected.is_some() && self.probing_uid == self.selected;
        let can_send = self.selected.is_some() && !is_probing;
        let phone_enabled = selected_phone.is_some();
        let phone_checked = phone_enabled && self.include_phone;
        let phone_hint = if let Some(ref ph) = selected_phone {
            Some(ph.clone())
        } else if is_probing {
            Some(t(lang, "Đang kiểm tra SĐT…", "Checking phone…").to_string())
        } else if self.selected.is_some() {
            Some(t(lang, "Không có số điện thoại", "No phone number").to_string())
        } else {
            None
        };
        let selected_phone_for_send = selected_phone.clone();
        let st_close_bg = self.store.clone();
        let st_close_hdr = self.store.clone();
        let st_close_btn = self.store.clone();

        let phone_row = div()
            .id("sc-include-phone")
            .px(px(16.0))
            .py(px(9.0))
            .border_t_1()
            .border_color(pal.border)
            .flex()
            .items_center()
            .gap(px(8.0))
            .when(phone_enabled, |el| {
                el.cursor_pointer()
                    .hover(move |s| s.bg(pal.hover_subtle))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.include_phone = !this.include_phone;
                        this.phone_toggled_by_user = true;
                        cx.notify();
                    }))
            })
            .child(checkbox(phone_checked, !phone_enabled, pal))
            .child(
                div()
                    .text_size(px(12.5))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(if phone_enabled { pal.text } else { pal.muted })
                    .child(t(
                        lang,
                        "Gửi kèm số điện thoại",
                        "Include phone number",
                    )),
            )
            .when_some(phone_hint, |el, hint| {
                el.child(
                    div()
                        .ml_auto()
                        .text_size(px(12.0))
                        .text_color(if phone_enabled { pal.text2 } else { pal.muted })
                        .child(hint),
                )
            });

        let dialog = div()
            .w(px(460.0))
            .max_w(px(520.0))
            .rounded(px(16.0))
            .bg(pal.surface)
            .border_1()
            .border_color(pal.border_strong)
            .shadow_lg()
            .flex()
            .flex_col()
            .child(modal_header(
                t(lang, "Gửi danh thiếp", "Send contact card"),
                pal,
                move |_, cx| Self::close(&st_close_hdr, cx),
            ))
            .child(
                div()
                    .p(px(16.0))
                    .flex()
                    .flex_col()
                    .gap(px(12.0))
                    .child(Input::new(&self.search_input).small().cleanable(true))
                    .child(chips)
                    .child(div().h(px(1.0)).w_full().bg(pal.border))
                    .child(list),
            )
            .child(phone_row)
            .child(
                div()
                    .px(px(16.0))
                    .py(px(12.0))
                    .border_t_1()
                    .border_color(pal.border)
                    .flex()
                    .items_center()
                    .justify_end()
                    .gap(px(8.0))
                    .child(action_btn(
                        "sc-cancel",
                        t(lang, "Hủy", "Cancel"),
                        false,
                        false,
                        pal,
                        move |_, cx| Self::close(&st_close_btn, cx),
                    ))
                    .child(
                        div()
                            .id("sc-submit")
                            .px(px(14.0))
                            .py(px(7.0))
                            .rounded(px(9.0))
                            .bg(if can_send { pal.accent } else { pal.surface3 })
                            .text_color(if can_send { pal.accent_ink } else { pal.muted })
                            .text_size(px(13.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .when(can_send, |el| {
                                el.cursor_pointer()
                                    .hover(move |s| s.bg(pal.accent2))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        let Some(uid) = this.selected.clone() else {
                                            return;
                                        };
                                        let phone_to_send = if this.include_phone {
                                            selected_phone_for_send.clone()
                                        } else {
                                            None
                                        };
                                        Self::close(&this.store, cx);
                                        chat_actions::send_contact_card_now(
                                            this.store.clone(),
                                            uid,
                                            phone_to_send,
                                            cx,
                                        );
                                    }))
                            })
                            .child(t(lang, "Gửi danh thiếp", "Send card")),
                    ),
            );

        modal_backdrop(
            "send-card-backdrop",
            pal,
            move |_, cx| Self::close(&st_close_bg, cx),
            dialog,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn f(uid: &str, name: &str, zalo: &str, phone: &str) -> FriendItem {
        FriendItem {
            uid: uid.into(),
            name: name.into(),
            zalo_name: zalo.into(),
            phone: phone.into(),
            ..Default::default()
        }
    }

    #[test]
    fn group_letter_folds_vietnamese_and_buckets_symbols() {
        assert_eq!(group_letter("Ánh Nguyễn"), 'A');
        assert_eq!(group_letter("đức"), 'D');
        assert_eq!(group_letter("+84 972"), '#');
        assert_eq!(group_letter(""), '#');
    }

    #[test]
    fn filter_friends_sorts_searches_and_filters_by_label() {
        let friends = vec![
            f("3", "Zin", "", "0909123456"),
            f("1", "Ánh Nguyễn", "Anh", ""),
            f("2", "A Hướng", "", "+84 368 983 631"),
            f("", "Không uid", "", ""),
        ];
        let all = filter_friends(&friends, "", None);
        assert_eq!(
            all.iter().map(|x| x.uid.as_str()).collect::<Vec<_>>(),
            ["2", "1", "3"]
        );
        // Tìm không dấu, khớp cả tên Zalo và số điện thoại.
        let q = filter_friends(&friends, "nguyen", None);
        assert_eq!(q.len(), 1);
        assert_eq!(filter_friends(&friends, "anh", None).len(), 1);
        assert_eq!(filter_friends(&friends, "368983", None)[0].uid, "2");
        // Truy vấn trộn chữ + số ("An 1") không được khớp nhầm SĐT chỉ vì chứa chữ số '1'.
        assert!(filter_friends(&friends, "An 1", None).is_empty());
        // Lọc theo nhãn: hỗ trợ uid trần và tiền tố `u`.
        let uids = vec!["u1".to_string(), "3".to_string()];
        let l = filter_friends(&friends, "", Some(&uids));
        assert_eq!(
            l.iter().map(|x| x.uid.as_str()).collect::<Vec<_>>(),
            ["1", "3"]
        );
    }

    #[test]
    fn resolve_contact_phone_prefers_friend_item_then_profile_override() {
        let friends = vec![
            f("1", "A", "", " 0901234567 "),
            f("2", "B", "", ""),
        ];
        let mut overrides = HashMap::new();
        overrides.insert("2".to_string(), Some("+84368983631".to_string()));
        overrides.insert("3".to_string(), None);

        assert_eq!(
            resolve_contact_phone("1", &friends, &overrides).as_deref(),
            Some("0901234567")
        );
        assert_eq!(
            resolve_contact_phone("2", &friends, &overrides).as_deref(),
            Some("+84368983631")
        );
        assert_eq!(resolve_contact_phone("3", &friends, &overrides), None);
    }
}
