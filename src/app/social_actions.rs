//! Hành động mạng xã hội, phiên đăng nhập, danh bạ, nhóm, bình chọn, nhắc hẹn & giao việc (GPUI).
//!
//! Toàn bộ lệnh mạng/SQLite bất đồng bộ (`api::*`) được đẩy lên Tokio pool qua
//! `crate::app::spawn_bg(...)` bên trong `cx.spawn(async move |cx: &mut AsyncApp| ...)`,
//! sau đó cập nhật `Entity<AppStore>` và gọi `cx.notify()`.

use std::collections::HashSet;
use std::time::Duration;

use gpui::{App, AsyncApp, Entity};

use crate::api;
use crate::app::{spawn_bg, AppStore};
use crate::i18n::t;

// ---------------------------------------------------------------------------
// Hỗ trợ nội bộ
// ---------------------------------------------------------------------------

fn toast_async(store: &Entity<AppStore>, msg: impl Into<String>, error: bool, cx: &mut AsyncApp) {
    let msg = msg.into();
    store.update(cx, |s, cx| {
        s.show_toast(msg, error, cx);
    });
}

fn toast_async_if_sess(
    store: &Entity<AppStore>,
    sess_gen: u64,
    msg: impl Into<String>,
    error: bool,
    cx: &mut AsyncApp,
) {
    let msg = msg.into();
    store.update(cx, |s, cx| {
        if s.logged_in && s.session_gen == sess_gen {
            s.show_toast(msg, error, cx);
        }
    });
}

fn lang_of(store: &Entity<AppStore>, cx: &AsyncApp) -> crate::i18n::Lang {
    store.read_with(cx, |s, _| s.lang())
}

/// Nạp lại danh sách hội thoại từ mạng (dùng chung toàn bộ bảo vệ đơn điệu & `session_gen`
/// với `chat_actions::load_threads_async`).
pub async fn refresh_threads_async(store: Entity<AppStore>, cx: &mut AsyncApp) {
    crate::app::chat_actions::load_threads_async(store, cx).await;
}

pub fn refresh_threads_now(store: Entity<AppStore>, cx: &mut App) {
    cx.spawn(async move |cx: &mut AsyncApp| {
        refresh_threads_async(store, cx).await;
    })
    .detach();
}

/// Xác thực bất đồng bộ + debounce 150ms cho ô tìm kiếm mã PIN 4 chữ số của trò chuyện ẩn (`[CRIT-05]`).
pub fn schedule_pin_search_verify(store: Entity<AppStore>, query: String, cx: &mut App) {
    let q = query.trim().to_string();
    if q.len() != 4 || !q.bytes().all(|b| b.is_ascii_digit()) {
        store.update(cx, |s, cx| {
            let had_any = !s.pin_check_query.is_empty() || !s.pin_matched_tids.is_empty();
            s.pin_check_query.clear();
            s.pin_matched_tids.clear();
            s.pin_check_gen = s.pin_check_gen.wrapping_add(1);
            if had_any {
                cx.notify();
            }
        });
        return;
    }

    let (gen, sess_gen, candidate_tids) = store.update(cx, |s, cx| {
        s.pin_check_gen = s.pin_check_gen.wrapping_add(1);
        if s.pin_check_query != q {
            let had_any = !s.pin_check_query.is_empty() || !s.pin_matched_tids.is_empty();
            s.pin_check_query.clear();
            s.pin_matched_tids.clear();
            if had_any {
                cx.notify();
            }
        }
        let candidates: Vec<String> = if s.logged_in {
            s.threads
                .iter()
                .filter(|th| {
                    th.hidden && th.pin_protected && !s.unlocked_hidden.contains(&th.id)
                })
                .map(|th| th.id.clone())
                .collect()
        } else {
            Vec::new()
        };
        (s.pin_check_gen, s.session_gen, candidates)
    });

    if candidate_tids.is_empty() {
        store.update(cx, |s, cx| {
            if s.logged_in
                && s.session_gen == sess_gen
                && s.pin_check_gen == gen
                && s.search.trim() == q
            {
                s.pin_check_query = q;
                s.pin_matched_tids.clear();
                cx.notify();
            }
        });
        return;
    }

    cx.spawn(async move |cx: &mut AsyncApp| {
        cx.background_executor()
            .timer(Duration::from_millis(150))
            .await;
        let still_valid = cx.update(|cx| {
            let s = store.read(cx);
            s.logged_in && s.session_gen == sess_gen && s.pin_check_gen == gen
        });
        if !still_valid {
            return;
        }
        let q_bg = q.clone();
        let matched: HashSet<String> = spawn_bg(async move {
            let mut set = HashSet::new();
            for tid in candidate_tids {
                if api::verify_thread_pin_async(tid.clone(), q_bg.clone()).await {
                    set.insert(tid);
                }
            }
            set
        })
        .await
        .unwrap_or_default();

        store.update(cx, |s, cx| {
            if s.logged_in
                && s.session_gen == sess_gen
                && s.pin_check_gen == gen
                && s.search.trim() == q
            {
                s.pin_check_query = q;
                s.pin_matched_tids = matched;
                cx.notify();
            }
        });
    })
    .detach();
}

// ---------------------------------------------------------------------------
// Thông tin hội thoại, Đăng nhập QR & Đăng xuất
// ---------------------------------------------------------------------------

pub fn load_info_now(store: Entity<AppStore>, cx: &mut App) {
    crate::app::chat_actions::load_info_now(store, cx);
}

pub fn start_qr(store: Entity<AppStore>, cx: &mut App) {
    if store.read(cx).qr_busy {
        return;
    }
    let sess_gen = store.update(cx, |s, cx| {
        let lang = s.lang();
        s.qr_busy = true;
        s.qr_err = false;
        s.qr_image = None;
        s.qr_name.clear();
        s.qr_avatar.clear();
        s.qr_auto_retries = 0;
        s.qr_msg = t(lang, "Đang tạo mã QR…", "Generating QR code…").to_string();
        cx.notify();
        s.session_gen
    });
    cx.spawn(async move |cx: &mut AsyncApp| {
        let res = spawn_bg(async move { api::qr_start().await }).await;
        store.update(cx, |s, cx| {
            if s.logged_in || s.session_gen != sess_gen {
                s.qr_busy = false;
                return;
            }
            let lang = s.lang();
            match res {
                Ok(Ok(img)) => {
                    s.qr_image = Some(img);
                    s.qr_msg = t(
                        lang,
                        "Quét mã bằng Zalo trên điện thoại",
                        "Scan the QR code with Zalo on your phone",
                    )
                    .to_string();
                }
                Ok(Err(e)) => {
                    s.qr_err = true;
                    s.qr_msg = e;
                }
                Err(e) => {
                    s.qr_err = true;
                    s.qr_msg = e.to_string();
                }
            }
            s.qr_busy = false;
            cx.notify();
        });
    })
    .detach();
}

pub fn cancel_qr(store: Entity<AppStore>, cx: &mut App) {
    let sess_gen = store.read(cx).session_gen;
    cx.spawn(async move |cx: &mut AsyncApp| {
        let _ = spawn_bg(async move { api::qr_cancel().await }).await;
        store.update(cx, |s, cx| {
            if s.logged_in || s.session_gen != sess_gen {
                return;
            }
            let lang = s.lang();
            s.qr_image = None;
            s.qr_msg = t(lang, "Đã huỷ đăng nhập", "Login cancelled").to_string();
            cx.notify();
        });
    })
    .detach();
}

pub fn reset_session(store: Entity<AppStore>, cx: &mut App) {
    crate::app::events::reset_session(store, cx);
}

pub fn logout_now(store: Entity<AppStore>, cx: &mut App) {
    let wipe = store.update(cx, |s, cx| {
        s.logout_confirm = false;
        cx.notify();
        s.logout_wipe
    });
    cx.spawn(async move |cx: &mut AsyncApp| {
        let res = spawn_bg(async move { api::logout(wipe).await }).await;
        match res {
            Ok(Ok(())) => {
                let st = store.clone();
                cx.update(|cx| {
                    reset_session(st.clone(), cx);
                    st.update(cx, |s, cx| {
                        let lang = s.lang();
                        s.show_toast(t(lang, "Đã đăng xuất", "Logged out"), false, cx);
                    });
                    start_qr(st, cx);
                });
            }
            Ok(Err(e)) => toast_async(&store, e, true, cx),
            Err(e) => toast_async(&store, e.to_string(), true, cx),
        }
    })
    .detach();
}

// ---------------------------------------------------------------------------
// Bình chọn nhóm (Poll create, copy, detail, vote, add option, lock, cache)
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
pub fn poll_create_now(
    store: Entity<AppStore>,
    group_id: String,
    question: String,
    options: Vec<String>,
    allow_multi: bool,
    allow_add: bool,
    is_anonymous: bool,
    cx: &mut App,
) {
    let (logged_in, sess_gen) = {
        let s = store.read(cx);
        (s.logged_in, s.session_gen)
    };
    if !logged_in {
        return;
    }
    let q = question.trim().to_string();
    let clean_opts: Vec<String> = options
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if q.is_empty() || clean_opts.len() < 2 {
        store.update(cx, |s, cx| {
            let lang = s.lang();
            s.show_toast(
                t(
                    lang,
                    "Nhập câu hỏi và ít nhất 2 lựa chọn",
                    "Enter a question and at least 2 options",
                ),
                true,
                cx,
            );
        });
        return;
    }
    cx.spawn(async move |cx: &mut AsyncApp| {
        let gid_bg = group_id.clone();
        let res = spawn_bg(async move {
            api::poll_create(
                &gid_bg,
                &q,
                &clean_opts,
                allow_multi,
                allow_add,
                false,
                is_anonymous,
                0,
            )
            .await
        })
        .await;
        match res {
            Ok(Ok(_)) => {
                let valid = store.update(cx, |s, cx| {
                    if !s.logged_in || s.session_gen != sess_gen {
                        return false;
                    }
                    let lang = s.lang();
                    s.poll_modal_open = false;
                    s.poll_prefill = None;
                    s.poll_copy_detail.clear();
                    s.poll_rev = s.poll_rev.wrapping_add(1);
                    s.show_toast(
                        t(
                            lang,
                            "Đã tạo bình chọn mới trong nhóm",
                            "Created new group poll",
                        ),
                        false,
                        cx,
                    );
                    true
                });
                if valid {
                    let st = store.clone();
                    cx.update(|cx| crate::app::chat_actions::load_chat_now(st, group_id, cx));
                }
            }
            Ok(Err(e)) => toast_async_if_sess(&store, sess_gen, e, true, cx),
            Err(e) => toast_async_if_sess(&store, sess_gen, e.to_string(), true, cx),
        }
    })
    .detach();
}

/// Copy bình chọn có sẵn → mở modal tạo bình chọn mới đã điền sẵn câu hỏi + các phương án.
pub fn poll_copy_new(store: Entity<AppStore>, poll: api::PollInfo, cx: &mut App) {
    let pid = poll.poll_id;
    let sess_gen = store.update(cx, |s, cx| {
        let initial = if pid > 0 {
            s.poll_cache.get(&pid).cloned().unwrap_or(poll)
        } else {
            poll
        };
        s.poll_prefill = Some(initial);
        s.poll_modal_open = true;
        cx.notify();
        s.session_gen
    });
    if pid > 0 {
        cx.spawn(async move |cx: &mut AsyncApp| {
            if let Ok(Ok(fresh)) = spawn_bg(async move { api::poll_detail(pid).await }).await {
                if !fresh.options.is_empty() {
                    store.update(cx, |s, cx| {
                        if !s.logged_in || s.session_gen != sess_gen {
                            return;
                        }
                        s.cache_poll_info(pid, fresh.clone());
                        s.poll_prefill = Some(fresh);
                        cx.notify();
                    });
                }
            }
        })
        .detach();
    }
}

/// Mở modal chi tiết bình chọn và tự đồng bộ dữ liệu mới nhất từ server + danh sách thành viên nhóm.
pub fn open_poll_detail(store: Entity<AppStore>, mut state: api::PollModalState, cx: &mut App) {
    let pid = state.poll.poll_id;
    let (sess_gen, need_group_info) = store.update(cx, |s, cx| {
        if pid > 0 {
            if let Some(cached) = s.poll_cache.get(&pid) {
                if cached.options.len() >= state.poll.options.len() {
                    state.poll = cached.clone();
                }
            } else {
                s.cache_poll_info(pid, state.poll.clone());
            }
        }
        s.poll_detail_edit = false;
        s.poll_detail_modal = Some(state);
        cx.notify();

        let tid_now = s.active.clone().unwrap_or_default();
        let is_group = s.logged_in
            && !tid_now.is_empty()
            && s.threads.iter().any(|th| th.id == tid_now && th.group);
        let need = if is_group && (s.group_info.members.is_empty() || s.group_info.id != tid_now) {
            Some(tid_now)
        } else {
            None
        };
        (s.session_gen, need)
    });

    if let Some(tid_now) = need_group_info {
        let st = store.clone();
        cx.spawn(async move |cx: &mut AsyncApp| {
            let tid_bg = tid_now.clone();
            if let Ok(g) = spawn_bg(async move { api::group_info(&tid_bg).await }).await {
                if !g.id.is_empty() || !g.members.is_empty() || g.total > 0 {
                    st.update(cx, |s, cx| {
                        if !s.logged_in || s.session_gen != sess_gen {
                            return;
                        }
                        s.cache_group_info(tid_now.clone(), g.clone());
                        if s.active.as_deref() == Some(tid_now.as_str()) {
                            s.set_group_info(g);
                            cx.notify();
                        }
                    });
                }
            }
        })
        .detach();
    }

    if pid > 0 {
        poll_refresh_cache(store, pid, cx);
    }
}

/// Làm mới cache 1 bình chọn từ server để cả bubble preview lẫn modal chi tiết đồng bộ tức thì.
pub fn poll_refresh_cache(store: Entity<AppStore>, poll_id: i64, cx: &mut App) {
    let (logged_in, sess_gen) = {
        let s = store.read(cx);
        (s.logged_in, s.session_gen)
    };
    if !logged_in || poll_id <= 0 {
        return;
    }
    cx.spawn(async move |cx: &mut AsyncApp| {
        if let Ok(Ok(fresh)) = spawn_bg(async move { api::poll_detail(poll_id).await }).await {
            store.update(cx, |s, cx| {
                if !s.logged_in || s.session_gen != sess_gen {
                    return;
                }
                let changed = s.poll_cache.get(&poll_id) != Some(&fresh);
                s.cache_poll_info(poll_id, fresh.clone());
                if let Some(modal) = s.poll_detail_modal.as_mut() {
                    if modal.poll.poll_id == poll_id {
                        modal.poll = fresh;
                    }
                }
                if changed {
                    s.poll_rev = s.poll_rev.wrapping_add(1);
                }
                cx.notify();
            });
        }
    })
    .detach();
}

/// Bình chọn / đổi lựa chọn (optimistic update + sync `poll_cache` & `poll_detail_modal`, rollback nếu lỗi).
pub fn poll_vote_now(store: Entity<AppStore>, poll_id: i64, option_ids: Vec<i64>, cx: &mut App) {
    if poll_id <= 0 {
        return;
    }
    let prepared: Option<(u64, Option<api::PollInfo>)> = store.update(cx, |s, cx| {
        if !s.logged_in {
            return None;
        }
        let current = s
            .poll_detail_modal
            .as_ref()
            .filter(|m| m.poll.poll_id == poll_id)
            .map(|m| m.poll.clone())
            .or_else(|| s.poll_cache.get(&poll_id).cloned());
        if let Some(ref cur) = current {
            let mut next = cur.clone();
            api::poll_apply_vote(&mut next, &option_ids);
            s.cache_poll_info(poll_id, next.clone());
            if let Some(modal) = s.poll_detail_modal.as_mut() {
                if modal.poll.poll_id == poll_id {
                    modal.poll = next;
                }
            }
            s.poll_rev = s.poll_rev.wrapping_add(1);
            cx.notify();
        }
        Some((s.session_gen, current))
    });
    let Some((sess_gen, backup)) = prepared else {
        return;
    };

    cx.spawn(async move |cx: &mut AsyncApp| {
        let ids_bg = option_ids.clone();
        let res = spawn_bg(async move {
            match api::poll_vote(poll_id, &ids_bg).await {
                Ok(Some(updated)) => Ok(Some(updated)),
                Ok(None) => Ok(api::poll_detail(poll_id).await.ok()),
                Err(e) => Err(e),
            }
        })
        .await;
        match res {
            Ok(Ok(Some(updated))) => {
                store.update(cx, |s, cx| {
                    if !s.logged_in || s.session_gen != sess_gen {
                        return;
                    }
                    s.cache_poll_info(poll_id, updated.clone());
                    if let Some(modal) = s.poll_detail_modal.as_mut() {
                        if modal.poll.poll_id == poll_id {
                            modal.poll = updated;
                        }
                    }
                    s.poll_rev = s.poll_rev.wrapping_add(1);
                    cx.notify();
                });
            }
            Ok(Ok(None)) => {
                store.update(cx, |s, cx| {
                    if !s.logged_in || s.session_gen != sess_gen {
                        return;
                    }
                    s.poll_rev = s.poll_rev.wrapping_add(1);
                    cx.notify();
                });
            }
            Ok(Err(err)) => {
                store.update(cx, |s, cx| {
                    if !s.logged_in || s.session_gen != sess_gen {
                        return;
                    }
                    if let Some(prev) = backup {
                        s.cache_poll_info(poll_id, prev.clone());
                        if let Some(modal) = s.poll_detail_modal.as_mut() {
                            if modal.poll.poll_id == poll_id {
                                modal.poll = prev;
                            }
                        }
                    }
                    s.poll_rev = s.poll_rev.wrapping_add(1);
                    s.show_toast(err, true, cx);
                });
            }
            Err(e) => toast_async_if_sess(&store, sess_gen, e.to_string(), true, cx),
        }
    })
    .detach();
}

/// Thêm phương án mới vào bình chọn đang mở (optimistic + sync `poll_cache` & `poll_detail_modal`).
pub fn poll_add_option_now(
    store: Entity<AppStore>,
    poll_id: i64,
    text: String,
    voted_ids: Vec<i64>,
    cx: &mut App,
) {
    let trimmed = text.trim().to_string();
    if poll_id <= 0 || trimmed.is_empty() {
        return;
    }
    let prepared: Option<(u64, Option<api::PollInfo>)> = store.update(cx, |s, cx| {
        if !s.logged_in {
            return None;
        }
        let current = s
            .poll_detail_modal
            .as_ref()
            .filter(|m| m.poll.poll_id == poll_id)
            .map(|m| m.poll.clone())
            .or_else(|| s.poll_cache.get(&poll_id).cloned());
        if let Some(ref cur) = current {
            let mut next = cur.clone();
            next.options.push(api::PollOption {
                id: -1,
                content: trimmed.clone(),
                votes: 0,
                voted: false,
                voters: Vec::new(),
            });
            s.cache_poll_info(poll_id, next.clone());
            if let Some(modal) = s.poll_detail_modal.as_mut() {
                if modal.poll.poll_id == poll_id {
                    modal.poll = next;
                }
            }
            s.poll_rev = s.poll_rev.wrapping_add(1);
            cx.notify();
        }
        Some((s.session_gen, current))
    });
    let Some((sess_gen, backup)) = prepared else {
        return;
    };

    cx.spawn(async move |cx: &mut AsyncApp| {
        let res = spawn_bg(async move {
            match api::poll_add_option(poll_id, &[trimmed], &voted_ids).await {
                Ok(Some(updated)) => Ok(Some(updated)),
                Ok(None) => Ok(api::poll_detail(poll_id).await.ok()),
                Err(e) => Err(e),
            }
        })
        .await;
        match res {
            Ok(Ok(Some(updated))) => {
                store.update(cx, |s, cx| {
                    if !s.logged_in || s.session_gen != sess_gen {
                        return;
                    }
                    s.cache_poll_info(poll_id, updated.clone());
                    if let Some(modal) = s.poll_detail_modal.as_mut() {
                        if modal.poll.poll_id == poll_id {
                            modal.poll = updated;
                        }
                    }
                    s.poll_rev = s.poll_rev.wrapping_add(1);
                    cx.notify();
                });
            }
            Ok(Ok(None)) => {
                store.update(cx, |s, cx| {
                    if !s.logged_in || s.session_gen != sess_gen {
                        return;
                    }
                    s.poll_rev = s.poll_rev.wrapping_add(1);
                    cx.notify();
                });
            }
            Ok(Err(err)) => {
                store.update(cx, |s, cx| {
                    if !s.logged_in || s.session_gen != sess_gen {
                        return;
                    }
                    if let Some(prev) = backup {
                        s.cache_poll_info(poll_id, prev.clone());
                        if let Some(modal) = s.poll_detail_modal.as_mut() {
                            if modal.poll.poll_id == poll_id {
                                modal.poll = prev;
                            }
                        }
                    }
                    s.poll_rev = s.poll_rev.wrapping_add(1);
                    s.show_toast(err, true, cx);
                });
            }
            Err(e) => toast_async_if_sess(&store, sess_gen, e.to_string(), true, cx),
        }
    })
    .detach();
}

/// Khoá bình chọn và cập nhật `poll_cache` + đóng modal chi tiết.
pub fn poll_lock_now(store: Entity<AppStore>, poll_id: i64, cx: &mut App) {
    let (logged_in, sess_gen) = {
        let s = store.read(cx);
        (s.logged_in, s.session_gen)
    };
    if !logged_in || poll_id <= 0 {
        return;
    }
    cx.spawn(async move |cx: &mut AsyncApp| {
        let res = spawn_bg(async move { api::poll_lock(poll_id).await }).await;
        match res {
            Ok(Ok(())) => {
                store.update(cx, |s, cx| {
                    if !s.logged_in || s.session_gen != sess_gen {
                        return;
                    }
                    let lang = s.lang();
                    if let Some(cached) = s.poll_cache.get_mut(&poll_id) {
                        cached.closed = true;
                    }
                    if let Some(modal) = s.poll_detail_modal.as_mut() {
                        if modal.poll.poll_id == poll_id {
                            modal.poll.closed = true;
                        }
                    }
                    s.poll_detail_modal = None;
                    s.poll_detail_edit = false;
                    s.poll_rev = s.poll_rev.wrapping_add(1);
                    s.show_toast(t(lang, "Đã khoá bình chọn", "Poll closed"), false, cx);
                });
            }
            Ok(Err(err)) => toast_async_if_sess(&store, sess_gen, err, true, cx),
            Err(e) => toast_async_if_sess(&store, sess_gen, e.to_string(), true, cx),
        }
    })
    .detach();
}

// ---------------------------------------------------------------------------
// Hồ sơ cá nhân, Danh bạ, Bạn bè, Lời mời kết bạn & Thông báo
// ---------------------------------------------------------------------------

/// Nạp profile của mình (`me-v2`): tên + avatar rail đúng người.
pub fn load_me(store: Entity<AppStore>, cx: &mut App) {
    let (logged_in, sess_gen) = {
        let s = store.read(cx);
        (s.logged_in, s.session_gen)
    };
    if !logged_in {
        return;
    }
    cx.spawn(async move |cx: &mut AsyncApp| {
        if let Ok(me) = spawn_bg(async move { api::own_profile().await }).await {
            store.update(cx, |s, cx| {
                if !s.logged_in || s.session_gen != sess_gen {
                    return;
                }
                if !me.uid.is_empty() && s.my_uid.is_empty() {
                    s.my_uid = me.uid.clone();
                }
                s.me = me;
                cx.notify();
            });
        }
    })
    .detach();
}

pub fn update_own_profile_now(
    store: Entity<AppStore>,
    name: String,
    gender: i64,
    dob: String,
    cx: &mut App,
) {
    let (logged_in, sess_gen) = {
        let s = store.read(cx);
        (s.logged_in, s.session_gen)
    };
    if !logged_in {
        return;
    }
    cx.spawn(async move |cx: &mut AsyncApp| {
        let res = spawn_bg(async move { api::update_own_profile(&name, gender, &dob).await }).await;
        match res {
            Ok(Ok(())) => {
                let lang = lang_of(&store, cx);
                toast_async_if_sess(
                    &store,
                    sess_gen,
                    t(lang, "Đã cập nhật hồ sơ cá nhân", "Profile updated"),
                    false,
                    cx,
                );
                let st = store.clone();
                cx.update(|cx| load_me(st, cx));
            }
            Ok(Err(e)) => toast_async_if_sess(&store, sess_gen, e, true, cx),
            Err(e) => toast_async_if_sess(&store, sess_gen, e.to_string(), true, cx),
        }
    })
    .detach();
}

pub fn upload_own_avatar_now(
    store: Entity<AppStore>,
    path: String,
    zoom: f32,
    off_x: f32,
    off_y: f32,
    cx: &mut App,
) {
    let (logged_in, sess_gen) = {
        let s = store.read(cx);
        (s.logged_in, s.session_gen)
    };
    if !logged_in {
        return;
    }
    cx.spawn(async move |cx: &mut AsyncApp| {
        let res = spawn_bg(async move {
            api::upload_profile_avatar(&path, zoom, off_x, off_y).await?;
            Ok::<api::MeProfile, String>(api::own_profile().await)
        })
        .await;
        match res {
            Ok(Ok(fresh)) => {
                store.update(cx, |s, cx| {
                    if !s.logged_in || s.session_gen != sess_gen {
                        return;
                    }
                    let lang = s.lang();
                    if !fresh.uid.is_empty() || !fresh.avatar.is_empty() {
                        s.me = fresh;
                    }
                    s.show_toast(
                        t(lang, "Đã cập nhật ảnh đại diện", "Profile photo updated"),
                        false,
                        cx,
                    );
                });
            }
            Ok(Err(e)) => toast_async_if_sess(&store, sess_gen, e, true, cx),
            Err(e) => toast_async_if_sess(&store, sess_gen, e.to_string(), true, cx),
        }
    })
    .detach();
}

pub fn load_contacts_now(store: Entity<AppStore>, cx: &mut App) {
    load_contacts_inner(store, false, cx);
}

pub fn load_contacts_force(store: Entity<AppStore>, cx: &mut App) {
    load_contacts_inner(store, true, cx);
}

fn load_contacts_inner(store: Entity<AppStore>, force: bool, cx: &mut App) {
    let sess_opt = store.update(cx, |s, cx| {
        if !s.logged_in || s.friends_loading {
            return None;
        }
        s.friends_loading = true;
        cx.notify();
        Some(s.session_gen)
    });
    let Some(sess_gen) = sess_opt else {
        return;
    };
    let st_bg = store.clone();
    cx.spawn(async move |cx: &mut AsyncApp| {
        let res = spawn_bg(async move { api::friends_list_refresh(force).await }).await;
        let aliases = spawn_bg(async { tokio::task::spawn_blocking(api::user_aliases).await })
            .await
            .ok()
            .and_then(|r| r.ok());
        match res {
            Ok(Ok(list)) => {
                st_bg.update(cx, |s, cx| {
                    if !s.logged_in || s.session_gen != sess_gen {
                        return;
                    }
                    if !list.is_empty() {
                        for th in &mut s.threads {
                            if !th.group && !th.oa && !th.cloud {
                                if let Some(f) = list.iter().find(|x| x.uid == th.id) {
                                    if !f.avatar.is_empty() && th.avatar != f.avatar {
                                        th.avatar = f.avatar.clone();
                                    }
                                    if f.online && th.presence != "online" {
                                        th.presence = "online".to_string();
                                    }
                                }
                            }
                        }
                    }
                    if let Some(a) = aliases {
                        s.set_user_aliases(a);
                    }
                    s.friends = list;
                    s.friends_loading = false;
                    cx.notify();
                });
            }
            Ok(Err(e)) => {
                st_bg.update(cx, |s, cx| {
                    if !s.logged_in || s.session_gen != sess_gen {
                        return;
                    }
                    s.friends_loading = false;
                    s.show_toast(e, true, cx);
                });
            }
            Err(e) => {
                st_bg.update(cx, |s, cx| {
                    if !s.logged_in || s.session_gen != sess_gen {
                        return;
                    }
                    s.friends_loading = false;
                    s.show_toast(e.to_string(), true, cx);
                });
            }
        }
    })
    .detach();
    load_friend_requests_now(store, cx);
}

pub fn load_friend_requests_now(store: Entity<AppStore>, cx: &mut App) {
    let sess_opt = store.update(cx, |s, cx| {
        if !s.logged_in || s.reqs_loading {
            return None;
        }
        s.reqs_loading = true;
        cx.notify();
        Some(s.session_gen)
    });
    let Some(sess_gen) = sess_opt else {
        return;
    };
    cx.spawn(async move |cx: &mut AsyncApp| {
        let res = spawn_bg(async move {
            tokio::join!(
                api::friend_requests_incoming(),
                api::friend_requests_sent()
            )
        })
        .await;
        if let Ok((inc, sent)) = res {
            let valid = store.update(cx, |s, cx| {
                if !s.logged_in || s.session_gen != sess_gen {
                    return false;
                }
                if let Ok(list) = inc {
                    s.incoming_reqs = list;
                }
                if let Ok(list) = sent {
                    s.sent_reqs = list;
                }
                s.reqs_loading = false;
                cx.notify();
                true
            });
            if valid {
                let st = store.clone();
                cx.update(|cx| load_notifications_now(st, cx));
            }
        } else {
            store.update(cx, |s, cx| {
                if !s.logged_in || s.session_gen != sess_gen {
                    return;
                }
                s.reqs_loading = false;
                cx.notify();
            });
        }
    })
    .detach();
}

pub fn load_notifications_now(store: Entity<AppStore>, cx: &mut App) {
    let prepared = store.update(cx, |s, cx| {
        if !s.logged_in || s.notifs_loading {
            return None;
        }
        s.notifs_loading = true;
        let my_name = if !s.me.name.trim().is_empty() {
            s.me.name.clone()
        } else {
            s.account.clone()
        };
        let out = (
            s.session_gen,
            my_name,
            s.threads.clone(),
            s.incoming_reqs.clone(),
            !s.notifs_state_loaded,
        );
        cx.notify();
        Some(out)
    });
    let Some((sess_gen, my_name, threads, incoming_reqs, need_state)) = prepared else {
        return;
    };
    cx.spawn(async move |cx: &mut AsyncApp| {
        let res = spawn_bg(async move {
            let persisted = if need_state {
                Some(
                    tokio::task::spawn_blocking(api::load_notif_read_state)
                        .await
                        .unwrap_or_default(),
                )
            } else {
                None
            };
            let items = api::load_notifications(&my_name, &threads, &incoming_reqs).await;
            (items, persisted)
        })
        .await;
        store.update(cx, |s, cx| {
            if !s.logged_in || s.session_gen != sess_gen {
                return;
            }
            if let Ok((items, persisted)) = res {
                if let Some((seen_ts, read_ids)) = persisted {
                    s.notifs_seen_ts = s.notifs_seen_ts.max(seen_ts);
                    s.extend_notif_read_ids(read_ids);
                    s.notifs_state_loaded = true;
                }
                s.notifications = items;
            }
            s.notifs_loading = false;
            cx.notify();
        });
    })
    .detach();
}

/// Mở khung chat với 1 thread/uid (từ Danh bạ, Hồ sơ bạn bè, thành viên nhóm, hoặc sau khi tạo nhóm).
pub fn open_direct_chat(store: Entity<AppStore>, tid: String, cx: &mut App) {
    crate::app::chat_actions::open_direct_chat(store, tid, cx);
}

pub fn refresh_friends_silent(store: Entity<AppStore>, cx: &mut App) {
    let (logged_in, sess_gen) = {
        let s = store.read(cx);
        (s.logged_in, s.session_gen)
    };
    if !logged_in {
        return;
    }
    cx.spawn(async move |cx: &mut AsyncApp| {
        let res = spawn_bg(async move {
            let friends = api::friends_list().await;
            let (inc, sent) = tokio::join!(
                api::friend_requests_incoming(),
                api::friend_requests_sent()
            );
            (friends, inc, sent)
        })
        .await;
        let aliases = spawn_bg(async { tokio::task::spawn_blocking(api::user_aliases).await })
            .await
            .ok()
            .and_then(|r| r.ok());
        if let Ok((friends, inc, sent)) = res {
            store.update(cx, |s, cx| {
                if !s.logged_in || s.session_gen != sess_gen {
                    return;
                }
                if let Some(a) = aliases {
                    s.set_user_aliases(a);
                }
                if let Ok(list) = friends {
                    s.friends = list;
                }
                if let Ok(list) = inc {
                    s.incoming_reqs = list;
                }
                if let Ok(list) = sent {
                    s.sent_reqs = list;
                }
                cx.notify();
            });
        }
    })
    .detach();
}

pub fn accept_friend_now(store: Entity<AppStore>, uid: String, name: String, cx: &mut App) {
    let (logged_in, sess_gen) = {
        let s = store.read(cx);
        (s.logged_in, s.session_gen)
    };
    if !logged_in {
        return;
    }
    cx.spawn(async move |cx: &mut AsyncApp| {
        let uid_bg = uid.clone();
        let res = spawn_bg(async move { api::accept_friend(&uid_bg).await }).await;
        match res {
            Ok(Ok(())) => {
                let valid = store.update(cx, |s, cx| {
                    if !s.logged_in || s.session_gen != sess_gen {
                        return false;
                    }
                    let accepted_avatar = s
                        .incoming_reqs
                        .iter()
                        .find(|r| r.uid == uid)
                        .map(|r| r.avatar.clone())
                        .unwrap_or_default();
                    s.incoming_reqs.retain(|r| r.uid != uid);
                    if !s.friends.iter().any(|f| f.uid == uid) {
                        s.friends.push(api::FriendItem {
                            uid: uid.clone(),
                            name: name.clone(),
                            avatar: accepted_avatar,
                            ..Default::default()
                        });
                        s.friends
                            .sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
                    }
                    let msg = if s.lang().is_en() {
                        format!("Accepted friend request from {name}")
                    } else {
                        format!("Đã đồng ý kết bạn với {name}")
                    };
                    s.show_toast(msg, false, cx);
                    true
                });
                if !valid {
                    return;
                }
                let st = store.clone();
                cx.update(|cx| load_contacts_now(st, cx));
                refresh_threads_async(store.clone(), cx).await;
                let _ = spawn_bg(async move {
                    tokio::time::sleep(Duration::from_millis(700)).await;
                })
                .await;
                let st2 = store.clone();
                cx.update(|cx| {
                    let s = st2.read(cx);
                    if s.logged_in && s.session_gen == sess_gen {
                        refresh_friends_silent(st2, cx);
                    }
                });
            }
            Ok(Err(e)) => toast_async_if_sess(&store, sess_gen, e, true, cx),
            Err(e) => toast_async_if_sess(&store, sess_gen, e.to_string(), true, cx),
        }
    })
    .detach();
}

pub fn reject_friend_now(store: Entity<AppStore>, uid: String, cx: &mut App) {
    let (logged_in, sess_gen) = {
        let s = store.read(cx);
        (s.logged_in, s.session_gen)
    };
    if !logged_in {
        return;
    }
    cx.spawn(async move |cx: &mut AsyncApp| {
        let uid_bg = uid.clone();
        let res = spawn_bg(async move { api::reject_friend(&uid_bg).await }).await;
        match res {
            Ok(Ok(())) => {
                let valid = store.update(cx, |s, cx| {
                    if !s.logged_in || s.session_gen != sess_gen {
                        return false;
                    }
                    s.incoming_reqs.retain(|r| r.uid != uid);
                    let lang = s.lang();
                    s.show_toast(
                        t(
                            lang,
                            "Đã từ chối lời mời kết bạn",
                            "Declined friend request",
                        ),
                        false,
                        cx,
                    );
                    true
                });
                if valid {
                    let st = store.clone();
                    cx.update(|cx| load_notifications_now(st, cx));
                }
            }
            Ok(Err(e)) => toast_async_if_sess(&store, sess_gen, e, true, cx),
            Err(e) => toast_async_if_sess(&store, sess_gen, e.to_string(), true, cx),
        }
    })
    .detach();
}

pub fn undo_friend_req_now(store: Entity<AppStore>, uid: String, cx: &mut App) {
    let (logged_in, sess_gen) = {
        let s = store.read(cx);
        (s.logged_in, s.session_gen)
    };
    if !logged_in {
        return;
    }
    cx.spawn(async move |cx: &mut AsyncApp| {
        let uid_bg = uid.clone();
        let res = spawn_bg(async move { api::undo_friend_request(&uid_bg).await }).await;
        match res {
            Ok(Ok(())) => {
                store.update(cx, |s, cx| {
                    if !s.logged_in || s.session_gen != sess_gen {
                        return;
                    }
                    s.sent_reqs.retain(|r| r.uid != uid);
                    let lang = s.lang();
                    s.show_toast(
                        t(
                            lang,
                            "Đã thu hồi lời mời kết bạn",
                            "Withdrew friend request",
                        ),
                        false,
                        cx,
                    );
                });
            }
            Ok(Err(e)) => toast_async_if_sess(&store, sess_gen, e, true, cx),
            Err(e) => toast_async_if_sess(&store, sess_gen, e.to_string(), true, cx),
        }
    })
    .detach();
}

pub fn send_friend_req_now(
    store: Entity<AppStore>,
    uid: String,
    name: String,
    msg: String,
    cx: &mut App,
) {
    let (logged_in, sess_gen) = {
        let s = store.read(cx);
        (s.logged_in, s.session_gen)
    };
    if !logged_in {
        return;
    }
    cx.spawn(async move |cx: &mut AsyncApp| {
        let res = spawn_bg(async move { api::send_friend_request(&uid, &msg).await }).await;
        match res {
            Ok(Ok(())) => {
                let lang = lang_of(&store, cx);
                let text = if lang.is_en() {
                    format!("Sent friend request to {name}")
                } else {
                    format!("Đã gửi lời mời kết bạn tới {name}")
                };
                toast_async_if_sess(&store, sess_gen, text, false, cx);
                let st = store.clone();
                cx.update(|cx| {
                    let s = st.read(cx);
                    if s.logged_in && s.session_gen == sess_gen {
                        load_friend_requests_now(st, cx);
                    }
                });
            }
            Ok(Err(e)) => toast_async_if_sess(&store, sess_gen, e, true, cx),
            Err(e) => toast_async_if_sess(&store, sess_gen, e.to_string(), true, cx),
        }
    })
    .detach();
}

pub fn remove_friend_now(store: Entity<AppStore>, uid: String, name: String, cx: &mut App) {
    let (logged_in, sess_gen) = {
        let s = store.read(cx);
        (s.logged_in, s.session_gen)
    };
    if !logged_in {
        return;
    }
    cx.spawn(async move |cx: &mut AsyncApp| {
        let uid_bg = uid.clone();
        let res = spawn_bg(async move { api::remove_friend(&uid_bg).await }).await;
        match res {
            Ok(Ok(())) => {
                store.update(cx, |s, cx| {
                    if !s.logged_in || s.session_gen != sess_gen {
                        return;
                    }
                    s.friends.retain(|f| f.uid != uid);
                    let text = if s.lang().is_en() {
                        format!("Unfriended {name}")
                    } else {
                        format!("Đã huỷ kết bạn với {name}")
                    };
                    s.show_toast(text, false, cx);
                });
            }
            Ok(Err(e)) => toast_async_if_sess(&store, sess_gen, e, true, cx),
            Err(e) => toast_async_if_sess(&store, sess_gen, e.to_string(), true, cx),
        }
    })
    .detach();
}

pub fn block_friend_now(store: Entity<AppStore>, uid: String, block: bool, cx: &mut App) {
    let (logged_in, sess_gen) = {
        let s = store.read(cx);
        (s.logged_in, s.session_gen)
    };
    if !logged_in {
        return;
    }
    cx.spawn(async move |cx: &mut AsyncApp| {
        let res = spawn_bg(async move { api::set_block_friend(&uid, block).await }).await;
        match res {
            Ok(Ok(())) => {
                let lang = lang_of(&store, cx);
                let msg = if block {
                    t(lang, "Đã chặn người dùng", "User blocked")
                } else {
                    t(lang, "Đã bỏ chặn người dùng", "User unblocked")
                };
                toast_async_if_sess(&store, sess_gen, msg, false, cx);
            }
            Ok(Err(e)) => toast_async_if_sess(&store, sess_gen, e, true, cx),
            Err(e) => toast_async_if_sess(&store, sess_gen, e.to_string(), true, cx),
        }
    })
    .detach();
}

pub fn block_feed_now(store: Entity<AppStore>, uid: String, block: bool, cx: &mut App) {
    let (logged_in, sess_gen) = {
        let s = store.read(cx);
        (s.logged_in, s.session_gen)
    };
    if !logged_in {
        return;
    }
    cx.spawn(async move |cx: &mut AsyncApp| {
        let res = spawn_bg(async move { api::set_block_feed(&uid, block).await }).await;
        match res {
            Ok(Ok(())) => {
                let lang = lang_of(&store, cx);
                let msg = if block {
                    t(lang, "Đã chặn xem Nhật ký", "Blocked from viewing Moments")
                } else {
                    t(lang, "Đã bỏ chặn xem Nhật ký", "Unblocked Moments")
                };
                toast_async_if_sess(&store, sess_gen, msg, false, cx);
            }
            Ok(Err(e)) => toast_async_if_sess(&store, sess_gen, e, true, cx),
            Err(e) => toast_async_if_sess(&store, sess_gen, e.to_string(), true, cx),
        }
    })
    .detach();
}

// ---------------------------------------------------------------------------
// Quản trị nhóm (tạo nhóm, mời thành viên, kick, rời, giải tán, cài đặt, link, avatar)
// ---------------------------------------------------------------------------

pub fn create_group_now(
    store: Entity<AppStore>,
    name: String,
    members: Vec<String>,
    cx: &mut App,
) {
    let (logged_in, sess_gen) = {
        let s = store.read(cx);
        (s.logged_in, s.session_gen)
    };
    if !logged_in {
        return;
    }
    if members.len() < 2 {
        store.update(cx, |s, cx| {
            let lang = s.lang();
            s.show_toast(
                t(
                    lang,
                    "Chọn tối thiểu 2 thành viên để tạo nhóm",
                    "Select at least 2 members to create a group",
                ),
                true,
                cx,
            );
        });
        return;
    }
    cx.spawn(async move |cx: &mut AsyncApp| {
        let res = spawn_bg(async move { api::create_group(&name, &members).await }).await;
        match res {
            Ok(Ok(gid)) => {
                let valid = store.update(cx, |s, cx| {
                    if !s.logged_in || s.session_gen != sess_gen {
                        return false;
                    }
                    let lang = s.lang();
                    s.create_group_open = false;
                    s.show_toast(t(lang, "Đã tạo nhóm mới", "New group created"), false, cx);
                    true
                });
                if !valid {
                    return;
                }
                refresh_threads_async(store.clone(), cx).await;
                if !gid.is_empty() {
                    let st = store.clone();
                    cx.update(|cx| {
                        let s = st.read(cx);
                        if s.logged_in && s.session_gen == sess_gen {
                            open_direct_chat(st, gid, cx);
                        }
                    });
                }
            }
            Ok(Err(e)) => toast_async_if_sess(&store, sess_gen, e, true, cx),
            Err(e) => toast_async_if_sess(&store, sess_gen, e.to_string(), true, cx),
        }
    })
    .detach();
}

pub fn invite_members_now(
    store: Entity<AppStore>,
    gid: String,
    members: Vec<String>,
    cx: &mut App,
) {
    let (logged_in, sess_gen) = {
        let s = store.read(cx);
        (s.logged_in, s.session_gen)
    };
    if !logged_in || gid.is_empty() || members.is_empty() {
        return;
    }
    cx.spawn(async move |cx: &mut AsyncApp| {
        let res = spawn_bg(async move { api::group_invite_members(&gid, &members).await }).await;
        match res {
            Ok(Ok(())) => {
                let valid = store.update(cx, |s, cx| {
                    if !s.logged_in || s.session_gen != sess_gen {
                        return false;
                    }
                    let lang = s.lang();
                    s.invite_group_open = false;
                    s.show_toast(
                        t(lang, "Đã thêm thành viên vào nhóm", "Added members to group"),
                        false,
                        cx,
                    );
                    true
                });
                if valid {
                    let st = store.clone();
                    cx.update(|cx| load_info_now(st, cx));
                }
            }
            Ok(Err(e)) => toast_async_if_sess(&store, sess_gen, e, true, cx),
            Err(e) => toast_async_if_sess(&store, sess_gen, e.to_string(), true, cx),
        }
    })
    .detach();
}

pub fn group_kick_member_now(
    store: Entity<AppStore>,
    gid: String,
    member_uid: String,
    member_name: String,
    cx: &mut App,
) {
    let (logged_in, sess_gen) = {
        let s = store.read(cx);
        (s.logged_in, s.session_gen)
    };
    if !logged_in {
        return;
    }
    cx.spawn(async move |cx: &mut AsyncApp| {
        let res =
            spawn_bg(async move { api::group_remove_members(&gid, &[member_uid]).await }).await;
        match res {
            Ok(Ok(())) => {
                let lang = lang_of(&store, cx);
                let msg = if lang.is_en() {
                    format!("Removed {member_name} from group")
                } else {
                    format!("Đã mời {member_name} ra khỏi nhóm")
                };
                toast_async_if_sess(&store, sess_gen, msg, false, cx);
                let st = store.clone();
                cx.update(|cx| {
                    let s = st.read(cx);
                    if s.logged_in && s.session_gen == sess_gen {
                        load_info_now(st, cx);
                    }
                });
            }
            Ok(Err(e)) => toast_async_if_sess(&store, sess_gen, e, true, cx),
            Err(e) => toast_async_if_sess(&store, sess_gen, e.to_string(), true, cx),
        }
    })
    .detach();
}

pub fn group_leave_now(store: Entity<AppStore>, gid: String, name: String, cx: &mut App) {
    let (logged_in, sess_gen) = {
        let s = store.read(cx);
        (s.logged_in, s.session_gen)
    };
    if !logged_in {
        return;
    }
    cx.spawn(async move |cx: &mut AsyncApp| {
        let gid_bg = gid.clone();
        let res = spawn_bg(async move { api::group_leave(&gid_bg, false).await }).await;
        match res {
            Ok(Ok(())) => {
                let valid = store.update(cx, |s, cx| {
                    if !s.logged_in || s.session_gen != sess_gen {
                        return false;
                    }
                    if s.active.as_deref() == Some(gid.as_str()) {
                        s.active = None;
                        s.show_info = false;
                    }
                    let msg = if s.lang().is_en() {
                        format!("Left group {name}")
                    } else {
                        format!("Đã rời nhóm {name}")
                    };
                    s.show_toast(msg, false, cx);
                    true
                });
                if valid {
                    refresh_threads_async(store, cx).await;
                }
            }
            Ok(Err(e)) => toast_async_if_sess(&store, sess_gen, e, true, cx),
            Err(e) => toast_async_if_sess(&store, sess_gen, e.to_string(), true, cx),
        }
    })
    .detach();
}

pub fn group_disperse_now(store: Entity<AppStore>, gid: String, name: String, cx: &mut App) {
    let (logged_in, sess_gen) = {
        let s = store.read(cx);
        (s.logged_in, s.session_gen)
    };
    if !logged_in {
        return;
    }
    cx.spawn(async move |cx: &mut AsyncApp| {
        let gid_bg = gid.clone();
        let res = spawn_bg(async move { api::group_disperse(&gid_bg).await }).await;
        match res {
            Ok(Ok(())) => {
                let valid = store.update(cx, |s, cx| {
                    if !s.logged_in || s.session_gen != sess_gen {
                        return false;
                    }
                    s.group_popup_open = false;
                    s.group_popup_settings = false;
                    if s.active.as_deref() == Some(gid.as_str()) {
                        s.active = None;
                        s.show_info = false;
                    }
                    let msg = if s.lang().is_en() {
                        format!("Disbanded group {name}")
                    } else {
                        format!("Đã giải tán nhóm {name}")
                    };
                    s.show_toast(msg, false, cx);
                    true
                });
                if valid {
                    refresh_threads_async(store, cx).await;
                }
            }
            Ok(Err(e)) => toast_async_if_sess(&store, sess_gen, e, true, cx),
            Err(e) => toast_async_if_sess(&store, sess_gen, e.to_string(), true, cx),
        }
    })
    .detach();
}

/// Cập nhật 1 tuỳ chọn quyền/cài đặt trong Quản lý nhóm (lạc quan trên UI, rollback nếu lỗi).
pub fn update_group_settings_now(
    store: Entity<AppStore>,
    gid: String,
    next: api::GroupSettings,
    cx: &mut App,
) {
    let prepared = store.update(cx, |s, cx| {
        if !s.logged_in {
            return None;
        }
        let prev = s.group_info.settings.clone();
        s.group_info.settings = next.clone();
        cx.notify();
        Some((s.session_gen, prev))
    });
    let Some((sess_gen, prev)) = prepared else {
        return;
    };
    cx.spawn(async move |cx: &mut AsyncApp| {
        let gid_bg = gid.clone();
        let res = spawn_bg(async move { api::update_group_settings(&gid_bg, &next).await }).await;
        match res {
            Ok(Ok(())) => {
                let lang = lang_of(&store, cx);
                toast_async_if_sess(
                    &store,
                    sess_gen,
                    t(lang, "Đã cập nhật cài đặt nhóm", "Group settings updated"),
                    false,
                    cx,
                );
            }
            Ok(Err(e)) => {
                store.update(cx, |s, cx| {
                    if !s.logged_in || s.session_gen != sess_gen {
                        return;
                    }
                    if s.group_info.id == gid {
                        s.group_info.settings = prev;
                    }
                    s.show_toast(e, true, cx);
                });
            }
            Err(e) => {
                store.update(cx, |s, cx| {
                    if !s.logged_in || s.session_gen != sess_gen {
                        return;
                    }
                    if s.group_info.id == gid {
                        s.group_info.settings = prev;
                    }
                    s.show_toast(e.to_string(), true, cx);
                });
            }
        }
    })
    .detach();
}

/// Bật/tắt link tham gia nhóm trong Quản lý nhóm.
pub fn toggle_group_link_now(store: Entity<AppStore>, gid: String, enabled: bool, cx: &mut App) {
    let prepared = store.update(cx, |s, cx| {
        if !s.logged_in {
            return None;
        }
        let prev = s.group_info.settings.enable_link;
        s.group_info.settings.enable_link = enabled;
        cx.notify();
        Some((s.session_gen, prev))
    });
    let Some((sess_gen, prev)) = prepared else {
        return;
    };
    cx.spawn(async move |cx: &mut AsyncApp| {
        let gid_bg = gid.clone();
        let res =
            spawn_bg(async move { api::set_group_link_enabled(&gid_bg, enabled).await }).await;
        match res {
            Ok(Ok(())) => {
                let lang = lang_of(&store, cx);
                let msg = if enabled {
                    t(lang, "Đã bật link tham gia nhóm", "Group invite link enabled")
                } else {
                    t(
                        lang,
                        "Đã tắt link tham gia nhóm",
                        "Group invite link disabled",
                    )
                };
                toast_async_if_sess(&store, sess_gen, msg, false, cx);
            }
            Ok(Err(e)) => {
                store.update(cx, |s, cx| {
                    if !s.logged_in || s.session_gen != sess_gen {
                        return;
                    }
                    if s.group_info.id == gid {
                        s.group_info.settings.enable_link = prev;
                    }
                    s.show_toast(e, true, cx);
                });
            }
            Err(e) => {
                store.update(cx, |s, cx| {
                    if !s.logged_in || s.session_gen != sess_gen {
                        return;
                    }
                    if s.group_info.id == gid {
                        s.group_info.settings.enable_link = prev;
                    }
                    s.show_toast(e.to_string(), true, cx);
                });
            }
        }
    })
    .detach();
}

/// Mở hộp thoại chọn ảnh và đổi ảnh đại diện nhóm (`/api/group/upavatar`).
pub fn pick_and_upload_group_avatar(store: Entity<AppStore>, gid: String, cx: &mut App) {
    let (logged_in, sess_gen, lang) = {
        let s = store.read(cx);
        (s.logged_in, s.session_gen, s.lang())
    };
    if !logged_in {
        return;
    }
    cx.spawn(async move |cx: &mut AsyncApp| {
        let title = t(lang, "Chọn ảnh đại diện nhóm", "Choose group avatar").to_string();
        let filter_label = t(lang, "Hình ảnh", "Images").to_string();
        let picked = spawn_bg(async move {
            rfd::AsyncFileDialog::new()
                .set_title(&title)
                .add_filter(&filter_label, &["png", "jpg", "jpeg", "webp"])
                .pick_file()
                .await
                .map(|h| h.path().to_string_lossy().to_string())
        })
        .await;
        let Ok(Some(path)) = picked else {
            return;
        };
        let still_valid = cx.update(|cx| {
            let s = store.read(cx);
            s.logged_in && s.session_gen == sess_gen
        });
        if !still_valid {
            return;
        }
        toast_async_if_sess(
            &store,
            sess_gen,
            t(lang, "Đang cập nhật ảnh nhóm…", "Updating group avatar…"),
            false,
            cx,
        );
        let gid_bg = gid.clone();
        let res = spawn_bg(async move { api::upload_group_avatar(&gid_bg, &path).await }).await;
        match res {
            Ok(Ok(new_url)) => {
                let valid = store.update(cx, |s, cx| {
                    if !s.logged_in || s.session_gen != sess_gen {
                        return false;
                    }
                    let lang = s.lang();
                    if !new_url.is_empty() {
                        if s.group_info.id == gid {
                            s.group_info.avatar = new_url.clone();
                        }
                        if let Some(cached) = s.group_info_cache.get_mut(&gid) {
                            cached.avatar = new_url.clone();
                        }
                        if let Some(th) = s.threads.iter_mut().find(|x| x.id == gid) {
                            th.avatar = new_url;
                        }
                    }
                    s.show_toast(
                        t(lang, "Đã đổi ảnh đại diện nhóm", "Group avatar updated"),
                        false,
                        cx,
                    );
                    true
                });
                if valid {
                    let st = store.clone();
                    cx.update(|cx| load_info_now(st, cx));
                    refresh_threads_async(store, cx).await;
                }
            }
            Ok(Err(e)) => toast_async_if_sess(&store, sess_gen, e, true, cx),
            Err(e) => toast_async_if_sess(&store, sess_gen, e.to_string(), true, cx),
        }
    })
    .detach();
}

/// Mở popup Thông tin nhóm thẳng vào màn con "Quản lý nhóm".
pub fn open_group_settings_popup(store: Entity<AppStore>, gid: String, cx: &mut App) {
    crate::app::chat_actions::select_thread(store.clone(), gid, cx);
    load_info_now(store.clone(), cx);
    store.update(cx, |s, cx| {
        s.group_popup_settings = true;
        s.group_popup_members = false;
        s.group_popup_open = true;
        cx.notify();
    });
}

/// Bấm avatar một hội thoại (sidebar/chat header):
/// - Nhóm → mở popup thông tin nhóm.
/// - Cá nhân 1-1 → mở popup `PersonCard`.
/// - OA / Cloud → mở panel thông tin hội thoại.
pub fn open_thread_profile(store: Entity<AppStore>, tid: String, cx: &mut App) {
    let found = store
        .read(cx)
        .threads
        .iter()
        .find(|th| th.id == tid)
        .cloned();
    if let Some(th) = found {
        if th.group {
            crate::app::chat_actions::select_thread(store.clone(), tid, cx);
            load_info_now(store.clone(), cx);
            store.update(cx, |s, cx| {
                s.group_popup_settings = false;
                s.group_popup_members = false;
                s.group_popup_open = true;
                cx.notify();
            });
            return;
        }
        if !th.oa && !th.cloud {
            open_person_card(
                store,
                api::GroupMember {
                    uid: th.id.clone(),
                    global: th.id.clone(),
                    name: th.name.clone(),
                    avatar: th.avatar.clone(),
                    ..Default::default()
                },
                cx,
            );
            return;
        }
    }
    crate::app::chat_actions::select_thread(store.clone(), tid, cx);
    store.update(cx, |s, cx| {
        s.info_tab = 0;
        s.show_info = true;
        cx.notify();
    });
    load_info_now(store, cx);
}

pub fn open_person_card(store: Entity<AppStore>, member: api::GroupMember, cx: &mut App) {
    store.update(cx, |s, cx| {
        s.person_card = Some(member);
        cx.notify();
    });
}

pub fn toggle_info(store: Entity<AppStore>, cx: &mut App) {
    let next = store.update(cx, |s, cx| {
        s.show_info = !s.show_info;
        if s.show_info {
            s.compact_sidebar_open = false;
            s.collapsed_drawer_open = false;
            s.info_drawer_gen = s.info_drawer_gen.wrapping_add(1);
        }
        cx.notify();
        s.show_info
    });
    if next {
        load_info_now(store, cx);
    }
}

// ---------------------------------------------------------------------------
// Thao tác hội thoại (ghim, tắt thông báo, ẩn/hiện, PIN ẩn, nhãn, xoá, biệt danh, đổi tên)
// ---------------------------------------------------------------------------

pub fn conv_now(store: Entity<AppStore>, kind: &'static str, on: bool, cx: &mut App) {
    let Some(tid) = store.read(cx).active.clone() else {
        return;
    };
    conv_for_thread(store, tid, kind, on, cx);
}

/// Ẩn hội thoại kèm tuỳ chọn mật mã 4 chữ số (chuẩn Zalo gốc).
pub fn hide_conv_now(store: Entity<AppStore>, tid: String, pin: Option<String>, cx: &mut App) {
    let (logged_in, sess_gen) = {
        let s = store.read(cx);
        (s.logged_in, s.session_gen)
    };
    if !logged_in {
        return;
    }
    match pin.as_deref() {
        Some(p) if !p.trim().is_empty() => {
            let p = p.trim().to_string();
            cx.spawn(async move |cx: &mut AsyncApp| {
                let p_bg = p.clone();
                let tid_bg = tid.clone();
                let res = spawn_bg(async move {
                    api::set_hidden_chat_pin(&p_bg).await?;
                    tokio::task::spawn_blocking(move || api::set_thread_pin(&tid_bg, Some(&p_bg)))
                        .await
                        .map_err(|e| e.to_string())??;
                    Ok::<(), String>(())
                })
                .await;
                match res {
                    Ok(Ok(())) => {
                        let st = store.clone();
                        cx.update(|cx| {
                            let cur_search = st.update(cx, |s, _cx| {
                                if !s.logged_in || s.session_gen != sess_gen {
                                    return None;
                                }
                                s.unlocked_hidden.remove(&tid);
                                if let Some(th) = s.threads.iter_mut().find(|x| x.id == tid) {
                                    th.pin_protected = true;
                                }
                                if s.active.as_deref() == Some(tid.as_str()) {
                                    s.active = None;
                                    s.show_info = false;
                                }
                                s.pin_check_query.clear();
                                s.pin_matched_tids.clear();
                                s.pin_check_gen = s.pin_check_gen.wrapping_add(1);
                                Some(s.search.clone())
                            });
                            if let Some(search_q) = cur_search {
                                conv_for_thread(st.clone(), tid, "hide", true, cx);
                                if search_q.trim().len() == 4 {
                                    schedule_pin_search_verify(st, search_q, cx);
                                }
                            }
                        });
                    }
                    Ok(Err(e)) => toast_async_if_sess(&store, sess_gen, e, true, cx),
                    Err(e) => toast_async_if_sess(&store, sess_gen, e.to_string(), true, cx),
                }
            })
            .detach();
        }
        _ => {
            cx.spawn(async move |cx: &mut AsyncApp| {
                let tid_bg = tid.clone();
                let _ = spawn_bg(async move {
                    tokio::task::spawn_blocking(move || api::set_thread_pin(&tid_bg, None)).await
                })
                .await;
                let st = store.clone();
                cx.update(|cx| {
                    let s = st.read(cx);
                    if s.logged_in && s.session_gen == sess_gen {
                        conv_for_thread(st, tid, "hide", true, cx);
                    }
                });
            })
            .detach();
        }
    }
}

/// Bỏ ẩn hội thoại + xoá mật mã kèm theo (nếu có).
pub fn unhide_conv_now(store: Entity<AppStore>, tid: String, cx: &mut App) {
    let sess_opt = store.update(cx, |s, cx| {
        if !s.logged_in {
            return None;
        }
        s.unlocked_hidden.remove(&tid);
        s.pin_matched_tids.remove(&tid);
        if let Some(th) = s.threads.iter_mut().find(|x| x.id == tid) {
            th.pin_protected = false;
        }
        cx.notify();
        Some(s.session_gen)
    });
    let Some(sess_gen) = sess_opt else {
        return;
    };
    cx.spawn(async move |cx: &mut AsyncApp| {
        let tid_bg = tid.clone();
        let _ = spawn_bg(async move {
            tokio::task::spawn_blocking(move || api::set_thread_pin(&tid_bg, None)).await
        })
        .await;
        let st = store.clone();
        cx.update(|cx| {
            let s = st.read(cx);
            if s.logged_in && s.session_gen == sess_gen {
                conv_for_thread(st, tid, "hide", false, cx);
            }
        });
    })
    .detach();
}

/// Đặt lại mã PIN 4 chữ số cho trò chuyện ẩn (hoặc truyền chuỗi rỗng để xoá PIN cục bộ).
pub fn reset_hidden_chat_pin_now(store: Entity<AppStore>, new_pin: String, cx: &mut App) {
    let (logged_in, sess_gen) = {
        let s = store.read(cx);
        (s.logged_in, s.session_gen)
    };
    if !logged_in {
        return;
    }
    let trimmed = new_pin.trim().to_string();
    if !trimmed.is_empty()
        && (trimmed.len() != 4 || !trimmed.chars().all(|c| c.is_ascii_digit()))
    {
        store.update(cx, |s, cx| {
            let lang = s.lang();
            s.show_toast(
                t(
                    lang,
                    "Mã PIN phải gồm đúng 4 chữ số",
                    "PIN must be exactly 4 digits",
                ),
                true,
                cx,
            );
        });
        return;
    }
    let pin_tids: Vec<String> = store
        .read(cx)
        .threads
        .iter()
        .filter(|th| th.hidden || th.pin_protected)
        .map(|th| th.id.clone())
        .collect();
    cx.spawn(async move |cx: &mut AsyncApp| {
        let pin_opt = if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.clone())
        };
        let tids_bg = pin_tids.clone();
        let res = spawn_bg(async move {
            if let Some(ref p) = pin_opt {
                api::set_hidden_chat_pin(p).await?;
                let p_blk = p.clone();
                tokio::task::spawn_blocking(move || {
                    for tid in &tids_bg {
                        api::set_thread_pin(tid, Some(&p_blk))?;
                    }
                    Ok::<(), String>(())
                })
                .await
                .map_err(|e| e.to_string())??;
            } else {
                tokio::task::spawn_blocking(move || {
                    for tid in &tids_bg {
                        let _ = api::set_thread_pin(tid, None);
                    }
                })
                .await
                .map_err(|e| e.to_string())?;
            }
            Ok::<bool, String>(pin_opt.is_some())
        })
        .await;
        match res {
            Ok(Ok(has_pin)) => {
                let search_opt = store.update(cx, |s, cx| {
                    if !s.logged_in || s.session_gen != sess_gen {
                        return None;
                    }
                    let lang = s.lang();
                    s.unlocked_hidden.clear();
                    s.pin_check_query.clear();
                    s.pin_matched_tids.clear();
                    s.pin_check_gen = s.pin_check_gen.wrapping_add(1);
                    for th in &mut s.threads {
                        if th.hidden || th.pin_protected {
                            th.pin_protected = has_pin && th.hidden;
                        }
                    }
                    if has_pin {
                        if let Some(aid) = s.active.clone() {
                            let active_locked = s
                                .threads
                                .iter()
                                .any(|th| th.id == aid && th.hidden && th.pin_protected);
                            if active_locked {
                                s.active = None;
                                s.show_info = false;
                            }
                        }
                    }
                    let msg = if has_pin {
                        t(
                            lang,
                            "Đã đặt lại mã PIN trò chuyện ẩn",
                            "Hidden chat PIN updated",
                        )
                    } else {
                        t(
                            lang,
                            "Đã xoá mã PIN trò chuyện ẩn",
                            "Hidden chat PIN cleared",
                        )
                    };
                    s.show_toast(msg, false, cx);
                    Some(s.search.clone())
                });
                let Some(cur_search) = search_opt else {
                    return;
                };
                if cur_search.trim().len() == 4 {
                    let st = store.clone();
                    cx.update(|cx| schedule_pin_search_verify(st, cur_search, cx));
                }
                refresh_threads_async(store, cx).await;
            }
            Ok(Err(e)) => toast_async_if_sess(&store, sess_gen, e, true, cx),
            Err(e) => toast_async_if_sess(&store, sess_gen, e.to_string(), true, cx),
        }
    })
    .detach();
}

pub fn conv_for_thread(
    store: Entity<AppStore>,
    tid: String,
    kind: &'static str,
    on: bool,
    cx: &mut App,
) {
    let sess_opt = store.update(cx, |s, cx| {
        if !s.logged_in {
            return None;
        }
        if kind == "pin" && on {
            for item in s.threads.iter_mut() {
                if let Some(ord) = item.pin_order {
                    item.pin_order = Some(ord.saturating_add(1));
                }
            }
        }
        if let Some(th) = s.threads.iter_mut().find(|x| x.id == tid) {
            match kind {
                "pin" => {
                    th.pinned = on;
                    th.pin_order = if on { Some(0) } else { None };
                }
                "mute" => th.muted = on,
                "hide" => th.hidden = on,
                "archive" => th.archived = on,
                "unread" => th.unread = if on { th.unread.max(1) } else { 0 },
                _ => {}
            }
        }
        api::sort_threads(&mut s.threads);
        s.sync_unread_badge();
        cx.notify();
        Some(s.session_gen)
    });
    let Some(sess_gen) = sess_opt else {
        return;
    };

    cx.spawn(async move |cx: &mut AsyncApp| {
        let tid_bg = tid.clone();
        let res = spawn_bg(async move { api::conv(&tid_bg, kind, on).await }).await;
        let still_valid = cx.update(|cx| {
            let s = store.read(cx);
            s.logged_in && s.session_gen == sess_gen
        });
        if !still_valid {
            return;
        }
        match res {
            Ok(Ok(())) => {
                let lang = lang_of(&store, cx);
                let msg = match (kind, on) {
                    ("pin", true) => t(lang, "Đã ghim hội thoại", "Conversation pinned"),
                    ("pin", false) => t(lang, "Đã bỏ ghim hội thoại", "Conversation unpinned"),
                    ("mute", true) => t(lang, "Đã tắt thông báo", "Notifications muted"),
                    ("mute", false) => t(lang, "Đã bật thông báo", "Notifications enabled"),
                    ("hide", true) => t(lang, "Đã ẩn hội thoại", "Conversation hidden"),
                    ("hide", false) => t(lang, "Đã khôi phục hội thoại", "Conversation unhidden"),
                    ("archive", true) => t(lang, "Đã chuyển sang mục Khác", "Moved to Other"),
                    ("archive", false) => t(lang, "Đã chuyển về mục Ưu tiên", "Moved to Focused"),
                    ("unread", true) => t(lang, "Đã đánh dấu chưa đọc", "Marked as unread"),
                    ("unread", false) => t(lang, "Đã đánh dấu đã đọc", "Marked as read"),
                    _ => t(lang, "Đã cập nhật", "Updated"),
                };
                toast_async_if_sess(&store, sess_gen, msg, false, cx);
                refresh_threads_async(store.clone(), cx).await;
                let st = store.clone();
                cx.update(|cx| load_info_now(st, cx));
            }
            Ok(Err(e)) => {
                toast_async_if_sess(&store, sess_gen, e, true, cx);
                refresh_threads_async(store, cx).await;
            }
            Err(e) => {
                toast_async_if_sess(&store, sess_gen, e.to_string(), true, cx);
                refresh_threads_async(store, cx).await;
            }
        }
    })
    .detach();
}

pub fn mute_thread_duration(
    store: Entity<AppStore>,
    tid: String,
    mute: bool,
    duration_sec: i64,
    label: &'static str,
    cx: &mut App,
) {
    let sess_opt = store.update(cx, |s, cx| {
        if !s.logged_in {
            return None;
        }
        if let Some(th) = s.threads.iter_mut().find(|x| x.id == tid) {
            th.muted = mute;
        }
        s.sync_unread_badge();
        cx.notify();
        Some(s.session_gen)
    });
    let Some(sess_gen) = sess_opt else {
        return;
    };
    cx.spawn(async move |cx: &mut AsyncApp| {
        let res =
            spawn_bg(async move { api::set_mute_duration(&tid, mute, duration_sec).await }).await;
        let still_valid = cx.update(|cx| {
            let s = store.read(cx);
            s.logged_in && s.session_gen == sess_gen
        });
        if !still_valid {
            return;
        }
        match res {
            Ok(Ok(())) => {
                toast_async_if_sess(&store, sess_gen, label, false, cx);
                refresh_threads_async(store, cx).await;
            }
            Ok(Err(e)) => {
                toast_async_if_sess(&store, sess_gen, e, true, cx);
                refresh_threads_async(store, cx).await;
            }
            Err(e) => {
                toast_async_if_sess(&store, sess_gen, e.to_string(), true, cx);
                refresh_threads_async(store, cx).await;
            }
        }
    })
    .detach();
}

pub fn toggle_thread_label_now(
    store: Entity<AppStore>,
    tid: String,
    is_group: bool,
    label_id: i64,
    cx: &mut App,
) {
    let (logged_in, sess_gen) = {
        let s = store.read(cx);
        (s.logged_in, s.session_gen)
    };
    if !logged_in {
        return;
    }
    cx.spawn(async move |cx: &mut AsyncApp| {
        let tid_bg = tid.clone();
        let res =
            spawn_bg(async move { api::toggle_thread_label(&tid_bg, is_group, label_id).await })
                .await;
        match res {
            Ok(Ok(state)) => {
                store.update(cx, |s, cx| {
                    if !s.logged_in || s.session_gen != sess_gen {
                        return;
                    }
                    let lang = s.lang();
                    s.conv_labels = state.labels;
                    if let Some(th) = s.threads.iter_mut().find(|x| x.id == tid) {
                        if let Some(pos) = th.label_ids.iter().position(|&x| x == label_id) {
                            th.label_ids.remove(pos);
                        } else {
                            th.label_ids.push(label_id);
                        }
                    }
                    s.show_toast(
                        t(
                            lang,
                            "Đã cập nhật phân loại hội thoại",
                            "Updated conversation label",
                        ),
                        false,
                        cx,
                    );
                });
            }
            Ok(Err(e)) => toast_async_if_sess(&store, sess_gen, e, true, cx),
            Err(e) => toast_async_if_sess(&store, sess_gen, e.to_string(), true, cx),
        }
    })
    .detach();
}

pub fn delete_thread_now(store: Entity<AppStore>, tid: String, cx: &mut App) {
    let (sess_gen, through_ts) = {
        let s = store.read(cx);
        if !s.logged_in {
            return;
        }
        let ts = s.threads.iter().find(|t| t.id == tid).map_or(0, |t| t.last_ts);
        (s.session_gen, ts)
    };
    cx.spawn(async move |cx: &mut AsyncApp| {
        let tid_bg = tid.clone();
        let res = spawn_bg(async move { api::delete_conversation(&tid_bg).await }).await;
        match res {
            Ok(Ok(())) => {
                let valid = store.update(cx, |s, cx| {
                    if !s.logged_in || s.session_gen != sess_gen {
                        return false;
                    }
                    let lang = s.lang();
                    s.apply_deleted_history(&tid, through_ts);
                    s.sync_unread_badge();
                    s.show_toast(
                        t(
                            lang,
                            "Đã xoá lịch sử hội thoại",
                            "Deleted conversation history",
                        ),
                        false,
                        cx,
                    );
                    true
                });
                if valid {
                    refresh_threads_async(store, cx).await;
                }
            }
            Ok(Err(e)) => toast_async_if_sess(&store, sess_gen, e, true, cx),
            Err(e) => toast_async_if_sess(&store, sess_gen, e.to_string(), true, cx),
        }
    })
    .detach();
}

pub fn add_user_to_group_now(
    store: Entity<AppStore>,
    uid: String,
    group_id: String,
    group_name: String,
    cx: &mut App,
) {
    let (logged_in, sess_gen) = {
        let s = store.read(cx);
        (s.logged_in, s.session_gen)
    };
    if !logged_in {
        return;
    }
    cx.spawn(async move |cx: &mut AsyncApp| {
        let res =
            spawn_bg(async move { api::group_invite_members(&group_id, &[uid]).await }).await;
        match res {
            Ok(Ok(())) => {
                let lang = lang_of(&store, cx);
                let msg = if lang.is_en() {
                    format!("Added to group {group_name}")
                } else {
                    format!("Đã thêm vào nhóm {group_name}")
                };
                toast_async_if_sess(&store, sess_gen, msg, false, cx);
            }
            Ok(Err(e)) => toast_async_if_sess(&store, sess_gen, e, true, cx),
            Err(e) => toast_async_if_sess(&store, sess_gen, e.to_string(), true, cx),
        }
    })
    .detach();
}

pub fn alias_now(store: Entity<AppStore>, cx: &mut App) {
    let (tid, alias) = {
        let s = store.read(cx);
        if !s.logged_in {
            return;
        }
        let Some(tid) = s.active.clone() else {
            return;
        };
        (tid, s.alias.trim().to_string())
    };
    set_alias_for_uid_now(store, tid, alias, cx);
}

/// Lưu hoặc xoá tên gợi nhớ (alias) cho bất kỳ UID 1:1 nào (dùng cho cả Sidebar lẫn PersonCard popup).
pub fn set_alias_for_uid_now(
    store: Entity<AppStore>,
    uid: String,
    alias: String,
    cx: &mut App,
) {
    let uid = uid.trim().to_string();
    let alias = alias.trim().to_string();
    let (logged_in, sess_gen) = {
        let s = store.read(cx);
        (s.logged_in, s.session_gen)
    };
    if !logged_in || uid.is_empty() {
        return;
    }
    cx.spawn(async move |cx: &mut AsyncApp| {
        let uid_bg = uid.clone();
        let alias_bg = alias.clone();
        let res = spawn_bg(async move { api::set_alias(&uid_bg, &alias_bg).await }).await;
        let still_valid = cx.update(|cx| {
            let s = store.read(cx);
            s.logged_in && s.session_gen == sess_gen
        });
        if !still_valid {
            return;
        }
        match res {
            Ok(Ok(())) => {
                api::invalidate_user_mini(&uid);
                crate::ui::info::clear_person_cache();
                store.update(cx, |s, cx| {
                    if !s.logged_in || s.session_gen != sess_gen {
                        return;
                    }
                    s.patch_user_alias(&uid, &alias);
                    if !alias.is_empty() {
                        for th in s.threads.iter_mut() {
                            if th.id == uid && !th.group {
                                th.name = alias.clone();
                                th.alias = alias.clone();
                            }
                        }
                        for fr in s.friends.iter_mut() {
                            if fr.uid == uid {
                                fr.name = alias.clone();
                            }
                        }
                        if let Some(pc) = s.person_card.as_mut() {
                            if pc.uid == uid {
                                pc.name = alias.clone();
                            }
                        }
                        if s.active.as_deref() == Some(uid.as_str()) {
                            s.alias = alias.clone();
                        }
                    } else {
                        // Xoá tên gợi nhớ -> khôi phục tên Zalo gốc nếu đã biết trong danh bạ.
                        let fallback_zalo = s
                            .friends
                            .iter()
                            .find(|f| f.uid == uid)
                            .map(|f| f.zalo_name.trim().to_string())
                            .filter(|z| !z.is_empty());
                        for th in s.threads.iter_mut() {
                            if th.id == uid && !th.group {
                                th.alias.clear();
                                if let Some(ref zn) = fallback_zalo {
                                    th.name = zn.clone();
                                }
                            }
                        }
                        if let Some(zn) = fallback_zalo {
                            for fr in s.friends.iter_mut() {
                                if fr.uid == uid {
                                    fr.name = zn.clone();
                                }
                            }
                            if let Some(pc) = s.person_card.as_mut() {
                                if pc.uid == uid {
                                    pc.name = zn.clone();
                                }
                            }
                        }
                        if s.active.as_deref() == Some(uid.as_str()) {
                            s.alias.clear();
                        }
                    }
                    let lang = s.lang();
                    let toast_msg = if alias.is_empty() {
                        t(lang, "Đã xoá tên gợi nhớ", "Nickname removed")
                    } else {
                        t(lang, "Đã lưu tên gợi nhớ", "Nickname saved")
                    };
                    s.show_toast(toast_msg, false, cx);
                });
                let store_fr = store.clone();
                cx.update(|cx| refresh_friends_silent(store_fr, cx));
                refresh_threads_async(store, cx).await;
            }
            Ok(Err(e)) => toast_async_if_sess(&store, sess_gen, e, true, cx),
            Err(e) => toast_async_if_sess(&store, sess_gen, e.to_string(), true, cx),
        }
    })
    .detach();
}

pub fn rename_group_now(store: Entity<AppStore>, cx: &mut App) {
    let (tid, name) = {
        let s = store.read(cx);
        if !s.logged_in {
            return;
        }
        let Some(tid) = s.active.clone() else {
            return;
        };
        (tid, s.group_name_draft.trim().to_string())
    };
    update_group_info_now(store, tid, name, None, cx);
}

/// Bộ đếm thế hệ chỉnh sửa thông tin nhóm theo `gid` chống eventual-consistency ghi đè ngược.
fn group_edit_gen_map() -> &'static std::sync::Mutex<std::collections::HashMap<String, u64>> {
    static GENS: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<String, u64>>> =
        std::sync::OnceLock::new();
    GENS.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

fn current_group_edit_gen(gid: &str) -> u64 {
    group_edit_gen_map()
        .lock()
        .ok()
        .and_then(|m| m.get(gid).copied())
        .unwrap_or(0)
}

/// Cập nhật tên và/hoặc mô tả nhóm (dùng từ Popup nhóm hoặc Sidebar phải).
pub fn update_group_info_now(
    store: Entity<AppStore>,
    gid: String,
    name: String,
    desc: Option<String>,
    cx: &mut App,
) {
    let gid = gid.trim().to_string();
    let name = name.trim().to_string();
    let desc_clean = desc.map(|d| d.trim().to_string());
    let (logged_in, sess_gen) = {
        let s = store.read(cx);
        (s.logged_in, s.session_gen)
    };
    if !logged_in || gid.is_empty() {
        return;
    }
    if name.is_empty() {
        store.update(cx, |s, cx| {
            let lang = s.lang();
            s.show_toast(
                t(
                    lang,
                    "Tên nhóm không được trống",
                    "Group name cannot be empty",
                ),
                true,
                cx,
            );
        });
        return;
    }
    let edit_gen = {
        if let Ok(mut m) = group_edit_gen_map().lock() {
            let e = m.entry(gid.clone()).or_insert(0);
            *e = e.wrapping_add(1).max(1);
            *e
        } else {
            0
        }
    };
    cx.spawn(async move |cx: &mut AsyncApp| {
        let gid_bg = gid.clone();
        let name_bg = name.clone();
        let desc_bg = desc_clean.clone();
        let res = spawn_bg(async move {
            api::update_group_info(&gid_bg, &name_bg, desc_bg.as_deref()).await
        })
        .await;
        match res {
            Ok(Ok(_)) => {
                let valid = store.update(cx, |s, cx| {
                    if !s.logged_in || s.session_gen != sess_gen {
                        return false;
                    }
                    let lang = s.lang();
                    if let Some(th) = s.threads.iter_mut().find(|t| t.id == gid) {
                        th.name = name.clone();
                    }
                    if s.group_info.id == gid {
                        s.group_info.name = name.clone();
                        if let Some(ref d) = desc_clean {
                            s.group_info.desc = d.clone();
                        }
                    }
                    if let Some(cached) = s.group_info_cache.get_mut(&gid) {
                        cached.name = name.clone();
                        if let Some(ref d) = desc_clean {
                            cached.desc = d.clone();
                        }
                    }
                    s.show_toast(
                        t(
                            lang,
                            "Đã cập nhật thông tin nhóm",
                            "Group info updated",
                        ),
                        false,
                        cx,
                    );
                    true
                });
                if valid {
                    refresh_threads_async(store.clone(), cx).await;
                    // Refresh lại `group_info` để đồng bộ trạng thái xác thực từ server,
                    // đồng thời bảo toàn `members`/`member_avatars`/`desc` và tên vừa lưu.
                    let gid_rf = gid.clone();
                    if let Ok(mut g) = spawn_bg(async move { api::group_info(&gid_rf).await }).await {
                        store.update(cx, |s, cx| {
                            if !s.logged_in
                                || s.session_gen != sess_gen
                                || current_group_edit_gen(&gid) != edit_gen
                            {
                                return;
                            }
                            let prev_opt = s
                                .group_info_cache
                                .get(&gid)
                                .cloned()
                                .or_else(|| {
                                    (s.group_info.id == gid).then(|| s.group_info.clone())
                                });
                            if let Some(prev) = prev_opt {
                                if g.members.is_empty() && !prev.members.is_empty() {
                                    g.members = prev.members;
                                }
                                if g.member_avatars.is_empty() && !prev.member_avatars.is_empty() {
                                    g.member_avatars = prev.member_avatars;
                                }
                                if g.desc.trim().is_empty() && desc_clean.is_none() && !prev.desc.trim().is_empty() {
                                    g.desc = prev.desc;
                                }
                                // Chống eventual-consistency trả lại tên cũ ngay sau khi lưu.
                                if g.name.trim().is_empty() || g.name == prev.name && prev.name != name {
                                    g.name = name.clone();
                                }
                            }
                            if let Some(ref d) = desc_clean {
                                if g.desc.trim().is_empty() && !d.is_empty() {
                                    g.desc = d.clone();
                                }
                            }
                            // Bảo đảm tên vừa lưu không bị server eventual-consistency lật ngược.
                            if g.name.trim() != name.trim() {
                                g.name = name.clone();
                            }
                            if !g.id.is_empty() {
                                if let Some(th) = s.threads.iter_mut().find(|t| t.id == gid) {
                                    th.name = g.name.clone();
                                }
                                s.cache_group_info(gid.clone(), g.clone());
                                if s.active.as_deref() == Some(gid.as_str()) {
                                    s.set_group_info(g);
                                }
                                cx.notify();
                            }
                        });
                    }
                }
            }
            Ok(Err(e)) => toast_async_if_sess(&store, sess_gen, e, true, cx),
            Err(e) => toast_async_if_sess(&store, sess_gen, e.to_string(), true, cx),
        }
    })
    .detach();
}

// ---------------------------------------------------------------------------
// Nhắc hẹn, Bỏ ghim & Giao việc (Todo)
// ---------------------------------------------------------------------------

pub fn reminder_now(store: Entity<AppStore>, cx: &mut App) {
    let (sess_gen, tid, title, delay_mins) = {
        let s = store.read(cx);
        if !s.logged_in {
            return;
        }
        let Some(tid) = s.active.clone() else {
            return;
        };
        (
            s.session_gen,
            tid,
            s.reminder_title.trim().to_string(),
            s.reminder_delay_mins.max(1),
        )
    };
    if title.is_empty() {
        store.update(cx, |s, cx| {
            let lang = s.lang();
            s.show_toast(
                t(lang, "Nhập nội dung nhắc hẹn", "Enter reminder content"),
                true,
                cx,
            );
        });
        return;
    }
    let start_ms = crate::system::unix_ms() + delay_mins * 60_000;
    cx.spawn(async move |cx: &mut AsyncApp| {
        let tid_bg = tid.clone();
        let res = spawn_bg(async move {
            api::reminder_create_at(&tid_bg, &title, start_ms).await?;
            Ok::<Vec<api::Reminder>, String>(api::reminders(&tid_bg).await)
        })
        .await;
        match res {
            Ok(Ok(list)) => {
                let valid = store.update(cx, |s, cx| {
                    if !s.logged_in || s.session_gen != sess_gen {
                        return false;
                    }
                    let lang = s.lang();
                    s.reminder_title.clear();
                    if s.active.as_deref() == Some(tid.as_str()) {
                        s.reminders = list;
                    }
                    s.show_toast(t(lang, "Đã tạo nhắc hẹn", "Reminder created"), false, cx);
                    true
                });
                if valid {
                    let st = store.clone();
                    cx.update(|cx| load_notifications_now(st, cx));
                }
            }
            Ok(Err(e)) => toast_async_if_sess(&store, sess_gen, e, true, cx),
            Err(e) => toast_async_if_sess(&store, sess_gen, e.to_string(), true, cx),
        }
    })
    .detach();
}

pub fn reminder_remove_now(store: Entity<AppStore>, rid: String, cx: &mut App) {
    let (sess_gen, tid_opt) = {
        let s = store.read(cx);
        if !s.logged_in {
            return;
        }
        (s.session_gen, s.active.clone())
    };
    let Some(tid) = tid_opt else {
        return;
    };
    cx.spawn(async move |cx: &mut AsyncApp| {
        let tid_bg = tid.clone();
        let res = spawn_bg(async move {
            api::reminder_remove(&tid_bg, &rid).await?;
            Ok::<Vec<api::Reminder>, String>(api::reminders(&tid_bg).await)
        })
        .await;
        match res {
            Ok(Ok(list)) => {
                let valid = store.update(cx, |s, cx| {
                    if !s.logged_in || s.session_gen != sess_gen {
                        return false;
                    }
                    let lang = s.lang();
                    if s.active.as_deref() == Some(tid.as_str()) {
                        s.reminders = list;
                    }
                    s.show_toast(t(lang, "Đã xoá nhắc hẹn", "Reminder deleted"), false, cx);
                    true
                });
                if valid {
                    let st = store.clone();
                    cx.update(|cx| load_notifications_now(st, cx));
                }
            }
            Ok(Err(e)) => toast_async_if_sess(&store, sess_gen, e, true, cx),
            Err(e) => toast_async_if_sess(&store, sess_gen, e.to_string(), true, cx),
        }
    })
    .detach();
}

pub fn unpin_msg_now(store: Entity<AppStore>, topic_id: String, cx: &mut App) {
    let (sess_gen, tid_opt) = {
        let s = store.read(cx);
        if !s.logged_in {
            return;
        }
        (s.session_gen, s.active.clone())
    };
    let Some(tid) = tid_opt else {
        return;
    };
    if topic_id.is_empty() {
        return;
    }
    cx.spawn(async move |cx: &mut AsyncApp| {
        let tid_bg = tid.clone();
        let res = spawn_bg(async move {
            api::unpin(&tid_bg, &topic_id).await?;
            Ok::<Vec<api::PinnedItem>, String>(api::pinned(&tid_bg).await)
        })
        .await;
        match res {
            Ok(Ok(list)) => {
                store.update(cx, |s, cx| {
                    if !s.logged_in || s.session_gen != sess_gen {
                        return;
                    }
                    let lang = s.lang();
                    if s.active.as_deref() == Some(tid.as_str()) {
                        s.pinned = list;
                    }
                    s.show_toast(t(lang, "Đã bỏ ghim tin nhắn", "Message unpinned"), false, cx);
                });
            }
            Ok(Err(e)) => toast_async_if_sess(&store, sess_gen, e, true, cx),
            Err(e) => toast_async_if_sess(&store, sess_gen, e.to_string(), true, cx),
        }
    })
    .detach();
}

pub fn load_todos_now(store: Entity<AppStore>, cx: &mut App) {
    let sess_opt = store.update(cx, |s, cx| {
        if !s.logged_in || s.todo_loading {
            return None;
        }
        s.todo_loading = true;
        cx.notify();
        Some(s.session_gen)
    });
    let Some(sess_gen) = sess_opt else {
        return;
    };
    cx.spawn(async move |cx: &mut AsyncApp| {
        let res = spawn_bg(async move { api::todo_list().await }).await;
        store.update(cx, |s, cx| {
            if !s.logged_in || s.session_gen != sess_gen {
                return;
            }
            match res {
                Ok(Ok(list)) => s.todos = list,
                Ok(Err(e)) if e.contains("-69") => {
                    // Một số tài khoản Zalo không mở board/personal legacy (-69: Stop retry).
                    s.todos.clear();
                }
                Ok(Err(e)) => {
                    let lang = s.lang();
                    s.show_toast(
                        format!("{}: {e}", t(lang, "Tải giao việc", "Load tasks failed")),
                        true,
                        cx,
                    );
                }
                Err(e) => {
                    s.show_toast(e.to_string(), true, cx);
                }
            }
            s.todo_loading = false;
            cx.notify();
        });
    })
    .detach();
}

pub fn todo_create_now(
    store: Entity<AppStore>,
    content: String,
    tid: Option<String>,
    cx: &mut App,
) {
    let (logged_in, sess_gen, me) = {
        let s = store.read(cx);
        (s.logged_in, s.session_gen, s.my_uid.clone())
    };
    if !logged_in {
        return;
    }
    let content = content.trim().to_string();
    if content.is_empty() {
        store.update(cx, |s, cx| {
            let lang = s.lang();
            s.show_toast(
                t(lang, "Nhập nội dung công việc", "Enter task content"),
                true,
                cx,
            );
        });
        return;
    }
    let assignees = if me.is_empty() { vec![] } else { vec![me] };
    cx.spawn(async move |cx: &mut AsyncApp| {
        let res =
            spawn_bg(async move { api::todo_create(&content, &assignees, 0, tid.as_deref()).await })
                .await;
        match res {
            Ok(Ok(())) => {
                let valid = store.update(cx, |s, cx| {
                    if !s.logged_in || s.session_gen != sess_gen {
                        return false;
                    }
                    let lang = s.lang();
                    s.todo_draft.clear();
                    s.show_toast(t(lang, "Đã giao việc mới", "Task created"), false, cx);
                    true
                });
                if valid {
                    let st = store.clone();
                    cx.update(|cx| load_todos_now(st, cx));
                }
            }
            Ok(Err(e)) => toast_async_if_sess(&store, sess_gen, e, true, cx),
            Err(e) => toast_async_if_sess(&store, sess_gen, e.to_string(), true, cx),
        }
    })
    .detach();
}

pub fn todo_toggle_now(store: Entity<AppStore>, id: String, done: bool, cx: &mut App) {
    let sess_opt = store.update(cx, |s, cx| {
        if !s.logged_in {
            return None;
        }
        if let Some(item) = s.todos.iter_mut().find(|x| x.id == id) {
            item.done = done;
        }
        cx.notify();
        Some(s.session_gen)
    });
    let Some(sess_gen) = sess_opt else {
        return;
    };
    cx.spawn(async move |cx: &mut AsyncApp| {
        let res = spawn_bg(async move { api::todo_set_done(&id, done).await }).await;
        if let Ok(Err(e)) = res {
            toast_async_if_sess(&store, sess_gen, e, true, cx);
            let st = store.clone();
            cx.update(|cx| {
                let s = st.read(cx);
                if s.logged_in && s.session_gen == sess_gen {
                    load_todos_now(st, cx);
                }
            });
        }
    })
    .detach();
}

pub fn todo_delete_now(store: Entity<AppStore>, id: String, cx: &mut App) {
    let sess_opt = store.update(cx, |s, cx| {
        if !s.logged_in {
            return None;
        }
        s.todos.retain(|x| x.id != id);
        cx.notify();
        Some(s.session_gen)
    });
    let Some(sess_gen) = sess_opt else {
        return;
    };
    cx.spawn(async move |cx: &mut AsyncApp| {
        let res = spawn_bg(async move { api::todo_delete(&id).await }).await;
        let still_valid = cx.update(|cx| {
            let s = store.read(cx);
            s.logged_in && s.session_gen == sess_gen
        });
        if !still_valid {
            return;
        }
        match res {
            Ok(Ok(())) => {
                let lang = lang_of(&store, cx);
                toast_async_if_sess(
                    &store,
                    sess_gen,
                    t(lang, "Đã xoá công việc", "Task deleted"),
                    false,
                    cx,
                );
            }
            Ok(Err(e)) => {
                toast_async_if_sess(&store, sess_gen, e, true, cx);
                let st = store.clone();
                cx.update(|cx| load_todos_now(st, cx));
            }
            Err(e) => {
                toast_async_if_sess(&store, sess_gen, e.to_string(), true, cx);
                let st = store.clone();
                cx.update(|cx| load_todos_now(st, cx));
            }
        }
    })
    .detach();
}

pub fn todo_from_msg(store: Entity<AppStore>, idx: usize, cx: &mut App) {
    let (content, tid) = {
        let s = store.read(cx);
        let Some(m) = s.messages.get(idx) else {
            return;
        };
        let content = if m.text.trim().is_empty() {
            api::preview_text(m)
        } else {
            m.text.chars().take(180).collect()
        };
        (content, s.active.clone())
    };
    todo_create_now(store, content, tid, cx);
}
