//! Toàn bộ hành động nghiệp vụ hội thoại & tin nhắn (GPUI `Entity<AppStore>` + Tokio).
//!
//! Mọi tác vụ I/O / HTTP / SQLite (`api::*`) đều chạy trên Tokio runtime qua
//! `crate::app::spawn_bg`, không bao giờ chặn luồng UI GPUI.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use gpui::{App, AsyncApp, Context, Entity};
use serde_json::{json, Value};

use crate::api;
use crate::app::store::{AppStore, MSG_WINDOW_KEEP, MSG_WINDOW_MAX};
use crate::app::types::{
    AppEvent, ComposerFmt, LightboxItem, LightboxState, MsgDetailState, MsgPreviewModalState,
    PendingAttachment,
};
use crate::app::{
    copy_image_to_clipboard, copy_to_clipboard, is_image_path, open_local, pick_files_native,
    pick_folder_native,
    read_clipboard_media,
    spawn_bg, trim_c_heap_throttled,
};
use crate::{i18n, message_code, reaction, system};

/// Số tin gần nhất nạp tức thì khi mở hội thoại (khớp `api::INITIAL_HISTORY_LIMIT` = 35).
pub const INITIAL_CHAT_LIMIT: usize = api::INITIAL_HISTORY_LIMIT as usize;

/// Mốc thời gian Unix hiện tại (milliseconds).
pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// Hàm thuần: khử trùng tin nhắn, tính độ giàu dữ liệu, tìm vị trí, cloud ID
// ---------------------------------------------------------------------------

pub fn msg_richness(m: &api::Message) -> usize {
    let mut score = 0usize;
    if !m.id.is_empty() && !m.id.starts_with("pending-") {
        score += 100;
    }
    if !m.cli_id.is_empty() {
        score += 40;
    }
    if !m.reactions.is_empty() {
        score += 30 + m.reactions.len();
    }
    if !m.raw.is_empty() {
        score += 25;
    }
    if m.attachment.is_some() || m.sticker.is_some() || m.rich.is_some() || m.rtf.is_some() {
        score += 20;
    }
    if m.quote.is_some() {
        score += 12;
    }
    if !m.mentions.is_empty() {
        score += 15;
    }
    if !m.sender.is_empty() {
        score += 10;
    }
    if m.seen {
        score += 5;
    }
    if m.delivered {
        score += 3;
    }
    if !m.pending {
        score += 2;
    }
    if !m.text.is_empty() {
        score += 1;
    }
    score
}

pub fn merge_duplicate_message(existing: &mut api::Message, incoming: api::Message) {
    let (mut winner, other) = if msg_richness(&incoming) > msg_richness(existing) {
        let old = std::mem::take(existing);
        (incoming, old)
    } else {
        let cur = std::mem::take(existing);
        (cur, incoming)
    };
    if (winner.id.is_empty() || winner.id.starts_with("pending-"))
        && !other.id.is_empty()
        && !other.id.starts_with("pending-")
    {
        winner.id = other.id;
    }
    if winner.cli_id.is_empty() && !other.cli_id.is_empty() {
        winner.cli_id = other.cli_id;
    }
    if winner.mentions.is_empty() && !other.mentions.is_empty() {
        winner.mentions = other.mentions;
    }
    if winner.reactions.is_empty() && !other.reactions.is_empty() {
        winner.reactions = other.reactions;
        winner.reaction_users = other.reaction_users;
    } else if winner.reaction_users.is_empty() && !other.reaction_users.is_empty() {
        winner.reaction_users = other.reaction_users;
    }
    if winner.raw.is_empty() && !other.raw.is_empty() {
        winner.raw = other.raw;
    }
    if winner.attachment.is_none() && other.attachment.is_some() {
        winner.attachment = other.attachment;
    }
    if winner.quote.is_none() && other.quote.is_some() {
        winner.quote = other.quote;
    }
    if winner.sticker.is_none() && other.sticker.is_some() {
        winner.sticker = other.sticker;
    }
    if winner.rich.is_none() && other.rich.is_some() {
        winner.rich = other.rich;
    }
    if winner.rtf.is_none() && other.rtf.is_some() {
        winner.rtf = other.rtf;
    }
    if winner.sender.is_empty() && !other.sender.is_empty() {
        winner.sender = other.sender;
    }
    if winner.sender_uid.is_empty() && !other.sender_uid.is_empty() {
        winner.sender_uid = other.sender_uid;
    }
    winner.delivered = winner.delivered || other.delivered;
    winner.seen = winner.seen || other.seen;
    winner.starred = winner.starred || other.starred;
    winner.pending = winner.pending && other.pending;
    winner.failed = winner.failed && other.failed;
    if !winner.pending && !winner.failed {
        winner.retry_text = None;
    }
    *existing = winner;
}

/// Khử trùng tin nhắn theo `id`, `cli_id`, và bộ khớp chính xác `(ts, mine, kind, text)`,
/// luôn giữ bản giàu dữ liệu hơn và bảo vệ các ảnh album gửi chung ms.
pub fn dedupe_messages(list: &mut Vec<api::Message>) {
    if list.len() <= 1 {
        return;
    }
    let mut out: Vec<api::Message> = Vec::with_capacity(list.len());
    let mut by_id: HashMap<String, usize> = HashMap::new();
    let mut by_cli: HashMap<(bool, String), usize> = HashMap::new();
    let mut by_exact: HashMap<(i64, bool, String, String), usize> = HashMap::new();

    for m in list.drain(..) {
        let exact_key = (m.ts, m.mine, m.kind.clone(), m.text.clone());
        let hit = (!m.id.is_empty())
            .then(|| by_id.get(&m.id).copied())
            .flatten()
            .or_else(|| {
                (!m.cli_id.is_empty())
                    .then(|| by_cli.get(&(m.mine, m.cli_id.clone())).copied())
                    .flatten()
            })
            .or_else(|| {
                by_exact.get(&exact_key).copied().filter(|&idx| {
                    let ex = &out[idx];
                    if distinct_local_sends(ex, &m) {
                        return false;
                    }
                    if m.text.is_empty()
                        && !m.id.is_empty()
                        && !ex.id.is_empty()
                        && m.id != ex.id
                        && (m.raw != ex.raw
                            || m.attachment != ex.attachment
                            || m.sticker != ex.sticker)
                    {
                        return false;
                    }
                    true
                })
            });

        if let Some(idx) = hit {
            merge_duplicate_message(&mut out[idx], m);
            if !out[idx].id.is_empty() {
                by_id.insert(out[idx].id.clone(), idx);
            }
            if !out[idx].cli_id.is_empty() {
                by_cli.insert((out[idx].mine, out[idx].cli_id.clone()), idx);
            }
            by_exact.insert(
                (
                    out[idx].ts,
                    out[idx].mine,
                    out[idx].kind.clone(),
                    out[idx].text.clone(),
                ),
                idx,
            );
        } else {
            let idx = out.len();
            if !m.id.is_empty() {
                by_id.insert(m.id.clone(), idx);
            }
            if !m.cli_id.is_empty() {
                by_cli.insert((m.mine, m.cli_id.clone()), idx);
            }
            by_exact.insert(exact_key, idx);
            out.push(m);
        }
    }
    *list = out;
}

pub fn trim_messages_vec_to_window(list: &mut Vec<api::Message>) -> bool {
    if list.len() > MSG_WINDOW_MAX {
        let drop_n = list.len().saturating_sub(MSG_WINDOW_KEEP);
        list.drain(0..drop_n);
        true
    } else {
        false
    }
}

pub fn find_msg_pos(list: &[api::Message], msg_id: &str, cli_id: &str, ts: i64) -> Option<usize> {
    if !msg_id.is_empty() || !cli_id.is_empty() {
        if let Some(pos) = list.iter().position(|m| {
            (!msg_id.is_empty() && (m.id == msg_id || m.cli_id == msg_id))
                || (!cli_id.is_empty() && (m.id == cli_id || m.cli_id == cli_id))
        }) {
            return Some(pos);
        }
    }
    if ts > 0 {
        if let Some(pos) = list.iter().position(|m| {
            m.ts == ts
                && (msg_id.is_empty() || m.id.is_empty() || m.id == msg_id)
                && (cli_id.is_empty() || m.cli_id.is_empty() || m.cli_id == cli_id)
        }) {
            return Some(pos);
        }
        if msg_id.is_empty() && cli_id.is_empty() {
            return list.iter().position(|m| (m.ts - ts).abs() < 4000);
        }
    }
    None
}

/// Chỉ nhận thread Cloud / "My Documents" thật hoặc `send2me_id`; không fallback về `my_uid`.
pub fn resolve_cloud_id(store: &AppStore) -> Option<String> {
    store
        .threads
        .iter()
        .find(|t| t.cloud && !t.id.is_empty())
        .map(|t| t.id.clone())
        .or_else(api::send2me_id)
}

pub fn is_weak_preview(s: &str) -> bool {
    matches!(s.trim(), "" | "[Tin nhắn]" | "Tin nhắn mới" | "[Cuộc gọi]")
}

fn file_name_hint(kind_hint: &str, title: &str, url: &str) -> String {
    let t = title.trim();
    if !t.is_empty() {
        return t.to_string();
    }
    if let Some(ext) = zalo_app::media::data_image_ext(url) {
        return format!("image.{ext}");
    }
    let clean_url = url.split(['?', '#']).next().unwrap_or(url);
    if let Some(seg) = clean_url.rsplit('/').next().filter(|s| !s.is_empty()) {
        let decoded = crate::app::percent_decode_path(seg);
        if !decoded.trim().is_empty() && decoded.contains('.') {
            return decoded;
        }
    }
    match kind_hint {
        "image" => "image.jpg".to_string(),
        "video" => "video.mp4".to_string(),
        "gif" => "animation.gif".to_string(),
        "voice" => "voice.aac".to_string(),
        _ => "file.bin".to_string(),
    }
}

fn norm_rot_deg(deg: i64) -> u32 {
    (((deg % 360) + 360) % 360) as u32
}

fn rot_set(map: &mut HashMap<String, u32>, key: &str, deg: u32) {
    if key.is_empty() {
        return;
    }
    let n = norm_rot_deg(deg as i64);
    if n == 0 {
        map.remove(key);
    } else {
        map.insert(key.to_string(), n);
    }
}

fn media_rot_path() -> std::path::PathBuf {
    system::window_state::shell_data_dir().join("media-rot.json")
}

/// Đọc bản đồ góc xoay ảnh đã lưu bền vững trên đĩa.
pub fn load_media_rot_from_disk() -> HashMap<String, u32> {
    std::fs::read_to_string(media_rot_path())
        .ok()
        .and_then(|s| serde_json::from_str::<HashMap<String, u32>>(&s).ok())
        .unwrap_or_default()
}

fn save_media_rot_to_disk(map: HashMap<String, u32>) {
    spawn_bg(async move {
        let path = media_rot_path();
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(json) = serde_json::to_string(&map) {
            let tmp = format!("{}.tmp", path.display());
            if std::fs::write(&tmp, json).is_ok() {
                let _ = std::fs::rename(&tmp, &path);
            }
        }
    });
}

fn msg_at(store: &AppStore, idx: usize) -> Option<api::Message> {
    store.messages.get(idx).cloned()
}

/// Phân giải UID chủ sở hữu thực sự của tin nhắn cho giao thức Zalo (Reply / Ghim / Xoá):
/// - Tin của chính mình (`m.mine`): dùng `s.my_uid` (hoặc `s.me.uid`).
/// - Tin của người khác có `m.sender_uid` hợp lệ: giữ nguyên `m.sender_uid`.
/// - Tin lịch sử thiếu `sender_uid`: tra `s.group_member_index.resolve` (chỉ nhận tên duy nhất).
/// - Hội thoại 1-1 (`!is_group`): `tid` chính là UID đối phương nên fallback hợp lệ.
/// - Hội thoại nhóm (`is_group`): TUYỆT ĐỐI không bao giờ fallback sang `tid` (`group_id`).
fn resolve_msg_owner_uid_for_protocol(
    s: &AppStore,
    tid: &str,
    is_group: bool,
    m: &api::Message,
) -> Option<String> {
    if m.mine {
        let uid = if !s.my_uid.trim().is_empty() {
            s.my_uid.trim()
        } else {
            s.me.uid.trim()
        };
        return (!uid.is_empty()).then(|| uid.to_string());
    }
    let suid = m.sender_uid.trim();
    if !suid.is_empty() && suid != "0" {
        return Some(suid.to_string());
    }
    if let Some(gm) = s.group_member_index.resolve(&m.sender_uid, &m.sender) {
        let guid = gm.uid.trim();
        if !guid.is_empty() && guid != "0" {
            return Some(guid.to_string());
        }
        let gglob = gm.global.trim();
        if !gglob.is_empty() && gglob != "0" {
            return Some(gglob.to_string());
        }
    }
    if !is_group {
        let peer = tid.trim();
        return (!peer.is_empty() && peer != "0").then(|| peer.to_string());
    }
    None
}

fn build_forward_payload(m: &api::Message) -> (Value, String) {
    let payload = if m.raw.trim_start().starts_with('{') {
        serde_json::from_str::<Value>(&m.raw).unwrap_or_else(|_| json!({ "text": m.text }))
    } else if m.text.trim().is_empty() {
        json!({ "text": api::preview_text(m) })
    } else {
        json!({ "text": m.text })
    };
    let msg_type = if !m.kind.is_empty() {
        m.kind.clone()
    } else if let Some(att) = &m.attachment {
        match att.kind.as_str() {
            "image" => "chat.photo".to_string(),
            "video" => "chat.video.msg".to_string(),
            "file" => "share.file".to_string(),
            "gif" => "chat.gif".to_string(),
            "voice" => "chat.voice".to_string(),
            "link" => "chat.recommended".to_string(),
            _ => "webchat".to_string(),
        }
    } else if m.sticker.is_some() {
        "chat.sticker".to_string()
    } else {
        "webchat".to_string()
    };
    (payload, msg_type)
}

fn compile_rich_draft(raw: &str, fmt: &ComposerFmt) -> (String, Option<Value>) {
    fmt.compile_for_send(raw)
}

// ---------------------------------------------------------------------------
// Nạp dữ liệu hồ sơ, emoji, danh sách hội thoại & thông báo
// ---------------------------------------------------------------------------

/// Nạp bộ sprite + bảng ánh xạ emoji Zalo (chỉ chạy 1 lần trong phiên).
pub fn load_emoji(store: Entity<AppStore>, cx: &mut App) {
    let already = !store.read(cx).emoji_entries.is_empty() || api::emoji_loaded();
    if already {
        return;
    }
    cx.spawn(async move |cx: &mut AsyncApp| {
        let Ok(pack) = spawn_bg(api::emoji_pack()).await else {
            return;
        };
        store.update(cx, |s, cx| {
            s.emoji_entries = pack.entries;
            cx.notify();
        });
    })
    .detach();
}

/// Nạp profile tài khoản hiện tại (`me-v2`).
pub fn load_me(store: Entity<AppStore>, cx: &mut App) {
    let (logged_in, sess_gen) = {
        let s = store.read(cx);
        (s.logged_in, s.session_gen)
    };
    if !logged_in {
        return;
    }
    cx.spawn(async move |cx: &mut AsyncApp| {
        let Ok(me) = spawn_bg(api::own_profile()).await else {
            return;
        };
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
    })
    .detach();
}

/// Tải danh sách thông báo gần đây (mentions, lời mời kết bạn, nhắc hẹn…).
pub fn load_notifications_now(store: Entity<AppStore>, cx: &mut App) {
    let params = store.update(cx, |s, cx| {
        if !s.logged_in || s.notifs_loading {
            return None;
        }
        s.notifs_loading = true;
        cx.notify();
        Some((
            s.session_gen,
            s.me.name.clone(),
            s.threads.clone(),
            s.incoming_reqs.clone(),
            !s.notifs_state_loaded,
        ))
    });
    let Some((sess_gen, my_name, threads, incoming_reqs, need_state)) = params else {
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

/// Tạo bản ghi hội thoại tạm thời trong `s.threads` khi mở chat 1-1 với người chưa từng nhắn tin
/// (ví dụ thành viên lạ trong nhóm) để tiêu đề/avatar hiển thị đúng ngay và không bị mất khi
/// `load_threads_async` làm mới danh sách từ server.
fn ensure_direct_thread_placeholder(
    s: &mut AppStore,
    tid: &str,
    hint_name: Option<&str>,
    hint_avatar: Option<&str>,
) {
    if tid.is_empty() {
        return;
    }
    let clean_hint_name = hint_name.map(str::trim).filter(|v| !v.is_empty());
    let clean_hint_avatar = hint_avatar.map(str::trim).filter(|v| !v.is_empty());

    if let Some(existing) = s.threads.iter_mut().find(|t| t.id == tid) {
        if let Some(hn) = clean_hint_name {
            if existing.name.trim().is_empty() || existing.name.trim() == tid {
                existing.name = hn.to_string();
            }
        }
        if let Some(ha) = clean_hint_avatar {
            if existing.avatar.trim().is_empty() {
                existing.avatar = ha.to_string();
            }
        }
        return;
    }
    let mut name = clean_hint_name.unwrap_or("").to_string();
    let mut avatar = clean_hint_avatar.unwrap_or("").to_string();
    let is_friend = s.friends.iter().any(|f| f.uid == tid);

    if name.trim().is_empty() || avatar.trim().is_empty() {
        if let Some(pc) = s.person_card.as_ref().filter(|p| p.uid == tid) {
            if name.trim().is_empty() {
                name = pc.name.clone();
            }
            if avatar.trim().is_empty() {
                avatar = pc.avatar.clone();
            }
        }
    }
    if name.trim().is_empty() || avatar.trim().is_empty() {
        if let Some(f) = s.friends.iter().find(|f| f.uid == tid) {
            if name.trim().is_empty() {
                name = if !f.name.trim().is_empty() {
                    f.name.clone()
                } else {
                    f.zalo_name.clone()
                };
            }
            if avatar.trim().is_empty() {
                avatar = f.avatar.clone();
            }
        }
    }
    if name.trim().is_empty() || avatar.trim().is_empty() {
        let member = s
            .group_info
            .members
            .iter()
            .find(|m| m.uid == tid)
            .or_else(|| {
                s.group_info_cache
                    .values()
                    .flat_map(|gi| gi.members.iter())
                    .find(|m| m.uid == tid)
            });
        if let Some(m) = member {
            if name.trim().is_empty() {
                name = m.name.clone();
            }
            if avatar.trim().is_empty() {
                avatar = m.avatar.clone();
            }
        }
    }
    if name.trim().is_empty() {
        name = tid.to_string();
    }

    s.threads.push(api::Thread {
        id: tid.to_string(),
        name,
        avatar,
        is_friend,
        derived: true,
        ..Default::default()
    });
}

/// Đối chiếu hội thoại đang mở (`active`) sau khi `api::threads()` trả danh sách mới.
/// Trả về `true` nếu cần xoá `s.active` (chỉ khi một nhóm thật đã biến mất khỏi danh sách).
/// Hội thoại 1-1 mới mở (vd nhắn tin cho người lạ từ nhóm) chưa có trên server được giữ nguyên
/// để không đá người dùng về màn hình "Chọn một hội thoại" giữa lúc đang gõ.
fn reconcile_active_after_threads_refresh(
    active: Option<&str>,
    prev_by_id: &HashMap<String, api::Thread>,
    list: &mut Vec<api::Thread>,
) -> bool {
    let Some(aid) = active else {
        return false;
    };
    if list.iter().any(|t| t.id == aid) {
        return false;
    }
    if let Some(prev) = prev_by_id.get(aid) {
        if prev.group && !prev.derived {
            return true;
        }
        list.push(prev.clone());
    }
    false
}

/// Mở khung chat với 1 thread/uid (từ Danh bạ, Hồ sơ bạn bè, thành viên nhóm, hoặc sau khi tạo nhóm).
pub fn open_direct_chat(store: Entity<AppStore>, tid: String, cx: &mut App) {
    open_direct_chat_with_hint(store, tid, None, None, cx);
}

/// Mở khung chat với 1 thread/uid kèm gợi ý `hint_name` / `hint_avatar` (vd từ Danh thiếp Zalo vCard)
/// để hiển thị đúng tên & avatar ngay lập tức, đồng thời gọi nền `api::user_profile` nếu vẫn thiếu tên/avatar.
pub fn open_direct_chat_with_hint(
    store: Entity<AppStore>,
    tid: String,
    hint_name: Option<String>,
    hint_avatar: Option<String>,
    cx: &mut App,
) {
    if tid.is_empty() {
        return;
    }
    let (needs_profile_fetch, sess_gen) = store.update(cx, |s, cx| {
        ensure_direct_thread_placeholder(s, &tid, hint_name.as_deref(), hint_avatar.as_deref());
        s.rail_tab = 0;
        s.person_card = None;
        let needs_fetch = s
            .threads
            .iter()
            .find(|t| t.id == tid)
            .map(|t| {
                !t.group
                    && !t.oa
                    && !t.cloud
                    && tid.chars().all(|c| c.is_ascii_digit())
                    && (t.name.trim().is_empty()
                        || t.name.trim() == tid
                        || t.avatar.trim().is_empty())
            })
            .unwrap_or(false);
        cx.notify();
        (needs_fetch, s.session_gen)
    });
    select_thread(store.clone(), tid.clone(), cx);

    if needs_profile_fetch {
        let uid_bg = tid.clone();
        cx.spawn(async move |cx: &mut AsyncApp| {
            let res = spawn_bg(async move { api::user_profile(&uid_bg).await }).await;
            let Ok(Ok(prof)) = res else {
                return;
            };
            let best_name = if !prof.name.trim().is_empty() {
                prof.name.trim().to_string()
            } else {
                prof.zalo_name.trim().to_string()
            };
            let best_avatar = prof.avatar.trim().to_string();
            if best_name.is_empty() && best_avatar.is_empty() {
                return;
            }
            store.update(cx, |s, cx| {
                if !s.logged_in || s.session_gen != sess_gen {
                    return;
                }
                if let Some(t) = s.threads.iter_mut().find(|t| t.id == tid) {
                    let mut changed = false;
                    if !best_name.is_empty()
                        && (t.name.trim().is_empty() || t.name.trim() == tid)
                    {
                        t.name = best_name;
                        changed = true;
                    }
                    if !best_avatar.is_empty() && t.avatar.trim().is_empty() {
                        t.avatar = best_avatar;
                        changed = true;
                    }
                    if changed {
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }
}

fn first_thread_to_open(threads: &[api::Thread]) -> Option<String> {
    threads
        .iter()
        .find(|t| !t.hidden && crate::ui::sidebar::is_active_conversation(t, None))
        .map(|t| t.id.clone())
}

/// Tầng 1 tức thì (< 10ms): dựng danh sách hội thoại + mở hội thoại đầu từ SQLite cục bộ.
pub fn hydrate_threads_local_instant(store: Entity<AppStore>, cx: &mut App) {
    cx.spawn(async move |cx: &mut AsyncApp| {
        hydrate_threads_local_instant_async(store, cx).await;
    })
    .detach();
}

pub async fn hydrate_threads_local_instant_async(store: Entity<AppStore>, cx: &mut AsyncApp) {
    let (skip, sess_gen) = cx.update(|cx| {
        let s = store.read(cx);
        (!s.logged_in || !s.threads.is_empty(), s.session_gen)
    });
    if skip {
        return;
    }
    let (mut local, aliases_opt) = match spawn_bg(async {
        let local = api::threads_local_instant_async().await;
        let aliases = tokio::task::spawn_blocking(api::user_aliases).await.ok();
        (local, aliases)
    })
    .await
    {
        Ok(pair) => pair,
        Err(_) => (Vec::new(), None),
    };
    if local.is_empty() {
        if let Some(aliases) = aliases_opt.filter(|m| !m.is_empty()) {
            store.update(cx, |s, cx| {
                if s.logged_in && s.session_gen == sess_gen && s.set_user_aliases(aliases) {
                    cx.notify();
                }
            });
        }
        return;
    }
    let first_id = cx.update(|cx| {
        let (valid, active_none) = {
            let s = store.read(cx);
            (
                s.logged_in && s.session_gen == sess_gen && s.threads.is_empty(),
                s.active.is_none(),
            )
        };
        if !valid {
            return None;
        }
        store.update(cx, |s, _| s.filter_deleted_previews(&mut local));
        let first = if active_none {
            first_thread_to_open(&local)
        } else {
            None
        };
        let prewarm_ids: Vec<String> = local
            .iter()
            .filter(|t| !t.hidden)
            .take(6)
            .map(|t| t.id.clone())
            .collect();
        let labels = api::cached_labels().labels;
        store.update(cx, |s, cx| {
            s.conv_labels = labels;
            s.threads = local;
            if let Some(aliases) = aliases_opt {
                s.set_user_aliases(aliases);
            }
            s.sync_unread_badge();
            cx.notify();
        });
        api::prewarm_top_threads(prewarm_ids);
        first
    });
    if let Some(fid) = first_id {
        cx.update(|cx| {
            let s = store.read(cx);
            if s.logged_in && s.session_gen == sess_gen && !s.mobile_layout {
                select_thread(store.clone(), fid, cx);
            }
        });
    }
}

/// Nạp danh sách hội thoại đầy đủ từ server + SQLite (bảo toàn `presence`, `last_reaction` và
/// bảo vệ đơn điệu tin WS live mới hơn bản chụp HTTP).
pub fn load_threads(store: Entity<AppStore>, cx: &mut App) {
    cx.spawn(async move |cx: &mut AsyncApp| {
        load_threads_async(store, cx).await;
    })
    .detach();
}

pub async fn load_threads_async(store: Entity<AppStore>, cx: &mut AsyncApp) {
    let (skip, sess_gen) = cx.update(|cx| {
        let s = store.read(cx);
        (!s.logged_in || s.loading_threads, s.session_gen)
    });
    if skip {
        return;
    }
    hydrate_threads_local_instant_async(store.clone(), cx).await;
    let started = store.update(cx, |s, cx| {
        if !s.logged_in || s.session_gen != sess_gen || s.loading_threads {
            return false;
        }
        s.loading_threads = true;
        // Chỉ phát `cx.notify()` để hiện skeleton khi danh sách còn trống — tránh vẽ lại
        // toàn bộ sidebar thừa mỗi chu kỳ refresh 45s.
        if s.threads.is_empty() {
            cx.notify();
        }
        true
    });
    if !started {
        return;
    }
    let (res, aliases_opt) = match spawn_bg(async {
        let threads_res = api::threads().await;
        // `api::threads()` gọi `get_aliases().await` và nạp `ALIAS_CACHE` trên RAM,
        // nên đọc `api::user_aliases` sau khi `threads()` hoàn tất để tránh race đọc cache cũ/rỗng.
        let aliases_res = tokio::task::spawn_blocking(api::user_aliases).await;
        (threads_res, aliases_res)
    })
    .await
    {
        Ok((threads_res, aliases_res)) => (Ok(threads_res), aliases_res.ok()),
        Err(e) => (Err(e), None),
    };
    if let Some(aliases) = aliases_opt {
        store.update(cx, |s, cx| {
            if s.logged_in && s.session_gen == sess_gen && s.set_user_aliases(aliases) {
                cx.notify();
            }
        });
    }
    match res {
        Ok(Ok(mut list)) => {
            let outcome = cx.update(|cx| {
                let valid = {
                    let s = store.read(cx);
                    s.logged_in && s.session_gen == sess_gen
                };
                if !valid {
                    return None;
                }
                store.update(cx, |s, _| s.filter_deleted_previews(&mut list));
                let (active, prev_by_id, active_max_msg_ts) = {
                    let s = store.read(cx);
                    let prev_map: HashMap<String, api::Thread> = s
                        .threads
                        .iter()
                        .map(|t| (t.id.clone(), t.clone()))
                        .collect();
                    let max_ts = s.messages.iter().map(|m| m.ts).max().unwrap_or(0);
                    (s.active.clone(), prev_map, max_ts)
                };

                fn strip_me(s: &str) -> &str {
                    let t = s.trim();
                    t.strip_prefix("Bạn:")
                        .or_else(|| t.strip_prefix("You:"))
                        .unwrap_or(t)
                        .trim()
                }
                fn is_generic(s: &str) -> bool {
                    matches!(
                        strip_me(s),
                        "" | "[Tin nhắn]"
                            | "Tin nhắn mới"
                            | "[Cuộc gọi]"
                            | "[Tệp]"
                            | "[Ảnh]"
                            | "[Hình ảnh]"
                    )
                }

                let mut monotonic_bumped = false;
                for t in &mut list {
                    if let Some(prev) = prev_by_id.get(&t.id) {
                        if t.presence.is_empty() && !prev.presence.is_empty() {
                            // Không giữ chấm xanh `"online"` cũ vô thời hạn nếu cache chuẩn đã hết TTL.
                            if prev.presence != "online"
                                || api::cached_friend_presence(&t.id).is_some()
                            {
                                t.presence = prev.presence.clone();
                            }
                        }
                        let new_name_fallback = t.name.trim().is_empty()
                            || t.name == t.id
                            || t.name.starts_with("Nhóm ")
                            || t.name.starts_with("Người dùng");
                        if new_name_fallback && !prev.name.trim().is_empty() {
                            t.name = prev.name.clone();
                        }
                        if t.avatar.trim().is_empty() && !prev.avatar.trim().is_empty() {
                            t.avatar = prev.avatar.clone();
                        }
                        if prev.has_my_msg {
                            t.has_my_msg = true;
                        }

                        // Bảo vệ đơn điệu: nếu WS live vừa đẩy tin mới hơn bản chụp HTTP (`prev.last_ts > t.last_ts`),
                        // tuyệt đối không ghi đè lùi `last_ts`, `last`, `last_mine`, `last_sender`, `last_reaction` và `unread`!
                        if prev.last_ts > t.last_ts {
                            t.last_ts = prev.last_ts;
                            t.last = prev.last.clone();
                            t.last_mine = prev.last_mine;
                            t.last_sender = prev.last_sender.clone();
                            t.last_reaction = if active.as_deref() == Some(t.id.as_str()) {
                                None
                            } else {
                                prev.last_reaction.clone()
                            };
                            t.unread = if active.as_deref() == Some(t.id.as_str()) {
                                0
                            } else {
                                t.unread.max(prev.unread)
                            };
                            monotonic_bumped = true;
                        } else {
                            if t.last_ts == prev.last_ts
                                && !is_generic(&prev.last)
                                && is_generic(&t.last)
                            {
                                t.last = prev.last.clone();
                            }
                            if active.as_deref() == Some(t.id.as_str()) {
                                t.unread = 0;
                                t.last_reaction = None;
                            } else if t.last_ts == prev.last_ts && t.last_reaction.is_none() {
                                t.last_reaction = prev.last_reaction.clone();
                            }
                            if t.last_ts > prev.last_ts {
                                api::invalidate_thread_msg_cache(&t.id);
                            }
                        }
                    } else if active.as_deref() == Some(t.id.as_str()) {
                        t.unread = 0;
                        t.last_reaction = None;
                    }
                }
                if monotonic_bumped {
                    api::sort_threads(&mut list);
                }

                let should_clear_active = reconcile_active_after_threads_refresh(
                    active.as_deref(),
                    &prev_by_id,
                    &mut list,
                );
                let reload_active = active.as_ref().and_then(|aid| {
                    let t = list.iter().find(|t| &t.id == aid)?;
                    let prev_ts = prev_by_id.get(aid).map(|p| p.last_ts).unwrap_or(0);
                    if t.last_ts > prev_ts || t.last_ts > active_max_msg_ts {
                        api::invalidate_thread_msg_cache(aid);
                        Some(aid.clone())
                    } else {
                        None
                    }
                });
                let active_1v1 = active.as_ref().and_then(|aid| {
                    list.iter()
                        .find(|t| &t.id == aid && !t.group && !t.oa && !t.cloud)
                        .map(|t| t.id.clone())
                });
                let first_to_open = if active.is_none() {
                    first_thread_to_open(&list)
                } else {
                    None
                };
                let prewarm_ids: Vec<String> = list
                    .iter()
                    .filter(|t| !t.hidden)
                    .take(20)
                    .map(|t| t.id.clone())
                    .collect();
                let mut presence_uids: Vec<String> = Vec::new();
                if let Some(ref aid) = active_1v1 {
                    presence_uids.push(aid.clone());
                }
                for t in list.iter().filter(|t| !t.group && !t.oa && !t.cloud && !t.hidden) {
                    if !presence_uids.iter().any(|u| u == &t.id) {
                        presence_uids.push(t.id.clone());
                    }
                    if presence_uids.len() >= 15 {
                        break;
                    }
                }
                let labels = api::cached_labels().labels;
                store.update(cx, |s, cx| {
                    let changed = s.threads != list
                        || s.conv_labels != labels
                        || should_clear_active;
                    s.loading_threads = false;
                    if changed {
                        s.conv_labels = labels;
                        s.threads = list;
                        if should_clear_active {
                            s.active = None;
                        }
                        s.sync_unread_badge();
                        cx.notify();
                    }
                });
                api::prewarm_top_threads(prewarm_ids);
                load_notifications_now(store.clone(), cx);
                refresh_hidden_msgs_now(store.clone(), cx);
                Some((first_to_open, reload_active, presence_uids))
            });

            let Some((first_to_open, reload_active, presence_uids)) = outcome else {
                return;
            };

            if !presence_uids.is_empty() {
                let store_p = store.clone();
                cx.spawn(async move |cx: &mut AsyncApp| {
                    if let Ok(updates) =
                        spawn_bg(async move { api::refresh_friends_presence_batch(presence_uids).await })
                            .await
                    {
                        if !updates.is_empty() {
                            store_p.update(cx, |s, cx| {
                                if !s.logged_in || s.session_gen != sess_gen {
                                    return;
                                }
                                let mut any_changed = false;
                                for (uid, status_opt) in updates {
                                    let next = status_opt.unwrap_or_default();
                                    if let Some(t) = s.threads.iter_mut().find(|t| t.id == uid) {
                                        if t.presence != next {
                                            t.presence = next;
                                            any_changed = true;
                                        }
                                    }
                                }
                                if any_changed {
                                    cx.notify();
                                }
                            });
                        }
                    }
                })
                .detach();
            }

            if let Some(first_id) = first_to_open {
                cx.update(|cx| {
                    let s = store.read(cx);
                    if s.logged_in && s.session_gen == sess_gen && !s.mobile_layout {
                        select_thread(store.clone(), first_id, cx);
                    }
                });
            } else if let Some(aid_reload) = reload_active {
                let store_r = store.clone();
                cx.spawn(async move |cx: &mut AsyncApp| {
                    let aid_bg = aid_reload.clone();
                    if let Ok(Ok(fresh)) =
                        spawn_bg(async move { api::history_local_fresh_async(&aid_bg).await })
                            .await
                    {
                        store_r.update(cx, |s, cx| {
                            if s.logged_in
                                && s.session_gen == sess_gen
                                && s.active.as_deref() == Some(aid_reload.as_str())
                            {
                                apply_loaded_messages(s, &aid_reload, fresh, false, cx);
                            }
                        });
                    }
                })
                .detach();
            }
        }
        Ok(Err(e)) => {
            store.update(cx, |s, cx| {
                if !s.logged_in || s.session_gen != sess_gen {
                    return;
                }
                s.loading_threads = false;
                s.show_toast(e, true, cx);
            });
        }
        Err(e) => {
            store.update(cx, |s, cx| {
                if !s.logged_in || s.session_gen != sess_gen {
                    return;
                }
                s.loading_threads = false;
                s.show_toast(e.to_string(), true, cx);
            });
        }
    }
}

// ---------------------------------------------------------------------------
// Chọn hội thoại & nạp lịch sử tin nhắn (2 pha)
// ---------------------------------------------------------------------------

/// Chuyển hội thoại tức thì (< 2ms): đổ ngay cache RAM / SQLite vào `messages`
/// trước khi kích hoạt đồng bộ nền.
pub fn select_thread(store: Entity<AppStore>, tid: String, cx: &mut App) {
    select_thread_inner(store, tid, true, cx);
}

/// Mở hội thoại để nhảy thẳng tới 1 tin nhắn gốc (không tự kéo xuống đáy).
pub fn select_thread_for_jump(store: Entity<AppStore>, tid: String, cx: &mut App) {
    select_thread_inner(store, tid, false, cx);
}

fn select_thread_inner(store: Entity<AppStore>, tid: String, scroll_bottom: bool, cx: &mut App) {
    if tid.is_empty() {
        return;
    }
    let pin_locked = {
        let s = store.read(cx);
        s.threads
            .iter()
            .any(|th| th.id == tid && th.hidden && th.pin_protected)
            && !s.unlocked_hidden.contains(&tid)
    };
    if pin_locked {
        store.update(cx, |s, cx| {
            let msg = i18n::t(
                s.lang(),
                "Hội thoại đang được khoá mã PIN",
                "Conversation is locked with a PIN",
            );
            s.show_toast(msg, true, cx);
        });
        return;
    }
    if store.read(cx).active.as_deref() == Some(tid.as_str()) {
        store.update(cx, |s, cx| {
            let mut dirty = false;
            if s.compact_sidebar_open {
                s.compact_sidebar_open = false;
                dirty = true;
            }
            if s.collapsed_drawer_open || s.unread_peek_open {
                s.collapsed_drawer_open = false;
                s.unread_peek_open = false;
                dirty = true;
            }
            if s.dismiss_peek_bubble(&tid, false) {
                dirty = true;
            }
            if dirty {
                cx.notify();
            }
            cx.emit(AppEvent::FocusComposer);
        });
        if scroll_bottom {
            mark_active_read_now(store.clone(), cx);
        }
        let (sess_gen, supports_receipts) = {
            let s = store.read(cx);
            let ok = s
                .threads
                .iter()
                .find(|t| t.id == tid)
                .map(|t| !t.oa && !t.cloud)
                .unwrap_or(false);
            (s.session_gen, ok)
        };
        if supports_receipts {
            refresh_thread_receipts_bg(store, tid, sess_gen, cx);
        }
        return;
    }

    let (sess_gen, seq, is_plain_friend, supports_receipts, cleared_unread, show_info) = store.update(cx, |s, cx| {
        // BẮT BUỘC (chuẩn Zalo): mở khoá hội thoại ẩn chỉ để XEM — rời sang hội thoại khác
        // là thu hồi ngay, muốn vào lại phải nhập đúng mật mã.
        if !s.unlocked_hidden.is_empty() {
            s.unlocked_hidden.retain(|u| u == &tid);
        }

        let seq = s.chat_seq.wrapping_add(1);
        s.chat_seq = seq;
        s.load_older_busy = false;
        s.load_older_tid = None;
        s.load_newer_busy = false;
        s.load_newer_tid = None;

        let cleared_unread = clear_unread_in_store(s, &tid);

        s.sticker_open = false;
        s.compact_sidebar_open = false;
        s.collapsed_drawer_open = false;
        s.unread_peek_open = false;
        s.dismiss_peek_bubble(&tid, false);
        if scroll_bottom {
            s.reveal_hidden_msgs = false;
        }
        s.chat_menu = false;
        s.msg_menu = None;
        s.menu_more = false;
        s.react_for = None;
        s.pinned_index = 0;
        s.pinned.clear();
        s.media = api::media_cached(&tid).unwrap_or_default();
        if let Some(cached_gi) = s.group_info_cache.get(&tid).cloned() {
            s.group_name_draft = cached_gi.name.clone();
            s.set_group_info(cached_gi);
        } else {
            if s.group_info.total != 0
                || !s.group_info.members.is_empty()
                || !s.group_info.id.is_empty()
            {
                s.set_group_info(api::GroupInfo::default());
            }
            s.group_name_draft.clear();
        }
        s.reminders.clear();
        s.pinned_hidden = false;
        s.typing_until = 0;
        s.unread_below = 0;
        s.chat_search_open = false;
        s.chat_search_q.clear();
        s.chat_search_hits.clear();
        s.chat_search_idx = 0;
        s.poll_modal_open = false;
        s.reminder_modal_open = false;
        s.todo_modal_open = false;
        s.send_card_open = false;
        s.select_mode = false;
        s.selected_msgs.clear();
        s.forward_batch = None;
        s.forward_media = None;
        s.side_ctx = None;
        s.thread_menu = None;
        s.thread_mute_sub = false;
        s.react_more_open = false;
        s.forward_for = None;

        trim_c_heap_throttled(20);

        // Chỉ đọc RAM cache (0ms) trên luồng UI chính — tuyệt đối không lock SQLite đồng bộ khi
        // click nhóm mới (SQLite sẽ được nạp tức thì ở nền bởi `load_chat_with_seq`).
        if let Some(mut local) = api::history_cached_only(&tid) {
            dedupe_messages(&mut local);
            if let Some(oldest_ts) = local.first().map(|m| m.ts).filter(|&t| t > 0) {
                api::prewarm_older(tid.clone(), oldest_ts);
            }
            s.has_older = local.len() >= INITIAL_CHAT_LIMIT;
            s.has_newer = false;
            s.loading_chat = local.is_empty();
            s.messages = local;
        } else {
            s.messages.clear();
            s.has_older = false;
            s.has_newer = false;
            s.loading_chat = true;
        }

        s.at_bottom = scroll_bottom;
        if scroll_bottom {
            s.scroll_seq = s.scroll_seq.saturating_add(1);
            cx.emit(AppEvent::ScrollChatBottom);
        }

        let (is_plain_friend, supports_receipts) = s
            .threads
            .iter()
            .find(|t| t.id == tid)
            .map(|t| (!t.group && !t.oa && !t.cloud, !t.oa && !t.cloud))
            .unwrap_or((false, false));

        let show_info = s.show_info;
        // Lưu nháp riêng của hội thoại cũ (nếu đang nhập/dán ảnh dở) và nạp nháp riêng của hội thoại mới
        // (hoặc làm mới hoàn toàn nếu hội thoại mới chưa có nháp).
        s.switch_composer_draft(&tid, now_ms());
        let next_draft = s.draft.clone();
        s.active = Some(tid.clone());
        cx.emit(AppEvent::ComposerSetDraft(next_draft));
        cx.emit(AppEvent::FocusComposer);
        cx.notify();
        (
            s.session_gen,
            seq,
            is_plain_friend,
            supports_receipts,
            cleared_unread,
            show_info,
        )
    });

    if cleared_unread {
        let tid_u = tid.clone();
        spawn_bg(async move {
            api::clear_unread_local(&tid_u).await;
        });
    }

    // Chạy pha 1 + pha 2 đồng bộ lịch sử/ghim/thành viên/mark_seen ở nền.
    load_chat_with_seq(store.clone(), tid.clone(), Some(seq), cx);
    // Nếu sidebar Thông tin hội thoại đang mở sẵn, nạp luôn kho Ảnh/Video/Tệp/Nhắc hẹn cho hội thoại mới.
    if show_info {
        load_info_now(store.clone(), cx);
    }

    if supports_receipts {
        refresh_thread_receipts_bg(store.clone(), tid.clone(), sess_gen, cx);
    }

    if is_plain_friend {
        let store_p = store.clone();
        cx.spawn(async move |cx: &mut AsyncApp| {
            let tid_bg = tid.clone();
            if let Ok(Ok(status_opt)) =
                spawn_bg(async move { api::friend_last_online_checked(&tid_bg).await }).await
            {
                let next = status_opt.unwrap_or_default();
                store_p.update(cx, |s, cx| {
                    if !s.logged_in || s.session_gen != sess_gen {
                        return;
                    }
                    if let Some(t) = s.threads.iter_mut().find(|t| t.id == tid) {
                        if t.presence != next {
                            t.presence = next;
                            cx.notify();
                        }
                    }
                });
            }
        })
        .detach();
    }
}

/// Làm mới ngầm trạng thái Đã nhận (1 tick) / Đã xem (2 tick) từ server khi mở hội thoại
/// (giới hạn tần suất 20 giây/thread) để tin nhắn đi luôn hiện đúng 2 tick Đã xem kể cả khi
/// đối phương đọc trong lúc ứng dụng tắt hoặc WS bỏ lỡ gói `seen`.
fn refresh_thread_receipts_bg(
    store: Entity<AppStore>,
    tid: String,
    sess_gen: u64,
    cx: &mut App,
) {
    static LAST_POLL: OnceLock<Mutex<HashMap<String, std::time::Instant>>> = OnceLock::new();
    let now = std::time::Instant::now();
    if let Ok(mut map) = LAST_POLL.get_or_init(|| Mutex::new(HashMap::new())).lock() {
        if map
            .get(&tid)
            .is_some_and(|prev| now.duration_since(*prev) < std::time::Duration::from_secs(20))
        {
            return;
        }
        map.insert(tid.clone(), now);
    }
    let member_ids: Vec<String> = {
        let s = store.read(cx);
        s.group_info_cache
            .get(&tid)
            .map(|gi| {
                gi.members
                    .iter()
                    .map(|m| m.uid.clone())
                    .filter(|id| !id.is_empty())
                    .collect()
            })
            .unwrap_or_default()
    };
    cx.spawn(async move |cx: &mut AsyncApp| {
        let tid_bg = tid.clone();
        let entries = match spawn_bg(async move { api::get_msg_status(&tid_bg, &member_ids).await }).await {
            Ok(Ok(e)) => e,
            _ => return,
        };
        let max_seen = entries.iter().map(|e| e.seen_msg_id).max().unwrap_or(0);
        let max_deliv = entries.iter().map(|e| e.deliver_msg_id).max().unwrap_or(0);
        if max_seen <= 0 && max_deliv <= 0 {
            return;
        }
        api::invalidate_thread_msg_cache(&tid);
        store.update(cx, |s, cx| {
            if !s.logged_in || s.session_gen != sess_gen || s.active.as_deref() != Some(tid.as_str())
            {
                return;
            }
            let mut changed = false;
            for m in s.messages.iter_mut() {
                if !m.mine {
                    continue;
                }
                if let Ok(mid) = m.id.trim().parse::<i64>() {
                    if mid > 0 {
                        let seen = max_seen > 0 && mid <= max_seen;
                        let deliv = seen || (max_deliv > 0 && mid <= max_deliv);
                        if seen && !m.seen {
                            m.seen = true;
                            changed = true;
                        }
                        if deliv && !m.delivered {
                            m.delivered = true;
                            changed = true;
                        }
                    }
                }
            }
            if changed {
                s.bump_messages_rev();
                cx.notify();
            }
        });
    })
    .detach();
}

pub fn apply_loaded_messages(
    store: &mut AppStore,
    tid: &str,
    mut list: Vec<api::Message>,
    force_scroll: bool,
    cx: &mut Context<AppStore>,
) {
    dedupe_messages(&mut list);
    if let Some(last) = list
        .iter()
        .rev()
        .find(|m| !m.hidden && m.kind != "chat.delete")
    {
        let clean_body = api::preview_text(last);
        let should_update_meta = store
            .threads
            .iter()
            .find(|t| t.id == tid)
            .map(|t| last.ts > t.last_ts || (last.ts == t.last_ts && is_weak_preview(&t.last)))
            .unwrap_or(false);
        if should_update_meta {
            sync_thread_preview_in_store(store, tid, &clean_body, last.ts);
            for t in store.threads.iter_mut() {
                if t.id == tid && last.ts >= t.last_ts {
                    t.last_mine = last.mine;
                    t.last_sender = if last.mine {
                        String::new()
                    } else {
                        last.sender.clone()
                    };
                }
            }
        }
    }
    api::update_thread_msg_cache(tid, &list);

    // Nếu người dùng đang đứng ở cửa sổ lịch sử cũ (vừa nhảy tìm kiếm về quá khứ),
    // đồng bộ nền không được ghi đè cửa sổ đang xem trừ khi có `force_scroll`.
    if store.has_newer && !force_scroll {
        cx.notify();
        return;
    }
    if force_scroll {
        store.has_newer = false;
    }

    let existing = store.messages.clone();
    let preserve_older = !existing.is_empty()
        && !list.is_empty()
        && existing.len() > list.len()
        && existing
            .first()
            .zip(list.first())
            .is_some_and(|(e0, l0)| e0.ts > 0 && l0.ts > 0 && e0.ts < l0.ts);

    let mut final_list = if preserve_older {
        let mut merged = existing.clone();
        merged.extend(list);
        dedupe_messages(&mut merged);
        merged.sort_by_key(|m| m.ts);
        merged
    } else {
        store.has_older = list.len() >= INITIAL_CHAT_LIMIT;
        list
    };

    // Reconnect có thể nạp lại lịch sử trước khi POST đang chờ kết nối hoàn tất.
    if !preserve_older {
        retain_unsent_text(&existing, &mut final_list);
    }

    // Giữ cờ delivered/seen live qua vòng reload.
    let prev: HashMap<String, (bool, bool)> = existing
        .iter()
        .filter(|m| m.mine && m.delivered && !m.id.is_empty())
        .map(|m| (m.id.clone(), (m.delivered, m.seen)))
        .collect();
    for m in final_list.iter_mut() {
        if let Some((d, s)) = prev.get(&m.id) {
            m.delivered = *d;
            m.seen = *s || m.seen;
        }
    }

    let unchanged = existing == final_list;
    if !unchanged {
        store.messages = final_list;
        store.bump_messages_rev();
    }
    if force_scroll || (!unchanged && !preserve_older && store.at_bottom) {
        store.scroll_seq = store.scroll_seq.saturating_add(1);
        store.at_bottom = true;
        cx.emit(AppEvent::ScrollChatBottom);
    }
    cx.notify();
}

pub fn distinct_local_sends(a: &api::Message, b: &api::Message) -> bool {
    (a.retry_text.is_some() || b.retry_text.is_some())
        && !a.cli_id.is_empty()
        && !b.cli_id.is_empty()
        && (a.mine != b.mine || a.cli_id != b.cli_id)
}

fn retain_unsent_text(previous: &[api::Message], loaded: &mut Vec<api::Message>) {
    for m in previous {
        if m.mine
            && m.kind == "webchat"
            && (m.pending || m.failed)
            && m.id.starts_with("pending-")
            && !loaded
                .iter()
                .any(|x| x.id == m.id || (x.mine && !m.cli_id.is_empty() && x.cli_id == m.cli_id))
        {
            loaded.push(m.clone());
        }
    }
}

fn collect_unresolved_group_sender_uids(s: &mut AppStore, gtid: &str) -> Vec<String> {
    let mut need = Vec::new();
    let mut seen = HashSet::new();
    let mut seeded_local = false;
    for m in &s.messages {
        if m.mine {
            continue;
        }
        let uid = m.sender_uid.trim();
        if uid.is_empty() || uid == "0" || !seen.insert(uid.to_string()) {
            continue;
        }
        let idx_hit = s.group_member_index.get_by_uid(uid).cloned();
        let mini_hit = api::cached_user_mini(uid);
        let has_resolved_name = idx_hit
            .as_ref()
            .is_some_and(|gm| !api::looks_unresolved_uid_name(&gm.name, uid))
            || mini_hit
                .as_ref()
                .is_some_and(|u| !api::looks_unresolved_uid_name(&u.name, uid));
        let has_av = idx_hit.as_ref().is_some_and(|gm| !gm.avatar.is_empty())
            || mini_hit.as_ref().is_some_and(|u| !u.avatar.is_empty());
        if has_resolved_name && has_av {
            continue;
        }
        // Kiểm tra nhanh danh bạ bạn bè / hội thoại 1-1 đã có sẵn trong RAM để seed tức thì
        // vào `user_mini_cache` (TUYỆT ĐỐI không `.push()` người gửi lịch sử vào `group_info.members`,
        // tránh bơm người đã rời nhóm hoặc `globalId` trùng thành dòng thừa `17 -> 19`).
        let friend_meta = s
            .friends
            .iter()
            .find(|f| f.uid == uid)
            .map(|f| (f.name.clone(), f.avatar.clone()))
            .or_else(|| {
                s.threads
                    .iter()
                    .find(|t| !t.group && !t.oa && !t.cloud && t.id == uid)
                    .map(|t| (t.name.clone(), t.avatar.clone()))
            });
        if let Some((fnm, fav)) = friend_meta {
            api::seed_user_mini(uid, "", &fnm, &fav);
            if let Some(mm) = s
                .group_info
                .members
                .iter_mut()
                .find(|mm| mm.uid == uid || (!mm.global.is_empty() && mm.global == uid))
            {
                if mm.avatar.is_empty() && !fav.is_empty() {
                    mm.avatar = fav.clone();
                    seeded_local = true;
                }
                if api::looks_unresolved_uid_name(&mm.name, uid)
                    && !api::looks_unresolved_uid_name(&fnm, uid)
                {
                    mm.name = fnm.clone();
                    seeded_local = true;
                }
            }
            if !api::looks_unresolved_uid_name(&fnm, uid) && !fav.is_empty() {
                continue;
            }
        }
        need.push(uid.to_string());
    }
    if seeded_local {
        let updated = s.group_info.clone();
        s.set_group_info(updated.clone());
        s.cache_group_info(gtid.to_string(), updated);
    }
    need
}

fn spawn_hydrate_group_senders(
    store: Entity<AppStore>,
    gtid: String,
    sess_gen: u64,
    missing_senders: Vec<String>,
    cx: &mut AsyncApp,
) {
    if missing_senders.is_empty() {
        return;
    }
    cx.spawn(async move |cx: &mut AsyncApp| {
        let fetched = spawn_bg(async move { api::resolve_user_profiles_batch(missing_senders).await })
            .await
            .unwrap_or_default();
        if fetched.is_empty() {
            return;
        }
        store.update(cx, |s, cx| {
            if !s.logged_in || s.session_gen != sess_gen {
                return;
            }
            if s.active.as_deref() == Some(gtid.as_str()) {
                let mut updated = s.group_info.clone();
                let mut group_changed = false;
                for (uid, u) in &fetched {
                    if let Some(mm) = updated
                        .members
                        .iter_mut()
                        .find(|mm| mm.uid == *uid || (!mm.global.is_empty() && mm.global == *uid))
                    {
                        if mm.avatar.is_empty() && !u.avatar.is_empty() {
                            mm.avatar = u.avatar.clone();
                            group_changed = true;
                        }
                        if api::looks_unresolved_uid_name(&mm.name, uid)
                            && !api::looks_unresolved_uid_name(&u.name, uid)
                        {
                            mm.name = u.name.clone();
                            group_changed = true;
                        }
                    }
                }
                for m in &mut s.messages {
                    if !m.mine && !m.sender_uid.is_empty() {
                        if let Some(u) = fetched.get(m.sender_uid.trim()) {
                            if !api::looks_unresolved_uid_name(&u.name, &m.sender_uid)
                                && api::looks_unresolved_uid_name(&m.sender, &m.sender_uid)
                            {
                                m.sender = u.name.clone();
                            }
                        }
                    }
                }
                if group_changed {
                    s.set_group_info(updated.clone());
                    s.cache_group_info(gtid.clone(), updated);
                }
                if !s.has_newer {
                    api::update_thread_msg_cache(&gtid, &s.messages);
                }
                cx.notify();
            } else if let Some(mut cached) = s.group_info_cache.get(&gtid).cloned() {
                let mut group_changed = false;
                for (uid, u) in &fetched {
                    if let Some(mm) = cached
                        .members
                        .iter_mut()
                        .find(|mm| mm.uid == *uid || (!mm.global.is_empty() && mm.global == *uid))
                    {
                        if mm.avatar.is_empty() && !u.avatar.is_empty() {
                            mm.avatar = u.avatar.clone();
                            group_changed = true;
                        }
                        if api::looks_unresolved_uid_name(&mm.name, uid)
                            && !api::looks_unresolved_uid_name(&u.name, uid)
                        {
                            mm.name = u.name.clone();
                            group_changed = true;
                        }
                    }
                }
                if group_changed {
                    s.cache_group_info(gtid.clone(), cached);
                }
            }
        });
    })
    .detach();
}

pub fn load_chat(store: Entity<AppStore>, tid: String, cx: &mut App) {
    load_chat_with_seq(store, tid, None, cx);
}

fn load_chat_with_seq(
    store: Entity<AppStore>,
    tid: String,
    pre_seq: Option<u64>,
    cx: &mut App,
) {
    cx.spawn(async move |cx: &mut AsyncApp| {
        load_chat_async_inner(store, tid, pre_seq, cx).await;
    })
    .detach();
}

pub fn load_chat_now(store: Entity<AppStore>, tid: String, cx: &mut App) {
    load_chat(store, tid, cx);
}

pub async fn load_chat_async(store: Entity<AppStore>, tid: String, cx: &mut AsyncApp) {
    load_chat_async_inner(store, tid, None, cx).await;
}

async fn load_chat_async_inner(
    store: Entity<AppStore>,
    tid: String,
    pre_seq: Option<u64>,
    cx: &mut AsyncApp,
) {
    let init = store.update(cx, |s, cx| {
        if !s.logged_in || s.active.as_deref() != Some(tid.as_str()) {
            return None;
        }
        let seq = match pre_seq {
            Some(ps) => ps,
            None => {
                let next = s.chat_seq.wrapping_add(1);
                s.chat_seq = next;
                next
            }
        };
        s.unread_below = 0;
        s.chat_search_open = false;
        s.chat_search_q.clear();
        s.chat_search_hits.clear();
        s.chat_search_idx = 0;

        let mut had_local = false;
        let was_empty = s.messages.is_empty();
        // Nếu người dùng vừa nhảy tới cửa sổ lịch sử cũ (`s.has_newer == true` hoặc `s.chat_seq != seq`),
        // không ghi đè cửa sổ tin nhắn đã nhảy. Chỉ kiểm RAM cache trên luồng UI, miss sẽ đọc SQLite ở nền ngay sau đây.
        if s.chat_seq == seq && !s.has_newer {
            if let Some(mut local) = api::history_cached_only(&tid) {
                dedupe_messages(&mut local);
                had_local = !local.is_empty();
                let already_hydrated = had_local && s.messages == local;
                if !already_hydrated {
                    apply_loaded_messages(s, &tid, local, was_empty, cx);
                }
            }
        } else {
            had_local = !s.messages.is_empty();
        }

        let is_group = s
            .threads
            .iter()
            .find(|t| t.id == tid)
            .map(|t| t.group)
            .unwrap_or(false);

        s.loading_chat = !had_local;
        s.typing_until = 0;

        let cleared_unread = clear_unread_in_store(s, &tid);
        cx.notify();
        Some((s.session_gen, seq, had_local, is_group, cleared_unread))
    });
    let Some((sess_gen, seq, mut had_local, is_group, cleared_unread)) = init else {
        return;
    };

    // 1b) Nếu miss RAM cache: nạp SQLite cục bộ ngay trên luồng nền (< 2-5ms, không chặn UI thread!)
    if !had_local {
        let tid_bg = tid.clone();
        let local_res = spawn_bg(async move { api::history_local_fresh_async(&tid_bg).await })
            .await
            .unwrap_or_else(|e| Err(e.to_string()));
        had_local = store.update(cx, |s, cx| {
            if !s.logged_in
                || s.session_gen != sess_gen
                || s.active.as_deref() != Some(tid.as_str())
                || s.chat_seq != seq
                || s.has_newer
            {
                return !s.messages.is_empty();
            }
            match local_res {
                Ok(mut local) => {
                    dedupe_messages(&mut local);
                    let got = !local.is_empty();
                    if let Some(oldest_ts) = local.first().map(|m| m.ts).filter(|&t| t > 0) {
                        api::prewarm_older(tid.clone(), oldest_ts);
                    }
                    if got {
                        apply_loaded_messages(s, &tid, local, true, cx);
                    }
                    s.loading_chat = !got && is_group;
                    cx.notify();
                    got
                }
                Err(e) => {
                    s.loading_chat = false;
                    s.show_toast(e, true, cx);
                    false
                }
            }
        });
    }

    // 2a) Tin ghim
    {
        let store_pin = store.clone();
        let ptid = tid.clone();
        cx.spawn(async move |cx: &mut AsyncApp| {
            let ptid_bg = ptid.clone();
            let pins = spawn_bg(async move { api::pinned(&ptid_bg).await })
                .await
                .unwrap_or_default();
            store_pin.update(cx, |s, cx| {
                if s.logged_in
                    && s.session_gen == sess_gen
                    && s.active.as_deref() == Some(ptid.as_str())
                {
                    s.pinned = pins;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    // 2b) Đồng bộ nhóm (/api/group/history) + xin reaction cũ (WS 610/611)
    {
        let store_sync = store.clone();
        let stid = tid.clone();
        cx.spawn(async move |cx: &mut AsyncApp| {
            let stid_bg = stid.clone();
            let res = spawn_bg(async move { api::sync_history_remote(&stid_bg).await }).await;
            store_sync.update(cx, |s, cx| {
                if !s.logged_in
                    || s.session_gen != sess_gen
                    || s.active.as_deref() != Some(stid.as_str())
                {
                    return;
                }
                if s.chat_seq == seq && !s.has_newer {
                    if let Ok(Ok(Some(mut fresh))) = res {
                        dedupe_messages(&mut fresh);
                        if s.messages != fresh {
                            apply_loaded_messages(s, &stid, fresh, !had_local && !s.has_newer, cx);
                        }
                    }
                }
                s.loading_chat = false;
                cx.notify();
            });
        })
        .detach();
    }

    // 2c) Sĩ số + danh sách thành viên nhóm (luôn sync & cache theo group_id, tự retry 1 lần nếu trống,
    // đồng thời batch-resolve mọi `sender_uid` trong tin nhắn nhóm — kể cả thành viên ngoài 100 người đầu!).
    if is_group {
        let store_grp = store.clone();
        let gtid = tid.clone();
        cx.spawn(async move |cx: &mut AsyncApp| {
            let gtid_bg = gtid.clone();
            let (mut g, fresh_res) = spawn_bg(async move {
                let mut g = api::group_info(&gtid_bg).await;
                if g.members.is_empty() {
                    tokio::time::sleep(Duration::from_millis(900)).await;
                    let retry = api::group_info(&gtid_bg).await;
                    if !retry.members.is_empty() || retry.total > g.total {
                        g = retry;
                    }
                }
                let fresh = api::history_local_fresh_async(&gtid_bg).await;
                (g, fresh)
            })
            .await
            .unwrap_or_else(|_| (api::GroupInfo::default(), Err(String::new())));

            let has_data = !g.id.is_empty() || !g.members.is_empty() || g.total > 0;
            let missing_senders: Vec<String> = store_grp.update(cx, |s, cx| {
                if !s.logged_in || s.session_gen != sess_gen {
                    return Vec::new();
                }
                if has_data {
                    // Nếu lần trả về này không có members nhưng cache cũ có, giữ members cũ.
                    if g.members.is_empty() {
                        if let Some(prev) = s.group_info_cache.get(&gtid) {
                            if !prev.members.is_empty() {
                                g.members = prev.members.clone();
                                if g.member_avatars.is_empty() {
                                    g.member_avatars = prev.member_avatars.clone();
                                }
                            }
                        }
                    }
                    // Nạp toàn bộ member (name, avatar) vào `user_mini_cache` để các khung chat/nhóm
                    // dùng chung thành viên hiển thị avatar ngay từ frame đầu (triệt tiêu flicker).
                    for mm in &g.members {
                        api::seed_user_mini(&mm.uid, &mm.global, &mm.name, &mm.avatar);
                    }
                    s.cache_group_info(gtid.clone(), g.clone());
                    // Đồng bộ avatar/member_avatars/total lên danh sách thread sidebar một cách ổn định
                    // (không ghi đè xáo trộn `member_avatars` đang hiển thị trừ khi đang trống hoặc thêm mới).
                    if let Some(th) = s.threads.iter_mut().find(|t| t.id == gtid) {
                        if !g.name.trim().is_empty() && th.name != g.name {
                            th.name = g.name.clone();
                        }
                        if !g.avatar.trim().is_empty() && th.avatar != g.avatar {
                            th.avatar = g.avatar.clone();
                        }
                        if !g.member_avatars.is_empty()
                            && (th.member_avatars.is_empty()
                                || (th.avatar.is_empty()
                                    && g.member_avatars.len() > th.member_avatars.len()))
                        {
                            th.member_avatars = g.member_avatars.clone();
                        }
                        if g.total > 0 {
                            th.member = g.total;
                        }
                    }
                }
                if s.active.as_deref() == Some(gtid.as_str()) {
                    if has_data {
                        s.group_name_draft = g.name.clone();
                        s.set_group_info(g.clone());
                    }
                    if s.chat_seq == seq && !s.has_newer {
                        if let Ok(mut fresh) = fresh_res {
                            dedupe_messages(&mut fresh);
                            if !fresh.is_empty() && s.messages != fresh {
                                apply_loaded_messages(s, &gtid, fresh, false, cx);
                            }
                        }
                    }
                    let missing = collect_unresolved_group_sender_uids(s, &gtid);
                    cx.notify();
                    missing
                } else {
                    Vec::new()
                }
            });

            spawn_hydrate_group_senders(store_grp, gtid, sess_gen, missing_senders, cx);
        })
        .detach();
    }

    // 2d) Persist clear unread cục bộ + báo server mark_seen ở nền
    let mtid = tid.clone();
    spawn_bg(async move {
        if cleared_unread {
            api::clear_unread_local(&mtid).await;
        }
        let _ = api::mark_seen(&mtid).await;
    });
}

/// Làm mới nhanh (< 2ms) danh sách tin nhắn từ SQLite sau khi gửi/sửa/xoá/thu hồi/nhận event.
pub fn reload_chat(store: Entity<AppStore>, tid: String, cx: &mut App) {
    cx.spawn(async move |cx: &mut AsyncApp| {
        reload_chat_async(store, tid, cx).await;
    })
    .detach();
}

pub async fn reload_chat_async(store: Entity<AppStore>, tid: String, cx: &mut AsyncApp) {
    api::invalidate_thread_msg_cache(&tid);
    let (is_active, sess_gen) = cx.update(|cx| {
        let s = store.read(cx);
        (
            s.logged_in && s.active.as_deref() == Some(tid.as_str()),
            s.session_gen,
        )
    });
    if !is_active {
        return;
    }
    let tid_bg = tid.clone();
    let Ok(Ok(fresh)) =
        spawn_bg(async move { api::history_local_fresh_async(&tid_bg).await }).await
    else {
        return;
    };
    let should_reload_info = store.update(cx, |s, cx| {
        if s.logged_in
            && s.session_gen == sess_gen
            && s.active.as_deref() == Some(tid.as_str())
        {
            apply_loaded_messages(s, &tid, fresh, true, cx);
            s.show_info
        } else {
            false
        }
    });
    if should_reload_info {
        cx.update(|cx| load_info_now(store, cx));
    }
}

pub(crate) fn clear_unread_in_store(store: &mut AppStore, tid: &str) -> bool {
    let mut changed = false;
    for t in store.threads.iter_mut() {
        if t.id == tid {
            if t.unread != 0 {
                t.unread = 0;
                changed = true;
            }
            if t.last_reaction.is_some() {
                t.last_reaction = None;
                changed = true;
            }
        }
    }
    if store.unread_mentions.remove(tid) {
        changed = true;
    }
    if store.mark_thread_notifs_read(tid) {
        changed = true;
    }
    if changed {
        store.sync_unread_badge();
    }
    changed
}

pub fn clear_unread(store: Entity<AppStore>, tid: &str, cx: &mut App) {
    let changed = store.update(cx, |s, cx| {
        let c = clear_unread_in_store(s, tid);
        if c {
            cx.notify();
        }
        c
    });
    if changed && !tid.is_empty() {
        let tid2 = tid.to_string();
        spawn_bg(async move {
            api::clear_unread_local(&tid2).await;
        });
    }
}

/// Đánh dấu đã đọc ngay cho hội thoại đang mở.
pub fn mark_active_read_now(store: Entity<AppStore>, cx: &mut App) {
    let Some(tid) = store.read(cx).active.clone() else {
        return;
    };
    let need_clear = {
        let s = store.read(cx);
        s.threads
            .iter()
            .find(|t| t.id == tid)
            .map(|t| t.unread > 0 || t.last_reaction.is_some())
            .unwrap_or(false)
            || s.unread_below > 0
    };
    if !need_clear {
        return;
    }
    store.update(cx, |s, cx| {
        s.unread_below = 0;
        clear_unread_in_store(s, &tid);
        cx.notify();
    });
    spawn_bg(async move {
        api::clear_unread_local(&tid).await;
        let _ = api::mark_seen(&tid).await;
    });
}

pub(crate) fn sync_thread_preview_in_store(
    store: &mut AppStore,
    tid: &str,
    text: &str,
    ts: i64,
) -> bool {
    let mut changed = false;
    let mut need_sort = false;
    for t in store.threads.iter_mut() {
        if t.id != tid {
            continue;
        }
        if ts > t.last_ts {
            t.last_ts = ts;
            if !is_weak_preview(text) || is_weak_preview(&t.last) {
                t.last = text.to_string();
            }
            changed = true;
            need_sort = true;
        } else if ts == t.last_ts && is_weak_preview(&t.last) && !is_weak_preview(text) {
            t.last = text.to_string();
            changed = true;
        }
    }
    if need_sort {
        api::sort_threads(&mut store.threads);
    }
    changed
}

pub fn sync_thread_preview(store: Entity<AppStore>, tid: &str, text: &str, ts: i64, cx: &mut App) {
    store.update(cx, |s, cx| {
        if sync_thread_preview_in_store(s, tid, text, ts) {
            cx.notify();
        }
    });
}

/// Nạp panel Thông tin hội thoại (ảnh/file/link từ SQLite tức thì, tách riêng HTTP ghim/nhắc hẹn/nhóm).
pub fn load_info_now(store: Entity<AppStore>, cx: &mut App) {
    let (sess_gen, tid, is_group) = {
        let s = store.read(cx);
        if !s.logged_in {
            return;
        }
        let Some(tid) = s.active.clone() else {
            return;
        };
        let is_group = s
            .threads
            .iter()
            .find(|t| t.id == tid)
            .map(|t| t.group)
            .unwrap_or(false);
        (s.session_gen, tid, is_group)
    };
    // 1) Kho Ảnh/Video/Tệp/Liên kết đọc thẳng SQLite ở nền — hiện ngay trong ~5-15ms,
    //    không phải chờ các request HTTP `pinned`/`reminders`/`group_info`.
    {
        let store_m = store.clone();
        let tid_m = tid.clone();
        cx.spawn(async move |cx: &mut AsyncApp| {
            let tid_bg = tid_m.clone();
            let Ok(media) = spawn_bg(async move { api::media(&tid_bg).await }).await else {
                return;
            };
            store_m.update(cx, |s, cx| {
                if !s.logged_in || s.session_gen != sess_gen {
                    return;
                }
                if s.active.as_deref() == Some(tid_m.as_str()) {
                    s.media = media;
                    cx.notify();
                }
            });
        })
        .detach();
    }
    // 2) Ghim, nhắc hẹn và thông tin nhóm (HTTP mạng).
    cx.spawn(async move |cx: &mut AsyncApp| {
        let tid_bg = tid.clone();
        let Ok((pins, reminders, mut group)) = spawn_bg(async move {
            tokio::join!(
                api::pinned(&tid_bg),
                api::reminders(&tid_bg),
                async {
                    if is_group {
                        api::group_info(&tid_bg).await
                    } else {
                        api::GroupInfo::default()
                    }
                }
            )
        })
        .await
        else {
            return;
        };
        store.update(cx, |s, cx| {
            if !s.logged_in || s.session_gen != sess_gen {
                return;
            }
            if s.active.as_deref() == Some(tid.as_str()) {
                s.pinned = pins;
                s.reminders = reminders;
                if is_group {
                    let has_data =
                        !group.id.is_empty() || !group.members.is_empty() || group.total > 0;
                    if has_data {
                        if group.members.is_empty() {
                            if let Some(prev) = s.group_info_cache.get(&tid) {
                                if !prev.members.is_empty() {
                                    group.members = prev.members.clone();
                                }
                            }
                        }
                        s.group_name_draft = group.name.clone();
                        s.cache_group_info(tid.clone(), group.clone());
                        s.set_group_info(group);
                    }
                } else {
                    s.set_group_info(group);
                }
                cx.notify();
            }
        });
    })
    .detach();
}

/// Nạp thêm trang tin cũ hơn khi cuộn lên đỉnh khung chat.
pub fn load_older(store: Entity<AppStore>, cx: &mut App) {
    let params = store.update(cx, |s, cx| {
        if !s.logged_in || !s.has_older || s.load_older_busy || s.loading_chat {
            return None;
        }
        let tid = s.active.clone()?;
        let oldest = s.messages.first().map(|m| m.ts).unwrap_or(0);
        if oldest <= 0 {
            s.has_older = false;
            cx.notify();
            return None;
        }
        s.load_older_busy = true;
        s.load_older_tid = Some(tid.clone());
        cx.notify();
        let is_group = s.threads.iter().any(|t| t.id == tid && t.group);
        Some((s.session_gen, s.chat_seq, tid, oldest, is_group))
    });
    let Some((sess_gen, chat_seq, tid, oldest, is_group)) = params else {
        return;
    };
    cx.spawn(async move |cx: &mut AsyncApp| {
        let tid_bg = tid.clone();
        let older_res = spawn_bg(async move { api::history_before(&tid_bg, oldest).await }).await;
        let missing_senders = store.update(cx, |s, cx| {
            if s.load_older_tid.as_deref() == Some(tid.as_str()) {
                s.load_older_busy = false;
                s.load_older_tid = None;
            }
            if !s.logged_in
                || s.session_gen != sess_gen
                || s.chat_seq != chat_seq
                || s.active.as_deref() != Some(tid.as_str())
            {
                cx.notify();
                return Vec::new();
            }
            match older_res {
                Ok(Ok(list)) if list.is_empty() => {
                    s.has_older = false;
                    let msg = i18n::t(s.lang(), "Đã hết tin cũ hơn", "No older messages");
                    s.show_toast(msg, false, cx);
                }
                Ok(Ok(list)) => {
                    let count = list.len();
                    let mut merged = s.messages.clone();
                    merged.extend(list);
                    dedupe_messages(&mut merged);
                    merged.sort_by_key(|m| m.ts);
                    s.has_older = count >= api::OLDER_PAGE_LIMIT;
                    s.messages = merged;
                }
                Ok(Err(e)) => s.show_toast(e, true, cx),
                Err(e) => s.show_toast(e.to_string(), true, cx),
            }
            let missing = if is_group {
                collect_unresolved_group_sender_uids(s, &tid)
            } else {
                Vec::new()
            };
            cx.notify();
            missing
        });
        spawn_hydrate_group_senders(store, tid, sess_gen, missing_senders, cx);
    })
    .detach();
}

/// Nạp thêm trang tin mới hơn khi cuộn xuống đáy từ cửa sổ lịch sử tìm kiếm (`has_newer == true`).
pub fn load_newer(store: Entity<AppStore>, cx: &mut App) {
    let params = store.update(cx, |s, cx| {
        if !s.logged_in || !s.has_newer || s.load_newer_busy || s.loading_chat {
            return None;
        }
        let tid = s.active.clone()?;
        let newest_ts = s.messages.last().map(|m| m.ts).unwrap_or(0);
        if newest_ts <= 0 {
            return None;
        }
        s.load_newer_busy = true;
        s.load_newer_tid = Some(tid.clone());
        cx.notify();
        let is_group = s.threads.iter().any(|t| t.id == tid && t.group);
        Some((s.session_gen, s.chat_seq, tid, newest_ts, is_group))
    });
    let Some((sess_gen, chat_seq, tid, newest_ts, is_group)) = params else {
        return;
    };
    cx.spawn(async move |cx: &mut AsyncApp| {
        let tid_bg = tid.clone();
        let newer_res = spawn_bg(async move { api::history_newer(&tid_bg, newest_ts).await }).await;
        let missing_senders = store.update(cx, |s, cx| {
            if s.load_newer_tid.as_deref() == Some(tid.as_str()) {
                s.load_newer_busy = false;
                s.load_newer_tid = None;
            }
            if !s.logged_in
                || s.session_gen != sess_gen
                || s.chat_seq != chat_seq
                || s.active.as_deref() != Some(tid.as_str())
            {
                cx.notify();
                return Vec::new();
            }
            match newer_res {
                Ok(Ok(list)) => {
                    let returned_count = list.len();
                    if !list.is_empty() {
                        s.messages.extend(list);
                        dedupe_messages(&mut s.messages);
                        s.messages.sort_by_key(|m| m.ts);
                    }
                    if returned_count < api::OLDER_PAGE_LIMIT {
                        s.has_newer = false;
                        api::update_thread_msg_cache(&tid, &s.messages);
                    }
                    if s.messages.len() > MSG_WINDOW_MAX {
                        let excess = s.messages.len() - MSG_WINDOW_MAX;
                        s.messages.drain(0..excess);
                        s.has_older = true;
                    }
                }
                Ok(Err(e)) => s.show_toast(e, true, cx),
                Err(e) => s.show_toast(e.to_string(), true, cx),
            }
            let missing = if is_group {
                collect_unresolved_group_sender_uids(s, &tid)
            } else {
                Vec::new()
            };
            cx.notify();
            missing
        });
        spawn_hydrate_group_senders(store, tid, sess_gen, missing_senders, cx);
    })
    .detach();
}

// ---------------------------------------------------------------------------
// Gửi tin nhắn, typing, đính kèm, clipboard
// ---------------------------------------------------------------------------

pub fn typing_ping(store: Entity<AppStore>, cx: &mut App) {
    let Some(tid) = store.read(cx).active.clone() else {
        return;
    };
    spawn_bg(async move {
        api::typing(&tid).await;
    });
}

pub fn send_text_now(store: Entity<AppStore>, cx: &mut App) {
    if store.read(cx).is_active_group_send_locked() {
        return;
    }
    let (pending, draft, rich_styles) = {
        let s = store.read(cx);
        (
            s.pending_attachments.clone(),
            s.draft.clone(),
            s.rich_styles_json.clone(),
        )
    };
    if !pending.is_empty() {
        store.update(cx, |s, cx| {
            s.clear_active_draft();
            cx.emit(AppEvent::ComposerSetDraft(String::new()));
            cx.notify();
        });
        send_pending_with_caption(store, pending, draft.trim().to_string(), cx);
        return;
    }
    if draft.trim().is_empty() {
        return;
    }
    send_text_payload(store, draft, rich_styles, cx);
}

/// Đưa danh sách ảnh/tệp vào thanh preview phía trên ô soạn tin (tối đa 10 mục).
pub fn queue_pending_files(store: Entity<AppStore>, paths: Vec<String>, cx: &mut App) {
    if paths.is_empty() || store.read(cx).is_active_group_send_locked() {
        return;
    }
    store.update(cx, |s, cx| {
        let mut added = 0usize;
        let mut skipped_dirs = 0usize;
        for path in paths {
            if s.pending_attachments.len() >= 10 {
                let msg = i18n::t(
                    s.lang(),
                    "Tối đa 10 ảnh/tệp trong một lượt gửi",
                    "Maximum 10 photos/files per send",
                );
                s.show_toast(msg, false, cx);
                break;
            }
            if s.pending_attachments.iter().any(|x| x.path == path) {
                continue;
            }
            let p = Path::new(&path);
            if p.is_dir() {
                skipped_dirs += 1;
                continue;
            }
            let name = p
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("image.png")
                .to_string();
            let is_img = is_image_path(&path);
            let preview_url = if is_img { path.clone() } else { String::new() };
            s.pending_attachments.push(PendingAttachment {
                path,
                name,
                preview_url,
                is_image: is_img,
            });
            added += 1;
        }
        if added > 0 {
            s.sync_active_draft(now_ms());
            cx.emit(AppEvent::FocusComposer);
            cx.notify();
        }
        if skipped_dirs > 0 {
            let msg = i18n::t(
                s.lang(),
                "Không hỗ trợ kéo-thả thư mục, vui lòng chọn tệp hoặc nén thành .zip",
                "Folders cannot be dropped directly — please select files or zip the folder",
            );
            s.show_toast(msg, true, cx);
        }
    });
}

pub fn remove_pending_attachment(store: Entity<AppStore>, path: &str, cx: &mut App) {
    store.update(cx, |s, cx| {
        let before = s.pending_attachments.len();
        s.pending_attachments.retain(|x| x.path != path);
        if s.pending_attachments.len() != before {
            s.sync_active_draft(now_ms());
            cx.notify();
        }
    });
}

pub fn clear_pending_attachments(store: Entity<AppStore>, cx: &mut App) {
    store.update(cx, |s, cx| {
        if !s.pending_attachments.is_empty() {
            s.pending_attachments.clear();
            s.sync_active_draft(now_ms());
            cx.notify();
        }
    });
}

pub fn send_pending_with_caption(
    store: Entity<AppStore>,
    items: Vec<PendingAttachment>,
    caption: String,
    cx: &mut App,
) {
    let Some(tid) = store.read(cx).active.clone() else {
        return;
    };
    if items.is_empty() {
        return;
    }
    let last_img_idx = items.iter().rposition(|x| x.is_image);
    // Wire protocol Zalo (zca-js đối chiếu #82): chỉ TẤM ảnh DUY NHẤT mới được
    // đặt caption vào `desc` của `photo_original/send`. Với album (≥2 ảnh) hoặc
    // kèm tệp, server render `desc` trên ảnh như trích dẫn/mention của ảnh cuối
    // và cắt ngắn — caption phải gửi riêng bằng tin nhắn text (nhánh fallback
    // bên dưới), `desc` để rỗng trên mọi ảnh.
    let can_be_desc = total_single_image(items.as_slice());
    let groupable_total = items
        .iter()
        .filter(|x| x.is_image && zalo_app::media::is_groupable_image_path(&x.path))
        .count();
    let group_layout_id = if groupable_total > 1 {
        now_ms().to_string()
    } else {
        String::new()
    };
    let total = items.len();
    store.update(cx, |s, cx| {
        let lang = s.lang();
        let msg = if total == 1 {
            i18n::t(lang, "Đang gửi ảnh…", "Sending photo…").to_string()
        } else if lang.is_en() {
            format!("Sending {total} photos/files…")
        } else {
            format!("Đang gửi {total} ảnh/tệp…")
        };
        s.show_toast(msg, false, cx);
    });

    let sess_gen = store.read(cx).session_gen;
    let (done_tx, mut done_rx) = tokio::sync::mpsc::unbounded_channel::<(Result<(), String>, bool)>();
    let cancel_flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let cancel_bg = cancel_flag.clone();
    let tid_bg = tid.clone();
    let caption_bg = caption.clone();
    let _worker = spawn_bg(async move {
        let mut jobs: Vec<(String, String, Option<api::PhotoGroupMeta>, bool)> =
            Vec::with_capacity(items.len());
        let mut img_pos = 0usize;
        for (i, item) in items.into_iter().enumerate() {
            let cap_attached = can_be_desc && !caption_bg.is_empty() && last_img_idx == Some(i);
            let cap = if cap_attached {
                caption_bg.clone()
            } else {
                String::new()
            };
            let pg = if groupable_total > 1
                && item.is_image
                && zalo_app::media::is_groupable_image_path(&item.path)
            {
                let meta = api::PhotoGroupMeta {
                    group_layout_id: group_layout_id.clone(),
                    id_in_group: img_pos,
                    total_item_in_group: groupable_total,
                };
                img_pos += 1;
                Some(meta)
            } else {
                None
            };
            jobs.push((item.path, cap, pg, cap_attached));
        }
        // Album ảnh phải gửi tuần tự để giữ đúng thứ tự `idInGroup`; tệp thường gửi song song tối đa 3 luồng.
        if groupable_total > 1 || jobs.len() <= 1 {
            for (path, cap, pg, cap_attached) in jobs {
                if cancel_bg.load(std::sync::atomic::Ordering::Relaxed) {
                    break;
                }
                let res = api::send_file_with_options(&tid_bg, &path, &cap, pg.as_ref()).await;
                let _ = done_tx.send((res, cap_attached));
            }
        } else {
            let sem = std::sync::Arc::new(tokio::sync::Semaphore::new(3));
            let mut handles = Vec::with_capacity(jobs.len());
            for (path, cap, pg, cap_attached) in jobs {
                let sem = sem.clone();
                let tid_i = tid_bg.clone();
                let tx_i = done_tx.clone();
                let cancel_i = cancel_bg.clone();
                handles.push(tokio::spawn(async move {
                    let _permit = sem.acquire_owned().await;
                    if cancel_i.load(std::sync::atomic::Ordering::Relaxed) {
                        return;
                    }
                    let res = api::send_file_with_options(&tid_i, &path, &cap, pg.as_ref()).await;
                    let _ = tx_i.send((res, cap_attached));
                }));
            }
            for h in handles {
                if let Err(e) = h.await {
                    let _ = done_tx.send((Err(format!("lỗi tác vụ gửi tệp: {e}")), false));
                }
            }
        }
    });

    cx.spawn(async move |cx: &mut AsyncApp| {
        let mut sent = 0usize;
        let mut caption_attached = false;
        while let Some(first) = done_rx.recv().await {
            let mut batch = vec![first];
            while let Ok(more) = done_rx.try_recv() {
                batch.push(more);
            }
            let still_valid = store.read_with(cx, |s, _| s.logged_in && s.session_gen == sess_gen);
            if !still_valid {
                cancel_flag.store(true, std::sync::atomic::Ordering::Relaxed);
                return;
            }
            let mut batch_ok = false;
            for (res, cap_attached) in batch {
                match res {
                    Ok(()) => {
                        if cap_attached {
                            caption_attached = true;
                        }
                        sent += 1;
                        batch_ok = true;
                    }
                    Err(err) => {
                        store.update(cx, |s, cx| s.show_toast(err, true, cx));
                    }
                }
            }
            if batch_ok {
                reload_chat_async(store.clone(), tid.clone(), cx).await;
            }
        }
        let still_valid = store.read_with(cx, |s, _| s.logged_in && s.session_gen == sess_gen);
        if !still_valid {
            cancel_flag.store(true, std::sync::atomic::Ordering::Relaxed);
            return;
        }
        if !caption.is_empty() && !caption_attached {
            // Gửi caption vào đúng `tid` ban đầu, tuyệt đối không đọc `s.active` nếu người dùng đã chuyển hội thoại.
            let text = message_code::wire_text(caption.trim());
            // #0111: caption >2000 UTF-16 phải tách chuỗi tin nối tiếp như text
            // thường (#0099) — gửi nguyên caption một lần sẽ bị server từ chối.
            let mut caption_sent = 0usize;
            for chunk in split_wire_text_chunks(&text) {
                let tid_cap = tid.clone();
                let res = spawn_bg(async move {
                    api::send_text(&tid_cap, &chunk).await
                })
                .await
                .unwrap_or_else(|e| Err(e.to_string()));
                if let Err(err) = res {
                    store.update(cx, |s, cx| {
                        if s.logged_in && s.session_gen == sess_gen {
                            s.show_toast(err, true, cx);
                        }
                    });
                    break;
                }
                caption_sent += 1;
                // Người dùng đăng xuất/đổi tài khoản giữa chuỗi → dừng gửi phần còn lại.
                if !store.read_with(cx, |s, _| s.logged_in && s.session_gen == sess_gen) {
                    break;
                }
            }
            if caption_sent > 0 {
                sent += caption_sent;
                reload_chat_async(store.clone(), tid.clone(), cx).await;
            }
        }
        if sent > 0 {
            load_threads_async(store, cx).await;
        }
    })
    .detach();
}

/// #82: chỉ 1 tấm ảnh duy nhất (không tệp, không album ≥2 ảnh) mới được phép
/// đặt caption vào `desc` của `photo_original/send`. Còn lại caption phải gửi
/// riêng bằng tin nhắn text (wire rule của Zalo gốc).
fn total_single_image(items: &[PendingAttachment]) -> bool {
    items.len() == 1 && items.first().is_some_and(|x| x.is_image)
}

/// Giới hạn ký tự (UTF-16 code unit) của một tin nhắn text theo client Zalo
/// (`2000` — đối chiếu zca-js/openzca; vượt quá server từ chối hoặc payload
/// textProperties phình to). Tin dài hơn được tách thành chuỗi tin nối tiếp
/// với `styles[]`/mentions rebase offset, đúng hành vi Zalo gốc (#0099).
pub(crate) const WIRE_TEXT_LIMIT_UTF16: usize = 2000;

/// Độ dài UTF-16 của một dải byte trong `&str`.
fn utf16_len_of(s: &str) -> usize {
    s.chars().map(char::len_utf16).sum()
}

/// Chuyển chỉ mục UTF-16 sang chỉ mục byte (biên ký tự gần nhất <= idx).
fn utf16_to_byte_idx(text: &str, utf16_idx: usize) -> usize {
    let mut u = 0usize;
    for (bi, ch) in text.char_indices() {
        if u >= utf16_idx {
            return bi;
        }
        u += ch.len_utf16();
        if u > utf16_idx {
            // idx rơi giữa surrogate pair: lùi về biên trước ký tự này.
            return bi;
        }
    }
    text.len()
}

/// `true` nếu offset UTF-16 trùng đúng biên ký tự (không nằm giữa cặp surrogate).
fn utf16_offset_is_boundary(text: &str, cut: usize) -> bool {
    let mut u = 0usize;
    for ch in text.chars() {
        if u == cut {
            return true;
        }
        if u > cut {
            return false;
        }
        u += ch.len_utf16();
    }
    u == cut
}

/// Trích (pos/len hoặc start/len) của mảng span dạng `{pos?, start?, len, ...}`.
fn span_bounds(v: &serde_json::Value, pos_key: &str) -> Option<(usize, usize)> {
    let o = v.as_object()?;
    let start = match (o.get(pos_key), o.get("start")) {
        (Some(p), _) => p.as_u64()?,
        (None, Some(s)) => s.as_u64()?,
        _ => return None,
    };
    let len = o.get("len")?.as_u64()?;
    Some((start as usize, len as usize))
}

/// Lập kế hoạch cắt: trả về dải (utf16_start, utf16_end) mỗi tin con.
/// Không cắt giữa surrogate pair; nếu biên cắt xuyên một mention span thì
/// lùi về đầu span (hoặc vượt qua cuối span nếu span nằm ngay đầu chunk).
fn plan_wire_chunks(
    text: &str,
    mentions: Option<&serde_json::Value>,
    limit: usize,
) -> Vec<(usize, usize)> {
    let total = utf16_len_of(text);
    if total <= limit {
        return vec![(0, total)];
    }
    let spans: Vec<(usize, usize)> = mentions
        .and_then(|m| m.as_array())
        .map(|arr| arr.iter().filter_map(|v| span_bounds(v, "pos")).collect())
        .unwrap_or_default();
    let mut cuts: Vec<usize> = vec![0];
    let mut cur = 0usize;
    while cur + limit < total {
        let mut cut = cur + limit;
        while cut > cur + 1 && !utf16_offset_is_boundary(text, cut) {
            cut -= 1;
        }
        // Không cắt xuyên mention span.
        if let Some(&(ms, ml)) = spans.iter().find(|&&(s, l)| s < cut && cut < s + l) {
            if ms > cur + 1 {
                cut = ms;
            } else {
                cut = ms + ml;
            }
        }
        cuts.push(cut);
        cur = cut;
    }
    cuts.push(total);
    cuts.windows(2).map(|w| (w[0], w[1])).collect()
}

/// Cắt text thuần (không styles/mentions) thành chuỗi tin con ≤ `WIRE_TEXT_LIMIT_UTF16`
/// — dùng cho caption album fallback (#0111) và các call site không rebase span.
fn split_wire_text_chunks(text: &str) -> Vec<String> {
    plan_wire_chunks(text, None, WIRE_TEXT_LIMIT_UTF16)
        .into_iter()
        .filter_map(|(cs, ce)| {
            let b0 = utf16_to_byte_idx(text, cs);
            let b1 = utf16_to_byte_idx(text, ce);
            (b0 < b1).then(|| text[b0..b1].to_string())
        })
        .collect()
}

/// Tách `styles` (start/len) sang dải chunk: style cắt ngang biên được clamp
/// và rebase về offset của từng tin con (định dạng tiếp tục sang tin kế tiếp).
fn split_spans_start_len(
    styles: Option<&serde_json::Value>,
    chunks: &[(usize, usize)],
) -> Vec<Option<serde_json::Value>> {
    chunks
        .iter()
        .map(|&(cs, ce)| {
            let arr = styles?.as_array()?;
            let mut out = Vec::new();
            for st in arr {
                let Some((ss, sl)) = span_bounds(st, "start") else { continue };
                let se = ss + sl;
                if se <= cs || ss >= ce {
                    continue;
                }
                let mut st2 = st.clone();
                if let Some(o) = st2.as_object_mut() {
                    o.insert("start".into(), serde_json::json!(ss.max(cs) - cs));
                    o.insert("len".into(), serde_json::json!(se.min(ce) - ss.max(cs)));
                }
                out.push(st2);
            }
            if out.is_empty() {
                None
            } else {
                Some(serde_json::Value::Array(out))
            }
        })
        .collect()
}

/// Tách `mentions` (pos/len) tương tự styles.
fn split_spans_pos_len(
    mentions: Option<&serde_json::Value>,
    chunks: &[(usize, usize)],
) -> Vec<Option<serde_json::Value>> {
    chunks
        .iter()
        .map(|&(cs, ce)| {
            let arr = mentions?.as_array()?;
            let mut out = Vec::new();
            for mn in arr {
                let Some((ms, ml)) = span_bounds(mn, "pos") else { continue };
                let me = ms + ml;
                if me <= cs || ms >= ce {
                    continue;
                }
                let mut mn2 = mn.clone();
                if let Some(o) = mn2.as_object_mut() {
                    o.insert("pos".into(), serde_json::json!(ms.max(cs) - cs));
                    o.insert("len".into(), serde_json::json!(me.min(ce) - ms.max(cs)));
                }
                out.push(mn2);
            }
            if out.is_empty() {
                None
            } else {
                Some(serde_json::Value::Array(out))
            }
        })
        .collect()
}

/// Dấu thời gian ngắn gọn cho tên thư mục cụm tải xuống: `1412-153045` (ngày-giờ).
fn chrono_like_stamp() -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    // Local date qua chrono? Không có chrono — dùng OffsefromUnix: cộng TZ không đáng tin.
    // Dùng UTC đơn giản: đủ phân biệt các cụm tải trong ngày.
    let days = now / 86_400;
    let secs_of_day = now % 86_400;
    // Công thức ngày từ epoch (số ngày → d/m/y, proleptic Gregorian).
    let (y, m, d) = civil_from_days(days as i64);
    let hh = secs_of_day / 3600;
    let mm = (secs_of_day % 3600) / 60;
    let ss = secs_of_day % 60;
    format!("{y:04}{m:02}{d:02}-{hh:02}{mm:02}{ss:02}")
}

/// Ngày dân dụng từ số ngày kể từ 1970-01-01 (thuật toán Howard Hinnant).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

pub fn send_text_payload(
    store: Entity<AppStore>,
    raw_text: String,
    explicit_styles: Option<Value>,
    cx: &mut App,
) {
    let trimmed = raw_text
        .trim_matches(|c| c == '\u{200B}' || c == '\r')
        .to_string();
    if trimmed.trim().is_empty() {
        return;
    }

    let prepared = store.update(cx, |s, cx| {
        if s.is_active_group_send_locked() {
            return None;
        }
        let tid = s.active.clone()?;
        let (compiled_text, rich_styles) = if let Some(st) =
            explicit_styles.filter(|v| v.as_array().is_some_and(|a| !a.is_empty()))
        {
            let active_fmt = s.composer_fmt.clone();
            if !active_fmt.line_lists.is_empty() {
                active_fmt.compile_for_send(&trimmed)
            } else {
                (trimmed.clone(), Some(st))
            }
        } else {
            let active_fmt = s.composer_fmt.clone();
            let fmt_enabled = s.composer_fmt_open || active_fmt.has_any();
            if fmt_enabled {
                compile_rich_draft(&trimmed, &active_fmt)
            } else {
                (trimmed.trim().to_string(), None)
            }
        };

        let text = if rich_styles.is_some() {
            compiled_text
        } else {
            message_code::wire_text(&compiled_text)
        };

        s.draft.clear();
        s.composer_fmt.clear_content();
        s.rich_styles_json = None;
        s.sync_active_draft(now_ms());
        s.sticker_open = false;
        cx.emit(AppEvent::ComposerSetDraft(String::new()));

        let reply = s.reply_to.take();
        let is_group = s.threads.iter().any(|t| t.id == tid && t.group);

        let quote = reply.map(|m| {
            let from_uid = resolve_msg_owner_uid_for_protocol(s, &tid, is_group, &m)
                .unwrap_or_else(|| "0".to_string());
            let attach = m.attachment.as_ref().map(|a| {
                json!({
                    "title": a.title,
                    "href": if !a.href.is_empty() { &a.href } else { &a.url },
                    "thumb": a.thumb,
                    "description": a.detail,
                })
                .to_string()
            });
            let mut q = json!({
                "fromUid": from_uid,
                "ownerId": from_uid,
                "owner": if m.mine { "Bạn" } else { m.sender.as_str() },
                "fromD": if m.mine { "Bạn" } else { m.sender.as_str() },
                "msgId": m.id,
                "globalMsgId": m.id,
                "cliMsgId": m.cli_id,
                "cliMsgType": m.kind,
                "msg": m.text,
                "ts": m.ts,
            });
            if let Some(att) = attach {
                q["attach"] = Value::String(att);
            }
            q
        });

        // #0109: đang xem cache cũ (`has_newer`) thì nạp cache mới TRƯỚC khi tính
        // `base_ts` — tin lạc quan phải luôn nằm sau tin mới nhất của cache vừa nạp.
        if s.has_newer {
            s.has_newer = false;
            if let Some(mut local) = api::history_cached_only(&tid) {
                dedupe_messages(&mut local);
                s.has_older = local.len() >= INITIAL_CHAT_LIMIT;
                s.messages = local;
            }
        }

        // Kẹp `ts` lạc quan luôn >= `max_ts + 1` của danh sách hiện tại để lệch đồng hồ máy tính
        // so với server Zalo KHÔNG BAO GIỜ đẩy tin vừa gửi lên trên tin cũ rồi nhảy thứ tự khi echo về.
        let max_existing_ts = s.messages.iter().map(|m| m.ts).max().unwrap_or(0);
        let base_ts = now_ms().max(max_existing_ts.saturating_add(1));
        let mentions = if is_group {
            let members = if s.group_info.id == tid {
                s.group_info.members.as_slice()
            } else {
                &[]
            };
            build_group_mentions_json(&text, members)
        } else {
            None
        };

        // #0099: text dài hơn giới hạn client Zalo (2000 UTF-16) → tách thành chuỗi
        // tin nối tiếp với styles/mentions rebase offset (quote chỉ đính tin đầu).
        let wire_chunks = plan_wire_chunks(&text, mentions.as_ref(), WIRE_TEXT_LIMIT_UTF16);
        let chunk_styles = split_spans_start_len(rich_styles.as_ref(), &wire_chunks);
        let chunk_mentions = split_spans_pos_len(mentions.as_ref(), &wire_chunks);
        let mut pending_chain: Vec<(String, Arc<api::PendingText>)> =
            Vec::with_capacity(wire_chunks.len());
        for (ci, &(cs, ce)) in wire_chunks.iter().enumerate() {
            let ts = base_ts.saturating_add(ci as i64);
            let chunk_text = {
                let b0 = utf16_to_byte_idx(&text, cs);
                let b1 = utf16_to_byte_idx(&text, ce);
                text[b0..b1].to_string()
            };
            if chunk_text.is_empty() {
                continue;
            }
            let pending_id = format!("pending-{ts}");
            let chunk_styles_val = chunk_styles.get(ci).cloned().flatten();
            let chunk_mentions_val = chunk_mentions.get(ci).cloned().flatten();
            let chunk_quote = if ci == 0 { quote.clone() } else { None };
            let opt_quote_meta = chunk_quote
                .as_ref()
                .and_then(|q| api::parse_quote_meta(&json!({ "quote": q })));
            let text_props_str = chunk_styles_val
                .as_ref()
                .map(|st| json!({ "styles": st, "ver": 0 }).to_string());
            let opt_raw = match (chunk_quote.as_ref(), text_props_str.as_ref()) {
                (Some(q), Some(tp)) => json!({
                    "action": "rtf",
                    "title": chunk_text,
                    "text": chunk_text,
                    "params": tp,
                    "quote": q
                })
                .to_string(),
                (None, Some(tp)) => json!({
                    "action": "rtf",
                    "title": chunk_text,
                    "text": chunk_text,
                    "params": tp
                })
                .to_string(),
                (Some(q), None) => json!({ "text": chunk_text, "quote": q }).to_string(),
                (None, None) => String::new(),
            };
            let opt_rtf = if opt_raw.is_empty() {
                None
            } else {
                zalo_app::rtf::parse_rtf(&opt_raw)
            };

            let pending = Arc::new(api::PendingText {
                client_id: ts,
                thread_id: tid.clone(),
                session_gen: api::current_session_gen(),
                quote: chunk_quote,
                mentions: chunk_mentions_val,
                styles: chunk_styles_val,
            });
            s.messages.push(api::Message {
                id: pending_id,
                cli_id: ts.to_string(),
                retry_text: Some(pending.clone()),
                text: chunk_text.clone(),
                ts,
                mine: true,
                kind: "webchat".into(),
                raw: opt_raw,
                quote: opt_quote_meta,
                rtf: opt_rtf,
                pending: true,
                ..Default::default()
            });
            pending_chain.push((chunk_text, pending));
        }
        // Luôn sort: kể cả 1 chunk, cache mới nạp ở trên (`has_newer`) có thể chứa
        // tin ts lớn hơn `base_ts` cũ → không sort sẽ chèn tin lạc quan vào giữa.
        s.messages.sort_by_key(|m| m.ts);
        s.bump_messages_rev();
        s.scroll_seq = s.scroll_seq.saturating_add(1);
        s.at_bottom = true;
        cx.emit(AppEvent::ScrollChatBottom);
        if let Some((last_text, _)) = pending_chain.last() {
            sync_thread_preview_in_store(s, &tid, last_text, base_ts);
        }
        cx.notify();

        Some((s.session_gen, pending_chain))
    });

    let Some((sess_gen, pending_chain)) = prepared else {
        return;
    };

    let stop_tid = pending_chain
        .first()
        .map(|(_, p)| p.thread_id.clone())
        .unwrap_or_default();
    if !stop_tid.is_empty() {
        spawn_bg(async move {
            api::typing_stop(&stop_tid).await;
        });
    }
    dispatch_text_chain(store, sess_gen, pending_chain, cx);
}

fn begin_retry(m: &mut api::Message, tid: &str, session_gen: u64) -> Option<Arc<api::PendingText>> {
    let pending = m.retry_text.as_ref()?;
    if !m.mine
        || !m.failed
        || m.pending
        || pending.thread_id != tid
        || pending.session_gen != session_gen
    {
        return None;
    }
    m.pending = true;
    m.failed = false;
    Some(pending.clone())
}

pub fn retry_text(store: Entity<AppStore>, id: &str, cx: &mut App) {
    let job = store.update(cx, |s, cx| {
        if !s.logged_in || s.is_active_group_send_locked() {
            return None;
        }
        let tid = s.active.as_deref()?;
        let m = s.messages.iter_mut().find(|m| m.id == id)?;
        let pending = begin_retry(m, tid, api::current_session_gen())?;
        let text = m.text.clone();
        s.bump_messages_rev();
        cx.notify();
        Some((s.session_gen, text, pending))
    });
    if let Some((sess_gen, text, pending)) = job {
        dispatch_text(store, sess_gen, text, pending, cx);
    }
}

fn dispatch_text(
    store: Entity<AppStore>,
    sess_gen: u64,
    text: String,
    pending: Arc<api::PendingText>,
    cx: &mut App,
) {
    dispatch_text_chain(store, sess_gen, vec![(text, pending)], cx);
}

/// Gửi tuần tự (đúng thứ tự) một chuỗi tin — dùng cho tin thường và tin dài
/// tách chunk (#0099): chunk i hoàn thành (hoặc thất bại) mới tới chunk i+1,
/// tránh server nhận lệch thứ tự do HTTP song song.
fn dispatch_text_chain(
    store: Entity<AppStore>,
    sess_gen: u64,
    chain: Vec<(String, Arc<api::PendingText>)>,
    cx: &mut App,
) {
    cx.spawn(async move |cx: &mut AsyncApp| {
        for (text, pending) in chain {
            settle_text_send(&store, sess_gen, text, pending, cx).await;
        }
    })
    .detach();
}

async fn settle_text_send(
    store: &Entity<AppStore>,
    sess_gen: u64,
    text: String,
    pending: Arc<api::PendingText>,
    cx: &mut AsyncApp,
) {
    let tid = pending.thread_id.clone();
    let pending_id = format!("pending-{}", pending.client_id);
    let sent_res = spawn_bg(async move { api::send_pending_text(&text, &pending).await })
        .await
        .unwrap_or_else(|e| Err(e.to_string()));

    store.update(cx, |s, cx| {
        if !s.logged_in || s.session_gen != sess_gen {
            return;
        }
        if matches!(sent_res, Ok((_, true))) {
            let msg = i18n::t(
                s.lang(),
                "Không gửi được trích dẫn, đã gửi text",
                "Could not send quote, sent text only",
            );
            s.show_toast(msg, true, cx);
        }
        match sent_res {
            Ok((mid, without_quote)) => {
                if s.active.as_deref() == Some(tid.as_str()) {
                    // Echo có thể về trước phản hồi gửi: lấy giờ máy chủ của bản đó.
                    let echo_ts = (!mid.is_empty())
                        .then(|| s.messages.iter().find(|m| m.id == mid).map(|m| m.ts))
                        .flatten();
                    if let Some(m) = s.messages.iter_mut().find(|m| m.id == pending_id) {
                        if let Some(ts) = echo_ts {
                            m.ts = ts;
                        }
                        m.id = if mid.is_empty() {
                            m.cli_id.clone()
                        } else {
                            mid
                        };
                        m.retry_text = None;
                        if without_quote {
                            m.quote = None;
                            if let Ok(Value::Object(mut raw)) = serde_json::from_str(&m.raw) {
                                raw.remove("quote");
                                m.raw = Value::Object(raw).to_string();
                            }
                        }
                        m.pending = false;
                        m.failed = false;
                    }
                    dedupe_messages(&mut s.messages);
                    s.messages.sort_by_key(|m| m.ts);
                    s.bump_messages_rev();
                    if !s.has_newer {
                        api::update_thread_msg_cache(&tid, &s.messages);
                    } else {
                        api::invalidate_thread_msg_cache(&tid);
                    }
                } else {
                    api::invalidate_thread_msg_cache(&tid);
                }
            }
            Err(e) => {
                if s.active.as_deref() == Some(tid.as_str()) {
                    // Lịch sử hoặc WS đã xác nhận thì bỏ qua lỗi HTTP đến muộn.
                    let Some(m) = s
                        .messages
                        .iter_mut()
                        .find(|m| m.id == pending_id && m.pending)
                    else {
                        return;
                    };
                    m.pending = false;
                    m.failed = true;
                    s.bump_messages_rev();
                }
                s.show_toast(e, true, cx);
            }
        }
        cx.notify();
    });
}

pub fn pick_file(store: Entity<AppStore>, cx: &mut App) {
    let (sess_gen, tid_opt, lang) = {
        let s = store.read(cx);
        if !s.logged_in || s.is_active_group_send_locked() {
            return;
        }
        (s.session_gen, s.active.clone(), s.lang())
    };
    let Some(tid) = tid_opt else {
        return;
    };
    let title = i18n::t(lang, "Chọn tệp để gửi", "Choose files to send").to_string();
    cx.spawn(async move |cx: &mut AsyncApp| {
        let mut paths = spawn_bg(async move { pick_files_native(&title, false, true).await })
            .await
            .unwrap_or_default();
        paths.truncate(50);
        if paths.is_empty() {
            return;
        }
        let still_valid = store.read_with(cx, |s, _| {
            s.logged_in && s.session_gen == sess_gen && s.active.as_deref() == Some(tid.as_str())
        });
        if still_valid {
            cx.update(|cx| send_files_now(store, paths, cx));
        }
    })
    .detach();
}

/// Chọn một thư mục, nén ở nền rồi gửi đúng chuẩn tin nhắn thư mục Zalo PC (`fType = 2`, `fdata`),
/// đồng thời nhớ đường dẫn thư mục gốc trên máy để bấm mở trực tiếp không cần giải nén lại.
pub fn pick_folder_and_send(store: Entity<AppStore>, cx: &mut App) {
    static FOLDER_TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let (sess_gen, tid_opt) = {
        let s = store.read(cx);
        if !s.logged_in || s.is_active_group_send_locked() {
            return;
        }
        (s.session_gen, s.active.clone())
    };
    let Some(tid) = tid_opt else {
        return;
    };
    let lang = store.read(cx).lang();
    let title = i18n::t(lang, "Chọn thư mục để gửi", "Choose a folder to send").to_string();
    cx.spawn(async move |cx: &mut AsyncApp| {
        let picked = spawn_bg(async move { pick_folder_native(&title, None).await })
            .await
            .ok()
            .flatten();
        let Some(dir) = picked else {
            return;
        };
        let still_valid = store.read_with(cx, |s, _| s.logged_in && s.session_gen == sess_gen);
        if !still_valid {
            return;
        }
        let folder_label = Path::new(&dir)
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        cx.update(|cx| {
            store.update(cx, |s, cx| {
                if !s.logged_in || s.session_gen != sess_gen {
                    return;
                }
                let msg = if s.lang().is_en() {
                    format!("Preparing folder {folder_label}…")
                } else {
                    format!("Đang chuẩn bị thư mục {folder_label}…")
                };
                s.show_toast(msg, false, cx);
            });
        });
        let out_root = api::paste_dir();
        let dir_for_zip = dir.clone();
        let seq = FOLDER_TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let zipped = spawn_bg(async move {
            tokio::task::spawn_blocking(move || {
                crate::app::folder_zip::cleanup_stale(&out_root, Duration::from_secs(24 * 3600));
                let out_dir = out_root.join(format!("folder-{}-{seq}", now_ms()));
                crate::app::folder_zip::zip_folder(Path::new(&dir_for_zip), &out_dir)
            })
            .await
            .map_err(|e| e.to_string())
            .and_then(|r| r.map_err(|e| e.to_string()))
        })
        .await
        .unwrap_or_else(|e| Err(e.to_string()));

        let zipped = match zipped {
            Ok(z) => z,
            Err(e) => {
                store.update(cx, |s, cx| {
                    if s.logged_in && s.session_gen == sess_gen {
                        s.show_toast(e, true, cx);
                    }
                });
                return;
            }
        };

        let zip_parent = zipped.zip_path.parent().map(Path::to_path_buf);
        // Bắt buộc kiểm tra lại phiên đăng nhập TRƯỚC KHI gửi mạng để không bao giờ gửi nhầm tài khoản.
        let still_valid = store.read_with(cx, |s, _| s.logged_in && s.session_gen == sess_gen);
        if !still_valid {
            if let Some(parent) = zip_parent {
                drop(spawn_bg(async move {
                    let _ = tokio::fs::remove_dir_all(parent).await;
                }));
            }
            return;
        }

        let tid_bg = tid.clone();
        let zip_path_str = zipped.zip_path.to_string_lossy().into_owned();
        let meta = api::FolderSendMeta {
            total_files: zipped.total_files,
            image_count: zipped.image_count,
            source_dir: Some(std::path::PathBuf::from(&dir)),
        };
        let send_res = spawn_bg(async move {
            let res = api::send_folder(&tid_bg, &zip_path_str, &meta).await;
            // Dọn tệp zip tạm ngay sau khi tải lên xong (đã lưu đường dẫn thư mục gốc trong `local_files`).
            if let Some(parent) = zip_parent {
                let _ = tokio::fs::remove_dir_all(parent).await;
            }
            res
        })
        .await
        .unwrap_or_else(|e| Err(e.to_string()));

        let ok = store.update(cx, |s, cx| {
            if !s.logged_in || s.session_gen != sess_gen {
                return false;
            }
            match send_res {
                Ok(()) => {
                    let msg = i18n::t(s.lang(), "Đã gửi thư mục", "Folder sent");
                    s.show_toast(msg, false, cx);
                    true
                }
                Err(e) => {
                    s.show_toast(e, true, cx);
                    false
                }
            }
        });
        if ok {
            reload_chat_async(store.clone(), tid, cx).await;
            load_threads_async(store, cx).await;
        }
    })
    .detach();
}

/// Mở hộp thoại "Gửi danh thiếp" cho hội thoại đang mở.
pub fn open_send_card(store: Entity<AppStore>, cx: &mut App) {
    let need_load_friends = store.update(cx, |s, cx| {
        if !s.logged_in || s.active.is_none() || s.is_active_group_send_locked() {
            return false;
        }
        s.close_popovers();
        s.send_card_open = true;
        let empty = s.friends.is_empty() && !s.friends_loading;
        cx.notify();
        empty
    });
    if need_load_friends {
        crate::app::social_actions::load_contacts_now(store, cx);
    }
}

/// Gửi danh thiếp của `contact_uid` vào hội thoại đang mở (tuỳ chọn kèm `phone`, chạy nền, báo kết quả bằng toast).
pub fn send_contact_card_now(
    store: Entity<AppStore>,
    contact_uid: String,
    phone: Option<String>,
    cx: &mut App,
) {
    let (sess_gen, tid) = {
        let s = store.read(cx);
        match (s.logged_in, s.active.clone()) {
            (true, Some(tid)) if !s.is_active_group_send_locked() => (s.session_gen, tid),
            _ => return,
        }
    };
    cx.spawn(async move |cx: &mut AsyncApp| {
        let tid_bg = tid.clone();
        let res = spawn_bg(async move {
            api::send_contact_card(&tid_bg, &contact_uid, phone.as_deref()).await
        })
        .await
        .unwrap_or_else(|e| Err(e.to_string()));
        let sent = res.is_ok();
        let valid = store.update(cx, |s, cx| {
            if !s.logged_in || s.session_gen != sess_gen {
                return false;
            }
            match res {
                Ok(()) => {
                    let msg = i18n::t(s.lang(), "Đã gửi danh thiếp", "Contact card sent");
                    s.show_toast(msg, false, cx);
                }
                Err(e) => s.show_toast(e, true, cx),
            }
            true
        });
        if valid && sent {
            reload_chat_async(store.clone(), tid, cx).await;
            load_threads_async(store, cx).await;
        }
    })
    .detach();
}

pub fn pick_image(store: Entity<AppStore>, cx: &mut App) {
    if store.read(cx).is_active_group_send_locked() {
        return;
    }
    let lang = store.read(cx).lang();
    let title = i18n::t(
        lang,
        "Chọn ảnh để gửi (tối đa 10)",
        "Choose photos to send (up to 10)",
    )
    .to_string();
    cx.spawn(async move |cx: &mut AsyncApp| {
        let mut paths = spawn_bg(async move { pick_files_native(&title, true, true).await })
            .await
            .unwrap_or_default();
        paths.truncate(10);
        if !paths.is_empty() {
            cx.update(|cx| queue_pending_files(store, paths, cx));
        }
    })
    .detach();
}

/// Gửi nhanh biểu tượng Like 👍 khi ô soạn tin trống.
pub fn send_quick_like(store: Entity<AppStore>, cx: &mut App) {
    send_text_payload(store, "👍".to_string(), None, cx);
}

/// Đọc ảnh hoặc danh sách tệp từ clipboard và đưa vào thanh đính kèm preview.
pub fn paste_clipboard_media(store: Entity<AppStore>, explicit: bool, cx: &mut App) {
    let target_tid = {
        let s = store.read(cx);
        if s.is_active_group_send_locked() {
            return;
        }
        let Some(tid) = s.active.clone() else {
            return;
        };
        tid
    };
    cx.spawn(async move |cx: &mut AsyncApp| {
        let res = spawn_bg(async move {
            tokio::task::spawn_blocking(read_clipboard_media)
                .await
                .ok()
                .flatten()
        })
        .await
        .ok()
        .flatten();
        match res {
            Some(paths) if !paths.is_empty() => {
                cx.update(|cx| {
                    if store.read(cx).active.as_deref() == Some(target_tid.as_str()) {
                        queue_pending_files(store, paths, cx);
                    }
                });
            }
            _ => {
                if explicit {
                    store.update(cx, |s, cx| {
                        let msg = i18n::t(
                            s.lang(),
                            "Clipboard hiện không có ảnh hoặc tệp để dán",
                            "Clipboard has no image or file to paste",
                        );
                        s.show_toast(msg, false, cx);
                    });
                }
            }
        }
    })
    .detach();
}

pub fn send_files_now(store: Entity<AppStore>, paths: Vec<String>, cx: &mut App) {
    let (sess_gen, tid_opt) = {
        let s = store.read(cx);
        if !s.logged_in || s.is_active_group_send_locked() {
            return;
        }
        (s.session_gen, s.active.clone())
    };
    let Some(tid) = tid_opt else {
        return;
    };
    if paths.is_empty() {
        return;
    }
    let total = paths.len();
    store.update(cx, |s, cx| {
        let lang = s.lang();
        let msg = if total == 1 {
            i18n::t(lang, "Đang gửi tệp…", "Sending file…").to_string()
        } else if lang.is_en() {
            format!("Sending {total} files…")
        } else {
            format!("Đang gửi {total} tệp…")
        };
        s.show_toast(msg, false, cx);
    });
    let groupable_total = paths
        .iter()
        .filter(|p| zalo_app::media::is_groupable_image_path(p))
        .count();
    let group_layout_id = if groupable_total > 1 {
        now_ms().to_string()
    } else {
        String::new()
    };

    let (done_tx, mut done_rx) = tokio::sync::mpsc::unbounded_channel::<Result<(), String>>();
    let cancel_flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let cancel_bg = cancel_flag.clone();
    let tid_bg = tid.clone();
    let _worker = spawn_bg(async move {
        let mut jobs: Vec<(String, Option<api::PhotoGroupMeta>)> = Vec::with_capacity(paths.len());
        let mut img_pos = 0usize;
        for path in paths {
            let pg = if groupable_total > 1 && zalo_app::media::is_groupable_image_path(&path) {
                let meta = api::PhotoGroupMeta {
                    group_layout_id: group_layout_id.clone(),
                    id_in_group: img_pos,
                    total_item_in_group: groupable_total,
                };
                img_pos += 1;
                Some(meta)
            } else {
                None
            };
            jobs.push((path, pg));
        }
        // Tệp thường không thuộc album ảnh chạy song song tối đa 3 luồng để gửi nhiều tệp nhẹ gần như tức thì.
        if groupable_total > 1 || jobs.len() <= 1 {
            for (path, pg) in jobs {
                if cancel_bg.load(std::sync::atomic::Ordering::Relaxed) {
                    break;
                }
                let res = api::send_file_with_options(&tid_bg, &path, "", pg.as_ref()).await;
                let _ = done_tx.send(res);
            }
        } else {
            let sem = std::sync::Arc::new(tokio::sync::Semaphore::new(3));
            let mut handles = Vec::with_capacity(jobs.len());
            for (path, pg) in jobs {
                let sem = sem.clone();
                let tid_i = tid_bg.clone();
                let tx_i = done_tx.clone();
                let cancel_i = cancel_bg.clone();
                handles.push(tokio::spawn(async move {
                    let _permit = sem.acquire_owned().await;
                    if cancel_i.load(std::sync::atomic::Ordering::Relaxed) {
                        return;
                    }
                    let res = api::send_file_with_options(&tid_i, &path, "", pg.as_ref()).await;
                    let _ = tx_i.send(res);
                }));
            }
            for h in handles {
                if let Err(e) = h.await {
                    let _ = done_tx.send(Err(format!("lỗi tác vụ gửi tệp: {e}")));
                }
            }
        }
    });

    cx.spawn(async move |cx: &mut AsyncApp| {
        let mut sent = 0usize;
        let mut failed = 0usize;
        let mut last_err = String::new();
        while let Some(first) = done_rx.recv().await {
            let mut batch = vec![first];
            while let Ok(more) = done_rx.try_recv() {
                batch.push(more);
            }
            let still_valid = store.read_with(cx, |s, _| s.logged_in && s.session_gen == sess_gen);
            if !still_valid {
                cancel_flag.store(true, std::sync::atomic::Ordering::Relaxed);
                return;
            }
            let mut batch_ok = false;
            for res in batch {
                match res {
                    Ok(()) => {
                        sent += 1;
                        batch_ok = true;
                    }
                    Err(err) => {
                        failed += 1;
                        last_err = err;
                    }
                }
            }
            if batch_ok {
                reload_chat_async(store.clone(), tid.clone(), cx).await;
                if total > 1 && sent + failed < total {
                    store.update(cx, |s, cx| {
                        let msg = if s.lang().is_en() {
                            format!("Sending files ({sent}/{total})…")
                        } else {
                            format!("Đang gửi tệp ({sent}/{total})…")
                        };
                        s.show_toast(msg, false, cx);
                    });
                }
            } else if !last_err.is_empty() {
                let err_msg = last_err.clone();
                store.update(cx, |s, cx| s.show_toast(err_msg, true, cx));
            }
        }

        let valid = store.update(cx, |s, cx| {
            if !s.logged_in || s.session_gen != sess_gen {
                return false;
            }
            let lang = s.lang();
            if failed > 0 {
                let msg = if sent == 0 {
                    last_err
                } else if lang.is_en() {
                    format!("Sent {sent}/{total} files ({failed} failed): {last_err}")
                } else {
                    format!("Đã gửi {sent}/{total} tệp ({failed} lỗi): {last_err}")
                };
                s.show_toast(msg, true, cx);
            } else if sent > 0 {
                let msg = if sent == 1 && total == 1 {
                    i18n::t(lang, "Đã gửi tệp", "File sent").to_string()
                } else if lang.is_en() {
                    format!("Sent {sent}/{total} files")
                } else {
                    format!("Đã gửi {sent}/{total} tệp")
                };
                s.show_toast(msg, false, cx);
            }
            true
        });
        if valid && sent > 0 {
            load_threads_async(store, cx).await;
        }
    })
    .detach();
}

// ---------------------------------------------------------------------------
// Cảm xúc (Reactions) & thanh cảm xúc cá nhân
// ---------------------------------------------------------------------------

/// Bắn hiệu ứng tim / cảm xúc bay lên ngay trên bong bóng tin nhắn (tự tắt sau 950ms).
pub fn trigger_reaction_burst(
    store: Entity<AppStore>,
    msg_id: String,
    cli_id: String,
    icon: String,
    cx: &mut App,
) {
    let key = if !msg_id.is_empty() { msg_id } else { cli_id };
    if key.is_empty() || icon.is_empty() {
        return;
    }
    let spawned_seqs: Vec<u64> = store.update(cx, |s, cx| {
        // Đếm mật độ burst đang bay trên cùng tin: bấm/nhận liên tiếp nhanh → phun nhiều emoji sinh động hơn!
        let active_on_msg = s.heart_bursts.iter().filter(|(_, k, _)| k == &key).count();
        let now_seed = (now_ms() as u64) ^ s.burst_seq.wrapping_mul(0x9e37_79b9_7f4a_7c15);
        let base_count = if active_on_msg >= 4 {
            4 + (now_seed as usize % 3) // 4..6 hạt khi spam nhanh
        } else {
            2 + (now_seed as usize % 3) // 2..4 hạt cho 1 cú bấm/nhận lẻ
        };
        let mut seqs = Vec::with_capacity(base_count);
        for _ in 0..base_count {
            let seq = s.burst_seq.wrapping_add(1);
            s.burst_seq = seq;
            s.heart_bursts.push((seq, key.clone(), icon.clone()));
            seqs.push(seq);
        }
        if s.heart_bursts.len() > 36 {
            let drain = s.heart_bursts.len() - 36;
            s.heart_bursts.drain(0..drain);
        }
        cx.notify();
        seqs
    });
    cx.spawn(async move |cx: &mut AsyncApp| {
        cx.background_executor()
            .timer(Duration::from_millis(1220))
            .await;
        store.update(cx, |s, cx| {
            let before = s.heart_bursts.len();
            s.heart_bursts.retain(|(b, _, _)| !spawned_seqs.contains(b));
            if s.heart_bursts.len() != before {
                cx.notify();
            }
        });
    })
    .detach();
}

pub fn react_to(store: Entity<AppStore>, idx: usize, code: &str, cx: &mut App) {
    let code_owned = code.to_string();
    let prepared = store.update(cx, |s, cx| {
        if !s.logged_in {
            return None;
        }
        let m = msg_at(s, idx)?;
        let tid = s.active.clone()?;
        if !reaction::can_send_reaction(&m) {
            let msg = i18n::t(
                s.lang(),
                "Tin nhắn thiếu mã để thả cảm xúc",
                "Message is missing an ID to react",
            );
            s.show_toast(msg, true, cx);
            return None;
        }
        let uid = if !s.my_uid.trim().is_empty() {
            s.my_uid.clone()
        } else {
            s.me.uid.clone()
        };
        let target_id = if !m.id.is_empty() {
            m.id.clone()
        } else {
            m.cli_id.clone()
        };
        let now = now_ms();
        let norm_code = if code_owned.is_empty() {
            String::new()
        } else {
            reaction::norm_icon(&code_owned).to_string()
        };
        s.pending_own_reacts.retain(|(_, _, ts)| now - *ts < 10_000);
        s.pending_own_reacts
            .push((target_id.clone(), norm_code, now));

        let ev = reaction::ReactionEvent {
            thread_id: tid.as_str(),
            msg_id: target_id.as_str(),
            icon: code_owned.as_str(),
            uid: uid.as_str(),
            removed: code_owned.is_empty(),
        };
        if reaction::apply_reaction_active(Some(&tid), &mut s.messages, &ev) {
            s.bump_messages_rev();
            if !s.has_newer {
                api::update_thread_msg_cache(&tid, &s.messages);
            }
            cx.notify();
        }
        Some((s.session_gen, tid, m))
    });

    let Some((sess_gen, tid, m)) = prepared else {
        return;
    };
    if !code_owned.is_empty() {
        trigger_reaction_burst(
            store.clone(),
            m.id.clone(),
            m.cli_id.clone(),
            code_owned.clone(),
            cx,
        );
    }

    let before = m.clone();
    cx.spawn(async move |cx: &mut AsyncApp| {
        let tid_bg = tid.clone();
        let mid_bg = m.id.clone();
        let cid_bg = m.cli_id.clone();
        let code_bg = code_owned.clone();
        let res = spawn_bg(async move { api::react(&tid_bg, &mid_bg, &cid_bg, &code_bg).await })
            .await
            .unwrap_or_else(|e| Err(e.to_string()));
        match res {
            Ok(()) => {
                cx.background_executor().timer(Duration::from_secs(5)).await;
                let should_reload = cx.update(|cx| {
                    let s = store.read(cx);
                    if !s.logged_in
                        || s.session_gen != sess_gen
                        || s.active.as_deref() != Some(tid.as_str())
                    {
                        return false;
                    }
                    s.messages
                        .iter()
                        .find(|x| {
                            (!before.id.is_empty() && x.id == before.id)
                                || (!before.cli_id.is_empty() && x.cli_id == before.cli_id)
                        })
                        .map(|x| x.reactions == before.reactions)
                        .unwrap_or(false)
                });
                if should_reload {
                    reload_chat_async(store, tid, cx).await;
                }
            }
            Err(e) => {
                store.update(cx, |s, cx| {
                    if s.logged_in && s.session_gen == sess_gen {
                        s.show_toast(e, true, cx);
                    }
                });
            }
        }
    })
    .detach();
}

/// Click trái nút cảm xúc nhanh góc tin nhắn: thả/spam +1 cảm xúc mặc định.
pub fn spam_quick_reaction(store: Entity<AppStore>, idx: usize, cx: &mut App) {
    let code = {
        let c = store.read(cx).quick_react_code.clone();
        if c.trim().is_empty() {
            reaction::HEART.to_string()
        } else {
            c
        }
    };
    react_to(store, idx, &code, cx);
}

/// Chọn cảm xúc từ popup: vừa thả +1 cảm xúc đó, vừa đặt làm mặc định và lưu bền.
pub fn pick_reaction(store: Entity<AppStore>, idx: usize, code: &str, cx: &mut App) {
    let trimmed = code.trim();
    if !trimmed.is_empty() {
        let updated = system::window_state::update_settings(&json!({
            "quick_react_default": trimmed,
        }));
        store.update(cx, |s, cx| {
            s.quick_react_code = trimmed.to_string();
            s.shell_settings = updated;
            cx.notify();
        });
    }
    react_to(store, idx, code, cx);
}

/// Chỉ đổi cảm xúc mặc định để click spam nhanh (không thả reaction ngay).
pub fn set_quick_react_default_only(store: Entity<AppStore>, code: &str, cx: &mut App) {
    let trimmed = code.trim();
    if trimmed.is_empty() {
        return;
    }
    let updated = system::window_state::update_settings(&json!({
        "quick_react_default": trimmed,
    }));
    store.update(cx, |s, cx| {
        s.quick_react_code = trimmed.to_string();
        s.shell_settings = updated;
        cx.notify();
    });
}

/// Thêm hoặc xoá một cảm xúc khỏi thanh cá nhân (giữ 1..=8 icon).
pub fn toggle_personal_quick_react(store: Entity<AppStore>, code: &str, cx: &mut App) {
    let trimmed = code.trim();
    if trimmed.is_empty() {
        return;
    }
    let norm = reaction::norm_icon(trimmed);
    store.update(cx, |s, cx| {
        let mut bar = s.shell_settings.quick_react_bar.clone();
        if bar.is_empty() {
            bar = system::window_state::default_quick_react_bar();
        }
        if let Some(pos) = bar.iter().position(|x| reaction::norm_icon(x) == norm) {
            if bar.len() <= 1 {
                let msg = i18n::t(
                    s.lang(),
                    "Thanh cá nhân cần giữ lại ít nhất 1 cảm xúc",
                    "Keep at least 1 reaction on your bar",
                );
                s.show_toast(msg, false, cx);
                return;
            }
            bar.remove(pos);
        } else {
            if bar.len() >= 8 {
                let msg = i18n::t(
                    s.lang(),
                    "Thanh cá nhân tối đa 8 cảm xúc — hãy xoá bớt trước khi thêm",
                    "Maximum 8 reactions on your bar — remove one first",
                );
                s.show_toast(msg, false, cx);
                return;
            }
            bar.push(trimmed.to_string());
        }
        let updated = system::window_state::update_settings(&json!({
            "quick_react_bar": bar,
        }));
        s.shell_settings = updated;
        cx.notify();
    });
}

/// Đổi vị trí cảm xúc trên thanh cá nhân (`from_idx` -> `to_idx`).
pub fn reorder_personal_quick_react(
    store: Entity<AppStore>,
    from_idx: usize,
    to_idx: usize,
    cx: &mut App,
) {
    if from_idx == to_idx {
        return;
    }
    store.update(cx, |s, cx| {
        let mut bar = s.shell_settings.quick_react_bar.clone();
        if bar.is_empty() {
            bar = system::window_state::default_quick_react_bar();
        }
        if from_idx >= bar.len() || to_idx >= bar.len() {
            return;
        }
        let item = bar.remove(from_idx);
        bar.insert(to_idx, item);
        let updated = system::window_state::update_settings(&json!({
            "quick_react_bar": bar,
        }));
        s.shell_settings = updated;
        cx.notify();
    });
}

/// Khôi phục thanh cảm xúc cá nhân về 6 cảm xúc mặc định của Zalo.
pub fn reset_personal_quick_react(store: Entity<AppStore>, cx: &mut App) {
    let def = system::window_state::default_quick_react_bar();
    let updated = system::window_state::update_settings(&json!({
        "quick_react_bar": def,
        "quick_react_default": reaction::HEART,
    }));
    store.update(cx, |s, cx| {
        s.quick_react_code = reaction::HEART.to_string();
        s.shell_settings = updated;
        cx.notify();
    });
}

// ---------------------------------------------------------------------------
// Ghim, gắn sao, chọn nhiều, chuyển tiếp, thu hồi, xoá, Cloud, ẩn / thùng rác
// ---------------------------------------------------------------------------

pub fn pin_msg(store: Entity<AppStore>, idx: usize, cx: &mut App) {
    let prepared = store.update(cx, |s, cx| {
        if !s.logged_in {
            return None;
        }
        let m = msg_at(s, idx)?;
        let tid = s.active.clone()?;
        if m.id.is_empty() && m.cli_id.is_empty() {
            let msg = i18n::t(
                s.lang(),
                "Tin nhắn thiếu id để ghim",
                "Message is missing an ID to pin",
            );
            s.show_toast(msg, true, cx);
            return None;
        }
        let is_group = s.threads.iter().any(|t| t.id == tid && t.group);
        let Some(sender_uid) = resolve_msg_owner_uid_for_protocol(s, &tid, is_group, &m) else {
            let msg = i18n::t(
                s.lang(),
                "Không xác định được người gửi tin nhắn để ghim",
                "Cannot identify message sender to pin",
            );
            s.show_toast(msg, true, cx);
            return None;
        };
        let text = if m.text.trim().is_empty() {
            api::preview_text(&m)
        } else {
            m.text.clone()
        };
        let sender_name = if m.mine {
            s.me.name.clone()
        } else {
            m.sender.clone()
        };
        Some((
            s.session_gen,
            tid,
            m.id,
            m.cli_id,
            sender_uid,
            sender_name,
            text,
            m.kind,
        ))
    });
    let Some((sess_gen, tid, mid, cid, sender_uid, sender_name, text, msg_type)) = prepared else {
        return;
    };
    cx.spawn(async move |cx: &mut AsyncApp| {
        let tid_bg = tid.clone();
        let res = spawn_bg(async move {
            api::pin(
                &tid_bg,
                &mid,
                &cid,
                &sender_uid,
                &sender_name,
                &text,
                &msg_type,
            )
            .await
        })
        .await
        .unwrap_or_else(|e| Err(e.to_string()));
        match res {
            Ok(()) => {
                let tid_p = tid.clone();
                let pins = spawn_bg(async move { api::pinned(&tid_p).await })
                    .await
                    .unwrap_or_default();
                let valid = store.update(cx, |s, cx| {
                    if !s.logged_in || s.session_gen != sess_gen {
                        return false;
                    }
                    let msg = i18n::t(s.lang(), "Đã ghim tin nhắn", "Message pinned");
                    s.show_toast(msg, false, cx);
                    if s.active.as_deref() == Some(tid.as_str()) {
                        s.pinned = pins;
                        s.pinned_hidden = false;
                    }
                    cx.notify();
                    true
                });
                if valid {
                    reload_chat_async(store, tid, cx).await;
                }
            }
            Err(e) => {
                store.update(cx, |s, cx| {
                    if s.logged_in && s.session_gen == sess_gen {
                        s.show_toast(e, true, cx);
                    }
                });
            }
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
            Ok::<_, String>(api::pinned(&tid_bg).await)
        })
        .await
        .unwrap_or_else(|e| Err(e.to_string()));
        store.update(cx, |s, cx| {
            if !s.logged_in || s.session_gen != sess_gen {
                return;
            }
            match res {
                Ok(list) => {
                    let msg = i18n::t(s.lang(), "Đã bỏ ghim tin nhắn", "Message unpinned");
                    s.show_toast(msg, false, cx);
                    if s.active.as_deref() == Some(tid.as_str()) {
                        s.pinned = list;
                    }
                    cx.notify();
                }
                Err(e) => s.show_toast(e, true, cx),
            }
        });
    })
    .detach();
}

pub fn star_msg(store: Entity<AppStore>, idx: usize, cx: &mut App) {
    let prepared = store.update(cx, |s, cx| {
        if !s.logged_in {
            return None;
        }
        let m = msg_at(s, idx)?;
        let tid = s.active.clone()?;
        let prev = m.starred;
        if let Some(x) = s.messages.get_mut(idx) {
            x.starred = !prev;
        }
        if !s.has_newer {
            api::update_thread_msg_cache(&tid, &s.messages);
        }
        cx.notify();
        Some((s.session_gen, tid, m.id, m.cli_id, m.ts, m.text, prev))
    });
    let Some((sess_gen, tid, msg_id, cli_id, ts, text, prev)) = prepared else {
        return;
    };
    cx.spawn(async move |cx: &mut AsyncApp| {
        let tid_bg = tid.clone();
        let res = spawn_bg(async move {
            tokio::task::spawn_blocking(move || api::star(&tid_bg, ts, &text))
                .await
                .map_err(|e| e.to_string())?
        })
        .await
        .unwrap_or_else(|e| Err(e.to_string()));
        store.update(cx, |s, cx| {
            if !s.logged_in || s.session_gen != sess_gen {
                return;
            }
            match res {
                Ok(()) => {
                    if s.active.as_deref() == Some(tid.as_str()) && !s.has_newer {
                        api::update_thread_msg_cache(&tid, &s.messages);
                    } else {
                        api::invalidate_thread_msg_cache(&tid);
                    }
                }
                Err(e) => {
                    if s.active.as_deref() == Some(tid.as_str()) {
                        if let Some(pos) = find_msg_pos(&s.messages, &msg_id, &cli_id, ts) {
                            if let Some(x) = s.messages.get_mut(pos) {
                                x.starred = prev;
                            }
                        }
                        if !s.has_newer {
                            api::update_thread_msg_cache(&tid, &s.messages);
                        } else {
                            api::invalidate_thread_msg_cache(&tid);
                        }
                    } else {
                        api::invalidate_thread_msg_cache(&tid);
                    }
                    s.show_toast(e, true, cx);
                }
            }
        });
    })
    .detach();
}

pub fn enter_select_mode(store: Entity<AppStore>, idx: usize, cx: &mut App) {
    store.update(cx, |s, cx| {
        s.msg_menu = None;
        s.menu_more = false;
        s.select_mode = true;
        let is_group = s.active_thread().is_some_and(|t| t.group);
        let run = crate::ui::rows::media_run_for_idx(&s.messages, is_group, idx);
        for i in run {
            if !s.selected_msgs.contains(&i) {
                s.selected_msgs.push(i);
            }
        }
        s.selected_msgs.sort_unstable();
        cx.notify();
    });
}

pub fn toggle_select_msg(store: Entity<AppStore>, idx: usize, cx: &mut App) {
    store.update(cx, |s, cx| {
        let is_group = s.active_thread().is_some_and(|t| t.group);
        let run = crate::ui::rows::media_run_for_idx(&s.messages, is_group, idx);
        let all_selected = !run.is_empty() && run.iter().all(|i| s.selected_msgs.contains(i));
        if all_selected {
            s.selected_msgs.retain(|i| !run.contains(i));
        } else {
            for i in run {
                if !s.selected_msgs.contains(&i) {
                    s.selected_msgs.push(i);
                }
            }
            s.selected_msgs.sort_unstable();
        }
        cx.notify();
    });
}

pub fn exit_select_mode(store: Entity<AppStore>, cx: &mut App) {
    store.update(cx, |s, cx| {
        s.select_mode = false;
        s.selected_msgs.clear();
        cx.notify();
    });
}

pub fn copy_selected_msgs(store: Entity<AppStore>, cx: &mut App) {
    let joined = {
        let s = store.read(cx);
        if s.selected_msgs.is_empty() {
            return;
        }
        let lang = s.lang();
        let mut lines = Vec::new();
        for &idx in &s.selected_msgs {
            let Some(m) = s.messages.get(idx) else {
                continue;
            };
            let body = if m.text.trim().is_empty() {
                api::preview_text(m)
            } else {
                m.text.clone()
            };
            if !body.trim().is_empty() {
                let who = if m.mine {
                    i18n::t(lang, "Bạn", "You").to_string()
                } else if !m.sender.trim().is_empty() {
                    m.sender.clone()
                } else {
                    String::new()
                };
                if who.is_empty() {
                    lines.push(body);
                } else {
                    lines.push(format!("{who}: {body}"));
                }
            }
        }
        if lines.is_empty() {
            return;
        }
        lines.join("\n")
    };
    copy_text(store.clone(), joined, cx);
    exit_select_mode(store, cx);
}

pub fn forward_selected_msgs(store: Entity<AppStore>, cx: &mut App) {
    store.update(cx, |s, cx| {
        let mut indices = s.selected_msgs.clone();
        if indices.is_empty() {
            return;
        }
        indices.sort_unstable();
        indices.dedup();
        s.forward_for = None;
        s.forward_batch = Some(indices);
        cx.notify();
    });
}

pub fn forward_batch_now(
    store: Entity<AppStore>,
    indices: Vec<usize>,
    targets: Vec<String>,
    note: String,
    cx: &mut App,
) {
    let (sess_gen, tid, items) = {
        let s = store.read(cx);
        if !s.logged_in {
            return;
        }
        let Some(tid) = s.active.clone() else {
            return;
        };
        if indices.is_empty() || targets.is_empty() {
            return;
        }
        let mut items = Vec::new();
        for idx in indices {
            let Some(m) = s.messages.get(idx) else {
                continue;
            };
            items.push(build_forward_payload(m));
        }
        if items.is_empty() {
            return;
        }
        (s.session_gen, tid, items)
    };

    let companion_note = note.trim().to_string();
    let msg_count = items.len();
    let target_count = targets.len();

    cx.spawn(async move |cx: &mut AsyncApp| {
        let targets_bg = targets.clone();
        let (ok_count, last_err) = spawn_bg(async move {
            let mut last_err: Option<String> = None;
            let mut ok_count = 0usize;
            for (payload, msg_type) in &items {
                match api::forward_many(&tid, &targets_bg, payload, msg_type).await {
                    Ok(()) => ok_count += 1,
                    Err(e) => last_err = Some(e),
                }
            }
            if ok_count > 0 && !companion_note.is_empty() {
                for target_id in &targets_bg {
                    let _ = api::send_text(target_id, &companion_note).await;
                }
            }
            for target_id in &targets_bg {
                api::invalidate_thread_msg_cache(target_id);
            }
            (ok_count, last_err)
        })
        .await
        .unwrap_or((0, Some("Task cancelled".into())));

        if ok_count > 0 {
            let outcome = store.update(cx, |s, cx| {
                if !s.logged_in || s.session_gen != sess_gen {
                    return None;
                }
                s.forward_batch = None;
                s.forward_search.clear();
                s.select_mode = false;
                s.selected_msgs.clear();
                let lang = s.lang();
                let text = if lang.is_en() {
                    format!(
                        "Shared {ok_count}/{msg_count} messages to {target_count} conversations"
                    )
                } else {
                    format!(
                        "Đã chia sẻ {ok_count}/{msg_count} tin nhắn tới {target_count} hội thoại"
                    )
                };
                s.show_toast(text, false, cx);
                Some(
                    s.active
                        .clone()
                        .filter(|aid| targets.iter().any(|t| t == aid)),
                )
            });
            let Some(active_hit) = outcome else {
                return;
            };
            if let Some(active_id) = active_hit {
                reload_chat_async(store.clone(), active_id, cx).await;
            }
            load_threads_async(store, cx).await;
        } else {
            store.update(cx, |s, cx| {
                if !s.logged_in || s.session_gen != sess_gen {
                    return;
                }
                let msg = last_err.unwrap_or_else(|| {
                    i18n::t(s.lang(), "Chia sẻ thất bại", "Share failed").to_string()
                });
                s.show_toast(msg, true, cx);
            });
        }
    })
    .detach();
}

pub fn recall_selected_msgs(store: Entity<AppStore>, cx: &mut App) {
    let prepared = store.update(cx, |s, cx| {
        if !s.logged_in {
            return None;
        }
        let tid = s.active.clone()?;
        let targets: Vec<(String, String)> = s
            .selected_msgs
            .iter()
            .filter_map(|&i| s.messages.get(i))
            .filter(|m| m.mine && (!m.id.is_empty() || !m.cli_id.is_empty()))
            .map(|m| (m.id.clone(), m.cli_id.clone()))
            .collect();
        if targets.is_empty() {
            let msg = i18n::t(
                s.lang(),
                "Chỉ có thể thu hồi tin nhắn của chính bạn",
                "Only your own messages can be recalled",
            );
            s.show_toast(msg, true, cx);
            return None;
        }
        s.select_mode = false;
        s.selected_msgs.clear();
        cx.notify();
        Some((s.session_gen, tid, targets))
    });
    let Some((sess_gen, tid, targets)) = prepared else {
        return;
    };
    cx.spawn(async move |cx: &mut AsyncApp| {
        let tid_bg = tid.clone();
        let ok = spawn_bg(async move {
            let mut ok = 0usize;
            for (mid, cid) in targets {
                if api::recall(&tid_bg, &mid, &cid).await.is_ok() {
                    ok += 1;
                }
            }
            ok
        })
        .await
        .unwrap_or(0);
        let valid = cx.update(|cx| {
            let s = store.read(cx);
            s.logged_in && s.session_gen == sess_gen
        });
        if valid && ok > 0 {
            reload_chat_async(store.clone(), tid, cx).await;
            load_threads_async(store, cx).await;
        }
    })
    .detach();
}

pub fn delete_selected_msgs(store: Entity<AppStore>, cx: &mut App) {
    let prepared = store.update(cx, |s, cx| {
        if !s.logged_in {
            return None;
        }
        let tid = s.active.clone()?;
        let is_group = s.threads.iter().any(|t| t.id == tid && t.group);
        let targets: Vec<(String, String, String)> = s
            .selected_msgs
            .iter()
            .filter_map(|&i| s.messages.get(i))
            .filter(|m| !m.id.is_empty() || !m.cli_id.is_empty())
            .map(|m| {
                let owner = if m.mine {
                    String::new()
                } else {
                    resolve_msg_owner_uid_for_protocol(s, &tid, is_group, m)
                        .unwrap_or_else(|| "0".to_string())
                };
                (m.id.clone(), m.cli_id.clone(), owner)
            })
            .collect();
        if targets.is_empty() {
            return None;
        }
        s.select_mode = false;
        s.selected_msgs.clear();
        cx.notify();
        Some((s.session_gen, tid, targets))
    });
    let Some((sess_gen, tid, targets)) = prepared else {
        return;
    };
    cx.spawn(async move |cx: &mut AsyncApp| {
        let tid_bg = tid.clone();
        let total = targets.len();
        let (ok, last_err) = spawn_bg(async move {
            let mut ok = 0usize;
            let mut last_err: Option<String> = None;
            for (mid, cid, owner) in targets {
                match api::delete_for_me(&tid_bg, &mid, &cid, &owner).await {
                    Ok(()) => ok += 1,
                    Err(e) => last_err = Some(e),
                }
            }
            (ok, last_err)
        })
        .await
        .unwrap_or_else(|e| (0, Some(e.to_string())));
        let valid = cx.update(|cx| {
            let s = store.read(cx);
            s.logged_in && s.session_gen == sess_gen
        });
        if !valid {
            return;
        }
        if ok > 0 {
            let hidden_cache = spawn_bg(async move {
                tokio::task::spawn_blocking(|| api::hidden_or_trashed_messages(500))
                    .await
                    .unwrap_or_default()
            })
            .await
            .unwrap_or_default();
            store.update(cx, |s, cx| {
                if !s.logged_in || s.session_gen != sess_gen {
                    return;
                }
                s.hidden_msgs_cache = hidden_cache;
                let msg = if total > 1 {
                    if s.lang().is_en() {
                        format!("Deleted {ok}/{total} messages · Copies kept in Trash")
                    } else {
                        format!("Đã xóa {ok}/{total} tin nhắn · Đã lưu bản sao vào Thùng rác")
                    }
                } else if s.lang().is_en() {
                    "Deleted for me · Copy kept in Trash".to_string()
                } else {
                    "Đã xóa ở phía tôi · Đã lưu bản sao vào Thùng rác".to_string()
                };
                s.show_toast(msg, ok < total, cx);
            });
            reload_chat_async(store.clone(), tid, cx).await;
            load_threads_async(store, cx).await;
        } else if let Some(e) = last_err {
            store.update(cx, |s, cx| {
                s.show_toast(e, true, cx);
            });
        }
    })
    .detach();
}

pub fn recall_msg(store: Entity<AppStore>, idx: usize, cx: &mut App) {
    let (sess_gen, tid, targets) = {
        let s = store.read(cx);
        if !s.logged_in {
            return;
        }
        let Some(tid) = s.active.clone() else {
            return;
        };
        let is_group = s.threads.iter().any(|t| t.id == tid && t.group);
        let run = crate::ui::rows::media_run_for_idx(&s.messages, is_group, idx);
        let mut targets: Vec<(String, String)> = Vec::new();
        for i in run {
            if let Some(m) = s.messages.get(i) {
                if m.mine {
                    targets.push((m.id.clone(), m.cli_id.clone()));
                }
            }
        }
        if targets.is_empty() {
            return;
        }
        (s.session_gen, tid, targets)
    };
    cx.spawn(async move |cx: &mut AsyncApp| {
        let tid_bg = tid.clone();
        let total = targets.len();
        let (ok, last_err) = spawn_bg(async move {
            let mut ok = 0usize;
            let mut last_err: Option<String> = None;
            for (mid, cid) in targets {
                match api::recall(&tid_bg, &mid, &cid).await {
                    Ok(()) => ok += 1,
                    Err(e) => last_err = Some(e),
                }
            }
            (ok, last_err)
        })
        .await
        .unwrap_or_else(|e| (0, Some(e.to_string())));
        let valid = cx.update(|cx| {
            let s = store.read(cx);
            s.logged_in && s.session_gen == sess_gen
        });
        if !valid {
            return;
        }
        if ok > 0 {
            reload_chat_async(store.clone(), tid, cx).await;
            load_threads_async(store.clone(), cx).await;
            if total > 1 {
                store.update(cx, |s, cx| {
                    let msg = if s.lang().is_en() {
                        format!("Recalled {ok}/{total} items")
                    } else {
                        format!("Đã thu hồi {ok}/{total} mục")
                    };
                    s.show_toast(msg, ok < total, cx);
                });
            }
        } else if let Some(e) = last_err {
            store.update(cx, |s, cx| {
                s.show_toast(e, true, cx);
            });
        }
    })
    .detach();
}

pub fn delete_msg(store: Entity<AppStore>, idx: usize, cx: &mut App) {
    let (sess_gen, tid, targets) = {
        let s = store.read(cx);
        if !s.logged_in {
            return;
        }
        let Some(tid) = s.active.clone() else {
            return;
        };
        let is_group = s.threads.iter().any(|t| t.id == tid && t.group);
        let run = crate::ui::rows::media_run_for_idx(&s.messages, is_group, idx);
        let mut targets: Vec<(String, String, String)> = Vec::new();
        for i in run {
            let Some(m) = s.messages.get(i) else { continue };
            let owner_uid = if m.mine {
                String::new()
            } else {
                resolve_msg_owner_uid_for_protocol(s, &tid, is_group, m)
                    .unwrap_or_else(|| "0".to_string())
            };
            targets.push((m.id.clone(), m.cli_id.clone(), owner_uid));
        }
        if targets.is_empty() {
            return;
        }
        (s.session_gen, tid, targets)
    };
    cx.spawn(async move |cx: &mut AsyncApp| {
        let tid_bg = tid.clone();
        let total = targets.len();
        let (ok, last_err) = spawn_bg(async move {
            let mut ok = 0usize;
            let mut last_err: Option<String> = None;
            for (mid, cid, owner_uid) in targets {
                match api::delete_for_me(&tid_bg, &mid, &cid, &owner_uid).await {
                    Ok(()) => ok += 1,
                    Err(e) => last_err = Some(e),
                }
            }
            (ok, last_err)
        })
        .await
        .unwrap_or_else(|e| (0, Some(e.to_string())));
        let valid = cx.update(|cx| {
            let s = store.read(cx);
            s.logged_in && s.session_gen == sess_gen
        });
        if !valid {
            return;
        }
        if ok > 0 {
            let hidden_cache = spawn_bg(async move {
                tokio::task::spawn_blocking(|| api::hidden_or_trashed_messages(500))
                    .await
                    .unwrap_or_default()
            })
            .await
            .unwrap_or_default();
            store.update(cx, |s, cx| {
                if !s.logged_in || s.session_gen != sess_gen {
                    return;
                }
                s.hidden_msgs_cache = hidden_cache;
                let msg = if total > 1 {
                    if s.lang().is_en() {
                        format!("Deleted {ok}/{total} items · Kept in Trash")
                    } else {
                        format!("Đã xóa {ok}/{total} mục · Đã lưu bản sao vào Thùng rác")
                    }
                } else if s.lang().is_en() {
                    "Deleted for me · Copy kept in Trash".to_string()
                } else {
                    "Đã xóa ở phía tôi · Đã lưu bản sao vào Thùng rác".to_string()
                };
                s.show_toast(msg, ok < total, cx);
            });
            reload_chat_async(store.clone(), tid, cx).await;
            load_threads_async(store.clone(), cx).await;
        } else if let Some(e) = last_err {
            store.update(cx, |s, cx| {
                s.show_toast(e, true, cx);
            });
        }
    })
    .detach();
}

/// Mở hộp thoại Chuyển tiếp cho 1 mục Ảnh/Video/Tệp/Link từ Info Panel hoặc Lightbox:
/// ưu tiên dùng thẳng chỉ số `s.messages` nếu tin đang nằm trong RAM, nếu không thì dùng
/// `s.forward_media` (tra cứu tin gốc từ SQLite theo `msg_id`/`cli_id`).
#[allow(clippy::too_many_arguments)]
pub fn open_forward_for_media_item(
    store: Entity<AppStore>,
    thread_id: String,
    msg_id: String,
    cli_id: String,
    url: String,
    title: String,
    is_link: bool,
    from_lightbox: bool,
    cx: &mut App,
) {
    store.update(cx, |s, cx| {
        if !s.logged_in {
            return;
        }
        let eff_tid = if !thread_id.trim().is_empty() {
            thread_id.trim().to_string()
        } else {
            s.active.clone().unwrap_or_default()
        };
        let mid = msg_id.trim();
        let cid = cli_id.trim();
        let clean_url = url.trim();
        if from_lightbox {
            s.lightbox = None;
        }
        s.side_ctx = None;
        let mem_idx = if s.active.as_deref() == Some(eff_tid.as_str()) {
            s.messages.iter().position(|m| {
                (!mid.is_empty() && m.id == mid)
                    || (!cid.is_empty() && m.cli_id == cid)
                    || (!clean_url.is_empty()
                        && m.attachment.as_ref().is_some_and(|a| {
                            a.url == clean_url || a.href == clean_url || a.thumb == clean_url
                        }))
            })
        } else {
            None
        };
        s.forward_batch = None;
        s.forward_search.clear();
        if let Some(idx) = mem_idx {
            s.forward_media = None;
            s.forward_for = Some(idx);
        } else {
            s.forward_for = None;
            s.forward_media = Some(crate::app::ForwardMediaTarget {
                thread_id: eff_tid,
                msg_id: mid.to_string(),
                cli_id: cid.to_string(),
                url: clean_url.to_string(),
                title: title.trim().to_string(),
                is_link,
            });
        }
        cx.notify();
    });
}

/// Thực hiện chuyển tiếp mục Ảnh/Video/Tệp/Link (từ Info Panel / Lightbox) tới danh sách đích.
pub fn forward_media_now(
    store: Entity<AppStore>,
    media: crate::app::ForwardMediaTarget,
    targets: Vec<String>,
    note: String,
    cx: &mut App,
) {
    let targets: Vec<String> = targets
        .into_iter()
        .map(|x| x.trim().to_string())
        .filter(|x| !x.is_empty())
        .collect();
    if targets.is_empty() {
        return;
    }
    let (logged_in, sess_gen) = {
        let s = store.read(cx);
        (s.logged_in, s.session_gen)
    };
    if !logged_in {
        return;
    }
    store.update(cx, |s, cx| {
        s.forward_media = None;
        s.forward_for = None;
        s.forward_batch = None;
        s.forward_search.clear();
        cx.notify();
    });
    let count = targets.len();
    cx.spawn(async move |cx: &mut AsyncApp| {
        let note_clean = note.trim().to_string();
        let targets_bg = targets.clone();
        let media_bg = media.clone();
        let res = spawn_bg(async move {
            let fwd_res = if !media_bg.thread_id.is_empty()
                && (!media_bg.msg_id.is_empty() || !media_bg.cli_id.is_empty())
            {
                api::forward_msg_by_id(
                    &media_bg.thread_id,
                    &media_bg.msg_id,
                    &media_bg.cli_id,
                    &targets_bg,
                )
                .await
            } else {
                Err("không có mã tin nhắn gốc".to_string())
            };
            if let Err(e) = fwd_res {
                if media_bg.url.is_empty() {
                    return Err(e);
                }
                let mut ok_any = 0usize;
                let mut last_err = e;
                for dest in &targets_bg {
                    let step = if media_bg.is_link {
                        api::send_text(dest, &media_bg.url).await.map(|_| ())
                    } else {
                        api::save_media_to_cloud(dest, &media_bg.url, &media_bg.title)
                            .await
                            .map(|_| ())
                    };
                    match step {
                        Ok(()) => ok_any += 1,
                        Err(err) => last_err = err,
                    }
                }
                if ok_any == 0 {
                    return Err(last_err);
                }
            }
            if !note_clean.is_empty() {
                for dest in &targets_bg {
                    let _ = api::send_text(dest, &note_clean).await;
                }
            }
            Ok::<(), String>(())
        })
        .await
        .unwrap_or_else(|e| Err(e.to_string()));

        let valid = cx.update(|cx| {
            let s = store.read(cx);
            s.logged_in && s.session_gen == sess_gen
        });
        if !valid {
            return;
        }
        match res {
            Ok(()) => {
                store.update(cx, |s, cx| {
                    let msg = if s.lang().is_en() {
                        format!("Forwarded to {count} conversation(s)")
                    } else {
                        format!("Đã chuyển tiếp tới {count} hội thoại")
                    };
                    s.show_toast(msg, false, cx);
                });
                load_threads_async(store, cx).await;
            }
            Err(e) => {
                store.update(cx, |s, cx| {
                    s.show_toast(e, true, cx);
                });
            }
        }
    })
    .detach();
}

/// Lưu ảnh/video/tệp/link vào Cloud (`My Documents`) từ Lightbox hoặc Info Panel theo ĐÚNG cơ chế
/// chuột phải vào bong bóng chat:
/// 1. Ưu tiên chuyển tiếp tin nhắn gốc qua `/api/message/forward` (từ `s.messages` hoặc tra SQLite theo
///    `msg_id`/`cli_id`) để My Documents hiển thị đúng ảnh/video có preview, tức thì không phải upload lại.
/// 2. Nếu không có tin nhắn gốc hoặc forward lỗi, fallback tải tạm + chuẩn hoá ảnh `.jxl` sang `.jpg`/`.png`
///    rồi gửi qua `save_media_to_cloud` (vẫn là tin ảnh có preview thay vì tệp đính kèm).
#[allow(clippy::too_many_arguments)]
pub fn save_media_item_to_cloud_now(
    store: Entity<AppStore>,
    thread_id: String,
    msg_id: String,
    cli_id: String,
    url: String,
    name: String,
    cx: &mut App,
) {
    let (logged_in, sess_gen, cloud_opt, active_tid, mem_idx) = {
        let s = store.read(cx);
        let eff_tid = if !thread_id.trim().is_empty() {
            thread_id.trim().to_string()
        } else {
            s.active.clone().unwrap_or_default()
        };
        let mid = msg_id.trim();
        let cid = cli_id.trim();
        let clean_url = url.trim();
        let mem_idx = if s.active.as_deref() == Some(eff_tid.as_str()) {
            s.messages.iter().position(|m| {
                (!mid.is_empty() && m.id == mid)
                    || (!cid.is_empty() && m.cli_id == cid)
                    || (!clean_url.is_empty()
                        && m.attachment.as_ref().is_some_and(|a| {
                            a.url == clean_url || a.href == clean_url || a.thumb == clean_url
                        }))
            })
        } else {
            None
        };
        (s.logged_in, s.session_gen, resolve_cloud_id(s), eff_tid, mem_idx)
    };
    if !logged_in {
        return;
    }
    let Some(cloud_id) = cloud_opt else {
        store.update(cx, |s, cx| {
            let msg = i18n::t(
                s.lang(),
                "Chưa tìm thấy hội thoại Cloud / My Documents",
                "Cloud / My Documents chat not found",
            );
            s.show_toast(msg, true, cx);
        });
        return;
    };

    // Đường chuẩn 1: tin nhắn gốc đang nằm trong `s.messages` → dùng thẳng `forward_many_now` giống chuột phải ở chat!
    if let Some(idx) = mem_idx {
        forward_many_now(store, idx, vec![cloud_id], String::new(), cx);
        return;
    }

    let mid = msg_id.trim().to_string();
    let cid = cli_id.trim().to_string();
    let clean_url = url.trim().to_string();
    if active_tid.is_empty() || (mid.is_empty() && cid.is_empty()) {
        save_url_to_cloud_now(store, clean_url, name, cx);
        return;
    }

    // Đường chuẩn 2: tin cũ chưa nạp vào RAM (vd mở từ kho Ảnh/Video/Tệp trong Info Panel)
    // → tìm tin gốc từ SQLite và gọi `forward_message`, fallback `save_media_to_cloud` nếu cần.
    store.update(cx, |s, cx| {
        let msg = i18n::t(
            s.lang(),
            "Đang lưu vào My Documents…",
            "Saving to My Documents…",
        );
        s.show_toast(msg, false, cx);
    });

    cx.spawn(async move |cx: &mut AsyncApp| {
        let cid_bg = cloud_id.clone();
        let tid_bg = active_tid.clone();
        let res = spawn_bg(async move {
            match api::forward_msg_by_id_to_cloud(&tid_bg, &mid, &cid, &cid_bg).await {
                Ok(()) => Ok(()),
                Err(_) if !clean_url.is_empty() => {
                    api::save_media_to_cloud(&cid_bg, &clean_url, &name).await
                }
                Err(e) => Err(e),
            }
        })
        .await
        .unwrap_or_else(|e| Err(e.to_string()));

        let state = cx.update(|cx| {
            let s = store.read(cx);
            (
                s.logged_in && s.session_gen == sess_gen,
                s.active.as_deref() == Some(cloud_id.as_str()),
            )
        });
        if !state.0 {
            return;
        }
        match res {
            Ok(()) => {
                api::invalidate_thread_msg_cache(&cloud_id);
                if state.1 {
                    reload_chat_async(store.clone(), cloud_id, cx).await;
                }
                load_threads_async(store.clone(), cx).await;
                store.update(cx, |s, cx| {
                    if !s.logged_in || s.session_gen != sess_gen {
                        return;
                    }
                    let msg = i18n::t(
                        s.lang(),
                        "Đã lưu vào My Documents",
                        "Saved to My Documents",
                    );
                    s.show_toast(msg, false, cx);
                });
            }
            Err(e) => {
                store.update(cx, |s, cx| {
                    if !s.logged_in || s.session_gen != sess_gen {
                        return;
                    }
                    let prefix = i18n::t(
                        s.lang(),
                        "Lưu vào My Documents lỗi",
                        "Failed to save to My Documents",
                    );
                    s.show_toast(format!("{prefix}: {e}"), true, cx);
                });
            }
        }
    })
    .detach();
}

pub fn save_url_to_cloud_now(store: Entity<AppStore>, url: String, name: String, cx: &mut App) {
    let (logged_in, sess_gen, cloud_opt) = {
        let s = store.read(cx);
        (s.logged_in, s.session_gen, resolve_cloud_id(s))
    };
    if !logged_in {
        return;
    }
    let url = url.trim().to_string();
    if url.is_empty() {
        store.update(cx, |s, cx| {
            let msg = i18n::t(
                s.lang(),
                "Không có URL media để lưu vào My Documents",
                "No media URL to save to My Documents",
            );
            s.show_toast(msg, true, cx);
        });
        return;
    }
    let Some(cloud_id) = cloud_opt else {
        store.update(cx, |s, cx| {
            let msg = i18n::t(
                s.lang(),
                "Chưa tìm thấy hội thoại Cloud / My Documents",
                "Cloud / My Documents chat not found",
            );
            s.show_toast(msg, true, cx);
        });
        return;
    };

    static IN_FLIGHT_CLOUD: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    let guard_set = IN_FLIGHT_CLOUD.get_or_init(|| Mutex::new(HashSet::new()));
    let inflight_key = format!("{sess_gen}:{cloud_id}:{url}");
    if let Ok(mut set) = guard_set.lock() {
        if !set.insert(inflight_key.clone()) {
            return;
        }
    }

    store.update(cx, |s, cx| {
        let msg = i18n::t(
            s.lang(),
            "Đang lưu vào My Documents…",
            "Saving to My Documents…",
        );
        s.show_toast(msg, false, cx);
    });

    cx.spawn(async move |cx: &mut AsyncApp| {
        let cid_bg = cloud_id.clone();
        let res = spawn_bg(async move { api::save_media_to_cloud(&cid_bg, &url, &name).await })
            .await
            .unwrap_or_else(|e| Err(e.to_string()));
        if let Ok(mut set) = guard_set.lock() {
            set.remove(&inflight_key);
        }
        let state = cx.update(|cx| {
            let s = store.read(cx);
            (
                s.logged_in && s.session_gen == sess_gen,
                s.active.as_deref() == Some(cloud_id.as_str()),
            )
        });
        if !state.0 {
            return;
        }
        match res {
            Ok(()) => {
                api::invalidate_thread_msg_cache(&cloud_id);
                if state.1 {
                    reload_chat_async(store.clone(), cloud_id, cx).await;
                }
                load_threads_async(store.clone(), cx).await;
                store.update(cx, |s, cx| {
                    if !s.logged_in || s.session_gen != sess_gen {
                        return;
                    }
                    let msg = i18n::t(
                        s.lang(),
                        "Đã lưu vào My Documents",
                        "Saved to My Documents",
                    );
                    s.show_toast(msg, false, cx);
                });
            }
            Err(e) => {
                store.update(cx, |s, cx| {
                    if !s.logged_in || s.session_gen != sess_gen {
                        return;
                    }
                    let prefix = i18n::t(
                        s.lang(),
                        "Lưu vào My Documents lỗi",
                        "Failed to save to My Documents",
                    );
                    s.show_toast(format!("{prefix}: {e}"), true, cx);
                });
            }
        }
    })
    .detach();
}

pub fn forward_many_now(
    store: Entity<AppStore>,
    idx: usize,
    targets: Vec<String>,
    note: String,
    cx: &mut App,
) {
    let prepared = {
        let s = store.read(cx);
        if !s.logged_in {
            return;
        }
        let Some(m) = msg_at(s, idx) else { return };
        let Some(tid) = s.active.clone() else {
            return;
        };
        if targets.is_empty() {
            return;
        }
        let (payload, msg_type) = build_forward_payload(&m);
        let cloud_id = resolve_cloud_id(s);
        let is_cloud_only = targets.len() == 1
            && cloud_id
                .as_deref()
                .is_some_and(|cid| cid == targets[0].as_str());
        let fallback_media = m.attachment.as_ref().and_then(|a| {
            let u = if !a.href.is_empty() {
                a.href.clone()
            } else if !a.url.is_empty() {
                a.url.clone()
            } else {
                a.thumb.clone()
            };
            if u.trim().is_empty() {
                None
            } else {
                Some((u, file_name_hint(&a.kind, &a.title, &a.url)))
            }
        });
        (
            s.session_gen,
            tid,
            payload,
            msg_type,
            is_cloud_only,
            fallback_media,
        )
    };
    let (sess_gen, tid, payload, msg_type, is_cloud_only, fallback_media) = prepared;
    let count = targets.len();
    let companion_note = note.trim().to_string();

    cx.spawn(async move |cx: &mut AsyncApp| {
        let targets_bg = targets.clone();
        let outcome = spawn_bg(async move {
            match api::forward_many(&tid, &targets_bg, &payload, &msg_type).await {
                Ok(()) => {
                    if !companion_note.is_empty() {
                        for target_id in &targets_bg {
                            let _ = api::send_text(target_id, &companion_note).await;
                        }
                    }
                    for target_id in &targets_bg {
                        api::invalidate_thread_msg_cache(target_id);
                    }
                    Ok(false)
                }
                Err(e) => {
                    if is_cloud_only {
                        if let Some((media_url, media_name)) = fallback_media {
                            if api::save_media_to_cloud(&targets_bg[0], &media_url, &media_name)
                                .await
                                .is_ok()
                            {
                                if !companion_note.is_empty() {
                                    let _ = api::send_text(&targets_bg[0], &companion_note).await;
                                }
                                api::invalidate_thread_msg_cache(&targets_bg[0]);
                                return Ok(true);
                            }
                        }
                    }
                    Err(e)
                }
            }
        })
        .await
        .unwrap_or_else(|e| Err(e.to_string()));

        match outcome {
            Ok(used_cloud_fallback) => {
                let res = store.update(cx, |s, cx| {
                    if !s.logged_in || s.session_gen != sess_gen {
                        return None;
                    }
                    s.forward_for = None;
                    s.forward_search.clear();
                    let lang = s.lang();
                    let msg = if used_cloud_fallback {
                        i18n::t(
                            lang,
                            "Đã lưu media vào My Documents (Cloud)",
                            "Saved media to My Documents (Cloud)",
                        )
                        .to_string()
                    } else if is_cloud_only {
                        i18n::t(
                            lang,
                            "Đã lưu vào My Documents (Cloud)",
                            "Saved to My Documents (Cloud)",
                        )
                        .to_string()
                    } else if count == 1 {
                        i18n::t(lang, "Đã chuyển tiếp", "Forwarded").to_string()
                    } else if lang.is_en() {
                        format!("Forwarded to {count} conversations")
                    } else {
                        format!("Đã chuyển tiếp tới {count} hội thoại")
                    };
                    s.show_toast(msg, false, cx);
                    Some(
                        s.active
                            .clone()
                            .filter(|aid| targets.iter().any(|t| t == aid)),
                    )
                });
                let Some(active_hit) = res else {
                    return;
                };
                if let Some(active_id) = active_hit {
                    reload_chat_async(store.clone(), active_id, cx).await;
                }
                load_threads_async(store, cx).await;
            }
            Err(e) => {
                store.update(cx, |s, cx| {
                    if s.logged_in && s.session_gen == sess_gen {
                        s.show_toast(e, true, cx);
                    }
                });
            }
        }
    })
    .detach();
}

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
            let msg = i18n::t(
                s.lang(),
                "Nhập câu hỏi và ít nhất 2 lựa chọn",
                "Enter a question and at least 2 options",
            );
            s.show_toast(msg, true, cx);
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
        .await
        .unwrap_or_else(|e| Err(e.to_string()));
        match res {
            Ok(_) => {
                let valid = store.update(cx, |s, cx| {
                    if !s.logged_in || s.session_gen != sess_gen {
                        return false;
                    }
                    s.poll_modal_open = false;
                    s.poll_copy_detail.clear();
                    let msg = i18n::t(
                        s.lang(),
                        "Đã tạo bình chọn mới trong nhóm",
                        "Created new group poll",
                    );
                    s.show_toast(msg, false, cx);
                    true
                });
                if valid {
                    reload_chat_async(store, group_id, cx).await;
                }
            }
            Err(e) => store.update(cx, |s, cx| {
                if s.logged_in && s.session_gen == sess_gen {
                    s.show_toast(e, true, cx);
                }
            }),
        }
    })
    .detach();
}

pub fn poll_copy_new(store: Entity<AppStore>, poll: api::PollInfo, cx: &mut App) {
    let pid = poll.poll_id;
    let sess_gen = store.update(cx, |s, cx| {
        s.poll_prefill = Some(poll);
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

pub fn toggle_msg_hidden_now(store: Entity<AppStore>, idx: usize, hidden: bool, cx: &mut App) {
    let (sess_gen, tid, targets) = {
        let s = store.read(cx);
        if !s.logged_in {
            return;
        }
        let Some(tid) = s.active.clone() else {
            return;
        };
        let is_group = s.threads.iter().any(|t| t.id == tid && t.group);
        let run = crate::ui::rows::media_run_for_idx(&s.messages, is_group, idx);
        let targets: Vec<(String, String, i64)> = run
            .into_iter()
            .filter_map(|i| s.messages.get(i))
            .map(|m| (m.id.clone(), m.cli_id.clone(), m.ts))
            .collect();
        if targets.is_empty() {
            return;
        }
        (s.session_gen, tid, targets)
    };
    cx.spawn(async move |cx: &mut AsyncApp| {
        let tid_bg = tid.clone();
        let targets_bg = targets.clone();
        let res = spawn_bg(async move {
            tokio::task::spawn_blocking(move || {
                for (mid_bg, cid_bg, ts) in targets_bg {
                    api::set_message_hidden(&tid_bg, &mid_bg, &cid_bg, ts, hidden)?;
                }
                Ok::<_, String>(api::hidden_or_trashed_messages(500))
            })
            .await
            .map_err(|e| e.to_string())?
        })
        .await
        .unwrap_or_else(|e| Err(e.to_string()));

        store.update(cx, |s, cx| {
            if !s.logged_in || s.session_gen != sess_gen {
                return;
            }
            match res {
                Ok(hidden_cache) => {
                    s.hidden_msgs_cache = hidden_cache;
                    if s.active.as_deref() == Some(tid.as_str()) {
                        for (msg_id, cli_id, ts) in &targets {
                            if let Some(pos) = find_msg_pos(&s.messages, msg_id, cli_id, *ts) {
                                if let Some(x) = s.messages.get_mut(pos) {
                                    x.hidden = hidden;
                                }
                            }
                        }
                        if !s.has_newer {
                            let tail_start = s
                                .messages
                                .len()
                                .saturating_sub(api::THREAD_MSG_CACHE_MAX_LEN);
                            api::update_thread_msg_cache(&tid, &s.messages[tail_start..]);
                            if let Some(prev) = s
                                .messages
                                .iter()
                                .rev()
                                .find(|m| !m.hidden && m.kind != "chat.delete")
                                .cloned()
                            {
                                if let Some(th) = s.threads.iter_mut().find(|t| t.id == tid) {
                                    th.last = api::preview_text(&prev);
                                    th.last_ts = prev.ts;
                                    th.last_mine = prev.mine;
                                    th.last_sender = if prev.mine {
                                        String::new()
                                    } else {
                                        prev.sender.clone()
                                    };
                                }
                            }
                        } else {
                            api::invalidate_thread_msg_cache(&tid);
                        }
                    } else {
                        api::invalidate_thread_msg_cache(&tid);
                    }
                    let count = targets.len();
                    let msg = if count > 1 {
                        if hidden {
                            if s.lang().is_en() {
                                format!("Hidden {count} items")
                            } else {
                                format!("Đã ẩn toàn bộ {count} mục")
                            }
                        } else if s.lang().is_en() {
                            format!("Unhidden {count} items")
                        } else {
                            format!("Đã hiển thị lại {count} mục")
                        }
                    } else if hidden {
                        i18n::t(
                            s.lang(),
                            "Đã ẩn tin nhắn (bấm biểu tượng Mắt trên thanh chat hoặc vào Thùng rác để xem)",
                            "Message hidden (click the Eye icon on the chat bar or open Trash to view)",
                        )
                        .to_string()
                    } else {
                        i18n::t(s.lang(), "Đã hiển thị lại tin nhắn", "Message unhidden").to_string()
                    };
                    s.show_toast(msg, false, cx);
                }
                Err(e) => s.show_toast(e, true, cx),
            }
        });
    })
    .detach();
}

pub fn trash_msg_now(store: Entity<AppStore>, idx: usize, cx: &mut App) {
    let (sess_gen, tid, targets) = {
        let s = store.read(cx);
        if !s.logged_in {
            return;
        }
        let Some(tid) = s.active.clone() else {
            return;
        };
        let is_group = s.threads.iter().any(|t| t.id == tid && t.group);
        let run = crate::ui::rows::media_run_for_idx(&s.messages, is_group, idx);
        let targets: Vec<(String, String, i64)> = run
            .into_iter()
            .filter_map(|i| s.messages.get(i))
            .map(|m| (m.id.clone(), m.cli_id.clone(), m.ts))
            .collect();
        if targets.is_empty() {
            return;
        }
        (s.session_gen, tid, targets)
    };
    cx.spawn(async move |cx: &mut AsyncApp| {
        let tid_bg = tid.clone();
        let targets_bg = targets.clone();
        let res = spawn_bg(async move {
            tokio::task::spawn_blocking(move || {
                for (mid_bg, cid_bg, ts) in targets_bg {
                    api::set_message_trashed(&tid_bg, &mid_bg, &cid_bg, ts, true)?;
                }
                Ok::<_, String>(api::hidden_or_trashed_messages(500))
            })
            .await
            .map_err(|e| e.to_string())?
        })
        .await
        .unwrap_or_else(|e| Err(e.to_string()));

        store.update(cx, |s, cx| {
            if !s.logged_in || s.session_gen != sess_gen {
                return;
            }
            match res {
                Ok(hidden_cache) => {
                    s.hidden_msgs_cache = hidden_cache;
                    if s.active.as_deref() == Some(tid.as_str()) {
                        for (msg_id, cli_id, ts) in &targets {
                            if let Some(pos) = find_msg_pos(&s.messages, msg_id, cli_id, *ts) {
                                s.messages.remove(pos);
                                s.selected_msgs.retain(|&i| i != pos);
                                for sel in &mut s.selected_msgs {
                                    if *sel > pos {
                                        *sel -= 1;
                                    }
                                }
                                if s.hovered_msg_idx.is_some_and(|h| h >= s.messages.len()) {
                                    s.hovered_msg_idx = None;
                                }
                                if s.msg_menu.as_ref().is_some_and(|(mi, _, _)| *mi == pos || *mi >= s.messages.len()) {
                                    s.msg_menu = None;
                                }
                                if s.react_for.as_ref().is_some_and(|ri| *ri == pos || *ri >= s.messages.len()) {
                                    s.react_for = None;
                                }
                            }
                        }
                        if !s.has_newer {
                            let tail_start = s
                                .messages
                                .len()
                                .saturating_sub(api::THREAD_MSG_CACHE_MAX_LEN);
                            api::update_thread_msg_cache(&tid, &s.messages[tail_start..]);
                            if let Some(prev) = s
                                .messages
                                .iter()
                                .rev()
                                .find(|m| !m.hidden && m.kind != "chat.delete")
                                .cloned()
                            {
                                if let Some(th) = s.threads.iter_mut().find(|t| t.id == tid) {
                                    th.last = api::preview_text(&prev);
                                    th.last_ts = prev.ts;
                                    th.last_mine = prev.mine;
                                    th.last_sender = if prev.mine {
                                        String::new()
                                    } else {
                                        prev.sender.clone()
                                    };
                                }
                            }
                        } else {
                            api::invalidate_thread_msg_cache(&tid);
                        }
                    } else {
                        api::invalidate_thread_msg_cache(&tid);
                    }
                    let count = targets.len();
                    let msg = if count > 1 {
                        if s.lang().is_en() {
                            format!("Moved {count} items to Trash")
                        } else {
                            format!("Đã chuyển toàn bộ {count} mục vào Thùng rác")
                        }
                    } else {
                        i18n::t(
                            s.lang(),
                            "Đã chuyển tin nhắn vào Thùng rác",
                            "Moved message to Trash",
                        )
                        .to_string()
                    };
                    s.show_toast(msg, false, cx);
                }
                Err(e) => s.show_toast(e, true, cx),
            }
        });
    })
    .detach();
}

const RECALLED_PAGE_SIZE: usize = 40;

pub fn load_recalled_page(store: Entity<AppStore>, reset: bool, cx: &mut App) {
    let prepared = store.update(cx, |s, cx| {
        if !s.logged_in {
            return Err(());
        }
        if !reset && (s.recalled_loading || !s.recalled_has_more) {
            return Err(());
        }
        s.recalled_loading = true;
        let cursor = if reset {
            None
        } else {
            s.recalled_msgs.last().map(|x| x.ts)
        };
        cx.notify();
        Ok((s.session_gen, cursor))
    });
    let Ok((sess_gen, before_ts)) = prepared else {
        return;
    };

    cx.spawn(async move |cx: &mut AsyncApp| {
        let (page, total) = spawn_bg(async move {
            tokio::task::spawn_blocking(move || {
                api::recalled_messages_page(before_ts, RECALLED_PAGE_SIZE)
            })
            .await
            .unwrap_or_default()
        })
        .await
        .unwrap_or_default();

        store.update(cx, |s, cx| {
            if !s.logged_in || s.session_gen != sess_gen {
                return;
            }
            let fetched_len = page.len();
            if reset {
                s.recalled_msgs = page;
            } else {
                for item in page {
                    let dup = s.recalled_msgs.iter().any(|x| {
                        x.thread_id == item.thread_id
                            && x.ts == item.ts
                            && x.msg_id == item.msg_id
                            && x.cli_id == item.cli_id
                    });
                    if !dup {
                        s.recalled_msgs.push(item);
                    }
                }
            }
            s.recalled_total = total.max(s.recalled_msgs.len());
            s.recalled_has_more =
                fetched_len >= RECALLED_PAGE_SIZE && s.recalled_msgs.len() < s.recalled_total;
            s.recalled_loading = false;
            cx.notify();
        });
    })
    .detach();
}

pub fn refresh_hidden_msgs_now(store: Entity<AppStore>, cx: &mut App) {
    let (logged_in, sess_gen) = {
        let s = store.read(cx);
        (s.logged_in, s.session_gen)
    };
    if !logged_in {
        return;
    }
    load_recalled_page(store.clone(), true, cx);
    cx.spawn(async move |cx: &mut AsyncApp| {
        let items = spawn_bg(async move {
            tokio::task::spawn_blocking(|| api::hidden_or_trashed_messages(300))
                .await
                .unwrap_or_default()
        })
        .await
        .unwrap_or_default();
        store.update(cx, |s, cx| {
            if !s.logged_in || s.session_gen != sess_gen {
                return;
            }
            s.hidden_msgs_cache = items;
            cx.notify();
        });
    })
    .detach();
}

pub fn restore_hidden_msg_now(store: Entity<AppStore>, item: api::HiddenMsgItem, cx: &mut App) {
    let (logged_in, sess_gen, chat_seq_snap) = {
        let s = store.read(cx);
        (s.logged_in, s.session_gen, s.chat_seq)
    };
    if !logged_in {
        return;
    }
    cx.spawn(async move |cx: &mut AsyncApp| {
        let tid = item.thread_id.clone();
        let res = spawn_bg(async move {
            tokio::task::spawn_blocking(move || {
                let updated = if item.trashed {
                    api::set_message_trashed(
                        &item.thread_id,
                        &item.msg_id,
                        &item.cli_id,
                        item.ts,
                        false,
                    )?
                } else {
                    api::set_message_hidden(
                        &item.thread_id,
                        &item.msg_id,
                        &item.cli_id,
                        item.ts,
                        false,
                    )?
                };
                if updated == 0 {
                    return Err("Không tìm thấy tin nhắn cục bộ để khôi phục".to_string());
                }
                let cache = api::hidden_or_trashed_messages(500);
                let fresh = api::history_local_fresh(&item.thread_id).ok();
                Ok::<_, String>((cache, fresh))
            })
            .await
            .map_err(|e| e.to_string())?
        })
        .await
        .unwrap_or_else(|e| Err(e.to_string()));

        store.update(cx, |s, cx| {
            if !s.logged_in || s.session_gen != sess_gen {
                return;
            }
            match res {
                Ok((cache, fresh)) => {
                    s.hidden_msgs_cache = cache;
                    if s.active.as_deref() == Some(tid.as_str())
                        && s.chat_seq == chat_seq_snap
                        && !s.has_newer
                    {
                        if let Some(list) = fresh {
                            apply_loaded_messages(s, &tid, list, false, cx);
                        }
                    } else {
                        api::invalidate_thread_msg_cache(&tid);
                    }
                    let msg = i18n::t(s.lang(), "Đã khôi phục tin nhắn", "Message restored");
                    s.show_toast(msg, false, cx);
                }
                Err(e) => s.show_toast(e, true, cx),
            }
        });
    })
    .detach();
}

/// Xoá hẳn một tin nhắn đang nằm trong Thùng rác (xoá vĩnh viễn khỏi SQLite + ghi tombstone).
pub fn permanently_delete_trashed_msg_now(
    store: Entity<AppStore>,
    item: api::HiddenMsgItem,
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
            tokio::task::spawn_blocking(move || {
                let removed = api::permanently_delete_trashed_message(
                    &item.thread_id,
                    &item.msg_id,
                    &item.cli_id,
                    item.ts,
                )?;
                let cache = api::hidden_or_trashed_messages(500);
                Ok::<_, String>((removed, cache))
            })
            .await
            .map_err(|e| e.to_string())?
        })
        .await
        .unwrap_or_else(|e| Err(e.to_string()));

        store.update(cx, |s, cx| {
            if !s.logged_in || s.session_gen != sess_gen {
                return;
            }
            match res {
                Ok((removed, cache)) => {
                    s.hidden_msgs_cache = cache;
                    let msg = if removed > 0 {
                        i18n::t(s.lang(), "Đã xóa vĩnh viễn tin nhắn", "Message permanently deleted")
                    } else {
                        i18n::t(s.lang(), "Tin nhắn không còn trong Thùng rác", "Message is no longer in Trash")
                    };
                    s.show_toast(msg, false, cx);
                }
                Err(e) => s.show_toast(e, true, cx),
            }
        });
    })
    .detach();
}

/// Dọn sạch toàn bộ tin nhắn đang ở Thùng rác (`trashed = 1`), giữ nguyên các tin nhắn ẩn (`hidden = 1`).
pub fn clear_all_trashed_msgs_now(store: Entity<AppStore>, cx: &mut App) {
    let (logged_in, sess_gen) = {
        let s = store.read(cx);
        (s.logged_in, s.session_gen)
    };
    if !logged_in {
        return;
    }
    cx.spawn(async move |cx: &mut AsyncApp| {
        let res = spawn_bg(async move {
            tokio::task::spawn_blocking(move || {
                let removed = api::clear_all_trashed_messages()?;
                let cache = api::hidden_or_trashed_messages(500);
                Ok::<_, String>((removed, cache))
            })
            .await
            .map_err(|e| e.to_string())?
        })
        .await
        .unwrap_or_else(|e| Err(e.to_string()));

        store.update(cx, |s, cx| {
            if !s.logged_in || s.session_gen != sess_gen {
                return;
            }
            match res {
                Ok((removed, cache)) => {
                    s.hidden_msgs_cache = cache;
                    let msg = if removed == 0 {
                        i18n::t(s.lang(), "Thùng rác hiện đang trống", "Trash is already empty")
                            .to_string()
                    } else if s.lang().is_en() {
                        format!("Permanently cleared {removed} trashed messages")
                    } else {
                        format!("Đã dọn sạch {removed} tin trong Thùng rác")
                    };
                    s.show_toast(msg, false, cx);
                }
                Err(e) => s.show_toast(e, true, cx),
            }
        });
    })
    .detach();
}

// ---------------------------------------------------------------------------
// Tìm kiếm tin nhắn trong hội thoại & nhảy tới tin gốc
// ---------------------------------------------------------------------------

pub fn run_chat_search(store: Entity<AppStore>, q: String, cx: &mut App) {
    let trimmed = q.trim().to_string();
    let prepared = store.update(cx, |s, cx| {
        if !s.logged_in {
            return None;
        }
        s.chat_search_q = q;
        if trimmed.is_empty() {
            s.chat_search_hits.clear();
            s.chat_search_idx = 0;
            cx.notify();
            return None;
        }
        let tid = s.active.clone()?;
        cx.notify();
        Some((s.session_gen, tid, s.messages.clone()))
    });
    let Some((sess_gen, tid, local_msgs)) = prepared else {
        return;
    };
    let q_lower = trimmed.to_lowercase();

    cx.spawn(async move |cx: &mut AsyncApp| {
        // Debounce 140ms tránh bắn truy vấn SQLite trên từng phím gõ khi tìm trong hội thoại.
        cx.background_executor()
            .timer(Duration::from_millis(140))
            .await;
        let still_same = cx.update(|cx| {
            let s = store.read(cx);
            s.logged_in
                && s.session_gen == sess_gen
                && s.chat_search_q.trim() == trimmed
                && s.active.as_deref() == Some(tid.as_str())
        });
        if !still_same {
            return;
        }
        let tid_bg = tid.clone();
        let trimmed_bg = trimmed.clone();
        let hits = spawn_bg(async move {
            let mut hits = api::search_messages(Some(&tid_bg), &trimmed_bg, 60).await;
            for m in local_msgs.iter().rev() {
                if !m.text.to_lowercase().contains(&q_lower) {
                    continue;
                }
                let dup = hits.iter().any(|h| {
                    (!m.id.is_empty() && h.msg_id == m.id)
                        || (!m.cli_id.is_empty() && h.cli_id == m.cli_id)
                        || (h.ts == m.ts && h.text == m.text)
                });
                if !dup {
                    hits.push(api::SearchHit {
                        thread_id: tid_bg.clone(),
                        msg_id: m.id.clone(),
                        cli_id: m.cli_id.clone(),
                        sender: m.sender.clone(),
                        text: m.text.clone(),
                        ts: m.ts,
                        mine: m.mine,
                    });
                }
            }
            hits.sort_by(|a, b| b.ts.cmp(&a.ts));
            hits
        })
        .await
        .unwrap_or_default();

        let first = store.update(cx, |s, cx| {
            if !s.logged_in
                || s.session_gen != sess_gen
                || s.chat_search_q.trim() != trimmed
                || s.active.as_deref() != Some(tid.as_str())
            {
                return None;
            }
            let first = hits.first().cloned();
            s.chat_search_hits = hits;
            s.chat_search_idx = 0;
            cx.notify();
            first
        });
        if let Some(h) = first {
            cx.update(|cx| jump_to(store, h.msg_id, h.cli_id, h.ts, cx));
        }
    })
    .detach();
}

pub fn chat_search_step(store: Entity<AppStore>, delta: isize, cx: &mut App) {
    let hit = store.update(cx, |s, cx| {
        if s.chat_search_hits.is_empty() {
            return None;
        }
        let cur = s.chat_search_idx as isize;
        let len = s.chat_search_hits.len() as isize;
        let next = (cur + delta).rem_euclid(len) as usize;
        s.chat_search_idx = next;
        cx.notify();
        s.chat_search_hits.get(next).cloned()
    });
    if let Some(h) = hit {
        jump_to(store, h.msg_id, h.cli_id, h.ts, cx);
    }
}

fn scroll_and_flash(store: Entity<AppStore>, idx: usize, ts: i64, cx: &mut App) {
    let flash = store.update(cx, |s, cx| {
        s.at_bottom = false;
        let flash = s.messages.get(idx).map(|m| m.ts).unwrap_or(ts);
        cx.emit(AppEvent::ScrollChatToIndex(idx));
        if flash > 0 {
            s.flash_ts = flash;
        }
        cx.notify();
        flash
    });
    if flash > 0 {
        cx.spawn(async move |cx: &mut AsyncApp| {
            cx.background_executor()
                .timer(Duration::from_millis(2700))
                .await;
            store.update(cx, |s, cx| {
                if s.flash_ts == flash {
                    s.flash_ts = 0;
                    cx.notify();
                }
            });
        })
        .detach();
    }
}

pub fn jump_to(store: Entity<AppStore>, msg_id: String, cli_id: String, ts: i64, cx: &mut App) {
    jump_to_with_preview(store, msg_id, cli_id, ts, None, cx);
}

/// Nhảy tới tin nhắn gốc (tự nạp tối đa 10 trang lịch sử cũ hơn nếu cần) + bật glow highlight;
/// nếu không tìm thấy và có `fallback` -> mở Modal xem nội dung tin.
pub fn jump_to_with_preview(
    store: Entity<AppStore>,
    msg_id: String,
    cli_id: String,
    ts: i64,
    fallback: Option<MsgPreviewModalState>,
    cx: &mut App,
) {
    if !store.read(cx).logged_in {
        return;
    }
    if let Some(i) = find_msg_pos(&store.read(cx).messages, &msg_id, &cli_id, ts) {
        scroll_and_flash(store, i, ts, cx);
        return;
    }
    let Some(tid) = store.read(cx).active.clone() else {
        if let Some(fb) = fallback {
            store.update(cx, |s, cx| {
                s.msg_preview_modal = Some(fb);
                cx.notify();
            });
        }
        return;
    };
    if ts <= 0 && msg_id.is_empty() && cli_id.is_empty() {
        store.update(cx, |s, cx| {
            if let Some(fb) = fallback {
                s.msg_preview_modal = Some(fb);
                cx.notify();
            } else {
                let msg = i18n::t(
                    s.lang(),
                    "Tin nhắn không có trong trang hiện tại",
                    "Message is not on the current page",
                );
                s.show_toast(msg, true, cx);
            }
        });
        return;
    }

    let (sess_gen, seq, is_group, initial_merged) = store.update(cx, |s, _cx| {
        s.chat_seq = s.chat_seq.wrapping_add(1);
        s.load_older_busy = false;
        s.load_older_tid = None;
        s.load_newer_busy = false;
        s.load_newer_tid = None;
        let is_group = s.threads.iter().any(|t| t.id == tid && t.group);
        (s.session_gen, s.chat_seq, is_group, s.messages.clone())
    });

    cx.spawn(async move |cx: &mut AsyncApp| {
        // Nhánh nhanh O(log N): nếu có `ts > 0`, mở trực tiếp cửa sổ quanh `ts`
        // bằng 1 truy vấn SQLite duy nhất (`history_around`) thay vì cuộn từng trang.
        if ts > 0 {
            let tid_fast = tid.clone();
            if let Ok(Ok((mut win, has_older, has_newer))) =
                spawn_bg(async move { api::history_around(&tid_fast, ts, 35, 35).await }).await
            {
                dedupe_messages(&mut win);
                if find_msg_pos(&win, &msg_id, &cli_id, ts).is_some() {
                    let applied = store.update(cx, |s, cx| {
                        if !s.logged_in
                            || s.session_gen != sess_gen
                            || s.chat_seq != seq
                            || s.active.as_deref() != Some(tid.as_str())
                        {
                            return None;
                        }
                        s.messages = win;
                        s.has_older = has_older;
                        s.has_newer = has_newer;
                        s.at_bottom = !has_newer;
                        s.loading_chat = false;
                        let missing = if is_group {
                            collect_unresolved_group_sender_uids(s, &tid)
                        } else {
                            Vec::new()
                        };
                        cx.notify();
                        Some(missing)
                    });
                    let Some(missing_senders) = applied else {
                        return;
                    };
                    spawn_hydrate_group_senders(
                        store.clone(),
                        tid.clone(),
                        sess_gen,
                        missing_senders,
                        cx,
                    );
                    cx.background_executor()
                        .timer(Duration::from_millis(50))
                        .await;
                    let mid_chk = msg_id.clone();
                    let cid_chk = cli_id.clone();
                    cx.update(|cx| {
                        let pos_opt = {
                            let s = store.read(cx);
                            if !s.logged_in
                                || s.session_gen != sess_gen
                                || s.chat_seq != seq
                                || s.active.as_deref() != Some(tid.as_str())
                            {
                                None
                            } else {
                                find_msg_pos(&s.messages, &mid_chk, &cid_chk, ts)
                            }
                        };
                        if let Some(pos) = pos_opt {
                            scroll_and_flash(store, pos, ts, cx);
                        }
                    });
                    return;
                }
            }
        }

        let tid_bg = tid.clone();
        let mid_bg = msg_id.clone();
        let cid_bg = cli_id.clone();
        let (merged, exhausted) = spawn_bg(async move {
            let mut merged = initial_merged;
            let mut exhausted = false;
            for _ in 0..10 {
                let Some(oldest) = merged.first().map(|m| m.ts) else {
                    break;
                };
                if ts > 0 && oldest <= ts {
                    break;
                }
                let Ok(older) = api::history_before(&tid_bg, oldest).await else {
                    break;
                };
                if older.is_empty() {
                    exhausted = true;
                    break;
                }
                let mut added = 0usize;
                for m in older {
                    let dup = merged.iter().any(|x| {
                        (!m.id.is_empty() && x.id == m.id)
                            || (!m.cli_id.is_empty() && x.cli_id == m.cli_id)
                            || (x.ts == m.ts && x.text == m.text && x.sender == m.sender)
                    });
                    if !dup {
                        merged.push(m);
                        added += 1;
                    }
                }
                if added == 0 {
                    break;
                }
                merged.sort_by_key(|m| m.ts);
                if find_msg_pos(&merged, &mid_bg, &cid_bg, ts).is_some() {
                    break;
                }
            }
            (merged, exhausted)
        })
        .await
        .unwrap_or_else(|_| (Vec::new(), false));

        let found_in_merged = find_msg_pos(&merged, &msg_id, &cli_id, ts).is_some();
        let applied = store.update(cx, |s, cx| {
            if !s.logged_in
                || s.session_gen != sess_gen
                || s.chat_seq != seq
                || s.active.as_deref() != Some(tid.as_str())
            {
                return None;
            }
            if exhausted {
                s.has_older = false;
            }
            if found_in_merged {
                s.messages = merged;
                let missing = if is_group {
                    collect_unresolved_group_sender_uids(s, &tid)
                } else {
                    Vec::new()
                };
                cx.notify();
                Some(Some(missing))
            } else {
                if let Some(fb) = fallback {
                    s.msg_preview_modal = Some(fb);
                    cx.notify();
                } else {
                    let msg = i18n::t(
                        s.lang(),
                        "Tin nhắn nằm quá xa hoặc đã bị xoá",
                        "Message is too far back or has been deleted",
                    );
                    s.show_toast(msg, true, cx);
                }
                Some(None)
            }
        });
        let Some(Some(missing_senders)) = applied else {
            return;
        };
        spawn_hydrate_group_senders(store.clone(), tid.clone(), sess_gen, missing_senders, cx);
        cx.background_executor()
            .timer(Duration::from_millis(60))
            .await;
        cx.update(|cx| {
            let pos_opt = {
                let s = store.read(cx);
                if !s.logged_in
                    || s.session_gen != sess_gen
                    || s.chat_seq != seq
                    || s.active.as_deref() != Some(tid.as_str())
                {
                    None
                } else {
                    find_msg_pos(&s.messages, &msg_id, &cli_id, ts)
                }
            };
            if let Some(pos) = pos_opt {
                scroll_and_flash(store, pos, ts, cx);
            }
        });
    })
    .detach();
}

/// Quay tức thì từ cửa sổ lịch sử cũ (`has_newer == true`) về các tin nhắn mới nhất.
pub fn jump_to_latest(store: Entity<AppStore>, cx: &mut App) {
    let prepared = store.update(cx, |s, cx| {
        if !s.logged_in {
            return None;
        }
        let tid = s.active.clone()?;
        s.chat_seq = s.chat_seq.wrapping_add(1);
        let seq = s.chat_seq;
        s.has_newer = false;
        s.load_newer_busy = false;
        s.load_newer_tid = None;
        s.load_older_busy = false;
        s.load_older_tid = None;
        s.at_bottom = true;
        s.unread_below = 0;
        let mut had_cached = false;
        if let Some(mut local) = api::history_cached_only(&tid) {
            dedupe_messages(&mut local);
            if !local.is_empty() {
                had_cached = true;
                s.has_older = local.len() >= INITIAL_CHAT_LIMIT;
                s.messages = local;
            }
        }
        s.scroll_seq = s.scroll_seq.wrapping_add(1);
        cx.emit(AppEvent::ScrollChatBottom);
        cx.notify();
        let is_group = s.threads.iter().any(|t| t.id == tid && t.group);
        Some((s.session_gen, seq, tid, is_group, had_cached))
    });
    let Some((sess_gen, seq, tid, is_group, _had_cached)) = prepared else {
        return;
    };
    mark_active_read_now(store.clone(), cx);
    cx.spawn(async move |cx: &mut AsyncApp| {
        let tid_bg = tid.clone();
        let Ok(Ok(mut fresh)) =
            spawn_bg(async move { api::history_local_fresh_async(&tid_bg).await }).await
        else {
            return;
        };
        dedupe_messages(&mut fresh);
        let missing_opt = store.update(cx, |s, cx| {
            if !s.logged_in
                || s.session_gen != sess_gen
                || s.chat_seq != seq
                || s.active.as_deref() != Some(tid.as_str())
                || s.has_newer
            {
                return None;
            }
            if !fresh.is_empty() && s.messages != fresh {
                s.has_older = fresh.len() >= INITIAL_CHAT_LIMIT;
                s.messages = fresh;
                api::update_thread_msg_cache(&tid, &s.messages);
                s.scroll_seq = s.scroll_seq.wrapping_add(1);
                s.at_bottom = true;
                cx.emit(AppEvent::ScrollChatBottom);
            }
            let missing = if is_group {
                collect_unresolved_group_sender_uids(s, &tid)
            } else {
                Vec::new()
            };
            cx.notify();
            Some(missing)
        });
        if let Some(missing) = missing_opt {
            spawn_hydrate_group_senders(store, tid, sess_gen, missing, cx);
        }
    })
    .detach();
}

// ---------------------------------------------------------------------------
// Nhắc hẹn (Reminders) & Giao việc (Todos)
// ---------------------------------------------------------------------------

pub fn reminder_now(store: Entity<AppStore>, cx: &mut App) {
    let prepared = store.update(cx, |s, cx| {
        if !s.logged_in {
            return None;
        }
        let tid = s.active.clone()?;
        let title = s.reminder_title.trim().to_string();
        if title.is_empty() {
            let msg = i18n::t(s.lang(), "Nhập nội dung nhắc hẹn", "Enter reminder content");
            s.show_toast(msg, true, cx);
            return None;
        }
        let delay_mins = s.reminder_delay_mins.max(1);
        let start_ms = now_ms() + delay_mins * 60_000;
        Some((s.session_gen, tid, title, start_ms))
    });
    let Some((sess_gen, tid, title, start_ms)) = prepared else {
        return;
    };
    cx.spawn(async move |cx: &mut AsyncApp| {
        let tid_bg = tid.clone();
        let res = spawn_bg(async move {
            api::reminder_create_at(&tid_bg, &title, start_ms).await?;
            Ok::<_, String>(api::reminders(&tid_bg).await)
        })
        .await
        .unwrap_or_else(|e| Err(e.to_string()));
        match res {
            Ok(list) => {
                let valid = store.update(cx, |s, cx| {
                    if !s.logged_in || s.session_gen != sess_gen {
                        return false;
                    }
                    s.reminder_title.clear();
                    if s.active.as_deref() == Some(tid.as_str()) {
                        s.reminders = list;
                    }
                    let msg = i18n::t(s.lang(), "Đã tạo nhắc hẹn", "Reminder created");
                    s.show_toast(msg, false, cx);
                    true
                });
                if valid {
                    cx.update(|cx| load_notifications_now(store, cx));
                }
            }
            Err(e) => store.update(cx, |s, cx| {
                if s.logged_in && s.session_gen == sess_gen {
                    s.show_toast(e, true, cx);
                }
            }),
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
            Ok::<_, String>(api::reminders(&tid_bg).await)
        })
        .await
        .unwrap_or_else(|e| Err(e.to_string()));
        match res {
            Ok(list) => {
                let valid = store.update(cx, |s, cx| {
                    if !s.logged_in || s.session_gen != sess_gen {
                        return false;
                    }
                    if s.active.as_deref() == Some(tid.as_str()) {
                        s.reminders = list;
                    }
                    let msg = i18n::t(s.lang(), "Đã xoá nhắc hẹn", "Reminder deleted");
                    s.show_toast(msg, false, cx);
                    true
                });
                if valid {
                    cx.update(|cx| load_notifications_now(store, cx));
                }
            }
            Err(e) => store.update(cx, |s, cx| {
                if s.logged_in && s.session_gen == sess_gen {
                    s.show_toast(e, true, cx);
                }
            }),
        }
    })
    .detach();
}

pub fn load_todos_now(store: Entity<AppStore>, cx: &mut App) {
    let sess_opt = store.update(cx, |s, cx| {
        if !s.logged_in || s.todo_loading {
            None
        } else {
            s.todo_loading = true;
            cx.notify();
            Some(s.session_gen)
        }
    });
    let Some(sess_gen) = sess_opt else {
        return;
    };
    cx.spawn(async move |cx: &mut AsyncApp| {
        let res = spawn_bg(api::todo_list())
            .await
            .unwrap_or_else(|e| Err(e.to_string()));
        store.update(cx, |s, cx| {
            if !s.logged_in || s.session_gen != sess_gen {
                return;
            }
            match res {
                Ok(list) => s.todos = list,
                Err(e) if e.contains("-69") => s.todos.clear(),
                Err(e) => {
                    let prefix = i18n::t(s.lang(), "Tải giao việc", "Load tasks failed");
                    s.show_toast(format!("{prefix}: {e}"), true, cx);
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
            let msg = i18n::t(s.lang(), "Nhập nội dung công việc", "Enter task content");
            s.show_toast(msg, true, cx);
        });
        return;
    }
    let assignees = if me.is_empty() { vec![] } else { vec![me] };
    cx.spawn(async move |cx: &mut AsyncApp| {
        let res =
            spawn_bg(
                async move { api::todo_create(&content, &assignees, 0, tid.as_deref()).await },
            )
            .await
            .unwrap_or_else(|e| Err(e.to_string()));
        match res {
            Ok(()) => {
                let valid = store.update(cx, |s, cx| {
                    if !s.logged_in || s.session_gen != sess_gen {
                        return false;
                    }
                    s.todo_draft.clear();
                    let msg = i18n::t(s.lang(), "Đã giao việc mới", "Task created");
                    s.show_toast(msg, false, cx);
                    true
                });
                if valid {
                    cx.update(|cx| load_todos_now(store, cx));
                }
            }
            Err(e) => store.update(cx, |s, cx| {
                if s.logged_in && s.session_gen == sess_gen {
                    s.show_toast(e, true, cx);
                }
            }),
        }
    })
    .detach();
}

pub fn todo_toggle_now(store: Entity<AppStore>, id: String, done: bool, cx: &mut App) {
    let sess_opt = store.update(cx, |s, cx| {
        if !s.logged_in {
            return None;
        }
        if let Some(t) = s.todos.iter_mut().find(|x| x.id == id) {
            t.done = done;
            cx.notify();
        }
        Some(s.session_gen)
    });
    let Some(sess_gen) = sess_opt else {
        return;
    };
    cx.spawn(async move |cx: &mut AsyncApp| {
        let res = spawn_bg(async move { api::todo_set_done(&id, done).await })
            .await
            .unwrap_or_else(|e| Err(e.to_string()));
        if let Err(e) = res {
            let valid = store.update(cx, |s, cx| {
                if !s.logged_in || s.session_gen != sess_gen {
                    return false;
                }
                s.show_toast(e, true, cx);
                true
            });
            if valid {
                cx.update(|cx| load_todos_now(store, cx));
            }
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
        let res = spawn_bg(async move { api::todo_delete(&id).await })
            .await
            .unwrap_or_else(|e| Err(e.to_string()));
        match res {
            Ok(()) => {
                store.update(cx, |s, cx| {
                    if !s.logged_in || s.session_gen != sess_gen {
                        return;
                    }
                    let msg = i18n::t(s.lang(), "Đã xoá công việc", "Task deleted");
                    s.show_toast(msg, false, cx);
                });
            }
            Err(e) => {
                let valid = store.update(cx, |s, cx| {
                    if !s.logged_in || s.session_gen != sess_gen {
                        return false;
                    }
                    s.show_toast(e, true, cx);
                    true
                });
                if valid {
                    cx.update(|cx| load_todos_now(store, cx));
                }
            }
        }
    })
    .detach();
}

pub fn todo_from_msg(store: Entity<AppStore>, idx: usize, cx: &mut App) {
    let (content, tid) = {
        let s = store.read(cx);
        let Some(m) = msg_at(s, idx) else { return };
        let content = if m.text.trim().is_empty() {
            api::preview_text(&m)
        } else {
            m.text.chars().take(180).collect()
        };
        (content, s.active.clone())
    };
    todo_create_now(store, content, tid, cx);
}

// ---------------------------------------------------------------------------
// Copy, trả lời, chi tiết trạng thái tin, nhắc hẹn nhanh, tải/mở tệp, Lightbox
// ---------------------------------------------------------------------------

pub fn copy_text(store: Entity<AppStore>, text: String, cx: &mut App) {
    let ok = copy_to_clipboard(&text);
    store.update(cx, |s, cx| {
        let msg = if ok {
            i18n::t(s.lang(), "Đã copy tin nhắn", "Copied to clipboard")
        } else {
            i18n::t(
                s.lang(),
                "Không copy được vào clipboard",
                "Could not copy to clipboard",
            )
        };
        s.show_toast(msg, !ok, cx);
    });
}

pub fn reply_to_msg(store: Entity<AppStore>, idx: usize, cx: &mut App) {
    store.update(cx, |s, cx| {
        if s.is_active_group_send_locked() {
            return;
        }
        let Some(m) = msg_at(s, idx) else { return };
        if m.text.trim().is_empty() && m.attachment.is_none() && m.sticker.is_none() {
            return;
        }
        s.sticker_open = false;
        s.reply_to = Some(m);
        cx.emit(AppEvent::FocusComposer);
        cx.notify();
    });
}

pub fn open_msg_detail(store: Entity<AppStore>, idx: usize, cx: &mut App) {
    let prepared = store.update(cx, |s, cx| {
        if !s.logged_in {
            return None;
        }
        let m = msg_at(s, idx)?;
        let tid = s.active.clone()?;
        let is_group = s
            .threads
            .iter()
            .find(|t| t.id == tid)
            .map(|t| t.group)
            .unwrap_or(false);
        let cached = api::get_msg_status_cached(&tid);
        let member_ids: Vec<String> = if s.group_info.id == tid {
            s.group_info
                .members
                .iter()
                .map(|m| m.uid.clone())
                .filter(|id| !id.is_empty())
                .collect()
        } else {
            Vec::new()
        };
        s.msg_detail = Some(MsgDetailState {
            idx,
            loading: true,
            entries: cached,
            error: None,
        });
        cx.notify();
        Some((s.session_gen, tid, is_group, member_ids, m.id, m.cli_id, m.ts))
    });
    let Some((sess_gen, tid, is_group, mut member_ids, msg_id, cli_id, ts)) = prepared else {
        return;
    };

    cx.spawn(async move |cx: &mut AsyncApp| {
        let tid_bg = tid.clone();
        let (loaded_gi, status_res) = spawn_bg(async move {
            let mut loaded_gi = None;
            if is_group && member_ids.is_empty() {
                let gi = api::group_info(&tid_bg).await;
                member_ids = gi
                    .members
                    .iter()
                    .map(|m| m.uid.clone())
                    .filter(|id| !id.is_empty())
                    .collect();
                loaded_gi = Some(gi);
            }
            let res = api::get_msg_status(&tid_bg, &member_ids).await;
            (loaded_gi, res)
        })
        .await
        .unwrap_or_else(|e| (None, Err(e.to_string())));

        store.update(cx, |s, cx| {
            if !s.logged_in || s.session_gen != sess_gen {
                return;
            }
            if let Some(gi) = loaded_gi {
                s.cache_group_info(tid.clone(), gi.clone());
                if s.active.as_deref() == Some(tid.as_str()) {
                    s.set_group_info(gi);
                }
            }
            if s.active.as_deref() != Some(tid.as_str()) {
                return;
            }
            let resolved_idx = find_msg_pos(&s.messages, &msg_id, &cli_id, ts).unwrap_or(idx);
            match status_res {
                Ok(entries) => {
                    let max_seen = entries.iter().map(|e| e.seen_msg_id).max().unwrap_or(0);
                    let max_deliv = entries.iter().map(|e| e.deliver_msg_id).max().unwrap_or(0);
                    if max_seen > 0 || max_deliv > 0 {
                        let mut changed = false;
                        for m in s.messages.iter_mut() {
                            if !m.mine {
                                continue;
                            }
                            if let Ok(mid) = m.id.trim().parse::<i64>() {
                                if mid > 0 {
                                    let seen = max_seen > 0 && mid <= max_seen;
                                    let deliv = seen || (max_deliv > 0 && mid <= max_deliv);
                                    if seen && !m.seen {
                                        m.seen = true;
                                        changed = true;
                                    }
                                    if deliv && !m.delivered {
                                        m.delivered = true;
                                        changed = true;
                                    }
                                }
                            }
                        }
                        if changed {
                            s.bump_messages_rev();
                        }
                    }
                    if let Some(cur) = s.msg_detail.as_ref() {
                        if cur.idx == idx || cur.idx == resolved_idx {
                            s.msg_detail = Some(MsgDetailState {
                                idx: resolved_idx,
                                loading: false,
                                entries,
                                error: None,
                            });
                        }
                    }
                }
                Err(e) => {
                    if let Some(cur) = s.msg_detail.as_mut() {
                        if cur.idx == idx || cur.idx == resolved_idx {
                            cur.idx = resolved_idx;
                            cur.loading = false;
                            cur.error = Some(e);
                        }
                    }
                }
            }
            cx.notify();
        });
    })
    .detach();
}

/// Tải/đọc ảnh gốc từ cache hoặc CDN, xoay theo `rot` (0/90/180/270) nếu cần và ghi vào clipboard.
pub fn copy_image_url_now(store: Entity<AppStore>, url: String, rot: u32, cx: &mut App) {
    let clean = url.trim().to_string();
    if clean.is_empty() {
        return;
    }
    cx.spawn(async move |cx: &mut AsyncApp| {
        let res: Result<(), String> = spawn_bg(async move {
            let raw_bytes: Vec<u8> = if clean.starts_with("data:") {
                zalo_app::media::decode_data_image_uri(&clean)
                    .map(|(_, bytes)| bytes)
                    .ok_or_else(|| "Dữ liệu hình ảnh không hợp lệ".to_string())?
            } else if clean.starts_with("http://")
                || clean.starts_with("https://")
                || clean.starts_with("zasset://")
                || clean.starts_with("/zasset/")
            {
                api::photo_thumb_bytes(&clean, 0)
                    .await
                    .ok_or_else(|| "Không tải được dữ liệu hình ảnh".to_string())?
            } else {
                let path_str = clean.strip_prefix("file://").unwrap_or(&clean);
                tokio::fs::read(path_str)
                    .await
                    .map_err(|e| e.to_string())?
            };
            tokio::task::spawn_blocking(move || {
                let mut dyn_img =
                    image::load_from_memory(&raw_bytes).map_err(|e| e.to_string())?;
                dyn_img = match rot % 360 {
                    90 => dyn_img.rotate90(),
                    180 => dyn_img.rotate180(),
                    270 => dyn_img.rotate270(),
                    _ => dyn_img,
                };
                let rgba = dyn_img.to_rgba8();
                let (w, h) = rgba.dimensions();
                let mut png_buf = Vec::new();
                {
                    use image::codecs::png::{CompressionType, FilterType, PngEncoder};
                    use image::ImageEncoder as _;
                    let enc = PngEncoder::new_with_quality(
                        &mut png_buf,
                        CompressionType::Fast,
                        FilterType::Sub,
                    );
                    enc.write_image(&rgba, w, h, image::ExtendedColorType::Rgba8)
                        .map_err(|e| e.to_string())?;
                }
                if copy_image_to_clipboard(&png_buf, w as usize, h as usize, rgba.into_raw()) {
                    Ok(())
                } else {
                    Err("Không ghi được hình ảnh vào clipboard".to_string())
                }
            })
            .await
            .map_err(|e| e.to_string())?
        })
        .await
        .unwrap_or_else(|e| Err(e.to_string()));

        store.update(cx, |s, cx| match res {
            Ok(()) => s.show_toast(
                i18n::t(s.lang(), "Đã sao chép hình ảnh", "Image copied to clipboard"),
                false,
                cx,
            ),
            Err(e) => s.show_toast(e, true, cx),
        });
    })
    .detach();
}

pub fn copy_msg(store: Entity<AppStore>, idx: usize, cx: &mut App) {
    let target = {
        let s = store.read(cx);
        let Some(m) = msg_at(s, idx) else { return };
        if let Some(att) = m
            .attachment
            .as_ref()
            .filter(|a| matches!(a.kind.as_str(), "image" | "gif"))
        {
            let img_url = if !att.url.trim().is_empty() {
                att.url.clone()
            } else if !att.href.trim().is_empty() {
                att.href.clone()
            } else {
                att.thumb.clone()
            };
            if !img_url.trim().is_empty() {
                let rot = crate::ui::media::rot_get(&s.media_rot, &img_url);
                Some(Ok((img_url, rot)))
            } else {
                None
            }
        } else {
            let text = if m.text.trim().is_empty() {
                api::preview_text(&m)
            } else {
                m.text
            };
            Some(Err(text))
        }
    };
    match target {
        Some(Ok((img_url, rot))) => copy_image_url_now(store, img_url, rot, cx),
        Some(Err(text)) => copy_text(store, text, cx),
        None => {}
    }
}

pub fn remind_msg(store: Entity<AppStore>, idx: usize, cx: &mut App) {
    let (sess_gen, tid, title) = {
        let s = store.read(cx);
        if !s.logged_in {
            return;
        }
        let Some(m) = msg_at(s, idx) else { return };
        let Some(tid) = s.active.clone() else {
            return;
        };
        let title = if m.text.trim().is_empty() {
            api::preview_text(&m)
        } else {
            m.text
        };
        (s.session_gen, tid, title)
    };
    let start = now_ms() + 10 * 60 * 1000;
    cx.spawn(async move |cx: &mut AsyncApp| {
        let tid_bg = tid.clone();
        let res = spawn_bg(async move { api::reminder_create_at(&tid_bg, &title, start).await })
            .await
            .unwrap_or_else(|e| Err(e.to_string()));
        match res {
            Ok(()) => {
                let show_info = store.update(cx, |s, cx| {
                    if !s.logged_in || s.session_gen != sess_gen {
                        return false;
                    }
                    let msg = i18n::t(
                        s.lang(),
                        "Đã tạo nhắc hẹn sau 10 phút",
                        "Reminder set for 10 minutes from now",
                    );
                    s.show_toast(msg, false, cx);
                    s.show_info
                });
                if show_info {
                    let tid_r = tid.clone();
                    let list = spawn_bg(async move { api::reminders(&tid_r).await })
                        .await
                        .unwrap_or_default();
                    store.update(cx, |s, cx| {
                        if s.logged_in
                            && s.session_gen == sess_gen
                            && s.active.as_deref() == Some(tid.as_str())
                        {
                            s.reminders = list;
                            cx.notify();
                        }
                    });
                }
            }
            Err(e) => store.update(cx, |s, cx| {
                if s.logged_in && s.session_gen == sess_gen {
                    s.show_toast(e, true, cx);
                }
            }),
        }
    })
    .detach();
}

/// Ghi bền (JSON theo tài khoản) ánh xạ URL → đường dẫn đã lưu ngoài kho nội bộ
/// (hình/video/folder) để trạng thái "đã lưu / Mở thư mục" còn sau khi khởi động lại.
/// `uid` chốt tại thời điểm gọi để tác vụ nền không ghi nhầm tài khoản sau khi đổi acc.
fn remember_saved_file(uid: String, url: String, path: String) {
    if url.trim().is_empty() || path.trim().is_empty() {
        return;
    }
    drop(spawn_bg(async move {
        api::remember_saved_file(&uid, &url, &path);
    }));
}

/// Nạp lại trạng thái đã lưu (hình/video/folder) sau khi đăng nhập hoặc khởi động app.
/// Chốt `(session_gen, uid)` trước khi đọc đĩa và kiểm tra lại khi áp vào store để
/// không rò bản ghi của tài khoản cũ sang tài khoản mới.
pub async fn hydrate_saved_files_async(store: Entity<AppStore>, cx: &mut AsyncApp) {
    let (sess_gen, uid) = store.read_with(cx, |s, _| (s.session_gen, s.my_uid.clone()));
    let load_uid = uid.clone();
    let loaded = spawn_bg(async move { api::load_saved_file_records(&load_uid) })
        .await
        .unwrap_or_default();
    if loaded.is_empty() {
        return;
    }
    let _ = store.update(cx, |s, cx| {
        if !s.logged_in || s.session_gen != sess_gen {
            return;
        }
        if !uid.is_empty() && !s.my_uid.is_empty() && s.my_uid != uid {
            return;
        }
        let mut changed = false;
        for (url, path) in loaded {
            if !s.saved_files.contains_key(&url) {
                s.saved_files.insert(url, path);
                changed = true;
            }
        }
        if changed {
            cx.notify();
        }
    });
}

/// Lưu tệp ra thư mục người dùng chọn qua hộp thoại Save As gốc của OS:
/// - Mặc định trỏ sẵn vào thư mục Download đã chọn (hoặc tự nhận diện `Downloads` của OS).
/// - Nếu đã trùng tên trong thư mục đích, tự động gợi ý `ten (1).ext`, `ten (2).ext`…
/// - Nếu tệp đã có trong kho tài khoản (`accounts/<uid>/files/...`) thì copy tức thì không tải mạng lại;
///   chưa có thì stream trực tiếp không giới hạn dung lượng.
pub fn download_file_save_as(store: Entity<AppStore>, url: String, name: String, cx: &mut App) {
    let (logged_in, sess_gen, lang) = {
        let s = store.read(cx);
        (s.logged_in, s.session_gen, s.lang())
    };
    if !logged_in {
        return;
    }
    let url = url.trim().to_string();
    if url.is_empty() {
        store.update(cx, |s, cx| {
            let msg = i18n::t(
                s.lang(),
                "Tin nhắn không có link để tải tệp",
                "Message has no link to download file",
            );
            s.show_toast(msg, true, cx);
        });
        return;
    }
    let name_clean = if name.trim().is_empty() {
        file_name_hint("file", "", &url)
    } else {
        name.trim().to_string()
    };
    let dlg_title = i18n::t(lang, "Lưu tệp về máy", "Save file as").to_string();

    cx.spawn(async move |cx: &mut AsyncApp| {
        let default_dir = crate::system::window_state::effective_download_dir();
        let suggested = api::next_download_file_name(&default_dir, &name_clean);
        let picked = spawn_bg(async move {
            crate::app::save_file_dialog_native(&dlg_title, &default_dir, &suggested).await
        })
        .await
        .ok()
        .flatten();
        let Some(dest_path) = picked else {
            return;
        };

        let (started, active_tid) = store.update(cx, |s, cx| {
            if !s.logged_in
                || s.session_gen != sess_gen
                || s.downloading_files.contains(&url)
            {
                return (false, String::new());
            }
            s.downloading_files.insert(url.clone());
            let tid = s.active.clone().unwrap_or_default();
            cx.notify();
            (true, tid)
        });
        if !started {
            return;
        }

        let url_bg = url.clone();
        let dest_bg = dest_path.clone();
        let tid_bg = active_tid.clone();
        let res = spawn_bg(async move {
            api::export_media_to_path(&tid_bg, &url_bg, &dest_bg).await
        })
        .await
        .unwrap_or_else(|e| Err(e.to_string()));

        let reload_info = store.update(cx, |s, cx| {
            s.downloading_files.remove(&url);
            if !s.logged_in || s.session_gen != sess_gen {
                return false;
            }
            match res {
                Ok(saved_path) => {
                    // Cập nhật `saved_files` để bubble & Info sidebar chuyển ngay sang "Đã tải"
                    // với nút Mở tệp / Mở thư mục trỏ thẳng tới file vừa lưu trong Downloads!
                    s.saved_files.insert(url.clone(), saved_path.clone());
                    remember_saved_file(s.my_uid.clone(), url.clone(), saved_path.clone());
                    let fname = Path::new(&saved_path)
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or(name_clean);
                    let prefix = i18n::t(s.lang(), "Đã lưu", "Saved");
                    s.show_toast(format!("{prefix}: {fname}"), false, cx);
                    s.show_info
                }
                Err(e) => {
                    s.show_toast(e, true, cx);
                    false
                }
            }
        });
        if reload_info {
            cx.update(|cx| load_info_now(store, cx));
        }
    })
    .detach();
}

/// Luồng tải & mở tệp thống nhất toàn app:
/// - `open_after == true` (click trực tiếp vào tệp): lưu thẳng vào kho riêng của tài khoản
///   (`accounts/<uid>/files/<thread_id>/<key>/<tên_gốc>`) rồi mở ngay bằng ứng dụng mặc định.
/// - `open_after == false` (bấm nút tải `⬇` / chuột phải "Lưu về máy"): mở Save Dialog trỏ sẵn
///   vào thư mục Download mặc định với tên gợi ý tự đánh số `(n+1)` nếu trùng.
pub fn open_or_download_file(
    store: Entity<AppStore>,
    url: String,
    name: String,
    known_local: String,
    open_after: bool,
    cx: &mut App,
) {
    if !open_after {
        download_file_save_as(store, url, name, cx);
        return;
    }

    let known = known_local.trim().to_string();
    if !known.is_empty() && Path::new(&known).exists() {
        if !url.trim().is_empty() {
            store.update(cx, |s, cx| {
                let u = url.trim().to_string();
                s.saved_files.insert(u.clone(), known.clone());
                remember_saved_file(s.my_uid.clone(), u, known.clone());
                cx.notify();
            });
        }
        open_local(&known);
        return;
    }

    let url = url.trim().to_string();
    if url.is_empty() {
        store.update(cx, |s, cx| {
            let msg = i18n::t(
                s.lang(),
                "Tin nhắn không có link để tải tệp",
                "Message has no link to download file",
            );
            s.show_toast(msg, true, cx);
        });
        return;
    }

    if let Some(existing) = store.read(cx).saved_files.get(&url).cloned() {
        if !existing.is_empty() && Path::new(&existing).exists() {
            open_local(&existing);
            return;
        }
    }

    let (started, sess_gen, active_tid) = store.update(cx, |s, cx| {
        if !s.logged_in || s.downloading_files.contains(&url) {
            return (false, 0, String::new());
        }
        s.downloading_files.insert(url.clone());
        let tid = s.active.clone().unwrap_or_default();
        cx.notify();
        (true, s.session_gen, tid)
    });
    if !started {
        return;
    }

    let name_clean = if name.trim().is_empty() {
        file_name_hint("file", "", &url)
    } else {
        name.trim().to_string()
    };

    cx.spawn(async move |cx: &mut AsyncApp| {
        let url_bg = url.clone();
        let name_bg = name_clean.clone();
        let tid_bg = active_tid.clone();
        let res = spawn_bg(async move {
            if let Some(local) = api::lookup_saved_file(&name_bg, &url_bg).await {
                if !local.is_empty() && Path::new(&local).exists() {
                    return Ok((local, true));
                }
            }
            let path = api::save_media_for_thread(&tid_bg, "", "", &url_bg, &name_bg).await?;
            Ok::<_, String>((path, false))
        })
        .await
        .unwrap_or_else(|e| Err(e.to_string()));

        let reload_info = store.update(cx, |s, cx| {
            s.downloading_files.remove(&url);
            if !s.logged_in || s.session_gen != sess_gen {
                return false;
            }
            match res {
                Ok((path, from_cache)) => {
                    s.saved_files.insert(url.clone(), path.clone());
                    remember_saved_file(s.my_uid.clone(), url.clone(), path.clone());
                    open_local(&path);
                    if !from_cache {
                        let prefix = i18n::t(s.lang(), "Đã tải", "Downloaded");
                        s.show_toast(format!("{prefix}: {name_clean}"), false, cx);
                        s.show_info
                    } else {
                        cx.notify();
                        false
                    }
                }
                Err(e) => {
                    s.show_toast(e, true, cx);
                    false
                }
            }
        });
        if reload_info {
            cx.update(|cx| load_info_now(store, cx));
        }
    })
    .detach();
}

/// Mở tin nhắn thư mục Zalo PC (`fType = 2`):
/// - Nếu đã có thư mục trên máy (thư mục gốc do máy mình gửi, hoặc đã giải nén trước đó) → mở thẳng trình quản lý tệp.
/// - Nếu chưa có → tải `.zip`, tự giải nén sạch vào thư mục tải xuống mặc định, lưu đường dẫn thư mục rồi mở ngay.
pub fn open_or_download_folder(
    store: Entity<AppStore>,
    url: String,
    name: String,
    known_local: String,
    cx: &mut App,
) {
    static DL_TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let known = known_local.trim().to_string();
    let url = url.trim().to_string();
    let existing_cached = if !url.is_empty() {
        store.read(cx).saved_files.get(&url).cloned().unwrap_or_default()
    } else {
        String::new()
    };

    if url.is_empty() && known.is_empty() {
        store.update(cx, |s, cx| {
            let msg = i18n::t(
                s.lang(),
                "Tin nhắn không có link để tải thư mục",
                "Message has no link to download folder",
            );
            s.show_toast(msg, true, cx);
        });
        return;
    }

    let (started, sess_gen, active_tid) = store.update(cx, |s, cx| {
        if !s.logged_in || (!url.is_empty() && s.downloading_files.contains(&url)) {
            return (false, 0, String::new());
        }
        if !url.is_empty() {
            s.downloading_files.insert(url.clone());
        }
        let tid = s.active.clone().unwrap_or_default();
        cx.notify();
        (true, s.session_gen, tid)
    });
    if !started {
        return;
    }

    let name_clean = if name.trim().is_empty() {
        file_name_hint("file", "", &url)
    } else {
        name.trim().to_string()
    };
    let folder_display = crate::app::folder_zip::safe_folder_display_name(&name_clean);
    let seq = DL_TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);

    cx.spawn(async move |cx: &mut AsyncApp| {
        let url_bg = url.clone();
        let name_bg = name_clean.clone();
        let folder_bg = folder_display.clone();
        let tid_bg = active_tid.clone();
        let known_bg = known.clone();
        let existing_bg = existing_cached.clone();
        let res = spawn_bg(async move {
            // 1) Kiểm tra đường dẫn sẵn có trên máy ở luồng blocking (tuyệt đối không chặn UI).
            let local_hit = tokio::task::spawn_blocking(move || {
                if !known_bg.is_empty() && Path::new(&known_bg).is_dir() {
                    return Some(known_bg);
                }
                if !existing_bg.is_empty() && Path::new(&existing_bg).is_dir() {
                    return Some(existing_bg);
                }
                None
            })
            .await
            .ok()
            .flatten();
            if let Some(local) = local_hit {
                return Ok((local, true));
            }
            if url_bg.is_empty() {
                return Err("Thư mục cục bộ không còn tồn tại".to_string());
            }
            if let Some(local) = api::lookup_saved_file(&name_bg, &url_bg).await {
                let local_chk = local.clone();
                let is_dir = tokio::task::spawn_blocking(move || {
                    !local_chk.is_empty() && Path::new(&local_chk).is_dir()
                })
                .await
                .unwrap_or(false);
                if is_dir {
                    return Ok((local, true));
                }
            }
            // 2) Tải file `.zip` tạm về `paste/folder-dl-*`, giải nén vào thư mục tải xuống, rồi xoá zip tạm.
            let tmp_dir = api::paste_dir().join(format!("folder-dl-{}-{seq}", now_ms()));
            let _ = tokio::fs::create_dir_all(&tmp_dir).await;
            let zip_tmp = tmp_dir.join(format!("{folder_bg}.zip"));
            let dl_res = api::export_media_to_path(&tid_bg, &url_bg, &zip_tmp).await;
            if let Err(e) = dl_res {
                let _ = tokio::fs::remove_dir_all(&tmp_dir).await;
                return Err(e);
            }
            let zip_size = tokio::fs::metadata(&zip_tmp)
                .await
                .map(|m| m.len())
                .unwrap_or(0);
            let zip_for_extract = zip_tmp.clone();
            let folder_for_extract = folder_bg.clone();
            let extracted = tokio::task::spawn_blocking(move || {
                let download_root = crate::system::window_state::effective_download_dir();
                crate::app::folder_zip::extract_folder_zip(
                    &zip_for_extract,
                    &download_root,
                    &folder_for_extract,
                )
            })
            .await
            .map_err(|e| e.to_string())
            .and_then(|r| r.map_err(|e| e.to_string()));
            let _ = tokio::fs::remove_dir_all(&tmp_dir).await;

            let dir_path = extracted?;
            let dir_for_reg = dir_path.clone();
            let _ = tokio::task::spawn_blocking(move || {
                api::register_local_folder(&tid_bg, &url_bg, &folder_bg, &dir_for_reg, zip_size);
            })
            .await;
            Ok::<_, String>((dir_path.to_string_lossy().into_owned(), false))
        })
        .await
        .unwrap_or_else(|e| Err(e.to_string()));

        store.update(cx, |s, cx| {
            if !url.is_empty() {
                s.downloading_files.remove(&url);
            }
            if !s.logged_in || s.session_gen != sess_gen {
                return;
            }
            match res {
                Ok((dir_path, from_cache)) => {
                    if !url.is_empty() {
                        s.saved_files.insert(url.clone(), dir_path.clone());
                        remember_saved_file(s.my_uid.clone(), url.clone(), dir_path.clone());
                    }
                    open_local(&dir_path);
                    if !from_cache {
                        let prefix = i18n::t(s.lang(), "Đã giải nén thư mục", "Extracted folder");
                        s.show_toast(format!("{prefix}: {folder_display}"), false, cx);
                    } else {
                        cx.notify();
                    }
                }
                Err(e) => {
                    s.show_toast(e, true, cx);
                }
            }
        });
    })
    .detach();
}

pub fn view_outside(store: Entity<AppStore>, url: String, name: String, cx: &mut App) {
    open_or_download_file(store, url, name, String::new(), true, cx);
}

/// Tải tệp/media của tin nhắn `idx`; nếu `idx` thuộc một cụm album nhiều ảnh hoặc nhiều video thì
/// tải toàn bộ các mục trong cụm một lượt về thư mục tải xuống mặc định.
pub fn download_msg_media(store: Entity<AppStore>, idx: usize, cx: &mut App) {
    let (sess_gen, tid, items) = {
        let s = store.read(cx);
        if !s.logged_in {
            return;
        }
        let is_group = s.active_thread().is_some_and(|t| t.group);
        let tid = s.active.clone().unwrap_or_default();
        let run = crate::ui::rows::media_run_for_idx(&s.messages, is_group, idx);
        let mut items: Vec<(String, String)> = Vec::new();
        for (seq, i) in run.into_iter().enumerate() {
            let Some(m) = s.messages.get(i) else { continue };
            let Some(mm) = crate::ui::menu::media_menu_of(m) else {
                continue;
            };
            if !mm.savable || mm.url.trim().is_empty() {
                continue;
            }
            let name = if seq == 0 {
                mm.name
            } else if let Some((stem, ext)) = mm.name.rsplit_once('.') {
                format!("{stem}_{}.{ext}", seq + 1)
            } else {
                format!("{}_{}", mm.name, seq + 1)
            };
            items.push((mm.url, name));
        }
        (s.session_gen, tid, items)
    };
    if items.is_empty() {
        return;
    }
    if items.len() == 1 {
        let (url, name) = items.into_iter().next().unwrap();
        let is_photo = store.read(cx).messages.get(idx)
            .and_then(|message| message.attachment.as_ref())
            .is_some_and(|attachment| matches!(attachment.kind.as_str(), "image" | "gif"));
        if is_photo {
            download_file_save_as(store, url, name, cx);
        } else {
            open_or_download_file(store, url, name, String::new(), false, cx);
        }
        return;
    }

    let total = items.len();
    // Cụm media → tải vào MỘT thư mục con riêng trong thư mục tải xuống
    // (`Downloads/Zalux <tên hội thoại> <ddMM-HHmmss>/`) để mở thư mục là thấy
    // nguyên cụm một chỗ, không rải từng ảnh giữa các file tải khác.
    let thread_name = store
        .read(cx)
        .threads
        .iter()
        .find(|t| t.id == tid)
        .map(|t| t.name.clone())
        .unwrap_or_default();
    let cluster_label = {
        let ts = chrono_like_stamp();
        let mut label = format!("Zalux {thread_name} {ts}");
        label = label
            .chars()
            .map(|c| match c {
                '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '-',
                _ => c,
            })
            .collect::<String>();
        // Windows không cho phép thư mục kết thúc bằng `.`/space; ts ở cuối nên
        // luôn kết thúc bằng số — trim chỉ để phòng tên hội thoại rỗng/rìa.
        label
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .trim_end_matches(['.', ' '])
            .to_string()
    };
    store.update(cx, |s, cx| {
        let msg = if s.lang().is_en() {
            format!("Downloading {total} items…")
        } else {
            format!("Đang tải toàn bộ {total} mục…")
        };
        s.show_toast(msg, false, cx);
    });

    cx.spawn(async move |cx: &mut AsyncApp| {
        let saved_pairs = spawn_bg(async move {
            let mut dir = crate::system::window_state::effective_download_dir();
            // #0112: KHÔNG canonicalize — trên Windows nó trả verbatim `\\?\C:\...`
            // khiến explorer /select + open::that không mở đúng thư mục cụm (#96).
            // Chỉ cần tuyệt đối hoá đường dẫn tương đối do người dùng cấu hình.
            if dir.is_relative() {
                if let Ok(cwd) = std::env::current_dir() {
                    dir = cwd.join(dir);
                }
            }
            if std::fs::create_dir_all(&dir).is_err() {
                return Vec::new();
            }
            // Thư mục riêng của cụm: mở Downloads là thấy nguyên cụm một chỗ.
            let cluster_dir = dir.join(&cluster_label);
            if let Err(e) = std::fs::create_dir_all(&cluster_dir) {
                eprintln!("[media] không tạo được thư mục cụm: {e}");
                return Vec::new();
            }
            let mut saved: Vec<(String, String)> = Vec::new();
            for (url, name) in items {
                // Tên không trùng trong thư mục cụm: `ten (1).ext`…
                let unique = api::next_download_file_name(&cluster_dir, &name);
                let dest = cluster_dir.join(&unique);
                match api::export_media_to_path(&tid, &url, &dest).await {
                    Ok(path) => saved.push((url, path)),
                    Err(e) => {
                        eprintln!("[media] lưu cụm vào Downloads thất bại ({name}): {e}");
                    }
                }
            }
            saved
        })
        .await
        .unwrap_or_default();

        let last_saved = saved_pairs.last().map(|(_, p)| p.clone());
        store.update(cx, |s, cx| {
            if !s.logged_in || s.session_gen != sess_gen {
                return;
            }
            let ok = saved_pairs.len();
            for (u, p) in &saved_pairs {
                s.saved_files.insert(u.clone(), p.clone());
                remember_saved_file(s.my_uid.clone(), u.clone(), p.clone());
            }
            let msg = if ok == 0 {
                i18n::t(
                    s.lang(),
                    "Không tải được tệp nào trong cụm media",
                    "Failed to download album items",
                )
                .to_string()
            } else if s.lang().is_en() {
                format!("Downloaded {ok}/{total} items")
            } else {
                format!("Đã tải toàn bộ {ok}/{total} mục")
            };
            s.show_toast(msg, ok < total, cx);
        });
        // Mở thư mục Downloads highlight thư mục cụm — thấy nguyên cụm một chỗ.
        if let Some(p) = last_saved {
            let cluster_dir = std::path::Path::new(&p)
                .parent()
                .map(|d| d.to_string_lossy().into_owned())
                .unwrap_or_default();
            if !cluster_dir.is_empty() {
                crate::app::reveal_in_folder(&cluster_dir);
            }
        }
    })
    .detach();
}

/// Mở thư mục chứa bản đã lưu của cụm media (menu "Mở trong thư mục" / nút hover).
/// Chọn thư mục của file có mtime mới nhất trong cụm để luôn trỏ thư mục vừa lưu
/// gần nhất (kể cả khi một vài mục còn đường dẫn cũ).
pub fn open_saved_media_folder(store: Entity<AppStore>, idx: usize, cx: &mut App) {
    let dir = {
        let s = store.read(cx);
        let is_group = s.active_thread().is_some_and(|t| t.group);
        let run = crate::ui::rows::media_run_for_idx(&s.messages, is_group, idx);
        run.into_iter()
            .filter_map(|i| {
                let m = s.messages.get(i)?;
                let mm = crate::ui::menu::media_menu_of(m)?;
                let path = s.saved_files.get(&mm.url)?;
                let pb = std::path::Path::new(path);
                if path.trim().is_empty() || !pb.is_file() {
                    return None;
                }
                let parent = pb.parent()?.to_string_lossy().into_owned();
                if parent.is_empty() {
                    return None;
                }
                let mtime = std::fs::metadata(pb).and_then(|md| md.modified()).ok();
                Some((mtime, parent))
            })
            .max_by(|a, b| a.0.cmp(&b.0))
            .map(|(_, parent)| parent)
    };
    if let Some(dir) = dir {
        crate::app::reveal_in_folder(&dir);
    } else {
        // Chưa có bản lưu (race sau khi xoá cache): tải lại cụm như hành vi cũ.
        download_msg_media(store, idx, cx);
    }
}

/// Lưu TOÀN BỘ ảnh trong cụm album vào thư mục do người dùng chọn.
/// Cập nhật `saved_files` của mọi mục sang đường dẫn mới để "Mở trong thư mục"
/// và nút hover mở đúng thư mục vừa chọn (ghi đè đường dẫn lưu trước đó).
pub fn save_album_to_folder(store: Entity<AppStore>, idx: usize, cx: &mut App) {
    let (sess_gen, tid, items, initial_dir, lang) = {
        let s = store.read(cx);
        if !s.logged_in {
            return;
        }
        let is_group = s.active_thread().is_some_and(|t| t.group);
        let tid = s.active.clone().unwrap_or_default();
        let run = crate::ui::rows::media_run_for_idx(&s.messages, is_group, idx);
        let mut items: Vec<(String, String)> = Vec::new();
        for (seq, i) in run.into_iter().enumerate() {
            let Some(m) = s.messages.get(i) else { continue };
            let Some(mm) = crate::ui::menu::media_menu_of(m) else {
                continue;
            };
            if !mm.savable || mm.url.trim().is_empty() {
                continue;
            }
            let name = if seq == 0 {
                mm.name
            } else if let Some((stem, ext)) = mm.name.rsplit_once('.') {
                format!("{stem}_{}.{ext}", seq + 1)
            } else {
                format!("{}_{}", mm.name, seq + 1)
            };
            items.push((mm.url, name));
        }
        if items.is_empty() {
            return;
        }
        let initial_dir = s
            .messages
            .get(idx)
            .and_then(crate::ui::menu::media_menu_of)
            .and_then(|mm| s.saved_files.get(&mm.url).cloned())
            .and_then(|p| {
                std::path::Path::new(&p)
                    .parent()
                    .map(|d| d.to_path_buf())
            })
            .filter(|d| d.is_dir())
            .unwrap_or_else(crate::system::window_state::effective_download_dir);
        (s.session_gen, tid, items, initial_dir, s.lang())
    };
    let total = items.len();
    cx.spawn(async move |cx: &mut AsyncApp| {
        let dlg_title =
            i18n::t(lang, "Chọn thư mục lưu ảnh", "Choose folder to save images").to_string();
        let picked = spawn_bg(async move {
            crate::app::pick_folder_native(&dlg_title, Some(&initial_dir)).await
        })
        .await
        .ok()
        .flatten();
        let Some(dir_str) = picked else {
            return;
        };
        let dir = std::path::PathBuf::from(dir_str);
        if !dir.is_dir() {
            return;
        }
        let tid_bg = tid.clone();
        let dir_bg = dir.clone();
        let saved = spawn_bg(async move {
            let mut saved: Vec<(String, String)> = Vec::new();
            for (url, name) in items {
                let unique = api::next_download_file_name(&dir_bg, &name);
                let dest = dir_bg.join(&unique);
                match api::export_media_to_path(&tid_bg, &url, &dest).await {
                    Ok(path) => saved.push((url, path)),
                    Err(e) => {
                        eprintln!("[media] lưu vào thư mục đã chọn thất bại ({name}): {e}")
                    }
                }
            }
            saved
        })
        .await
        .unwrap_or_default();
        let ok = saved.len();
        let dir_string = dir.to_string_lossy().into_owned();
        store.update(cx, |s, cx| {
            if !s.logged_in || s.session_gen != sess_gen {
                return;
            }
            for (u, p) in &saved {
                // Ghi đè đường dẫn lưu trước đó → mọi action "Mở thư mục" trỏ thư mục mới.
                s.saved_files.insert(u.clone(), p.clone());
                remember_saved_file(s.my_uid.clone(), u.clone(), p.clone());
            }
            let msg = if ok == 0 {
                i18n::t(
                    s.lang(),
                    "Không lưu được ảnh nào vào thư mục đã chọn",
                    "Failed to save any images to the chosen folder",
                )
                .to_string()
            } else if s.lang().is_en() {
                format!("Saved {ok}/{total} images to {dir_string}")
            } else {
                format!("Đã lưu {ok}/{total} ảnh vào {dir_string}")
            };
            s.show_toast(msg, ok < total, cx);
            cx.notify();
        });
        if ok > 0 {
            crate::app::reveal_in_folder(&dir_string);
        }
    })
    .detach();
}

/// Lưu góc xoay của ảnh vào state + file JSON (`media-rot.json`).
pub fn media_rot_store(store: Entity<AppStore>, key: &str, deg: u32, cx: &mut App) {
    if key.trim().is_empty() {
        return;
    }
    let snapshot = store.update(cx, |s, cx| {
        rot_set(&mut s.media_rot, key, deg);
        cx.notify();
        s.media_rot.clone()
    });
    save_media_rot_to_disk(snapshot);
}

/// Mở Lightbox media + lazy-hydrate toàn bộ kho ảnh/video lịch sử của hội thoại ở nền.
pub fn open_media_lightbox(store: Entity<AppStore>, clicked: LightboxItem, cx: &mut App) {
    let (sess_gen, active_tid, need_hydrate) = store.update(cx, |s, cx| {
        let active_tid = s.active.clone().unwrap_or_default();
        let cached_media = if !s.media.photos.is_empty() {
            s.media.photos.clone()
        } else if !active_tid.is_empty() {
            api::media_cached(&active_tid)
                .map(|m| m.photos)
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let (mut items, index) =
            crate::app::store::build_lightbox_gallery(&cached_media, &s.messages, &clicked);
        for it in &mut items {
            if it.thread_id.is_empty() {
                it.thread_id = active_tid.clone();
            }
        }
        s.close_popovers();
        s.hovered_msg_idx = None;
        s.lightbox = Some(LightboxState { items, index });
        cx.notify();
        let need_hydrate = s.logged_in && !active_tid.is_empty() && cached_media.is_empty();
        (s.session_gen, active_tid, need_hydrate)
    });

    if need_hydrate {
        cx.spawn(async move |cx: &mut AsyncApp| {
            let tid_bg = active_tid.clone();
            let full_media = spawn_bg(async move { api::media(&tid_bg).await })
                .await
                .unwrap_or_default();
            if full_media.photos.is_empty() {
                return;
            }
            store.update(cx, |s, cx| {
                if !s.logged_in
                    || s.session_gen != sess_gen
                    || s.active.as_deref() != Some(active_tid.as_str())
                {
                    return;
                }
                if s.media.photos.is_empty() {
                    s.media = full_media.clone();
                }
                if let Some(lb) = s.lightbox.clone() {
                    if let Some(cur_item) = lb.items.get(lb.index).cloned() {
                        let (mut merged, new_idx) = crate::app::store::build_lightbox_gallery(
                            &full_media.photos,
                            &s.messages,
                            &cur_item,
                        );
                        for it in &mut merged {
                            if it.thread_id.is_empty() {
                                it.thread_id = active_tid.clone();
                            }
                        }
                        if merged.len() > lb.items.len() {
                            s.lightbox = Some(LightboxState {
                                items: merged,
                                index: new_idx,
                            });
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }
}

/// Phân tích span `mentionInfo` chuẩn Zalo (`[{uid, pos, len, type}]` theo đơn vị UTF-16)
/// cho `@All` / `@Mọi người` (`uid = "-1", type = 1`) và `@<Tên thành viên>` (`type = 0`).
pub(crate) fn build_group_mentions_json(
    text: &str,
    members: &[api::GroupMember],
) -> Option<serde_json::Value> {
    if !text.contains('@') {
        return None;
    }
    let mut sorted: Vec<(&str, &str)> = members
        .iter()
        .filter_map(|m| {
            let name = m.name.trim();
            let uid = m.uid.trim();
            (!name.is_empty() && !uid.is_empty()).then_some((name, uid))
        })
        .collect();
    sorted.sort_by(|a, b| b.0.len().cmp(&a.0.len()));

    let is_before_ok = |idx: usize| -> bool {
        if idx == 0 {
            return true;
        }
        text[..idx]
            .chars()
            .next_back()
            .is_none_or(|c| !c.is_alphanumeric() && c != '_')
    };
    let is_after_ok = |end: usize| -> bool {
        if end >= text.len() {
            return true;
        }
        text[end..]
            .chars()
            .next()
            .is_none_or(|c| !c.is_alphanumeric() && c != '_')
    };

    let mut items = Vec::new();
    let mut scan = 0usize;
    let plain = message_code::prose(text);
    while let Some(rel) = plain[scan..].find('@') {
        let at_idx = scan + rel;
        if !is_before_ok(at_idx) {
            scan = at_idx + 1;
            continue;
        }
        let after_at = at_idx + 1;
        let rest = &text[after_at..];

        let mut matched: Option<(usize, &str, i32)> = None;
        for &(name, uid) in &sorted {
            if rest.starts_with(name) {
                let end_b = after_at + name.len();
                if is_after_ok(end_b) {
                    matched = Some((end_b, uid, 0));
                    break;
                }
            }
        }
        for all_tok in ["Mọi người", "All", "all"] {
            if rest.len() >= all_tok.len()
                && rest.is_char_boundary(all_tok.len())
                && rest[..all_tok.len()].eq_ignore_ascii_case(all_tok)
            {
                let end_b = after_at + all_tok.len();
                let better = matched.as_ref().is_none_or(|(m_end, _, _)| end_b > *m_end);
                if better && is_after_ok(end_b) {
                    matched = Some((end_b, "-1", 1));
                }
            }
        }

        if let Some((end_b, uid, kind)) = matched {
            let pos_u16 = text[..at_idx].encode_utf16().count();
            let len_u16 = text[at_idx..end_b].encode_utf16().count();
            items.push(json!({
                "uid": uid,
                "pos": pos_u16,
                "len": len_u16,
                "type": kind,
            }));
            scan = end_b;
        } else {
            scan = after_at;
        }
    }

    if items.is_empty() {
        None
    } else {
        Some(serde_json::Value::Array(items))
    }
}

#[cfg(test)]
mod pending_text_tests {
    use super::*;

    fn local(id: i64, failed: bool) -> api::Message {
        api::Message {
            id: format!("pending-{id}"),
            cli_id: id.to_string(),
            text: "ok".into(),
            kind: "webchat".into(),
            mine: true,
            pending: !failed,
            failed,
            retry_text: Some(Arc::new(api::PendingText {
                client_id: id,
                thread_id: "g1".into(),
                session_gen: 7,
                quote: Some(json!({"msgId": "q"})),
                mentions: Some(json!([{"uid":"123"}])),
                styles: Some(json!([{"st":"b"}])),
            })),
            ..Default::default()
        }
    }

    #[test]
    fn reload_keeps_only_local_unsent_text_once() {
        let before = [local(1, false), local(2, true), local(3, false)];
        let sent = api::Message {
            id: "server".into(),
            cli_id: "1".into(),
            mine: true,
            ..Default::default()
        };
        let peer = api::Message {
            id: "peer".into(),
            cli_id: "2".into(),
            ..Default::default()
        };
        let mut loaded = vec![sent, peer];
        retain_unsent_text(&before, &mut loaded);
        retain_unsent_text(&before, &mut loaded);
        assert_eq!(
            loaded.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
            ["server", "peer", "pending-2", "pending-3"]
        );
    }

    #[test]
    fn confirmed_echo_replaces_failed_text_but_not_a_second_identical_send() {
        let echo = api::Message {
            id: "server".into(),
            cli_id: "2".into(),
            kind: "webchat".into(),
            text: "ok".into(),
            mine: true,
            ..Default::default()
        };
        let before = [local(1, false), local(2, true)];
        let mut loaded = vec![echo.clone()];
        retain_unsent_text(&before, &mut loaded);
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded[1].id, "pending-1");
        let mut merged = vec![before[0].clone(), before[1].clone(), echo];
        dedupe_messages(&mut merged);
        assert_eq!(merged.len(), 2);
        assert!(merged[0].pending);
        assert_eq!(merged[1].id, "server");
        assert!(!merged[1].failed && !merged[1].pending && merged[1].retry_text.is_none());
    }

    #[test]
    fn retry_preserves_payload_once_and_checks_thread_and_session() {
        let mut failed = local(10, true);
        let original = failed.retry_text.clone().unwrap();
        assert!(begin_retry(&mut failed, "g2", 7).is_none());
        assert!(begin_retry(&mut failed, "g1", 8).is_none());
        let retry = begin_retry(&mut failed, "g1", 7).unwrap();
        assert_eq!(retry, original);
        assert!(failed.pending && !failed.failed);
        assert!(begin_retry(&mut failed, "g1", 7).is_none());
    }
}

#[cfg(test)]
mod mention_tests {
    use super::build_group_mentions_json;
    use crate::api::GroupMember;

    #[test]
    fn code_does_not_ping_the_group_or_shift_following_mentions() {
        let text = "`@All`\n```sql\nSELECT '@All'\n```\n🐾 @All";
        let items = build_group_mentions_json(text, &[]).unwrap();
        let start = text[..text.rfind('@').unwrap()].encode_utf16().count();
        assert_eq!(items.as_array().unwrap().len(), 1);
        assert_eq!(items[0]["pos"], start);
    }

    #[test]
    fn builds_utf16_group_mentions_for_all_and_members() {
        let members = vec![GroupMember {
            uid: "222".into(),
            name: "Nguyễn Toàn".into(),
            avatar: String::new(),
            admin: false,
            global: String::new(),
        }];
        let txt = "😄 @All họp với @Nguyễn Toàn nhé";
        let res = build_group_mentions_json(txt, &members).expect("mentions");
        let arr = res.as_array().expect("array");
        assert_eq!(arr.len(), 2);
        assert_eq!(arr[0]["uid"], "-1");
        assert_eq!(arr[0]["type"], 1);
        assert_eq!(arr[0]["pos"], 3);
        assert_eq!(arr[0]["len"], 4);
        assert_eq!(arr[1]["uid"], "222");
        assert_eq!(arr[1]["type"], 0);
        assert_eq!(arr[1]["len"], "@Nguyễn Toàn".encode_utf16().count());
    }

    #[test]
    fn keeps_active_stranger_dm_placeholder_when_threads_refresh() {
        use super::reconcile_active_after_threads_refresh;
        use crate::api::Thread;
        use std::collections::HashMap;

        let stranger = Thread {
            id: "stranger_99".into(),
            name: "Nguyễn Văn A".into(),
            avatar: "https://example.com/a.jpg".into(),
            derived: true,
            ..Default::default()
        };
        let mut prev_by_id = HashMap::new();
        prev_by_id.insert(stranger.id.clone(), stranger.clone());

        let mut refreshed = vec![Thread {
            id: "grp_1".into(),
            name: "Nhóm".into(),
            group: true,
            ..Default::default()
        }];

        let clear = reconcile_active_after_threads_refresh(
            Some("stranger_99"),
            &prev_by_id,
            &mut refreshed,
        );
        assert!(!clear);
        assert!(refreshed.iter().any(|t| t.id == "stranger_99" && t.name == "Nguyễn Văn A"));
    }

    #[test]
    fn keeps_brand_new_active_dm_absent_from_prev_and_refreshed() {
        use super::reconcile_active_after_threads_refresh;
        use std::collections::HashMap;

        let prev_by_id = HashMap::new();
        let mut refreshed = Vec::new();
        let clear = reconcile_active_after_threads_refresh(
            Some("new_uid_1"),
            &prev_by_id,
            &mut refreshed,
        );
        assert!(!clear);
    }

    #[test]
    fn deleted_oa_stays_out_of_sidebar_until_a_new_message() {
        use super::{api, first_thread_to_open, AppStore};
        use crate::ui::sidebar::is_active_conversation;

        let oa = api::Thread {
            id: "oa".into(),
            oa: true,
            last: "Thông báo cũ".into(),
            last_ts: 11,
            unread: 1,
            ..Default::default()
        };
        let mut s = AppStore::new();
        s.threads.push(oa.clone());
        s.active = Some(oa.id.clone());
        s.messages.push(api::Message::default());
        s.unread_mentions.insert(oa.id.clone());
        s.apply_deleted_history(&oa.id, 11);
        assert!(s.active.is_none() && s.messages.is_empty());
        assert!(s.unread_mentions.is_empty());
        assert!(!is_active_conversation(&s.threads[0], s.active.as_deref()));
        assert_eq!(s.threads[0].last_ts, 0);

        let mut stale = vec![oa.clone()];
        s.filter_deleted_previews(&mut stale);
        assert_eq!(first_thread_to_open(&stale), None);
        stale.push(api::Thread {
            id: "cloud".into(),
            cloud: true,
            ..Default::default()
        });
        assert_eq!(first_thread_to_open(&stale).as_deref(), Some("cloud"));

        let mut fresh = vec![api::Thread {
            last_ts: 12,
            last: "Tin mới".into(),
            ..oa
        }];
        s.filter_deleted_previews(&mut fresh);
        assert_eq!(first_thread_to_open(&fresh).as_deref(), Some("oa"));
        assert_eq!(fresh[0].last, "Tin mới");
    }

    #[test]
    fn deleting_oa_preserves_live_messages_and_other_open_chat() {
        use super::{api, AppStore};

        let mut s = AppStore::new();
        s.threads.push(api::Thread {
            id: "oa".into(),
            oa: true,
            last: "Tin mới".into(),
            last_ts: 12,
            ..Default::default()
        });
        s.active = Some("oa".into());
        for ts in [11, 12] {
            s.messages.push(api::Message {
                ts,
                ..Default::default()
            });
        }
        s.apply_deleted_history("oa", 11);
        assert_eq!(s.threads[0].last, "Tin mới");
        assert_eq!(s.messages.len(), 1);
        assert_eq!(s.messages[0].ts, 12);

        let mut other_account = s.threads.clone();
        s.active = Some("other".into());
        s.apply_deleted_history("oa", 12);
        assert_eq!(s.active.as_deref(), Some("other"));
        assert_eq!(s.messages.len(), 1);
        assert!(s.threads[0].last.is_empty());

        s.reset_account_session_state();
        s.filter_deleted_previews(&mut other_account);
        assert_eq!(other_account[0].last, "Tin mới");
    }

    #[test]
    fn clears_active_when_existing_group_disappears() {
        use super::reconcile_active_after_threads_refresh;
        use crate::api::Thread;
        use std::collections::HashMap;

        let grp = Thread {
            id: "grp_gone".into(),
            name: "Nhóm cũ".into(),
            group: true,
            derived: false,
            ..Default::default()
        };
        let mut prev_by_id = HashMap::new();
        prev_by_id.insert(grp.id.clone(), grp);

        let mut refreshed = Vec::new();
        let clear = reconcile_active_after_threads_refresh(
            Some("grp_gone"),
            &prev_by_id,
            &mut refreshed,
        );
        assert!(clear);
        assert!(refreshed.is_empty());
    }

    #[test]
    fn direct_thread_placeholder_uses_vcard_hint_and_patches_numeric_fallback() {
        use super::ensure_direct_thread_placeholder;
        use crate::app::AppStore;

        let mut store = AppStore::new();
        let uid = "4403159042414271031";
        ensure_direct_thread_placeholder(
            &mut store,
            uid,
            Some("Tấn Đạt Premium Ai"),
            Some("https://example.com/dat.jpg"),
        );
        let t = store.threads.iter().find(|t| t.id == uid).expect("placeholder");
        assert_eq!(t.name, "Tấn Đạt Premium Ai");
        assert_eq!(t.avatar, "https://example.com/dat.jpg");
        assert!(t.derived);

        // Nếu thread đã tồn tại nhưng chỉ có tên fallback là UID số và chưa có avatar → vẫn patch sạch.
        store.threads.clear();
        store.threads.push(crate::api::Thread {
            id: uid.into(),
            name: uid.into(),
            avatar: String::new(),
            ..Default::default()
        });
        ensure_direct_thread_placeholder(
            &mut store,
            uid,
            Some("Tấn Đạt Premium Ai"),
            Some("https://example.com/dat.jpg"),
        );
        let t2 = store.threads.iter().find(|t| t.id == uid).expect("patched");
        assert_eq!(t2.name, "Tấn Đạt Premium Ai");
        assert_eq!(t2.avatar, "https://example.com/dat.jpg");
    }
}

#[cfg(test)]
mod wire_chunk_tests {
    use super::*;

    /// Nối các chunk lại phải khớp nguyên văn bản gốc; mỗi chunk là biên ký tự.
    #[test]
    fn chunks_reassemble_the_original_text() {
        let text = "a".repeat(4500);
        let chunks = plan_wire_chunks(&text, None, WIRE_TEXT_LIMIT_UTF16);
        assert!(chunks.len() >= 3);
        let joined: String = chunks
            .iter()
            .map(|&(s, e)| {
                let b0 = utf16_to_byte_idx(&text, s);
                let b1 = utf16_to_byte_idx(&text, e);
                text[b0..b1].to_string()
            })
            .collect();
        assert_eq!(joined, text);
        for &(s, e) in &chunks {
            assert!((e - s) <= WIRE_TEXT_LIMIT_UTF16);
            let b0 = utf16_to_byte_idx(&text, s);
            assert!(text.is_char_boundary(b0));
            let b1 = utf16_to_byte_idx(&text, e);
            assert!(text.is_char_boundary(b1));
        }
    }

    /// Không cắt giữa cặp surrogate (emoji 2 UTF-16 unit sát biên cắt).
    #[test]
    fn chunks_do_not_split_surrogate_pairs() {
        // "a"*1999 + emoji (2 unit) + "b"*100 → biên cắt 2000 rơi giữa emoji.
        let text = format!("{}🦊{}", "a".repeat(1999), "b".repeat(100));
        let chunks = plan_wire_chunks(&text, None, WIRE_TEXT_LIMIT_UTF16);
        let first_end = chunks[0].1;
        // Biên phải lùi về 1999 (trước emoji) chứ không đứng giữa cặp surrogate.
        assert_eq!(first_end, 1999);
        let joined: String = chunks
            .iter()
            .map(|&(s, e)| {
                let b0 = utf16_to_byte_idx(&text, s);
                let b1 = utf16_to_byte_idx(&text, e);
                text[b0..b1].to_string()
            })
            .collect();
        assert_eq!(joined, text);
    }

    /// Mention span không bị cắt làm hai.
    #[test]
    fn chunks_do_not_split_mentions() {
        let text = "x".repeat(1998) + "@Long" + &"y".repeat(50);
        let mentions = json!([{"uid": "u1", "pos": 1998, "len": 5}]);
        let chunks = plan_wire_chunks(&text, Some(&mentions), WIRE_TEXT_LIMIT_UTF16);
        // Biên cắt lùi về 1998 (đầu mention).
        assert_eq!(chunks[0].1, 1998);
        let m2 = split_spans_pos_len(Some(&mentions), &chunks);
        // Mention nằm trọn trong chunk 2, pos rebase về 0.
        assert_eq!(m2[0], None);
        assert_eq!(
            m2[1].as_ref().and_then(|v| v.as_array()).map(|a| a.len()),
            Some(1)
        );
        let o = m2[1].clone().unwrap();
        assert_eq!(o[0]["pos"], json!(0));
        assert_eq!(o[0]["len"], json!(5));
    }

    /// Style cắt ngang biên được clamp + rebase cả 2 phía (định dạng nối tiếp).
    #[test]
    fn styles_crossing_boundary_are_clamped_and_rebased() {
        let text = "a".repeat(1990) + &"b".repeat(100);
        let styles = json!([{"start": 1985, "len": 30, "st": 1}]);
        let chunks = plan_wire_chunks(&text, None, WIRE_TEXT_LIMIT_UTF16);
        let out = split_spans_start_len(Some(&styles), &chunks);
        let s1 = out[0].as_ref().unwrap();
        assert_eq!(s1[0]["start"], json!(1985));
        assert_eq!(s1[0]["len"], json!(15)); // 1985..2000
        let s2 = out[1].as_ref().unwrap();
        assert_eq!(s2[0]["start"], json!(0)); // rebase
        assert_eq!(s2[0]["len"], json!(15)); // 2000..2015
    }

    /// Text ngắn → đúng 1 chunk; text đúng 2000 → 1 chunk; 2001 → 2 chunk.
    #[test]
    fn chunk_count_boundaries() {
        assert_eq!(plan_wire_chunks(&"a".repeat(100), None, WIRE_TEXT_LIMIT_UTF16).len(), 1);
        assert_eq!(
            plan_wire_chunks(&"a".repeat(2000), None, WIRE_TEXT_LIMIT_UTF16).len(),
            1
        );
        assert_eq!(
            plan_wire_chunks(&"a".repeat(2001), None, WIRE_TEXT_LIMIT_UTF16).len(),
            2
        );
    }

    /// #0111: caption album fallback (>2000 UTF-16) phải được cắt như text thường
    /// và nối lại khớp nguyên văn.
    #[test]
    fn plain_text_chunks_stay_under_wire_limit() {
        let caption = "Ưu đãi cuối tuần ".repeat(300);
        let chunks = split_wire_text_chunks(&caption);
        assert!(chunks.len() > 1, "caption dài phải tách nhiều tin");
        assert!(chunks
            .iter()
            .all(|c| utf16_len_of(c) <= WIRE_TEXT_LIMIT_UTF16));
        assert_eq!(chunks.concat(), caption);
        assert!(split_wire_text_chunks("").is_empty());
        assert_eq!(split_wire_text_chunks("ngắn"), vec!["ngắn".to_string()]);
    }
}
