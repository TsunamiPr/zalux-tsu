//! Modal Quản lý bạn bè & Quản lý nhóm theo lịch sử tương tác (100% thuần GPUI):
//! - Phân tích nhanh từ SQLite (`api::thread_interaction_stats`): tổng số tin nhắn, tin mình gửi/nhận,
//!   thời gian tương tác gần nhất, nhãn phân loại Zalo (`conv_labels`).
//! - Lọc nhanh (0 tin, ít tương tác, > 3/6/12 tháng không hoạt động, theo nhãn Zalo), tìm kiếm nhanh,
//!   sắp xếp đa chiều, chọn nhanh bằng checkbox + Chọn tất cả theo bộ lọc hiện tại.
//! - Xử lý API tuần tự từng mục (giãn cách an toàn 700ms chống rate-limit Zalo), có xác nhận trước khi chạy,
//!   thanh tiến trình trực tiếp, nút Dừng giữa chừng và tổng kết Thành công / Lỗi.

use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use gpui::prelude::*;
use crate::ui::zoom::{logical, px};
use gpui::{
    AnyElement, App, AsyncApp, Context, Entity, FontWeight, ListAlignment, ListState, MouseButton,
    Render, SharedString, Subscription, Window, div, list,
};
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::tooltip::Tooltip;

use crate::api;
use crate::app::{AppStore, chat_actions, social_actions, spawn_bg};
use crate::i18n::{Lang, t};
use crate::ui::common::{fmt_rel_time, now_ms, render_avatar, render_group_avatar};
use crate::ui::icons::{IconKind, icon};
use crate::ui::theme::{hex, hexa, palette};

const DAY_MS: i64 = 86_400_000;
const MONTH_3_MS: i64 = 90 * DAY_MS;
const MONTH_6_MS: i64 = 180 * DAY_MS;
const YEAR_1_MS: i64 = 365 * DAY_MS;
/// Giãn cách an toàn giữa mỗi lần gọi API huỷ bạn / rời nhóm / xoá hội thoại để tránh rate-limit Zalo.
const SEQUENTIAL_API_DELAY_MS: u64 = 700;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BatchAction {
    DeleteChats,
    Unfriend,
    LeaveGroups,
}

#[derive(Clone, Debug)]
struct QueueProgress {
    action: BatchAction,
    done: usize,
    total: usize,
    ok: usize,
    failed: usize,
    current_name: String,
    last_error: String,
    finished: bool,
    cancelled: bool,
}

#[derive(Clone, Debug)]
struct ManagedRow {
    id: String,
    name: String,
    avatar: String,
    is_group: bool,
    online: bool,
    member_count: i64,
    member_avatars: Vec<String>,
    total_msgs: i64,
    my_msgs: i64,
    other_msgs: i64,
    last_ts: i64,
    label_ids: Vec<i64>,
    label_names: Vec<(String, String)>,
}

pub struct ContactManagerModalView {
    store: Entity<AppStore>,
    search_input: Entity<InputState>,
    was_mode: Option<usize>,
    loading_stats: bool,
    stats: HashMap<String, api::ThreadInteractionStat>,
    /// 0=Tất cả, 1=0 tin / Im ắng >3T, 2=Ít (<10) / >6T, 3=>6T / >1N, 4=>1N / Mình 0 tin
    filter_preset: usize,
    /// Lọc theo mã nhãn phân loại Zalo (`None` = tất cả nhãn).
    label_filter: Option<i64>,
    /// 0=Ít tin nhất, 1=Lâu tương tác nhất, 2=Nhiều tin nhất, 3=A->Z
    sort_mode: usize,
    selected: HashSet<String>,
    /// Mặc định TẮT theo yêu cầu: chỉ xoá hội thoại kèm huỷ bạn/rời nhóm khi người dùng tick.
    also_delete_chat: bool,
    /// Mặc định BẬT theo yêu cầu: rời nhóm trong im lặng.
    silent_leave: bool,
    pending_confirm: Option<BatchAction>,
    progress: Option<QueueProgress>,
    cancel_flag: Option<Arc<AtomicBool>>,
    list_state: ListState,
    last_list_len: usize,
    last_search_query: String,
    _subs: Vec<Subscription>,
}

impl ContactManagerModalView {
    pub fn new(store: Entity<AppStore>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let lang = store.read(cx).lang();
        let search_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(t(
                lang,
                "Tìm nhanh theo tên, nhãn…",
                "Quick search by name or label…",
            ))
        });

        let mut subs = Vec::new();
        subs.push(cx.subscribe(&store, |this, _, event, _| {
            if matches!(event, crate::app::AppEvent::ZoomChanged) {
                this.list_state.remeasure();
            }
        }));
        subs.push(cx.observe_in(&store, window, |this, store, window, cx| {
            let mode = store.read(cx).contact_manager_open;
            if mode != this.was_mode {
                this.was_mode = mode;
                this.last_search_query.clear();
                this.search_input.update(cx, |inp, cx| {
                    if !inp.value().is_empty() {
                        inp.set_value("", window, cx);
                    }
                });
                if let Some(m) = mode {
                    this.selected.clear();
                    this.pending_confirm = None;
                    this.filter_preset = 0;
                    this.label_filter = None;
                    this.sort_mode = if m == 1 { 1 } else { 0 };
                    this.also_delete_chat = false;
                    this.silent_leave = true;
                    if this.progress.as_ref().is_some_and(|p| p.finished) {
                        this.progress = None;
                    }
                    this.reload_stats(cx);
                }
            }
            cx.notify();
        }));
        subs.push(cx.subscribe_in(
            &search_input,
            window,
            |_this, _inp, ev: &InputEvent, _window, cx| {
                if matches!(ev, InputEvent::Change | InputEvent::PressEnter { .. }) {
                    cx.notify();
                }
            },
        ));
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
            was_mode: None,
            loading_stats: false,
            stats: HashMap::new(),
            filter_preset: 0,
            label_filter: None,
            sort_mode: 0,
            selected: HashSet::new(),
            also_delete_chat: false,
            silent_leave: true,
            pending_confirm: None,
            progress: None,
            cancel_flag: None,
            list_state: ListState::new(0, ListAlignment::Top, px(640.0)),
            last_list_len: 0,
            last_search_query: String::new(),
            _subs: subs,
        }
    }

    fn reload_stats(&mut self, cx: &mut Context<Self>) {
        if self.loading_stats {
            return;
        }
        self.loading_stats = true;
        cx.notify();
        cx.spawn(async move |this, cx: &mut AsyncApp| {
            let map = spawn_bg(async move {
                tokio::task::spawn_blocking(api::thread_interaction_stats)
                    .await
                    .unwrap_or_default()
            })
            .await
            .unwrap_or_default();
            let _ = this.update(cx, |this, cx| {
                this.stats = map;
                this.loading_stats = false;
                cx.notify();
            });
        })
        .detach();
    }

    fn close(&mut self, cx: &mut Context<Self>) {
        if self.progress.as_ref().is_some_and(|p| !p.finished) {
            return;
        }
        self.pending_confirm = None;
        self.progress = None;
        self.store.update(cx, |s, cx| {
            s.contact_manager_open = None;
            cx.notify();
        });
    }

    fn build_rows(&self, mode: usize, cx: &App) -> (Vec<ManagedRow>, Vec<api::ConvLabel>) {
        let s = self.store.read(cx);
        let labels = s.conv_labels.clone();
        let label_meta_by_id: HashMap<i64, (String, String)> = labels
            .iter()
            .map(|lb| (lb.id, (lb.text.clone(), lb.color.clone())))
            .collect();
        let mut label_by_tid: HashMap<&str, Vec<(i64, String, String)>> = HashMap::new();
        for lb in &labels {
            for cid in &lb.conversations {
                let raw = cid.as_str();
                let entry = label_by_tid.entry(raw).or_default();
                if !entry.iter().any(|(id, _, _)| *id == lb.id) {
                    entry.push((lb.id, lb.text.clone(), lb.color.clone()));
                }
                if let Some(stripped) = raw.strip_prefix('g').filter(|s| !s.is_empty()) {
                    let norm_entry = label_by_tid.entry(stripped).or_default();
                    if !norm_entry.iter().any(|(id, _, _)| *id == lb.id) {
                        norm_entry.push((lb.id, lb.text.clone(), lb.color.clone()));
                    }
                }
            }
        }
        let resolve_labels_for = |tid: &str, th_opt: Option<&api::Thread>| -> Vec<(i64, String, String)> {
            let mut merged: Vec<(i64, String, String)> = Vec::new();
            if let Some(th) = th_opt {
                for &lid in &th.label_ids {
                    if !merged.iter().any(|(id, _, _)| *id == lid) {
                        if let Some((txt, col)) = label_meta_by_id.get(&lid) {
                            merged.push((lid, txt.clone(), col.clone()));
                        }
                    }
                }
            }
            if let Some(extra) = label_by_tid.get(tid) {
                for item in extra {
                    if !merged.iter().any(|(id, _, _)| *id == item.0) {
                        merged.push(item.clone());
                    }
                }
            }
            let g_key = format!("g{tid}");
            if let Some(extra_g) = label_by_tid.get(g_key.as_str()) {
                for item in extra_g {
                    if !merged.iter().any(|(id, _, _)| *id == item.0) {
                        merged.push(item.clone());
                    }
                }
            }
            merged
        };
        let thread_map: HashMap<&str, &api::Thread> =
            s.threads.iter().map(|th| (th.id.as_str(), th)).collect();

        let mut rows: Vec<ManagedRow> = Vec::new();
        if mode == 0 {
            for f in &s.friends {
                let st = self.stats.get(&f.uid);
                let th = thread_map.get(f.uid.as_str()).copied();
                let last_ts = st
                    .map(|x| x.last_ts)
                    .unwrap_or(0)
                    .max(th.map(|x| x.last_ts).unwrap_or(0));
                let lbs = resolve_labels_for(f.uid.as_str(), th);
                rows.push(ManagedRow {
                    id: f.uid.clone(),
                    name: f.name.clone(),
                    avatar: f.avatar.clone(),
                    is_group: false,
                    online: f.online,
                    member_count: 0,
                    member_avatars: Vec::new(),
                    total_msgs: st.map(|x| x.total_msgs).unwrap_or(0),
                    my_msgs: st.map(|x| x.my_msgs).unwrap_or(0),
                    other_msgs: st.map(|x| x.other_msgs).unwrap_or(0),
                    last_ts,
                    label_ids: lbs.iter().map(|(id, _, _)| *id).collect(),
                    label_names: lbs
                        .into_iter()
                        .map(|(_, text, color)| (text, color))
                        .collect(),
                });
            }
        } else {
            for th in s.threads.iter().filter(|t| t.group) {
                let st = self.stats.get(&th.id);
                let last_ts = st.map(|x| x.last_ts).unwrap_or(0).max(th.last_ts);
                let lbs = resolve_labels_for(th.id.as_str(), Some(th));
                rows.push(ManagedRow {
                    id: th.id.clone(),
                    name: th.name.clone(),
                    avatar: th.avatar.clone(),
                    is_group: true,
                    online: false,
                    member_count: th.member,
                    member_avatars: th.member_avatars.clone(),
                    total_msgs: st.map(|x| x.total_msgs).unwrap_or(0),
                    my_msgs: st.map(|x| x.my_msgs).unwrap_or(0),
                    other_msgs: st.map(|x| x.other_msgs).unwrap_or(0),
                    last_ts,
                    label_ids: lbs.iter().map(|(id, _, _)| *id).collect(),
                    label_names: lbs
                        .into_iter()
                        .map(|(_, text, color)| (text, color))
                        .collect(),
                });
            }
        }
        (rows, labels)
    }

    fn filter_and_sort(
        &self,
        mode: usize,
        all_rows: &[ManagedRow],
        query: &str,
        now: i64,
    ) -> Vec<ManagedRow> {
        let q = query.trim().to_lowercase();
        let mut out: Vec<ManagedRow> = all_rows
            .iter()
            .filter(|r| {
                if let Some(lid) = self.label_filter {
                    if !r.label_ids.contains(&lid) {
                        return false;
                    }
                }
                let preset_ok = if mode == 0 {
                    match self.filter_preset {
                        1 => r.total_msgs == 0,
                        2 => r.total_msgs < 10,
                        3 => r.last_ts == 0 || now.saturating_sub(r.last_ts) >= MONTH_6_MS,
                        4 => r.last_ts == 0 || now.saturating_sub(r.last_ts) >= YEAR_1_MS,
                        _ => true,
                    }
                } else {
                    match self.filter_preset {
                        1 => r.last_ts == 0 || now.saturating_sub(r.last_ts) >= MONTH_3_MS,
                        2 => r.last_ts == 0 || now.saturating_sub(r.last_ts) >= MONTH_6_MS,
                        3 => r.last_ts == 0 || now.saturating_sub(r.last_ts) >= YEAR_1_MS,
                        4 => r.my_msgs == 0,
                        _ => true,
                    }
                };
                if !preset_ok {
                    return false;
                }
                if q.is_empty() {
                    return true;
                }
                let q_fold = crate::ui::sidebar::fold_vi_search(&q);
                crate::ui::sidebar::fold_vi_search(&r.name).contains(&q_fold)
                    || r.label_names
                        .iter()
                        .any(|(lbl, _)| crate::ui::sidebar::fold_vi_search(lbl).contains(&q_fold))
            })
            .cloned()
            .collect();

        match self.sort_mode {
            0 => out.sort_by(|a, b| {
                a.total_msgs
                    .cmp(&b.total_msgs)
                    .then_with(|| a.last_ts.cmp(&b.last_ts))
                    .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            }),
            1 => out.sort_by(|a, b| {
                a.last_ts
                    .cmp(&b.last_ts)
                    .then_with(|| a.total_msgs.cmp(&b.total_msgs))
                    .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            }),
            2 => out.sort_by(|a, b| {
                b.total_msgs
                    .cmp(&a.total_msgs)
                    .then_with(|| b.last_ts.cmp(&a.last_ts))
            }),
            _ => out.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase())),
        }
        out
    }

    fn start_sequential_queue(
        &mut self,
        action: BatchAction,
        targets: Vec<(String, String)>,
        cx: &mut Context<Self>,
    ) {
        if targets.is_empty() {
            return;
        }
        let also_delete = self.also_delete_chat;
        let silent = self.silent_leave;
        let cancel = Arc::new(AtomicBool::new(false));
        self.cancel_flag = Some(cancel.clone());
        self.pending_confirm = None;
        let total = targets.len();
        self.progress = Some(QueueProgress {
            action,
            done: 0,
            total,
            ok: 0,
            failed: 0,
            current_name: targets[0].1.clone(),
            last_error: String::new(),
            finished: false,
            cancelled: false,
        });
        cx.notify();

        let store = self.store.clone();
        cx.spawn(async move |this, cx: &mut AsyncApp| {
            let mut ok_cnt = 0usize;
            let mut fail_cnt = 0usize;
            let mut last_err = String::new();
            let mut cancelled = false;

            for (idx, (id, name)) in targets.into_iter().enumerate() {
                if cancel.load(Ordering::SeqCst) {
                    cancelled = true;
                    break;
                }
                let nm_now = name.clone();
                let _ = this.update(cx, |this, cx| {
                    if let Some(p) = this.progress.as_mut() {
                        p.done = idx;
                        p.current_name = nm_now;
                    }
                    cx.notify();
                });

                let id_bg = id.clone();
                let step_res: Result<(), String> = spawn_bg(async move {
                    match action {
                        BatchAction::DeleteChats => api::delete_conversation(&id_bg).await,
                        BatchAction::Unfriend => {
                            api::remove_friend(&id_bg).await?;
                            if also_delete {
                                let _ = api::delete_conversation(&id_bg).await;
                            }
                            Ok(())
                        }
                        BatchAction::LeaveGroups => {
                            api::group_leave(&id_bg, silent).await?;
                            if also_delete {
                                let _ = api::delete_conversation(&id_bg).await;
                            }
                            Ok(())
                        }
                    }
                })
                .await
                .unwrap_or_else(|e| Err(e.to_string()));

                match step_res {
                    Ok(()) => {
                        ok_cnt += 1;
                        let id_rm = id.clone();
                        let _ = store.update(cx, |s, cx| {
                            match action {
                                BatchAction::DeleteChats => {
                                    s.threads.retain(|t| t.id != id_rm);
                                    if s.active.as_deref() == Some(id_rm.as_str()) {
                                        s.active = None;
                                        s.messages.clear();
                                    }
                                }
                                BatchAction::Unfriend => {
                                    s.friends.retain(|f| f.uid != id_rm);
                                    if also_delete {
                                        s.threads.retain(|t| t.id != id_rm);
                                        if s.active.as_deref() == Some(id_rm.as_str()) {
                                            s.active = None;
                                            s.messages.clear();
                                        }
                                    }
                                }
                                BatchAction::LeaveGroups => {
                                    s.threads.retain(|t| t.id != id_rm);
                                    if s.active.as_deref() == Some(id_rm.as_str()) {
                                        s.active = None;
                                        s.messages.clear();
                                    }
                                }
                            }
                            cx.notify();
                        });
                        let _ = this.update(cx, |this, _| {
                            this.selected.remove(&id);
                            if matches!(action, BatchAction::DeleteChats) || also_delete {
                                this.stats.remove(&id);
                            }
                        });
                    }
                    Err(e) => {
                        fail_cnt += 1;
                        last_err = format!("{name}: {e}");
                    }
                }

                let _ = this.update(cx, |this, cx| {
                    if let Some(p) = this.progress.as_mut() {
                        p.done = idx + 1;
                        p.ok = ok_cnt;
                        p.failed = fail_cnt;
                        p.last_error = last_err.clone();
                    }
                    cx.notify();
                });

                if idx + 1 < total && !cancel.load(Ordering::SeqCst) {
                    cx.background_executor()
                        .timer(Duration::from_millis(SEQUENTIAL_API_DELAY_MS))
                        .await;
                }
            }

            let _ = this.update(cx, |this, cx| {
                this.cancel_flag = None;
                if let Some(p) = this.progress.as_mut() {
                    p.finished = true;
                    p.cancelled = cancelled;
                    p.ok = ok_cnt;
                    p.failed = fail_cnt;
                    p.last_error = last_err.clone();
                }
                cx.notify();
            });
            let _ = store.update(cx, |s, cx| {
                let lang = s.lang();
                let msg = if cancelled {
                    if lang.is_en() {
                        format!("Stopped: {ok_cnt} succeeded, {fail_cnt} failed")
                    } else {
                        format!("Đã dừng: thành công {ok_cnt} · lỗi {fail_cnt}")
                    }
                } else if fail_cnt > 0 {
                    if lang.is_en() {
                        format!("Done: {ok_cnt} succeeded, {fail_cnt} failed")
                    } else {
                        format!("Hoàn tất: thành công {ok_cnt} · lỗi {fail_cnt}")
                    }
                } else if lang.is_en() {
                    format!("Completed successfully ({ok_cnt} items)")
                } else {
                    format!("Đã xử lý thành công {ok_cnt} mục")
                };
                s.show_toast(msg, fail_cnt > 0, cx);
            });
        })
        .detach();
    }
}

fn parse_label_hex(s: &str, fallback: gpui::Hsla) -> gpui::Hsla {
    let clean = s.trim().trim_start_matches('#');
    if clean.len() == 6 {
        if let Ok(v) = u32::from_str_radix(clean, 16) {
            return hex(v);
        }
    }
    fallback
}

fn action_label(action: BatchAction, lang: Lang) -> &'static str {
    match action {
        BatchAction::DeleteChats => t(lang, "Xoá hội thoại", "Delete chats"),
        BatchAction::Unfriend => t(lang, "Huỷ kết bạn", "Unfriend"),
        BatchAction::LeaveGroups => t(lang, "Rời nhóm", "Leave groups"),
    }
}

impl Render for ContactManagerModalView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (mode_opt, lang, pal) = {
            let s = self.store.read(cx);
            (
                s.contact_manager_open,
                s.lang(),
                palette(&s.shell_settings.theme),
            )
        };
        let Some(mode) = mode_opt else {
            return div().into_any_element();
        };

        let now = now_ms();
        let (all_rows, conv_labels) = self.build_rows(mode, cx);
        let query = self.search_input.read(cx).value().to_string();
        let filtered = self.filter_and_sort(mode, &all_rows, &query, now);
        let busy = self.progress.as_ref().is_some_and(|p| !p.finished);

        // Thống kê nhanh đầu modal
        let total_all = all_rows.len();
        let zero_cnt = all_rows
            .iter()
            .filter(|r| if mode == 0 { r.total_msgs == 0 } else { r.my_msgs == 0 })
            .count();
        let stale_6m_cnt = all_rows
            .iter()
            .filter(|r| r.last_ts == 0 || now.saturating_sub(r.last_ts) >= MONTH_6_MS)
            .count();

        let visible_ids: Vec<String> = filtered.iter().map(|r| r.id.clone()).collect();
        let all_visible_selected =
            !visible_ids.is_empty() && visible_ids.iter().all(|id| self.selected.contains(id));
        let selected_count = self.selected.len();

        let vp = window.viewport_size();
        let modal_w = (logical(vp.width) - 48.0).clamp(520.0, 740.0);
        let modal_h = (logical(vp.height) - 56.0).clamp(440.0, 680.0);

        // --- Header bo tròn 2 góc trên ---
        let header = div()
            .w_full()
            .px(px(18.0))
            .py(px(13.0))
            .rounded_t(px(15.0))
            .bg(pal.surface)
            .border_b_1()
            .border_color(pal.border)
            .flex()
            .items_center()
            .justify_between()
            .gap(px(10.0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.0))
                    .child(
                        div()
                            .size(px(34.0))
                            .rounded(px(10.0))
                            .bg(pal.accent_soft)
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(icon(IconKind::Users, 17.0, pal.accent_fg)),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(1.0))
                            .child(
                                div()
                                    .text_size(px(15.5))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(pal.text)
                                    .child(if mode == 0 {
                                        t(lang, "Quản lý bạn bè & tương tác", "Manage friends & activity")
                                    } else {
                                        t(lang, "Quản lý nhóm & hoạt động", "Manage groups & activity")
                                    }),
                            )
                            .child(
                                div()
                                    .text_size(px(11.5))
                                    .text_color(pal.muted)
                                    .child(if mode == 0 {
                                        format!(
                                            "{total_all} {} · {zero_cnt} {} · {stale_6m_cnt} {}",
                                            t(lang, "bạn bè", "friends"),
                                            t(lang, "chưa nhắn", "0 msgs"),
                                            t(lang, "> 6 tháng im ắng", "> 6m inactive")
                                        )
                                    } else {
                                        format!(
                                            "{total_all} {} · {stale_6m_cnt} {} · {zero_cnt} {}",
                                            t(lang, "nhóm", "groups"),
                                            t(lang, "> 6 tháng im ắng", "> 6m inactive"),
                                            t(lang, "bạn chưa nhắn", "0 msgs by you")
                                        )
                                    }),
                            ),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .child(
                        div()
                            .id("cm-refresh-stats")
                            .size(px(30.0))
                            .rounded(px(8.0))
                            .bg(pal.surface2)
                            .border_1()
                            .border_color(pal.border)
                            .flex()
                            .items_center()
                            .justify_center()
                            .cursor_pointer()
                            .hover(move |s| s.bg(pal.surface3))
                            .tooltip(move |w, cx| {
                                Tooltip::new(t(lang, "Quét lại thống kê tương tác", "Rescan stats"))
                                    .build(w, cx)
                            })
                            .on_click(cx.listener(|this, _, _, cx| {
                                cx.stop_propagation();
                                this.reload_stats(cx);
                            }))
                            .child(icon(IconKind::Refresh, 14.5, pal.text2)),
                    )
                    .child(
                        div()
                            .id("cm-close-btn")
                            .size(px(30.0))
                            .rounded(px(8.0))
                            .bg(pal.surface2)
                            .flex()
                            .items_center()
                            .justify_center()
                            .when(!busy, |el| {
                                el.cursor_pointer()
                                    .hover(move |s| s.bg(pal.surface3))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.close(cx);
                                    }))
                            })
                            .when(busy, |el| el.opacity(0.4))
                            .child(icon(IconKind::Close, 15.0, pal.muted)),
                    ),
            );

        // --- Thanh tìm kiếm + Sắp xếp + Bộ lọc nhanh ---
        let sort_lbl = match self.sort_mode {
            0 => t(lang, "Sắp xếp: Ít tin nhất", "Sort: Fewest msgs"),
            1 => t(lang, "Sắp xếp: Lâu nhất", "Sort: Oldest activity"),
            2 => t(lang, "Sắp xếp: Nhiều tin nhất", "Sort: Most msgs"),
            _ => t(lang, "Sắp xếp: A → Z", "Sort: A → Z"),
        };

        let presets: &[(&'static str, &'static str, usize)] = if mode == 0 {
            &[
                ("cm-p-0", t(lang, "Tất cả", "All"), 0),
                ("cm-p-1", t(lang, "0 tin nhắn", "0 msgs"), 1),
                ("cm-p-2", t(lang, "Ít (< 10 tin)", "Low (< 10)"), 2),
                ("cm-p-3", t(lang, "> 6 tháng", "> 6m"), 3),
                ("cm-p-4", t(lang, "> 1 năm", "> 1y"), 4),
            ]
        } else {
            &[
                ("cm-p-0", t(lang, "Tất cả", "All"), 0),
                ("cm-p-1", t(lang, "Im ắng > 3T", "> 3m"), 1),
                ("cm-p-2", t(lang, "> 6 tháng", "> 6m"), 2),
                ("cm-p-3", t(lang, "> 1 năm", "> 1y"), 3),
                ("cm-p-4", t(lang, "Mình 0 tin", "My 0 msgs"), 4),
            ]
        };

        let mut preset_row = div().flex().items_center().flex_wrap().gap(px(5.0));
        for &(id, lbl, val) in presets {
            let active = self.filter_preset == val;
            preset_row = preset_row.child(
                div()
                    .id(id)
                    .px(px(9.0))
                    .py(px(4.0))
                    .rounded_full()
                    .bg(if active { pal.accent_soft } else { pal.surface2 })
                    .border_1()
                    .border_color(if active { pal.accent } else { pal.border })
                    .text_size(px(11.5))
                    .font_weight(if active {
                        FontWeight::SEMIBOLD
                    } else {
                        FontWeight::MEDIUM
                    })
                    .text_color(if active { pal.accent_fg } else { pal.muted })
                    .cursor_pointer()
                    .hover(move |s| s.bg(pal.surface3))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.filter_preset = val;
                        this.pending_confirm = None;
                        cx.notify();
                    }))
                    .child(lbl),
            );
        }

        // Hàng lọc theo nhãn phân loại Zalo (nếu có)
        let mut label_row_opt: Option<AnyElement> = None;
        if !conv_labels.is_empty() {
            let mut lrow = div().flex().items_center().flex_wrap().gap(px(5.0));
            let all_lb_active = self.label_filter.is_none();
            lrow = lrow.child(
                div()
                    .id("cm-lb-all")
                    .px(px(8.0))
                    .py(px(2.5))
                    .rounded_full()
                    .bg(if all_lb_active { pal.surface3 } else { pal.surface2 })
                    .border_1()
                    .border_color(if all_lb_active { pal.border_strong } else { pal.border })
                    .text_size(px(11.0))
                    .text_color(if all_lb_active { pal.text } else { pal.muted })
                    .cursor_pointer()
                    .on_click(cx.listener(|this, _, _, cx| {
                        cx.stop_propagation();
                        this.label_filter = None;
                        cx.notify();
                    }))
                    .child(t(lang, "Mọi nhãn", "All labels")),
            );
            for lb in &conv_labels {
                let lid = lb.id;
                let active = self.label_filter == Some(lid);
                let dot_c = parse_label_hex(&lb.color, pal.accent);
                lrow = lrow.child(
                    div()
                        .id(SharedString::from(format!("cm-lb-{lid}")))
                        .px(px(8.0))
                        .py(px(2.5))
                        .rounded_full()
                        .bg(if active { pal.accent_soft } else { pal.surface2 })
                        .border_1()
                        .border_color(if active { pal.accent } else { pal.border })
                        .flex()
                        .items_center()
                        .gap(px(5.0))
                        .text_size(px(11.0))
                        .text_color(if active { pal.accent_fg } else { pal.text2 })
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.label_filter = if this.label_filter == Some(lid) {
                                None
                            } else {
                                Some(lid)
                            };
                            cx.notify();
                        }))
                        .child(div().size(px(7.0)).rounded(px(3.5)).bg(dot_c))
                        .child(lb.text.clone()),
                );
            }
            label_row_opt = Some(lrow.into_any_element());
        }

        let vis_ids_toggle = visible_ids.clone();
        let controls = div()
            .w_full()
            .px(px(16.0))
            .py(px(10.0))
            .bg(pal.panel2)
            .border_b_1()
            .border_color(pal.border)
            .flex()
            .flex_col()
            .gap(px(8.0))
            .child(
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .items_center()
                            .gap(px(6.0))
                            .px(px(10.0))
                            .py(px(3.0))
                            .rounded(px(9.0))
                            .bg(pal.surface)
                            .border_1()
                            .border_color(pal.border)
                            .child(icon(IconKind::Search, 14.0, pal.muted))
                            .child(
                                div().flex_1().min_w_0().child(
                                    Input::new(&self.search_input)
                                        .appearance(false)
                                        .bordered(false)
                                        .cleanable(true),
                                ),
                            ),
                    )
                    .child(
                        div()
                            .id("cm-sort-btn")
                            .h(px(32.0))
                            .px(px(10.0))
                            .rounded(px(9.0))
                            .bg(pal.surface)
                            .border_1()
                            .border_color(pal.border)
                            .flex()
                            .items_center()
                            .gap(px(5.0))
                            .text_size(px(11.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(pal.text2)
                            .cursor_pointer()
                            .hover(move |s| s.bg(pal.surface2))
                            .on_click(cx.listener(|this, _, _, cx| {
                                cx.stop_propagation();
                                this.sort_mode = (this.sort_mode + 1) % 4;
                                cx.notify();
                            }))
                            .child(sort_lbl),
                    ),
            )
            .child(
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .child(preset_row)
                    .child(
                        div()
                            .id("cm-select-all")
                            .px(px(8.0))
                            .py(px(4.0))
                            .rounded(px(8.0))
                            .bg(pal.surface)
                            .border_1()
                            .border_color(if all_visible_selected {
                                pal.accent
                            } else {
                                pal.border
                            })
                            .flex()
                            .items_center()
                            .gap(px(6.0))
                            .flex_shrink_0()
                            .when(!busy, |el| {
                                el.cursor_pointer()
                                    .hover(move |s| s.bg(pal.surface2))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        cx.stop_propagation();
                                        if all_visible_selected {
                                            for id in &vis_ids_toggle {
                                                this.selected.remove(id);
                                            }
                                        } else {
                                            for id in &vis_ids_toggle {
                                                this.selected.insert(id.clone());
                                            }
                                        }
                                        this.pending_confirm = None;
                                        cx.notify();
                                    }))
                            })
                            .child(
                                div()
                                    .size(px(15.0))
                                    .rounded(px(4.0))
                                    .bg(if all_visible_selected {
                                        pal.accent
                                    } else {
                                        gpui::transparent_black()
                                    })
                                    .border_1()
                                    .border_color(if all_visible_selected {
                                        pal.accent
                                    } else {
                                        pal.border_strong
                                    })
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .when(all_visible_selected, |el| {
                                        el.child(icon(IconKind::Check, 11.0, pal.accent_ink))
                                    }),
                            )
                            .child(
                                div()
                                    .text_size(px(11.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(pal.text2)
                                    .child(format!(
                                        "{} ({})",
                                        t(lang, "Chọn tất cả", "Select all"),
                                        filtered.len()
                                    )),
                            ),
                    ),
            )
            .when_some(label_row_opt, |el, lrow| el.child(lrow));

        // --- Danh sách dòng ảo hoá (chỉ render các dòng đang nhìn thấy, chống nhấp nháy avatar) ---
        let body: AnyElement = if self.loading_stats && self.stats.is_empty() {
            div()
                .flex_1()
                .min_h_0()
                .w_full()
                .py(px(36.0))
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(13.0))
                .text_color(pal.muted)
                .child(t(
                    lang,
                    "Đang phân tích lịch sử tương tác từ cơ sở dữ liệu…",
                    "Analyzing interaction history from local database…",
                ))
                .into_any_element()
        } else if filtered.is_empty() {
            div()
                .flex_1()
                .min_h_0()
                .w_full()
                .py(px(36.0))
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(13.0))
                .text_color(pal.muted)
                .child(t(
                    lang,
                    "Không có mục nào khớp bộ lọc hiện tại.",
                    "No items match the current filter.",
                ))
                .into_any_element()
        } else {
            if self.last_list_len != filtered.len() {
                self.last_list_len = filtered.len();
                self.list_state.reset(filtered.len());
            }
            let rows_rc = Rc::new(filtered);
            let selected_rc = Rc::new(self.selected.clone());
            let store_item = self.store.clone();
            let view_entity = cx.entity().clone();
            let vlist = list(self.list_state.clone(), move |idx, _window, cx| {
                let Some(row) = rows_rc.get(idx) else {
                    return div().into_any_element();
                };
                let checked = selected_rc.contains(&row.id);
                let rid_chk = row.id.clone();
                let rid_chat = row.id.clone();
                let st_chat = store_item.clone();
                let st_info = store_item.clone();
                let view_click = view_entity.clone();
                let row_is_group = row.is_group;
                let info_member = api::GroupMember {
                    uid: row.id.clone(),
                    name: row.name.clone(),
                    avatar: row.avatar.clone(),
                    ..Default::default()
                };

                let av = if row.is_group {
                    render_group_avatar(
                        &store_item,
                        &row.avatar,
                        &row.name,
                        &row.member_avatars,
                        row.member_count,
                        38.0,
                        pal.surface,
                        pal,
                        cx,
                    )
                } else {
                    render_avatar(
                        &store_item,
                        &row.avatar,
                        &row.name,
                        38.0,
                        row.online,
                        pal,
                        cx,
                    )
                };

                let last_str = if row.last_ts > 0 {
                    fmt_rel_time(row.last_ts, lang)
                } else {
                    t(lang, "Chưa có lịch sử cục bộ", "No local history").to_string()
                };

                let stat_line = if row.total_msgs == 0 {
                    format!(
                        "0 {} · {}",
                        t(lang, "tin nhắn", "msgs"),
                        last_str
                    )
                } else if row.is_group {
                    format!(
                        "{} {} ({} {}) · {}: {}",
                        row.total_msgs,
                        t(lang, "tin", "msgs"),
                        t(lang, "bạn gửi", "you sent"),
                        row.my_msgs,
                        t(lang, "tin cuối", "last"),
                        last_str
                    )
                } else {
                    format!(
                        "{} {} ({} {} / {} {}) · {}: {}",
                        row.total_msgs,
                        t(lang, "tin", "msgs"),
                        t(lang, "gửi", "sent"),
                        row.my_msgs,
                        t(lang, "nhận", "recv"),
                        row.other_msgs,
                        t(lang, "gần nhất", "last"),
                        last_str
                    )
                };

                let mut name_line = div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .min_w_0()
                    .child(
                        div()
                            .text_size(px(13.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(pal.text)
                            .truncate()
                            .child(row.name.clone()),
                    );
                if row.is_group && row.member_count > 0 {
                    name_line = name_line.child(
                        div()
                            .px(px(6.0))
                            .py(px(1.0))
                            .rounded_full()
                            .bg(pal.surface3)
                            .text_size(px(10.0))
                            .text_color(pal.muted)
                            .flex_shrink_0()
                            .child(format!("{} TV", row.member_count)),
                    );
                }
                for (ltxt, lcol) in row.label_names.iter().take(2) {
                    let c = parse_label_hex(lcol, pal.accent);
                    name_line = name_line.child(
                        div()
                            .px(px(6.0))
                            .py(px(1.0))
                            .rounded_full()
                            .bg(pal.surface2)
                            .border_1()
                            .border_color(pal.border)
                            .flex()
                            .items_center()
                            .gap(px(4.0))
                            .flex_shrink_0()
                            .text_size(px(10.0))
                            .text_color(pal.text2)
                            .child(div().size(px(6.0)).rounded(px(3.0)).bg(c))
                            .child(ltxt.clone()),
                    );
                }

                let row_bg = if checked { pal.accent_soft } else { pal.surface };
                let row_border = if checked { pal.accent } else { pal.border };

                div()
                    .w_full()
                    .px(px(12.0))
                    .pb(px(6.0))
                    .when(idx == 0, |el| el.pt(px(12.0)))
                    .child(
                        div()
                            .id(SharedString::from(format!("cm-row-{idx}-{}", row.id)))
                            .w_full()
                            .px(px(10.0))
                            .py(px(8.0))
                            .rounded(px(10.0))
                            .bg(row_bg)
                            .border_1()
                            .border_color(row_border)
                            .flex()
                            .items_center()
                            .gap(px(10.0))
                            .when(!busy, |el| {
                                el.cursor_pointer()
                                    .hover(move |s| {
                                        s.bg(if checked { pal.accent_soft } else { pal.surface2 })
                                    })
                                    .on_click(move |_, _, cx| {
                                        cx.stop_propagation();
                                        let rid = rid_chk.clone();
                                        view_click.update(cx, |this, cx| {
                                            if this.selected.contains(&rid) {
                                                this.selected.remove(&rid);
                                            } else {
                                                this.selected.insert(rid);
                                            }
                                            this.pending_confirm = None;
                                            cx.notify();
                                        });
                                    })
                            })
                            .child(
                                div()
                                    .size(px(17.0))
                                    .rounded(px(5.0))
                                    .bg(if checked {
                                        pal.accent
                                    } else {
                                        gpui::transparent_black()
                                    })
                                    .border_1()
                                    .border_color(if checked {
                                        pal.accent
                                    } else {
                                        pal.border_strong
                                    })
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .flex_shrink_0()
                                    .when(checked, |el| {
                                        el.child(icon(IconKind::Check, 12.0, pal.accent_ink))
                                    }),
                            )
                            .child(av)
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .gap(px(2.0))
                                    .child(name_line)
                                    .child(
                                        div()
                                            .text_size(px(11.5))
                                            .text_color(if row.total_msgs == 0 {
                                                hex(0xf59e0b)
                                            } else {
                                                pal.muted
                                            })
                                            .truncate()
                                            .child(stat_line),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(4.0))
                                    .flex_shrink_0()
                                    .when(!row_is_group, |el| {
                                        el.child(
                                            div()
                                                .id(SharedString::from(format!("cm-info-{idx}")))
                                                .size(px(28.0))
                                                .rounded(px(7.0))
                                                .flex()
                                                .items_center()
                                                .justify_center()
                                                .cursor_pointer()
                                                .hover(move |s| s.bg(pal.surface3))
                                                .tooltip(move |w, cx| {
                                                    Tooltip::new(t(
                                                        lang,
                                                        "Xem thông tin",
                                                        "View info",
                                                    ))
                                                    .build(w, cx)
                                                })
                                                .on_click(move |_, _, cx| {
                                                    cx.stop_propagation();
                                                    social_actions::open_person_card(
                                                        st_info.clone(),
                                                        info_member.clone(),
                                                        cx,
                                                    );
                                                })
                                                .child(icon(IconKind::Info, 14.5, pal.muted)),
                                        )
                                    })
                                    .child(
                                        div()
                                            .id(SharedString::from(format!("cm-chat-{idx}")))
                                            .size(px(28.0))
                                            .rounded(px(7.0))
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .cursor_pointer()
                                            .hover(move |s| s.bg(pal.surface3))
                                            .tooltip(move |w, cx| {
                                                Tooltip::new(t(lang, "Mở hội thoại", "Open chat"))
                                                    .build(w, cx)
                                            })
                                            .on_click(move |_, _, cx| {
                                                cx.stop_propagation();
                                                st_chat.update(cx, |s, cx| {
                                                    s.contact_manager_open = None;
                                                    s.rail_tab = 0;
                                                    cx.notify();
                                                });
                                                chat_actions::select_thread(
                                                    st_chat.clone(),
                                                    rid_chat.clone(),
                                                    cx,
                                                );
                                            })
                                            .child(icon(IconKind::Chat, 14.5, pal.accent_fg)),
                                    ),
                            ),
                    )
                    .into_any_element()
            })
            .size_full();

            div()
                .id("cm-scroll-list")
                .flex_1()
                .min_h_0()
                .w_full()
                .overflow_hidden()
                .child(vlist)
                .into_any_element()
        };

        // --- Footer: Progress / Xác nhận / Nút hành động tuần tự ---
        let mut footer = div()
            .w_full()
            .px(px(16.0))
            .py(px(12.0))
            .rounded_b(px(15.0))
            .bg(pal.surface)
            .border_t_1()
            .border_color(pal.border)
            .flex()
            .flex_col()
            .gap(px(9.0));

        if let Some(prog) = self.progress.as_ref() {
            let pct = if prog.total > 0 {
                (prog.done as f32 / prog.total as f32).clamp(0.0, 1.0)
            } else {
                1.0
            };
            let fill_w = (modal_w - 40.0).max(200.0) * pct;
            let status_txt = if !prog.finished {
                format!(
                    "{} {}/{}: {}",
                    action_label(prog.action, lang),
                    prog.done + 1,
                    prog.total,
                    prog.current_name
                )
            } else if prog.cancelled {
                format!(
                    "{} ({} {} · {} {})",
                    t(lang, "Đã dừng giữa chừng", "Stopped"),
                    prog.ok,
                    t(lang, "thành công", "ok"),
                    prog.failed,
                    t(lang, "lỗi", "failed")
                )
            } else {
                format!(
                    "{} ({} {} · {} {})",
                    t(lang, "Hoàn tất xử lý tuần tự", "Batch completed"),
                    prog.ok,
                    t(lang, "thành công", "ok"),
                    prog.failed,
                    t(lang, "lỗi", "failed")
                )
            };

            let cancel_arc = self.cancel_flag.clone();
            footer = footer
                .child(
                    div()
                        .w_full()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(8.0))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_size(px(12.0))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(pal.text)
                                .truncate()
                                .child(status_txt),
                        )
                        .when(!prog.finished, |el| {
                            el.child(
                                div()
                                    .id("cm-stop-queue")
                                    .px(px(10.0))
                                    .py(px(4.0))
                                    .rounded(px(7.0))
                                    .bg(hexa(0xf05d67, 0.16))
                                    .text_size(px(11.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(pal.danger)
                                    .cursor_pointer()
                                    .hover(|s| s.bg(hexa(0xf05d67, 0.28)))
                                    .on_click(move |_, _, cx| {
                                        cx.stop_propagation();
                                        if let Some(c) = &cancel_arc {
                                            c.store(true, Ordering::SeqCst);
                                        }
                                    })
                                    .child(t(lang, "Dừng", "Stop")),
                            )
                        })
                        .when(prog.finished, |el| {
                            el.child(
                                div()
                                    .id("cm-clear-prog")
                                    .px(px(10.0))
                                    .py(px(4.0))
                                    .rounded(px(7.0))
                                    .bg(pal.surface2)
                                    .text_size(px(11.5))
                                    .text_color(pal.text2)
                                    .cursor_pointer()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.progress = None;
                                        cx.notify();
                                    }))
                                    .child(t(lang, "Ẩn thông báo", "Dismiss")),
                            )
                        }),
                )
                .child(
                    div()
                        .w_full()
                        .h(px(6.0))
                        .rounded_full()
                        .bg(pal.surface3)
                        .overflow_hidden()
                        .child(
                            div()
                                .h_full()
                                .w(px(fill_w))
                                .rounded_full()
                                .bg(if prog.failed > 0 && prog.finished {
                                    hex(0xf59e0b)
                                } else {
                                    pal.accent
                                }),
                        ),
                )
                .when(!prog.last_error.is_empty(), |el| {
                    el.child(
                        div()
                            .text_size(px(11.0))
                            .text_color(pal.danger)
                            .truncate()
                            .child(prog.last_error.clone()),
                    )
                });
        }

        if !busy {
            // Hàng tuỳ chọn an toàn
            let opt_check = |id: &'static str,
                             checked: bool,
                             label: &'static str,
                             on_toggle: Box<dyn Fn(&mut Self, &mut Context<Self>)>| {
                div()
                    .id(id)
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        on_toggle(this, cx);
                    }))
                    .child(
                        div()
                            .size(px(15.0))
                            .rounded(px(4.0))
                            .bg(if checked {
                                pal.accent
                            } else {
                                gpui::transparent_black()
                            })
                            .border_1()
                            .border_color(if checked {
                                pal.accent
                            } else {
                                pal.border_strong
                            })
                            .flex()
                            .items_center()
                            .justify_center()
                            .when(checked, |el| {
                                el.child(icon(IconKind::Check, 11.0, pal.accent_ink))
                            }),
                    )
                    .child(
                        div()
                            .text_size(px(11.5))
                            .text_color(pal.text2)
                            .child(label),
                    )
            };

            let mut opts_row = div().flex().items_center().flex_wrap().gap(px(14.0));
            if mode == 1 {
                opts_row = opts_row.child(opt_check(
                    "cm-opt-silent",
                    self.silent_leave,
                    t(lang, "Rời nhóm trong im lặng", "Leave silently"),
                    Box::new(|this, cx| {
                        this.silent_leave = !this.silent_leave;
                        cx.notify();
                    }),
                ));
            }
            opts_row = opts_row.child(opt_check(
                "cm-opt-delchat",
                self.also_delete_chat,
                t(lang, "Xoá luôn lịch sử hội thoại", "Also delete chat history"),
                Box::new(|this, cx| {
                    this.also_delete_chat = !this.also_delete_chat;
                    cx.notify();
                }),
            ));

            footer = footer.child(opts_row);

            // Hàng xác nhận hoặc nút thực thi
            if let Some(act) = self.pending_confirm {
                let targets: Vec<(String, String)> = all_rows
                    .iter()
                    .filter(|r| self.selected.contains(&r.id))
                    .map(|r| (r.id.clone(), r.name.clone()))
                    .collect();
                let cnt = targets.len();
                footer = footer.child(
                    div()
                        .w_full()
                        .px(px(10.0))
                        .py(px(8.0))
                        .rounded(px(10.0))
                        .bg(hexa(0xf05d67, if pal.is_dark { 0.14 } else { 0.08 }))
                        .border_1()
                        .border_color(hexa(0xf05d67, 0.35))
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(8.0))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_size(px(12.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(pal.danger)
                                .child(format!(
                                    "{} {} ({} mục) — xử lý tuần tự an toàn?",
                                    t(lang, "Xác nhận", "Confirm"),
                                    action_label(act, lang),
                                    cnt
                                )),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(6.0))
                                .child(
                                    div()
                                        .id("cm-confirm-cancel")
                                        .px(px(10.0))
                                        .py(px(5.0))
                                        .rounded(px(8.0))
                                        .bg(pal.surface)
                                        .border_1()
                                        .border_color(pal.border)
                                        .text_size(px(12.0))
                                        .text_color(pal.text2)
                                        .cursor_pointer()
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            cx.stop_propagation();
                                            this.pending_confirm = None;
                                            cx.notify();
                                        }))
                                        .child(t(lang, "Huỷ", "Cancel")),
                                )
                                .child(
                                    div()
                                        .id("cm-confirm-go")
                                        .px(px(12.0))
                                        .py(px(5.0))
                                        .rounded(px(8.0))
                                        .bg(pal.danger)
                                        .text_size(px(12.0))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(hex(0xffffff))
                                        .cursor_pointer()
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            cx.stop_propagation();
                                            this.start_sequential_queue(act, targets.clone(), cx);
                                        }))
                                        .child(t(lang, "Chắc chắn thực hiện", "Execute")),
                                ),
                        ),
                );
            } else {
                let primary_danger_act = if mode == 0 {
                    BatchAction::Unfriend
                } else {
                    BatchAction::LeaveGroups
                };
                let can_run = selected_count > 0;
                footer = footer.child(
                    div()
                        .w_full()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(8.0))
                        .child(
                            div()
                                .text_size(px(12.0))
                                .text_color(pal.muted)
                                .child(if selected_count > 0 {
                                    format!(
                                        "{} {} {}",
                                        t(lang, "Đã chọn", "Selected"),
                                        selected_count,
                                        if mode == 0 {
                                            t(lang, "người", "friends")
                                        } else {
                                            t(lang, "nhóm", "groups")
                                        }
                                    )
                                } else {
                                    t(
                                        lang,
                                        "Tick chọn các mục cần dọn để xử lý tuần tự",
                                        "Select items to process sequentially",
                                    )
                                    .to_string()
                                }),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(8.0))
                                .child(
                                    div()
                                        .id("cm-act-del-chat")
                                        .px(px(12.0))
                                        .py(px(7.0))
                                        .rounded(px(9.0))
                                        .bg(if can_run { pal.surface2 } else { pal.surface })
                                        .border_1()
                                        .border_color(if can_run {
                                            pal.border_strong
                                        } else {
                                            pal.border
                                        })
                                        .flex()
                                        .items_center()
                                        .gap(px(5.0))
                                        .text_size(px(12.0))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(if can_run { pal.text } else { pal.faint })
                                        .when(can_run, |el| {
                                            el.cursor_pointer()
                                                .hover(move |s| s.bg(pal.surface3))
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    cx.stop_propagation();
                                                    this.pending_confirm =
                                                        Some(BatchAction::DeleteChats);
                                                    cx.notify();
                                                }))
                                        })
                                        .child(icon(
                                            IconKind::Trash,
                                            13.5,
                                            if can_run { pal.text2 } else { pal.faint },
                                        ))
                                        .child(if selected_count > 0 {
                                            format!(
                                                "{} ({selected_count})",
                                                t(lang, "Xoá hội thoại", "Delete chats")
                                            )
                                        } else {
                                            t(lang, "Xoá hội thoại", "Delete chats").to_string()
                                        }),
                                )
                                .child(
                                    div()
                                        .id("cm-act-danger")
                                        .px(px(12.0))
                                        .py(px(7.0))
                                        .rounded(px(9.0))
                                        .bg(if can_run {
                                            hexa(0xf05d67, if pal.is_dark { 0.22 } else { 0.14 })
                                        } else {
                                            pal.surface
                                        })
                                        .border_1()
                                        .border_color(if can_run {
                                            hexa(0xf05d67, 0.42)
                                        } else {
                                            pal.border
                                        })
                                        .flex()
                                        .items_center()
                                        .gap(px(5.0))
                                        .text_size(px(12.0))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(if can_run { pal.danger } else { pal.faint })
                                        .when(can_run, |el| {
                                            el.cursor_pointer()
                                                .hover(|s| s.bg(hexa(0xf05d67, 0.26)))
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    cx.stop_propagation();
                                                    this.pending_confirm =
                                                        Some(primary_danger_act);
                                                    cx.notify();
                                                }))
                                        })
                                        .child(icon(
                                            IconKind::Logout,
                                            13.5,
                                            if can_run { pal.danger } else { pal.faint },
                                        ))
                                        .child(if selected_count > 0 {
                                            format!(
                                                "{} ({selected_count})",
                                                action_label(primary_danger_act, lang)
                                            )
                                        } else {
                                            action_label(primary_danger_act, lang).to_string()
                                        }),
                                ),
                        ),
                );
            }
        }

        // --- Backdrop + Modal Card ---
        div()
            .id("cm-backdrop")
            .occlude()
            .absolute()
            .inset_0()
            .bg(hexa(0x020617, 0.56))
            .flex()
            .items_center()
            .justify_center()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(|this, _, _, cx| {
                cx.stop_propagation();
                this.close(cx);
            }))
            .child(
                div()
                    .id("cm-card")
                    .w(px(modal_w))
                    .h(px(modal_h))
                    .rounded(px(16.0))
                    .bg(pal.bg2)
                    .border_1()
                    .border_color(pal.border_strong)
                    .shadow_lg()
                    .overflow_hidden()
                    .flex()
                    .flex_col()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(|_, _, cx| cx.stop_propagation())
                    .child(header)
                    .child(controls)
                    .child(body)
                    .child(footer),
            )
            .into_any_element()
    }
}

pub fn render_contact_manager_modal(view: &Entity<ContactManagerModalView>) -> AnyElement {
    view.clone().into_any_element()
}
