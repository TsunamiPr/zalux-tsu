//! Bơm sự kiện realtime (Tokio -> GPUI `Entity<AppStore>`), khôi phục phiên đăng nhập,
//! điều phối sự kiện QR, tin nhắn, cuộc gọi 1-1 / nhóm, đồng bộ, và sự kiện desktop shell.

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use gpui::{App, AsyncApp, Entity};
use serde_json::Value;

use crate::api;
use crate::app::chat_actions::{
    self, dedupe_messages, load_chat_async, load_info_now, load_me, load_threads_async,
    merge_duplicate_message, now_ms, reload_chat_async, select_thread,
    sync_thread_preview_in_store, trim_messages_vec_to_window,
};
use crate::app::media_actions::load_emoji;
use crate::app::store::AppStore;
use crate::app::types::{
    ActiveCallSnapshot, AppEvent, CallUi, GroupMemberUi, GroupUi, SyncProgress,
};
use crate::app::{clear_all_app_caches, spawn_bg};
use crate::{i18n, reaction, system};

fn json_id(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Bool(b)) => b.to_string(),
        _ => String::new(),
    }
}

fn last_sync_reload_slot() -> &'static Mutex<(Option<u64>, Instant)> {
    static LAST_SYNC_RELOAD: OnceLock<Mutex<(Option<u64>, Instant)>> = OnceLock::new();
    LAST_SYNC_RELOAD
        .get_or_init(|| Mutex::new((None, Instant::now() - Duration::from_secs(20))))
}

fn reset_last_sync_reload() {
    if let Ok(mut g) = last_sync_reload_slot().lock() {
        *g = (None, Instant::now());
    }
}

/// Debounce 3 giây theo `group_id` cho việc gọi `api::group_info` khi có tin nhắn hệ thống
/// trong nhóm đang mở, tránh gửi nhiều request liên tiếp ở nhóm đông người.
fn should_refresh_group_info_on_sys_msg(gid: &str) -> bool {
    static LAST_GROUP_INFO_SYS_REFRESH: OnceLock<Mutex<HashMap<String, Instant>>> = OnceLock::new();
    let map = LAST_GROUP_INFO_SYS_REFRESH.get_or_init(|| Mutex::new(HashMap::new()));
    let Ok(mut g) = map.lock() else {
        return true;
    };
    let now = Instant::now();
    if g.get(gid)
        .is_some_and(|prev| now.saturating_duration_since(*prev) < Duration::from_secs(3))
    {
        return false;
    }
    if g.len() > 256 {
        g.retain(|_, ts| now.saturating_duration_since(*ts) < Duration::from_secs(10));
    }
    g.insert(gid.to_string(), now);
    true
}

fn clear_all_static_ui_caches() {
    crate::ui::rich::clear_link_cache();
    crate::ui::info::clear_person_cache();
    crate::ui::bubbles::clear_bubble_static_caches();
    reset_last_sync_reload();
    clear_all_app_caches();
}

pub fn sync_summary(v: &Value) -> String {
    let status = v.get("status").and_then(|x| x.as_str()).unwrap_or("");
    let running = v.get("running").and_then(|x| x.as_bool()).unwrap_or(false);
    let msgs = v.get("messages").and_then(|x| x.as_u64()).unwrap_or(0);
    if status.is_empty() {
        return if running {
            i18n::tr("Đang đồng bộ…", "Syncing…").into()
        } else {
            i18n::tr("Chưa đồng bộ", "Not synced").into()
        };
    }
    let mut out = status.to_string();
    if msgs > 0 && !out.contains(&msgs.to_string()) {
        out.push_str(&format!(" · {msgs} {}", i18n::tr("tin", "messages")));
    }
    out
}

// ---------------------------------------------------------------------------
// Khởi động phiên & Event Pump
// ---------------------------------------------------------------------------

/// Khởi động bơm sự kiện realtime từ `api::take_events()` vào GPUI UI loop.
pub fn start_event_pump(store: Entity<AppStore>, cx: &mut App) {
    let Some(mut rx) = api::take_events() else {
        return;
    };
    // Cầu nối qua tokio::sync::mpsc::unbounded_channel (executor-agnostic) để
    // nhận sự kiện từ backend Tokio và xử lý trên luồng UI GPUI.
    let (bridge_tx, mut bridge_rx) = tokio::sync::mpsc::unbounded_channel::<(String, Value)>();
    spawn_bg(async move {
        while let Some(item) = rx.recv().await {
            if bridge_tx.send(item).is_err() {
                break;
            }
        }
    });

    cx.spawn(async move |cx: &mut AsyncApp| {
        while let Some((ev, payload)) = bridge_rx.recv().await {
            if ev == "system-event"
                && payload.get("action").and_then(|x| x.as_str()) == Some("quit")
            {
                system::mark_quitting();
                cx.update(|cx| {
                    store.update(cx, |_, cx| {
                        cx.emit(AppEvent::QuitApp);
                    });
                });
                break;
            }
            cx.update(|cx| {
                handle_event(&store, &ev, payload, cx);
            });
        }
    })
    .detach();
}

/// Khởi động vòng làm mới hội thoại định kỳ 45s khi đã đăng nhập.
pub fn start_periodic_refresh(store: Entity<AppStore>, cx: &mut App) {
    cx.spawn(async move |cx: &mut AsyncApp| loop {
        cx.background_executor()
            .timer(Duration::from_secs(45))
            .await;
        let logged_in = cx.update(|cx| store.read(cx).logged_in);
        if logged_in {
            load_threads_async(store.clone(), cx).await;
        }
    })
    .detach();
}

/// Khôi phục phiên lúc mở app:
/// - Đọc góc xoay media đã lưu
/// - Gọi `api::restore()`
/// - Nếu đã đăng nhập: hydrate tức thì từ SQLite -> nạp emoji + me + load_threads nền
/// - Nếu chưa đăng nhập: tự tạo mã QR đăng nhập.
pub fn boot_session(store: Entity<AppStore>, cx: &mut App) {
    system::note_boot();
    let saved_rot = chat_actions::load_media_rot_from_disk();
    if !saved_rot.is_empty() {
        store.update(cx, |s, cx| {
            s.media_rot = saved_rot;
            cx.notify();
        });
    }

    let boot_gen = store.read(cx).session_gen;
    cx.spawn(async move |cx: &mut AsyncApp| {
        let st = spawn_bg(api::restore())
            .await
            .unwrap_or_else(|_| serde_json::json!({ "logged_in": false }));
        let logged_in = st
            .get("logged_in")
            .and_then(|x| x.as_bool())
            .unwrap_or(false);
        if logged_in {
            let uid = st
                .get("uid")
                .and_then(|x| x.as_str())
                .unwrap_or("?")
                .to_string();
            let accepted = store.update(cx, |s, cx| {
                if s.session_gen != boot_gen && s.logged_in {
                    return false;
                }
                s.session_gen = s.session_gen.max(api::current_session_gen());
                s.account = format!("uid {uid}");
                s.my_uid = uid;
                s.logged_in = true;
                cx.emit(AppEvent::LoggedInChanged(true));
                cx.notify();
                true
            });
            if !accepted {
                return;
            }
            let maint_gen = api::current_session_gen();
            // Tầng 1 tức thì (< 10ms) từ SQLite cục bộ.
            chat_actions::hydrate_threads_local_instant_async(store.clone(), cx).await;
            chat_actions::hydrate_saved_files_async(store.clone(), cx).await;
            cx.update(|cx| {
                if store.read(cx).logged_in {
                    load_emoji(store.clone(), cx);
                    load_me(store.clone(), cx);
                    chat_actions::load_threads(store.clone(), cx);
                }
            });
            // Bảo trì lưu trữ & tối ưu DB âm thầm 1 lần sau khi UI đã khởi động xong (3s).
            spawn_bg(async move {
                tokio::time::sleep(Duration::from_secs(3)).await;
                if api::current_session_gen() == maint_gen {
                    let _ = tokio::task::spawn_blocking(api::run_background_storage_maintenance)
                        .await;
                }
            });
        } else {
            let should_qr = store.update(cx, |s, cx| {
                if s.session_gen != boot_gen && s.logged_in {
                    return false;
                }
                s.logged_in = false;
                cx.emit(AppEvent::LoggedInChanged(false));
                cx.notify();
                true
            });
            if should_qr {
                cx.update(|cx| start_qr(store.clone(), cx));
            }
        }
    })
    .detach();
}

// ---------------------------------------------------------------------------
// Đăng nhập QR / Đăng xuất / Reset phiên
// ---------------------------------------------------------------------------

pub fn start_qr(store: Entity<AppStore>, cx: &mut App) {
    let busy = store.update(cx, |s, cx| {
        if s.qr_busy {
            return true;
        }
        s.qr_busy = true;
        s.qr_err = false;
        s.qr_image = None;
        s.qr_name.clear();
        s.qr_avatar.clear();
        s.qr_msg = i18n::t(s.lang(), "Đang tạo mã QR…", "Generating QR code…").into();
        cx.notify();
        false
    });
    if busy {
        return;
    }
    cx.spawn(async move |cx: &mut AsyncApp| {
        let res = spawn_bg(api::qr_start())
            .await
            .unwrap_or_else(|e| Err(e.to_string()));
        store.update(cx, |s, cx| {
            match res {
                Ok(img) => {
                    s.qr_image = Some(img);
                    s.qr_msg = i18n::t(
                        s.lang(),
                        "Quét mã bằng Zalo trên điện thoại",
                        "Scan the QR code with Zalo on your phone",
                    )
                    .into();
                }
                Err(e) => {
                    s.qr_err = true;
                    s.qr_msg = e;
                }
            }
            s.qr_busy = false;
            cx.notify();
        });
    })
    .detach();
}

pub fn cancel_qr(store: Entity<AppStore>, cx: &mut App) {
    cx.spawn(async move |cx: &mut AsyncApp| {
        let _ = spawn_bg(api::qr_cancel()).await;
        store.update(cx, |s, cx| {
            s.qr_image = None;
            s.qr_msg = i18n::t(s.lang(), "Đã huỷ đăng nhập", "Login cancelled").into();
            cx.notify();
        });
    })
    .detach();
}

pub fn logout_now(store: Entity<AppStore>, cx: &mut App) {
    let wipe = store.update(cx, |s, cx| {
        s.logout_confirm = false;
        cx.notify();
        s.logout_wipe
    });
    cx.spawn(async move |cx: &mut AsyncApp| {
        let res = spawn_bg(async move { api::logout(wipe).await })
            .await
            .unwrap_or_else(|e| Err(e.to_string()));
        match res {
            Ok(()) => {
                cx.update(|cx| {
                    reset_session(store.clone(), cx);
                    store.update(cx, |s, cx| {
                        let msg = i18n::t(s.lang(), "Đã đăng xuất", "Logged out");
                        s.show_toast(msg, false, cx);
                    });
                    start_qr(store, cx);
                });
            }
            Err(e) => store.update(cx, |s, cx| s.show_toast(e, true, cx)),
        }
    })
    .detach();
}

pub fn reset_session(store: Entity<AppStore>, cx: &mut App) {
    system::sound::stop_ringtone_loop();
    system::notification::close_incoming_call_notification();
    clear_all_static_ui_caches();
    store.update(cx, |s, cx| {
        s.logged_in = false;
        s.account.clear();
        s.my_uid.clear();
        s.me = api::MeProfile::default();
        s.qr_image = None;
        s.qr_msg.clear();
        s.qr_err = false;
        s.qr_busy = false;
        s.qr_name.clear();
        s.qr_avatar.clear();
        s.settings_open = false;
        s.sync_open = false;
        s.sync_msg.clear();
        s.sync_progress = SyncProgress::default();
        s.logout_confirm = false;
        s.reset_account_session_state();
        s.rail_tab = 0;
        s.side_tab = 0;
        s.contacts_tab = 0;
        s.sync_unread_badge();
        cx.emit(AppEvent::ComposerSetDraft(String::new()));
        cx.emit(AppEvent::SyncIncomingCallWindow(None));
        cx.emit(AppEvent::SyncActiveCallWindow(ActiveCallSnapshot::None));
        cx.emit(AppEvent::LoggedInChanged(false));
        cx.notify();
    });
}

// ---------------------------------------------------------------------------
// Điều phối sự kiện chính (`handle_event`)
// ---------------------------------------------------------------------------

pub fn handle_event(store: &Entity<AppStore>, ev: &str, payload: Value, cx: &mut App) {
    match ev {
        "qr-status" => handle_qr_status(store, payload, cx),
        "qr-image" => {
            if let Some(img) = payload
                .get("qr_image")
                .or_else(|| payload.get("image"))
                .and_then(|x| x.as_str())
                .filter(|s| !s.is_empty())
            {
                store.update(cx, |s, cx| {
                    s.qr_image = Some(img.to_string());
                    s.qr_err = false;
                    if s.qr_msg.is_empty() {
                        s.qr_msg = i18n::t(
                            s.lang(),
                            "Quét mã bằng Zalo trên điện thoại",
                            "Scan the QR code with Zalo on your phone",
                        )
                        .into();
                    }
                    cx.notify();
                });
            }
        }
        "qr-scanned" => {
            let mut p = payload;
            if let Some(obj) = p.as_object_mut() {
                obj.insert("state".into(), Value::String("scanned".into()));
            }
            handle_qr_status(store, p, cx);
        }
        "qr-expired" => {
            let mut p = payload;
            if let Some(obj) = p.as_object_mut() {
                obj.insert("state".into(), Value::String("expired".into()));
            }
            handle_qr_status(store, p, cx);
        }
        "qr-error" => {
            let mut p = payload;
            if let Some(obj) = p.as_object_mut() {
                obj.insert("state".into(), Value::String("error".into()));
            }
            handle_qr_status(store, p, cx);
        }
        "qr-done" | "logged-in" => handle_qr_done(store, payload, cx),
        "chat-event" => handle_chat_event(store, payload, cx),
        "upload-progress" => {
            let id = payload
                .get("id")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string();
            let done = payload.get("done").and_then(|x| x.as_i64()).unwrap_or(0);
            let total = payload.get("total").and_then(|x| x.as_i64()).unwrap_or(0);
            if id.is_empty() {
                return;
            }
            store.update(cx, |s, cx| {
                s.uploads.insert(id.clone(), (done, total));
                cx.notify();
            });
            if total > 0 && done >= total {
                let store_u = store.clone();
                cx.spawn(async move |cx: &mut AsyncApp| {
                    cx.background_executor()
                        .timer(Duration::from_millis(1200))
                        .await;
                    store_u.update(cx, |s, cx| {
                        if s.uploads.remove(&id).is_some() {
                            cx.notify();
                        }
                    });
                })
                .detach();
            }
        }
        "call-state" => handle_call_state(store, payload, cx),
        "call-video" => handle_call_video(store, payload, cx),
        "call-local-video" => handle_call_local_video(store, payload, cx),
        "call-peer-cam" => handle_call_peer_cam(store, payload, cx),
        "call-peer-mute" => {
            let muted = payload
                .get("muted")
                .and_then(|x| x.as_bool())
                .unwrap_or(false);
            store.update(cx, |s, cx| {
                if let Some(c) = s.call_state.as_mut() {
                    c.peer_muted = muted;
                    s.emit_active_call_window(cx);
                    cx.notify();
                }
            });
        }
        "group-call-state" => handle_group_call_state(store, payload, cx),
        "group-call-video" => {
            // `ActiveCallWindowView` đã tự poll khung hình live 30-60Hz độc lập;
            // chỉ phát notify khi trạng thái `has_media` chuyển từ false -> true để tránh render thừa toàn shell.
            store.update(cx, |s, cx| {
                if let Some(g) = s.group_call.as_mut() {
                    if !g.has_media {
                        g.has_media = true;
                        s.emit_active_call_window(cx);
                        cx.notify();
                    }
                }
            });
        }
        "group-call-local-video" => {
            // `ActiveCallWindowView` đã tự đọc khung video cục bộ trực tiếp từ `zalo_app::call_video`.
        }
        "group-call-level" => {
            if let Some(level) = payload.get("level").and_then(|x| x.as_f64()) {
                crate::ui::active_call_window::push_mic_level(level as f32);
            }
        }
        "group-call-speaking" => {
            let Some(ssrc) = payload.get("ssrc").and_then(|x| x.as_u64()) else {
                return;
            };
            let on = payload.get("on").and_then(|x| x.as_bool()).unwrap_or(false);
            store.update(cx, |s, cx| {
                if let Some(g) = s.group_call.as_mut() {
                    g.speaking.retain(|x| *x != ssrc as u32);
                    if on {
                        g.speaking.push(ssrc as u32);
                    }
                    s.emit_active_call_window(cx);
                    cx.notify();
                }
            });
        }
        "group-call-ended" => handle_group_call_ended(store, payload, cx),
        "data-wiped" => reset_session(store.clone(), cx),
        "logged-out" => {
            reset_session(store.clone(), cx);
            crate::app::social_actions::start_qr(store.clone(), cx);
        }
        "sync-progress" => handle_sync_progress(store, payload, cx),
        "sync-postprocess-done" => handle_post_sync_or_reconnect(store, false, cx),
        "ws-reconnected" | "ws_reconnected" => handle_post_sync_or_reconnect(store, true, cx),
        "session-expired" => {
            reset_session(store.clone(), cx);
            store.update(cx, |s, cx| {
                let msg = i18n::t(
                    s.lang(),
                    "Phiên đã hết hạn, quét QR lại",
                    "Session expired, please scan QR again",
                );
                s.show_toast(msg, true, cx);
            });
            let store_qr = store.clone();
            cx.spawn(async move |cx: &mut AsyncApp| {
                cx.background_executor()
                    .timer(Duration::from_millis(600))
                    .await;
                cx.update(|cx| start_qr(store_qr, cx));
            })
            .detach();
        }
        "friends-changed" => {
            if !store.read(cx).logged_in {
                return;
            }
            api::clear_user_mini_cache();
            crate::ui::info::clear_person_cache();
            refresh_friends_silent(store.clone(), cx);
            chat_actions::load_threads(store.clone(), cx);
        }
        "alias-changed" => {
            if !store.read(cx).logged_in {
                return;
            }
            let uid = payload
                .get("uid")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            let alias = payload
                .get("alias")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            let needs_refresh = payload
                .get("refresh")
                .and_then(|x| x.as_bool())
                .unwrap_or(false);
            if !uid.is_empty() {
                api::invalidate_user_mini(&uid);
            } else {
                api::clear_user_mini_cache();
            }
            crate::ui::info::clear_person_cache();
            if !uid.is_empty() {
                store.update(cx, |s, cx| {
                    let mut changed = s.patch_user_alias(&uid, &alias);
                    let target_name = if !alias.is_empty() {
                        Some(alias.clone())
                    } else {
                        s.friends
                            .iter()
                            .find(|f| f.uid == uid)
                            .map(|f| f.zalo_name.trim().to_string())
                            .filter(|z| !z.is_empty())
                    };
                    if let Some(ref nm) = target_name {
                        for th in s.threads.iter_mut() {
                            if th.id == uid && !th.group {
                                if th.name != *nm {
                                    th.name = nm.clone();
                                    changed = true;
                                }
                                if th.alias != alias {
                                    th.alias = alias.clone();
                                    changed = true;
                                }
                            }
                        }
                        for fr in s.friends.iter_mut() {
                            if fr.uid == uid && fr.name != *nm {
                                fr.name = nm.clone();
                                changed = true;
                            }
                        }
                        if let Some(pc) = s.person_card.as_mut() {
                            if pc.uid == uid && pc.name != *nm {
                                pc.name = nm.clone();
                                changed = true;
                            }
                        }
                    } else {
                        for th in s.threads.iter_mut() {
                            if th.id == uid && !th.group && th.alias != alias {
                                th.alias = alias.clone();
                                changed = true;
                            }
                        }
                    }
                    if s.active.as_deref() == Some(uid.as_str()) && s.alias != alias {
                        s.alias = alias.clone();
                        changed = true;
                    }
                    if changed {
                        cx.notify();
                    }
                });
            }
            if needs_refresh || alias.is_empty() || uid.is_empty() {
                refresh_friends_silent(store.clone(), cx);
                chat_actions::load_threads(store.clone(), cx);
            }
        }
        "group-changed" => {
            if !store.read(cx).logged_in {
                return;
            }
            let gid = payload
                .get("group_id")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            if gid.is_empty() {
                return;
            }
            let gname = payload
                .get("name")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            let gdesc = payload
                .get("desc")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            let gavt = payload
                .get("avatar")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            let gtotal = payload.get("total").and_then(|x| x.as_i64()).unwrap_or(0);
            let (sess_gen, chat_seq_snap, is_active_now) = store.update(cx, |s, cx| {
                let mut changed = false;
                if let Some(th) = s.threads.iter_mut().find(|t| t.id == gid) {
                    if !gname.is_empty() && th.name != gname {
                        th.name = gname.clone();
                        changed = true;
                    }
                    if !gavt.is_empty() && th.avatar != gavt {
                        th.avatar = gavt.clone();
                        changed = true;
                    }
                    if gtotal > 0 && th.member != gtotal {
                        th.member = gtotal;
                        changed = true;
                    }
                }
                if let Some(cached) = s.group_info_cache.get_mut(&gid) {
                    if !gname.is_empty() && cached.name != gname {
                        cached.name = gname.clone();
                        changed = true;
                    }
                    if !gdesc.is_empty() && cached.desc != gdesc {
                        cached.desc = gdesc.clone();
                        changed = true;
                    }
                    if !gavt.is_empty() && cached.avatar != gavt {
                        cached.avatar = gavt.clone();
                        changed = true;
                    }
                    if gtotal > 0 && cached.total != gtotal {
                        cached.total = gtotal;
                        changed = true;
                    }
                }
                let active_now = s.active.as_deref() == Some(gid.as_str());
                if active_now {
                    if !gname.is_empty() && s.group_info.name != gname {
                        s.group_info.name = gname.clone();
                        changed = true;
                    }
                    if !gdesc.is_empty() && s.group_info.desc != gdesc {
                        s.group_info.desc = gdesc.clone();
                        changed = true;
                    }
                    if !gavt.is_empty() && s.group_info.avatar != gavt {
                        s.group_info.avatar = gavt.clone();
                        changed = true;
                    }
                    if gtotal > 0 && s.group_info.total != gtotal {
                        s.group_info.total = gtotal;
                        changed = true;
                    }
                }
                if changed {
                    cx.notify();
                }
                (s.session_gen, s.chat_seq, active_now)
            });
            // Đồng bộ nền `api::group_info` ngay (không bị chặn bởi debounce 3s của tin hệ thống)
            // để lấy trọn vẹn tên, mô tả (`desc`), ảnh đại diện, sĩ số & danh sách thành viên mới nhất,
            // đồng thời kéo lại `/api/group/history` nếu nhóm đang mở để đồng bộ đủ thông báo hệ thống.
            let store_g = store.clone();
            let gtid = gid.clone();
            cx.spawn(async move |cx: &mut AsyncApp| {
                let gtid_bg = gtid.clone();
                let (info_res, hist_res) = spawn_bg(async move {
                    let g = api::group_info(&gtid_bg).await;
                    let hist = if is_active_now {
                        api::sync_history_remote(&gtid_bg).await.ok().flatten()
                    } else {
                        None
                    };
                    (g, hist)
                })
                .await
                .unwrap_or_else(|_| (api::GroupInfo::default(), None));
                let mut g = info_res;
                let has_info = !(g.id.is_empty() && g.members.is_empty() && g.total == 0 && g.name.is_empty());
                store_g.update(cx, |s, cx| {
                    if !s.logged_in || s.session_gen != sess_gen {
                        return;
                    }
                    if has_info {
                        if let Some(th) = s.threads.iter_mut().find(|t| t.id == gtid) {
                            if !g.name.trim().is_empty() {
                                th.name = g.name.clone();
                            }
                            if !g.avatar.trim().is_empty() {
                                th.avatar = g.avatar.clone();
                            }
                            if g.total > 0 {
                                th.member = g.total;
                            }
                        }
                        if let Some(prev) = s.group_info_cache.get(&gtid) {
                            if g.members.is_empty() && !prev.members.is_empty() {
                                g.members = prev.members.clone();
                            }
                            if g.member_avatars.is_empty() && !prev.member_avatars.is_empty() {
                                g.member_avatars = prev.member_avatars.clone();
                            }
                        }
                        s.cache_group_info(gtid.clone(), g.clone());
                        if s.active.as_deref() == Some(gtid.as_str()) {
                            s.set_group_info(g);
                        }
                    }
                    if s.active.as_deref() == Some(gtid.as_str())
                        && s.chat_seq == chat_seq_snap
                        && !s.has_newer
                    {
                        if let Some(fresh) = hist_res {
                            if !fresh.is_empty() {
                                crate::app::chat_actions::apply_loaded_messages(
                                    s, &gtid, fresh, false, cx,
                                );
                            }
                        }
                    }
                    cx.notify();
                });
            })
            .detach();
        }
        "system-event" => handle_system_event(store, payload, cx),
        "legacy-session-incomplete" => store.update(cx, |s, cx| {
            let msg = i18n::t(
                s.lang(),
                "Phiên cũ thiếu thông tin đăng nhập. Hãy quét mã QR để đăng nhập lại.",
                "The saved session is incomplete. Scan the QR code to sign in again.",
            );
            s.show_toast(msg, true, cx);
        }),
        "legacy-session-unencrypted" => store.update(cx, |s, cx| {
            let msg = i18n::t(
                s.lang(),
                "Thông tin đăng nhập trong session.json cũ vẫn chưa được mã hoá. Hãy kiểm tra OS Keyring và quyền ghi tệp rồi mở lại ứng dụng.",
                "Sign-in data in the old session.json is still unencrypted. Check the OS keyring and file permissions, then restart the app.",
            );
            s.keyring_warning = Some(msg.into());
            s.show_toast(msg, true, cx);
        }),
        "keyring-warning" => {
            let reason = payload
                .get("reason")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string();
            store.update(cx, |s, cx| {
                let msg = if s.lang().is_en() {
                    "OS Keyring unavailable — running in RAM-only mode (session & DB are not written unencrypted to disk). Enable OS Keyring to persist securely.".to_string()
                } else {
                    "OS Keyring chưa sẵn sàng — phiên đang chạy an toàn ở chế độ chỉ lưu RAM (không ghi secret/CSDL dạng rõ xuống đĩa). Hãy bật OS Keyring để lưu đăng nhập an toàn.".to_string()
                };
                s.keyring_warning = Some(if reason.is_empty() {
                    msg.clone()
                } else {
                    format!("{msg} ({reason})")
                });
                s.show_toast(msg, true, cx);
            });
        }
        _ => {}
    }
}

fn handle_qr_status(store: &Entity<AppStore>, payload: Value, cx: &mut App) {
    let state = payload.get("state").and_then(|x| x.as_str()).unwrap_or("");
    let should_retry_qr = store.update(cx, |s, cx| {
        if let Some(img) = payload.get("qr_image").and_then(|x| x.as_str()) {
            if !img.is_empty() {
                s.qr_image = Some(img.to_string());
            }
        }
        if let Some(name) = payload.get("name").and_then(|x| x.as_str()) {
            if !name.is_empty() {
                s.qr_name = name.to_string();
            }
        }
        if let Some(av) = payload.get("avatar").and_then(|x| x.as_str()) {
            if !av.is_empty() {
                s.qr_avatar = av.to_string();
            }
        }
        let refreshed = payload
            .get("refreshed")
            .and_then(|x| x.as_bool())
            .unwrap_or(false);
        if refreshed {
            s.qr_name.clear();
            s.qr_avatar.clear();
            s.qr_err = false;
            s.qr_busy = false;
        }
        let mut retry = false;
        let lang = s.lang();
        match state {
            "waiting" => {
                if s.qr_msg.is_empty() || refreshed {
                    s.qr_msg = i18n::t(
                        lang,
                        "Quét mã bằng Zalo trên điện thoại",
                        "Scan the QR code with Zalo on your phone",
                    )
                    .into();
                }
            }
            "scanned" | "confirmed" => {
                // Có tiến trình thật từ người dùng -> xoá bộ đếm tự lấy lại mã (#79).
                s.qr_auto_retries = 0;
                s.qr_msg = if state == "scanned" {
                    i18n::t(
                        lang,
                        "Đã quét, xác nhận trên điện thoại",
                        "Scanned — confirm on your phone",
                    )
                } else {
                    i18n::t(lang, "Đã xác nhận, đang đăng nhập…", "Confirmed, logging in…")
                }
                .into();
            }
            "expired" => {
                s.qr_image = None;
                s.qr_name.clear();
                s.qr_avatar.clear();
                s.qr_busy = false;
                if s.qr_auto_retries < 3 {
                    s.qr_auto_retries = s.qr_auto_retries.saturating_add(1);
                    s.qr_msg = i18n::t(
                        lang,
                        "Mã QR đã hết hạn, đang lấy mã mới…",
                        "QR code expired, fetching a new one…",
                    )
                    .into();
                    retry = true;
                } else {
                    // Dừng vòng tự động để không "refresh" mãi (#79): trả quyền chủ động về người dùng.
                    s.qr_err = true;
                    s.qr_msg = i18n::t(
                        lang,
                        "Mã QR liên tục hết hạn. Bấm “Lấy mã mới” để thử lại.",
                        "The QR code keeps expiring. Press “New code” to retry.",
                    )
                    .into();
                }
            }
            "cancelled" => {
                s.qr_image = None;
                s.qr_name.clear();
                s.qr_avatar.clear();
                s.qr_busy = false;
                s.qr_msg = i18n::t(lang, "Đã huỷ đăng nhập", "Login cancelled").into();
            }
            "error" => {
                s.qr_image = None;
                s.qr_name.clear();
                s.qr_avatar.clear();
                s.qr_busy = false;
                s.qr_err = true;
                let fallback = i18n::t(
                    lang,
                    "Đăng nhập lỗi, thử lại",
                    "Login failed, please try again",
                );
                let msg = payload
                    .get("message")
                    .and_then(|x| x.as_str())
                    .unwrap_or(fallback);
                s.qr_msg = msg.to_string();
            }
            _ => {}
        }
        cx.notify();
        retry
    });

    if should_retry_qr {
        let store_qr = store.clone();
        cx.spawn(async move |cx: &mut AsyncApp| {
            cx.background_executor()
                .timer(Duration::from_millis(800))
                .await;
            let logged_in = cx.update(|cx| store_qr.read(cx).logged_in);
            if !logged_in {
                cx.update(|cx| start_qr(store_qr, cx));
            }
        })
        .detach();
    }
}

fn handle_qr_done(store: &Entity<AppStore>, payload: Value, cx: &mut App) {
    let uid = payload
        .get("uid")
        .and_then(|x| x.as_str())
        .unwrap_or("?")
        .to_string();
    let auto_sync = payload
        .get("auto_sync")
        .and_then(|x| x.as_bool())
        .unwrap_or(false);
    system::sound::stop_ringtone_loop();
    system::notification::close_incoming_call_notification();
    clear_all_static_ui_caches();
    let saved_packs = api::saved_packs();
    let sticker_recent = api::recent_stickers();

    store.update(cx, |s, cx| {
        let qr_name = std::mem::take(&mut s.qr_name);
        let qr_avatar = std::mem::take(&mut s.qr_avatar);
        s.reset_account_session_state();
        s.saved_packs = saved_packs;
        s.sticker_recent = sticker_recent;
        s.account = format!("uid {uid}");
        s.my_uid = uid;
        s.logged_in = true;
        s.qr_image = None;
        s.qr_msg.clear();
        s.qr_err = false;
        s.qr_busy = false;
        s.me = api::MeProfile {
            name: qr_name,
            avatar: qr_avatar,
            ..Default::default()
        };
        s.rail_tab = 0;
        s.side_tab = 0;
        s.contacts_tab = 0;
        let lang = s.lang();
        if auto_sync {
            s.sync_open = true;
            s.sync_msg = i18n::t(
                lang,
                "Đang kết nối để đồng bộ tin nhắn từ điện thoại…",
                "Connecting to sync messages from your phone…",
            )
            .into();
            s.sync_progress = SyncProgress {
                running: true,
                phase: "conversation".into(),
                status: i18n::t(
                    lang,
                    "Đang chuẩn bị đồng bộ từ điện thoại…",
                    "Preparing to sync from your phone…",
                )
                .into(),
                percent: 5,
                ..Default::default()
            };
        } else {
            s.sync_open = false;
            s.sync_msg.clear();
            s.sync_progress = SyncProgress::default();
        }
        s.sync_unread_badge();
        let logged_msg = i18n::t(lang, "Đã đăng nhập", "Logged in");
        s.show_toast(logged_msg, false, cx);
        cx.emit(AppEvent::ComposerSetDraft(String::new()));
        cx.emit(AppEvent::SyncIncomingCallWindow(None));
        cx.emit(AppEvent::SyncActiveCallWindow(ActiveCallSnapshot::None));
        cx.emit(AppEvent::LoggedInChanged(true));
        cx.notify();
    });

    load_emoji(store.clone(), cx);
    load_me(store.clone(), cx);
    chat_actions::load_threads(store.clone(), cx);
    let store_saved = store.clone();
    cx.spawn(async move |cx: &mut AsyncApp| {
        chat_actions::hydrate_saved_files_async(store_saved, cx).await;
    })
    .detach();
}

// ---------------------------------------------------------------------------
// Sự kiện cuộc gọi 1-1 & cuộc gọi nhóm
// ---------------------------------------------------------------------------

fn handle_call_state(store: &Entity<AppStore>, payload: Value, cx: &mut App) {
    let state = payload.get("state").and_then(|x| x.as_str()).unwrap_or("");
    if state.is_empty() {
        return;
    }
    if state == "incoming" {
        system::sound::start_ringtone_loop();
    } else {
        system::sound::stop_ringtone_loop();
        system::notification::close_incoming_call_notification();
    }

    let incoming_cid = payload
        .get("call_id")
        .and_then(|v| {
            v.as_u64()
                .or_else(|| v.as_str().and_then(|s| s.parse::<u64>().ok()))
        })
        .unwrap_or(0);

    let (terminal, sync_peer_after_call, incoming_notif) = store.update(cx, |s, cx| {
        let prev = s.call_state.clone();
        let was_incoming = prev.as_ref().map(|p| p.state == "incoming").unwrap_or(false);
        let is_fresh = matches!(state, "incoming" | "calling")
            && prev
                .as_ref()
                .map(|p| {
                    p.call_id == 0
                        || (incoming_cid != 0 && p.call_id != incoming_cid)
                        || matches!(p.state.as_str(), "ended" | "incoming-ended")
                })
                .unwrap_or(true);

        let mut c = if is_fresh {
            let mut fresh = CallUi {
                peer_cam_on: true,
                ..Default::default()
            };
            if state == "calling" {
                if let Some(p) = prev
                    .as_ref()
                    .filter(|x| x.call_id == 0 && x.state == "calling")
                {
                    fresh.peer_uid = p.peer_uid.clone();
                    fresh.name = p.name.clone();
                    fresh.avatar = p.avatar.clone();
                    fresh.video = p.video;
                    fresh.cam_on = p.cam_on;
                }
            }
            fresh
        } else {
            prev.unwrap_or_else(|| CallUi {
                peer_cam_on: true,
                ..Default::default()
            })
        };

        c.state = state.to_string();
        if incoming_cid != 0 {
            c.call_id = incoming_cid;
        }
        if let Some(v) = payload.get("video").and_then(|x| x.as_bool()) {
            c.video = v;
            if state == "incoming" || state == "calling" {
                c.cam_on = v;
            }
        }
        if let Some(v) = payload.get("cam_on").and_then(|x| x.as_bool()) {
            c.cam_on = v;
        }
        if let Some(v) = payload.get("sharing_screen").and_then(|x| x.as_bool()) {
            c.sharing_screen = v;
        }
        if let Some(v) = payload.get("speaker_off").and_then(|x| x.as_bool()) {
            c.speaker_off = v;
        }
        if let Some(v) = payload.get("muted").and_then(|x| x.as_bool()) {
            c.muted = v;
        }
        if let Some(e) = payload.get("error").and_then(|x| x.as_str()) {
            c.error = e.to_string();
        } else if is_fresh {
            c.error.clear();
        }
        if let Some(n) = payload.get("name").and_then(|x| x.as_str()) {
            if !n.trim().is_empty() {
                c.name = n.trim().to_string();
            }
        }
        if let Some(a) = payload.get("avatar").and_then(|x| x.as_str()) {
            if !a.trim().is_empty() {
                c.avatar = a.trim().to_string();
            }
        }
        let peer = payload
            .get("peer_uid")
            .and_then(|x| x.as_str())
            .unwrap_or("");
        if !peer.is_empty() {
            c.peer_uid = peer.to_string();
            if let Some(t) = s.threads.iter().find(|t| t.id == peer) {
                if c.name.is_empty() {
                    c.name = t.name.clone();
                }
                if c.avatar.is_empty() && !t.avatar.trim().is_empty() && !t.avatar.ends_with("/default") {
                    c.avatar = t.avatar.clone();
                }
            }
            if c.avatar.is_empty() || c.name.is_empty() {
                if let Some(f) = s.friends.iter().find(|f| f.uid == peer) {
                    if c.name.is_empty() && !f.name.trim().is_empty() {
                        c.name = f.name.clone();
                    }
                    if c.avatar.is_empty() && !f.avatar.trim().is_empty() && !f.avatar.ends_with("/default") {
                        c.avatar = f.avatar.clone();
                    }
                }
            }
            if c.avatar.is_empty() || c.name.is_empty() {
                if let Some(u) = api::cached_user_mini(peer) {
                    if c.name.is_empty() && !u.name.trim().is_empty() {
                        c.name = u.name;
                    }
                    if c.avatar.is_empty() && !u.avatar.trim().is_empty() && !u.avatar.ends_with("/default") {
                        c.avatar = u.avatar;
                    }
                }
            }
        }
        if c.name.is_empty() && !c.peer_uid.is_empty() {
            c.name = i18n::t(s.lang(), "Cuộc gọi Zalo", "Zalo Call").to_string();
        }
        if state == "connected" && c.started_ms == 0 {
            c.started_ms = now_ms();
        }

        let terminal = state == "ended" || state == "incoming-ended";
        let sync_peer = c.peer_uid.clone();
        if terminal {
            c.minimized = false;
            c.maximized = false;
            c.sharing_screen = false;
            c.has_remote_video = false;
            c.has_local_video = false;
            zalo_app::call_video::clear_live_frame("1v1-peer");
            zalo_app::call_video::clear_live_frame("1v1-local");
        }
        let incoming_notif = if state == "incoming" && (is_fresh || !was_incoming) {
            Some((c.call_id.to_string(), c.name.clone(), c.video))
        } else {
            None
        };
        s.call_state = Some(c);
        s.emit_incoming_call_window(cx);
        s.emit_active_call_window(cx);
        cx.notify();
        (terminal, sync_peer, incoming_notif)
    });

    if let Some((cid, caller, video)) = incoming_notif {
        if store.read(cx).app_lock.locked() {
            return;
        }
        system::notification::notify_incoming_call(cid, caller, video, false);
    }

    if terminal {
        let sess_gen = store.read(cx).session_gen;
        if !sync_peer_after_call.is_empty() {
            let store_sync = store.clone();
            let peer_ref = sync_peer_after_call;
            cx.spawn(async move |cx: &mut AsyncApp| {
                cx.background_executor()
                    .timer(Duration::from_millis(1200))
                    .await;
                let still_valid = cx.update(|cx| {
                    let s = store_sync.read(cx);
                    s.logged_in && s.session_gen == sess_gen
                });
                if !still_valid {
                    return;
                }
                api::invalidate_thread_msg_cache(&peer_ref);
                let is_active = cx
                    .update(|cx| store_sync.read(cx).active.as_deref() == Some(peer_ref.as_str()));
                if is_active {
                    load_chat_async(store_sync.clone(), peer_ref, cx).await;
                } else {
                    let p_bg = peer_ref.clone();
                    let _ = spawn_bg(async move { api::history(&p_bg).await }).await;
                }
                load_threads_async(store_sync, cx).await;
            })
            .detach();
        }
        let store_clear = store.clone();
        cx.spawn(async move |cx: &mut AsyncApp| {
            cx.background_executor()
                .timer(Duration::from_millis(2200))
                .await;
            store_clear.update(cx, |s, cx| {
                if s.session_gen != sess_gen {
                    return;
                }
                let ended = s
                    .call_state
                    .as_ref()
                    .map(|c| c.state == "ended" || c.state == "incoming-ended")
                    .unwrap_or(false);
                if ended {
                    s.call_state = None;
                    s.emit_incoming_call_window(cx);
                    s.emit_active_call_window(cx);
                    cx.notify();
                }
            });
        })
        .detach();
    }
}

fn handle_call_video(store: &Entity<AppStore>, payload: Value, cx: &mut App) {
    let seq = payload.get("seq").and_then(|x| x.as_u64()).unwrap_or(0);
    let w = payload.get("width").and_then(|x| x.as_u64()).unwrap_or(0) as u32;
    let h = payload.get("height").and_then(|x| x.as_u64()).unwrap_or(0) as u32;
    let cid = payload.get("call_id").and_then(|x| x.as_u64());
    store.update(cx, |s, cx| {
        let Some(c) = s.call_state.as_mut() else {
            return;
        };
        if cid.is_some() && cid != Some(c.call_id) {
            return;
        }
        if c.state != "connected" && c.state != "connecting" {
            return;
        }
        let has_vid = seq > 0;
        let want_portrait = if w > 0 && h > 0 {
            (w as f64 / h as f64) < 1.15
        } else {
            c.is_portrait
        };
        let orient_changed = w > 0 && h > 0 && want_portrait != c.is_portrait;
        let changed = c.has_remote_video != has_vid
            || (has_vid && !c.peer_cam_on)
            || (c.video_w == 0 && w > 0)
            || orient_changed;
        if changed {
            let had_before = c.has_remote_video;
            c.has_remote_video = has_vid;
            if has_vid {
                c.peer_cam_on = true;
            }
            if w > 0 && h > 0 {
                c.video_w = w;
                c.video_h = h;
                if want_portrait != c.is_portrait {
                    c.portrait_streak = c.portrait_streak.saturating_add(1);
                    if c.portrait_streak >= 3 || c.started_ms == 0 || !had_before {
                        c.is_portrait = want_portrait;
                        c.portrait_streak = 0;
                    }
                } else {
                    c.portrait_streak = 0;
                }
            }
            s.emit_active_call_window(cx);
            cx.notify();
        }
    });
}

fn handle_call_local_video(store: &Entity<AppStore>, payload: Value, cx: &mut App) {
    let seq = payload.get("seq").and_then(|x| x.as_u64()).unwrap_or(0);
    let cid = payload.get("call_id").and_then(|x| x.as_u64());
    store.update(cx, |s, cx| {
        let Some(c) = s.call_state.as_mut() else {
            return;
        };
        if cid.is_some() && cid != Some(c.call_id) {
            return;
        }
        let has_local = seq > 0;
        if c.has_local_video != has_local {
            c.has_local_video = has_local;
            s.emit_active_call_window(cx);
            cx.notify();
        }
    });
}

fn handle_call_peer_cam(store: &Entity<AppStore>, payload: Value, cx: &mut App) {
    let on = payload
        .get("on")
        .or_else(|| payload.get("cam_on"))
        .and_then(|x| x.as_bool())
        .unwrap_or(true);
    store.update(cx, |s, cx| {
        if let Some(c) = s.call_state.as_mut() {
            c.peer_cam_on = on;
            if on {
                c.video = true;
            } else {
                c.has_remote_video = false;
                zalo_app::call_video::clear_live_frame("1v1-peer");
            }
            s.emit_active_call_window(cx);
            cx.notify();
        }
    });
}

fn handle_group_call_state(store: &Entity<AppStore>, payload: Value, cx: &mut App) {
    let state = payload
        .get("state")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string();
    if state.is_empty() {
        return;
    }
    if state == "incoming" {
        system::sound::start_ringtone_loop();
    } else {
        system::sound::stop_ringtone_loop();
        system::notification::close_incoming_call_notification();
    }
    let mut g = GroupUi {
        call_id: json_id(payload.get("call_id")),
        conv_id: json_id(payload.get("conv_id")),
        host_id: json_id(payload.get("host_id")),
        state,
        name: payload
            .get("name")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string(),
        avatar: payload
            .get("avatar")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string(),
        video: payload
            .get("video")
            .and_then(|x| x.as_bool())
            .unwrap_or(false),
        muted: payload
            .get("muted")
            .and_then(|x| x.as_bool())
            .unwrap_or(false),
        speaker_off: payload
            .get("speaker_off")
            .and_then(|x| x.as_bool())
            .unwrap_or(false),
        cam_on: payload
            .get("cam_on")
            .and_then(|x| x.as_bool())
            .unwrap_or(false),
        sharing_screen: payload
            .get("sharing_screen")
            .and_then(|x| x.as_bool())
            .unwrap_or(false),
        started_ms: payload
            .get("started_ms")
            .and_then(|x| x.as_i64())
            .unwrap_or(0),
        error: payload
            .get("error")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string(),
        has_media: payload
            .get("has_media")
            .and_then(|x| x.as_bool())
            .unwrap_or(false),
        count: payload.get("count").and_then(|x| x.as_i64()).unwrap_or(0),
        ..Default::default()
    };
    if let Some(arr) = payload.get("members").and_then(|x| x.as_array()) {
        for m in arr {
            g.members.push(GroupMemberUi {
                id: json_id(m.get("id")),
                name: m
                    .get("name")
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .to_string(),
                avatar: m
                    .get("avatar")
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .to_string(),
                muted: m.get("muted").and_then(|x| x.as_bool()).unwrap_or(false),
                video: m.get("video").and_then(|x| x.as_bool()).unwrap_or(false),
                call_state: m.get("callState").and_then(|x| x.as_i64()).unwrap_or(0),
                me: m.get("self").and_then(|x| x.as_bool()).unwrap_or(false),
            });
        }
    }

    let incoming_notif = store.update(cx, |s, cx| {
        let was_same_incoming = s
            .group_call
            .as_ref()
            .map(|p| p.incoming() && p.call_id == g.call_id)
            .unwrap_or(false);
        if g.name.trim().is_empty() && !g.conv_id.is_empty() {
            if let Some(t) = s.threads.iter().find(|t| t.id == g.conv_id) {
                g.name = t.name.clone();
                if g.avatar.trim().is_empty() {
                    g.avatar = t.avatar.clone();
                }
            }
        }
        if g.name.trim().is_empty() {
            g.name = i18n::t(s.lang(), "Cuộc gọi nhóm", "Group call").to_string();
        }
        if let Some(p) = s.group_call.as_ref() {
            if p.call_id == g.call_id {
                g.speaking = p.speaking.clone();
                g.minimized = p.minimized;
                g.maximized = p.maximized;
            }
        }
        let live: HashSet<u32> = g
            .members
            .iter()
            .filter_map(|m| m.id.parse::<u32>().ok())
            .collect();
        g.speaking.retain(|ssrc| live.contains(ssrc));
        let incoming_notif = if g.incoming() && !was_same_incoming {
            Some((g.call_id.clone(), g.name.clone(), g.video))
        } else {
            None
        };
        s.group_call = Some(g);
        s.emit_incoming_call_window(cx);
        s.emit_active_call_window(cx);
        cx.notify();
        incoming_notif
    });

    if let Some((cid, caller, video)) = incoming_notif {
        if store.read(cx).app_lock.locked() {
            return;
        }
        system::notification::notify_incoming_call(cid, caller, video, true);
    }
}

fn handle_group_call_ended(store: &Entity<AppStore>, payload: Value, cx: &mut App) {
    system::sound::stop_ringtone_loop();
    system::notification::close_incoming_call_notification();
    let id = json_id(payload.get("call_id"));
    let mut sync_group_id = json_id(payload.get("conv_id").or_else(|| payload.get("group_id")));
    store.update(cx, |s, cx| {
        if let Some(g) = s.group_call.as_ref() {
            if sync_group_id.is_empty() {
                sync_group_id = g.conv_id.clone();
            }
            if id.is_empty() || g.call_id == id {
                s.group_call = None;
                zalo_app::call_video::clear_live_frames_prefix("grp-");
            }
        }
        s.emit_incoming_call_window(cx);
        s.emit_active_call_window(cx);
        cx.notify();
    });

    if !sync_group_id.is_empty() {
        let sess_gen = store.read(cx).session_gen;
        let store_sync = store.clone();
        cx.spawn(async move |cx: &mut AsyncApp| {
            cx.background_executor()
                .timer(Duration::from_millis(1500))
                .await;
            let still_valid = cx.update(|cx| {
                let s = store_sync.read(cx);
                s.logged_in && s.session_gen == sess_gen
            });
            if !still_valid {
                return;
            }
            api::invalidate_thread_msg_cache(&sync_group_id);
            let is_active = cx
                .update(|cx| store_sync.read(cx).active.as_deref() == Some(sync_group_id.as_str()));
            if is_active {
                load_chat_async(store_sync.clone(), sync_group_id, cx).await;
            } else {
                let g_bg = sync_group_id.clone();
                let _ = spawn_bg(async move { api::history(&g_bg).await }).await;
            }
            load_threads_async(store_sync, cx).await;
        })
        .detach();
    }
}

// ---------------------------------------------------------------------------
// Đồng bộ lịch sử (sync-progress) & Bạn bè
// ---------------------------------------------------------------------------

fn handle_sync_progress(store: &Entity<AppStore>, payload: Value, cx: &mut App) {
    if !store.read(cx).logged_in {
        return;
    }
    let prog = SyncProgress::from_value(&payload);
    let chunk_done = payload.get("chunk_done").and_then(|x| x.as_u64());
    let summary = sync_summary(&payload);
    store.update(cx, |s, cx| {
        s.sync_msg = summary;
        s.sync_progress = prog.clone();
        cx.notify();
    });

    if prog.done {
        reset_last_sync_reload();
    }
    let is_final = prog.done && !prog.running;
    let should_refresh = if is_final {
        true
    } else if prog.running {
        last_sync_reload_slot()
            .lock()
            .map(|mut state| {
                let first_chunk_ready = chunk_done == Some(0) && state.0 != Some(0);
                // Giãn nhịp làm mới sidebar lên 20s khi đang sync nền để tránh làm lag thao tác đọc/gõ.
                let periodic = state.1.elapsed() >= Duration::from_secs(20) && prog.messages > 0;
                if first_chunk_ready || periodic {
                    state.0 = chunk_done;
                    state.1 = Instant::now();
                    true
                } else {
                    false
                }
            })
            .unwrap_or(false)
    } else {
        false
    };

    if should_refresh {
        let (sess_gen, active, active_empty) = {
            let s = store.read(cx);
            (s.session_gen, s.active.clone(), s.messages.is_empty())
        };
        let should_reload_active = is_final || active_empty;
        // Chỉ xoá toàn bộ cache tin nhắn khi đồng bộ hoàn tất hoặc hội thoại đang mở đang trống —
        // tránh xoá cache mỗi 20s làm giật khung chat đang đọc khi sync chạy nền.
        if should_reload_active {
            api::invalidate_all_msg_caches();
        }
        let store_s = store.clone();
        cx.spawn(async move |cx: &mut AsyncApp| {
            let still_valid =
                store_s.read_with(cx, |s, _| s.logged_in && s.session_gen == sess_gen);
            if !still_valid {
                return;
            }
            load_threads_async(store_s.clone(), cx).await;
            if should_reload_active {
                let still_valid =
                    store_s.read_with(cx, |s, _| s.logged_in && s.session_gen == sess_gen);
                if still_valid {
                    if let Some(tid) = active {
                        reload_chat_async(store_s, tid, cx).await;
                    }
                }
            }
        })
        .detach();
    }
}

/// Xử lý `"sync-postprocess-done"` (sau khi `repair_synced_message_labels` & `resolve_unknown_senders`
/// hoàn tất trên SQLite) hoặc `"ws_reconnected"` (sau khi WebSocket kết nối lại):
/// xoá `thread_msg_cache`, nạp lại danh sách hội thoại, và làm mới hội thoại đang mở từ SQLite
/// để tên người gửi & nhãn vừa sửa hiển thị tức thì.
fn handle_post_sync_or_reconnect(
    store: &Entity<AppStore>,
    is_ws_reconnect: bool,
    cx: &mut App,
) {
    let (logged_in, sess_gen) = {
        let s = store.read(cx);
        (s.logged_in, s.session_gen)
    };
    if !logged_in {
        return;
    }
    api::invalidate_all_msg_caches();
    let store_s = store.clone();
    cx.spawn(async move |cx: &mut AsyncApp| {
        let still_valid = store_s.read_with(cx, |s, _| s.logged_in && s.session_gen == sess_gen);
        if !still_valid {
            return;
        }
        load_threads_async(store_s.clone(), cx).await;
        if store_s.read_with(cx, |s, _| s.app_lock.locked()) {
            return;
        }
        let active_tid = store_s.read_with(cx, |s, _| {
            (s.logged_in && s.session_gen == sess_gen)
                .then(|| s.active.clone())
                .flatten()
        });
        let Some(tid) = active_tid else {
            return;
        };
        api::invalidate_thread_msg_cache(&tid);
        if is_ws_reconnect {
            load_chat_async(store_s, tid, cx).await;
        } else {
            let tid_bg = tid.clone();
            if let Ok(Ok(fresh)) =
                spawn_bg(async move { api::history_local_fresh_async(&tid_bg).await }).await
            {
                store_s.update(cx, |s, cx| {
                    if s.logged_in
                        && s.session_gen == sess_gen
                        && s.active.as_deref() == Some(tid.as_str())
                    {
                        chat_actions::apply_loaded_messages(s, &tid, fresh, false, cx);
                    }
                });
            }
        }
    })
    .detach();
}

fn sync_check_now(store: Entity<AppStore>, cx: &mut App) {
    let sess_gen = store.update(cx, |s, cx| {
        s.sync_msg = i18n::t(s.lang(), "Đang kiểm tra…", "Checking…").into();
        cx.notify();
        s.session_gen
    });
    cx.spawn(async move |cx: &mut AsyncApp| {
        let res = spawn_bg(api::sync_status())
            .await
            .unwrap_or_else(|e| Err(e.to_string()));
        store.update(cx, |s, cx| {
            if !s.logged_in || s.session_gen != sess_gen {
                return;
            }
            match res {
                Ok(v) => {
                    s.sync_progress = SyncProgress::from_value(&v);
                    s.sync_msg = sync_summary(&v);
                }
                Err(e) => s.sync_msg = e,
            }
            cx.notify();
        });
    })
    .detach();
}

fn refresh_friends_silent(store: Entity<AppStore>, cx: &mut App) {
    let (logged_in, sess_gen) = {
        let s = store.read(cx);
        (s.logged_in, s.session_gen)
    };
    if !logged_in {
        return;
    }
    cx.spawn(async move |cx: &mut AsyncApp| {
        let Ok((friends_res, inc_res, sent_res)) = spawn_bg(async move {
            tokio::join!(
                api::friends_list(),
                api::friend_requests_incoming(),
                api::friend_requests_sent()
            )
        })
        .await
        else {
            return;
        };
        let aliases = spawn_bg(async { tokio::task::spawn_blocking(api::user_aliases).await })
            .await
            .ok()
            .and_then(|r| r.ok());
        store.update(cx, |s, cx| {
            if !s.logged_in || s.session_gen != sess_gen {
                return;
            }
            if let Some(a) = aliases {
                s.set_user_aliases(a);
            }
            if let Ok(list) = friends_res {
                s.friends = list;
            }
            if let Ok(list) = inc_res {
                s.incoming_reqs = list;
            }
            if let Ok(list) = sent_res {
                s.sent_reqs = list;
            }
            cx.notify();
        });
    })
    .detach();
}

// ---------------------------------------------------------------------------
// Sự kiện hội thoại realtime (`chat-event`)
// ---------------------------------------------------------------------------

/// Áp giờ máy chủ cho tin đang hiển thị trong hội thoại đang mở. Khớp theo `msg_id`, hoặc
/// theo `cliMsgId` cho tin còn ở trạng thái `pending-*` (echo về trước phản hồi HTTP).
/// Trả `true` nếu giờ thật sự thay đổi.
pub(crate) fn apply_retime(
    s: &mut AppStore,
    tid: &str,
    msg_id: &str,
    cli_id: &str,
    ts: i64,
) -> bool {
    if ts <= 0 || (msg_id.is_empty() && cli_id.is_empty()) || s.active.as_deref() != Some(tid) {
        return false;
    }
    let pending_id = format!("pending-{cli_id}");
    let Some(m) = s.messages.iter_mut().find(|m| {
        (!msg_id.is_empty() && m.id == msg_id)
            || (!cli_id.is_empty() && (m.cli_id == cli_id || m.id == pending_id))
    }) else {
        return false;
    };
    if m.ts == ts {
        return false;
    }
    let old = std::mem::replace(&mut m.ts, ts);
    s.messages.sort_by_key(|m| m.ts);
    s.bump_messages_rev();
    if let Some(t) = s.threads.iter_mut().find(|t| t.id == tid && t.last_ts == old) {
        t.last_ts = ts;
    }
    true
}

pub fn handle_chat_event(store: &Entity<AppStore>, payload: Value, cx: &mut App) {
    if !store.read(cx).logged_in {
        return;
    }
    let kind = payload.get("type").and_then(|x| x.as_str()).unwrap_or("");
    if matches!(kind, "ws_reconnected" | "ws-reconnected") {
        handle_post_sync_or_reconnect(store, true, cx);
        return;
    }
    if matches!(kind, "sync-postprocess-done" | "sync_postprocess_done") {
        handle_post_sync_or_reconnect(store, false, cx);
        return;
    }
    let tid = payload
        .get("thread_id")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string();
    if tid.is_empty() {
        return;
    }
    if !matches!(kind, "typing" | "typing_stop" | "presence") {
        api::invalidate_thread_msg_cache(&tid);
    }
    let active = store.read(cx).active.as_deref() == Some(tid.as_str())
        && !store.read(cx).app_lock.locked();

    match kind {
        // Giờ máy chủ về sau khi tin tự gửi đã hiện với giờ máy này.
        "retime" => {
            let msg_id = payload.get("msgId").and_then(|x| x.as_str()).unwrap_or("");
            let cli_id = payload.get("cliMsgId").and_then(|x| x.as_str()).unwrap_or("");
            let ts = payload.get("ts").and_then(|x| x.as_i64()).unwrap_or(0);
            store.update(cx, |s, cx| {
                if apply_retime(s, &tid, msg_id, cli_id, ts) {
                    if !s.has_newer {
                        api::update_thread_msg_cache(&tid, &s.messages);
                    }
                    cx.notify();
                }
            });
        }
        "message" => {
            let mut m = api::message_from_event(&payload);
            let my_uid = store.read(cx).my_uid.clone();
            let from_me = payload.get("from").and_then(|v| v.as_str()) == Some("me")
                || (!my_uid.is_empty() && !m.sender_uid.is_empty() && m.sender_uid == my_uid);
            if from_me {
                m.mine = true;
            }
            if active && !m.mine && store.read(cx).typing_until > 0 {
                store.update(cx, |s, cx| {
                    s.typing_until = 0;
                    cx.notify();
                });
            }

            let is_latest_in_thread = update_thread_from_message(store, &tid, &m, active, cx);

            // Desktop notification + âm báo: bỏ qua tin của chính mình và hội thoại tắt thông báo.
            if !m.mine && !store.read(cx).app_lock.locked() {
                let payload_is_group = payload
                    .get("is_group")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let (found_thread, sender) = {
                    let s = store.read(cx);
                    let ft = s.threads.iter().find(|t| t.id == tid).map(|t| {
                        let display_tname = if !t.group && !t.alias.trim().is_empty() {
                            t.alias.trim().to_string()
                        } else {
                            t.name.clone()
                        };
                        (display_tname, t.muted, t.group)
                    });
                    let is_group = ft.as_ref().map(|(_, _, g)| *g).unwrap_or(false)
                        || payload_is_group;
                    // Chỉ hiển thị, không gửi đi.
                    let alias_sender = if is_group {
                        s.alias_of(&m.sender_uid, "").map(str::to_string)
                    } else {
                        None
                    };
                    let resolved_sender = alias_sender.unwrap_or_else(|| {
                        resolve_notification_sender_name(
                            &s.threads,
                            &s.friends,
                            &tid,
                            &m.sender_uid,
                            &m.sender,
                            is_group,
                        )
                    });
                    (ft, resolved_sender)
                };
                let preview = api::preview_text(&m);
                let tid_noti = tid.clone();
                match found_thread {
                    Some((tname, muted, t_group)) if !tname.trim().is_empty() => {
                        if !muted {
                            system::notify_incoming(system::IncomingMessage {
                                thread_id: tid_noti,
                                thread_name: tname,
                                sender,
                                text: preview,
                                is_group: t_group || payload_is_group,
                                mine: false,
                                muted: false,
                            });
                        }
                    }
                    other => {
                        // Tra DB tên/mute trên worker pool để không bao giờ chặn UI thread.
                        spawn_bg(async move {
                            let (mut tname, muted, t_group) = match other {
                                Some(v) => v,
                                None => {
                                    (String::new(), api::is_thread_muted_in_db(&tid_noti), false)
                                }
                            };
                            if tname.trim().is_empty() {
                                tname = api::thread_name_from_db(&tid_noti).unwrap_or_default();
                            }
                            if !muted {
                                system::notify_incoming(system::IncomingMessage {
                                    thread_id: tid_noti,
                                    thread_name: tname,
                                    sender,
                                    text: preview,
                                    is_group: t_group || payload_is_group,
                                    mine: false,
                                    muted: false,
                                });
                            }
                        });
                    }
                }
            }

            let is_sys_msg = crate::ui::rows::is_system(&m);
            let is_local_group_event_msg = m.kind == "group.event";
            if active {
                store.update(cx, |s, cx| {
                    let is_call_msg = m.kind == "chat.recommended"
                        || m.attachment.as_ref().is_some_and(|a| a.kind == "call");
                    let dup_idx = s.messages.iter().position(|x| {
                        if crate::app::chat_actions::distinct_local_sends(x, &m) {
                            return false;
                        }
                        (!m.id.is_empty() && !x.id.is_empty() && x.id == m.id)
                            || (!m.cli_id.is_empty()
                                && x.mine == m.mine
                                && x.cli_id == m.cli_id)
                            || (x.ts == m.ts
                                && x.kind == m.kind
                                && x.text == m.text
                                && (x.sender == m.sender || x.mine == m.mine)
                                && !(m.text.is_empty()
                                    && !m.id.is_empty()
                                    && !x.id.is_empty()
                                    && m.id != x.id
                                    && (m.raw != x.raw
                                        || m.attachment != x.attachment
                                        || m.sticker != x.sticker)))
                            || (!is_call_msg
                                && (m.id.is_empty()
                                    || m.pending
                                    || m.id.starts_with("pending-")
                                    || x.id.is_empty()
                                    || x.pending
                                    || x.id.starts_with("pending-"))
                                && x.mine
                                && m.mine
                                && x.kind == m.kind
                                && x.text == m.text
                                && (x.ts - m.ts).abs() < 120_000)
                    });

                    if let Some(idx) = dup_idx {
                        // Echo tin của mình mang giờ máy chủ: thay giờ tạm theo đồng hồ máy.
                        if m.mine && !m.pending && !m.id.is_empty() && m.ts > 0 {
                            s.messages[idx].ts = m.ts;
                        }
                        merge_duplicate_message(&mut s.messages[idx], m);
                        dedupe_messages(&mut s.messages);
                        s.messages.sort_by_key(|x| x.ts);
                        s.bump_messages_rev();
                    } else if s.has_newer {
                        // Đang xem cửa sổ lịch sử cũ (sau khi nhảy tìm kiếm):
                        // không trộn tin live mới vào cửa sổ cũ; nếu là tin của mình thì kéo về mới nhất,
                        // còn tin đối phương chỉ tăng badge `unread_below`.
                        if m.mine {
                            s.has_newer = false;
                            if let Some(mut local) = api::history_cached_only(&tid) {
                                dedupe_messages(&mut local);
                                s.has_older = local.len() >= crate::app::chat_actions::INITIAL_CHAT_LIMIT;
                                s.messages = local;
                            }
                            s.messages.push(m);
                            dedupe_messages(&mut s.messages);
                            s.messages.sort_by_key(|x| x.ts);
                            s.bump_messages_rev();
                            s.at_bottom = true;
                            s.unread_below = 0;
                            s.scroll_seq = s.scroll_seq.saturating_add(1);
                            cx.emit(AppEvent::ScrollChatBottom);
                        } else {
                            s.unread_below = s.unread_below.saturating_add(1);
                        }
                    } else {
                        let stick = s.at_bottom || m.mine;
                        let is_mine = m.mine;
                        s.messages.push(m);
                        dedupe_messages(&mut s.messages);
                        s.messages.sort_by_key(|x| x.ts);
                        s.bump_messages_rev();
                        let trimmed = if stick {
                            trim_messages_vec_to_window(&mut s.messages)
                        } else {
                            false
                        };
                        if trimmed {
                            s.has_older = true;
                        }
                        if stick {
                            s.scroll_seq = s.scroll_seq.saturating_add(1);
                            s.unread_below = 0;
                            cx.emit(AppEvent::ScrollChatBottom);
                        } else if !is_mine {
                            s.unread_below = s.unread_below.saturating_add(1);
                        }
                    }
                    cx.notify();
                });

                let tid2 = tid.clone();
                spawn_bg(async move {
                    let _ = api::mark_seen(&tid2).await;
                    api::clear_unread_local(&tid2).await;
                });
            } else if m.mine && is_latest_in_thread {
                let tid2 = tid.clone();
                let msg_ts = m.ts;
                spawn_bg(async move {
                    api::clear_unread_local_if_latest(&tid2, msg_ts).await;
                });
            } else if !m.mine {
                let tid2 = tid.clone();
                spawn_bg(async move {
                    api::mark_delivered_bg(&tid2).await;
                });
                // Khi Sidebar đang thu gọn (cả desktop thu gọn lẫn màn hẹp): búng bubble tin mới cạnh giọt nước.
                let start_timer = store.update(cx, |s, cx| {
                    let effective_collapsed = s.compact_layout || s.desktop_sidebar_collapsed;
                    if !effective_collapsed || s.collapsed_drawer_open {
                        return None;
                    }
                    let th = s.threads.iter().find(|t| t.id == tid);
                    if th.is_some_and(|t| t.hidden || t.muted) {
                        return None;
                    }
                    let name = th
                        .map(|t| t.name.clone())
                        .filter(|n| !n.trim().is_empty())
                        .unwrap_or_else(|| m.sender.clone());
                    let avatar = th.map(|t| t.avatar.clone()).unwrap_or_default();
                    let prev = api::preview_text(&m);
                    let ttl = s.shell_settings.sidebar_bubble_ttl_ms;
                    s.push_or_promote_peek_bubble(tid.clone(), name, avatar, prev, ttl);
                    cx.notify();
                    if s.peek_timer_running {
                        None
                    } else {
                        s.peek_timer_running = true;
                        Some((s.session_gen, ttl))
                    }
                });
                if let Some((sess_gen, ttl_ms)) = start_timer {
                    let store_exp = store.clone();
                    cx.spawn(async move |cx: &mut AsyncApp| {
                        let wait = Duration::from_millis(ttl_ms.clamp(1500, 15000) as u64 + 60);
                        cx.background_executor().timer(wait).await;
                        loop {
                            let next_wait = cx.update(|cx| {
                                store_exp.update(cx, |s, cx| {
                                    if !s.logged_in
                                        || s.session_gen != sess_gen
                                        || s.collapsed_peek_bubbles.is_empty()
                                    {
                                        s.peek_timer_running = false;
                                        return None;
                                    }
                                    if s.peek_hover_paused {
                                        return Some(Duration::from_millis(500));
                                    }
                                    let now = Instant::now();
                                    let exiting_items = s.mark_due_peek_bubbles_exiting(now);
                                    if !exiting_items.is_empty() {
                                        cx.notify();
                                        cx.spawn(async move |weak, cx| {
                                            cx.background_executor()
                                                .timer(Duration::from_millis(305))
                                                .await;
                                            let _ = weak.update(cx, |s, cx| {
                                                let mut removed = false;
                                                for (tid, exp_gen) in &exiting_items {
                                                    if s.dismiss_exiting_peek_bubble(
                                                        tid, *exp_gen, true,
                                                    ) {
                                                        removed = true;
                                                    }
                                                }
                                                if removed {
                                                    cx.notify();
                                                }
                                            });
                                        })
                                        .detach();
                                    }
                                    let next = s
                                        .collapsed_peek_bubbles
                                        .iter()
                                        .filter(|b| !b.exiting)
                                        .map(|b| b.expires_at.saturating_duration_since(now))
                                        .min()
                                        .map(|d| d.max(Duration::from_millis(120)));
                                    if next.is_none() {
                                        if s.collapsed_peek_bubbles.is_empty() {
                                            s.peek_timer_running = false;
                                            None
                                        } else {
                                            // Còn bubble đang chạy 305ms Join -> chờ ngắn rồi kết thúc gọn
                                            Some(Duration::from_millis(340))
                                        }
                                    } else {
                                        next
                                    }
                                })
                            });
                            match next_wait {
                                Some(d) => cx.background_executor().timer(d).await,
                                None => break,
                            }
                        }
                    })
                    .detach();
                }
            }

            // Khi có tin nhắn hệ thống/sự kiện nhóm (vd đổi tên nhóm, đổi ảnh nhóm, bật/tắt khoá gửi tin nhắn),
            // tự động đồng bộ lại `group_info` ở nền cho cả nhóm đang mở lẫn nhóm ở sidebar để cập nhật tức thì.
            // Bỏ qua `m.kind == "group.event"` vì `dispatch_group_event` đã phát `"group-changed"` kèm ngay sau.
            if is_sys_msg && !is_local_group_event_msg {
                let (sess_gen, is_group) = {
                    let s = store.read(cx);
                    let th_group = s
                        .threads
                        .iter()
                        .find(|t| t.id == tid)
                        .map(|t| t.group)
                        .unwrap_or(false);
                    let msg_is_group = payload
                        .get("is_group")
                        .or_else(|| payload.get("group"))
                        .and_then(|x| x.as_bool())
                        .unwrap_or(false);
                    (s.session_gen, th_group || msg_is_group)
                };
                if is_group && should_refresh_group_info_on_sys_msg(&tid) {
                    let store_g = store.clone();
                    let gtid = tid.clone();
                    cx.spawn(async move |cx: &mut AsyncApp| {
                        let gtid_bg = gtid.clone();
                        let Ok(mut g) =
                            spawn_bg(async move { api::group_info(&gtid_bg).await }).await
                        else {
                            return;
                        };
                        let has_data =
                            !g.id.is_empty() || !g.members.is_empty() || g.total > 0 || !g.name.is_empty();
                        if !has_data {
                            return;
                        }
                        store_g.update(cx, |s, cx| {
                            if !s.logged_in || s.session_gen != sess_gen {
                                return;
                            }
                            let mut changed = false;
                            if let Some(th) = s.threads.iter_mut().find(|t| t.id == gtid) {
                                if !g.name.trim().is_empty() && th.name != g.name {
                                    th.name = g.name.clone();
                                    changed = true;
                                }
                                if !g.avatar.trim().is_empty() && th.avatar != g.avatar {
                                    th.avatar = g.avatar.clone();
                                    changed = true;
                                }
                                if g.total > 0 && th.member != g.total {
                                    th.member = g.total;
                                    changed = true;
                                }
                            }
                            if g.members.is_empty() {
                                if let Some(prev) = s.group_info_cache.get(&gtid) {
                                    if !prev.members.is_empty() {
                                        g.members = prev.members.clone();
                                    }
                                }
                            }
                            s.cache_group_info(gtid.clone(), g.clone());
                            if s.active.as_deref() == Some(gtid.as_str()) {
                                s.set_group_info(g);
                                changed = true;
                            }
                            if changed {
                                cx.notify();
                            }
                        });
                    })
                    .detach();
                }
            }
        }
        "clear_unread" => {
            store.update(cx, |s, cx| {
                let mut changed = s.unread_mentions.remove(&tid);
                for th in s.threads.iter_mut() {
                    if th.id == tid && th.unread > 0 {
                        th.unread = 0;
                        changed = true;
                    }
                }
                if changed {
                    let total = s.unread_total();
                    crate::system::tray::set_unread(total);
                    cx.notify();
                }
            });
        }
        "delivered" | "seen" => {
            // Luôn xoá RAM cache tin nhắn của thread để khi người dùng mở lại hội thoại đó
            // trạng thái 1 tick / 2 tick Đã xem đọc từ SQLite không bị lệch do cache cũ.
            api::invalidate_thread_msg_cache(&tid);
            if !active {
                return;
            }
            let ts = payload.get("ts").and_then(|x| x.as_i64()).unwrap_or(0);
            let msg_id_wm = payload.get("msg_id").and_then(|x| x.as_i64()).unwrap_or(0);
            let cli_id_wm = payload
                .get("cli_id")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            if ts <= 0 && msg_id_wm <= 0 && cli_id_wm.is_empty() {
                return;
            }
            let is_seen = kind == "seen";
            store.update(cx, |s, cx| {
                let mut changed = false;
                for m in s.messages.iter_mut() {
                    if !m.mine {
                        continue;
                    }
                    let by_id = msg_id_wm > 0
                        && m.id
                            .trim()
                            .parse::<i64>()
                            .is_ok_and(|id| id > 0 && id <= msg_id_wm);
                    let by_cli = !cli_id_wm.is_empty() && m.cli_id == cli_id_wm;
                    let by_ts = ts > 0 && m.ts <= ts;
                    if (by_id || by_cli || by_ts) && (!m.delivered || (is_seen && !m.seen)) {
                        m.delivered = true;
                        if is_seen {
                            m.seen = true;
                        }
                        changed = true;
                    }
                }
                if let Some(det) = s.msg_detail.as_mut() {
                    det.entries = api::get_msg_status_cached(&tid);
                    changed = true;
                }
                if changed {
                    s.bump_messages_rev();
                    cx.notify();
                }
            });
        }
        "reaction" => {
            let Some(ev) = reaction::ReactionEvent::from_value(&payload) else {
                return;
            };
            // Luôn làm mới cache RAM của thread để khi chuyển qua lại hội thoại luôn đọc số reaction mới nhất từ SQLite.
            api::invalidate_thread_msg_cache(&tid);

            let me_uid = {
                let s = store.read(cx);
                if !s.my_uid.trim().is_empty() {
                    s.my_uid.clone()
                } else {
                    s.me.uid.clone()
                }
            };
            if !active {
                // Chỉ hiển thị cảm xúc ở danh sách hội thoại khi NGƯỜI KHÁC thả cảm xúc vào TIN NHẮN CỦA MÌNH
                // (không hiện khi chính mình thả hoặc người khác thả cho tin của người thứ ba).
                let target_mine = payload
                    .get("target_mine")
                    .and_then(|x| x.as_bool())
                    .unwrap_or(false);
                let is_historical = payload
                    .get("historical")
                    .and_then(|x| x.as_bool())
                    .unwrap_or(false);
                // Chỉ hiện dòng thả cảm xúc mới trên thẻ hội thoại với push realtime (cmd=612),
                // tuyệt đối KHÔNG hồi sinh thả tim lịch sử từ queue 610/611 và KHÔNG giả mạo `last_ts = now_ms()`.
                if !is_historical
                    && !ev.removed
                    && !ev.icon.is_empty()
                    && target_mine
                    && !me_uid.is_empty()
                    && ev.uid != me_uid
                {
                    let who_raw = payload
                        .get("sender_name")
                        .and_then(|x| x.as_str())
                        .unwrap_or("")
                        .trim()
                        .to_string();
                    store.update(cx, |s, cx| {
                        let lang = s.lang();
                        if let Some(t) = s.threads.iter_mut().find(|x| x.id == tid) {
                            let who = if !who_raw.is_empty() {
                                who_raw
                            } else if !t.name.is_empty() {
                                t.name.clone()
                            } else {
                                i18n::t(lang, "Ai đó", "Someone").to_string()
                            };
                            t.last_reaction = Some((ev.icon.to_string(), who));
                            cx.notify();
                        }
                    });
                }
                return;
            }
            let cli = payload
                .get("cli_msg_id")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string();

            let (is_own_echo, hit) = store.update(cx, |s, cx| {
                let is_own_echo = if !me_uid.is_empty() && ev.uid == me_uid {
                    let now = now_ms();
                    let norm_ev = reaction::norm_icon(ev.icon);
                    s.pending_own_reacts.retain(|(_, _, ts)| now - *ts < 10_000);
                    let found = s.pending_own_reacts.iter().position(|(id, ic, _)| {
                        (id == ev.msg_id || (!cli.is_empty() && id == &cli))
                            && (if ev.removed {
                                ic.is_empty()
                            } else {
                                ic == norm_ev
                            })
                    });
                    if let Some(pos) = found {
                        s.pending_own_reacts.remove(pos);
                        true
                    } else {
                        false
                    }
                } else {
                    false
                };
                if is_own_echo {
                    s.bump_messages_rev();
                    api::update_thread_msg_cache(&tid, &s.messages);
                    cx.notify();
                    return (true, true);
                }
                let active_id = s.active.clone();
                let mut hit =
                    reaction::apply_reaction_active(active_id.as_deref(), &mut s.messages, &ev);
                if !hit && !cli.is_empty() && cli != ev.msg_id {
                    let ev_cli = reaction::ReactionEvent {
                        msg_id: cli.as_str(),
                        ..ev
                    };
                    hit = reaction::apply_reaction_active(
                        active_id.as_deref(),
                        &mut s.messages,
                        &ev_cli,
                    );
                }
                if hit {
                    s.bump_messages_rev();
                    api::update_thread_msg_cache(&tid, &s.messages);
                    cx.notify();
                }
                (false, hit)
            });

            if is_own_echo {
                return;
            }
            if !ev.removed && !ev.icon.is_empty() {
                chat_actions::trigger_reaction_burst(
                    store.clone(),
                    ev.msg_id.to_string(),
                    cli,
                    ev.icon.to_string(),
                    cx,
                );
            }
            if !hit {
                chat_actions::reload_chat(store.clone(), tid, cx);
            }
        }
        "delete" => {
            api::invalidate_thread_msg_cache(&tid);
            let ids: Vec<String> = payload
                .get("ids")
                .and_then(|x| x.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|x| match x {
                            Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_string()),
                            Value::Number(n) => Some(n.to_string()),
                            _ => None,
                        })
                        .collect()
                })
                .unwrap_or_default();
            if ids.is_empty() {
                return;
            }
            if active {
                let gone: HashSet<String> = ids.into_iter().collect();
                let tid_sync = tid.clone();
                store.update(cx, |s, cx| {
                    let before = s.messages.len();
                    s.messages
                        .retain(|m| !(gone.contains(&m.id) || gone.contains(&m.cli_id)));
                    if s.messages.len() != before {
                        // Vô hiệu các chỉ số `usize` phụ thuộc vị trí trong `s.messages` để tránh thao tác nhầm tin liền kề.
                        s.selected_msgs.clear();
                        s.forward_for = None;
                        s.hovered_msg_idx = None;
                        s.msg_menu = None;
                        s.react_for = None;
                        s.bump_messages_rev();
                        if !s.has_newer {
                            let tail_start = s
                                .messages
                                .len()
                                .saturating_sub(api::THREAD_MSG_CACHE_MAX_LEN);
                            api::update_thread_msg_cache(&tid_sync, &s.messages[tail_start..]);
                            if let Some(prev) = s
                                .messages
                                .iter()
                                .rev()
                                .find(|m| !m.hidden && m.kind != "chat.delete")
                                .cloned()
                            {
                                let preview = api::preview_text(&prev);
                                sync_thread_preview_in_store(s, &tid_sync, &preview, prev.ts);
                            }
                        }
                        cx.notify();
                    }
                });
            }
            chat_actions::load_threads(store.clone(), cx);
        }
        "cloud_sync" => {
            let sess_gen = store.read(cx).session_gen;
            let store_c = store.clone();
            let tid2 = tid.clone();
            cx.spawn(async move |cx: &mut AsyncApp| {
                api::invalidate_thread_msg_cache(&tid2);
                let is_active = cx.update(|cx| {
                    let s = store_c.read(cx);
                    s.logged_in && s.session_gen == sess_gen && s.active.as_deref() == Some(tid2.as_str())
                });
                if is_active {
                    load_chat_async(store_c.clone(), tid2, cx).await;
                }
                let still_valid =
                    store_c.read_with(cx, |s, _| s.logged_in && s.session_gen == sess_gen);
                if still_valid {
                    load_threads_async(store_c, cx).await;
                }
            })
            .detach();
        }
        "recall" => {
            let ids: Vec<String> = payload
                .get("ids")
                .and_then(|x| x.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|x| x.as_str().map(ToString::to_string))
                        .collect()
                })
                .unwrap_or_default();
            if ids.is_empty() {
                return;
            }
            let gone: HashSet<String> = ids.into_iter().collect();
            if active {
                let changed = store.update(cx, |s, cx| {
                    let lang = s.lang();
                    let recalled_label =
                        i18n::t(lang, "Tin nhắn đã được thu hồi", "Message recalled").to_string();
                    let mut changed = false;
                    for m in s.messages.iter_mut() {
                        if gone.contains(&m.id) || gone.contains(&m.cli_id) {
                            if m.kind != "chat.undo" {
                                let orig_text = if !m.text.trim().is_empty() {
                                    m.text.clone()
                                } else if let Some(att) = &m.attachment {
                                    format!("[{}] {}", att.kind, att.title)
                                } else if m.sticker.is_some() {
                                    "[Sticker]".to_string()
                                } else {
                                    String::new()
                                };
                                m.raw = serde_json::json!({
                                    "recalled": true,
                                    "orig_type": m.kind,
                                    "orig_text": orig_text,
                                    "orig_content": m.raw,
                                })
                                .to_string();
                            }
                            m.kind = "chat.undo".to_string();
                            m.text = recalled_label.clone();
                            m.attachment = None;
                            m.quote = None;
                            m.sticker = None;
                            m.rich = None;
                            m.rtf = None;
                            m.reactions.clear();
                            changed = true;
                        }
                    }
                    if changed {
                        if let Some((preview, ts)) =
                            s.messages.last().map(|l| (api::preview_text(l), l.ts))
                        {
                            sync_thread_preview_in_store(s, &tid, &preview, ts);
                        }
                        cx.notify();
                    }
                    changed
                });
                if !changed {
                    chat_actions::reload_chat(store.clone(), tid, cx);
                }
            } else if payload
                .get("is_latest")
                .and_then(|x| x.as_bool())
                .unwrap_or(false)
            {
                store.update(cx, |s, cx| {
                    let lang = s.lang();
                    if let Some(t) = s.threads.iter_mut().find(|x| x.id == tid) {
                        if t.last == "[Tin nhắn]" || !t.last.is_empty() {
                            t.last = i18n::t(lang, "Tin nhắn đã được thu hồi", "Message recalled")
                                .to_string();
                            cx.notify();
                        }
                    }
                });
            }
        }
        "pin" => {
            let sess_gen = store.read(cx).session_gen;
            let store_p = store.clone();
            let tid2 = tid.clone();
            cx.spawn(async move |cx: &mut AsyncApp| {
                let tid_bg = tid2.clone();
                let pins = spawn_bg(async move { api::pinned(&tid_bg).await })
                    .await
                    .unwrap_or_default();
                store_p.update(cx, |s, cx| {
                    if s.logged_in
                        && s.session_gen == sess_gen
                        && s.active.as_deref() == Some(tid2.as_str())
                    {
                        s.pinned = pins;
                        s.pinned_hidden = false;
                        cx.notify();
                    }
                });
            })
            .detach();
        }
        "typing" => {
            if active {
                let until = now_ms() as u64 + 9000;
                store.update(cx, |s, cx| {
                    s.typing_until = until;
                    cx.notify();
                });
                let store_t = store.clone();
                cx.spawn(async move |cx: &mut AsyncApp| {
                    cx.background_executor()
                        .timer(Duration::from_millis(9200))
                        .await;
                    store_t.update(cx, |s, cx| {
                        if s.typing_until > 0 && s.typing_until <= now_ms() as u64 {
                            s.typing_until = 0;
                            cx.notify();
                        }
                    });
                })
                .detach();
            }
        }
        "typing_stop" => {
            if active && store.read(cx).typing_until > 0 {
                store.update(cx, |s, cx| {
                    s.typing_until = 0;
                    cx.notify();
                });
            }
        }
        "presence" => {
            let last_online = payload
                .get("last_online")
                .and_then(|x| x.as_i64())
                .unwrap_or(0);
            let p_opt = if last_online > 0 {
                api::format_last_online(last_online)
            } else {
                None
            };
            api::note_friend_presence(&tid, p_opt.clone());
            let p = p_opt.unwrap_or_default();
            store.update(cx, |s, cx| {
                if let Some(t) = s
                    .threads
                    .iter_mut()
                    .find(|t| t.id == tid && !t.group && !t.oa)
                {
                    if t.presence != p {
                        t.presence = p;
                        cx.notify();
                    }
                }
            });
        }
        "poll" | "poll_update" => {
            store.update(cx, |s, cx| {
                if let Some(info) = api::parse_poll_value(&payload) {
                    if info.poll_id > 0 {
                        s.cache_poll_info(info.poll_id, info);
                    }
                }
                s.poll_rev = s.poll_rev.wrapping_add(1);
                cx.notify();
            });
        }
        _ => {}
    }
}

pub fn update_thread_from_message(
    store: &Entity<AppStore>,
    tid: &str,
    m: &api::Message,
    active: bool,
    cx: &mut App,
) -> bool {
    let (found, is_latest) = store.update(cx, |s, cx| {
        let mut found = false;
        let mut is_latest = false;
        let mut is_group_thread = false;
        let my_uid = if !s.me.uid.is_empty() {
            s.me.uid.clone()
        } else {
            s.my_uid.clone()
        };
        let my_name = if !s.me.name.trim().is_empty() {
            s.me.name.trim().to_string()
        } else {
            s.account.trim().to_string()
        };
        for t in s.threads.iter_mut() {
            if t.id == tid {
                found = true;
                is_group_thread = t.group;
                if m.mine {
                    t.has_my_msg = true;
                }
                is_latest = m.ts >= t.last_ts;
                if is_latest {
                    t.last_ts = m.ts;
                    t.last = api::preview_text(m);
                    t.last_mine = m.mine;
                    t.last_sender = if m.mine {
                        String::new()
                    } else {
                        m.sender.clone()
                    };
                    // Có tin nhắn mới hơn -> xoá dòng thả tim cũ để tim đã qua không bị hiện lại.
                    t.last_reaction = None;
                }
                if !m.mine && !t.group && !t.oa && !t.cloud && (now_ms() - m.ts).abs() < 120_000 {
                    t.presence = "online".to_string();
                    api::note_friend_presence(tid, Some("online".to_string()));
                }
                if active || (m.mine && is_latest) {
                    t.unread = 0;
                    t.last_reaction = None;
                } else if !m.mine {
                    t.unread += 1;
                }
            }
        }
        if active || (m.mine && is_latest) {
            s.unread_mentions.remove(tid);
        } else if !m.mine
            && crate::app::store::message_mentions_me(m, &my_uid, &my_name, is_group_thread)
        {
            s.unread_mentions.insert(tid.to_string());
        }
        if found {
            api::sort_threads(&mut s.threads);
            s.sync_unread_badge();
            cx.notify();
        }
        (found, is_latest)
    });
    if !found {
        chat_actions::load_threads(store.clone(), cx);
    }
    found && is_latest
}

// ---------------------------------------------------------------------------
// Sự kiện từ hệ điều hành / khay hệ thống / thông báo / cửa sổ cuộc gọi (`system-event`)
// ---------------------------------------------------------------------------

pub fn handle_system_event(store: &Entity<AppStore>, payload: Value, cx: &mut App) {
    let action = payload.get("action").and_then(|x| x.as_str()).unwrap_or("");
    if store.read(cx).app_lock.locked() && action != "quit" {
        store.update(cx, |_, cx| cx.emit(AppEvent::FocusMainWindow));
        return;
    }
    if system::startup_grace_active() && matches!(action, "open-settings" | "open-sync") {
        return;
    }

    match action {
        "tray-unavailable" => {
            store.update(cx, |_, cx| cx.emit(AppEvent::TrayUnavailable));
        }
        "show-main" | "focus-main-window" => {
            store.update(cx, |_, cx| {
                cx.emit(AppEvent::FocusMainWindow);
            });
        }
        "quit" => {
            system::mark_quitting();
            store.update(cx, |_, cx| {
                cx.emit(AppEvent::QuitApp);
            });
        }
        "open-thread" => {
            let tid = payload
                .get("thread_id")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string();
            if tid.is_empty() {
                return;
            }
            store.update(cx, |s, cx| {
                s.close_overlay_modals();
                s.rail_tab = 0;
                cx.emit(AppEvent::FocusMainWindow);
                cx.notify();
            });
            select_thread(store.clone(), tid, cx);
        }
        "open-messages" => {
            let pick = store.update(cx, |s, cx| {
                s.close_overlay_modals();
                s.rail_tab = 0;
                let pick = s
                    .threads
                    .iter()
                    .find(|t| !t.hidden && t.unread > 0)
                    .or_else(|| s.threads.iter().find(|t| !t.hidden))
                    .map(|t| t.id.clone());
                cx.emit(AppEvent::FocusMainWindow);
                cx.notify();
                pick
            });
            if let Some(tid) = pick {
                select_thread(store.clone(), tid, cx);
            }
        }
        "open-settings" => {
            store.update(cx, |s, cx| {
                s.settings_open = true;
                cx.emit(AppEvent::FocusMainWindow);
                cx.notify();
            });
        }
        "open-sync" => {
            store.update(cx, |s, cx| {
                s.sync_open = true;
                cx.emit(AppEvent::FocusMainWindow);
                cx.notify();
            });
            sync_check_now(store.clone(), cx);
        }
        // --- Điều khiển cuộc gọi 1-1 ---
        "call-accept" => sys_call_accept(store.clone(), false, cx),
        "call-accept-no-cam" => sys_call_accept(store.clone(), true, cx),
        "call-decline" => sys_call_decline(store.clone(), cx),
        "call-decline-reply" => {
            let msg = payload
                .get("message")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string();
            sys_call_decline_with_reply(store.clone(), msg, cx);
        }
        "call-toggle-mute" => sys_call_toggle_mute(store.clone(), cx),
        "call-toggle-speaker" => sys_call_toggle_speaker(store.clone(), cx),
        "call-toggle-camera" => sys_call_toggle_camera(store.clone(), cx),
        "call-hangup" => sys_call_hangup(store.clone(), cx),
        "call-set-audio-device" => {
            let inp = payload
                .get("input")
                .and_then(|x| x.as_str())
                .map(str::to_string);
            let out = payload
                .get("output")
                .and_then(|x| x.as_str())
                .map(str::to_string);
            sys_call_set_audio_device(store.clone(), inp, out, cx);
        }
        "call-set-video-device" => {
            let path = payload
                .get("path")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string();
            api::set_video_device(&path);
        }
        // --- Điều khiển cuộc gọi nhóm ---
        "group-call-accept" => sys_group_accept(store.clone(), cx),
        "group-call-decline" => sys_group_decline(store.clone(), cx),
        "group-toggle-mute" => sys_group_toggle_mute(store.clone(), cx),
        "group-toggle-speaker" => sys_group_toggle_speaker(store.clone(), cx),
        "group-toggle-camera" => sys_group_toggle_camera(store.clone(), cx),
        "group-toggle-screen-share" => sys_group_toggle_screen_share(store.clone(), cx),
        "group-call-hangup" => sys_group_hangup(store.clone(), cx),
        "group-set-audio-device" => {
            let inp = payload
                .get("input")
                .and_then(|x| x.as_str())
                .map(str::to_string);
            let out = payload
                .get("output")
                .and_then(|x| x.as_str())
                .map(str::to_string);
            sys_group_set_audio_device(store.clone(), inp, out, cx);
        }
        "group-set-video-device" => {
            let path = payload
                .get("path")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string();
            spawn_bg(async move {
                let _ = api::group_set_video_device(path).await;
            });
        }
        "group-call-start" => {
            let ids: Vec<String> = payload
                .get("user_ids")
                .and_then(|x| x.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();
            sys_start_group_call(store.clone(), Some(ids), cx);
        }
        "group-invite-members-open" => {
            load_info_now(store.clone(), cx);
            store.update(cx, |s, cx| {
                s.group_call_invite_open = true;
                cx.emit(AppEvent::FocusMainWindow);
                cx.notify();
            });
        }
        "group-invite-members" => {
            let ids: Vec<String> = payload
                .get("user_ids")
                .and_then(|x| x.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();
            sys_group_invite_members(store.clone(), ids, cx);
        }
        _ => {}
    }
}

// ---------------------------------------------------------------------------
// Bộ xử lý cuộc gọi nội bộ cho `system-event` (độc lập, tránh vòng phụ thuộc)
// ---------------------------------------------------------------------------

fn sys_call_accept(store: Entity<AppStore>, cam_start_off: bool, cx: &mut App) {
    system::sound::stop_ringtone_loop();
    system::notification::close_incoming_call_notification();
    let call_id = store.update(cx, |s, cx| {
        let c = s.call_state.as_mut()?;
        c.state = "connecting".into();
        if cam_start_off {
            c.cam_on = false;
        } else {
            c.cam_on = c.video;
        }
        let id = c.call_id.to_string();
        s.emit_incoming_call_window(cx);
        s.emit_active_call_window(cx);
        cx.notify();
        Some(id)
    });
    let Some(id) = call_id else { return };
    cx.spawn(async move |cx: &mut AsyncApp| {
        let res = spawn_bg(async move { api::call_accept_with_options(&id, cam_start_off).await })
            .await
            .unwrap_or_else(|e| Err(e.to_string()));
        if let Err(e) = res {
            store.update(cx, |s, cx| s.show_toast(e, true, cx));
        }
    })
    .detach();
}

fn sys_call_decline(store: Entity<AppStore>, cx: &mut App) {
    system::sound::stop_ringtone_loop();
    system::notification::close_incoming_call_notification();
    let call_id = store.update(cx, |s, cx| {
        let c = s.call_state.as_mut()?;
        let id = c.call_id.to_string();
        c.state = "ended".into();
        s.emit_incoming_call_window(cx);
        s.emit_active_call_window(cx);
        cx.notify();
        Some(id)
    });
    let Some(id) = call_id else { return };
    cx.spawn(async move |cx: &mut AsyncApp| {
        let _ = spawn_bg(async move { api::call_decline(&id).await }).await;
        cx.background_executor()
            .timer(Duration::from_millis(600))
            .await;
        store.update(cx, |s, cx| {
            s.call_state = None;
            s.emit_incoming_call_window(cx);
            s.emit_active_call_window(cx);
            cx.notify();
        });
    })
    .detach();
}

fn sys_call_decline_with_reply(store: Entity<AppStore>, message: String, cx: &mut App) {
    system::sound::stop_ringtone_loop();
    system::notification::close_incoming_call_notification();
    let info = store.update(cx, |s, cx| {
        let c = s.call_state.as_mut()?;
        let id = c.call_id.to_string();
        let peer_uid = c.peer_uid.clone();
        c.state = "ended".into();
        s.emit_incoming_call_window(cx);
        s.emit_active_call_window(cx);
        cx.notify();
        Some((id, peer_uid))
    });
    let Some((id, peer_uid)) = info else { return };
    let trimmed = message.trim().to_string();
    cx.spawn(async move |cx: &mut AsyncApp| {
        let _ = spawn_bg(async move { api::call_decline(&id).await }).await;
        if !trimmed.is_empty() && !peer_uid.is_empty() {
            let p_bg = peer_uid.clone();
            let t_bg = trimmed.clone();
            let res = spawn_bg(async move { api::send_text(&p_bg, &t_bg).await })
                .await
                .unwrap_or_else(|e| Err(e.to_string()));
            store.update(cx, |s, cx| match res {
                Ok((cli, mid)) => {
                    let ts = now_ms();
                    sync_thread_preview_in_store(s, &peer_uid, &trimmed, ts);
                    if s.active.as_deref() == Some(peer_uid.as_str()) {
                        if s.has_newer {
                            s.has_newer = false;
                            if let Some(mut local) = api::history_cached_only(&peer_uid) {
                                dedupe_messages(&mut local);
                                s.has_older = local.len() >= crate::app::chat_actions::INITIAL_CHAT_LIMIT;
                                s.messages = local;
                            }
                        }
                        let new_id = if mid.is_empty() { cli.clone() } else { mid };
                        let dup = s.messages.iter().any(|m| {
                            (!new_id.is_empty() && m.id == new_id)
                                || (!cli.is_empty() && m.cli_id == cli)
                        });
                        if !dup {
                            s.messages.push(api::Message {
                                id: new_id,
                                cli_id: cli,
                                text: trimmed.clone(),
                                ts,
                                mine: true,
                                kind: "webchat".into(),
                                ..Default::default()
                            });
                        }
                        s.scroll_seq = s.scroll_seq.saturating_add(1);
                        cx.emit(AppEvent::ScrollChatBottom);
                    }
                    let msg = i18n::t(
                        s.lang(),
                        "Đã từ chối và gửi lời nhắn nhanh",
                        "Declined and sent quick reply",
                    );
                    s.show_toast(msg, false, cx);
                }
                Err(e) => {
                    let prefix = i18n::t(
                        s.lang(),
                        "Đã từ chối nhưng gửi tin lỗi",
                        "Declined, but failed to send reply",
                    );
                    s.show_toast(format!("{prefix}: {e}"), true, cx);
                }
            });
        }
        cx.background_executor()
            .timer(Duration::from_millis(600))
            .await;
        store.update(cx, |s, cx| {
            s.call_state = None;
            s.emit_incoming_call_window(cx);
            s.emit_active_call_window(cx);
            cx.notify();
        });
    })
    .detach();
}

fn sys_call_hangup(store: Entity<AppStore>, cx: &mut App) {
    system::sound::stop_ringtone_loop();
    system::notification::close_incoming_call_notification();
    let call_id = store.update(cx, |s, cx| {
        let c = s.call_state.as_mut()?;
        let id = c.call_id.to_string();
        c.state = "ended".into();
        c.minimized = false;
        s.emit_incoming_call_window(cx);
        s.emit_active_call_window(cx);
        cx.notify();
        Some(id)
    });
    let Some(id) = call_id else { return };
    cx.spawn(async move |cx: &mut AsyncApp| {
        let _ = spawn_bg(async move { api::call_hangup(&id).await }).await;
        cx.background_executor()
            .timer(Duration::from_millis(800))
            .await;
        store.update(cx, |s, cx| {
            s.call_state = None;
            s.emit_incoming_call_window(cx);
            s.emit_active_call_window(cx);
            cx.notify();
        });
    })
    .detach();
}

fn sys_call_toggle_mute(store: Entity<AppStore>, cx: &mut App) {
    let info = store.update(cx, |s, cx| {
        let c = s.call_state.as_mut()?;
        c.muted = !c.muted;
        let muted = c.muted;
        let id = c.call_id.to_string();
        s.emit_active_call_window(cx);
        cx.notify();
        Some((id, muted))
    });
    if let Some((id, muted)) = info {
        spawn_bg(async move {
            let _ = api::call_mute(&id, muted).await;
        });
    }
}

fn sys_call_toggle_speaker(store: Entity<AppStore>, cx: &mut App) {
    let off = store.update(cx, |s, cx| {
        let c = s.call_state.as_mut()?;
        c.speaker_off = !c.speaker_off;
        let off = c.speaker_off;
        s.emit_active_call_window(cx);
        cx.notify();
        Some(off)
    });
    if let Some(off) = off {
        spawn_bg(async move {
            let _ = api::call_speaker_off(off).await;
        });
    }
}

fn sys_call_toggle_camera(store: Entity<AppStore>, cx: &mut App) {
    let on = store.update(cx, |s, cx| {
        let c = s.call_state.as_mut()?;
        c.cam_on = !c.cam_on;
        let on = c.cam_on;
        if on {
            c.video = true;
        }
        s.emit_active_call_window(cx);
        cx.notify();
        Some(on)
    });
    if let Some(on) = on {
        spawn_bg(async move {
            let _ = api::call_camera(on).await;
        });
    }
}

fn sys_call_set_audio_device(
    store: Entity<AppStore>,
    input: Option<String>,
    output: Option<String>,
    cx: &mut App,
) {
    cx.spawn(async move |cx: &mut AsyncApp| {
        let res = spawn_bg(async move { api::call_set_audio_device(input, output).await })
            .await
            .unwrap_or_else(|e| Err(e.to_string()));
        store.update(cx, |s, cx| match res {
            Ok(_) => {
                let msg = i18n::t(s.lang(), "Đã đổi thiết bị âm thanh", "Changed audio device");
                s.show_toast(msg, false, cx);
            }
            Err(e) => s.show_toast(e, true, cx),
        });
    })
    .detach();
}

fn sys_group_accept(store: Entity<AppStore>, cx: &mut App) {
    system::sound::stop_ringtone_loop();
    system::notification::close_incoming_call_notification();
    let call_id = store.update(cx, |s, cx| {
        let g = s.group_call.as_mut()?;
        g.state = "connecting".into();
        let id = g.call_id.clone();
        s.emit_incoming_call_window(cx);
        s.emit_active_call_window(cx);
        cx.notify();
        Some(id)
    });
    let Some(id) = call_id else { return };
    cx.spawn(async move |cx: &mut AsyncApp| {
        let res = spawn_bg(async move { api::group_accept(&id).await })
            .await
            .unwrap_or_else(|e| Err(e.to_string()));
        if let Err(e) = res {
            store.update(cx, |s, cx| s.show_toast(e, true, cx));
        }
    })
    .detach();
}

fn sys_group_decline(store: Entity<AppStore>, cx: &mut App) {
    system::sound::stop_ringtone_loop();
    system::notification::close_incoming_call_notification();
    let call_id = store.update(cx, |s, cx| {
        let g = s.group_call.take()?;
        s.emit_incoming_call_window(cx);
        s.emit_active_call_window(cx);
        cx.notify();
        Some(g.call_id)
    });
    if let Some(id) = call_id {
        spawn_bg(async move {
            let _ = api::group_decline(&id).await;
        });
    }
}

fn sys_group_hangup(store: Entity<AppStore>, cx: &mut App) {
    system::sound::stop_ringtone_loop();
    system::notification::close_incoming_call_notification();
    store.update(cx, |s, cx| {
        s.group_call = None;
        s.emit_incoming_call_window(cx);
        s.emit_active_call_window(cx);
        cx.notify();
    });
    spawn_bg(async move {
        let _ = api::group_hangup().await;
    });
}

fn sys_group_toggle_mute(store: Entity<AppStore>, cx: &mut App) {
    let muted = store.update(cx, |s, cx| {
        let g = s.group_call.as_mut()?;
        g.muted = !g.muted;
        let m = g.muted;
        s.emit_active_call_window(cx);
        cx.notify();
        Some(m)
    });
    if let Some(muted) = muted {
        spawn_bg(async move {
            let _ = api::group_mute(muted).await;
        });
    }
}

fn sys_group_toggle_speaker(store: Entity<AppStore>, cx: &mut App) {
    let off = store.update(cx, |s, cx| {
        let g = s.group_call.as_mut()?;
        g.speaker_off = !g.speaker_off;
        let off = g.speaker_off;
        s.emit_active_call_window(cx);
        cx.notify();
        Some(off)
    });
    if let Some(off) = off {
        spawn_bg(async move {
            let _ = api::group_speaker_off(off).await;
        });
    }
}

fn sys_group_toggle_camera(store: Entity<AppStore>, cx: &mut App) {
    let on = store.update(cx, |s, cx| {
        let g = s.group_call.as_mut()?;
        g.cam_on = !g.cam_on;
        if g.cam_on {
            g.video = true;
        }
        let on = g.cam_on;
        s.emit_active_call_window(cx);
        cx.notify();
        Some(on)
    });
    if let Some(on) = on {
        spawn_bg(async move {
            let _ = api::group_camera(on).await;
        });
    }
}

fn sys_group_toggle_screen_share(store: Entity<AppStore>, cx: &mut App) {
    let on = store.update(cx, |s, cx| {
        let g = s.group_call.as_mut()?;
        g.sharing_screen = !g.sharing_screen;
        let on = g.sharing_screen;
        s.emit_active_call_window(cx);
        cx.notify();
        Some(on)
    });
    if let Some(on) = on {
        spawn_bg(async move {
            let _ = tokio::task::spawn_blocking(move || {
                if let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    let _ = rt.block_on(api::group_screen_share(on));
                }
            })
            .await;
        });
    }
}

fn sys_group_set_audio_device(
    store: Entity<AppStore>,
    input: Option<String>,
    output: Option<String>,
    cx: &mut App,
) {
    cx.spawn(async move |cx: &mut AsyncApp| {
        let res = spawn_bg(async move { api::group_set_audio_device(input, output).await })
            .await
            .unwrap_or_else(|e| Err(e.to_string()));
        store.update(cx, |s, cx| match res {
            Ok(_) => {
                let msg = i18n::t(s.lang(), "Đã đổi thiết bị âm thanh", "Changed audio device");
                s.show_toast(msg, false, cx);
            }
            Err(e) => s.show_toast(e, true, cx),
        });
    })
    .detach();
}

fn sys_start_group_call(store: Entity<AppStore>, member_ids: Option<Vec<String>>, cx: &mut App) {
    let video = true;
    let prepared = store.update(cx, |s, cx| {
        let tid = s.active.clone()?;
        let thread = s.threads.iter().find(|t| t.id == tid).cloned()?;
        zalo_app::call_video::clear_live_frames_prefix("grp-");
        let my_uid = if !s.me.uid.is_empty() {
            s.me.uid.clone()
        } else {
            s.my_uid.clone()
        };
        let self_name = if !s.me.name.trim().is_empty() {
            s.me.name.clone()
        } else {
            i18n::t(s.lang(), "Tôi", "Me").to_string()
        };
        let mut initial_members = vec![GroupMemberUi {
            id: if my_uid.is_empty() {
                "self".to_string()
            } else {
                my_uid.clone()
            },
            name: self_name,
            avatar: s.me.avatar.clone(),
            muted: false,
            video,
            call_state: 2,
            me: true,
        }];
        if s.group_info.id == tid {
            for m in &s.group_info.members {
                if m.uid.trim().is_empty() || m.uid == my_uid {
                    continue;
                }
                let picked = match member_ids.as_deref() {
                    None => true,
                    Some(ids) => {
                        ids.is_empty()
                            || ids
                                .iter()
                                .any(|i| i == &m.uid || (!m.global.is_empty() && i == &m.global))
                    }
                };
                if picked {
                    initial_members.push(GroupMemberUi {
                        id: m.uid.clone(),
                        name: m.name.clone(),
                        avatar: m.avatar.clone(),
                        muted: true,
                        video: false,
                        call_state: 1,
                        me: false,
                    });
                }
            }
        }
        s.chat_menu = false;
        s.group_call_pick_open = false;
        s.group_call = Some(GroupUi {
            call_id: String::new(),
            conv_id: tid.clone(),
            name: thread.name.clone(),
            avatar: thread.avatar.clone(),
            state: "calling".into(),
            video,
            cam_on: video,
            started_ms: now_ms(),
            count: initial_members.len() as i64,
            members: initial_members,
            ..Default::default()
        });
        s.emit_active_call_window(cx);
        cx.notify();
        Some((tid, thread.name, thread.avatar))
    });

    let Some((tid, name, avatar)) = prepared else {
        return;
    };
    cx.spawn(async move |cx: &mut AsyncApp| {
        let res = spawn_bg(async move {
            api::group_start(&tid, &name, &avatar, video, member_ids.as_deref()).await
        })
        .await
        .unwrap_or_else(|e| Err(e.to_string()));
        if let Err(e) = res {
            store.update(cx, |s, cx| {
                s.group_call = None;
                s.emit_active_call_window(cx);
                s.show_toast(e, true, cx);
            });
        }
    })
    .detach();
}

fn sys_group_invite_members(store: Entity<AppStore>, user_ids: Vec<String>, cx: &mut App) {
    if user_ids.is_empty() {
        return;
    }
    cx.spawn(async move |cx: &mut AsyncApp| {
        let res = spawn_bg(async move { api::group_invite_call(&user_ids).await })
            .await
            .unwrap_or_else(|e| Err(e.to_string()));
        store.update(cx, |s, cx| match res {
            Ok(_) => {
                s.group_call_invite_open = false;
                let msg = i18n::t(
                    s.lang(),
                    "Đã gửi lời mời tham gia cuộc gọi",
                    "Invited members to the call",
                );
                s.show_toast(msg, false, cx);
            }
            Err(e) => s.show_toast(e, true, cx),
        });
    })
    .detach();
}

/// Ưu tiên biệt danh (alias) do người dùng đặt riêng khi hiển thị tiêu đề/người gửi
/// trên thông báo đẩy desktop (cả chat 1-1 lẫn tên người gửi trong nhóm).
fn resolve_notification_sender_name(
    threads: &[api::Thread],
    friends: &[api::FriendItem],
    tid: &str,
    sender_uid: &str,
    raw_sender: &str,
    is_group: bool,
) -> String {
    let target_uid = if is_group {
        sender_uid.trim()
    } else if !tid.trim().is_empty() {
        tid.trim()
    } else {
        sender_uid.trim()
    };

    if !target_uid.is_empty() {
        if let Some(t) = threads.iter().find(|t| !t.group && t.id == target_uid) {
            if !t.alias.trim().is_empty() {
                return t.alias.trim().to_string();
            }
            if !is_group && !t.name.trim().is_empty() && t.name.trim() != target_uid {
                return t.name.trim().to_string();
            }
        }
        if let Some(f) = friends.iter().find(|f| f.uid == target_uid) {
            if !f.name.trim().is_empty() && f.name.trim() != target_uid {
                return f.name.trim().to_string();
            }
        }
    }

    raw_sender.to_string()
}

#[cfg(test)]
mod notification_sender_tests {
    use super::resolve_notification_sender_name;
    use crate::api::{FriendItem, Thread};

    #[test]
    fn notification_sender_prefers_custom_alias_for_dm_and_group() {
        let threads = vec![Thread {
            id: "1001".into(),
            name: "Quân".into(),
            alias: "Quân - Dev".into(),
            ..Default::default()
        }];
        let friends = vec![FriendItem {
            uid: "2002".into(),
            name: "Hùng Sếp".into(),
            zalo_name: "Nguyễn Hùng".into(),
            ..Default::default()
        }];

        // Chat 1-1: ưu tiên biệt danh thay vì tên Zalo gốc `m.sender` ("Quân").
        assert_eq!(
            resolve_notification_sender_name(&threads, &friends, "1001", "1001", "Quân", false),
            "Quân - Dev"
        );
        // Chat nhóm: tên người gửi trong nội dung thông báo cũng ưu tiên biệt danh theo `sender_uid`.
        assert_eq!(
            resolve_notification_sender_name(&threads, &friends, "grp_1", "1001", "Quân", true),
            "Quân - Dev"
        );
        // Nếu chưa có thread 1-1 nhưng có trong danh bạ với biệt danh `FriendItem.name` → dùng biệt danh.
        assert_eq!(
            resolve_notification_sender_name(&threads, &friends, "grp_1", "2002", "Nguyễn Hùng", true),
            "Hùng Sếp"
        );
        // Người lạ chưa có biệt danh → giữ nguyên tên gốc từ payload.
        assert_eq!(
            resolve_notification_sender_name(&threads, &friends, "9999", "9999", "Khách lạ", false),
            "Khách lạ"
        );
    }
}

#[cfg(test)]
mod retime_tests {
    use super::*;

    fn store_with(msgs: Vec<api::Message>) -> AppStore {
        let mut s = AppStore::new();
        s.active = Some("t1".into());
        s.threads.push(api::Thread { id: "t1".into(), last_ts: 5_000, ..Default::default() });
        s.messages = msgs;
        s
    }

    fn msg(id: &str, cli: &str, ts: i64) -> api::Message {
        api::Message { id: id.into(), cli_id: cli.into(), ts, ..Default::default() }
    }

    #[test]
    fn retime_matches_by_server_id_and_resorts() {
        let mut s = store_with(vec![msg("a", "ca", 4_000), msg("b", "cb", 5_000)]);
        assert!(apply_retime(&mut s, "t1", "a", "", 4_900 + 200));
        assert_eq!(s.messages.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), ["b", "a"]);
        assert_eq!(s.messages[1].ts, 5_100);
        // Không đổi giờ thì không báo thay đổi.
        assert!(!apply_retime(&mut s, "t1", "a", "", 5_100));
    }

    #[test]
    fn retime_matches_pending_message_by_cli_msg_id() {
        let mut s = store_with(vec![msg("pending-77", "77", 5_000)]);
        assert!(apply_retime(&mut s, "t1", "srv-1", "77", 4_000));
        assert_eq!(s.messages[0].ts, 4_000);
        // Cập nhật cả giờ cuối của hội thoại khi nó đang trỏ vào tin này.
        assert_eq!(s.threads[0].last_ts, 4_000);
        // Khớp theo `cli_id` khi id đã được đổi sang id máy chủ.
        let mut s = store_with(vec![msg("srv-1", "77", 5_000)]);
        assert!(apply_retime(&mut s, "t1", "", "77", 4_500));
    }

    #[test]
    fn retime_ignores_other_threads_unknown_messages_and_bad_input() {
        let mut s = store_with(vec![msg("a", "ca", 4_000)]);
        assert!(!apply_retime(&mut s, "other", "a", "", 9_000));
        assert!(!apply_retime(&mut s, "t1", "zzz", "nope", 9_000));
        assert!(!apply_retime(&mut s, "t1", "", "", 9_000));
        assert!(!apply_retime(&mut s, "t1", "a", "", 0));
        assert_eq!(s.messages[0].ts, 4_000);
    }

    /// `live.rs` phát `retime` qua kênh `chat-event`, nên nhánh phải nằm trong
    /// `handle_chat_event`; đặt nhầm trong `handle_event` thì sự kiện bị bỏ qua.
    #[test]
    fn retime_arm_lives_in_the_chat_event_handler() {
        let src = include_str!("events.rs");
        let prod = src.split("#[cfg(test)]\nmod retime_tests").next().unwrap();
        let chat = prod.split("pub fn handle_chat_event(").nth(1).unwrap();
        assert!(chat.contains("\"retime\" =>"));
        let event_fn = prod
            .split("pub fn handle_event(")
            .nth(1)
            .unwrap()
            .split("pub(crate) fn apply_retime")
            .next()
            .unwrap();
        assert!(!event_fn.contains("\"retime\""));
        let live = include_str!("../../crates/zalo-app/src/live.rs");
        assert!(live.contains("\"chat-event\"") && live.contains("\"type\": \"retime\""));
    }
}
