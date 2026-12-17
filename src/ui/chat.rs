//! Khung hội thoại trung tâm (`ChatPaneView`) thuần GPUI:
//! - Màn hình trống (logo Zalux + lời chào song ngữ) khi chưa chọn hội thoại.
//! - Header hội thoại: avatar + tên + trạng thái (online / last seen / đang nhập / sĩ số nhóm),
//!   nút Gọi thoại, Gọi video, Tìm trong hội thoại, Bật/tắt Panel Thông tin, Menu hội thoại (`⋮`).
//! - Thanh tìm kiếm trong hội thoại (`chat_search_open`) với `gpui_component::input::Input`,
//!   bộ đếm kết quả, nút Lên/Xuống, danh sách kết quả khớp nhảy tới tin gốc.
//! - Thanh tin ghim (`PinnedBar`) có carousel Trước/Sau, danh sách mở rộng, Bỏ ghim & Ẩn thanh ghim.
//! - Dòng tin nhắn dựng từ `crate::ui::rows::build_rows` + `crate::ui::bubbles::render_message_row`,
//!   nút "Tải tin cũ hơn", tiến trình upload, chỉ báo "đang nhập…", nút nổi "Xuống cuối" kèm badge
//!   chưa đọc, khe gắn Picker nổi và thanh hành động Chọn nhiều tin (`MultiSelectBar`).
//! - Menu hội thoại (`ChatMenu`): Ghim/Bỏ ghim, Tắt/Bật thông báo, Ẩn/Bỏ ẩn hội thoại,
//!   Tạo bình chọn (nhóm), Tìm kiếm, Thông tin hội thoại, Làm mới tin nhắn.

use std::cell::Cell;
use std::rc::Rc;
use std::time::Duration;

use gpui::prelude::*;
use crate::ui::zoom::{logical, px};
use gpui::{
    AnimationExt as _, AnyElement, App, Context, ElementId, Entity, ExternalPaths, Focusable,
    FollowMode, FontWeight, ImageSource, ListAlignment, ListOffset, ListScrollEvent, ListState,
    MouseButton, ObjectFit, Render, SharedString, Subscription, Window, canvas, div, img, list,
};
use gpui_component::Sizable;
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::scroll::{Scrollbar, ScrollbarMode};
use gpui_component::tooltip::Tooltip;

use crate::api;
use crate::app::{
    AppEvent, AppStore, MsgPreviewModalState, SideCtxMenu, SideCtxTarget, call_actions,
    chat_actions, media_actions, media_cache, social_actions,
};
use crate::i18n::{Lang, t};
use crate::ui::bubbles::active_upload;
use crate::ui::common::{
    fmt_rel_time, fmt_time, icon_btn, now_ms, presence_text, render_avatar, render_group_avatar,
    render_inline_preview_text, render_picker_sticker_img,
};
use crate::ui::icons::{IconKind, icon};
use crate::ui::rich::{ensure_greeting_stickers, extract_first_url};
use crate::ui::rows::{Row, build_rows};
use crate::ui::theme::{Palette, hex, hexa, palette};

#[allow(unused_imports)]
pub use crate::ui::bubbles::recalled_orig_text;
#[allow(unused_imports)]
pub use crate::ui::reaction::QUICK_REACTIONS;

#[derive(Clone)]
enum ChatListEntry {
    TopPad,
    LoadOlder,
    GroupGreeting,
    Empty,
    Row(Row),
    Upload { done: i64, tot: i64 },
    BottomPad,
}

/// View trung tâm của khung hội thoại (GPUI Entity).
pub struct ChatPaneView {
    store: Entity<AppStore>,
    chat_search_input: Entity<InputState>,
    list_state: ListState,
    search_list_open: bool,
    last_chat_search_query: String,
    pinned_expanded: bool,
    last_search_open: bool,
    last_active_tid: Option<String>,
    /// Theo dõi danh sách mục ảo hoá frame trước để `splice` mượt khi chèn tin cũ lên đầu.
    prev_entry_count: usize,
    prev_has_older: bool,
    prev_has_greeting: bool,
    prev_first_msg_id: String,
    /// Bộ nhớ đệm danh sách mục đã gộp (`build_rows`) để tránh tính lại mỗi frame khi cuộn 120Hz+.
    cached_entries_key: (
        String,
        usize,
        u64,
        String,
        String,
        bool,
        bool,
        bool,
        bool,
        usize,
        Option<(i64, i64)>,
    ),
    cached_entries: Rc<Vec<ChatListEntry>>,
    /// Đánh dấu người dùng đang cuộn lên trên (dùng hiển thị FAB "Xuống cuối").
    is_scrolled_up: bool,
    /// Khoảng mục đang hiển thị gần nhất để xoá hover tin nhắn ngay khi kéo thanh cuộn / dịch chuyển danh sách.
    last_scroll_sig: Option<(usize, usize, bool)>,
    /// Mốc `store.scroll_seq` đã áp dụng xuống cuối sau khi `list_state` splice xong.
    last_scroll_seq: u64,
    /// Chiều cao thực tế của thanh đáy (Composer / Multi-select bar) đo được ở frame gần nhất
    /// để `stream_stage` trượt chìm mượt vào sau chatbox và `BottomPad` / FAB / Picker tự căn theo.
    composer_height: Rc<Cell<f32>>,
    _subscriptions: Vec<Subscription>,
}

impl ChatPaneView {
    pub fn new(store: Entity<AppStore>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let lang = store.read(cx).lang();
        let placeholder = t(
            lang,
            "Tìm tin nhắn trong hội thoại này…",
            "Search messages in this conversation…",
        );
        let chat_search_input = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder));

        // Virtualized variable-height chat list neo đáy tự nhiên (`ListAlignment::Bottom` + `FollowMode::Tail`).
        let list_state = ListState::new(0, ListAlignment::Bottom, px(320.0));
        list_state.set_follow_mode(FollowMode::Tail);

        let st_scroll = store.clone();
        let weak_self = cx.entity().downgrade();
        list_state.set_scroll_handler(move |ev: &ListScrollEvent, _window, cx| {
            let near_bottom = ev.is_following_tail || !ev.is_scrolled;
            let should_load_older = !near_bottom && ev.visible_range.start <= 2 && ev.count >= 10;

            let _ = weak_self.update(cx, |this, cx| {
                let sig = (ev.visible_range.start, ev.visible_range.end, ev.is_scrolled);
                if this.last_scroll_sig != Some(sig) {
                    this.last_scroll_sig = Some(sig);
                    crate::ui::bubbles::clear_msg_hover(&st_scroll, cx);
                }
                if this.is_scrolled_up != !near_bottom {
                    this.is_scrolled_up = !near_bottom;
                    cx.notify();
                }
            });

            if should_load_older {
                let can_load = {
                    let s = st_scroll.read(cx);
                    s.has_older && !s.load_older_busy && !s.loading_chat && s.messages.len() >= 10
                };
                if can_load {
                    chat_actions::load_older(st_scroll.clone(), cx);
                }
            }

            let mut should_load_newer = false;
            let (trimmed, returned_bottom) = st_scroll.update(cx, |s, cx| {
                if s.has_newer {
                    let near_bottom_edge =
                        near_bottom || (ev.count >= 10 && ev.visible_range.end + 2 >= ev.count);
                    if near_bottom_edge
                        && !s.load_newer_busy
                        && !s.loading_chat
                        && !s.messages.is_empty()
                    {
                        should_load_newer = true;
                    }
                    if s.at_bottom {
                        s.at_bottom = false;
                        cx.notify();
                    }
                    return (false, false);
                }
                let was_away = !s.at_bottom;
                let mut changed =
                    s.at_bottom != near_bottom || (near_bottom && s.unread_below > 0);
                let mut trimmed = false;
                s.at_bottom = near_bottom;
                if near_bottom {
                    s.unread_below = 0;
                    if was_away
                        && crate::app::chat_actions::trim_messages_vec_to_window(&mut s.messages)
                    {
                        s.has_older = true;
                        changed = true;
                        trimmed = true;
                    }
                }
                if changed {
                    cx.notify();
                }
                (trimmed, near_bottom && was_away)
            });

            if should_load_newer {
                chat_actions::load_newer(st_scroll.clone(), cx);
            }

            if returned_bottom {
                chat_actions::mark_active_read_now(st_scroll.clone(), cx);
            }
            if trimmed {
                // TUYỆT ĐỐI không gọi `list_state.set_follow_mode` / `scroll_to_end` đồng bộ
                // bên trong `set_scroll_handler` vì GPUI `List` đang giữ borrow `RefCell` trên
                // `ListState` → sẽ panic `RefCell already borrowed` tại `list.rs:595`.
                let weak_defer = weak_self.clone();
                cx.defer(move |cx| {
                    let _ = weak_defer.update(cx, |this, cx| {
                        this.list_state.set_follow_mode(FollowMode::Tail);
                        this.list_state.scroll_to_end();
                        cx.notify();
                    });
                });
            }
        });

        let mut subscriptions = Vec::new();

        // Đồng bộ ô tìm kiếm trong hội thoại -> chat_actions::run_chat_search / chat_search_step
        let sub_input = cx.subscribe_in(
            &chat_search_input,
            window,
            |this, input, event: &InputEvent, _window, cx| match event {
                InputEvent::Change => {
                    let q = input.read(cx).value().to_string();
                    if q != this.last_chat_search_query {
                        this.last_chat_search_query = q.clone();
                        this.search_list_open = !q.trim().is_empty();
                        chat_actions::run_chat_search(this.store.clone(), q, cx);
                    }
                }
                InputEvent::PressEnter { shift, .. } => {
                    let delta = if *shift { -1 } else { 1 };
                    chat_actions::chat_search_step(this.store.clone(), delta, cx);
                }
                _ => {}
            },
        );
        subscriptions.push(sub_input);
        subscriptions.push(cx.observe(&chat_search_input, |this, input, cx| {
            let q = input.read(cx).value().to_string();
            if q != this.last_chat_search_query {
                this.last_chat_search_query = q.clone();
                this.search_list_open = !q.trim().is_empty();
                chat_actions::run_chat_search(this.store.clone(), q, cx);
            }
        }));

        // Phản ứng với sự kiện cuộn & cập nhật từ AppStore
        let sub_store_events = cx.subscribe(&store, |this, store, event: &AppEvent, cx| match event {
            AppEvent::ScrollChatBottom => {
                this.is_scrolled_up = false;
                this.list_state.set_follow_mode(FollowMode::Tail);
                this.list_state.scroll_to_end();
                cx.notify();
            }
            AppEvent::ScrollChatToIndex(msg_idx) => {
                let (has_older, rows) = {
                    let s = store.read(cx);
                    let is_group = s.active_thread().map(|th| th.group).unwrap_or(false);
                    (s.has_older, build_rows(&s.messages, is_group))
                };
                if let Some(pos) = rows.iter().position(|r| match r {
                    Row::Msg { idx, run, .. } => *idx == *msg_idx || run.contains(msg_idx),
                    _ => false,
                }) {
                    // +1 cho TopPad, +1 nữa nếu có nút LoadOlder phía trên
                    let target_ix = 1 + usize::from(has_older) + pos;
                    this.list_state.pause_following_tail();
                    this.list_state.scroll_to_reveal_item(target_ix);
                }
                cx.notify();
            }
            AppEvent::ZoomChanged => this.list_state.remeasure(),
            AppEvent::StateChanged => {
                cx.notify();
            }
            _ => {}
        });
        subscriptions.push(sub_store_events);

        let sub_observe = cx.observe(&store, |_, _, cx| {
            cx.notify();
        });
        subscriptions.push(sub_observe);

        Self {
            store,
            chat_search_input,
            list_state,
            search_list_open: false,
            last_chat_search_query: String::new(),
            pinned_expanded: false,
            last_search_open: false,
            last_active_tid: None,
            prev_entry_count: 0,
            prev_has_older: false,
            prev_has_greeting: false,
            prev_first_msg_id: String::new(),
            cached_entries_key: (
                String::new(),
                0,
                0,
                String::new(),
                String::new(),
                false,
                false,
                false,
                false,
                0,
                None,
            ),
            cached_entries: Rc::new(Vec::new()),
            is_scrolled_up: false,
            last_scroll_sig: None,
            last_scroll_seq: 0,
            composer_height: Rc::new(Cell::new(102.0)),
            _subscriptions: subscriptions,
        }
    }

    fn sync_local_ui_state(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let (active, search_open) = {
            let s = self.store.read(cx);
            (s.active.clone(), s.chat_search_open)
        };
        let thread_switched = active != self.last_active_tid;
        if thread_switched {
            self.last_active_tid = active;
            self.pinned_expanded = false;
            self.search_list_open = false;
            self.last_chat_search_query.clear();
            self.is_scrolled_up = false;
            self.prev_entry_count = 0;
            self.prev_has_older = false;
            self.prev_has_greeting = false;
            self.prev_first_msg_id.clear();
            if !self.chat_search_input.read(cx).value().is_empty() {
                self.chat_search_input.update(cx, |inp, cx| {
                    inp.set_value("", window, cx);
                });
            }
        }
        if search_open && !self.last_search_open {
            let fh = self.chat_search_input.focus_handle(cx);
            window.focus(&fh, cx);
        } else if !search_open && self.last_search_open {
            self.search_list_open = false;
            if !self.chat_search_input.read(cx).value().is_empty() {
                self.chat_search_input.update(cx, |inp, cx| {
                    inp.set_value("", window, cx);
                });
            }
        }
        self.last_search_open = search_open;
        thread_switched
    }

    /// Dựng toàn bộ khung hội thoại, nhận khe `composer` và khe `picker` nổi phía trên composer.
    pub fn render_pane(
        &mut self,
        composer: AnyElement,
        picker: Option<AnyElement>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let thread_switched = self.sync_local_ui_state(window, cx);

        let (
            lang,
            pal,
            active_tid,
            active_thread,
            loading_chat,
            has_older,
            has_newer,
            load_older_busy,
            chat_search_open,
            chat_menu_open,
            show_info,
            pinned,
            pinned_hidden,
            pinned_index,
            select_mode,
            typing,
            upload_pair,
            unread_below,
            at_bottom_store,
            member_total,
            msg_count,
            first_msg_id,
        ) = {
            let s = self.store.read(cx);
            let pal = palette(&s.shell_settings.theme);
            let th = s.active_thread().cloned();
            let tid = s.active.clone();
            let typing = s.typing_until > now_ms() as u64;
            let member_total = {
                let th_m = th.as_ref().map(|x| x.member).unwrap_or(0);
                let gi_m = if tid.as_deref() == Some(s.group_info.id.as_str()) {
                    s.group_info.total
                } else {
                    0
                };
                gi_m.max(th_m)
            };
            let first_msg_id = s
                .messages
                .first()
                .map(|m| format!("{}:{}:{}", m.id, m.cli_id, m.ts))
                .unwrap_or_default();
            (
                s.lang(),
                pal,
                tid,
                th,
                s.loading_chat,
                s.has_older,
                s.has_newer,
                s.load_older_busy,
                s.chat_search_open,
                s.chat_menu,
                s.show_info,
                s.pinned.clone(),
                s.pinned_hidden,
                s.pinned_index,
                s.select_mode,
                typing,
                active_upload(s),
                s.unread_below,
                s.at_bottom,
                member_total,
                s.messages.len(),
                first_msg_id,
            )
        };

        // 1. Trạng thái trống (chưa chọn hội thoại)
        let Some(tid) = active_tid else {
            let show_open_btn = {
                let s = self.store.read(cx);
                s.compact_layout || s.desktop_sidebar_collapsed
            };
            return render_empty_pane(&self.store, show_open_btn, lang, pal);
        };

        let is_group = active_thread.as_ref().map(|x| x.group).unwrap_or(false);
        let is_oa = active_thread.as_ref().map(|x| x.oa).unwrap_or(false);
        let is_cloud = active_thread.as_ref().map(|x| x.cloud).unwrap_or(false);

        // 2. Header hội thoại
        let header = self.render_header(
            &tid,
            active_thread.as_ref(),
            is_group,
            is_oa,
            is_cloud,
            typing,
            member_total,
            loading_chat,
            chat_search_open,
            chat_menu_open,
            show_info,
            lang,
            pal,
            cx,
        );

        // 3. Thanh tìm kiếm trong hội thoại
        let search_bar = if chat_search_open {
            Some(self.render_search_bar(lang, pal, cx))
        } else {
            None
        };

        // 4. Thanh tin ghim (1 dòng gọn + dropdown nổi phủ trên stream_stage, KHÔNG đẩy khung chat)
        let (pinned_bar, pinned_dropdown) = if !pinned.is_empty() && !pinned_hidden {
            let (bar, drop) = self.render_pinned_bar(&pinned, pinned_index, lang, pal, cx);
            (Some(bar), drop)
        } else {
            (None, None)
        };

        // 5. Danh sách tin nhắn ảo hoá GPUI (`gpui::list` + `ListAlignment::Bottom` + `FollowMode::Tail`)
        // Dùng cache theo khoá `(tid, len, first_id, last_id, ...)` để cuộn 120Hz+ không chạy lại `build_rows`.
        let (last_msg_id, messages_rev, scroll_seq) = {
            let s = self.store.read(cx);
            let lid = s
                .messages
                .last()
                .map(|m| {
                    format!(
                        "{}:{}:{}:{}:{}:{}:{}",
                        m.id, m.cli_id, m.ts, m.kind, m.pending, m.delivered, m.seen
                    )
                })
                .unwrap_or_default();
            (lid, s.messages_rev, s.scroll_seq)
        };
        let (has_created_card_now, hydrated_sys_count) = {
            let s = self.store.read(cx);
            let mut has_created = false;
            let mut sys_count = 0usize;
            for m in &s.messages {
                let hydrated = m
                    .rich
                    .as_ref()
                    .and_then(|r| crate::ui::rich::peek_hydrated_rich_for_msg(m, r));
                if let Some(gk) = crate::ui::rows::detect_group_system_kind_with_rich(
                    m,
                    hydrated.as_ref(),
                    is_group,
                    lang,
                ) {
                    sys_count += 1;
                    if matches!(gk, crate::ui::rows::GroupSystemKind::GroupCreated) {
                        has_created = true;
                    }
                }
            }
            (is_group && has_created, sys_count)
        };
        let has_greeting_now =
            !has_older && is_group && !loading_chat && !has_created_card_now && msg_count <= 20;
        let cache_key = (
            tid.clone(),
            msg_count,
            messages_rev,
            first_msg_id.clone(),
            last_msg_id,
            is_group,
            has_older,
            loading_chat,
            has_created_card_now,
            hydrated_sys_count,
            upload_pair,
        );
        let entries_rebuilt = self.cached_entries_key != cache_key;
        if entries_rebuilt {
            let rows = {
                let s = self.store.read(cx);
                build_rows(&s.messages, is_group)
            };
            let mut entries: Vec<ChatListEntry> = Vec::with_capacity(rows.len() + 5);
            entries.push(ChatListEntry::TopPad);
            if has_older {
                entries.push(ChatListEntry::LoadOlder);
            } else if has_greeting_now {
                entries.push(ChatListEntry::GroupGreeting);
            }
            if rows.is_empty() {
                if !is_group || loading_chat {
                    entries.push(ChatListEntry::Empty);
                }
            } else {
                for r in rows {
                    entries.push(ChatListEntry::Row(r));
                }
            }
            if let Some((done, tot)) = upload_pair {
                entries.push(ChatListEntry::Upload { done, tot });
            }
            entries.push(ChatListEntry::BottomPad);
            self.cached_entries = Rc::new(entries);
            self.cached_entries_key = cache_key;
        }

        // Đồng bộ `ListState` theo sự kiện đổi hội thoại / chèn tin cũ lên đầu / thêm tin mới.
        let total_entries = self.cached_entries.len();
        let old_len = self.list_state.item_count();
        let prepended_older = !thread_switched
            && !first_msg_id.is_empty()
            && !self.prev_first_msg_id.is_empty()
            && first_msg_id != self.prev_first_msg_id
            && total_entries > old_len
            && old_len > 0;
        let dropped_top_greeting = !thread_switched
            && !prepended_older
            && self.prev_has_greeting
            && !has_greeting_now
            && old_len == total_entries + 1;

        if thread_switched || (self.prev_entry_count <= 3 && msg_count > 0 && at_bottom_store) {
            self.list_state.reset(total_entries);
            self.list_state.set_follow_mode(FollowMode::Tail);
            self.list_state.scroll_to_end();
            self.is_scrolled_up = false;
        } else if dropped_top_greeting {
            // `GroupGreeting` nằm cố định ở index 1 (ngay sau `TopPad`): splice đúng `1..2`
            // thay vì cắt ở đuôi để không làm lệch cache chiều cao các hàng phía dưới.
            self.list_state.splice(1..2, 0);
        } else if prepended_older {
            // Chèn tin cũ lên đầu danh sách: nếu đang neo ở đáy (`is_following_tail()`) thì giữ nguyên
            // ở cuối khung chat thay vì giật ngược lên đầu; chỉ neo lại `prev_first_msg_id` khi người
            // dùng thực sự đang cuộn lên trên để tải thêm tin cũ.
            let was_following = self.list_state.is_following_tail();
            let (insert_at, added) = if self.prev_has_older == has_older {
                let ins = 1 + usize::from(has_older);
                let add = total_entries - old_len;
                self.list_state.splice(ins..ins, add);
                (ins, add)
            } else if self.prev_has_older && !has_older {
                let add = total_entries + 1 - old_len;
                self.list_state.splice(1..2, add);
                (1, add)
            } else {
                let add = total_entries - old_len;
                self.list_state.splice(1..1, add);
                (1, add)
            };
            if was_following {
                self.list_state.set_follow_mode(FollowMode::Tail);
                self.list_state.scroll_to_end();
            } else {
                let prev_id = self.prev_first_msg_id.as_str();
                let prev_msg_idx = {
                    let s = self.store.read(cx);
                    s.messages.iter().position(|m| {
                        let key = if !m.id.is_empty() {
                            m.id.as_str()
                        } else {
                            m.cli_id.as_str()
                        };
                        key == prev_id
                    })
                };
                let anchor_ix = prev_msg_idx
                    .and_then(|target_idx| {
                        self.cached_entries.iter().position(|entry| match entry {
                            ChatListEntry::Row(Row::Msg { idx, run, .. }) => {
                                *idx == target_idx || run.contains(&target_idx)
                            }
                            _ => false,
                        })
                    })
                    .unwrap_or_else(|| (insert_at + added).min(total_entries.saturating_sub(1)));
                self.list_state.scroll_to(ListOffset {
                    item_ix: anchor_ix,
                    offset_in_item: px(0.0),
                });
            }
        } else if total_entries != old_len {
            if self.list_state.is_following_tail() {
                self.list_state.splice(0..old_len, total_entries);
                self.list_state.set_follow_mode(FollowMode::Tail);
                self.list_state.scroll_to_end();
            } else if total_entries > old_len && old_len > 0 {
                // Đang đọc ở trên và có tin mới ở đáy: chỉ cập nhật phần đuôi, không giật vị trí cuộn.
                let tail_start = old_len.saturating_sub(1);
                let new_tail = total_entries - tail_start;
                self.list_state.splice(tail_start..old_len, new_tail);
            } else {
                self.list_state.splice(total_entries..old_len, 0);
            }
        } else if entries_rebuilt && old_len > 0 {
            // Cùng số lượng dòng nhưng nội dung/trạng thái tin nhắn đổi (vd pending -> real ID,
            // delivered/seen, hoặc mở menu chuột phải khi đồng bộ nền): dùng `remeasure_items`
            // thay vì `splice(0..old_len)` để KHÔNG xoá `logical_scroll_top` gây giật lên đầu khung chat.
            let was_following = self.list_state.is_following_tail();
            self.list_state.remeasure_items(0..old_len);
            if was_following {
                self.list_state.set_follow_mode(FollowMode::Tail);
                self.list_state.scroll_to_end();
            }
        }
        if scroll_seq != self.last_scroll_seq {
            self.last_scroll_seq = scroll_seq;
            self.is_scrolled_up = false;
            self.list_state.set_follow_mode(FollowMode::Tail);
            self.list_state.scroll_to_end();
        }
        self.prev_entry_count = total_entries;
        self.prev_has_older = has_older;
        self.prev_has_greeting = has_greeting_now;
        self.prev_first_msg_id = first_msg_id;

        // Chiều cao thanh đáy hiện tại để `BottomPad`, thanh cuộn và overlay nằm đúng phía trên chatbox.
        let bottom_clip_inset = if select_mode { 0.0_f32 } else { 28.0_f32 };
        let composer_h = self.composer_height.get().max(48.0);
        let overlay_bottom_offset = (composer_h - bottom_clip_inset).max(0.0);

        let entries_rc = self.cached_entries.clone();
        let store_item = self.store.clone();
        let bottom_pad_h = overlay_bottom_offset + 12.0;
        let msg_list = list(self.list_state.clone(), move |ix, window, cx| {
            let Some(entry) = entries_rc.get(ix) else {
                return div().into_any_element();
            };
            match entry {
                ChatListEntry::TopPad => div().w_full().h(px(12.0)).into_any_element(),
                ChatListEntry::BottomPad => div().w_full().h(px(bottom_pad_h)).into_any_element(),
                ChatListEntry::LoadOlder => {
                    let st_older = store_item.clone();
                    let older_label = if load_older_busy {
                        t(lang, "Đang tải tin cũ hơn…", "Loading older messages…")
                    } else {
                        t(lang, "Tải tin nhắn cũ hơn", "Load older messages")
                    };
                    div()
                        .w_full()
                        .py(px(8.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(
                            div()
                                .id("chat-load-older")
                                .px(px(14.0))
                                .py(px(5.5))
                                .rounded_full()
                                .bg(pal.surface2)
                                .border_1()
                                .border_color(pal.border)
                                .text_size(px(12.0))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(if load_older_busy {
                                    pal.muted
                                } else {
                                    pal.accent_fg
                                })
                                .when(!load_older_busy, |el| {
                                    el.cursor_pointer()
                                        .hover(move |s| s.bg(pal.surface3))
                                        .on_click(move |_, _, cx| {
                                            cx.stop_propagation();
                                            chat_actions::load_older(st_older.clone(), cx);
                                        })
                                })
                                .child(older_label),
                        )
                        .into_any_element()
                }
                ChatListEntry::GroupGreeting => {
                    render_group_greeting_card(&store_item, "top", pal, lang, cx)
                }
                ChatListEntry::Empty => {
                    let empty_msg = if loading_chat {
                        t(lang, "Đang tải tin nhắn…", "Loading messages…")
                    } else {
                        t(lang, "Chưa có tin nhắn nào", "No messages yet")
                    };
                    div()
                        .w_full()
                        .py(px(48.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_size(px(13.0))
                        .text_color(pal.muted)
                        .child(empty_msg)
                        .into_any_element()
                }
                ChatListEntry::Row(r) => crate::ui::bubbles::render_message_row(
                    &store_item,
                    r,
                    is_group,
                    pal,
                    window,
                    cx,
                ),
                ChatListEntry::Upload { done, tot } => {
                    let pct = if *tot > 0 {
                        ((*done * 100) / *tot).clamp(0, 100)
                    } else {
                        0
                    };
                    let fill_w = (220.0 * (pct as f32 / 100.0)).clamp(4.0, 220.0);
                    div()
                        .w_full()
                        .px(px(16.0))
                        .py(px(6.0))
                        .flex()
                        .justify_end()
                        .child(
                            div()
                                .w(px(244.0))
                                .p(px(9.0))
                                .rounded(px(11.0))
                                .bg(pal.surface)
                                .border_1()
                                .border_color(pal.border_strong)
                                .flex()
                                .flex_col()
                                .gap(px(5.0))
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .justify_between()
                                        .text_size(px(11.5))
                                        .text_color(pal.text2)
                                        .child(t(lang, "Đang tải tệp lên…", "Uploading file…"))
                                        .child(format!("{pct}%")),
                                )
                                .child(
                                    div()
                                        .w(px(220.0))
                                        .h(px(5.0))
                                        .rounded_full()
                                        .bg(pal.surface3)
                                        .overflow_hidden()
                                        .child(
                                            div()
                                                .h_full()
                                                .w(px(fill_w))
                                                .rounded_full()
                                                .bg(pal.accent),
                                        ),
                                ),
                        )
                        .into_any_element()
                }
            }
        })
        .w_full()
        .h_full();

        let show_jump_bottom =
            (self.is_scrolled_up || !at_bottom_store || unread_below > 0 || has_newer)
                && msg_count > 0;

        let thumb_bg = if pal.is_dark {
            hexa(0x94a3b8, 0.34)
        } else {
            hexa(0x64748b, 0.32)
        };
        let thumb_hover = if pal.is_dark {
            hexa(0xcbd5e1, 0.56)
        } else {
            hexa(0x475569, 0.52)
        };
        let thumb_active = if pal.is_dark {
            hexa(0xe2e8f0, 0.72)
        } else {
            hexa(0x334155, 0.68)
        };
        let chat_scrollbar = Scrollbar::vertical(&self.list_state)
            .id("chat-msg-scrollbar")
            .mode(ScrollbarMode::Always)
            .styles(move |styles| {
                styles
                    .track(|s| s.bg(gpui::transparent_black()))
                    .thumb(move |s| s.bg(thumb_bg))
                    .thumb_hover(move |s| s.bg(thumb_hover))
                    .thumb_active(move |s| s.bg(thumb_active))
            });

        let st_wheel = self.store.clone();
        let mut stream_stage = div()
            .id("chat-stream-stage")
            .absolute()
            .top_0()
            .left_0()
            .right_0()
            .bottom(px(bottom_clip_inset))
            .overflow_hidden()
            .on_scroll(move |_, _, cx| {
                crate::ui::bubbles::clear_msg_hover(&st_wheel, cx);
            })
            .child(msg_list)
            .child(
                div()
                    .absolute()
                    .top_0()
                    .right_0()
                    .bottom(px(overlay_bottom_offset + 4.0))
                    .w(px(12.0))
                    .child(chat_scrollbar),
            );

        // Dropdown tin ghim mở rộng nổi phủ trên khung chat (không đẩy danh sách tin nhắn xuống).
        if let Some(drop_el) = pinned_dropdown {
            stream_stage = stream_stage.child(drop_el);
        }

        // Nút nổi "Xuống tin mới nhất" kèm badge `unread_below`
        if show_jump_bottom {
            stream_stage = stream_stage.child(
                div()
                    .id("chat-to-bottom-fab")
                    .absolute()
                    .right(px(16.0))
                    .bottom(px(overlay_bottom_offset + 12.0))
                    .h(px(36.0))
                    .px(px(11.0))
                    .rounded_full()
                    .bg(pal.surface)
                    .border_1()
                    .border_color(pal.border_strong)
                    .shadow_lg()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .cursor_pointer()
                    .hover(move |s| s.bg(pal.surface2))
                    .on_click(cx.listener(|this, _, _, cx| {
                        cx.stop_propagation();
                        this.is_scrolled_up = false;
                        if this.store.read(cx).has_newer {
                            this.list_state.set_follow_mode(FollowMode::Tail);
                            chat_actions::jump_to_latest(this.store.clone(), cx);
                            this.list_state.scroll_to_end();
                            cx.notify();
                            return;
                        }
                        this.store.update(cx, |s, cx| {
                            s.at_bottom = true;
                            s.unread_below = 0;
                            if crate::app::chat_actions::trim_messages_vec_to_window(&mut s.messages)
                            {
                                s.has_older = true;
                            }
                            s.scroll_seq = s.scroll_seq.wrapping_add(1);
                            cx.notify();
                        });
                        chat_actions::mark_active_read_now(this.store.clone(), cx);
                        this.list_state.set_follow_mode(FollowMode::Tail);
                        this.list_state.scroll_to_end();
                        cx.notify();
                    }))
                    .when(has_newer && unread_below == 0, |el| {
                        el.child(
                            div()
                                .text_size(px(11.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(pal.text)
                                .child(crate::i18n::t(lang, "Mới nhất", "Latest")),
                        )
                    })
                    .when(unread_below > 0, |el| {
                        el.child(
                            div()
                                .px(px(6.0))
                                .py(px(1.5))
                                .rounded_full()
                                .bg(pal.accent)
                                .text_size(px(10.5))
                                .font_weight(FontWeight::BOLD)
                                .text_color(pal.accent_ink)
                                .child(if unread_below > 99 {
                                    "99+".to_string()
                                } else {
                                    unread_below.to_string()
                                }),
                        )
                    })
                    .child(icon(IconKind::ChevronDown, 16.0, pal.text)),
            );
        }

        // Chỉ báo đối phương đang soạn tin nổi tuyệt đối ngay trên ô nhập — KHÔNG tạo lớp nền đẩy tin nhắn lên.
        if typing {
            let typing_title = active_thread
                .as_ref()
                .map(|x| x.name.clone())
                .filter(|s| !s.is_empty())
                .unwrap_or_default();
            if !typing_title.is_empty() {
                let typing_text = if lang.is_en() {
                    format!("{typing_title} is typing")
                } else {
                    format!("{typing_title} đang soạn tin")
                };
                let dot_color = pal.accent2;
                let make_dot = |idx: usize, phase_shift: f32| {
                    div()
                        .size(px(5.0))
                        .rounded_full()
                        .bg(dot_color)
                        .with_animation(
                            SharedString::from(format!("chat-typing-dot-{idx}")),
                            gpui::Animation::new(Duration::from_millis(1050)).repeat(),
                            move |el, delta| {
                                let t_phase = (delta - phase_shift).rem_euclid(1.0);
                                let wave = if t_phase < 0.45 {
                                    (t_phase / 0.45 * std::f32::consts::PI).sin()
                                } else {
                                    0.0
                                };
                                el.mb(px(wave * 3.5)).opacity(0.32 + 0.68 * wave)
                            },
                        )
                };
                stream_stage = stream_stage.child(
                    div()
                        .id("chat-typing-floating")
                        .absolute()
                        .left(px(16.0))
                        .bottom(px(overlay_bottom_offset + 8.0))
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .px(px(12.0))
                        .py(px(5.0))
                        .rounded_full()
                        .bg(pal.glass)
                        .border_1()
                        .border_color(pal.border_strong)
                        .shadow(vec![gpui::BoxShadow {
                            color: hexa(0x000000, if pal.is_dark { 0.34 } else { 0.12 }),
                            offset: gpui::point(px(0.0), px(4.0)),
                            blur_radius: px(14.0),
                            spread_radius: px(0.0),
                            inset: false,
                        }])
                        .child(
                            div()
                                .flex()
                                .items_end()
                                .gap(px(3.0))
                                .h(px(10.0))
                                .child(make_dot(0, 0.0))
                                .child(make_dot(1, 0.16))
                                .child(make_dot(2, 0.32)),
                        )
                        .child(
                            div()
                                .text_size(px(11.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(pal.accent_fg)
                                .child(typing_text),
                        )
                        .with_animation(
                            "chat-typing-pill-enter",
                            gpui::Animation::new(Duration::from_millis(160))
                                .with_easing(gpui::ease_out_quint()),
                            |el, delta| el.opacity(0.2 + 0.8 * delta).mb(px(-(1.0 - delta) * 4.0)),
                        ),
                );
            }
        }

        // Khe Picker (Sticker / Emoji / GIF) nổi ngay phía trên Composer — bọc `deferred(20)`
        // để luôn vẽ phía trên nút tim thả cảm xúc nhanh (`deferred(8)`) và chặn xuyên cuộn xuống chat.
        if let Some(picker_el) = picker {
            stream_stage = stream_stage.child(
                gpui::deferred(
                    div()
                        .absolute()
                        .bottom(px(overlay_bottom_offset + 8.0))
                        .left(px(12.0))
                        .occlude()
                        .on_scroll(|_, _, cx| cx.stop_propagation())
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .child(picker_el),
                )
                .with_priority(20),
            );
        }

        // 6. Thanh đáy: Multi-select bar hoặc Composer nổi đè đáy `chat_canvas`
        let bottom_bar: AnyElement = if select_mode {
            self.render_multi_select_bar(lang, pal, cx)
        } else {
            composer
        };

        let composer_h_cell = self.composer_height.clone();
        let weak_measure = cx.entity().downgrade();
        let bottom_overlay = div()
            .absolute()
            .left_0()
            .right_0()
            .bottom_0()
            .child(
                div()
                    .relative()
                    .w_full()
                    .child(bottom_bar)
                    .child(
                        canvas(
                            |_, _, _| (),
                            move |bounds, _, _window, cx| {
                                // Ghi nhận mép trên của khung chatbox để ẩn `rx-defer` khi bong bóng trôi vào sau chatbox.
                                crate::ui::bubbles::set_chat_composer_top_y(logical(bounds.top()));
                                let h = logical(bounds.size.height);
                                if h > 20.0 && (h - composer_h_cell.get()).abs() > 1.5 {
                                    composer_h_cell.set(h);
                                    let weak = weak_measure.clone();
                                    cx.defer(move |cx| {
                                        let _ = weak.update(cx, |this, cx| {
                                            let n = this.cached_entries.len();
                                            if n > 0 {
                                                let was_tail = this.list_state.is_following_tail();
                                                this.list_state.remeasure_items((n - 1)..n);
                                                if was_tail {
                                                    this.list_state.set_follow_mode(FollowMode::Tail);
                                                    this.list_state.scroll_to_end();
                                                }
                                            }
                                            cx.notify();
                                        });
                                    });
                                }
                            },
                        )
                        .absolute()
                        .top_0()
                        .left_0()
                        .size_full(),
                    ),
            );

        // Khung nền chung bọc cả danh sách tin nhắn (cắt gọn ở giữa chatbox) và Composer nổi phía trên
        // để hình nền tràn liền mạch xuống tận đáy và tin nhắn khi cuộn trôi chìm mượt vào sau chatbox.
        let chat_canvas = div()
            .relative()
            .flex_1()
            .min_h(px(0.0))
            .w_full()
            .bg(pal.chat_bg)
            .overflow_hidden()
            .children(
                self.store
                    .read(cx)
                    .wallpaper
                    .current(&tid)
                    .map(super::wallpaper::background),
            )
            .child(stream_stage)
            .child(bottom_overlay);

        // 7. Root ChatPane + kéo-thả tệp/ảnh trên toàn khung hội thoại (#29) + Dropdown ChatMenu
        let store_drop = self.store.clone();
        let mut root = div()
            .id("chat-pane")
            .relative()
            .flex_1()
            .min_w(px(0.0))
            .h_full()
            .bg(pal.chat_bg)
            .flex()
            .flex_col()
            .drag_over::<ExternalPaths>(move |style, _, _, _| {
                style.bg(pal.accent_soft).border_2().border_color(pal.accent)
            })
            .on_drop::<ExternalPaths>(move |paths, _window, cx| {
                let list: Vec<String> = paths
                    .paths()
                    .iter()
                    .map(|p| p.to_string_lossy().to_string())
                    .filter(|s| !s.is_empty())
                    .collect();
                if !list.is_empty() {
                    chat_actions::queue_pending_files(store_drop.clone(), list, cx);
                }
            })
            .child(header)
            .when_some(search_bar, |el, bar| el.child(bar))
            .when_some(pinned_bar, |el, bar| el.child(bar))
            .child(chat_canvas);

        if chat_menu_open {
            root = root.child(self.render_chat_menu(active_thread.as_ref(), lang, pal));
        }

        root.into_any_element()
    }

    // -----------------------------------------------------------------------
    // Header hội thoại
    // -----------------------------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    fn render_header(
        &self,
        tid: &str,
        thread: Option<&api::Thread>,
        is_group: bool,
        is_oa: bool,
        is_cloud: bool,
        typing: bool,
        member_total: i64,
        loading_chat: bool,
        chat_search_open: bool,
        chat_menu_open: bool,
        show_info: bool,
        lang: Lang,
        pal: Palette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let title = thread
            .map(|x| x.name.clone())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| tid.to_string());
        let avatar = thread.map(|x| x.avatar.clone()).unwrap_or_default();

        let _ = typing;
        let is_online = !is_oa
            && !is_group
            && matches!(thread.map(|x| x.presence.as_str()), Some("online" | "1"));

        let sub = if is_oa {
            t(lang, "Tài khoản OA", "Official Account").to_string()
        } else if is_cloud {
            t(lang, "Lưu trữ cá nhân", "Personal Cloud").to_string()
        } else if is_group {
            if member_total > 0 {
                if lang.is_en() {
                    if member_total == 1 {
                        "1 member".to_string()
                    } else {
                        format!("{member_total} members")
                    }
                } else {
                    format!("{member_total} thành viên")
                }
            } else {
                thread.map(|x| x.presence.clone()).unwrap_or_default()
            }
        } else if is_online {
            t(lang, "Đang hoạt động", "Online").to_string()
        } else {
            let raw_p = thread.map(|x| x.presence.as_str()).unwrap_or("");
            let mapped = presence_text(raw_p, lang);
            if !mapped.is_empty() {
                mapped.to_string()
            } else if raw_p.starts_with("Truy cập")
                || raw_p.starts_with("Active ")
                || raw_p.starts_with("Last seen ")
            {
                raw_p.to_string()
            } else {
                String::new()
            }
        };

        // Bấm Avatar + Tên: mở trang cá nhân (1-1) hoặc Group Popup (Nhóm)
        let st_id = self.store.clone();
        let tid_open = tid.to_string();
        let avatar_sz = if is_group { 40.0 } else { 36.0 };
        let header_member_avatars: Vec<String> = {
            let s = self.store.read(cx);
            if s.group_info.id == tid && !s.group_info.member_avatars.is_empty() {
                s.group_info.member_avatars.clone()
            } else {
                thread
                    .map(|x| x.member_avatars.clone())
                    .unwrap_or_default()
            }
        };
        let header_avatar_el = if is_group {
            render_group_avatar(
                &self.store,
                &avatar,
                &title,
                &header_member_avatars,
                member_total,
                avatar_sz,
                pal.bg2,
                pal,
                cx,
            )
        } else {
            render_avatar(
                &self.store,
                &avatar,
                &title,
                avatar_sz,
                is_online,
                pal,
                cx,
            )
        };
        let id_btn = div()
            .id("chat-header-id")
            .flex()
            .items_center()
            .gap(px(10.0))
            .min_w(px(0.0))
            .flex_1()
            .px(px(4.0))
            .py(px(3.0))
            .rounded(px(10.0))
            .cursor_pointer()
            .hover(move |s| s.bg(pal.hover_subtle))
            .on_click(move |_, _, cx| {
                cx.stop_propagation();
                if is_group {
                    let need_load = st_id.update(cx, |s, cx| {
                        s.close_popovers();
                        s.group_popup_open = true;
                        cx.notify();
                        s.group_info.id != tid_open || s.group_info.members.is_empty()
                    });
                    if need_load {
                        social_actions::load_info_now(st_id.clone(), cx);
                    }
                } else if !tid_open.is_empty() {
                    social_actions::open_thread_profile(st_id.clone(), tid_open.clone(), cx);
                }
            })
            .child(header_avatar_el)
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.0))
                    .flex()
                    .flex_col()
                    .gap(px(1.0))
                    .child(
                        div()
                            .text_size(px(14.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(pal.text)
                            .truncate()
                            .child(title),
                    )
                    .when(!sub.is_empty(), |el| {
                        el.child(
                            div()
                                .text_size(px(11.5))
                                .text_color(if typing {
                                    pal.accent_fg
                                } else if is_online {
                                    if pal.is_dark { hex(0x8be8ae) } else { pal.green }
                                } else {
                                    pal.muted
                                })
                                .truncate()
                                .child(sub),
                        )
                    }),
            );

        // Hàng nút thao tác bên phải thanh tiêu đề hội thoại:
        // Tìm kiếm -> Gọi thoại (1-1) -> Gọi video -> Menu (`•••`) -> Thông tin (`i`)
        let mut actions = div()
            .flex()
            .items_center()
            .gap(px(4.0))
            .flex_shrink_0();

        if loading_chat {
            actions = actions.child(
                div()
                    .mr(px(4.0))
                    .size(px(7.0))
                    .rounded_full()
                    .bg(pal.accent2),
            );
        }

        // 0. Nút Mắt hiện/ẩn tin nhắn đã ẩn trong hội thoại (chỉ hiện khi hội thoại có tin ẩn)
        let (hidden_in_chat, reveal_hidden) = {
            let s = self.store.read(cx);
            (
                s.messages.iter().filter(|m| m.hidden).count(),
                s.reveal_hidden_msgs,
            )
        };
        if hidden_in_chat > 0 {
            let st_eye = self.store.clone();
            actions = actions.child(header_action_btn(
                "chat-hdr-reveal-hidden",
                if reveal_hidden {
                    t(lang, "Che lại tin nhắn đã ẩn", "Hide hidden messages")
                } else {
                    t(lang, "Xem tin nhắn đã ẩn trong hội thoại", "Reveal hidden messages")
                },
                if reveal_hidden {
                    IconKind::Eye
                } else {
                    IconKind::EyeOff
                },
                16.0,
                reveal_hidden,
                pal,
                move |cx| {
                    st_eye.update(cx, |s, cx| {
                        s.reveal_hidden_msgs = !s.reveal_hidden_msgs;
                        cx.notify();
                    });
                },
            ));
        }

        // 1. Tìm trong hội thoại (Ctrl+F)
        let st_search = self.store.clone();
        actions = actions.child(header_action_btn(
            "chat-hdr-search",
            t(lang, "Tìm kiếm tin nhắn (Ctrl+F)", "Search messages (Ctrl+F)"),
            IconKind::Search,
            16.0,
            chat_search_open,
            pal,
            move |cx| {
                st_search.update(cx, |s, cx| {
                    s.chat_search_open = !s.chat_search_open;
                    if !s.chat_search_open {
                        s.chat_search_q.clear();
                        s.chat_search_hits.clear();
                        s.chat_search_idx = 0;
                    }
                    cx.notify();
                });
            },
        ));

        // 2. Gọi thoại & Gọi video (OA disabled; Group chỉ hiện Gọi video nhóm như `main`)
        if is_oa || is_cloud {
            actions = actions
                .child(
                    div()
                        .id("chat-hdr-call-audio-dis")
                        .size(px(34.0))
                        .rounded(px(10.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .opacity(0.32)
                        .tooltip(move |window, cx| {
                            Tooltip::new(t(lang, "Không hỗ trợ gọi", "Calls unavailable"))
                                .build(window, cx)
                        })
                        .child(icon(IconKind::Phone, 16.0, pal.muted)),
                )
                .child(
                    div()
                        .id("chat-hdr-call-video-dis")
                        .size(px(34.0))
                        .rounded(px(10.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .opacity(0.32)
                        .tooltip(move |window, cx| {
                            Tooltip::new(t(lang, "Không hỗ trợ gọi video", "Video calls unavailable"))
                                .build(window, cx)
                        })
                        .child(icon(IconKind::Video, 16.0, pal.muted)),
                );
        } else {
            if !is_group {
                let st_phone = self.store.clone();
                actions = actions.child(header_action_btn(
                    "chat-hdr-call-audio",
                    t(lang, "Gọi thoại", "Voice call"),
                    IconKind::Phone,
                    16.0,
                    false,
                    pal,
                    move |cx| {
                        call_actions::start_call(st_phone.clone(), false, cx);
                    },
                ));
            }

            let st_video = self.store.clone();
            actions = actions.child(header_action_btn(
                "chat-hdr-call-video",
                if is_group {
                    t(lang, "Gọi video nhóm", "Group video call")
                } else {
                    t(lang, "Gọi video", "Video call")
                },
                IconKind::Video,
                16.0,
                false,
                pal,
                move |cx| {
                    call_actions::start_call(st_video.clone(), true, cx);
                },
            ));
        }

        // 3. Menu hội thoại (`•••` ngang)
        let st_menu = self.store.clone();
        actions = actions.child(header_action_btn(
            "chat-hdr-menu",
            t(lang, "Tuỳ chọn hội thoại", "Conversation options"),
            IconKind::MoreHoriz,
            17.0,
            chat_menu_open,
            pal,
            move |cx| {
                st_menu.update(cx, |s, cx| {
                    let next = !s.chat_menu;
                    s.close_popovers();
                    s.chat_menu = next;
                    cx.notify();
                });
            },
        ));

        // 4. Bật/tắt Panel Thông tin
        let st_info = self.store.clone();
        actions = actions.child(header_action_btn(
            "chat-hdr-info",
            t(lang, "Thông tin hội thoại", "Conversation info"),
            IconKind::Info,
            16.0,
            show_info,
            pal,
            move |cx| {
                social_actions::toggle_info(st_info.clone(), cx);
            },
        ));

        div()
            .id("chat-header")
            .h(px(58.0))
            .w_full()
            .flex_shrink_0()
            .px(px(14.0))
            .bg(pal.bg2)
            .border_b_1()
            .border_color(pal.line_soft)
            .flex()
            .items_center()
            .justify_between()
            .gap(px(10.0))
            .child(id_btn)
            .child(actions)
            .into_any_element()
    }

    // -----------------------------------------------------------------------
    // Thanh tìm kiếm trong hội thoại
    // -----------------------------------------------------------------------

    fn render_search_bar(&mut self, lang: Lang, pal: Palette, cx: &mut Context<Self>) -> AnyElement {
        let (q, hits, idx) = {
            let s = self.store.read(cx);
            (
                s.chat_search_q.clone(),
                s.chat_search_hits.clone(),
                s.chat_search_idx,
            )
        };
        let total = hits.len();
        let count_label = if q.trim().is_empty() {
            String::new()
        } else if total == 0 {
            t(lang, "0 kết quả", "0 results").to_string()
        } else {
            format!("{} / {total}", idx.min(total - 1) + 1)
        };

        let st_prev = self.store.clone();
        let st_next = self.store.clone();
        let st_close = self.store.clone();
        let show_list = self.search_list_open;

        let mut bar = div()
            .w_full()
            .px(px(12.0))
            .py(px(7.0))
            .bg(pal.surface)
            .border_b_1()
            .border_color(pal.border)
            .flex()
            .items_center()
            .gap(px(8.0))
            .child(icon(IconKind::Search, 14.5, pal.muted))
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.0))
                    .child(Input::new(&self.chat_search_input).small().appearance(false)),
            );

        if !count_label.is_empty() {
            bar = bar.child(
                div()
                    .text_size(px(11.5))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(if total == 0 { pal.danger } else { pal.muted })
                    .whitespace_nowrap()
                    .child(count_label),
            );
        }

        bar = bar
            .child(icon_btn(
                "chat-srch-prev",
                IconKind::ChevronUp,
                14.5,
                false,
                pal,
                move |_, cx| {
                    if total > 0 {
                        chat_actions::chat_search_step(st_prev.clone(), 1, cx);
                    }
                },
            ))
            .child(icon_btn(
                "chat-srch-next",
                IconKind::ChevronDown,
                14.5,
                false,
                pal,
                move |_, cx| {
                    if total > 0 {
                        chat_actions::chat_search_step(st_next.clone(), -1, cx);
                    }
                },
            ));

        if total > 1 {
            bar = bar.child(
                div()
                    .id("chat-srch-list-toggle")
                    .px(px(8.0))
                    .py(px(4.0))
                    .rounded(px(7.0))
                    .bg(if show_list {
                        pal.accent_soft
                    } else {
                        pal.surface2
                    })
                    .border_1()
                    .border_color(if show_list { pal.accent2 } else { pal.border })
                    .text_size(px(11.5))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(if show_list { pal.accent_fg } else { pal.text2 })
                    .cursor_pointer()
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.search_list_open = !this.search_list_open;
                        cx.notify();
                    }))
                    .child(t(lang, "Danh sách", "List")),
            );
        }

        bar = bar.child(icon_btn(
            "chat-srch-close",
            IconKind::Close,
            14.0,
            false,
            pal,
            move |_, cx| {
                st_close.update(cx, |s, cx| {
                    s.chat_search_open = false;
                    s.chat_search_q.clear();
                    s.chat_search_hits.clear();
                    s.chat_search_idx = 0;
                    cx.notify();
                });
            },
        ));

        let mut wrap = div().w_full().flex().flex_col().child(bar);

        if show_list && !hits.is_empty() {
            let mut list_box = div()
                .id("chat-search-hits-list")
                .w_full()
                .max_h(px(230.0))
                .overflow_y_scroll()
                .bg(pal.surface)
                .border_b_1()
                .border_color(pal.border_strong)
                .px(px(10.0))
                .py(px(6.0))
                .flex()
                .flex_col()
                .gap(px(4.0));

            for (hi, h) in hits.iter().take(8).enumerate() {
                let mid = h.msg_id.clone();
                let cid = h.cli_id.clone();
                let ts = h.ts;
                let who = if h.mine {
                    t(lang, "Bạn", "You").to_string()
                } else if h.sender.is_empty() {
                    t(lang, "Người gửi", "Sender").to_string()
                } else {
                    h.sender.clone()
                };
                let when = fmt_rel_time(ts, lang);
                let snippet: String = h.text.chars().take(96).collect();
                let body_fb = h.text.clone();
                let who_fb = who.clone();
                let active_hit = hi == idx;

                list_box = list_box.child(
                    div()
                        .id(ElementId::Name(SharedString::from(format!("srch-hit-{hi}-{ts}"))))
                        .w_full()
                        .px(px(9.0))
                        .py(px(6.0))
                        .rounded(px(8.0))
                        .bg(if active_hit { pal.accent_soft } else { pal.surface2 })
                        .border_1()
                        .border_color(if active_hit { pal.accent2 } else { pal.border })
                        .cursor_pointer()
                        .hover(move |s| s.bg(pal.surface3))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.search_list_open = false;
                            this.store.update(cx, |s, cx| {
                                s.chat_search_idx = hi;
                                cx.notify();
                            });
                            let fb = MsgPreviewModalState {
                                title: t(lang, "Tin nhắn", "Message").to_string(),
                                sender: who_fb.clone(),
                                body: body_fb.clone(),
                                url: extract_first_url(&body_fb).unwrap_or_default(),
                                ts,
                                hint: t(
                                    lang,
                                    "Tin nhắn nằm ngoài trang lịch sử đã tải",
                                    "Message is outside loaded history",
                                )
                                .to_string(),
                                restore_item: None,
                            };
                            chat_actions::jump_to_with_preview(
                                this.store.clone(),
                                mid.clone(),
                                cid.clone(),
                                ts,
                                Some(fb),
                                cx,
                            );
                        }))
                        .flex()
                        .flex_col()
                        .gap(px(2.0))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .child(
                                    div()
                                        .text_size(px(11.5))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(pal.accent_fg)
                                        .child(who),
                                )
                                .child(
                                    div()
                                        .text_size(px(10.5))
                                        .text_color(pal.faint)
                                        .child(when),
                                ),
                        )
                        .child(
                            div()
                                .text_size(px(12.0))
                                .text_color(pal.text2)
                                .truncate()
                                .child(snippet),
                        ),
                );
            }
            wrap = wrap.child(list_box);
        }

        wrap.into_any_element()
    }

    // -----------------------------------------------------------------------
    // Thanh tin nhắn đã ghim (`PinnedBar`)
    // -----------------------------------------------------------------------

    fn render_pinned_bar(
        &mut self,
        items: &[api::PinnedItem],
        pinned_index: usize,
        lang: Lang,
        pal: Palette,
        cx: &mut Context<Self>,
    ) -> (AnyElement, Option<AnyElement>) {
        let count = items.len();
        let idx = pinned_index.min(count.saturating_sub(1));
        let first = items.get(idx).cloned().unwrap_or_default();
        let raw_title = if first.title.is_empty() {
            if first.sender.is_empty() {
                t(lang, "Tin nhắn đã ghim", "Pinned message").to_string()
            } else {
                first.sender.clone()
            }
        } else {
            first.title.clone()
        };
        // Chuẩn hoá 1 dòng duy nhất (gộp xuống dòng '\n' như CSS `white-space: nowrap`) để không bao giờ vỡ chiều cao thanh ghim.
        let one_line_title: String = raw_title.split_whitespace().collect::<Vec<_>>().join(" ");
        let kicker = if !first.sender.is_empty() {
            format!("{} · {}", t(lang, "Tin ghim", "Pinned"), first.sender.trim())
        } else {
            t(lang, "Tin nhắn đã ghim", "Pinned message").to_string()
        };

        let st_jump = self.store.clone();
        let st_ctx = self.store.clone();
        let f_id = first.id.clone();
        let f_mid = first.msg_id.clone();
        let f_cid = first.cli_id.clone();
        let f_ts = first.ts;
        let f_sender = first.sender.clone();
        let f_title = raw_title.clone();

        let f_mid_ctx = f_mid.clone();
        let f_cid_ctx = f_cid.clone();
        let f_sender_ctx = f_sender.clone();
        let f_title_ctx = f_title.clone();
        let f_id_ctx = f_id.clone();

        let main_btn = div()
            .id("chat-pin-main")
            .flex_1()
            .min_w(px(0.0))
            .overflow_hidden()
            .flex()
            .items_center()
            .gap(px(9.0))
            .px(px(2.0))
            .py(px(1.0))
            .rounded(px(6.0))
            .cursor_pointer()
            .hover(move |s| s.bg(pal.hover_subtle))
            .on_click(move |_, _, cx| {
                cx.stop_propagation();
                let fb = MsgPreviewModalState {
                    title: t(lang, "Tin nhắn đã ghim", "Pinned message").to_string(),
                    sender: f_sender.clone(),
                    body: f_title.clone(),
                    url: extract_first_url(&f_title).unwrap_or_default(),
                    ts: f_ts,
                    hint: t(
                        lang,
                        "Tin ghim nằm trước mốc lịch sử đã đồng bộ trên máy",
                        "Pinned message is older than locally synced history",
                    )
                    .to_string(),
                    restore_item: None,
                };
                if !f_mid.is_empty() || !f_cid.is_empty() || f_ts > 0 {
                    chat_actions::jump_to_with_preview(
                        st_jump.clone(),
                        f_mid.clone(),
                        f_cid.clone(),
                        f_ts,
                        Some(fb),
                        cx,
                    );
                } else {
                    st_jump.update(cx, |s, cx| {
                        s.msg_preview_modal = Some(fb);
                        cx.notify();
                    });
                }
            })
            .on_mouse_down(MouseButton::Right, move |ev, _, cx| {
                cx.stop_propagation();
                let x = logical(ev.position.x) as f64;
                let y = logical(ev.position.y) as f64;
                st_ctx.update(cx, |s, cx| {
                    s.close_popovers();
                    s.side_ctx = Some(SideCtxMenu {
                        target: SideCtxTarget::Pinned {
                            id: f_id_ctx.clone(),
                            msg_id: f_mid_ctx.clone(),
                            cli_id: f_cid_ctx.clone(),
                            ts: f_ts,
                            sender: f_sender_ctx.clone(),
                            title: f_title_ctx.clone(),
                        },
                        x,
                        y,
                    });
                    cx.notify();
                });
            })
            .child(
                div()
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(icon(IconKind::Pin, 13.0, pal.accent_fg)),
            )
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.0))
                    .overflow_hidden()
                    .flex()
                    .flex_col()
                    .gap(px(1.0))
                    .child(
                        div()
                            .w_full()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .truncate()
                            .text_size(px(10.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(pal.accent_fg)
                            .child(kicker),
                    )
                    .child(
                        div().w_full().flex().items_center().child(
                            render_inline_preview_text(
                                &self.store,
                                &one_line_title,
                                12.0,
                                pal.text2,
                                FontWeight::NORMAL,
                                cx,
                            ),
                        ),
                    ),
            );

        let mut right = div().flex().items_center().gap(px(3.0)).flex_shrink_0();
        if count > 1 {
            let st_p = self.store.clone();
            let st_n = self.store.clone();
            let is_exp = self.pinned_expanded;
            let pill_bg = if is_exp {
                hexa(pal.accent_rgb, if pal.is_dark { 0.26 } else { 0.18 })
            } else {
                pal.accent_soft
            };
            let pill_border = if is_exp {
                hexa(pal.accent_rgb, 0.45)
            } else {
                hexa(pal.accent_rgb, 0.25)
            };
            right = right
                .child(icon_btn(
                    "chat-pin-prev",
                    IconKind::ChevronLeft,
                    14.0,
                    false,
                    pal,
                    move |_, cx| {
                        st_p.update(cx, |s, cx| {
                            let cur = s.pinned_index.min(count.saturating_sub(1));
                            s.pinned_index = if cur == 0 { count - 1 } else { cur - 1 };
                            cx.notify();
                        });
                    },
                ))
                .child(
                    div()
                        .id("chat-pin-expand")
                        .px(px(9.0))
                        .py(px(3.0))
                        .rounded_full()
                        .bg(pill_bg)
                        .border_1()
                        .border_color(pill_border)
                        .text_size(px(11.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(pal.accent_fg)
                        .whitespace_nowrap()
                        .cursor_pointer()
                        .hover(move |s| s.bg(hexa(pal.accent_rgb, 0.26)))
                        .on_click(cx.listener(|this, _, _, cx| {
                            cx.stop_propagation();
                            this.pinned_expanded = !this.pinned_expanded;
                            cx.notify();
                        }))
                        .child(format!("+{count} {}", t(lang, "ghim", "pinned"))),
                )
                .child(icon_btn(
                    "chat-pin-next",
                    IconKind::ChevronRight,
                    14.0,
                    false,
                    pal,
                    move |_, cx| {
                        st_n.update(cx, |s, cx| {
                            let cur = s.pinned_index.min(count.saturating_sub(1));
                            s.pinned_index = (cur + 1) % count;
                            cx.notify();
                        });
                    },
                ));
        }

        if !f_id.is_empty() {
            let st_unpin = self.store.clone();
            let topic_id = f_id;
            right = right.child(icon_btn(
                "chat-pin-unpin",
                IconKind::Trash,
                13.0,
                false,
                pal,
                move |_, cx| {
                    chat_actions::unpin_msg_now(st_unpin.clone(), topic_id.clone(), cx);
                },
            ));
        }

        let st_hide = self.store.clone();
        right = right.child(icon_btn(
            "chat-pin-hide",
            IconKind::Close,
            13.0,
            false,
            pal,
            move |_, cx| {
                st_hide.update(cx, |s, cx| {
                    s.pinned_hidden = true;
                    cx.notify();
                });
            },
        ));

        let bar = div()
            .id("pinned-bar")
            .w_full()
            .flex_shrink_0()
            .pl(px(14.0))
            .pr(px(12.0))
            .py(px(6.0))
            .bg(pal.pinned_bg)
            .border_b_1()
            .border_color(pal.line_soft)
            .flex()
            .items_center()
            .gap(px(6.0))
            .child(main_btn)
            .child(right)
            .into_any_element();

        // Danh sách tin ghim xổ nổi đặt đè trên `stream_stage` để KHÔNG đẩy luồng tin nhắn xuống.
        let dropdown = if self.pinned_expanded && count > 1 {
            let drop_bg = if pal.is_dark { hex(0x0d131f) } else { pal.surface };
            let drop_border = if pal.is_dark {
                hexa(0x94b2e0, 0.22)
            } else {
                pal.border_strong
            };
            let mut drop = div()
                .id("pinned-expanded-list")
                .absolute()
                .top(px(4.0))
                .left(px(12.0))
                .right(px(12.0))
                .occlude()
                .max_h(px(260.0))
                .overflow_y_scroll()
                .bg(drop_bg)
                .border_1()
                .border_color(drop_border)
                .rounded(px(12.0))
                .shadow_lg()
                .p(px(6.0))
                .flex()
                .flex_col()
                .gap(px(2.0))
                .on_scroll(|_, _, cx| cx.stop_propagation())
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation());

            for (i, p) in items.iter().enumerate() {
                let mid = p.msg_id.clone();
                let cid = p.cli_id.clone();
                let pts = p.ts;
                let psender = p.sender.clone();
                let ptitle = if p.title.is_empty() {
                    t(lang, "Tin nhắn đã ghim", "Pinned message").to_string()
                } else {
                    p.title.clone()
                };
                let ptitle_one_line: String =
                    ptitle.split_whitespace().collect::<Vec<_>>().join(" ");
                let active_row = i == idx;
                let sub_line = if !p.sender.is_empty() {
                    format!("{} · {}", p.sender, fmt_time(pts))
                } else {
                    fmt_time(pts)
                };

                drop = drop.child(
                    div()
                        .id(ElementId::Name(SharedString::from(format!("pin-drop-{i}"))))
                        .w_full()
                        .overflow_hidden()
                        .px(px(9.0))
                        .py(px(7.0))
                        .rounded(px(8.0))
                        .bg(if active_row {
                            pal.accent_soft
                        } else {
                            gpui::transparent_black()
                        })
                        .cursor_pointer()
                        .hover(move |s| {
                            s.bg(if active_row {
                                pal.accent_soft
                            } else {
                                pal.hover_subtle
                            })
                        })
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.pinned_expanded = false;
                            this.store.update(cx, |s, cx| {
                                s.pinned_index = i;
                                cx.notify();
                            });
                            let fb = MsgPreviewModalState {
                                title: t(lang, "Tin nhắn đã ghim", "Pinned message").to_string(),
                                sender: psender.clone(),
                                body: ptitle.clone(),
                                url: extract_first_url(&ptitle).unwrap_or_default(),
                                ts: pts,
                                hint: t(
                                    lang,
                                    "Tin ghim nằm trước mốc lịch sử đã đồng bộ trên máy",
                                    "Pinned message is older than locally synced history",
                                )
                                .to_string(),
                                restore_item: None,
                            };
                            chat_actions::jump_to_with_preview(
                                this.store.clone(),
                                mid.clone(),
                                cid.clone(),
                                pts,
                                Some(fb),
                                cx,
                            );
                        }))
                        .flex()
                        .items_center()
                        .gap(px(9.0))
                        .child(icon(IconKind::Pin, 12.5, pal.accent_fg))
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.0))
                                .overflow_hidden()
                                .flex()
                                .flex_col()
                                .gap(px(1.0))
                                .child(
                                    div().w_full().flex().items_center().child(
                                        render_inline_preview_text(
                                            &self.store,
                                            &ptitle_one_line,
                                            12.5,
                                            pal.text,
                                            FontWeight::MEDIUM,
                                            cx,
                                        ),
                                    ),
                                )
                                .child(
                                    div()
                                        .w_full()
                                        .overflow_hidden()
                                        .whitespace_nowrap()
                                        .truncate()
                                        .text_size(px(11.0))
                                        .text_color(pal.muted)
                                        .child(sub_line),
                                ),
                        ),
                );
            }
            Some(drop.into_any_element())
        } else {
            None
        };

        (bar, dropdown)
    }

    // -----------------------------------------------------------------------
    // Thanh Chọn nhiều tin nhắn (Multi-select Bottom Bar)
    // -----------------------------------------------------------------------

    fn render_multi_select_bar(&self, lang: Lang, pal: Palette, cx: &App) -> AnyElement {
        let (count, can_recall) = {
            let s = self.store.read(cx);
            let cnt = s.selected_msgs.len();
            let recall = s
                .selected_msgs
                .iter()
                .any(|i| s.messages.get(*i).map(|m| m.mine).unwrap_or(false));
            (cnt, recall)
        };

        let sel_btn = |id: &'static str,
                       kind: IconKind,
                       label: &'static str,
                       danger: bool,
                       enabled: bool,
                       on_click: Box<dyn Fn(&mut App)>| {
            let fg = if !enabled {
                pal.faint
            } else if danger {
                pal.danger
            } else {
                pal.text
            };
            let bg = if danger && enabled {
                hexa(0xf05d67, if pal.is_dark { 0.14 } else { 0.10 })
            } else {
                pal.surface2
            };
            div()
                .id(id)
                .px(px(10.0))
                .py(px(6.5))
                .rounded(px(8.0))
                .bg(bg)
                .border_1()
                .border_color(if danger && enabled {
                    hexa(0xf05d67, 0.35)
                } else {
                    pal.border
                })
                .flex()
                .items_center()
                .gap(px(5.0))
                .text_size(px(12.5))
                .font_weight(FontWeight::MEDIUM)
                .text_color(fg)
                .when(!enabled, |el| el.opacity(0.45))
                .when(enabled, |el| {
                    el.cursor_pointer()
                        .hover(move |s| s.bg(pal.surface3))
                        .on_click(move |_, _, cx| {
                            cx.stop_propagation();
                            on_click(cx);
                        })
                })
                .child(icon(kind, 13.5, fg))
                .child(label)
        };

        let st_copy = self.store.clone();
        let st_fwd = self.store.clone();
        let st_rec = self.store.clone();
        let st_del = self.store.clone();
        let st_cancel = self.store.clone();

        div()
            .id("chat-select-bar")
            .w_full()
            .px(px(14.0))
            .py(px(10.0))
            .bg(pal.bg2)
            .border_t_1()
            .border_color(pal.border_strong)
            .flex()
            .items_center()
            .justify_between()
            .gap(px(10.0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        div()
                            .px(px(8.0))
                            .py(px(2.5))
                            .rounded_full()
                            .bg(pal.accent)
                            .text_size(px(12.0))
                            .font_weight(FontWeight::BOLD)
                            .text_color(pal.accent_ink)
                            .child(count.to_string()),
                    )
                    .child(
                        div()
                            .text_size(px(13.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(pal.text)
                            .child(t(lang, "Đã chọn", "Selected")),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .flex_wrap()
                    .gap(px(6.0))
                    .child(sel_btn(
                        "sel-copy",
                        IconKind::Copy,
                        t(lang, "Sao chép", "Copy"),
                        false,
                        count > 0,
                        Box::new(move |cx| chat_actions::copy_selected_msgs(st_copy.clone(), cx)),
                    ))
                    .child(sel_btn(
                        "sel-fwd",
                        IconKind::Forward,
                        t(lang, "Chia sẻ", "Share"),
                        false,
                        count > 0,
                        Box::new(move |cx| chat_actions::forward_selected_msgs(st_fwd.clone(), cx)),
                    ))
                    .child(sel_btn(
                        "sel-recall",
                        IconKind::Refresh,
                        t(lang, "Thu hồi", "Recall"),
                        true,
                        can_recall,
                        Box::new(move |cx| chat_actions::recall_selected_msgs(st_rec.clone(), cx)),
                    ))
                    .child(sel_btn(
                        "sel-delete",
                        IconKind::Trash,
                        t(lang, "Xoá", "Delete"),
                        true,
                        count > 0,
                        Box::new(move |cx| chat_actions::delete_selected_msgs(st_del.clone(), cx)),
                    ))
                    .child(
                        div()
                            .id("sel-cancel")
                            .px(px(11.0))
                            .py(px(6.5))
                            .rounded(px(8.0))
                            .bg(pal.surface3)
                            .text_size(px(12.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(pal.text2)
                            .cursor_pointer()
                            .hover(move |s| s.bg(pal.surface2))
                            .on_click(move |_, _, cx| {
                                cx.stop_propagation();
                                chat_actions::exit_select_mode(st_cancel.clone(), cx);
                            })
                            .child(t(lang, "Huỷ", "Cancel")),
                    ),
            )
            .into_any_element()
    }

    // -----------------------------------------------------------------------
    // Menu hội thoại thả xuống (`ChatMenu`)
    // -----------------------------------------------------------------------

    fn render_chat_menu(
        &self,
        thread: Option<&api::Thread>,
        lang: Lang,
        pal: Palette,
    ) -> AnyElement {
        let st_scrim = self.store.clone();
        let mut menu = div()
            .absolute()
            .top(px(56.0))
            .right(px(12.0))
            .w(px(230.0))
            .p(px(5.0))
            .rounded(px(12.0))
            .bg(pal.glass)
            .border_1()
            .border_color(pal.border_strong)
            .shadow_lg()
            .flex()
            .flex_col()
            .gap(px(2.0))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation());

        let menu_row = |id: &'static str,
                        kind: IconKind,
                        label: &'static str,
                        on_click: Box<dyn Fn(&mut App)>| {
            div()
                .id(id)
                .w_full()
                .px(px(10.0))
                .py(px(8.0))
                .rounded(px(8.0))
                .flex()
                .items_center()
                .gap(px(9.0))
                .text_size(px(13.0))
                .text_color(pal.text)
                .cursor_pointer()
                .hover(move |s| s.bg(pal.surface3))
                .on_click(move |_, _, cx| {
                    cx.stop_propagation();
                    on_click(cx);
                })
                .child(icon(kind, 15.0, pal.text2))
                .child(label)
        };

        if let Some(th) = thread {
            let pinned = th.pinned;
            let muted = th.muted;
            let hidden = th.hidden;
            let is_group = th.group;
            let tid = th.id.clone();
            let tname = th.name.clone();

            let st_pin = self.store.clone();
            menu = menu.child(menu_row(
                "cmenu-pin",
                if pinned { IconKind::PinOff } else { IconKind::Pin },
                if pinned {
                    t(lang, "Bỏ ghim hội thoại", "Unpin conversation")
                } else {
                    t(lang, "Ghim hội thoại", "Pin conversation")
                },
                Box::new(move |cx| {
                    st_pin.update(cx, |s, cx| {
                        s.chat_menu = false;
                        cx.notify();
                    });
                    social_actions::conv_now(st_pin.clone(), "pin", !pinned, cx);
                }),
            ));

            let st_mute = self.store.clone();
            menu = menu.child(menu_row(
                "cmenu-mute",
                if muted { IconKind::Unmute } else { IconKind::Mute },
                if muted {
                    t(lang, "Bật thông báo", "Unmute notifications")
                } else {
                    t(lang, "Tắt thông báo", "Mute notifications")
                },
                Box::new(move |cx| {
                    st_mute.update(cx, |s, cx| {
                        s.chat_menu = false;
                        cx.notify();
                    });
                    social_actions::conv_now(st_mute.clone(), "mute", !muted, cx);
                }),
            ));

            let st_wallpaper = self.store.clone();
            let tid_wallpaper = tid.clone();
            menu = menu.child(menu_row(
                "cmenu-wallpaper",
                IconKind::Image,
                t(lang, "Hình nền trò chuyện", "Chat wallpaper"),
                Box::new(move |cx| {
                    crate::app::wallpaper::open(&st_wallpaper, Some(tid_wallpaper.clone()), cx);
                }),
            ));

            let st_hide = self.store.clone();
            let tid_hide = tid.clone();
            menu = menu.child(menu_row(
                "cmenu-hide",
                if hidden { IconKind::Eye } else { IconKind::EyeOff },
                if hidden {
                    t(lang, "Bỏ ẩn hội thoại", "Unhide conversation")
                } else {
                    t(lang, "Ẩn hội thoại", "Hide conversation")
                },
                Box::new(move |cx| {
                    st_hide.update(cx, |s, cx| {
                        s.chat_menu = false;
                        if !hidden {
                            s.hide_conv_for = Some((tid_hide.clone(), tname.clone()));
                        }
                        cx.notify();
                    });
                    if hidden {
                        social_actions::unhide_conv_now(st_hide.clone(), tid_hide.clone(), cx);
                    }
                }),
            ));

            if is_group {
                let st_poll = self.store.clone();
                menu = menu.child(menu_row(
                    "cmenu-poll",
                    IconKind::Poll,
                    t(lang, "Tạo bình chọn", "Create poll"),
                    Box::new(move |cx| {
                        st_poll.update(cx, |s, cx| {
                            s.chat_menu = false;
                            s.poll_modal_open = true;
                            cx.notify();
                        });
                    }),
                ));
            }

            menu = menu.child(div().my(px(2.0)).h(px(1.0)).w_full().bg(pal.border));

            let st_srch = self.store.clone();
            menu = menu.child(menu_row(
                "cmenu-search",
                IconKind::Search,
                t(lang, "Tìm trong hội thoại", "Search in chat"),
                Box::new(move |cx| {
                    st_srch.update(cx, |s, cx| {
                        s.chat_menu = false;
                        s.chat_search_open = true;
                        cx.notify();
                    });
                }),
            ));

            let st_info = self.store.clone();
            menu = menu.child(menu_row(
                "cmenu-info",
                IconKind::Info,
                t(lang, "Thông tin hội thoại", "Conversation info"),
                Box::new(move |cx| {
                    st_info.update(cx, |s, cx| {
                        s.chat_menu = false;
                        cx.notify();
                    });
                    social_actions::toggle_info(st_info.clone(), cx);
                }),
            ));

            let st_reload = self.store.clone();
            menu = menu.child(menu_row(
                "cmenu-refresh",
                IconKind::Refresh,
                t(lang, "Làm mới tin nhắn", "Refresh messages"),
                Box::new(move |cx| {
                    st_reload.update(cx, |s, cx| {
                        s.chat_menu = false;
                        cx.notify();
                    });
                    chat_actions::reload_chat(st_reload.clone(), tid.clone(), cx);
                }),
            ));
        }

        div()
            .id("chat-menu-scrim")
            .absolute()
            .top_0()
            .left_0()
            .right_0()
            .bottom_0()
            .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                cx.stop_propagation();
                st_scrim.update(cx, |s, cx| {
                    s.chat_menu = false;
                    cx.notify();
                });
            })
            .child(menu)
            .into_any_element()
    }
}

impl Render for ChatPaneView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.render_pane(div().into_any_element(), None, window, cx)
    }
}

// ---------------------------------------------------------------------------
// Nút hành động chuẩn header (34×34 bo 10px, khớp `.chat-actions .icon-btn`)
// ---------------------------------------------------------------------------

fn header_action_btn(
    id: &'static str,
    tooltip: &'static str,
    kind: IconKind,
    icon_sz: f32,
    active: bool,
    pal: Palette,
    on_click: impl Fn(&mut App) + 'static,
) -> AnyElement {
    let bg = if active {
        pal.accent_soft
    } else {
        gpui::transparent_black()
    };
    let hover_bg = if active {
        pal.accent_soft
    } else {
        pal.hover_subtle
    };
    let fg = if active { pal.accent_fg } else { pal.muted };
    div()
        .id(id)
        .size(px(34.0))
        .rounded(px(10.0))
        .bg(bg)
        .flex()
        .items_center()
        .justify_center()
        .flex_shrink_0()
        .cursor_pointer()
        .hover(move |s| s.bg(hover_bg))
        .tooltip(move |window, cx| Tooltip::new(tooltip).build(window, cx))
        .on_click(move |_, _, cx| {
            cx.stop_propagation();
            on_click(cx);
        })
        .child(icon(kind, icon_sz, fg))
        .into_any_element()
}

// ---------------------------------------------------------------------------
// Màn hình trống khi chưa chọn hội thoại
// ---------------------------------------------------------------------------

fn render_empty_pane(
    store: &Entity<AppStore>,
    compact_layout: bool,
    lang: Lang,
    pal: Palette,
) -> AnyElement {
    let logo = media_cache::zalux_logo();
    let logo_el: AnyElement = if let Some(img_arc) = logo {
        div()
            .size(px(64.0))
            .rounded(px(16.0))
            .overflow_hidden()
            .bg(pal.surface2)
            .shadow_md()
            .child(
                img(ImageSource::Render(img_arc))
                    .size(px(64.0))
                    .rounded(px(16.0))
                    .object_fit(ObjectFit::Cover),
            )
            .into_any_element()
    } else {
        div()
            .size(px(64.0))
            .rounded(px(16.0))
            .bg(pal.accent)
            .flex()
            .items_center()
            .justify_center()
            .shadow_md()
            .child(icon(IconKind::Chat, 30.0, hex(0xffffff)))
            .into_any_element()
    };

    let st_open = store.clone();
    div()
        .id("chat-empty-pane")
        .flex_1()
        .min_w(px(0.0))
        .h_full()
        .bg(pal.chat_bg)
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .gap(px(12.0))
        .p(px(24.0))
        .child(logo_el)
        .child(
            div()
                .text_size(px(18.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(pal.text)
                .child(t(lang, "Chọn một hội thoại", "Select a conversation")),
        )
        .child(
            div()
                .text_size(px(13.5))
                .text_color(pal.muted)
                .child(t(lang, "Tin nhắn sẽ hiện ở đây.", "Messages will appear here.")),
        )
        .when(compact_layout, |el| {
            el.child(
                div()
                    .id("chat-empty-open-list")
                    .mt(px(4.0))
                    .px(px(14.0))
                    .py(px(8.0))
                    .rounded_full()
                    .bg(pal.accent_soft)
                    .border_1()
                    .border_color(pal.border_strong)
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .text_size(px(12.5))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(pal.accent_fg)
                    .cursor_pointer()
                    .hover(move |s| s.bg(pal.surface3))
                    .on_click(move |_, _, cx| {
                        cx.stop_propagation();
                        let should_uncollapse = st_open.update(cx, |s, cx| {
                            if s.compact_layout {
                                s.collapsed_drawer_open = true;
                                s.unread_peek_open = false;
                                s.sidebar_drawer_gen = s.sidebar_drawer_gen.wrapping_add(1);
                                cx.notify();
                                false
                            } else {
                                s.set_desktop_sidebar_collapsed(false);
                                cx.notify();
                                true
                            }
                        });
                        if should_uncollapse {
                            let updated = crate::system::SystemManager::update_shell_settings(
                                serde_json::json!({ "sidebar_collapsed": false }),
                            );
                            st_open.update(cx, |s, _| s.shell_settings = updated);
                        }
                    })
                    .child(icon(IconKind::Chat, 14.0, pal.accent_fg))
                    .child(t(lang, "Mở danh sách hội thoại", "Open conversations")),
            )
        })
        .into_any_element()
}

/// Thẻ chào mừng đầu nhóm mới tạo (chuẩn Zalo: avatar + tên nhóm, hàng avatar thành viên + nút `+` mời thêm,
/// nút `👋 Vẫy tay chào` gửi sticker ngay, dải 5 sticker chào gợi ý & nút mở QR/thông tin nhóm).
pub(crate) fn render_group_greeting_card(
    store: &Entity<AppStore>,
    id_salt: &str,
    pal: Palette,
    lang: Lang,
    cx: &mut App,
) -> AnyElement {
    let (gid, gname, gavatar, gdesc, is_creator, members, member_avatars) = {
        let s = store.read(cx);
        let th = s.active_thread();
        let gid = s.active.clone().unwrap_or_default();
        let gname = th
            .map(|t| t.name.clone())
            .filter(|n| !n.trim().is_empty())
            .unwrap_or_else(|| s.group_info.name.clone());
        let gavatar = th
            .map(|t| t.avatar.clone())
            .filter(|a| !a.trim().is_empty())
            .unwrap_or_else(|| s.group_info.avatar.clone());
        let gdesc = s.group_info.desc.trim().to_string();
        let my_uid = if !s.my_uid.is_empty() {
            s.my_uid.clone()
        } else {
            s.me.uid.clone()
        };
        let is_creator = !my_uid.is_empty() && s.group_info.creator_id == my_uid;
        let members = s.group_info.members.clone();
        let member_avatars = th
            .map(|t| t.member_avatars.clone())
            .filter(|a| !a.is_empty())
            .unwrap_or_else(|| s.group_info.member_avatars.clone());
        (gid, gname, gavatar, gdesc, is_creator, members, member_avatars)
    };

    let hello_stickers: Vec<api::StickerHit> = ensure_greeting_stickers(store, 0, cx)
        .into_iter()
        .take(5)
        .collect();
    let first_sticker = hello_stickers.first().cloned();

    let mut mem_row = div()
        .flex()
        .items_center()
        .justify_center()
        .gap(px(6.0))
        .pt(px(2.0));
    if !members.is_empty() {
        for m in members.iter().take(5) {
            mem_row = mem_row.child(render_avatar(
                store,
                &m.avatar,
                &m.name,
                32.0,
                false,
                pal,
                cx,
            ));
        }
    } else {
        for (i, av) in member_avatars.iter().take(4).enumerate() {
            mem_row = mem_row.child(render_avatar(
                store,
                av,
                &format!("M{}", i + 1),
                32.0,
                false,
                pal,
                cx,
            ));
        }
    }
    let st_inv = store.clone();
    mem_row = mem_row.child(
        div()
            .id(ElementId::Name(SharedString::from(format!(
                "grp-greet-invite-{id_salt}"
            ))))
            .size(px(32.0))
            .rounded_full()
            .bg(pal.accent_soft)
            .border_1()
            .border_color(pal.accent_border)
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .hover(move |s| s.bg(pal.surface3))
            .tooltip(move |window, cx| {
                Tooltip::new(t(lang, "Thêm thành viên", "Add members")).build(window, cx)
            })
            .on_click(move |_, _, cx| {
                cx.stop_propagation();
                st_inv.update(cx, |s, cx| {
                    s.invite_group_open = true;
                    cx.notify();
                });
            })
            .child(icon(IconKind::UserPlus, 14.0, pal.accent_fg)),
    );

    let st_wave = store.clone();
    let wave_stk = first_sticker.clone();
    let wave_btn = div()
        .id(ElementId::Name(SharedString::from(format!(
            "grp-greet-wave-{id_salt}"
        ))))
        .mt(px(4.0))
        .px(px(16.0))
        .py(px(7.0))
        .rounded_full()
        .bg(pal.surface2)
        .border_1()
        .border_color(pal.border_strong)
        .flex()
        .items_center()
        .gap(px(6.0))
        .text_size(px(13.0))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(pal.text)
        .cursor_pointer()
        .hover(move |s| s.bg(pal.accent_soft).border_color(pal.accent))
        .on_click(move |_, _, cx| {
            cx.stop_propagation();
            if let Some(ref stk) = wave_stk {
                let kind = if stk.kind > 0 { stk.kind } else { 7 };
                media_actions::send_sticker_now(st_wave.clone(), stk.id, stk.cat_id, kind, cx);
            } else {
                media_actions::open_picker(st_wave.clone(), 0, cx);
            }
        })
        .child("👋")
        .child(t(lang, "Vẫy tay chào", "Wave to say hi"));

    let subtitle = if !gdesc.is_empty() {
        gdesc
    } else if is_creator {
        t(lang, "Bạn vừa tạo nhóm", "You created this group").to_string()
    } else {
        t(
            lang,
            "Bắt đầu chia sẻ những câu chuyện thú vị cùng nhau",
            "Start sharing interesting stories together",
        )
        .to_string()
    };

    let mut card = div()
        .w(px(388.0))
        .max_w_full()
        .px(px(18.0))
        .py(px(16.0))
        .rounded(px(16.0))
        .bg(pal.surface)
        .border_1()
        .border_color(pal.border_strong)
        .shadow_sm()
        .flex()
        .flex_col()
        .items_center()
        .gap(px(8.0))
        .child(render_group_avatar(
            store,
            &gavatar,
            &gname,
            &member_avatars,
            members.len() as i64,
            56.0,
            pal.surface,
            pal,
            cx,
        ))
        .child(
            div()
                .text_size(px(15.5))
                .font_weight(FontWeight::BOLD)
                .text_color(pal.text)
                .text_center()
                .child(if gname.is_empty() {
                    t(lang, "Nhóm trò chuyện", "Group chat").to_string()
                } else {
                    gname
                }),
        )
        .child(
            div()
                .text_size(px(12.5))
                .text_color(pal.muted)
                .text_center()
                .child(subtitle),
        )
        .child(mem_row)
        .child(wave_btn);

    if !hello_stickers.is_empty() {
        let mut strip = div()
            .w_full()
            .mt(px(4.0))
            .px(px(6.0))
            .py(px(6.0))
            .rounded(px(12.0))
            .bg(pal.surface2)
            .border_1()
            .border_color(pal.border)
            .flex()
            .items_center()
            .justify_between()
            .gap(px(4.0));
        for (idx, stk) in hello_stickers.into_iter().enumerate() {
            let st_s = store.clone();
            let sid = stk.id;
            let cid = stk.cat_id;
            let skind = if stk.kind > 0 { stk.kind } else { 7 };
            let key = format!("grp-greet-stk-{gid}-{id_salt}-{idx}-{sid}");
            let thumb = api::sticker_url(sid, 130);
            strip = strip.child(
                div()
                    .id(ElementId::Name(SharedString::from(key.clone())))
                    .flex_1()
                    .h(px(54.0))
                    .rounded(px(9.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .hover(move |s| s.bg(pal.surface3))
                    .on_click(move |_, _, cx| {
                        cx.stop_propagation();
                        media_actions::send_sticker_now(st_s.clone(), sid, cid, skind, cx);
                    })
                    .child(render_picker_sticker_img(
                        store, &key, sid, &thumb, 46.0, pal, cx,
                    )),
            );
        }
        card = card.child(strip);
    }

    let st_qr = store.clone();
    card = card.child(
        div()
            .id(ElementId::Name(SharedString::from(format!(
                "grp-greet-qr-{gid}-{id_salt}"
            ))))
            .w_full()
            .pt(px(8.0))
            .mt(px(2.0))
            .border_t_1()
            .border_color(pal.border)
            .text_center()
            .text_size(px(12.5))
            .font_weight(FontWeight::MEDIUM)
            .text_color(pal.accent_fg)
            .cursor_pointer()
            .hover(move |s| s.text_color(pal.accent2))
            .on_click(move |_, _, cx| {
                cx.stop_propagation();
                st_qr.update(cx, |s, cx| {
                    s.group_popup_open = true;
                    s.group_popup_settings = false;
                    s.group_popup_members = false;
                    cx.notify();
                });
            })
            .child(t(
                lang,
                "Xem thông tin & link tham gia nhóm",
                "View group info & invite link",
            )),
    );

    div()
        .w_full()
        .px(px(16.0))
        .py(px(12.0))
        .flex()
        .items_center()
        .justify_center()
        .child(card)
        .into_any_element()
}
