//! Toàn bộ 10 hộp thoại Modal toàn cục thuần GPUI (`GlobalModalsView`).
//!
//! Bao gồm:
//! 1. `ForwardDialog` (chuyển tiếp 1 tin hoặc hàng loạt nhiều tin)
//! 2. `CreatePollModal` (tạo bình chọn nhóm, hỗ trợ `poll_prefill` khi nhân bản)
//! 3. `PollDetailModal` (xem & bình chọn, thanh % phiếu, thêm phương án, khoá, nhân bản, xem người bầu)
//! 4. `HideConvModal` + `PinPad` 4 ô trực quan (bật/tắt PIN 4 số, tự nộp khi đủ 4 số, báo lỗi)
//! 5. `ConfirmThreadModal` (xác nhận Xoá hội thoại / Rời nhóm / Giải tán nhóm)
//! 6. `AddToGroupModal` (chọn nhóm để thêm người dùng)
//! 7. `ReminderDetailModal` (xem lịch chi tiết, sửa & xoá nhắc hẹn)
//! 8. `StickerPackPreviewModal` (xem trước bộ sticker, tải/bỏ lưu & gửi nhanh)
//! 9. `MsgPreviewModal` (xem nhanh tin cũ/ghim/thùng rác + "Khôi phục & xem trong chat")
//! 10. `LogoutConfirmModal` (tuỳ chọn xoá dữ liệu cục bộ & đăng xuất)

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use gpui::prelude::*;
use crate::ui::zoom::{logical, px};
use gpui::{
    AnyElement, App, AsyncApp, Context, Entity, FontWeight, ListAlignment, ListState, MouseButton,
    SharedString, Subscription, Window, div, list, relative,
};
use gpui_component::input::{Input, InputEvent, InputState};

use crate::api;
use crate::app::{
    AppStore, ForwardMediaTarget, MsgPreviewModalState, ReminderDetailState, chat_actions,
    media_actions, social_actions, spawn_bg,
};
use crate::i18n::{Lang, t};
use crate::ui::common::{
    action_btn, fmt_rel_time, fmt_time, modal_backdrop, modal_header, now_ms,
    person_needs_profile_fetch, pill_badge, render_avatar, render_sticker_img,
    resolve_person_identity,
};
use crate::ui::icons::{IconKind, icon};
use crate::ui::theme::{Palette, hex, hexa, palette};

const LABEL_COLOR_SWATCHES: &[(&str, u32)] = &[
    ("#d91b1b", 0xd91b1b),
    ("#ff6905", 0xff6905),
    ("#fac000", 0xfac000),
    ("#15a85f", 0x15a85f),
    ("#0b7cff", 0x0b7cff),
    ("#6f3fcf", 0x6f3fcf),
    ("#f31bc8", 0xf31bc8),
    ("#64748b", 0x64748b),
];

/// Quy đổi số ngày từ 1970-01-01 sang `(năm, tháng, ngày)` (Howard Hinnant).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (y, m as u32, d as u32)
}

fn render_check_box(checked: bool, pal: Palette) -> AnyElement {
    div()
        .size(px(18.0))
        .rounded(px(5.0))
        .bg(if checked { pal.accent } else { pal.surface2 })
        .border_1()
        .border_color(if checked { pal.accent } else { pal.border_strong })
        .flex()
        .items_center()
        .justify_center()
        .flex_shrink_0()
        .when(checked, |el| {
            el.child(icon(IconKind::Check, 11.0, pal.accent_ink))
        })
        .into_any_element()
}

fn render_radio_box(checked: bool, multi: bool, pal: Palette) -> AnyElement {
    if multi {
        return render_check_box(checked, pal);
    }
    div()
        .size(px(18.0))
        .rounded_full()
        .bg(if checked { pal.accent } else { pal.surface2 })
        .border_1()
        .border_color(if checked { pal.accent } else { pal.border_strong })
        .flex()
        .items_center()
        .justify_center()
        .flex_shrink_0()
        .when(checked, |el| {
            el.child(div().size(px(7.0)).rounded_full().bg(pal.accent_ink))
        })
        .into_any_element()
}

pub struct GlobalModalsView {
    store: Entity<AppStore>,
    // ForwardDialog
    forward_search_input: Entity<InputState>,
    forward_note_input: Entity<InputState>,
    forward_search_query: String,
    forward_scope: usize,
    forward_picked: Vec<String>,
    forward_last_key: String,
    forward_list_state: ListState,
    forward_list_key: (usize, usize, String),
    last_lang: Lang,
    // CreateReminderModal & CreateTodoModal
    rem_create_input: Entity<InputState>,
    rem_create_delay_mins: i64,
    rem_create_was_open: bool,
    todo_create_input: Entity<InputState>,
    todo_create_was_open: bool,
    // AddToGroupModal
    atg_search_input: Entity<InputState>,
    atg_search_query: String,
    atg_last_uid: String,
    // CreatePollModal
    poll_question_input: Entity<InputState>,
    poll_option_inputs: Vec<Entity<InputState>>,
    poll_option_subs: Vec<Subscription>,
    poll_allow_multi: bool,
    poll_allow_add: bool,
    poll_hide_voters: bool,
    poll_anonymous: bool,
    poll_was_open: bool,
    // PollDetailModal
    poll_add_opt_input: Entity<InputState>,
    pd_poll_id: i64,
    pd_selected: HashSet<i64>,
    pd_vote_changed: bool,
    pd_adding: bool,
    pd_voter_view: Option<i64>,
    poll_events_key: (String, i64, u64),
    poll_events_cache: Vec<api::PollEvent>,
    pd_resolved_profiles: HashMap<String, api::UserMini>,
    pd_profile_fetch_key: String,
    // HideConvModal + PinPad
    pin_input: Entity<InputState>,
    hide_use_pin: bool,
    hide_pin_err: String,
    hide_last_tid: String,
    // ReminderDetailModal
    rem_edit_input: Entity<InputState>,
    rem_editing: bool,
    rem_delay_mins: i64,
    rem_last_id: String,
    // LabelManagerModal (Quản lý thẻ phân loại Zalo)
    label_name_input: Entity<InputState>,
    label_color_idx: usize,
    label_edit_id: Option<i64>,
    label_saving: bool,
    _subs: Vec<Subscription>,
}

impl GlobalModalsView {
    pub fn new(store: Entity<AppStore>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let lang = store.read(cx).lang();

        let forward_search_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(t(
                lang,
                "Tìm người nhận, nhóm hoặc Cloud…",
                "Search contacts, groups, or Cloud…",
            ))
        });
        let forward_note_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(t(
                lang,
                "Nhập tin nhắn kèm theo (tuỳ chọn)…",
                "Add a companion message (optional)…",
            ))
        });
        let poll_question_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(t(lang, "Đặt câu hỏi bình chọn…", "Ask a question…"))
        });
        let opt1 = cx.new(|cx| {
            InputState::new(window, cx).placeholder(format!("{} 1", t(lang, "Phương án", "Option")))
        });
        let opt2 = cx.new(|cx| {
            InputState::new(window, cx).placeholder(format!("{} 2", t(lang, "Phương án", "Option")))
        });
        let mut poll_option_subs = vec![
            cx.subscribe_in(&opt1, window, |_this, _, ev: &InputEvent, _, cx| {
                if matches!(ev, InputEvent::Change) {
                    cx.notify();
                }
            }),
            cx.subscribe_in(&opt2, window, |_this, _, ev: &InputEvent, _, cx| {
                if matches!(ev, InputEvent::Change) {
                    cx.notify();
                }
            }),
        ];
        {
            let mut prev1 = false;
            poll_option_subs.push(cx.observe(&opt1, move |_, inp, cx| {
                let non_empty = !inp.read(cx).value().trim().is_empty();
                if non_empty != prev1 {
                    prev1 = non_empty;
                    cx.notify();
                }
            }));
            let mut prev2 = false;
            poll_option_subs.push(cx.observe(&opt2, move |_, inp, cx| {
                let non_empty = !inp.read(cx).value().trim().is_empty();
                if non_empty != prev2 {
                    prev2 = non_empty;
                    cx.notify();
                }
            }));
        }
        let poll_add_opt_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(t(
                lang,
                "Tên lựa chọn mới… (Enter để thêm)",
                "New option… (Press Enter to add)",
            ))
        });
        let pin_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("0000")
                .masked(true)
        });
        let rem_edit_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(t(lang, "Nội dung nhắc hẹn…", "Reminder content…"))
        });
        let label_name_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(t(
                lang,
                "Nhập tên thẻ phân loại…",
                "Enter label name…",
            ))
        });
        let rem_create_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(t(lang, "Nhập nội dung nhắc hẹn…", "Enter reminder content…"))
        });
        let todo_create_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(t(lang, "Nhập nội dung công việc…", "Enter task description…"))
        });
        let atg_search_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(t(lang, "Tìm nhóm…", "Search groups…"))
        });

        let mut subs = Vec::new();
        subs.push(cx.subscribe(&store, |this, _, event, _| {
            if matches!(event, crate::app::AppEvent::ZoomChanged) {
                this.forward_list_state.remeasure();
            }
        }));
        subs.push(cx.observe(&store, |this, store, cx| {
            let s = store.read(cx);
            if s.forward_for.is_none() && s.forward_batch.is_none() && s.forward_media.is_none() {
                this.forward_picked.clear();
                this.forward_last_key.clear();
                this.forward_search_query.clear();
                this.forward_scope = 0;
                this.forward_list_key = (0, 0, String::new());
            }
            if !s.poll_modal_open {
                this.poll_was_open = false;
            }
            if !s.reminder_modal_open {
                this.rem_create_was_open = false;
            }
            if !s.todo_modal_open {
                this.todo_create_was_open = false;
            }
            if s.add_to_group_for.is_none() {
                this.atg_last_uid.clear();
                this.atg_search_query.clear();
            }
            if s.poll_detail_modal.is_none() {
                this.pd_poll_id = 0;
                this.pd_selected.clear();
                this.pd_vote_changed = false;
                this.pd_adding = false;
                this.pd_voter_view = None;
                this.poll_events_key = (String::new(), 0, 0);
                this.poll_events_cache.clear();
                this.pd_profile_fetch_key.clear();
            }
            if s.hide_conv_for.is_none() {
                this.hide_last_tid.clear();
                this.hide_pin_err.clear();
            }
            if s.reminder_detail.is_none() {
                this.rem_editing = false;
                this.rem_last_id.clear();
            }
            if !s.label_manager_open {
                this.label_edit_id = None;
                this.label_saving = false;
            }
            cx.notify();
        }));

        // Forward search sync (lưu cục bộ trên view — không bắn `AppStore::notify()` toàn app mỗi phím gõ)
        subs.push(cx.subscribe_in(
            &forward_search_input,
            window,
            |this, state, ev: &InputEvent, _, cx| {
                if matches!(ev, InputEvent::Change) {
                    let q = state.read(cx).value().to_string();
                    if this.forward_search_query != q {
                        this.forward_search_query = q;
                        cx.notify();
                    }
                }
            },
        ));
        subs.push(cx.observe(&forward_search_input, |this, state, cx| {
            let q = state.read(cx).value().to_string();
            if this.forward_search_query != q {
                this.forward_search_query = q;
                cx.notify();
            }
        }));

        // Forward note Enter -> submit
        subs.push(cx.subscribe_in(
            &forward_note_input,
            window,
            |this, _, ev: &InputEvent, window, cx| {
                if matches!(ev, InputEvent::PressEnter { .. }) {
                    this.submit_forward(window, cx);
                }
            },
        ));

        // Poll question change -> re-evaluate submit enabled state (kể cả khi đang IME preedit)
        subs.push(cx.subscribe_in(
            &poll_question_input,
            window,
            |_this, _, ev: &InputEvent, _, cx| {
                if matches!(ev, InputEvent::Change) {
                    cx.notify();
                }
            },
        ));
        {
            let mut prev_non_empty = false;
            subs.push(cx.observe(&poll_question_input, move |_, inp, cx| {
                let non_empty = !inp.read(cx).value().trim().is_empty();
                if non_empty != prev_non_empty {
                    prev_non_empty = non_empty;
                    cx.notify();
                }
            }));
        }

        // Poll detail add-option Enter -> submit
        subs.push(cx.subscribe_in(
            &poll_add_opt_input,
            window,
            |this, _, ev: &InputEvent, window, cx| {
                if matches!(ev, InputEvent::PressEnter { .. }) {
                    this.submit_poll_add_option(window, cx);
                }
            },
        ));

        // HideConv PIN input: chỉ giữ tối đa 4 chữ số, Enter nộp khi đủ 4 số
        subs.push(cx.subscribe_in(
            &pin_input,
            window,
            |this, state, ev: &InputEvent, window, cx| match ev {
                InputEvent::Change => {
                    let raw = state.read(cx).value().to_string();
                    let digits: String =
                        raw.chars().filter(|c| c.is_ascii_digit()).take(4).collect();
                    let had_invalid = raw.chars().any(|c| !c.is_ascii_digit());
                    if digits != raw {
                        state.update(cx, |inp, cx| inp.set_value(digits.clone(), window, cx));
                    }
                    let lang = this.store.read(cx).lang();
                    if had_invalid {
                        this.hide_pin_err = t(
                            lang,
                            "Mã PIN chỉ gồm các chữ số 0–9",
                            "PIN must contain digits 0–9 only",
                        )
                        .to_string();
                    } else {
                        this.hide_pin_err.clear();
                    }
                    cx.notify();
                }
                InputEvent::PressEnter { .. } => {
                    let pin_len = state
                        .read(cx)
                        .value()
                        .chars()
                        .filter(|c| c.is_ascii_digit())
                        .count();
                    if pin_len == 4 {
                        this.submit_hide_conv(true, window, cx);
                    }
                }
                _ => {}
            },
        ));

        subs.push(cx.subscribe_in(
            &label_name_input,
            window,
            |this, _, ev: &InputEvent, window, cx| {
                if matches!(ev, InputEvent::PressEnter { .. }) {
                    this.submit_label_form(window, cx);
                }
            },
        ));
        subs.push(cx.subscribe_in(
            &rem_create_input,
            window,
            |this, _, ev: &InputEvent, window, cx| match ev {
                InputEvent::Change => cx.notify(),
                InputEvent::PressEnter { .. } => this.submit_create_reminder(window, cx),
                _ => {}
            },
        ));
        {
            let mut prev_non_empty = false;
            subs.push(cx.observe(&rem_create_input, move |_, inp, cx| {
                let non_empty = !inp.read(cx).value().trim().is_empty();
                if non_empty != prev_non_empty {
                    prev_non_empty = non_empty;
                    cx.notify();
                }
            }));
        }
        subs.push(cx.subscribe_in(
            &todo_create_input,
            window,
            |this, _, ev: &InputEvent, window, cx| match ev {
                InputEvent::Change => cx.notify(),
                InputEvent::PressEnter { .. } => this.submit_create_todo(window, cx),
                _ => {}
            },
        ));
        {
            let mut prev_non_empty = false;
            subs.push(cx.observe(&todo_create_input, move |_, inp, cx| {
                let non_empty = !inp.read(cx).value().trim().is_empty();
                if non_empty != prev_non_empty {
                    prev_non_empty = non_empty;
                    cx.notify();
                }
            }));
        }
        subs.push(cx.subscribe_in(
            &atg_search_input,
            window,
            |this, state, ev: &InputEvent, _, cx| {
                if matches!(ev, InputEvent::Change) {
                    let q = state.read(cx).value().to_string();
                    if this.atg_search_query != q {
                        this.atg_search_query = q;
                        cx.notify();
                    }
                }
            },
        ));
        subs.push(cx.observe(&atg_search_input, |this, state, cx| {
            let q = state.read(cx).value().to_string();
            if this.atg_search_query != q {
                this.atg_search_query = q;
                cx.notify();
            }
        }));

        Self {
            store,
            forward_search_input,
            forward_note_input,
            forward_search_query: String::new(),
            forward_scope: 0,
            forward_picked: Vec::new(),
            forward_last_key: String::new(),
            forward_list_state: ListState::new(0, ListAlignment::Top, px(240.0)),
            forward_list_key: (0, 0, String::new()),
            last_lang: lang,
            rem_create_input,
            rem_create_delay_mins: 60,
            rem_create_was_open: false,
            todo_create_input,
            todo_create_was_open: false,
            atg_search_input,
            atg_search_query: String::new(),
            atg_last_uid: String::new(),
            poll_question_input,
            poll_option_inputs: vec![opt1, opt2],
            poll_option_subs,
            poll_allow_multi: true,
            poll_allow_add: true,
            poll_hide_voters: false,
            poll_anonymous: false,
            poll_was_open: false,
            poll_add_opt_input,
            pd_poll_id: 0,
            pd_selected: HashSet::new(),
            pd_vote_changed: false,
            pd_adding: false,
            pd_voter_view: None,
            poll_events_key: (String::new(), 0, 0),
            poll_events_cache: Vec::new(),
            pd_resolved_profiles: HashMap::new(),
            pd_profile_fetch_key: String::new(),
            pin_input,
            hide_use_pin: true,
            hide_pin_err: String::new(),
            hide_last_tid: String::new(),
            rem_edit_input,
            rem_editing: false,
            rem_delay_mins: 60,
            rem_last_id: String::new(),
            label_name_input,
            label_color_idx: 4,
            label_edit_id: None,
            label_saving: false,
            _subs: subs,
        }
    }

    fn current_forward_indices(&self, cx: &App) -> Vec<usize> {
        let s = self.store.read(cx);
        if let Some(batch) = s.forward_batch.as_ref().filter(|v| !v.is_empty()) {
            batch.clone()
        } else if let Some(idx) = s.forward_for {
            vec![idx]
        } else {
            Vec::new()
        }
    }

    fn submit_forward(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.forward_picked.is_empty() {
            return;
        }
        let targets = self.forward_picked.clone();
        let note = self.forward_note_input.read(cx).value().to_string();
        let forward_media = self.store.read(cx).forward_media.clone();
        if let Some(media) = forward_media {
            chat_actions::forward_media_now(self.store.clone(), media, targets, note, cx);
        } else {
            let indices = self.current_forward_indices(cx);
            if indices.is_empty() {
                return;
            }
            if indices.len() == 1 {
                chat_actions::forward_many_now(self.store.clone(), indices[0], targets, note, cx);
            } else {
                chat_actions::forward_batch_now(self.store.clone(), indices, targets, note, cx);
            }
        }
        self.forward_picked.clear();
        self.forward_search_query.clear();
        self.forward_scope = 0;
        self.forward_search_input
            .update(cx, |inp, cx| inp.set_value("", window, cx));
        self.forward_note_input
            .update(cx, |inp, cx| inp.set_value("", window, cx));
    }

    fn submit_create_reminder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let title = self.rem_create_input.read(cx).value().trim().to_string();
        if title.is_empty() {
            return;
        }
        let delay = self.rem_create_delay_mins.max(1);
        self.store.update(cx, |s, cx| {
            s.reminder_title = title;
            s.reminder_delay_mins = delay;
            s.reminder_modal_open = false;
            cx.notify();
        });
        social_actions::reminder_now(self.store.clone(), cx);
        self.rem_create_input
            .update(cx, |inp, cx| inp.set_value("", window, cx));
    }

    fn submit_create_todo(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let content = self.todo_create_input.read(cx).value().trim().to_string();
        if content.is_empty() {
            return;
        }
        let tid = self.store.read(cx).active.clone();
        self.store.update(cx, |s, cx| {
            s.todo_modal_open = false;
            cx.notify();
        });
        social_actions::todo_create_now(self.store.clone(), content, tid, cx);
        self.todo_create_input
            .update(cx, |inp, cx| inp.set_value("", window, cx));
    }

    fn sync_create_poll_state(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (prefill, lang) = self.store.update(cx, |s, _| (s.poll_prefill.take(), s.lang()));

        if !self.poll_was_open {
            self.poll_was_open = true;
            self.poll_allow_multi = true;
            self.poll_allow_add = true;
            self.poll_hide_voters = false;
            self.poll_anonymous = false;
            self.poll_question_input
                .update(cx, |inp, cx| inp.set_value("", window, cx));
            while self.poll_option_inputs.len() > 2 {
                self.poll_option_inputs.pop();
                self.poll_option_subs.pop();
            }
            for inp in &self.poll_option_inputs {
                inp.update(cx, |i, cx| i.set_value("", window, cx));
            }
        }

        if let Some(p) = prefill {
            if !p.question.trim().is_empty() {
                let q = p.question.clone();
                self.poll_question_input
                    .update(cx, |inp, cx| inp.set_value(q, window, cx));
            }
            let opts: Vec<String> = p.options.iter().map(|o| o.content.clone()).collect();
            if opts.len() >= 2 {
                self.poll_option_inputs.clear();
                self.poll_option_subs.clear();
                for (i, text) in opts.into_iter().take(10).enumerate() {
                    let placeholder = format!("{} {}", t(lang, "Phương án", "Option"), i + 1);
                    let ent = cx.new(|cx| {
                        InputState::new(window, cx)
                            .placeholder(placeholder)
                            .default_value(text)
                    });
                    let sub = cx.subscribe_in(&ent, window, |_this, _, ev: &InputEvent, _, cx| {
                        if matches!(ev, InputEvent::Change) {
                            cx.notify();
                        }
                    });
                    self.poll_option_inputs.push(ent);
                    self.poll_option_subs.push(sub);
                }
            }
            self.poll_allow_multi = p.allow_multi;
            self.poll_allow_add = p.allow_add;
            self.poll_anonymous = p.is_anonymous;
            self.poll_hide_voters = p.is_anonymous;
        }
    }

    fn submit_poll_add_option(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.poll_add_opt_input.read(cx).value().trim().to_string();
        if text.is_empty() || self.pd_poll_id <= 0 {
            return;
        }
        let voted: Vec<i64> = self.pd_selected.iter().copied().collect();
        social_actions::poll_add_option_now(self.store.clone(), self.pd_poll_id, text, voted, cx);
        self.poll_add_opt_input
            .update(cx, |inp, cx| inp.set_value("", window, cx));
        self.pd_adding = false;
        cx.notify();
    }

    fn submit_hide_conv(&mut self, with_pin: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some((tid, _)) = self.store.read(cx).hide_conv_for.clone() else {
            return;
        };
        let lang = self.store.read(cx).lang();
        if with_pin {
            let pin: String = self
                .pin_input
                .read(cx)
                .value()
                .chars()
                .filter(|c| c.is_ascii_digit())
                .collect();
            if pin.len() != 4 {
                self.hide_pin_err = t(
                    lang,
                    "Vui lòng nhập đủ 4 chữ số cho mã PIN",
                    "Please enter all 4 digits for the PIN",
                )
                .to_string();
                cx.notify();
                return;
            }
            self.store.update(cx, |s, cx| {
                s.hide_conv_for = None;
                cx.notify();
            });
            self.pin_input.update(cx, |inp, cx| {
                inp.set_value("", window, cx);
                inp.focus(window, cx);
            });
            self.hide_pin_err.clear();
            social_actions::hide_conv_now(self.store.clone(), tid, Some(pin), cx);
        } else {
            self.store.update(cx, |s, cx| {
                s.hide_conv_for = None;
                cx.notify();
            });
            self.pin_input.update(cx, |inp, cx| {
                inp.set_value("", window, cx);
                inp.focus(window, cx);
            });
            self.hide_pin_err.clear();
            social_actions::hide_conv_now(self.store.clone(), tid, None, cx);
        }
    }

    // -----------------------------------------------------------------------
    // 1. ForwardDialog
    // -----------------------------------------------------------------------
    fn render_forward_dialog(
        &mut self,
        indices: Vec<usize>,
        forward_media: Option<ForwardMediaTarget>,
        lang: Lang,
        pal: Palette,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let key = if let Some(ref m) = forward_media {
            format!("media:{}:{}:{}:{}", m.thread_id, m.msg_id, m.cli_id, m.url)
        } else {
            format!("{indices:?}")
        };
        if self.forward_last_key != key {
            self.forward_last_key = key;
            self.forward_picked.clear();
            self.forward_search_query.clear();
            self.forward_scope = 0;
            self.forward_list_key = (0, 0, String::new());
            let search_in = self.forward_search_input.clone();
            let note_in = self.forward_note_input.clone();
            cx.defer_in(window, move |_, window, cx| {
                search_in.update(cx, |inp, cx| inp.set_value("", window, cx));
                note_in.update(cx, |inp, cx| inp.set_value("", window, cx));
            });
        }

        let q = self.forward_search_query.trim().to_lowercase();
        let fwd_scope = self.forward_scope;
        let (snippet, targets, picked_threads, zalo_names) = {
            let s = self.store.read(cx);
            let exclude_tid = if let Some(ref m) = forward_media {
                m.thread_id.as_str()
            } else {
                s.active.as_deref().unwrap_or("")
            };
            let snippet = if let Some(ref m) = forward_media {
                if !m.title.trim().is_empty() {
                    m.title.chars().take(120).collect::<String>()
                } else {
                    m.url.chars().take(120).collect::<String>()
                }
            } else {
                let first = s.messages.get(*indices.first()?)?.clone();
                if indices.len() > 1 {
                    if lang.is_en() {
                        format!("{} selected messages", indices.len())
                    } else {
                        format!("{} tin nhắn đã chọn", indices.len())
                    }
                } else if first.text.trim().is_empty() {
                    api::preview_text(&first)
                } else {
                    first.text.chars().take(120).collect()
                }
            };
            let zalo_names: HashMap<String, String> = s
                .friends
                .iter()
                .filter(|f| !f.zalo_name.trim().is_empty() && f.zalo_name.trim() != f.name.trim())
                .map(|f| (f.uid.clone(), f.zalo_name.clone()))
                .collect();
            let q_fold = crate::ui::sidebar::fold_vi_search(&q);
            let targets: Vec<api::Thread> = s
                .threads
                .iter()
                .filter(|t| t.id != exclude_tid && !t.oa)
                .filter(|t| match fwd_scope {
                    1 => !t.group,
                    2 => t.group,
                    _ => true,
                })
                .filter(|t| {
                    if crate::ui::sidebar::thread_matches_search_query(t, &q, false) {
                        return true;
                    }
                    if !q_fold.is_empty() {
                        if let Some(zn) = zalo_names.get(&t.id) {
                            return crate::ui::sidebar::fold_vi_search(zn).contains(&q_fold);
                        }
                    }
                    false
                })
                .cloned()
                .collect();
            let picked_threads: Vec<api::Thread> = self
                .forward_picked
                .iter()
                .filter_map(|pid| s.threads.iter().find(|t| &t.id == pid).cloned())
                .collect();
            (snippet, targets, picked_threads, zalo_names)
        };

        let is_multi = forward_media.is_none() && indices.len() > 1;
        let title = if is_multi {
            if lang.is_en() {
                format!("Share {} messages", indices.len())
            } else {
                format!("Chia sẻ {} tin nhắn", indices.len())
            }
        } else {
            t(lang, "Chia sẻ tin nhắn", "Share message").to_string()
        };

        let selected_count = self.forward_picked.len();
        let st_close1 = self.store.clone();
        let st_close2 = self.store.clone();

        let next_list_key = (targets.len(), fwd_scope, q.clone());
        if self.forward_list_key != next_list_key {
            self.forward_list_state.reset(targets.len());
            self.forward_list_key = next_list_key;
        }

        let list_el: AnyElement = if targets.is_empty() {
            div()
                .h(px(260.0))
                .py(px(28.0))
                .text_center()
                .text_size(px(12.5))
                .text_color(pal.muted)
                .child(t(
                    lang,
                    "Không có hội thoại phù hợp",
                    "No matching conversations",
                ))
                .into_any_element()
        } else {
            let targets_arc = std::sync::Arc::new(targets);
            let picked_set: std::sync::Arc<HashSet<String>> =
                std::sync::Arc::new(self.forward_picked.iter().cloned().collect());
            let zalo_names_arc = std::sync::Arc::new(zalo_names);
            let store_l = self.store.clone();
            let view_l = cx.entity().clone();
            let list_state = self.forward_list_state.clone();
            div()
                .id("fwd-list-scroll")
                .h(px(260.0))
                .w_full()
                .overflow_hidden()
                .child(
                    list(list_state, move |i, _, cx| {
                        let Some(th) = targets_arc.get(i) else {
                            return div().into_any_element();
                        };
                        let is_picked = picked_set.contains(&th.id);
                        let target_id = th.id.clone();
                        let view_pick = view_l.clone();
                        let subtitle = if th.cloud {
                            Some(t(lang, "Cloud của tôi", "My Cloud").to_string())
                        } else if th.group {
                            Some(t(lang, "Nhóm", "Group").to_string())
                        } else {
                            zalo_names_arc.get(&th.id).cloned()
                        };

                        div()
                            .w_full()
                            .pb(px(4.0))
                            .child(
                                div()
                                    .id(SharedString::from(format!("fwd-row-{i}")))
                                    .w_full()
                                    .px(px(9.0))
                                    .py(px(7.0))
                                    .rounded(px(9.0))
                                    .bg(if is_picked {
                                        pal.accent_soft
                                    } else {
                                        pal.surface2
                                    })
                                    .border_1()
                                    .border_color(if is_picked {
                                        pal.accent
                                    } else {
                                        pal.border
                                    })
                                    .flex()
                                    .items_center()
                                    .gap(px(9.0))
                                    .cursor_pointer()
                                    .hover(move |s| s.bg(pal.surface3))
                                    .on_click(move |_, _, cx| {
                                        view_pick.update(cx, |this, cx| {
                                            if let Some(pos) = this
                                                .forward_picked
                                                .iter()
                                                .position(|x| x == &target_id)
                                            {
                                                this.forward_picked.remove(pos);
                                            } else {
                                                this.forward_picked.push(target_id.clone());
                                            }
                                            cx.notify();
                                        });
                                    })
                                    .child(render_check_box(is_picked, pal))
                                    .child(render_avatar(
                                        &store_l,
                                        &th.avatar,
                                        &th.name,
                                        34.0,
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
                                                    .text_size(px(13.0))
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(pal.text)
                                                    .truncate()
                                                    .child(th.name.clone()),
                                            )
                                            .when_some(subtitle, |el, sub| {
                                                el.child(
                                                    div()
                                                        .text_size(px(11.0))
                                                        .text_color(pal.muted)
                                                        .truncate()
                                                        .child(sub),
                                                )
                                            }),
                                    ),
                            )
                            .into_any_element()
                    })
                    .size_full(),
                )
                .into_any_element()
        };

        let view_clr = cx.entity().clone();
        let view_send = cx.entity().clone();
        let send_lbl = if selected_count > 1 {
            format!("{} ({selected_count})", t(lang, "Chia sẻ", "Share"))
        } else {
            t(lang, "Chia sẻ", "Share").to_string()
        };

        let mut scope_pills = div().flex().items_center().gap(px(5.0));
        for (idx_sc, vi_sc, en_sc) in [
            (0usize, "Tất cả", "All"),
            (1, "Cá nhân", "Direct"),
            (2, "Nhóm", "Groups"),
        ] {
            let on = fwd_scope == idx_sc;
            let view_sc = cx.entity().clone();
            scope_pills = scope_pills.child(
                div()
                    .id(SharedString::from(format!("fwd-scope-{idx_sc}")))
                    .px(px(10.0))
                    .py(px(4.0))
                    .rounded_full()
                    .bg(if on { pal.accent_soft } else { pal.surface2 })
                    .border_1()
                    .border_color(if on { pal.accent } else { pal.border })
                    .text_size(px(11.5))
                    .font_weight(if on {
                        FontWeight::SEMIBOLD
                    } else {
                        FontWeight::MEDIUM
                    })
                    .text_color(if on { pal.accent_fg } else { pal.text2 })
                    .cursor_pointer()
                    .on_click(move |_, _, cx| {
                        view_sc.update(cx, |this, cx| {
                            this.forward_scope = idx_sc;
                            cx.notify();
                        });
                    })
                    .child(t(lang, vi_sc, en_sc)),
            );
        }

        let mut picked_col = div()
            .id("fwd-picked-scroll")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap(px(5.0));
        if picked_threads.is_empty() {
            picked_col = picked_col.child(
                div()
                    .py(px(28.0))
                    .px(px(8.0))
                    .text_center()
                    .text_size(px(12.0))
                    .text_color(pal.muted)
                    .child(t(
                        lang,
                        "Chọn hội thoại ở danh sách bên trái",
                        "Select recipients on the left",
                    )),
            );
        } else {
            for th in &picked_threads {
                let rm_id = th.id.clone();
                let view_rm = cx.entity().clone();
                let av_sm = render_avatar(&self.store, &th.avatar, &th.name, 24.0, false, pal, cx);
                picked_col = picked_col.child(
                    div()
                        .id(SharedString::from(format!("fwd-sel-{}", th.id)))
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
                                .min_w(px(0.0))
                                .text_size(px(12.0))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(pal.text)
                                .truncate()
                                .child(th.name.clone()),
                        )
                        .child(
                            div()
                                .id(SharedString::from(format!("fwd-sel-rm-{}", th.id)))
                                .size(px(20.0))
                                .rounded_full()
                                .flex()
                                .items_center()
                                .justify_center()
                                .flex_shrink_0()
                                .cursor_pointer()
                                .hover(move |s| s.bg(pal.surface3))
                                .on_click(move |_, _, cx| {
                                    let id_rm = rm_id.clone();
                                    view_rm.update(cx, |this, cx| {
                                        this.forward_picked.retain(|x| x != &id_rm);
                                        cx.notify();
                                    });
                                })
                                .child(icon(IconKind::Close, 11.0, pal.muted)),
                        ),
                );
            }
        }

        let view_clr_hdr = cx.entity().clone();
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
                            .child(format!(
                                "{} ({selected_count})",
                                t(lang, "Đã chọn", "Selected")
                            )),
                    )
                    .when(selected_count > 0, |el| {
                        el.child(
                            div()
                                .id("fwd-right-clear")
                                .px(px(6.0))
                                .py(px(2.0))
                                .rounded(px(5.0))
                                .text_size(px(11.0))
                                .text_color(pal.accent_fg)
                                .cursor_pointer()
                                .hover(move |s| s.bg(pal.accent_soft))
                                .on_click(move |_, _, cx| {
                                    view_clr_hdr.update(cx, |this, cx| {
                                        this.forward_picked.clear();
                                        cx.notify();
                                    });
                                })
                                .child(t(lang, "Xoá hết", "Clear")),
                        )
                    }),
            )
            .child(picked_col);

        let card = div()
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
            .child(modal_header(title, pal, move |_, cx| {
                st_close1.update(cx, |s, cx| {
                    s.forward_for = None;
                    s.forward_batch = None;
                    s.forward_media = None;
                    s.forward_search.clear();
                    cx.notify();
                });
            }))
            .child(
                div()
                    .p(px(16.0))
                    .flex()
                    .flex_col()
                    .gap(px(10.0))
                    .child(
                        div()
                            .px(px(10.0))
                            .py(px(8.0))
                            .rounded(px(8.0))
                            .bg(pal.surface2)
                            .border_l_2()
                            .border_color(pal.accent)
                            .text_size(px(12.0))
                            .text_color(pal.muted)
                            .child(snippet),
                    )
                    .child(
                        div()
                            .h(px(330.0))
                            .flex()
                            .gap(px(12.0))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.0))
                                    .flex()
                                    .flex_col()
                                    .gap(px(8.0))
                                    .child(Input::new(&self.forward_search_input).cleanable(true))
                                    .child(scope_pills)
                                    .child(list_el),
                            )
                            .child(right_panel),
                    )
                    .child(Input::new(&self.forward_note_input))
                    .child(
                        div()
                            .pt(px(10.0))
                            .border_t_1()
                            .border_color(pal.border)
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_size(px(12.0))
                                    .text_color(pal.muted)
                                    .child(if selected_count == 0 {
                                        t(
                                            lang,
                                            "Chọn một hoặc nhiều hội thoại",
                                            "Select one or more conversations",
                                        )
                                        .to_string()
                                    } else {
                                        format!(
                                            "{} {selected_count} {}",
                                            t(lang, "Đã chọn", "Selected"),
                                            t(lang, "hội thoại", "conversations")
                                        )
                                    }),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(8.0))
                                    .when(selected_count > 0, |el| {
                                        el.child(action_btn(
                                            "fwd-clear",
                                            t(lang, "Bỏ chọn", "Clear"),
                                            false,
                                            false,
                                            pal,
                                            move |_, cx| {
                                                view_clr.update(cx, |this, cx| {
                                                    this.forward_picked.clear();
                                                    cx.notify();
                                                });
                                            },
                                        ))
                                    })
                                    .child(if selected_count > 0 {
                                        action_btn(
                                            "fwd-submit",
                                            send_lbl,
                                            true,
                                            false,
                                            pal,
                                            move |window, cx| {
                                                view_send.update(cx, |this, cx| {
                                                    this.submit_forward(window, cx);
                                                });
                                            },
                                        )
                                    } else {
                                        div()
                                            .px(px(13.0))
                                            .py(px(7.0))
                                            .rounded(px(9.0))
                                            .bg(pal.surface2)
                                            .text_size(px(13.0))
                                            .text_color(pal.faint)
                                            .opacity(0.6)
                                            .child(send_lbl)
                                            .into_any_element()
                                    }),
                            ),
                    ),
            );

        Some(modal_backdrop(
            "forward-modal-backdrop",
            pal,
            move |_, cx| {
                st_close2.update(cx, |s, cx| {
                    s.forward_for = None;
                    s.forward_batch = None;
                    s.forward_media = None;
                    s.forward_search.clear();
                    cx.notify();
                });
            },
            card,
        ))
    }

    // -----------------------------------------------------------------------
    // 2. CreatePollModal
    // -----------------------------------------------------------------------
    fn render_create_poll_modal(
        &mut self,
        lang: Lang,
        pal: Palette,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let gid = self.store.read(cx).active.clone()?;
        self.sync_create_poll_state(window, cx);

        let q_val = self.poll_question_input.read(cx).value().to_string();
        let opt_vals: Vec<String> = self
            .poll_option_inputs
            .iter()
            .map(|e| e.read(cx).value().to_string())
            .collect();
        let valid_opts = opt_vals.iter().filter(|s| !s.trim().is_empty()).count();
        let can_submit = !q_val.trim().is_empty() && valid_opts >= 2;
        let opt_count = self.poll_option_inputs.len();

        let mut opts_col = div().flex().flex_col().gap(px(6.0));
        for (idx, inp_ent) in self.poll_option_inputs.iter().enumerate() {
            let view_rm = cx.entity().clone();
            opts_col = opts_col.child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .child(div().flex_1().min_w(px(0.0)).child(Input::new(inp_ent)))
                    .when(opt_count > 2, |el| {
                        el.child(
                            div()
                                .id(SharedString::from(format!("cpoll-rm-{idx}")))
                                .size(px(28.0))
                                .rounded(px(7.0))
                                .flex()
                                .items_center()
                                .justify_center()
                                .cursor_pointer()
                                .hover(|s| s.bg(hexa(0xf05d67, 0.18)))
                                .on_click(move |_, _, cx| {
                                    view_rm.update(cx, |this, cx| {
                                        if idx < this.poll_option_inputs.len()
                                            && this.poll_option_inputs.len() > 2
                                        {
                                            this.poll_option_inputs.remove(idx);
                                            if idx < this.poll_option_subs.len() {
                                                let _ = this.poll_option_subs.remove(idx);
                                            }
                                            cx.notify();
                                        }
                                    });
                                })
                                .child(icon(IconKind::Close, 13.0, pal.danger)),
                        )
                    }),
            );
        }

        if opt_count < 10 {
            let view_add = cx.entity().clone();
            opts_col = opts_col.child(action_btn(
                "cpoll-add-opt",
                t(lang, "+ Thêm phương án", "+ Add option"),
                false,
                false,
                pal,
                move |window, cx| {
                    view_add.update(cx, |this, cx| {
                        if this.poll_option_inputs.len() < 10 {
                            let n = this.poll_option_inputs.len() + 1;
                            let ph = format!("{} {n}", t(lang, "Phương án", "Option"));
                            let ent = cx.new(|cx| InputState::new(window, cx).placeholder(ph));
                            let sub =
                                cx.subscribe_in(&ent, window, |_this, _, ev: &InputEvent, _, cx| {
                                    if matches!(ev, InputEvent::Change) {
                                        cx.notify();
                                    }
                                });
                            let mut prev_non_empty = false;
                            let obs = cx.observe(&ent, move |_, inp, cx| {
                                let non_empty = !inp.read(cx).value().trim().is_empty();
                                if non_empty != prev_non_empty {
                                    prev_non_empty = non_empty;
                                    cx.notify();
                                }
                            });
                            this.poll_option_inputs.push(ent);
                            this.poll_option_subs.push(sub);
                            this.poll_option_subs.push(obs);
                            cx.notify();
                        }
                    });
                },
            ));
        }

        let toggle_row = |id: &'static str,
                          label: &'static str,
                          checked: bool,
                          on_toggle: Box<dyn Fn(&mut GlobalModalsView) + 'static>|
         -> AnyElement {
            let view_t = cx.entity().clone();
            div()
                .id(id)
                .px(px(8.0))
                .py(px(6.0))
                .rounded(px(8.0))
                .flex()
                .items_center()
                .gap(px(9.0))
                .cursor_pointer()
                .hover(move |s| s.bg(pal.surface2))
                .on_click(move |_, _, cx| {
                    view_t.update(cx, |this, cx| {
                        on_toggle(this);
                        cx.notify();
                    });
                })
                .child(render_check_box(checked, pal))
                .child(
                    div()
                        .text_size(px(12.5))
                        .text_color(pal.text)
                        .child(label),
                )
                .into_any_element()
        };

        let st_cl1 = self.store.clone();
        let st_cl2 = self.store.clone();
        let st_cl3 = self.store.clone();
        let st_create = self.store.clone();
        let allow_multi = self.poll_allow_multi;
        let allow_add = self.poll_allow_add;
        let is_anon = self.poll_anonymous || self.poll_hide_voters;

        let card = div()
            .w(px(460.0))
            .rounded(px(14.0))
            .bg(pal.glass)
            .border_1()
            .border_color(pal.border_strong)
            .shadow_lg()
            .overflow_hidden()
            .flex()
            .flex_col()
            .child(modal_header(
                t(lang, "Tạo bình chọn nhóm", "Create group poll"),
                pal,
                move |_, cx| {
                    st_cl1.update(cx, |s, cx| {
                        s.poll_modal_open = false;
                        s.poll_prefill = None;
                        cx.notify();
                    });
                },
            ))
            .child(
                div()
                    .id("cpoll-body-scroll")
                    .max_h(px(500.0))
                    .overflow_y_scroll()
                    .p(px(16.0))
                    .flex()
                    .flex_col()
                    .gap(px(10.0))
                    .child(
                        div()
                            .text_size(px(12.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(pal.text2)
                            .child(t(lang, "Chủ đề bình chọn", "Poll question")),
                    )
                    .child(Input::new(&self.poll_question_input))
                    .child(
                        div()
                            .text_size(px(12.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(pal.text2)
                            .child(t(lang, "Các phương án", "Options")),
                    )
                    .child(opts_col)
                    .child(div().w_full().h(px(1.0)).my(px(2.0)).bg(pal.border))
                    .child(toggle_row(
                        "cpoll-multi",
                        t(lang, "Cho phép chọn nhiều phương án", "Allow multiple choices"),
                        self.poll_allow_multi,
                        Box::new(|this| this.poll_allow_multi = !this.poll_allow_multi),
                    ))
                    .child(toggle_row(
                        "cpoll-allow-add",
                        t(
                            lang,
                            "Cho phép thành viên thêm phương án mới",
                            "Allow members to add options",
                        ),
                        self.poll_allow_add,
                        Box::new(|this| this.poll_allow_add = !this.poll_allow_add),
                    ))
                    .child(toggle_row(
                        "cpoll-hide-voters",
                        t(lang, "Ẩn người bình chọn", "Hide voters"),
                        self.poll_hide_voters,
                        Box::new(|this| this.poll_hide_voters = !this.poll_hide_voters),
                    ))
                    .child(toggle_row(
                        "cpoll-anon",
                        t(lang, "Bình chọn ẩn danh", "Anonymous voting"),
                        self.poll_anonymous,
                        Box::new(|this| this.poll_anonymous = !this.poll_anonymous),
                    ))
                    .child(
                        div()
                            .pt(px(10.0))
                            .border_t_1()
                            .border_color(pal.border)
                            .flex()
                            .items_center()
                            .justify_end()
                            .gap(px(8.0))
                            .child(action_btn(
                                "cpoll-cancel",
                                t(lang, "Huỷ", "Cancel"),
                                false,
                                false,
                                pal,
                                move |_, cx| {
                                    st_cl3.update(cx, |s, cx| {
                                        s.poll_modal_open = false;
                                        s.poll_prefill = None;
                                        cx.notify();
                                    });
                                },
                            ))
                            .child(if can_submit {
                                action_btn(
                                    "cpoll-submit",
                                    t(lang, "Tạo bình chọn", "Create poll"),
                                    true,
                                    false,
                                    pal,
                                    move |_, cx| {
                                        social_actions::poll_create_now(
                                            st_create.clone(),
                                            gid.clone(),
                                            q_val.clone(),
                                            opt_vals.clone(),
                                            allow_multi,
                                            allow_add,
                                            is_anon,
                                            cx,
                                        );
                                    },
                                )
                            } else {
                                div()
                                    .px(px(13.0))
                                    .py(px(7.0))
                                    .rounded(px(9.0))
                                    .bg(pal.surface2)
                                    .text_size(px(13.0))
                                    .text_color(pal.faint)
                                    .opacity(0.6)
                                    .child(t(lang, "Tạo bình chọn", "Create poll"))
                                    .into_any_element()
                            }),
                    ),
            );

        Some(modal_backdrop(
            "create-poll-backdrop",
            pal,
            move |_, cx| {
                st_cl2.update(cx, |s, cx| {
                    s.poll_modal_open = false;
                    s.poll_prefill = None;
                    cx.notify();
                });
            },
            card,
        ))
    }

    fn ensure_poll_events(
        &mut self,
        active_tid: &str,
        poll_id: i64,
        poll_rev: u64,
        cx: &mut Context<Self>,
    ) {
        if poll_id <= 0 || active_tid.is_empty() {
            return;
        }
        let key = (active_tid.to_string(), poll_id, poll_rev);
        if self.poll_events_key == key {
            return;
        }
        self.poll_events_key = key.clone();
        let tid_bg = active_tid.to_string();
        cx.spawn(async move |this, cx| {
            let events = crate::app::spawn_bg(async move {
                tokio::task::spawn_blocking(move || {
                    api::poll_events_for_thread(&tid_bg, poll_id, 6)
                })
                .await
                .unwrap_or_default()
            })
            .await
            .unwrap_or_default();
            let _ = this.update(cx, |view, cx| {
                if view.poll_events_key == key {
                    view.poll_events_cache = events;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    // -----------------------------------------------------------------------
    // 3. PollDetailModal
    // -----------------------------------------------------------------------
    fn render_poll_detail_modal(
        &mut self,
        state: api::PollModalState,
        lang: Lang,
        pal: Palette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (cur, active_tid, my_uid, poll_rev) = {
            let s = self.store.read(cx);
            let pid = state.poll.poll_id;
            let cur = if pid > 0 {
                s.poll_cache
                    .get(&pid)
                    .cloned()
                    .unwrap_or_else(|| state.poll.clone())
            } else {
                state.poll.clone()
            };
            (
                cur,
                s.active.clone().unwrap_or_default(),
                s.my_uid.clone(),
                s.poll_rev,
            )
        };

        if self.pd_poll_id != cur.poll_id {
            self.pd_poll_id = cur.poll_id;
            self.pd_selected = cur
                .options
                .iter()
                .filter(|o| o.voted)
                .map(|o| o.id)
                .collect();
            self.pd_vote_changed = false;
            self.pd_adding = false;
            self.pd_voter_view = None;
            self.poll_events_key = (String::new(), 0, 0);
            self.poll_events_cache.clear();
            self.pd_profile_fetch_key.clear();
        }
        self.ensure_poll_events(&active_tid, cur.poll_id, poll_rev, cx);

        let total = cur
            .total_votes
            .max(cur.options.iter().map(|o| o.votes).sum::<i64>());
        let mut all_voter_ids: Vec<String> = Vec::new();
        let mut voter_seen = HashSet::new();
        for o in &cur.options {
            for v in &o.voters {
                if voter_seen.insert(v.clone()) {
                    all_voter_ids.push(v.clone());
                }
            }
        }
        let voter_count = all_voter_ids.len() as i64;

        // Batch-resolve mọi voter & người trong nhật ký hoạt động còn thiếu tên hoặc avatar
        // ngay khi mở hộp thoại chi tiết bình chọn.
        {
            let mut missing_uids: Vec<String> = Vec::new();
            {
                let s = self.store.read(cx);
                for uid in &all_voter_ids {
                    let (n, av) = resolve_person_identity(s, uid, "", &self.pd_resolved_profiles);
                    if person_needs_profile_fetch(uid, &n, &av) {
                        missing_uids.push(uid.clone());
                    }
                }
                for ev in &self.poll_events_cache {
                    let (n, av) =
                        resolve_person_identity(s, &ev.uid, &ev.d_name, &self.pd_resolved_profiles);
                    if person_needs_profile_fetch(&ev.uid, &n, &av) {
                        missing_uids.push(ev.uid.clone());
                    }
                }
            }
            if !missing_uids.is_empty() {
                missing_uids.sort();
                missing_uids.dedup();
                let pkey = format!("{}:{}", cur.poll_id, missing_uids.join(","));
                if self.pd_profile_fetch_key != pkey {
                    self.pd_profile_fetch_key = pkey;
                    cx.spawn(async move |this, cx| {
                        let fetched = crate::app::spawn_bg(async move {
                            api::resolve_user_profiles_batch(missing_uids).await
                        })
                        .await
                        .unwrap_or_default();
                        if !fetched.is_empty() {
                            let _ = this.update(cx, |view, cx| {
                                let mut changed = false;
                                for (k, v) in fetched {
                                    if view.pd_resolved_profiles.get(&k) != Some(&v) {
                                        view.pd_resolved_profiles.insert(k, v);
                                        changed = true;
                                    }
                                }
                                if changed {
                                    cx.notify();
                                }
                            });
                        }
                    })
                    .detach();
                }
            }
        }

        let resolved_snap = self.pd_resolved_profiles.clone();
        let store_for_resolve = self.store.clone();
        let store_snap_resolve = move |uid: &str, hint: &str, cx: &App| -> (String, String) {
            resolve_person_identity(store_for_resolve.read(cx), uid, hint, &resolved_snap)
        };

        let st_cl1 = self.store.clone();
        let st_cl2 = self.store.clone();
        let st_cl3 = self.store.clone();
        let viewer = self.pd_voter_view;

        let title = if viewer.is_some() {
            t(lang, "Danh sách bình chọn", "Voters list")
        } else {
            t(lang, "Bình chọn", "Poll")
        };

        let mut body = div()
            .id("pd-body-scroll")
            .max_h(px(460.0))
            .overflow_y_scroll()
            .p(px(16.0))
            .flex()
            .flex_col()
            .gap(px(10.0));

        if let Some(vid) = viewer {
            let view_back = cx.entity().clone();
            let sub_title = if vid == 0 {
                t(lang, "Tất cả người bình chọn", "All voters").to_string()
            } else {
                cur.options
                    .iter()
                    .find(|o| o.id == vid)
                    .map(|o| o.content.clone())
                    .unwrap_or_default()
            };
            body = body.child(
                div()
                    .id("pd-voter-back")
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .cursor_pointer()
                    .on_click(move |_, _, cx| {
                        view_back.update(cx, |this, cx| {
                            this.pd_voter_view = None;
                            cx.notify();
                        });
                    })
                    .child(icon(IconKind::ChevronLeft, 15.0, pal.accent_fg))
                    .child(
                        div()
                            .text_size(px(13.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(pal.text)
                            .child(sub_title),
                    ),
            );

            let target_uids: Vec<String> = if vid == 0 {
                all_voter_ids.clone()
            } else {
                cur.options
                    .iter()
                    .find(|o| o.id == vid)
                    .map(|o| o.voters.clone())
                    .unwrap_or_default()
            };

            if target_uids.is_empty() {
                body = body.child(
                    div()
                        .py(px(18.0))
                        .text_center()
                        .text_size(px(12.5))
                        .text_color(pal.muted)
                        .child(t(lang, "Chưa có ai bình chọn", "No votes yet")),
                );
            } else {
                for (vi, vuid) in target_uids.iter().enumerate() {
                    let (mut vname, vav) = store_snap_resolve(vuid, "", cx);
                    if vuid == &my_uid {
                        let you = t(lang, "Bạn", "You");
                        if vname.is_empty() {
                            vname = you.to_string();
                        } else if !vname.contains(you) {
                            vname = format!("{vname} ({you})");
                        }
                    }
                    let choices: Vec<String> = if vid == 0 {
                        cur.options
                            .iter()
                            .filter(|o| o.voters.iter().any(|x| x == vuid))
                            .map(|o| o.content.clone())
                            .collect()
                    } else {
                        Vec::new()
                    };
                    let st_p = self.store.clone();
                    let u_c = vuid.clone();
                    let n_c = vname.clone();
                    let a_c = vav.clone();

                    body = body.child(
                        div()
                            .id(SharedString::from(format!("pd-vrow-{vi}")))
                            .px(px(9.0))
                            .py(px(7.0))
                            .rounded(px(9.0))
                            .bg(pal.surface2)
                            .flex()
                            .items_center()
                            .gap(px(9.0))
                            .cursor_pointer()
                            .hover(move |s| s.bg(pal.surface3))
                            .on_click(move |_, _, cx| {
                                if !u_c.is_empty() && u_c != "0" {
                                    social_actions::open_person_card(
                                        st_p.clone(),
                                        api::GroupMember {
                                            uid: u_c.clone(),
                                            name: n_c.clone(),
                                            avatar: a_c.clone(),
                                            ..Default::default()
                                        },
                                        cx,
                                    );
                                }
                            })
                            .child(render_avatar(
                                &self.store,
                                &vav,
                                &vname,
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
                                    .gap(px(2.0))
                                    .child(
                                        div()
                                            .text_size(px(13.0))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(pal.text)
                                            .truncate()
                                            .child(vname),
                                    )
                                    .when(!choices.is_empty(), |el| {
                                        el.child(
                                            div()
                                                .text_size(px(11.5))
                                                .text_color(pal.muted)
                                                .truncate()
                                                .child(choices.join(" · ")),
                                        )
                                    }),
                            ),
                    );
                }
            }
        } else {
            // Màn chính chi tiết bình chọn
            body = body.child(
                div()
                    .text_size(px(15.0))
                    .font_weight(FontWeight::BOLD)
                    .text_color(pal.text)
                    .child(cur.question.clone()),
            );
            if !state.creator.is_empty() {
                body = body.child(
                    div()
                        .text_size(px(11.5))
                        .text_color(pal.muted)
                        .child(format!(
                            "{} {}",
                            t(lang, "Tạo bởi", "Created by"),
                            state.creator
                        )),
                );
            }

            let mut meta_badges = div().flex().flex_wrap().items_center().gap(px(6.0));
            if cur.allow_multi {
                meta_badges = meta_badges.child(pill_badge(
                    t(lang, "Chọn nhiều phương án", "Multiple choice"),
                    pal.accent_soft,
                    pal.accent_fg,
                ));
            }
            if cur.is_anonymous {
                meta_badges = meta_badges.child(pill_badge(
                    t(lang, "Ẩn danh", "Anonymous"),
                    pal.surface3,
                    pal.text2,
                ));
            }
            if cur.closed {
                meta_badges = meta_badges.child(pill_badge(
                    t(lang, "Đã khoá", "Closed"),
                    hexa(0xf05d67, 0.16),
                    pal.danger,
                ));
            }
            body = body.child(meta_badges);

            let view_all_v = cx.entity().clone();
            let stats_txt = if lang.is_en() {
                format!("{voter_count} voters, {total} votes")
            } else {
                format!("{voter_count} người bình chọn, {total} lượt bình chọn")
            };
            body = body.child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .id("pd-stats-btn")
                            .flex()
                            .items_center()
                            .gap(px(4.0))
                            .text_size(px(12.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(pal.accent_fg)
                            .when(!cur.is_anonymous, |el| {
                                el.cursor_pointer().on_click(move |_, _, cx| {
                                    view_all_v.update(cx, |this, cx| {
                                        this.pd_voter_view = Some(0);
                                        cx.notify();
                                    });
                                })
                            })
                            .child(stats_txt)
                            .when(!cur.is_anonymous, |el| {
                                el.child(icon(IconKind::ChevronRight, 12.0, pal.accent_fg))
                            }),
                    )
                    .when(self.pd_vote_changed, |el| {
                        el.child(pill_badge(
                            t(lang, "Bạn đã đổi lựa chọn", "Vote changed"),
                            pal.accent_soft,
                            pal.accent_fg,
                        ))
                    }),
            );

            // Danh sách phương án với thanh fill %
            for (oi, opt) in cur.options.iter().enumerate() {
                let oid = opt.id;
                let pct = if total > 0 {
                    ((opt.votes as f32) / (total as f32)).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                let pct_i = (pct * 100.0).round() as i32;
                let is_sel = self.pd_selected.contains(&oid);
                let closed = cur.closed;
                let allow_multi = cur.allow_multi;
                let view_sel = cx.entity().clone();
                let view_voters = cx.entity().clone();

                let mut av_stack = div().flex().items_center().pl(px(6.0));
                if opt.votes > 0 && !cur.is_anonymous {
                    for (ai, vuid) in opt.voters.iter().take(3).enumerate() {
                        let (vn, va) = store_snap_resolve(vuid, "", cx);
                        av_stack = av_stack.child(
                            div()
                                .when(ai > 0, |el| el.ml(px(-6.0)))
                                .rounded_full()
                                .border_1()
                                .border_color(if is_sel {
                                    hexa(0x0b7cff, 0.45)
                                } else {
                                    pal.surface2
                                })
                                .child(render_avatar(
                                    &self.store,
                                    &va,
                                    &vn,
                                    19.0,
                                    false,
                                    pal,
                                    cx,
                                )),
                        );
                    }
                }

                body = body.child(
                    div()
                        .id(SharedString::from(format!("pd-opt-{oi}")))
                        .relative()
                        .w_full()
                        .min_h(px(40.0))
                        .rounded(px(10.0))
                        .bg(pal.surface2)
                        .border_1()
                        .border_color(if is_sel { pal.accent } else { pal.border })
                        .overflow_hidden()
                        .when(!closed, |el| {
                            el.cursor_pointer().on_click(move |_, _, cx| {
                                view_sel.update(cx, |this, cx| {
                                    if allow_multi {
                                        if !this.pd_selected.remove(&oid) {
                                            this.pd_selected.insert(oid);
                                        }
                                    } else if this.pd_selected.contains(&oid) {
                                        this.pd_selected.remove(&oid);
                                    } else {
                                        this.pd_selected.clear();
                                        this.pd_selected.insert(oid);
                                    }
                                    cx.notify();
                                });
                            })
                        })
                        .child(
                            div()
                                .absolute()
                                .top_0()
                                .left_0()
                                .bottom_0()
                                .w(relative(pct))
                                .bg(if is_sel {
                                    hexa(0x0b7cff, if pal.is_dark { 0.24 } else { 0.16 })
                                } else {
                                    hexa(0x0b7cff, if pal.is_dark { 0.10 } else { 0.08 })
                                }),
                        )
                        .child(
                            div()
                                .relative()
                                .w_full()
                                .px(px(10.0))
                                .py(px(8.0))
                                .flex()
                                .items_center()
                                .gap(px(9.0))
                                .child(render_radio_box(is_sel, allow_multi, pal))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w(px(0.0))
                                        .text_size(px(13.0))
                                        .font_weight(if is_sel {
                                            FontWeight::SEMIBOLD
                                        } else {
                                            FontWeight::NORMAL
                                        })
                                        .text_color(pal.text)
                                        .child(opt.content.clone()),
                                )
                                .when(opt.votes > 0 && !cur.is_anonymous, |el| {
                                    el.child(
                                        div()
                                            .id(SharedString::from(format!("pd-opt-v-{oi}")))
                                            .cursor_pointer()
                                            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                                cx.stop_propagation();
                                            })
                                            .on_click(move |_, _, cx| {
                                                cx.stop_propagation();
                                                view_voters.update(cx, |this, cx| {
                                                    this.pd_voter_view = Some(oid);
                                                    cx.notify();
                                                });
                                            })
                                            .child(av_stack),
                                    )
                                })
                                .child(
                                    div()
                                        .text_size(px(12.0))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(pal.text2)
                                        .child(format!("{} ({pct_i}%)", opt.votes)),
                                ),
                        ),
                );
            }

            // Thêm lựa chọn mới (Enter submit)
            if cur.allow_add && !cur.closed && cur.poll_id > 0 {
                if self.pd_adding {
                    let view_sub = cx.entity().clone();
                    let view_can = cx.entity().clone();
                    body = body.child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.0))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.0))
                                    .child(Input::new(&self.poll_add_opt_input)),
                            )
                            .child(action_btn(
                                "pd-add-ok",
                                t(lang, "Thêm", "Add"),
                                true,
                                false,
                                pal,
                                move |window, cx| {
                                    view_sub.update(cx, |this, cx| {
                                        this.submit_poll_add_option(window, cx);
                                    });
                                },
                            ))
                            .child(action_btn(
                                "pd-add-cancel",
                                t(lang, "Huỷ", "Cancel"),
                                false,
                                false,
                                pal,
                                move |_, cx| {
                                    view_can.update(cx, |this, cx| {
                                        this.pd_adding = false;
                                        cx.notify();
                                    });
                                },
                            )),
                    );
                } else {
                    let view_open_add = cx.entity().clone();
                    body = body.child(action_btn(
                        "pd-open-add-btn",
                        t(lang, "+ Thêm lựa chọn", "+ Add option"),
                        false,
                        false,
                        pal,
                        move |_, cx| {
                            view_open_add.update(cx, |this, cx| {
                                this.pd_adding = true;
                                cx.notify();
                            });
                        },
                    ));
                }
            }

            // Nhật ký hoạt động bình chọn gần đây (đọc từ cache tải nền, không chặn UI thread)
            if cur.poll_id > 0 && !active_tid.is_empty() && !self.poll_events_cache.is_empty() {
                let mut ev_box = div()
                    .pt(px(8.0))
                    .border_t_1()
                    .border_color(pal.border)
                    .flex()
                    .flex_col()
                    .gap(px(5.0))
                    .child(
                        div()
                            .text_size(px(11.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(pal.muted)
                            .child(t(lang, "Hoạt động gần đây", "Recent activity")),
                    );
                for ev in &self.poll_events_cache {
                    let (ev_name, ev_av) = store_snap_resolve(&ev.uid, &ev.d_name, cx);
                    let lbl = match ev.kind {
                        "create" => t(lang, "đã tạo bình chọn", "created the poll"),
                        "vote" => t(lang, "đã bình chọn", "voted"),
                        "change" => t(lang, "đã đổi lựa chọn", "changed vote"),
                        _ => t(lang, "đã thêm phương án", "added an option"),
                    };
                    ev_box = ev_box.child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(7.0))
                            .child(render_avatar(
                                &self.store,
                                &ev_av,
                                &ev_name,
                                20.0,
                                false,
                                pal,
                                cx,
                            ))
                            .child(
                                div()
                                    .flex_1()
                                    .text_size(px(11.5))
                                    .text_color(pal.text2)
                                    .truncate()
                                    .child(format!("{ev_name} {lbl}")),
                            )
                            .child(
                                div()
                                    .text_size(px(10.5))
                                    .text_color(pal.muted)
                                    .child(fmt_rel_time(ev.ts, lang)),
                            ),
                    );
                }
                body = body.child(ev_box);
            }
        }

        // Footer actions
        let mut foot = div()
            .px(px(16.0))
            .py(px(12.0))
            .border_t_1()
            .border_color(pal.border)
            .flex()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap(px(8.0));

        if viewer.is_none() {
            let st_copy = self.store.clone();
            let poll_copy = cur.clone();
            let mut left_acts = div().flex().items_center().gap(px(6.0)).child(action_btn(
                "pd-copy-btn",
                t(lang, "Tạo tương tự", "Duplicate"),
                false,
                false,
                pal,
                move |_, cx| {
                    st_copy.update(cx, |s, cx| {
                        s.poll_detail_modal = None;
                        cx.notify();
                    });
                    social_actions::poll_copy_new(st_copy.clone(), poll_copy.clone(), cx);
                },
            ));
            if !cur.closed && cur.poll_id > 0 {
                let st_lock = self.store.clone();
                let pid_l = cur.poll_id;
                left_acts = left_acts.child(action_btn(
                    "pd-lock-btn",
                    t(lang, "Khoá", "Close poll"),
                    false,
                    true,
                    pal,
                    move |_, cx| {
                        social_actions::poll_lock_now(st_lock.clone(), pid_l, cx);
                    },
                ));
            }

            let mut right_acts = div().flex().items_center().gap(px(6.0));
            if !cur.closed && cur.poll_id > 0 {
                let view_vote = cx.entity().clone();
                let pid_v = cur.poll_id;
                let prev_ids: HashSet<i64> = cur
                    .options
                    .iter()
                    .filter(|o| o.voted)
                    .map(|o| o.id)
                    .collect();
                let next_ids: Vec<i64> = {
                    let mut v: Vec<i64> = self.pd_selected.iter().copied().collect();
                    v.sort_unstable();
                    v
                };
                let changed = !prev_ids.is_empty() && prev_ids != self.pd_selected;
                right_acts = right_acts.child(action_btn(
                    "pd-vote-btn",
                    t(lang, "Bình chọn", "Vote"),
                    true,
                    false,
                    pal,
                    move |_, cx| {
                        view_vote.update(cx, |this, cx| {
                            if changed {
                                this.pd_vote_changed = true;
                            }
                            social_actions::poll_vote_now(
                                this.store.clone(),
                                pid_v,
                                next_ids.clone(),
                                cx,
                            );
                            cx.notify();
                        });
                    },
                ));
            }
            right_acts = right_acts.child(action_btn(
                "pd-close-btn",
                t(lang, "Đóng", "Close"),
                false,
                false,
                pal,
                move |_, cx| {
                    st_cl3.update(cx, |s, cx| {
                        s.poll_detail_modal = None;
                        s.poll_detail_edit = false;
                        cx.notify();
                    });
                },
            ));
            foot = foot.child(left_acts).child(right_acts);
        } else {
            foot = foot.child(div()).child(action_btn(
                "pd-vclose-btn",
                t(lang, "Đóng", "Close"),
                false,
                false,
                pal,
                move |_, cx| {
                    st_cl3.update(cx, |s, cx| {
                        s.poll_detail_modal = None;
                        s.poll_detail_edit = false;
                        cx.notify();
                    });
                },
            ));
        }

        let card = div()
            .w(px(460.0))
            .rounded(px(14.0))
            .bg(pal.glass)
            .border_1()
            .border_color(pal.border_strong)
            .shadow_lg()
            .overflow_hidden()
            .flex()
            .flex_col()
            .child(modal_header(title, pal, move |_, cx| {
                st_cl1.update(cx, |s, cx| {
                    s.poll_detail_modal = None;
                    s.poll_detail_edit = false;
                    cx.notify();
                });
            }))
            .child(body)
            .child(foot);

        modal_backdrop(
            "poll-detail-backdrop",
            pal,
            move |_, cx| {
                st_cl2.update(cx, |s, cx| {
                    s.poll_detail_modal = None;
                    s.poll_detail_edit = false;
                    cx.notify();
                });
            },
            card,
        )
    }

    // -----------------------------------------------------------------------
    // 4. HideConvModal + Visual 4-box PinPad
    // -----------------------------------------------------------------------
    fn render_hide_conv_modal(
        &mut self,
        tid: String,
        name: String,
        lang: Lang,
        pal: Palette,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if self.hide_last_tid != tid {
            self.hide_last_tid = tid.clone();
            self.hide_use_pin = true;
            self.hide_pin_err.clear();
            self.pin_input.update(cx, |inp, cx| {
                inp.set_value("", window, cx);
                inp.focus(window, cx);
            });
        }

        let pin_digits: String = self
            .pin_input
            .read(cx)
            .value()
            .chars()
            .filter(|c| c.is_ascii_digit())
            .take(4)
            .collect();
        let pin_len = pin_digits.len();
        let pin_ok = pin_len == 4;
        let err_msg = self.hide_pin_err.clone();
        let _ = self.hide_use_pin;

        let desc = if lang.is_en() {
            format!("Hide \"{name}\" from your chat list.")
        } else {
            format!("Ẩn hội thoại \"{name}\" khỏi danh sách tin nhắn.")
        };

        let view_focus = cx.entity().clone();
        let view_sub_pin = cx.entity().clone();
        let view_sub_nopin = cx.entity().clone();
        let st_cl1 = self.store.clone();
        let st_cl2 = self.store.clone();
        let st_cl3 = self.store.clone();

        // 4 ô PinPad trực quan chuẩn Zalo (`208×52`, gap `10px`, dot tròn + caret xanh)
        let mut pin_boxes = div()
            .id("hide-pinpad-boxes")
            .flex()
            .items_center()
            .justify_center()
            .gap(px(10.0))
            .py(px(4.0))
            .cursor_pointer()
            .on_click(move |_, window, cx| {
                view_focus.update(cx, |this, cx| {
                    this.pin_input.update(cx, |inp, cx| inp.focus(window, cx));
                });
            });

        for i in 0..4usize {
            let filled = i < pin_len;
            let active = i == pin_len;
            pin_boxes = pin_boxes.child(
                div()
                    .w(px(46.0))
                    .h(px(52.0))
                    .rounded(px(12.0))
                    .bg(if active {
                        pal.accent_soft
                    } else {
                        pal.surface2
                    })
                    .border_1()
                    .border_color(if !err_msg.is_empty() {
                        pal.danger
                    } else if active {
                        pal.accent2
                    } else if filled {
                        pal.accent
                    } else {
                        pal.border_strong
                    })
                    .flex()
                    .items_center()
                    .justify_center()
                    .when(filled, |el| {
                        el.child(div().size(px(11.0)).rounded_full().bg(pal.text))
                    })
                    .when(active, |el| {
                        el.child(div().w(px(2.0)).h(px(20.0)).rounded_full().bg(pal.accent2))
                    }),
            );
        }

        let card = div()
            .w(px(460.0))
            .rounded(px(14.0))
            .bg(pal.glass)
            .border_1()
            .border_color(pal.border_strong)
            .shadow_lg()
            .overflow_hidden()
            .flex()
            .flex_col()
            .child(modal_header(
                t(lang, "Ẩn hội thoại", "Hide conversation"),
                pal,
                move |_, cx| {
                    st_cl1.update(cx, |s, cx| {
                        s.hide_conv_for = None;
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
                    .child(div().text_size(px(13.0)).text_color(pal.muted).child(desc))
                    .child(
                        div()
                            .p(px(12.0))
                            .rounded(px(12.0))
                            .bg(pal.surface2)
                            .border_1()
                            .border_color(pal.border)
                            .flex()
                            .flex_col()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .text_size(px(12.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(pal.text)
                                    .text_center()
                                    .child(t(
                                        lang,
                                        "Đặt mã ẩn trò chuyện (tuỳ chọn)",
                                        "Set hidden chat PIN (optional)",
                                    )),
                            )
                            // Nhập trực tiếp vào 4 ô PIN (emil-design-eng: phủ Input trong suốt lên 4 ô,
                            // bỏ hẳn ô text phụ dư thừa phía dưới).
                            .child(
                                div()
                                    .relative()
                                    .w(px(214.0))
                                    .mx_auto()
                                    .child(pin_boxes)
                                    .child(
                                        div()
                                            .absolute()
                                            .inset_0()
                                            .opacity(0.0)
                                            .cursor_text()
                                            .child(
                                                Input::new(&self.pin_input)
                                                    .appearance(false)
                                                    .bordered(false)
                                                    .focus_bordered(false),
                                            ),
                                    ),
                            )
                            .when(!err_msg.is_empty(), |el2| {
                                el2.child(
                                    div()
                                        .text_size(px(12.0))
                                        .text_color(pal.danger)
                                        .text_center()
                                        .child(err_msg),
                                )
                            })
                            .child(
                                div()
                                    .text_size(px(11.5))
                                    .text_color(pal.muted)
                                    .text_center()
                                    .child(t(
                                        lang,
                                        "Mã 4 chữ số dùng cho MỌI thiết bị: hội thoại ẩn tìm lại bằng ô Tìm kiếm nhanh và phải nhập mã để mở. Bỏ trống: hội thoại ẩn sẽ không hiện ở tìm kiếm.",
                                        "4-digit PIN applies across ALL devices: search by PIN in Quick Search to find and unlock hidden chats. Leave empty to hide from search.",
                                    )),
                            ),
                    )
                    .child(
                        div()
                            .pt(px(10.0))
                            .border_t_1()
                            .border_color(pal.border)
                            .flex()
                            .items_center()
                            .justify_end()
                            .gap(px(8.0))
                            .child(action_btn(
                                "hide-cancel",
                                t(lang, "Huỷ", "Cancel"),
                                false,
                                false,
                                pal,
                                move |_, cx| {
                                    st_cl3.update(cx, |s, cx| {
                                        s.hide_conv_for = None;
                                        cx.notify();
                                    });
                                },
                            ))
                            .child(if pin_ok {
                                action_btn(
                                    "hide-confirm-pin",
                                    t(lang, "Ẩn với mã", "Hide with PIN"),
                                    true,
                                    false,
                                    pal,
                                    move |window, cx| {
                                        view_sub_pin.update(cx, |this, cx| {
                                            this.submit_hide_conv(true, window, cx);
                                        });
                                    },
                                )
                            } else {
                                div()
                                    .px(px(13.0))
                                    .py(px(7.0))
                                    .rounded(px(9.0))
                                    .bg(pal.surface2)
                                    .border_1()
                                    .border_color(pal.border)
                                    .text_size(px(13.0))
                                    .text_color(pal.faint)
                                    .opacity(0.6)
                                    .child(t(lang, "Ẩn với mã", "Hide with PIN"))
                                    .into_any_element()
                            })
                            .child(action_btn(
                                "hide-confirm-nopin",
                                t(lang, "Ẩn", "Hide"),
                                true,
                                true,
                                pal,
                                move |window, cx| {
                                    view_sub_nopin.update(cx, |this, cx| {
                                        this.submit_hide_conv(false, window, cx);
                                    });
                                },
                            )),
                    ),
            );

        modal_backdrop(
            "hide-conv-backdrop",
            pal,
            move |_, cx| {
                st_cl2.update(cx, |s, cx| {
                    s.hide_conv_for = None;
                    cx.notify();
                });
            },
            card,
        )
    }

    // -----------------------------------------------------------------------
    // 5. ConfirmThreadModal (Delete / Leave / Disperse)
    // -----------------------------------------------------------------------
    fn render_confirm_thread_modal(
        &self,
        tid: String,
        act: String,
        name: String,
        lang: Lang,
        pal: Palette,
    ) -> AnyElement {
        let is_leave = act == "leave";
        let is_disperse = act == "disperse";
        let title = if is_disperse {
            t(lang, "Giải tán nhóm", "Disband group")
        } else if is_leave {
            t(lang, "Rời khỏi nhóm", "Leave group")
        } else {
            t(lang, "Xoá hội thoại", "Delete conversation")
        };
        let desc = if is_disperse {
            if lang.is_en() {
                format!("Are you sure you want to disband \"{name}\"? All members will be removed.")
            } else {
                format!("Bạn có chắc muốn giải tán nhóm \"{name}\"? Toàn bộ thành viên sẽ bị mời ra khỏi nhóm.")
            }
        } else if is_leave {
            if lang.is_en() {
                format!("Are you sure you want to leave \"{name}\"?")
            } else {
                format!("Bạn có chắc muốn rời khỏi nhóm \"{name}\"?")
            }
        } else if lang.is_en() {
            format!("All chat history with \"{name}\" on this device will be deleted.")
        } else {
            format!("Toàn bộ lịch sử trò chuyện với \"{name}\" trên thiết bị này sẽ bị xoá.")
        };
        let confirm_lbl = if is_disperse {
            t(lang, "Giải tán nhóm", "Disband group")
        } else if is_leave {
            t(lang, "Rời nhóm", "Leave group")
        } else {
            t(lang, "Xoá hội thoại", "Delete conversation")
        };

        let st1 = self.store.clone();
        let st2 = self.store.clone();
        let st3 = self.store.clone();
        let st_ok = self.store.clone();

        let card = div()
            .w(px(460.0))
            .rounded(px(14.0))
            .bg(pal.glass)
            .border_1()
            .border_color(pal.border_strong)
            .shadow_lg()
            .overflow_hidden()
            .flex()
            .flex_col()
            .child(modal_header(title, pal, move |_, cx| {
                st1.update(cx, |s, cx| {
                    s.confirm_thread_act = None;
                    cx.notify();
                });
            }))
            .child(
                div()
                    .p(px(16.0))
                    .flex()
                    .flex_col()
                    .gap(px(14.0))
                    .child(div().text_size(px(13.0)).text_color(pal.text2).child(desc))
                    .child(
                        div()
                            .pt(px(10.0))
                            .border_t_1()
                            .border_color(pal.border)
                            .flex()
                            .items_center()
                            .justify_end()
                            .gap(px(8.0))
                            .child(action_btn(
                                "confirm-th-cancel",
                                t(lang, "Huỷ", "Cancel"),
                                false,
                                false,
                                pal,
                                move |_, cx| {
                                    st3.update(cx, |s, cx| {
                                        s.confirm_thread_act = None;
                                        cx.notify();
                                    });
                                },
                            ))
                            .child(action_btn(
                                "confirm-th-ok",
                                confirm_lbl,
                                true,
                                true,
                                pal,
                                move |_, cx| {
                                    st_ok.update(cx, |s, cx| {
                                        s.confirm_thread_act = None;
                                        cx.notify();
                                    });
                                    if is_disperse {
                                        social_actions::group_disperse_now(
                                            st_ok.clone(),
                                            tid.clone(),
                                            name.clone(),
                                            cx,
                                        );
                                    } else if is_leave {
                                        social_actions::group_leave_now(
                                            st_ok.clone(),
                                            tid.clone(),
                                            name.clone(),
                                            cx,
                                        );
                                    } else {
                                        social_actions::delete_thread_now(
                                            st_ok.clone(),
                                            tid.clone(),
                                            cx,
                                        );
                                    }
                                },
                            )),
                    ),
            );

        modal_backdrop(
            "confirm-thread-backdrop",
            pal,
            move |_, cx| {
                st2.update(cx, |s, cx| {
                    s.confirm_thread_act = None;
                    cx.notify();
                });
            },
            card,
        )
    }

    // -----------------------------------------------------------------------
    // 6. AddToGroupModal
    // -----------------------------------------------------------------------
    fn render_add_to_group_modal(
        &mut self,
        uid: String,
        lang: Lang,
        pal: Palette,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if self.atg_last_uid != uid {
            self.atg_last_uid = uid.clone();
            self.atg_search_query.clear();
            let inp = self.atg_search_input.clone();
            cx.defer_in(window, move |_, window, cx| {
                inp.update(cx, |st, cx| st.set_value("", window, cx));
            });
        }
        let q_fold = crate::ui::sidebar::fold_vi_search(self.atg_search_query.trim());
        let (groups, user_name, has_any_group) = {
            let s = self.store.read(cx);
            let all_groups: Vec<api::Thread> =
                s.threads.iter().filter(|t| t.group).cloned().collect();
            let has_any = !all_groups.is_empty();
            let groups: Vec<api::Thread> = all_groups
                .into_iter()
                .filter(|g| {
                    q_fold.is_empty()
                        || crate::ui::sidebar::fold_vi_search(&g.name).contains(&q_fold)
                })
                .collect();
            let nm = s
                .threads
                .iter()
                .find(|t| t.id == uid)
                .map(|t| t.name.clone())
                .unwrap_or_else(|| uid.clone());
            (groups, nm, has_any)
        };
        let title = if lang.is_en() {
            format!("Add {user_name} to a group")
        } else {
            format!("Thêm {user_name} vào nhóm")
        };

        let mut list = div()
            .id("atg-list-scroll")
            .h(px(300.0))
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap(px(5.0));

        if groups.is_empty() {
            let empty_txt = if !has_any_group {
                t(
                    lang,
                    "Bạn chưa có nhóm chat nào. Hãy tạo nhóm mới.",
                    "You don't have any group chats yet. Create a new one.",
                )
            } else {
                t(lang, "Không tìm thấy nhóm phù hợp", "No matching groups")
            };
            list = list.child(
                div()
                    .py(px(28.0))
                    .text_center()
                    .text_size(px(12.5))
                    .text_color(pal.muted)
                    .child(empty_txt),
            );
        } else {
            for (gi, g) in groups.iter().enumerate() {
                let st_a = self.store.clone();
                let uid_c = uid.clone();
                let gid_c = g.id.clone();
                let gnm_c = g.name.clone();
                list = list.child(
                    div()
                        .id(SharedString::from(format!("atg-row-{gi}")))
                        .w_full()
                        .px(px(9.0))
                        .py(px(7.0))
                        .rounded(px(9.0))
                        .bg(pal.surface2)
                        .border_1()
                        .border_color(pal.border)
                        .flex()
                        .items_center()
                        .gap(px(9.0))
                        .cursor_pointer()
                        .hover(move |s| s.bg(pal.surface3))
                        .on_click(move |_, _, cx| {
                            st_a.update(cx, |s, cx| {
                                s.add_to_group_for = None;
                                cx.notify();
                            });
                            social_actions::add_user_to_group_now(
                                st_a.clone(),
                                uid_c.clone(),
                                gid_c.clone(),
                                gnm_c.clone(),
                                cx,
                            );
                        })
                        .child(render_avatar(
                            &self.store,
                            &g.avatar,
                            &g.name,
                            34.0,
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
                                        .text_size(px(13.0))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(pal.text)
                                        .truncate()
                                        .child(g.name.clone()),
                                )
                                .when(g.member > 0, |el| {
                                    el.child(
                                        div()
                                            .text_size(px(11.0))
                                            .text_color(pal.muted)
                                            .child(format!(
                                                "{} {}",
                                                g.member,
                                                t(lang, "thành viên", "members")
                                            )),
                                    )
                                }),
                        ),
                );
            }
        }

        let st1 = self.store.clone();
        let st2 = self.store.clone();
        let st_new = self.store.clone();
        let card = div()
            .w(px(460.0))
            .rounded(px(14.0))
            .bg(pal.glass)
            .border_1()
            .border_color(pal.border_strong)
            .shadow_lg()
            .overflow_hidden()
            .flex()
            .flex_col()
            .child(modal_header(title, pal, move |_, cx| {
                st1.update(cx, |s, cx| {
                    s.add_to_group_for = None;
                    cx.notify();
                });
            }))
            .child(
                div()
                    .p(px(16.0))
                    .flex()
                    .flex_col()
                    .gap(px(10.0))
                    .child(Input::new(&self.atg_search_input).cleanable(true))
                    .child(list)
                    .child(
                        div()
                            .pt(px(10.0))
                            .border_t_1()
                            .border_color(pal.border)
                            .flex()
                            .justify_end()
                            .child(action_btn(
                                "atg-create-new",
                                t(lang, "Tạo nhóm mới", "Create new group"),
                                false,
                                false,
                                pal,
                                move |_, cx| {
                                    if st_new.read(cx).friends.is_empty() {
                                        social_actions::load_contacts_now(st_new.clone(), cx);
                                    }
                                    st_new.update(cx, |s, cx| {
                                        s.add_to_group_for = None;
                                        s.create_group_open = true;
                                        cx.notify();
                                    });
                                },
                            )),
                    ),
            );

        modal_backdrop(
            "add-to-group-backdrop",
            pal,
            move |_, cx| {
                st2.update(cx, |s, cx| {
                    s.add_to_group_for = None;
                    cx.notify();
                });
            },
            card,
        )
    }

    fn render_create_reminder_modal(
        &mut self,
        lang: Lang,
        pal: Palette,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if !self.rem_create_was_open {
            self.rem_create_was_open = true;
            self.rem_create_delay_mins = 60;
            let inp = self.rem_create_input.clone();
            cx.defer_in(window, move |_, window, cx| {
                inp.update(cx, |st, cx| st.set_value("", window, cx));
            });
        }

        let content_val = self.rem_create_input.read(cx).value().trim().to_string();
        let can_submit = !content_val.is_empty();
        let due_preview = fmt_time(now_ms() + self.rem_create_delay_mins * 60_000);
        let thread_name = self
            .store
            .read(cx)
            .active_thread()
            .map(|t| t.name.clone())
            .unwrap_or_default();

        let mut presets = div().flex().flex_wrap().gap(px(6.0));
        for (vi_l, en_l, mins) in [
            ("+15 phút", "+15 min", 15i64),
            ("+30 phút", "+30 min", 30),
            ("+1 giờ", "+1 hour", 60),
            ("+3 giờ", "+3 hours", 180),
            ("Ngày mai (+24h)", "Tomorrow (+24h)", 1440),
        ] {
            let on = self.rem_create_delay_mins == mins;
            let view_p = cx.entity().clone();
            presets = presets.child(
                div()
                    .id(SharedString::from(format!("crm-preset-{mins}")))
                    .px(px(10.0))
                    .py(px(5.0))
                    .rounded_full()
                    .bg(if on { pal.accent_soft } else { pal.surface2 })
                    .border_1()
                    .border_color(if on { pal.accent } else { pal.border })
                    .text_size(px(12.0))
                    .font_weight(if on {
                        FontWeight::SEMIBOLD
                    } else {
                        FontWeight::MEDIUM
                    })
                    .text_color(if on { pal.accent_fg } else { pal.text2 })
                    .cursor_pointer()
                    .hover(move |s| s.bg(if on { pal.accent_soft } else { pal.surface3 }))
                    .on_click(move |_, _, cx| {
                        view_p.update(cx, |this, cx| {
                            this.rem_create_delay_mins = mins;
                            cx.notify();
                        });
                    })
                    .child(t(lang, vi_l, en_l)),
            );
        }

        let st_c1 = self.store.clone();
        let st_c2 = self.store.clone();
        let st_c3 = self.store.clone();
        let view_sub = cx.entity().clone();

        let card = div()
            .w(px(460.0))
            .rounded(px(14.0))
            .bg(pal.glass)
            .border_1()
            .border_color(pal.border_strong)
            .shadow_lg()
            .overflow_hidden()
            .flex()
            .flex_col()
            .child(modal_header(
                t(lang, "Tạo nhắc hẹn mới", "Create new reminder"),
                pal,
                move |_, cx| {
                    st_c1.update(cx, |s, cx| {
                        s.reminder_modal_open = false;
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
                    .when(!thread_name.is_empty(), |el| {
                        el.child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(6.0))
                                .text_size(px(12.0))
                                .text_color(pal.muted)
                                .child(icon(IconKind::Clock, 13.0, pal.amber))
                                .child(format!(
                                    "{}: {thread_name}",
                                    t(lang, "Hội thoại", "Conversation")
                                )),
                        )
                    })
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(6.0))
                            .child(
                                div()
                                    .text_size(px(12.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(pal.text2)
                                    .child(t(lang, "Nội dung nhắc hẹn", "Reminder content")),
                            )
                            .child(Input::new(&self.rem_create_input).cleanable(true)),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(6.0))
                            .child(
                                div()
                                    .text_size(px(12.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(pal.text2)
                                    .child(t(lang, "Thời gian nhắc", "Remind after")),
                            )
                            .child(presets)
                            .child(
                                div()
                                    .px(px(10.0))
                                    .py(px(7.0))
                                    .rounded(px(8.0))
                                    .bg(pal.surface2)
                                    .border_1()
                                    .border_color(pal.border)
                                    .flex()
                                    .items_center()
                                    .gap(px(6.0))
                                    .text_size(px(12.0))
                                    .text_color(pal.text2)
                                    .child(icon(IconKind::Bell, 13.0, pal.accent_fg))
                                    .child(format!(
                                        "{}: {due_preview}",
                                        t(lang, "Sẽ nhắc lúc", "Scheduled for")
                                    )),
                            ),
                    )
                    .child(
                        div()
                            .pt(px(10.0))
                            .border_t_1()
                            .border_color(pal.border)
                            .flex()
                            .items_center()
                            .justify_end()
                            .gap(px(8.0))
                            .child(action_btn(
                                "crm-cancel",
                                t(lang, "Huỷ", "Cancel"),
                                false,
                                false,
                                pal,
                                move |_, cx| {
                                    st_c2.update(cx, |s, cx| {
                                        s.reminder_modal_open = false;
                                        cx.notify();
                                    });
                                },
                            ))
                            .child(if can_submit {
                                action_btn(
                                    "crm-submit",
                                    t(lang, "Tạo nhắc hẹn", "Create reminder"),
                                    true,
                                    false,
                                    pal,
                                    move |window, cx| {
                                        view_sub.update(cx, |this, cx| {
                                            this.submit_create_reminder(window, cx);
                                        });
                                    },
                                )
                            } else {
                                div()
                                    .px(px(13.0))
                                    .py(px(7.0))
                                    .rounded(px(9.0))
                                    .bg(pal.surface2)
                                    .text_size(px(13.0))
                                    .text_color(pal.faint)
                                    .opacity(0.6)
                                    .child(t(lang, "Tạo nhắc hẹn", "Create reminder"))
                                    .into_any_element()
                            }),
                    ),
            );

        modal_backdrop(
            "create-reminder-backdrop",
            pal,
            move |_, cx| {
                st_c3.update(cx, |s, cx| {
                    s.reminder_modal_open = false;
                    cx.notify();
                });
            },
            card,
        )
    }

    fn render_create_todo_modal(
        &mut self,
        lang: Lang,
        pal: Palette,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if !self.todo_create_was_open {
            self.todo_create_was_open = true;
            let inp = self.todo_create_input.clone();
            cx.defer_in(window, move |_, window, cx| {
                inp.update(cx, |st, cx| st.set_value("", window, cx));
            });
        }

        let content_val = self.todo_create_input.read(cx).value().trim().to_string();
        let can_submit = !content_val.is_empty();
        let thread_name = self
            .store
            .read(cx)
            .active_thread()
            .map(|t| t.name.clone())
            .unwrap_or_default();

        let st_c1 = self.store.clone();
        let st_c2 = self.store.clone();
        let st_c3 = self.store.clone();
        let view_sub = cx.entity().clone();

        let card = div()
            .w(px(460.0))
            .rounded(px(14.0))
            .bg(pal.glass)
            .border_1()
            .border_color(pal.border_strong)
            .shadow_lg()
            .overflow_hidden()
            .flex()
            .flex_col()
            .child(modal_header(
                t(lang, "Giao việc mới (To-Do)", "Create new task (To-Do)"),
                pal,
                move |_, cx| {
                    st_c1.update(cx, |s, cx| {
                        s.todo_modal_open = false;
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
                    .when(!thread_name.is_empty(), |el| {
                        el.child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(6.0))
                                .text_size(px(12.0))
                                .text_color(pal.muted)
                                .child(icon(IconKind::CheckSquare, 13.0, pal.accent_fg))
                                .child(format!(
                                    "{}: {thread_name}",
                                    t(lang, "Gắn với hội thoại", "Linked conversation")
                                )),
                        )
                    })
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(6.0))
                            .child(
                                div()
                                    .text_size(px(12.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(pal.text2)
                                    .child(t(lang, "Nội dung công việc", "Task description")),
                            )
                            .child(Input::new(&self.todo_create_input).cleanable(true)),
                    )
                    .child(
                        div()
                            .pt(px(10.0))
                            .border_t_1()
                            .border_color(pal.border)
                            .flex()
                            .items_center()
                            .justify_end()
                            .gap(px(8.0))
                            .child(action_btn(
                                "ctd-cancel",
                                t(lang, "Huỷ", "Cancel"),
                                false,
                                false,
                                pal,
                                move |_, cx| {
                                    st_c2.update(cx, |s, cx| {
                                        s.todo_modal_open = false;
                                        cx.notify();
                                    });
                                },
                            ))
                            .child(if can_submit {
                                action_btn(
                                    "ctd-submit",
                                    t(lang, "Tạo việc", "Create task"),
                                    true,
                                    false,
                                    pal,
                                    move |window, cx| {
                                        view_sub.update(cx, |this, cx| {
                                            this.submit_create_todo(window, cx);
                                        });
                                    },
                                )
                            } else {
                                div()
                                    .px(px(13.0))
                                    .py(px(7.0))
                                    .rounded(px(9.0))
                                    .bg(pal.surface2)
                                    .text_size(px(13.0))
                                    .text_color(pal.faint)
                                    .opacity(0.6)
                                    .child(t(lang, "Tạo việc", "Create task"))
                                    .into_any_element()
                            }),
                    ),
            );

        modal_backdrop(
            "create-todo-backdrop",
            pal,
            move |_, cx| {
                st_c3.update(cx, |s, cx| {
                    s.todo_modal_open = false;
                    cx.notify();
                });
            },
            card,
        )
    }

    // -----------------------------------------------------------------------
    // 7. ReminderDetailModal
    // -----------------------------------------------------------------------
    fn render_reminder_detail_modal(
        &mut self,
        rem: ReminderDetailState,
        lang: Lang,
        pal: Palette,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let key = format!("{}:{}", rem.id, rem.title);
        if self.rem_last_id != key {
            self.rem_last_id = key;
            self.rem_editing = false;
            self.rem_delay_mins = 60;
            self.rem_edit_input
                .update(cx, |inp, cx| inp.set_value(rem.title.clone(), window, cx));
        }

        let ts_ms = if rem.due_ts > 0 { rem.due_ts } else { now_ms() };
        let secs = ts_ms / 1000 + 7 * 3600;
        let days = secs.div_euclid(86_400);
        let dow = (days + 4).rem_euclid(7);
        let dow_lbl = match dow {
            0 => t(lang, "CHỦ NHẬT", "SUNDAY"),
            1 => t(lang, "THỨ HAI", "MONDAY"),
            2 => t(lang, "THỨ BA", "TUESDAY"),
            3 => t(lang, "THỨ TƯ", "WEDNESDAY"),
            4 => t(lang, "THỨ NĂM", "THURSDAY"),
            5 => t(lang, "THỨ SÁU", "FRIDAY"),
            _ => t(lang, "THỨ BẢY", "SATURDAY"),
        };
        let (_, month, day) = civil_from_days(days);
        let day_str = format!("{day:02}");
        let month_str = if lang.is_en() {
            match month {
                1 => "JAN",
                2 => "FEB",
                3 => "MAR",
                4 => "APR",
                5 => "MAY",
                6 => "JUN",
                7 => "JUL",
                8 => "AUG",
                9 => "SEP",
                10 => "OCT",
                11 => "NOV",
                _ => "DEC",
            }
            .to_string()
        } else {
            format!("THÁNG {month}")
        };

        let created_lbl = if rem.created_ts > 0 {
            format!(
                "{} {} · {}",
                t(lang, "Tạo bởi", "Created by"),
                rem.creator,
                fmt_time(rem.created_ts)
            )
        } else {
            format!("{} {}", t(lang, "Tạo bởi", "Created by"), rem.creator)
        };

        let is_editing = self.rem_editing;
        let st1 = self.store.clone();
        let st2 = self.store.clone();
        let st_close = self.store.clone();
        let st_del = self.store.clone();
        let rid_del = rem.id.clone();

        let cal_card = div()
            .w(px(82.0))
            .rounded(px(12.0))
            .overflow_hidden()
            .bg(pal.surface2)
            .border_1()
            .border_color(pal.border_strong)
            .flex()
            .flex_col()
            .items_center()
            .flex_shrink_0()
            .child(
                div()
                    .w_full()
                    .py(px(5.0))
                    .bg(pal.accent)
                    .text_size(px(9.5))
                    .font_weight(FontWeight::BOLD)
                    .text_color(pal.accent_ink)
                    .text_center()
                    .child(dow_lbl),
            )
            .child(
                div()
                    .pt(px(6.0))
                    .text_size(px(28.0))
                    .font_weight(FontWeight::BOLD)
                    .text_color(pal.text)
                    .child(day_str),
            )
            .child(
                div()
                    .pb(px(8.0))
                    .text_size(px(10.5))
                    .font_weight(FontWeight::BOLD)
                    .text_color(pal.muted)
                    .child(month_str),
            );

        let info_col: AnyElement = if is_editing {
            let mut chips = div().flex().flex_wrap().gap(px(5.0));
            for (vi_l, en_l, mins) in [
                ("+15p", "+15m", 15i64),
                ("+1 giờ", "+1h", 60),
                ("+3 giờ", "+3h", 180),
                ("Ngày mai", "Tomorrow", 1440),
            ] {
                let on = self.rem_delay_mins == mins;
                let view_m = cx.entity().clone();
                chips = chips.child(
                    div()
                        .id(SharedString::from(format!("rem-ed-m-{mins}")))
                        .px(px(8.0))
                        .py(px(3.0))
                        .rounded_full()
                        .bg(if on { pal.accent_soft } else { pal.surface2 })
                        .border_1()
                        .border_color(if on { pal.accent } else { pal.border })
                        .text_size(px(11.0))
                        .text_color(if on { pal.accent_fg } else { pal.text2 })
                        .cursor_pointer()
                        .on_click(move |_, _, cx| {
                            view_m.update(cx, |this, cx| {
                                this.rem_delay_mins = mins;
                                cx.notify();
                            });
                        })
                        .child(t(lang, vi_l, en_l)),
                );
            }
            div()
                .flex_1()
                .min_w(px(0.0))
                .flex()
                .flex_col()
                .gap(px(8.0))
                .child(Input::new(&self.rem_edit_input))
                .child(chips)
                .into_any_element()
        } else {
            div()
                .flex_1()
                .min_w(px(0.0))
                .flex()
                .flex_col()
                .gap(px(5.0))
                .child(
                    div()
                        .text_size(px(14.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(pal.text)
                        .child(rem.title.clone()),
                )
                .child(
                    div()
                        .text_size(px(11.5))
                        .text_color(pal.muted)
                        .child(created_lbl),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .text_size(px(12.5))
                        .text_color(pal.text2)
                        .child(icon(IconKind::Clock, 13.0, pal.amber))
                        .child(rem.due_text.clone()),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .text_size(px(12.0))
                        .text_color(pal.muted)
                        .child(icon(IconKind::Refresh, 13.0, pal.muted))
                        .child(rem.repeat_label.clone()),
                )
                .into_any_element()
        };

        let view_edit = cx.entity().clone();
        let view_save = cx.entity().clone();
        let view_cancel_ed = cx.entity().clone();

        let card = div()
            .w(px(460.0))
            .rounded(px(14.0))
            .bg(pal.glass)
            .border_1()
            .border_color(pal.border_strong)
            .shadow_lg()
            .overflow_hidden()
            .flex()
            .flex_col()
            .child(modal_header(
                t(lang, "Chi tiết nhắc hẹn", "Reminder details"),
                pal,
                move |_, cx| {
                    st1.update(cx, |s, cx| {
                        s.reminder_detail = None;
                        cx.notify();
                    });
                },
            ))
            .child(
                div()
                    .p(px(16.0))
                    .flex()
                    .flex_col()
                    .gap(px(14.0))
                    .child(
                        div()
                            .flex()
                            .items_start()
                            .gap(px(14.0))
                            .child(cal_card)
                            .child(info_col),
                    )
                    .child(
                        div()
                            .pt(px(8.0))
                            .border_t_1()
                            .border_color(pal.border)
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(if !rid_del.is_empty() {
                                action_btn(
                                    "rem-del-btn",
                                    t(lang, "Xoá nhắc hẹn", "Delete"),
                                    false,
                                    true,
                                    pal,
                                    move |_, cx| {
                                        social_actions::reminder_remove_now(
                                            st_del.clone(),
                                            rid_del.clone(),
                                            cx,
                                        );
                                        st_del.update(cx, |s, cx| {
                                            s.reminder_detail = None;
                                            cx.notify();
                                        });
                                    },
                                )
                            } else {
                                div().into_any_element()
                            })
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(8.0))
                                    .child(action_btn(
                                        "rem-cancel-btn",
                                        if is_editing {
                                            t(lang, "Huỷ", "Cancel")
                                        } else {
                                            t(lang, "Đóng", "Close")
                                        },
                                        false,
                                        false,
                                        pal,
                                        move |_, cx| {
                                            if is_editing {
                                                view_cancel_ed.update(cx, |this, cx| {
                                                    this.rem_editing = false;
                                                    cx.notify();
                                                });
                                            } else {
                                                st_close.update(cx, |s, cx| {
                                                    s.reminder_detail = None;
                                                    cx.notify();
                                                });
                                            }
                                        },
                                    ))
                                    .child(if is_editing {
                                        action_btn(
                                            "rem-save-btn",
                                            t(lang, "Lưu", "Save"),
                                            true,
                                            false,
                                            pal,
                                            move |_, cx| {
                                                view_save.update(cx, |this, cx| {
                                                    let txt = this
                                                        .rem_edit_input
                                                        .read(cx)
                                                        .value()
                                                        .trim()
                                                        .to_string();
                                                    if !txt.is_empty() {
                                                        let mins = this.rem_delay_mins;
                                                        this.store.update(cx, |s, _| {
                                                            s.reminder_title = txt;
                                                            s.reminder_delay_mins = mins;
                                                        });
                                                        social_actions::reminder_now(
                                                            this.store.clone(),
                                                            cx,
                                                        );
                                                        this.store.update(cx, |s, cx| {
                                                            s.reminder_detail = None;
                                                            cx.notify();
                                                        });
                                                    }
                                                });
                                            },
                                        )
                                    } else {
                                        action_btn(
                                            "rem-edit-btn",
                                            t(lang, "Chỉnh sửa", "Edit"),
                                            true,
                                            false,
                                            pal,
                                            move |_, cx| {
                                                view_edit.update(cx, |this, cx| {
                                                    this.rem_editing = true;
                                                    cx.notify();
                                                });
                                            },
                                        )
                                    }),
                            ),
                    ),
            );

        modal_backdrop(
            "rem-detail-backdrop",
            pal,
            move |_, cx| {
                st2.update(cx, |s, cx| {
                    s.reminder_detail = None;
                    cx.notify();
                });
            },
            card,
        )
    }

    // -----------------------------------------------------------------------
    // 8. StickerPackPreviewModal
    // -----------------------------------------------------------------------
    fn render_sticker_pack_preview_modal(
        &self,
        cat: i64,
        lang: Lang,
        pal: Palette,
        cx: &mut App,
    ) -> AnyElement {
        let (pack_name, is_saved, is_owned, hits, loading, total) = {
            let s = self.store.read(cx);
            let pack = s
                .sticker_preview_detail
                .clone()
                .or_else(|| s.saved_packs.iter().find(|p| p.id == cat).cloned())
                .or_else(|| s.sticker_store_packs.iter().find(|p| p.id == cat).cloned())
                .or_else(|| s.sticker_packs.iter().find(|p| p.id == cat).cloned());
            let pack_name = pack
                .as_ref()
                .map(|p| p.name.trim())
                .filter(|x| !x.is_empty())
                .map(ToString::to_string)
                .unwrap_or_else(|| {
                    api::pack_display_name(cat, &s.saved_packs, &s.sticker_store_packs)
                });
            let is_saved = s.saved_packs.iter().any(|p| p.id == cat);
            let is_owned = is_saved || s.owned_packs.contains(&cat);
            let hits = s.sticker_pack_hits.get(&cat).cloned().unwrap_or_default();
            let loading = s.sticker_pack_loading.contains(&cat);
            let total = pack
                .as_ref()
                .map(|p| p.total)
                .filter(|&n| n > 0)
                .unwrap_or(hits.len() as i64);
            (pack_name, is_saved, is_owned, hits, loading, total)
        };

        let st_cl1 = self.store.clone();
        let st_cl2 = self.store.clone();
        let st_tog = self.store.clone();

        let btn_lbl = if is_owned {
            if is_saved {
                t(lang, "Đã tải · Bỏ lưu", "Saved · Remove")
            } else {
                t(lang, "Đã sở hữu · Xoá", "Owned · Remove")
            }
        } else {
            t(lang, "Tải bộ sticker", "Save pack")
        };

        let mut grid = div()
            .id("stk-prev-scroll")
            .max_h(px(340.0))
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap(px(8.0));

        if loading && hits.is_empty() {
            grid = grid.child(
                div()
                    .py(px(30.0))
                    .text_center()
                    .text_size(px(12.5))
                    .text_color(pal.muted)
                    .child(t(lang, "Đang tải danh sách sticker…", "Loading stickers…")),
            );
        } else if hits.is_empty() {
            grid = grid.child(
                div()
                    .py(px(30.0))
                    .text_center()
                    .text_size(px(12.5))
                    .text_color(pal.muted)
                    .child(t(
                        lang,
                        "Không tải được preview của bộ sticker này.",
                        "Could not load preview for this sticker pack.",
                    )),
            );
        } else {
            for (ri, chunk) in hits.chunks(4).enumerate() {
                let mut row = div().flex().items_center().gap(px(8.0));
                for (ci, h) in chunk.iter().enumerate() {
                    let sid = h.id;
                    let kind = h.kind;
                    let st_send = self.store.clone();
                    row = row.child(
                        div()
                            .id(SharedString::from(format!("stk-prev-{ri}-{ci}")))
                            .flex_1()
                            .h(px(92.0))
                            .rounded(px(10.0))
                            .bg(pal.surface2)
                            .flex()
                            .items_center()
                            .justify_center()
                            .cursor_pointer()
                            .hover(move |s| s.bg(pal.surface3))
                            .on_click(move |_, _, cx| {
                                st_send.update(cx, |s, cx| {
                                    s.sticker_preview_pack = None;
                                    s.sticker_preview_detail = None;
                                    cx.notify();
                                });
                                media_actions::send_sticker_now(st_send.clone(), sid, cat, kind, cx);
                            })
                            .child(render_sticker_img(&self.store, sid, 76.0, pal, cx)),
                    );
                }
                grid = grid.child(row);
            }
        }

        let card = div()
            .w(px(540.0))
            .rounded(px(14.0))
            .bg(pal.glass)
            .border_1()
            .border_color(pal.border_strong)
            .shadow_lg()
            .overflow_hidden()
            .flex()
            .flex_col()
            .child(modal_header(
                t(lang, "Bộ sticker", "Sticker pack"),
                pal,
                move |_, cx| {
                    st_cl1.update(cx, |s, cx| {
                        s.sticker_preview_pack = None;
                        s.sticker_preview_detail = None;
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
                            .justify_between()
                            .gap(px(10.0))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.0))
                                    .flex()
                                    .flex_col()
                                    .child(
                                        div()
                                            .text_size(px(14.5))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(pal.text)
                                            .truncate()
                                            .child(pack_name),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(12.0))
                                            .text_color(pal.muted)
                                            .child(if total > 0 {
                                                format!(
                                                    "{total} {}",
                                                    t(lang, "sticker", "stickers")
                                                )
                                            } else {
                                                t(lang, "Đang tải…", "Loading…").to_string()
                                            }),
                                    ),
                            )
                            .child(action_btn(
                                "stk-prev-toggle-save",
                                btn_lbl,
                                !is_owned,
                                false,
                                pal,
                                move |_, cx| {
                                    media_actions::toggle_saved_pack(st_tog.clone(), cat, cx);
                                },
                            )),
                    )
                    .child(grid),
            );

        modal_backdrop(
            "sticker-pack-prev-backdrop",
            pal,
            move |_, cx| {
                st_cl2.update(cx, |s, cx| {
                    s.sticker_preview_pack = None;
                    s.sticker_preview_detail = None;
                    cx.notify();
                });
            },
            card,
        )
    }

    // -----------------------------------------------------------------------
    // 9. MsgPreviewModal
    // -----------------------------------------------------------------------
    fn render_msg_preview_modal(
        &self,
        preview: MsgPreviewModalState,
        lang: Lang,
        pal: Palette,
        window: &Window,
    ) -> AnyElement {
        let title = if preview.title.trim().is_empty() {
            t(lang, "Tin nhắn", "Message").to_string()
        } else {
            preview.title.clone()
        };
        let copy_body = if preview.body.trim().is_empty() {
            preview.url.clone()
        } else {
            preview.body.clone()
        };
        let has_url = !preview.url.trim().is_empty();
        let url_open = preview.url.clone();
        let when = if preview.ts > 0 {
            fmt_rel_time(preview.ts, lang)
        } else {
            String::new()
        };

        let st_cl1 = self.store.clone();
        let st_cl2 = self.store.clone();
        let st_cl3 = self.store.clone();
        let st_copy = self.store.clone();

        let mut foot_right = div()
            .flex()
            .flex_wrap()
            .items_center()
            .justify_end()
            .gap(px(8.0));
        if let Some(item) = preview.restore_item.clone() {
            if item.trashed {
                let st_del = self.store.clone();
                let item_del = item.clone();
                foot_right = foot_right.child(action_btn(
                    "mprev-perm-delete",
                    t(lang, "Xoá hẳn", "Delete permanently"),
                    false,
                    true,
                    pal,
                    move |_, cx| {
                        st_del.update(cx, |s, cx| {
                            s.msg_preview_modal = None;
                            cx.notify();
                        });
                        chat_actions::permanently_delete_trashed_msg_now(
                            st_del.clone(),
                            item_del.clone(),
                            cx,
                        );
                    },
                ));
            }
            let st_rest = self.store.clone();
            foot_right = foot_right.child(action_btn(
                "mprev-restore",
                t(lang, "Khôi phục & tới tin gốc", "Restore & jump"),
                true,
                false,
                pal,
                move |_, cx| {
                    st_rest.update(cx, |s, cx| {
                        s.msg_preview_modal = None;
                        s.rail_tab = 0;
                        cx.notify();
                    });
                    let tid = item.thread_id.clone();
                    let mid = item.msg_id.clone();
                    let cid = item.cli_id.clone();
                    let ts = item.ts;
                    chat_actions::restore_hidden_msg_now(st_rest.clone(), item.clone(), cx);
                    chat_actions::select_thread_for_jump(st_rest.clone(), tid, cx);
                    let st_j = st_rest.clone();
                    cx.spawn(async move |cx: &mut AsyncApp| {
                        cx.background_executor()
                            .timer(Duration::from_millis(160))
                            .await;
                        cx.update(|cx| {
                            chat_actions::jump_to(st_j, mid, cid, ts, cx);
                        });
                    })
                    .detach();
                },
            ));
        }
        foot_right = foot_right.child(action_btn(
            "mprev-close",
            t(lang, "Đóng", "Close"),
            false,
            false,
            pal,
            move |_, cx| {
                st_cl3.update(cx, |s, cx| {
                    s.msg_preview_modal = None;
                    cx.notify();
                });
            },
        ));

        let vp = window.viewport_size();
        let max_w = (logical(vp.width) - 32.0).max(280.0);
        let max_h = (logical(vp.height) - 48.0).max(260.0);

        let card = div()
            .w(px(480.0_f32.min(max_w)))
            .max_w(px(max_w))
            .max_h(px(max_h))
            .rounded(px(14.0))
            .bg(pal.glass)
            .border_1()
            .border_color(pal.border_strong)
            .shadow_lg()
            .overflow_hidden()
            .flex()
            .flex_col()
            .child(modal_header(title, pal, move |_, cx| {
                st_cl1.update(cx, |s, cx| {
                    s.msg_preview_modal = None;
                    cx.notify();
                });
            }))
            .child(
                div()
                    .id("mprev-body-scroll")
                    .flex_1()
                    .min_h(px(0.0))
                    .overflow_y_scroll()
                    .p(px(16.0))
                    .flex()
                    .flex_col()
                    .gap(px(12.0))
                    .when(!preview.sender.trim().is_empty(), |el| {
                        el.child(
                            div()
                                .flex_shrink_0()
                                .text_size(px(12.5))
                                .text_color(pal.muted)
                                .child(if when.is_empty() {
                                    format!("{} {}", t(lang, "Từ", "From"), preview.sender)
                                } else {
                                    format!(
                                        "{} {} · {when}",
                                        t(lang, "Từ", "From"),
                                        preview.sender
                                    )
                                }),
                        )
                    })
                    .child(
                        div()
                            .w_full()
                            .min_w(px(0.0))
                            .p(px(12.0))
                            .rounded(px(10.0))
                            .bg(pal.surface2)
                            .border_1()
                            .border_color(pal.border)
                            .flex()
                            .flex_col()
                            .gap(px(8.0))
                            .when(has_url, |el| {
                                el.child(
                                    div()
                                        .id("mprev-link")
                                        .w_full()
                                        .min_w(px(0.0))
                                        .text_size(px(13.0))
                                        .text_color(pal.accent_fg)
                                        .underline()
                                        .cursor_pointer()
                                        .on_click(move |_, _, _| {
                                            crate::app::open_external(&url_open);
                                        })
                                        .child(preview.url.clone()),
                                )
                            })
                            .when(
                                !preview.body.trim().is_empty()
                                    && (!has_url || preview.body.trim() != preview.url.trim()),
                                |el| {
                                    el.child(crate::ui::common::render_rich_text(
                                        &preview.body,
                                        13.5,
                                        pal.text,
                                        pal,
                                    ))
                                },
                            ),
                    )
                    .when(!preview.hint.trim().is_empty(), |el| {
                        el.child(
                            div()
                                .w_full()
                                .min_w(px(0.0))
                                .flex_shrink_0()
                                .flex()
                                .items_start()
                                .gap(px(6.0))
                                .text_size(px(12.0))
                                .text_color(pal.muted)
                                .child(
                                    div()
                                        .mt(px(2.0))
                                        .flex_shrink_0()
                                        .child(icon(IconKind::Info, 13.0, pal.muted)),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w(px(0.0))
                                        .child(preview.hint.clone()),
                                ),
                        )
                    }),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .px(px(16.0))
                    .py(px(12.0))
                    .border_t_1()
                    .border_color(pal.border)
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(action_btn(
                        "mprev-copy",
                        t(lang, "Sao chép", "Copy"),
                        false,
                        false,
                        pal,
                        move |_, cx| {
                            chat_actions::copy_text(st_copy.clone(), copy_body.clone(), cx);
                        },
                    ))
                    .child(foot_right),
            );

        modal_backdrop(
            "msg-preview-backdrop",
            pal,
            move |_, cx| {
                st_cl2.update(cx, |s, cx| {
                    s.msg_preview_modal = None;
                    cx.notify();
                });
            },
            card,
        )
    }

    // -----------------------------------------------------------------------
    // 10. LogoutConfirmModal
    // -----------------------------------------------------------------------
    fn render_logout_confirm_modal(&self, wipe: bool, lang: Lang, pal: Palette) -> AnyElement {
        let st1 = self.store.clone();
        let st2 = self.store.clone();
        let st3 = self.store.clone();
        let st_wipe = self.store.clone();
        let st_out = self.store.clone();

        let card = div()
            .w(px(460.0))
            .rounded(px(14.0))
            .bg(pal.glass)
            .border_1()
            .border_color(pal.border_strong)
            .shadow_lg()
            .overflow_hidden()
            .flex()
            .flex_col()
            .child(modal_header(
                t(lang, "Đăng xuất", "Log out"),
                pal,
                move |_, cx| {
                    st1.update(cx, |s, cx| {
                        s.logout_confirm = false;
                        cx.notify();
                    });
                },
            ))
            .child(
                div()
                    .p(px(16.0))
                    .flex()
                    .flex_col()
                    .gap(px(14.0))
                    .child(
                        div()
                            .text_size(px(13.0))
                            .text_color(pal.text2)
                            .child(t(
                                lang,
                                "Bạn sẽ phải quét mã QR để đăng nhập lại trên máy này.",
                                "You will need to scan a QR code to log in again on this device.",
                            )),
                    )
                    .child(
                        div()
                            .id("logout-wipe-row")
                            .px(px(10.0))
                            .py(px(8.0))
                            .rounded(px(9.0))
                            .bg(pal.surface2)
                            .flex()
                            .items_center()
                            .gap(px(9.0))
                            .cursor_pointer()
                            .on_click(move |_, _, cx| {
                                st_wipe.update(cx, |s, cx| {
                                    s.logout_wipe = !s.logout_wipe;
                                    cx.notify();
                                });
                            })
                            .child(render_check_box(wipe, pal))
                            .child(
                                div()
                                    .text_size(px(12.5))
                                    .text_color(pal.text)
                                    .child(t(
                                        lang,
                                        "Xoá dữ liệu trên máy (tin nhắn, khoá đồng bộ)",
                                        "Delete local data (messages, sync keys)",
                                    )),
                            ),
                    )
                    .child(
                        div()
                            .pt(px(10.0))
                            .border_t_1()
                            .border_color(pal.border)
                            .flex()
                            .items_center()
                            .justify_end()
                            .gap(px(8.0))
                            .child(action_btn(
                                "logout-cancel",
                                t(lang, "Huỷ", "Cancel"),
                                false,
                                false,
                                pal,
                                move |_, cx| {
                                    st3.update(cx, |s, cx| {
                                        s.logout_confirm = false;
                                        cx.notify();
                                    });
                                },
                            ))
                            .child(action_btn(
                                "logout-ok",
                                t(lang, "Đăng xuất", "Log out"),
                                true,
                                true,
                                pal,
                                move |_, cx| {
                                    social_actions::logout_now(st_out.clone(), cx);
                                },
                            )),
                    ),
            );

        modal_backdrop(
            "logout-confirm-backdrop",
            pal,
            move |_, cx| {
                st2.update(cx, |s, cx| {
                    s.logout_confirm = false;
                    cx.notify();
                });
            },
            card,
        )
    }

    // =========================================================================
    // 11. LabelManagerModal — Quản lý thẻ phân loại (Tạo / Đổi tên / Đổi màu / Xoá)
    // =========================================================================

    fn persist_labels(&mut self, next_labels: Vec<api::ConvLabel>, cx: &mut Context<Self>) {
        if self.label_saving {
            return;
        }
        self.label_saving = true;
        cx.notify();
        let store = self.store.clone();
        cx.spawn(async move |this, cx| {
            let res = spawn_bg(async move { api::save_conversation_labels(next_labels).await })
                .await
                .unwrap_or_else(|e| Err(e.to_string()));
            let _ = this.update(cx, |view, cx| {
                view.label_saving = false;
                view.label_edit_id = None;
                cx.notify();
            });
            match res {
                Ok(state) => {
                    store.update(cx, |s, cx| {
                        let lang = s.lang();
                        let updated = state.labels;
                        for th in &mut s.threads {
                            let tid_key = if th.group {
                                format!("g{}", th.id)
                            } else {
                                th.id.clone()
                            };
                            th.label_ids = updated
                                .iter()
                                .filter(|lb| {
                                    lb.conversations
                                        .iter()
                                        .any(|c| c == &th.id || c == &tid_key)
                                })
                                .map(|lb| lb.id)
                                .collect();
                        }
                        if let Some(active_lid) = s.label_filter {
                            if !updated.iter().any(|l| l.id == active_lid) {
                                s.label_filter = None;
                            }
                        }
                        s.conv_labels = updated;
                        s.show_toast(
                            t(lang, "Đã cập nhật thẻ phân loại", "Labels updated"),
                            false,
                            cx,
                        );
                    });
                }
                Err(err) => {
                    store.update(cx, |s, cx| {
                        s.show_toast(err, true, cx);
                    });
                }
            }
        })
        .detach();
    }

    fn submit_label_form(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let name = self.label_name_input.read(cx).value().trim().to_string();
        if name.is_empty() {
            return;
        }
        let color_hex = LABEL_COLOR_SWATCHES
            .get(self.label_color_idx)
            .map(|(h, _)| (*h).to_string())
            .unwrap_or_else(|| "#0b7cff".to_string());
        let mut labels = self.store.read(cx).conv_labels.clone();
        if let Some(edit_id) = self.label_edit_id {
            if let Some(existing) = labels.iter_mut().find(|l| l.id == edit_id) {
                existing.text = name;
                existing.color = color_hex;
            }
        } else {
            let next_id = labels.iter().map(|l| l.id).max().unwrap_or(0) + 1;
            labels.push(api::ConvLabel {
                id: next_id,
                text: name,
                color: color_hex,
                conversations: Vec::new(),
            });
        }
        self.label_name_input.update(cx, |st, cx| {
            st.set_value("", window, cx);
        });
        self.persist_labels(labels, cx);
    }

    fn render_label_manager_modal(
        &mut self,
        lang: Lang,
        pal: Palette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let labels = self.store.read(cx).conv_labels.clone();
        let edit_id = self.label_edit_id;
        let color_idx = self.label_color_idx;
        let saving = self.label_saving;
        let st_close1 = self.store.clone();
        let st_close2 = self.store.clone();

        let mut list = div()
            .id("lbl-mgr-list")
            .w_full()
            .max_h(px(260.0))
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap(px(5.0));

        if labels.is_empty() {
            list = list.child(
                div()
                    .py(px(18.0))
                    .text_size(px(12.5))
                    .text_color(pal.muted)
                    .text_center()
                    .child(t(
                        lang,
                        "Chưa có thẻ phân loại nào. Tạo thẻ mới bên dưới.",
                        "No labels yet. Create one below.",
                    )),
            );
        } else {
            for lb in &labels {
                let lid = lb.id;
                let lb_name = lb.text.clone();
                let lb_color = lb.color.clone();
                let conv_cnt = lb.conversations.len();
                let is_editing = edit_id == Some(lid);
                let dot_hex = u32::from_str_radix(lb_color.trim_start_matches('#'), 16)
                    .map(hex)
                    .unwrap_or(pal.accent);

                let lb_name_for_edit = lb_name.clone();
                let lb_color_for_edit = lb_color.clone();
                let labels_for_del = labels.clone();

                list = list.child(
                    div()
                        .id(SharedString::from(format!("lbl-mgr-row-{lid}")))
                        .w_full()
                        .px(px(10.0))
                        .py(px(7.0))
                        .rounded(px(9.0))
                        .bg(if is_editing { pal.accent_soft } else { pal.surface2 })
                        .border_1()
                        .border_color(if is_editing { pal.accent } else { pal.border })
                        .flex()
                        .items_center()
                        .gap(px(9.0))
                        .child(div().size(px(11.0)).rounded_full().bg(dot_hex).flex_shrink_0())
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_size(px(13.0))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(pal.text)
                                .truncate()
                                .child(lb_name),
                        )
                        .child(
                            div()
                                .text_size(px(11.0))
                                .text_color(pal.muted)
                                .child(format!("{conv_cnt}")),
                        )
                        .child(
                            div()
                                .id(SharedString::from(format!("lbl-mgr-edit-{lid}")))
                                .size(px(26.0))
                                .rounded(px(7.0))
                                .flex()
                                .items_center()
                                .justify_center()
                                .cursor_pointer()
                                .hover(move |s| s.bg(pal.surface3))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    cx.stop_propagation();
                                    this.label_edit_id = Some(lid);
                                    if let Some(ci) = LABEL_COLOR_SWATCHES
                                        .iter()
                                        .position(|(h, _)| h.eq_ignore_ascii_case(&lb_color_for_edit))
                                    {
                                        this.label_color_idx = ci;
                                    }
                                    this.label_name_input.update(cx, |st, cx| {
                                        st.set_value(lb_name_for_edit.clone(), window, cx);
                                        st.focus(window, cx);
                                    });
                                    cx.notify();
                                }))
                                .child(icon(IconKind::Edit, 13.0, pal.text2)),
                        )
                        .child(
                            div()
                                .id(SharedString::from(format!("lbl-mgr-del-{lid}")))
                                .size(px(26.0))
                                .rounded(px(7.0))
                                .flex()
                                .items_center()
                                .justify_center()
                                .cursor_pointer()
                                .hover(move |s| s.bg(hexa(0xf05d67, 0.16)))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    let next: Vec<api::ConvLabel> = labels_for_del
                                        .iter()
                                        .filter(|x| x.id != lid)
                                        .cloned()
                                        .collect();
                                    this.persist_labels(next, cx);
                                }))
                                .child(icon(IconKind::Trash, 13.0, pal.danger)),
                        ),
                );
            }
        }

        let mut swatches = div().flex().items_center().gap(px(7.0));
        for (idx, &(_, rgb)) in LABEL_COLOR_SWATCHES.iter().enumerate() {
            let selected = idx == color_idx;
            swatches = swatches.child(
                div()
                    .id(SharedString::from(format!("lbl-swatch-{idx}")))
                    .size(px(22.0))
                    .rounded_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .border_2()
                    .border_color(if selected {
                        pal.accent
                    } else {
                        gpui::transparent_black()
                    })
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.label_color_idx = idx;
                        cx.notify();
                    }))
                    .child(div().size(px(14.0)).rounded_full().bg(hex(rgb))),
            );
        }

        let card = div()
            .id("lbl-mgr-card")
            .w(px(430.0))
            .max_w(px(430.0))
            .rounded(px(16.0))
            .bg(pal.surface)
            .border_1()
            .border_color(pal.border_strong)
            .shadow_xl()
            .overflow_hidden()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_scroll(|_, _, cx| cx.stop_propagation())
            .child(modal_header(
                t(lang, "Quản lý thẻ phân loại", "Manage labels"),
                pal,
                move |_, cx| {
                    st_close1.update(cx, |s, cx| {
                        s.label_manager_open = false;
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
                    .child(list)
                    .child(
                        div()
                            .pt(px(10.0))
                            .border_t_1()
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
                                            .child(if edit_id.is_some() {
                                                t(lang, "Chỉnh sửa thẻ", "Edit label")
                                            } else {
                                                t(lang, "Thêm thẻ mới", "Add new label")
                                            }),
                                    )
                                    .when(edit_id.is_some(), |el| {
                                        el.child(
                                            div()
                                                .id("lbl-mgr-cancel-edit")
                                                .text_size(px(11.5))
                                                .text_color(pal.muted)
                                                .cursor_pointer()
                                                .on_click(cx.listener(|this, _, window, cx| {
                                                    cx.stop_propagation();
                                                    this.label_edit_id = None;
                                                    this.label_name_input.update(cx, |st, cx| {
                                                        st.set_value("", window, cx);
                                                    });
                                                    cx.notify();
                                                }))
                                                .child(t(lang, "Huỷ sửa", "Cancel edit")),
                                        )
                                    }),
                            )
                            .child(Input::new(&self.label_name_input))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap(px(8.0))
                                    .child(swatches)
                                    .child(
                                        div()
                                            .id("lbl-mgr-save")
                                            .h(px(32.0))
                                            .px(px(14.0))
                                            .rounded(px(8.0))
                                            .bg(pal.accent)
                                            .text_color(pal.accent_ink)
                                            .text_size(px(12.5))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .cursor_pointer()
                                            .hover(move |s| s.bg(pal.accent2))
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                cx.stop_propagation();
                                                this.submit_label_form(window, cx);
                                            }))
                                            .child(if saving {
                                                t(lang, "Đang lưu…", "Saving…")
                                            } else if edit_id.is_some() {
                                                t(lang, "Cập nhật", "Update")
                                            } else {
                                                t(lang, "Thêm thẻ", "Add label")
                                            }),
                                    ),
                            ),
                    ),
            );

        modal_backdrop(
            "lbl-mgr-backdrop",
            pal,
            move |_, cx| {
                st_close2.update(cx, |s, cx| {
                    s.label_manager_open = false;
                    cx.notify();
                });
            },
            card,
        )
    }
}

impl Render for GlobalModalsView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (
            lang,
            pal,
            forward_indices,
            forward_media,
            poll_modal_open,
            reminder_modal_open,
            todo_modal_open,
            poll_detail_modal,
            hide_conv_for,
            confirm_thread_act,
            add_to_group_for,
            reminder_detail,
            sticker_preview_pack,
            msg_preview_modal,
            logout_confirm,
            logout_wipe,
            label_manager_open,
        ) = {
            let s = self.store.read(cx);
            let fwd = if let Some(b) = s.forward_batch.as_ref().filter(|v| !v.is_empty()) {
                b.clone()
            } else if let Some(i) = s.forward_for {
                vec![i]
            } else {
                Vec::new()
            };
            (
                s.lang(),
                palette(&s.shell_settings.theme),
                fwd,
                s.forward_media.clone(),
                s.poll_modal_open,
                s.reminder_modal_open,
                s.todo_modal_open,
                s.poll_detail_modal.clone(),
                s.hide_conv_for.clone(),
                s.confirm_thread_act.clone(),
                s.add_to_group_for.clone(),
                s.reminder_detail.clone(),
                s.sticker_preview_pack,
                s.msg_preview_modal.clone(),
                s.logout_confirm,
                s.logout_wipe,
                s.label_manager_open,
            )
        };

        if self.last_lang != lang {
            self.last_lang = lang;
            let fwd_s = self.forward_search_input.clone();
            let fwd_n = self.forward_note_input.clone();
            let pq = self.poll_question_input.clone();
            let pa = self.poll_add_opt_input.clone();
            let rem_e = self.rem_edit_input.clone();
            let rem_c = self.rem_create_input.clone();
            let todo_c = self.todo_create_input.clone();
            let lbl_n = self.label_name_input.clone();
            let atg_s = self.atg_search_input.clone();
            cx.defer_in(window, move |_, window, cx| {
                fwd_s.update(cx, |i, cx| {
                    i.set_placeholder(
                        t(
                            lang,
                            "Tìm người nhận, nhóm hoặc Cloud…",
                            "Search contacts, groups, or Cloud…",
                        ),
                        window,
                        cx,
                    );
                });
                fwd_n.update(cx, |i, cx| {
                    i.set_placeholder(
                        t(
                            lang,
                            "Nhập tin nhắn kèm theo (tuỳ chọn)…",
                            "Add a companion message (optional)…",
                        ),
                        window,
                        cx,
                    );
                });
                pq.update(cx, |i, cx| {
                    i.set_placeholder(
                        t(lang, "Đặt câu hỏi bình chọn…", "Ask a question…"),
                        window,
                        cx,
                    );
                });
                pa.update(cx, |i, cx| {
                    i.set_placeholder(
                        t(
                            lang,
                            "Tên lựa chọn mới… (Enter để thêm)",
                            "New option… (Press Enter to add)",
                        ),
                        window,
                        cx,
                    );
                });
                rem_e.update(cx, |i, cx| {
                    i.set_placeholder(
                        t(lang, "Nội dung nhắc hẹn…", "Reminder content…"),
                        window,
                        cx,
                    );
                });
                rem_c.update(cx, |i, cx| {
                    i.set_placeholder(
                        t(lang, "Nhập nội dung nhắc hẹn…", "Enter reminder content…"),
                        window,
                        cx,
                    );
                });
                todo_c.update(cx, |i, cx| {
                    i.set_placeholder(
                        t(lang, "Nhập nội dung công việc…", "Enter task description…"),
                        window,
                        cx,
                    );
                });
                lbl_n.update(cx, |i, cx| {
                    i.set_placeholder(
                        t(lang, "Nhập tên thẻ phân loại…", "Enter label name…"),
                        window,
                        cx,
                    );
                });
                atg_s.update(cx, |i, cx| {
                    i.set_placeholder(t(lang, "Tìm nhóm…", "Search groups…"), window, cx);
                });
            });
        }

        let mut layers: Vec<AnyElement> = Vec::new();

        if !forward_indices.is_empty() || forward_media.is_some() {
            if let Some(el) = self.render_forward_dialog(
                forward_indices,
                forward_media,
                lang,
                pal,
                window,
                cx,
            ) {
                layers.push(el);
            }
        }
        if poll_modal_open {
            if let Some(el) = self.render_create_poll_modal(lang, pal, window, cx) {
                layers.push(el);
            }
        }
        if reminder_modal_open {
            layers.push(self.render_create_reminder_modal(lang, pal, window, cx));
        }
        if todo_modal_open {
            layers.push(self.render_create_todo_modal(lang, pal, window, cx));
        }
        if let Some(pd) = poll_detail_modal {
            layers.push(self.render_poll_detail_modal(pd, lang, pal, cx));
        }
        if let Some((tid, name)) = hide_conv_for {
            layers.push(self.render_hide_conv_modal(tid, name, lang, pal, window, cx));
        }
        if let Some((tid, act, name)) = confirm_thread_act {
            layers.push(self.render_confirm_thread_modal(tid, act, name, lang, pal));
        }
        if let Some(uid) = add_to_group_for {
            layers.push(self.render_add_to_group_modal(uid, lang, pal, window, cx));
        }
        if let Some(rem) = reminder_detail {
            layers.push(self.render_reminder_detail_modal(rem, lang, pal, window, cx));
        }
        if let Some(cat) = sticker_preview_pack {
            layers.push(self.render_sticker_pack_preview_modal(cat, lang, pal, cx));
        }
        if let Some(prev) = msg_preview_modal {
            layers.push(self.render_msg_preview_modal(prev, lang, pal, window));
        }
        if logout_confirm {
            layers.push(self.render_logout_confirm_modal(logout_wipe, lang, pal));
        }
        if label_manager_open {
            layers.push(self.render_label_manager_modal(lang, pal, cx));
        }

        if layers.is_empty() {
            return div().into_any_element();
        }

        // Đặt mỗi modal trên tầng overlay tuyệt đối ở root Shell.
        let mut host = div()
            .absolute()
            .top_0()
            .left_0()
            .right_0()
            .bottom_0();
        for el in layers {
            host = host.child(el);
        }
        host.into_any_element()
    }
}

/// Hàm tiện ích dựng `GlobalModalsView` trong tầng gốc của Shell.
pub fn render_global_modals(view: &Entity<GlobalModalsView>) -> AnyElement {
    view.clone().into_any_element()
}
