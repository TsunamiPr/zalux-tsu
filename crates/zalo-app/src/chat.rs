//! Quản lý danh sách hội thoại, lịch sử tin nhắn và gửi/nhận tin nhắn văn bản.
//!
//! Giữ nguyên shape JSON:
//! - `threads()` → `[{id,name,last,avatar,group?,unread?,lastTs?,...}]`
//! - `history()` → `[{from,text,sender,ts,msg_type,content}]`
//! - `send_text()` → `{ok:true,msg:<inner>}`

use serde_json::{json, Value};
use zalo_core::context::{Context, PC_API_TYPE, PC_API_VERSION};

use crate::core::AppCore;

impl AppCore {
    /// Thread này là nhóm? Ưu tiên registry id nhóm lấy từ `getlg/v3` + mọi
    /// nguồn phát hiện (preload `isGroup`, sync `conv_type=2`, WS msgKey
    /// `group/`). Id nhóm thật có thể toàn chữ số nên heuristic
    /// `is_group_thread` không đủ; fallback heuristic cho id kiểu cũ.
    pub(crate) fn is_group(&self, thread_id: &str) -> bool {
        let clean = normalize_group_id(thread_id);
        if is_group_thread(thread_id) {
            return true;
        }
        let gids = self.db.group_ids();
        gids.contains(thread_id)
            || gids.contains(&clean)
            || self.db.conversation_type(&clean).as_deref() == Some("group")
    }

    pub async fn threads(&self) -> Result<Vec<Value>, String> {
        let parts = self.session_parts()?;
        let guard = self.session_guard_for_uid(parts.uid.clone());
        let mut ctx = parts.ctx;
        ctx.api_type = PC_API_TYPE;
        ctx.api_version = PC_API_VERSION;
        let secret = parts.secret;
        let imei = parts.imei;
        let cookies = parts.cookies;

        // Dọn globalId 32 ký tự rác từng lọt vào group_ids / conversations ở bản cũ.
        if self.check_session_guard(&guard) {
            self.db.prune_stale_global_id_groups();
        }

        let group_host = zalo_core::api::resolve_host(&self.service_map_value(), &["group"])
            .unwrap_or_else(|| "https://tt-group-wpa.chat.zalo.me".to_string());

        // Bạn bè & OA đã theo dõi (1-1): dùng cache singleflight dùng chung `fetch_friends_raw`
        // (`count: 20000, incInvalid: 1, actiontime: 0`), dùng chung giữa Danh bạ và Đồng bộ.
        let raw_friends = self.fetch_friends_raw(false).await?;
        if !self.check_session_guard(&guard) {
            return Err("phiên đã thay đổi".into());
        }
        let mut out = Vec::new();
        let mut seen_friend = std::collections::HashSet::<String>::new();
        let mut gid_pairs: Vec<(String, String, String)> = Vec::new();
        let mut send2me_id_found: Option<String> = None;
        let mut friend_db_ops: Vec<FriendDbEntry> = Vec::with_capacity(raw_friends.len());
        for f in &raw_friends {
            let id = id_text(f.get("userId").or_else(|| f.get("uid")));
            if id.is_empty() || !seen_friend.insert(id.clone()) {
                continue;
            }
            let name = f
                .get("displayName")
                .or_else(|| f.get("zaloName"))
                .or_else(|| f.get("username"))
                .and_then(|x| x.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or(&id);
            let ftype = f.get("type").and_then(|x| x.as_i64()).unwrap_or(0);
            let avatar = clean_media_url(f.get("avatar").and_then(|x| x.as_str()).unwrap_or(""));
            let is_cloud = is_my_documents_profile(f, name, &avatar);
            let is_oa = !is_cloud && friend_is_oa(f, name, ftype);
            if is_cloud {
                send2me_id_found = Some(id.clone());
            }
            if let Some(real_name) = f
                .get("displayName")
                .or_else(|| f.get("zaloName"))
                .or_else(|| f.get("name"))
                .and_then(|x| x.as_str())
                .filter(|s| !s.is_empty())
            {
                let mode = if is_cloud {
                    FriendConvMode::Cloud
                } else if !is_oa {
                    // Chỉ cập nhật tên/avatar cho hội thoại đã tồn tại trong DB; không chèn
                    // hàng trăm bạn bè chưa từng nhắn tin (`last_ts = 0`) vào bảng conversations.
                    FriendConvMode::ExistingUser
                } else {
                    FriendConvMode::None
                };
                friend_db_ops.push(FriendDbEntry {
                    uid: id.clone(),
                    name: real_name.to_string(),
                    avatar: avatar.clone(),
                    mode,
                });
            }
            if let Some(gid) = f
                .get("globalId")
                .and_then(|x| x.as_str())
                .filter(|s| !s.is_empty() && *s != id)
            {
                gid_pairs.push((gid.to_string(), id.clone(), name.to_string()));
            }
            out.push(build_friend_thread_row(
                f,
                &id,
                name,
                &avatar,
                ftype,
                is_oa,
                is_cloud,
            ));
        }
        if send2me_id_found.is_some() || !friend_db_ops.is_empty() {
            let db_fr = self.db.clone();
            let core_chk = self.clone();
            let guard_chk = guard.clone();
            let _ = tokio::task::spawn_blocking(move || {
                if core_chk.check_session_guard(&guard_chk) {
                    batch_persist_friend_identities(&db_fr, send2me_id_found.as_deref(), &friend_db_ops);
                }
            })
            .await;
        }
        let me_uid_hint = ctx.uid.clone().unwrap_or_default();
        let me_global = self
            .own_profile()
            .await
            .ok()
            .and_then(|p| p.get("global").and_then(Value::as_str).map(str::to_string))
            .unwrap_or_default();
        if !self.check_session_guard(&guard) {
            return Err("phiên đã thay đổi".into());
        }
        if !me_global.is_empty() {
            self.db.set_setting("me_global", &me_global);
        }
        if !me_global.is_empty() && !me_uid_hint.is_empty() {
            gid_pairs.push((me_global.clone(), me_uid_hint.clone(), "Cloud của tôi".into()));
        }
        // Di trú mọi bản ghi globalId cũ trong SQLite về uid số thật trên blocking pool
        // (chỉ chạy 1 lần mỗi phiên đăng nhập; khi có `idx_messages_sender` chỉ mất vài ms).
        static GID_MIGRATED_KEY: std::sync::OnceLock<std::sync::Mutex<(u64, String)>> =
            std::sync::OnceLock::new();
        let need_gid_migrate = {
            let m = GID_MIGRATED_KEY.get_or_init(|| std::sync::Mutex::new((0, String::new())));
            let mut g = m.lock().unwrap_or_else(|e| e.into_inner());
            let key = (guard.session_gen, me_uid_hint.clone());
            if *g != key {
                *g = key;
                true
            } else {
                false
            }
        };
        if need_gid_migrate && !gid_pairs.is_empty() {
            let db_mig = self.db.clone();
            let core_chk = self.clone();
            let guard_chk = guard.clone();
            let me_g = me_global.clone();
            let _ = tokio::task::spawn_blocking(move || {
                if core_chk.check_session_guard(&guard_chk) {
                    db_mig.migrate_global_ids(&gid_pairs, &me_g);
                }
            })
            .await;
        }

        // Nhóm: gọi `getlg/v4` dạng plain GET trước để lấy
        // TOÀN BỘ `gridVerMap` (đầy đủ hơn v3 vốn incremental), sau đó vẫn giữ `getlg/v3`.
        let mut seen_groups = std::collections::HashSet::<String>::new();
        if let Ok(g4) = zalo_core::api::pc_get_plain(
            &ctx,
            &secret,
            &group_host,
            "/api/group/getlg/v4",
            Some(&cookies),
        )
        .await
        {
            if !self.check_session_guard(&guard) {
                return Err("phiên đã thay đổi".into());
            }
            if let Some(map) = g4.pointer("/data/gridVerMap").and_then(Value::as_object) {
                let v4_ids: Vec<String> = map
                    .keys()
                    .map(|k| normalize_group_id(k))
                    .filter(|id| !id.is_empty() && !looks_like_global_id(id))
                    .collect();
                if !v4_ids.is_empty() {
                    self.db.merge_group_ids(&v4_ids);
                }
            }
        }

        let mut groups_fetched = false;
        for page in 1..=5u32 {
            let Ok(g) = zalo_core::api::pc_get_with_cookies(
                &ctx,
                &secret,
                &group_host,
                "/api/group/getlg/v3",
                &json!({
                    "page": page,
                    "count": 50,
                    "avatar_size": 120,
                    "member_avatar_size": 60,
                    "imei": imei,
                }),
                Some(&cookies),
            )
            .await
            else {
                break;
            };
            if !self.check_session_guard(&guard) {
                return Err("phiên đã thay đổi".into());
            }
            let Some(arr) = g
                .get("data")
                .and_then(|d| d.get("groups"))
                .and_then(|x| x.as_array())
            else {
                break;
            };
            if arr.is_empty() {
                break;
            }
            groups_fetched = true;
            let group_ids = collect_getlg_groups(self, arr, &mut out);
            for gid in &group_ids {
                seen_groups.insert(gid.clone());
            }
            self.db.merge_group_ids(&group_ids);
            if arr.len() < 50 {
                break;
            }
        }
        if !groups_fetched {
            // Fallback shape cũ (payload rỗng) — sống cùng server cũ.
            if let Ok(g) = zalo_core::api::pc_get_with_cookies(
                &ctx,
                &secret,
                &group_host,
                "/api/group/getlg/v3",
                &json!({}),
                Some(&cookies),
            )
            .await
            {
                if !self.check_session_guard(&guard) {
                    return Err("phiên đã thay đổi".into());
                }
                if let Some(arr) = g
                    .get("data")
                    .and_then(|d| d.get("groups"))
                    .and_then(|x| x.as_array())
                {
                    let group_ids = collect_getlg_groups(self, arr, &mut out);
                    for gid in &group_ids {
                        seen_groups.insert(gid.clone());
                    }
                    self.db.merge_group_ids(&group_ids);
                }
            }
        }
        let _ = seen_groups;

        // Tin nhắn cuối + số chưa đọc (preloadconvers/get-last-msgs) và cache SQLite.
        let mut unread: std::collections::HashSet<String> = std::collections::HashSet::new();
        // Mốc đọc server (`clearUnreads[].lastMsgId`): mọi tin đến mốc này đã
        // đọc trên thiết bị nào đó — tin sau mốc mới là chưa đọc (đối chiếu
        // app PC chính thức: UnreadManager.update + isRead).
        let mut watermarks: std::collections::HashMap<String, String> =
            std::collections::HashMap::new();
        let mut last_by_thread: std::collections::HashMap<String, (String, i64, i64)> =
            std::collections::HashMap::new();
        let me_uid = ctx.uid.clone().unwrap_or_default();
        let db_lmm = self.db.clone();
        let (local_map, local_ts_before) = tokio::task::spawn_blocking(move || {
            db_lmm.local_latest_ts_and_msg_map(
                crate::db::Db::LOCAL_MSG_MAP_MAX_THREADS,
                crate::db::Db::LOCAL_MSG_MAP_MAX_BYTES,
            )
        })
        .await
        .unwrap_or_else(|_| ("{}".into(), std::collections::HashMap::new()));
        if !self.check_session_guard(&guard) {
            return Err("phiên đã thay đổi".into());
        }
        let preload_res = match zalo_core::api::pc_get_with_cookies(
            &ctx,
            &secret,
            "https://tt-convers-wpa.chat.zalo.me",
            "/api/preloadconvers/get-last-msgs",
            &json!({"threadIdLocalMsgId": local_map, "imei": imei}),
            Some(&cookies),
        )
        .await
        {
            Ok(p) => Ok(p),
            Err(e) => {
                // Lỗi có thể do phiên hết hạn (`Coded{600}: zpw_sek bị thiếu hoặc không đúng`)
                // -> validate & force_logout về màn QR thay vì nằm trong shell "không gửi được" (#79).
                self.note_session_error_if_auth(&e);
                eprintln!(
                    "[chat] get-last-msgs lỗi ({e}) -> thử lại với threadIdLocalMsgId rỗng"
                );
                match zalo_core::api::pc_get_with_cookies(
                    &ctx,
                    &secret,
                    "https://tt-convers-wpa.chat.zalo.me",
                    "/api/preloadconvers/get-last-msgs",
                    &json!({"threadIdLocalMsgId": "{}", "imei": imei}),
                    Some(&cookies),
                )
                .await
                {
                    Ok(p) => Ok(p),
                    Err(e2) => {
                        self.note_session_error_if_auth(&e2);
                        eprintln!("[chat] get-last-msgs fallback lỗi: {e2}");
                        Err(e2)
                    }
                }
            }
        };
        if !self.check_session_guard(&guard) {
            return Err("phiên đã thay đổi".into());
        }
        let mut group_tip_ts: std::collections::HashMap<String, i64> =
            std::collections::HashMap::new();
        let mut had_new_1v1 = false;
        let mut had_new_oa = false;
        if let Ok(p) = preload_res {
            if let Some(arr) = p
                .get("data")
                .and_then(|d| d.get("clearUnreads"))
                .and_then(|x| x.as_array())
            {
                for u in arr {
                    let id = u.get("idTo").and_then(|x| x.as_str()).unwrap_or("");
                    if id.is_empty() {
                        continue;
                    }
                    // `clearUnreads` là danh sách MỐC ĐÃ ĐỌC trên server (`lastMsgId`).
                    // KHÔNG nhét mù quáng vào `unread` (làm nhóm trống kẹt unread=1 mãi);
                    // chỉ lưu `watermarks` để `resolve_unread` đối chiếu tin mới sau mốc.
                    let last_msg = u
                        .get("lastMsgId")
                        .and_then(|x| x.as_str())
                        .unwrap_or("")
                        .to_string();
                    if !last_msg.is_empty() && last_msg != "0" {
                        watermarks.insert(id.to_string(), last_msg);
                    }
                }
            }
            let preload_msgs: Vec<(Value, bool, bool)> = p
                .pointer("/data/msgs")
                .and_then(|x| x.as_array())
                .into_iter()
                .flatten()
                .map(|m| (m.clone(), false, false))
                .chain(
                    p.pointer("/data/groupMsgs")
                        .and_then(|x| x.as_array())
                        .into_iter()
                        .flatten()
                        .map(|m| (m.clone(), true, false)),
                )
                .chain(
                    p.pointer("/data/pageMsgs")
                        .and_then(|x| x.as_array())
                        .into_iter()
                        .flatten()
                        .map(|m| (m.clone(), false, true)),
                )
                .chain(
                    p.pointer("/data/oaMsgs")
                        .and_then(|x| x.as_array())
                        .into_iter()
                        .flatten()
                        .map(|m| (m.clone(), false, true)),
                )
                .chain(
                    p.pointer("/data/znsMsgs")
                        .and_then(|x| x.as_array())
                        .into_iter()
                        .flatten()
                        .map(|m| (m.clone(), false, true)),
                )
                .collect();
            if !preload_msgs.is_empty() {
                let core_pre = self.clone();
                let guard_pre = guard.clone();
                let me_uid_pre = me_uid.clone();
                let local_ts_pre = local_ts_before.clone();
                let ingested = tokio::task::spawn_blocking(move || {
                    ingest_preload_messages_blocking(
                        &core_pre,
                        &guard_pre,
                        &me_uid_pre,
                        &local_ts_pre,
                        preload_msgs,
                    )
                })
                .await
                .map_err(|e| e.to_string())?;
                let Some((pre_unread, pre_last, new_gaps, pre_tips, new_1v1, new_oa)) = ingested
                else {
                    return Err("phiên đã thay đổi".into());
                };
                for tid in pre_unread {
                    unread.insert(tid);
                }
                last_by_thread.extend(pre_last);
                group_tip_ts.extend(pre_tips);
                had_new_1v1 = new_1v1;
                had_new_oa = new_oa;
                if !new_gaps.is_empty() {
                    if let Ok(mut map) = self.pending_group_gaps.lock() {
                        for (gid, prev_ts) in new_gaps {
                            map.entry(gid).or_insert(prev_ts);
                        }
                    }
                }
            }
        }

        // Silent catchup:
        // - Nếu 1:1 có tin mới hơn mốc SQLite cục bộ -> kích hoạt kéo hàng đợi WS 510 (debounce 20s)
        //   để lấp mọi tin chưa về qua push mà không cần xác nhận trên điện thoại.
        // - Nếu OA có tin mới hơn mốc cục bộ -> kích hoạt kéo bổ sung các hàng đợi OA WS (513/516/518).
        // - Nếu nhóm đang có khoảng trống trong `pending_group_gaps` -> kéo ngầm `/api/group/history`
        //   tối đa 5 nhóm mới nhất mỗi chu kỳ; CHỈ xoá khỏi `pending_group_gaps` khi `sync_group_history_catchup`
        //   thực sự hoàn tất, để nhóm #6..N tự động được bù đầy đủ ở chu kỳ kế tiếp mà không bị tin ngọn che lấp!
        if had_new_1v1 {
            let _ = self.request_old_messages(false);
        }
        if had_new_oa {
            let _ = self.request_old_oa_messages();
        }
        let pending_snapshot: Vec<(String, i64)> = self
            .pending_group_gaps
            .lock()
            .map(|m| m.iter().map(|(k, v)| (k.clone(), *v)).collect())
            .unwrap_or_default();
        if !pending_snapshot.is_empty() {
            let mut g_list: Vec<(i64, String)> = pending_snapshot
                .into_iter()
                .filter(|(gid, _)| !self.group_hist_cooling(gid))
                .map(|(gid, prev_ts)| {
                    let sort_ts = group_tip_ts
                        .get(&gid)
                        .copied()
                        .or_else(|| last_by_thread.get(&gid).map(|x| x.1))
                        .or_else(|| local_ts_before.get(&gid).copied())
                        .unwrap_or(prev_ts);
                    (sort_ts, gid)
                })
                .collect();
            g_list.sort_by(|a, b| b.0.cmp(&a.0));
            g_list.truncate(10);
            if !g_list.is_empty() {
                let mut set = tokio::task::JoinSet::new();
                for (_, gid) in g_list {
                    self.mark_group_hist(&gid);
                    let core = self.clone();
                    set.spawn(async move {
                        let ok = core.sync_group_history_catchup(&gid, 100).await.is_some();
                        (gid, ok)
                    });
                }
                let mut completed_gids = Vec::new();
                let _ = tokio::time::timeout(std::time::Duration::from_secs(8), async {
                    while let Some(joined) = set.join_next().await {
                        if let Ok((done_gid, true)) = joined {
                            completed_gids.push(done_gid);
                        }
                    }
                })
                .await;
                if !completed_gids.is_empty() && self.check_session_guard(&guard) {
                    if let Ok(mut map) = self.pending_group_gaps.lock() {
                        for done_gid in completed_gids {
                            map.remove(&done_gid);
                        }
                    }
                }
            }
        }

        // Hợp nhất các hội thoại người dùng chủ động đánh dấu "Chưa đọc" trên server (`getUnreadMark`).
        if let Ok(marked) = self.get_unread_marks().await {
            for id in marked {
                unread.insert(id);
            }
        }
        if !self.check_session_guard(&guard) {
            return Err("phiên đã thay đổi".into());
        }

        // Nạp preview tin cuối theo lô trong 1 lần khóa DB trên blocking pool (tận dụng index
        // `idx_messages_thread_type_ts` + `idx_messages_thread_ts_id` -> ~3ms cho 700 hội thoại).
        let out_ids: Vec<String> = out
            .iter()
            .filter_map(|t| t.get("id").and_then(|x| x.as_str()).map(str::to_string))
            .filter(|id| !id.is_empty())
            .collect();
        let db_prev = self.db.clone();
        let local_previews = tokio::task::spawn_blocking(move || db_prev.latest_previews_batch(&out_ids))
            .await
            .unwrap_or_default();

        for t in out.iter_mut() {
            let id = t.get("id").and_then(|x| x.as_str()).unwrap_or("").to_string();
            if let Some((text, ts, count)) = last_by_thread.get(&id) {
                if !text.is_empty() {
                    let preview: String = text.chars().take(120).collect();
                    t["last"] = json!(preview);
                }
                t["lastTs"] = json!(ts);
                if *count > 0 {
                    t["unread"] = json!(count);
                }
            }
            if unread.contains(&id) {
                if t.get("unread").and_then(|x| x.as_i64()).unwrap_or(0) == 0 {
                    t["unread"] = json!(1);
                }
                if t.get("last").and_then(|x| x.as_str()).unwrap_or("").is_empty() {
                    t["last"] = json!("Tin nhắn mới");
                }
            }
            let is_group = t.get("group").and_then(Value::as_bool).unwrap_or(false);
            if let Some((mt, text, ts, dir, sender)) = local_previews.get(&id) {
                let ts = *ts;
                let cur_ts = t.get("lastTs").and_then(|x| x.as_i64()).unwrap_or(0);
                // `get-last-msgs` đã ghi sẵn vào SQLite phía trên, nên luôn dùng `local_previews`
                // làm nguồn chuẩn duy nhất khi `ts >= cur_ts` để tránh nháy qua lại giữa 2 dạng preview.
                if ts > 0 && ts >= cur_ts {
                    let base = if text.trim().is_empty() || text == "[Tin nhắn]" {
                        media_label(mt).to_string()
                    } else {
                        text.chars().take(120).collect()
                    };
                    let formatted = format_sidebar_preview(is_group, dir, sender, &base);
                    if !formatted.is_empty() {
                        t["last"] = json!(formatted);
                    }
                    if ts > cur_ts {
                        t["lastTs"] = json!(ts);
                    }
                }
            }
        }
        // Giải mã mọi `globalId` 32 ký tự còn sót trong SQLite (nhóm, OA chưa kết bạn,
        // Cloud `My Documents`, người lạ từ sync-v2) qua `GET /api/gid/decrypt` rồi di trú
        // về ID số trước khi gộp danh sách hội thoại.
        // QUAN TRỌNG: Tách riêng nhóm (`conv_type == "group"`) để gọi `group_infos_bulk`
        // (getmg-v2), TUYỆT ĐỐI KHÔNG truyền ID nhóm vào `user_profiles_bulk` (getprofiles/v2)
        // vì không gian ID số nhóm và cá nhân độc lập nhau — gọi nhầm sẽ ghi đè tên nhóm thành tên user lạ!
        let mut unresolved_group_gids: std::collections::HashSet<String> =
            std::collections::HashSet::new();
        let mut unresolved_gids: Vec<String> = Vec::new();
        for r in self.db.conversations() {
            if looks_like_global_id(&r.id) {
                if r.conv_type == "group" {
                    unresolved_group_gids.insert(r.id.clone());
                }
                unresolved_gids.push(r.id);
            }
        }
        if !unresolved_gids.is_empty() {
            let dec = self.decrypt_global_ids(&unresolved_gids).await;
            if !self.check_session_guard(&guard) {
                return Err("phiên đã thay đổi".into());
            }
            if !dec.is_empty() {
                let mut dec_group_ids: Vec<String> = Vec::new();
                let mut dec_user_uids: Vec<String> = Vec::new();
                let mut dec_pairs: Vec<(String, String, String)> = Vec::with_capacity(dec.len());
                for (gid, uid) in dec {
                    if unresolved_group_gids.contains(&gid) || self.is_group(&uid) {
                        if !dec_group_ids.iter().any(|x| x == &uid) {
                            dec_group_ids.push(uid.clone());
                        }
                    } else if !dec_user_uids.iter().any(|x| x == &uid) {
                        dec_user_uids.push(uid.clone());
                    }
                    dec_pairs.push((gid, uid, String::new()));
                }
                self.db.migrate_global_ids(&dec_pairs, &me_global);
                if !dec_group_ids.is_empty() {
                    self.db.merge_group_ids(&dec_group_ids);
                    let _ = self.group_infos_bulk(&dec_group_ids).await;
                    if !self.check_session_guard(&guard) {
                        return Err("phiên đã thay đổi".into());
                    }
                }
                if !dec_user_uids.is_empty() {
                    let _ = self.user_profiles_bulk(&dec_user_uids).await;
                    if !self.check_session_guard(&guard) {
                        return Err("phiên đã thay đổi".into());
                    }
                }
            }
        }

        // Đồng bộ danh sách hội thoại tắt thông báo từ server (`getmute`, best-effort)
        // vào SQLite (không tạo dòng ma) + giữ tập overlay cho cả nhóm/bạn bè chưa nằm trong `conversations`.
        let now_sec = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        let server_muted: std::collections::HashSet<String> = match self.get_mute().await {
            Ok(v) => {
                if !self.check_session_guard(&guard) {
                    return Err("phiên đã thay đổi".into());
                }
                let muted_ids = parse_muted_ids(&v, now_sec);
                self.db.sync_muted_flags(&muted_ids);
                muted_ids.into_iter().collect()
            }
            Err(_) => {
                if !self.check_session_guard(&guard) {
                    return Err("phiên đã thay đổi".into());
                }
                self.db.server_muted_ids()
            }
        };

        // Chỉ chạy quét nâng cấp OA đúng 1 lần mỗi phiên đăng nhập (tránh quét messages mỗi 45s).
        static OA_UPGRADED_KEY: std::sync::OnceLock<std::sync::Mutex<(u64, String)>> =
            std::sync::OnceLock::new();
        let need_oa_scan = {
            let m = OA_UPGRADED_KEY.get_or_init(|| std::sync::Mutex::new((0, String::new())));
            let mut g = m.lock().unwrap_or_else(|e| e.into_inner());
            let key = (guard.session_gen, me_uid.clone());
            if *g != key {
                *g = key;
                true
            } else {
                false
            }
        };
        if need_oa_scan {
            let friend_ids: std::collections::HashSet<String> = out
                .iter()
                .filter(|t| {
                    t.get("isFriend").and_then(Value::as_bool).unwrap_or(false)
                        && !t.get("group").and_then(Value::as_bool).unwrap_or(false)
                        && !t.get("oa").and_then(Value::as_bool).unwrap_or(false)
                        && !t.get("cloud").and_then(Value::as_bool).unwrap_or(false)
                })
                .filter_map(|t| t.get("id").and_then(Value::as_str).map(str::to_string))
                .collect();
            let db_oa = self.db.clone();
            let core_chk = self.clone();
            let guard_chk = guard.clone();
            let _ = tokio::task::spawn_blocking(move || {
                if core_chk.check_session_guard(&guard_chk) {
                    let _ = db_oa.upgrade_oa_conversations_from_messages(&friend_ids);
                }
            })
            .await;
        }
        if !self.check_session_guard(&guard) {
            return Err("phiên đã thay đổi".into());
        }

        // Vật chất hoá đầy đủ: hội thoại ngoài friends/groups (Cloud của tôi,
        // My Documents, người lạ, OA chưa có trong danh bạ) hiện nếu có tin cuối,
        // và mọi thread đã sync được lưu trong registry — kể cả khi server
        // `get-last-msgs` không trả. Thread ẩn vẫn trả về kèm cờ `hidden`.
        let registry = self.db.conversations();
        let group_ids = self.db.group_ids();
        let names = self.db.user_names();
        merge_thread_sources(
            &mut out,
            &last_by_thread,
            &unread,
            &watermarks,
            &registry,
            &self.db,
            &me_uid,
            &names,
            &group_ids,
        );
        // Đảm bảo hội thoại Cloud của tôi / My Documents luôn hiện trong danh sách nếu đã biết `send2me_id`
        // (từ `getLoginInfo` hoặc lần đồng bộ trước), kể cả khi tài khoản chưa gửi tin Cloud nào.
        if !out
            .iter()
            .any(|t| t.get("cloud").and_then(Value::as_bool).unwrap_or(false))
        {
            if let Some(cloud_id) = self.send2me_id() {
                if let Some(existing) = out
                    .iter_mut()
                    .find(|t| t.get("id").and_then(Value::as_str) == Some(cloud_id.as_str()))
                {
                    existing["cloud"] = json!(true);
                    existing["isFriend"] = json!(false);
                    existing["oa"] = json!(false);
                } else {
                    self.db
                        .remember_conversation(&cloud_id, "Cloud của tôi", "", "cloud");
                    out.push(json!({
                        "id": cloud_id,
                        "name": "Cloud của tôi",
                        "avatar": "",
                        "group": false,
                        "oa": false,
                        "cloud": true,
                        "isFriend": false,
                        "last": "",
                        "lastTs": 0,
                        "unread": 0,
                        "derived": true,
                    }));
                }
            }
        }
        if !server_muted.is_empty() {
            for t in out.iter_mut() {
                let id = t.get("id").and_then(|x| x.as_str()).unwrap_or("");
                if !id.is_empty() && server_muted.contains(id) {
                    t["muted"] = json!(true);
                }
            }
        }
        // Backfill tên nhóm còn thiếu ("Nhóm <id>"/fallback id) qua getmg-v2,
        // và tự chữa lành đúng 1 lần các nhóm `derived` (ngoài 5 trang getlg/v3) từng bị
        // `user_profiles_bulk` phiên bản cũ ghi đè tên user lạ lên tên nhóm.
        enrich_missing_group_names(self, &mut out).await;
        if !self.check_session_guard(&guard) {
            return Err("phiên đã thay đổi".into());
        }
        if self.db.setting("group_names_healed_v1").as_deref() != Some("1") {
            let derived_gids: Vec<String> = out
                .iter()
                .filter(|t| {
                    t.get("group").and_then(Value::as_bool).unwrap_or(false)
                        && t.get("derived").and_then(Value::as_bool).unwrap_or(false)
                })
                .filter_map(|t| t.get("id").and_then(Value::as_str).map(str::trim))
                .filter(|id| !id.is_empty() && !looks_like_global_id(id))
                .map(str::to_string)
                .collect();
            if !derived_gids.is_empty() {
                let infos = self.group_infos_bulk(&derived_gids).await;
                if !self.check_session_guard(&guard) {
                    return Err("phiên đã thay đổi".into());
                }
                let gmap_heal: std::collections::HashMap<&str, &Value> = infos
                    .iter()
                    .filter_map(|g| {
                        let id = g.get("id").and_then(Value::as_str)?;
                        (!id.is_empty()).then_some((id, g))
                    })
                    .collect();
                if !gmap_heal.is_empty() {
                    for t in out.iter_mut() {
                        let id = t.get("id").and_then(Value::as_str).unwrap_or("").to_string();
                        let Some(g) = gmap_heal.get(id.as_str()) else {
                            continue;
                        };
                        let name = g.get("name").and_then(Value::as_str).unwrap_or("").trim();
                        if !name.is_empty() {
                            t["name"] = json!(name);
                        }
                        let avatar = g.get("avatar").and_then(Value::as_str).unwrap_or("");
                        if !avatar.is_empty()
                            && t.get("avatar")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .trim()
                                .is_empty()
                        {
                            t["avatar"] = json!(avatar);
                        }
                        if let Some(avs) = g
                            .get("memberAvatars")
                            .and_then(Value::as_array)
                            .filter(|a| !a.is_empty())
                        {
                            let has_avs = t
                                .get("memberAvatars")
                                .and_then(Value::as_array)
                                .map(|a| !a.is_empty())
                                .unwrap_or(false);
                            if !has_avs {
                                t["memberAvatars"] = json!(avs);
                            }
                        }
                        let total = g.get("total").and_then(Value::as_i64).unwrap_or(0);
                        if total > 0 {
                            t["member"] = json!(total);
                        }
                    }
                    self.db.set_setting("group_names_healed_v1", "1");
                }
            } else {
                self.db.set_setting("group_names_healed_v1", "1");
            }
        }
        enrich_missing_user_names(self, &mut out).await;
        if !self.check_session_guard(&guard) {
            return Err("phiên đã thay đổi".into());
        }
        // Hợp nhất tên gợi nhớ (alias) người dùng đã đặt (`GET /api/alias/list/v2`, 12205).
        // Giữ bản alias gần nhất theo `(session_gen, me_uid)` nếu API alias tạm lỗi để tên gợi nhớ không bị nháy
        // về tên gốc trên hàng loạt thẻ hội thoại.
        let aliases_map = match self.get_aliases().await {
            Ok(m) => {
                if !self.check_session_guard(&guard) {
                    return Err("phiên đã thay đổi".into());
                }
                self.replace_alias_cache(&m);
                m
            }
            Err(_) => {
                if !self.check_session_guard(&guard) {
                    return Err("phiên đã thay đổi".into());
                }
                self.cached_aliases_for_session()
            }
        };
        if !aliases_map.is_empty() {
            for t in out.iter_mut() {
                if t.get("group").and_then(|x| x.as_bool()).unwrap_or(false) {
                    continue;
                }
                let id = t.get("id").and_then(|x| x.as_str()).unwrap_or("").to_string();
                if let Some(al) = aliases_map.get(&id).filter(|s| !s.trim().is_empty()) {
                    t["name"] = json!(al);
                    t["alias"] = json!(al);
                }
            }
        }
        // Gắn metadata người gửi tin cuối (`lastMine`, `lastSender`) theo lô trong 1 lần đọc WAL,
        // tái sử dụng bảng `names` đã nạp thay vì truy vấn N+1 dưới khóa writer.
        let meta_ids: Vec<String> = out
            .iter()
            .filter_map(|t| t.get("id").and_then(|x| x.as_str()).map(str::to_string))
            .filter(|id| !id.is_empty())
            .collect();
        let sender_meta = self.db.latest_sender_meta_batch(&meta_ids, &names);
        let my_msg_threads = self.db.threads_with_my_messages();
        for t in out.iter_mut() {
            let id = t.get("id").and_then(|x| x.as_str()).unwrap_or("");
            let mut has_my_msg = my_msg_threads.contains(id);
            if let Some((mine, sender)) = sender_meta.get(id) {
                t["lastMine"] = json!(*mine);
                if *mine {
                    has_my_msg = true;
                }
                if !sender.is_empty() {
                    t["lastSender"] = json!(sender);
                }
            }
            if has_my_msg {
                t["hasMyMsg"] = json!(true);
            }
        }
        self.db.shrink_memory();
        let unread_count = out
            .iter()
            .filter(|t| t.get("unread").and_then(|x| x.as_i64()).unwrap_or(0) > 0)
            .count();
        eprintln!(
            "[chat] threads -> {} hội thoại ({} unread)",
            out.len(),
            unread_count
        );
        Ok(out)
    }

    /// Đọc lịch sử thuần SQLite cục bộ (< 1ms, không gọi mạng) để mở hội thoại
    /// tức thì theo cơ chế Stale-While-Revalidate.
    pub fn history_local(
        &self,
        thread_id: &str,
        before_ts: Option<i64>,
        after_ts: Option<i64>,
        limit: u32,
    ) -> Result<Vec<Value>, String> {
        let limit = limit.clamp(1, 200);
        self.db.history(thread_id, before_ts, after_ts, limit)
    }

    /// Đọc trực tiếp cửa sổ tin nhắn xung quanh một mốc thời gian `target_ts`
    /// (`before` tin cũ hơn + `after` tin mới hơn) từ SQLite cục bộ (< 2ms),
    /// phục vụ nhảy thẳng tới kết quả tìm kiếm rất xa mà không cần cuộn từng trang.
    pub fn history_around(
        &self,
        thread_id: &str,
        target_ts: i64,
        before: usize,
        after: usize,
    ) -> Result<(Vec<Value>, bool, bool), String> {
        self.db.history_around(thread_id, target_ts, before, after)
    }

    /// Đồng bộ nền lịch sử từ server cho hội thoại đang mở:
    /// - Xin server đẩy lại reaction cũ (WS 610/611) và hàng đợi tin nhắn gần đây (WS 510/511,
    ///   debounce 20s — chạy ngầm không bật popup điện thoại).
    /// - Nếu là nhóm, gọi `GET /api/group/history` và cache vào SQLite.
    /// Trả về `Ok(true)` nếu có thêm/cập nhật tin nhắn trong SQLite.
    pub async fn sync_history_remote(&self, thread_id: &str, limit: u32) -> Result<bool, String> {
        let is_group = self.is_group(thread_id);
        if let Err(e) = self.request_old_reactions(thread_id) {
            eprintln!("[chat] requestOldReactions {thread_id}: {e}");
        }
        if let Err(e) = self.request_old_messages(is_group) {
            eprintln!("[chat] requestOldMessages {thread_id}: {e}");
        }
        if !is_group {
            // Với hội thoại OA / ZNS: đồng thời kéo bổ sung các queue OA WS (513/516/518) có debounce 20s.
            let is_oa_thread = self
                .db
                .conversations()
                .into_iter()
                .any(|c| c.id == thread_id && c.conv_type == "oa");
            if is_oa_thread {
                let _ = self.request_old_oa_messages();
            }
            return Ok(false);
        }
        self.sync_group_history_once(thread_id, limit).await
    }

    /// Kéo lịch sử nhóm qua `GET /api/group/history` và lưu trực tiếp vào SQLite.
    pub(crate) async fn sync_group_history_once(
        &self,
        thread_id: &str,
        limit: u32,
    ) -> Result<bool, String> {
        let _ = self.session_parts()?;
        Ok(self
            .sync_group_history_catchup(thread_id, limit)
            .await
            .unwrap_or(false))
    }

    /// Bản nội bộ trả `Some(touched)` khi HTTP `/api/group/history` thực sự thành công và commit xong
    /// dưới đúng `SessionGuard`, hoặc `None` khi lỗi mạng / timeout / đổi tài khoản giữa chừng.
    async fn sync_group_history_catchup(
        &self,
        thread_id: &str,
        limit: u32,
    ) -> Option<bool> {
        let limit = limit.clamp(1, 200);
        let parts = self.session_parts().ok()?;
        let guard = self.session_guard_for_uid(parts.uid.clone());
        let mut ctx = parts.ctx;
        ctx.api_type = PC_API_TYPE;
        ctx.api_version = PC_API_VERSION;
        let secret = parts.secret;
        let cookies = parts.cookies;

        let fetch_count = limit.clamp(40, 100);
        let group_host = zalo_core::api::resolve_host(&self.service_map_value(), &["group"])
            .unwrap_or_else(|| "https://tt-group-wpa.chat.zalo.me".to_string());
        let v = zalo_core::api::pc_get_with_cookies(
            &ctx,
            &secret,
            &group_host,
            "/api/group/history",
            &json!({"grid": thread_id, "count": fetch_count}),
            Some(&cookies),
        )
        .await
        .ok()?;
        if !self.check_session_guard(&guard) {
            return None;
        }
        let msgs_arr = v
            .pointer("/data/groupMsgs")
            .or_else(|| v.get("groupMsgs"))
            .or_else(|| v.pointer("/data/msgs"))
            .or_else(|| v.get("msgs"))
            .and_then(|x| x.as_array())?
            .clone();

        let core_bg = self.clone();
        let guard_bg = guard.clone();
        let tid_bg = thread_id.to_string();
        let my_uid = ctx.uid.clone().unwrap_or_default();
        let (touched_init, had_unresolved_sender) = tokio::task::spawn_blocking(move || {
            if !core_bg.check_session_guard(&guard_bg) {
                return None;
            }
            let known_names = core_bg.db.user_names();
            let val_id = |obj: &Value, key: &str| -> String {
                match obj.get(key) {
                    Some(Value::String(s)) => s.clone(),
                    Some(Value::Number(n)) => n.to_string(),
                    _ => String::new(),
                }
            };
            let mut touched = false;
            let mut had_unresolved = false;
            let mut newest: Option<(i64, String, String, String, String)> = None;
            let mut user_ops: Vec<FriendDbEntry> = Vec::new();
            for m in &msgs_arr {
                if !core_bg.check_session_guard(&guard_bg) {
                    return None;
                }
                let uid_from = val_id(m, "uidFrom");
                let mine =
                    uid_from == "0" || (!uid_from.is_empty() && uid_from == my_uid);
                let mtype = m.get("msgType").and_then(|x| x.as_str()).unwrap_or("");
                let content_value = m.get("content").cloned().unwrap_or(Value::Null);
                let mentions_val = extract_mentions_from_msg(m);
                let content = embed_meta_in_content(
                    m.get("content"),
                    m.get("quote"),
                    m.get("propertyExt"),
                    mentions_val.as_ref(),
                );
                let text = match group_history_text(mtype, &content_value) {
                    Some(text) => text,
                    None => {
                        let ids = deleted_ids_from_content(&content);
                        if !ids.is_empty() {
                            let (_, touched_tids) =
                                core_bg.db.delete_messages_by_ids_with_threads(&ids);
                            let mut notify_tids = touched_tids;
                            if !notify_tids.iter().any(|t| t == &tid_bg) {
                                notify_tids.push(tid_bg.clone());
                            }
                            for dtid in notify_tids {
                                core_bg.emit(
                                    "chat-event",
                                    json!({
                                        "type": "delete",
                                        "thread_id": dtid,
                                        "ids": ids,
                                    }),
                                );
                            }
                            touched = true;
                        }
                        continue;
                    }
                };
                let ts = m
                    .get("ts")
                    .and_then(|x| x.as_str())
                    .and_then(|s| s.parse::<i64>().ok())
                    .or_else(|| m.get("ts").and_then(|x| x.as_i64()))
                    .unwrap_or(0);
                if ts <= 0 {
                    continue;
                }
                let raw_sender = m.get("dName").and_then(|x| x.as_str()).unwrap_or("");
                if !raw_sender.is_empty() && !uid_from.is_empty() && uid_from != "0" {
                    user_ops.push(FriendDbEntry {
                        uid: uid_from.clone(),
                        name: raw_sender.to_string(),
                        avatar: String::new(),
                        mode: FriendConvMode::None,
                    });
                }
                let sender = if mine {
                    String::new()
                } else if !raw_sender.is_empty() {
                    raw_sender.to_string()
                } else if let Some(known) =
                    known_names.get(&uid_from).filter(|s| !s.trim().is_empty())
                {
                    known.clone()
                } else if !uid_from.is_empty() && uid_from != "0" {
                    had_unresolved = true;
                    uid_from.clone()
                } else {
                    String::new()
                };
                let mid = val_id(m, "msgId");
                let cid = val_id(m, "cliMsgId");
                let mid_opt = if mid.is_empty() { None } else { Some(mid.as_str()) };
                let cid_opt = if cid.is_empty() { None } else { Some(cid.as_str()) };
                if core_bg.db.is_message_deleted(&tid_bg, mid_opt, cid_opt, ts)
                    || core_bg.db.is_message_trashed_or_hidden(&tid_bg, mid_opt, cid_opt, ts)
                {
                    continue;
                }
                if mtype == "chat.undo" {
                    let ids = recalled_ids_from_content(&content);
                    if !ids.is_empty() && core_bg.db.recall_messages_by_ids(&ids) > 0 {
                        touched = true;
                        if newest.as_ref().map(|n| ts > n.0).unwrap_or(true) {
                            newest = Some((
                                ts,
                                "Tin nhắn đã được thu hồi".to_string(),
                                "chat.undo".to_string(),
                                mid,
                                cid,
                            ));
                        }
                        continue;
                    }
                }
                let sender_uid = if mine {
                    my_uid.clone()
                } else {
                    uid_from.clone()
                };
                let inserted = core_bg.db.cache_message_with_uid(
                    &tid_bg,
                    mine,
                    &sender,
                    &sender_uid,
                    &text,
                    ts,
                    mid_opt,
                    cid_opt,
                    mtype,
                    &content,
                );
                let retimed = !matches!(mtype, "chat.delete" | "chat.undo" | "recall")
                    && core_bg.db.adopt_server_ts(&tid_bg, mid_opt, ts);
                if inserted || retimed {
                    touched = true;
                }
                if mtype != "chat.delete" && newest.as_ref().map(|n| ts > n.0).unwrap_or(true) {
                    let already_recalled = !inserted
                        && is_message_recalled_in_db(&core_bg.db, &tid_bg, mid_opt, cid_opt);
                    let (eff_label, eff_type) = if already_recalled {
                        ("Tin nhắn đã được thu hồi".to_string(), "chat.undo".to_string())
                    } else {
                        (text.chars().take(120).collect(), mtype.to_string())
                    };
                    newest = Some((ts, eff_label, eff_type, mid, cid));
                }
            }
            if !user_ops.is_empty() && core_bg.check_session_guard(&guard_bg) {
                batch_persist_friend_identities(&core_bg.db, None, &user_ops);
            }
            if let Some((ts, label, mtype, mid, cid)) = newest {
                if core_bg.check_session_guard(&guard_bg) {
                    core_bg.db.update_conversation_last(
                        &tid_bg,
                        "group",
                        &label,
                        &mtype,
                        ts,
                        &mid,
                        &cid,
                    );
                }
            }
            Some((touched, had_unresolved))
        })
        .await
        .ok()
        .flatten()?;

        let mut touched = touched_init;
        if had_unresolved_sender && self.check_session_guard(&guard) {
            if self.resolve_unknown_senders(Some(thread_id), 80).await > 0 {
                touched = true;
            }
        }
        self.check_session_guard(&guard).then_some(touched)
    }

    /// Giải mã tên thật cho các người gửi chưa có tên trong `messages.sender`
    /// (thành viên nhóm ngoài danh bạ: globalId 32 ký tự hoặc uid số thuần).
    pub async fn resolve_unknown_senders(&self, thread_id: Option<&str>, limit: usize) -> usize {
        let guard = self.session_guard();
        if !self.check_session_guard(&guard) {
            return 0;
        }
        let db_read = self.db.clone();
        let tid_owned = thread_id.map(str::to_string);
        let (mut total, unresolved) = tokio::task::spawn_blocking(move || {
            let t = db_read.backfill_cached_sender_names();
            let u = db_read.unresolved_sender_ids(tid_owned.as_deref(), limit);
            (t, u)
        })
        .await
        .unwrap_or_default();
        if unresolved.is_empty() {
            return total;
        }
        let mut gids = Vec::new();
        let mut direct_uids = Vec::new();
        for s in &unresolved {
            if looks_like_global_id(s) {
                gids.push(s.clone());
            } else if s.len() >= 6 && s.bytes().all(|b| b.is_ascii_digit()) {
                direct_uids.push(s.clone());
            }
        }
        let gid_to_uid = if gids.is_empty() {
            std::collections::HashMap::new()
        } else {
            self.decrypt_global_ids(&gids).await
        };
        if !self.check_session_guard(&guard) {
            return total;
        }
        let mut uids_to_fetch: Vec<String> = direct_uids;
        for uid in gid_to_uid.values() {
            if !uid.is_empty() && !uids_to_fetch.iter().any(|x| x == uid) {
                uids_to_fetch.push(uid.clone());
            }
        }
        if uids_to_fetch.is_empty() {
            return total;
        }
        let mut profs = self.user_profiles_bulk(&uids_to_fetch).await;
        if !self.check_session_guard(&guard) {
            return total;
        }
        let extract_name = |p: &Value, uid: &str| -> String {
            p.get("name")
                .or_else(|| p.get("displayName"))
                .or_else(|| p.get("dName"))
                .or_else(|| p.get("zaloName"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty() && *s != uid)
                .unwrap_or("")
                .to_string()
        };
        let missing_uids: Vec<String> = uids_to_fetch
            .iter()
            .filter(|uid| {
                profs
                    .get(uid.as_str())
                    .map(|p| extract_name(p, uid).is_empty())
                    .unwrap_or(true)
            })
            .cloned()
            .collect();
        if !missing_uids.is_empty() {
            let extra = self.group_member_profiles_bulk(&missing_uids).await;
            for (uid, p) in extra {
                profs.entry(uid).or_insert(p);
            }
        }
        if profs.is_empty() || !self.check_session_guard(&guard) {
            return total;
        }
        let mut mapping: Vec<(String, String)> = Vec::new();
        for (uid, p) in &profs {
            let name = extract_name(p, uid);
            if !name.is_empty() {
                mapping.push((uid.clone(), name));
            }
        }
        for (gid, uid) in &gid_to_uid {
            if let Some(p) = profs.get(uid) {
                let name = extract_name(p, uid);
                if !name.is_empty() {
                    mapping.push((gid.clone(), name));
                }
            }
        }
        if self.check_session_guard(&guard) {
            let db_write = self.db.clone();
            total += tokio::task::spawn_blocking(move || db_write.resolve_sender_names(&mapping))
                .await
                .unwrap_or(0);
        }
        total
    }

    pub async fn history(
        &self,
        thread_id: &str,
        before_ts: Option<i64>,
        after_ts: Option<i64>,
        limit: u32,
    ) -> Result<Vec<Value>, String> {
        let guard = self.session_guard();
        let limit = limit.clamp(1, 200);
        if before_ts.is_none() {
            let _ = self.sync_history_remote(thread_id, limit).await;
        }
        if !self.check_session_guard(&guard) {
            return Err("phiên đã thay đổi".into());
        }
        let _ = self.resolve_unknown_senders(Some(thread_id), 80).await;
        if !self.check_session_guard(&guard) {
            return Err("phiên đã thay đổi".into());
        }
        self.history_local(thread_id, before_ts, after_ts, limit)
    }

    pub async fn send_text(&self, thread_id: &str, text: &str) -> Result<Value, String> {
        self.send_text_with(thread_id, text, None, None).await
    }

    /// Gửi tin nhắn văn bản kèm trích dẫn (quote) hoặc nhắc tên (mention):
    /// - 1-1 text: `POST {chat}/api/message/sms` (11151)
    /// - Nhóm text: `POST {group}/api/group/sendmsg` (11163)
    /// - 1-1 quote: `POST {chat}/api/message/quote` (11771)
    /// - Nhóm quote: `POST {group}/api/group/quote` (11197)
    /// - Nhóm mention (không quote): `POST {group}/api/group/mention` (11198)
    pub async fn send_text_with(
        &self,
        thread_id: &str,
        text: &str,
        quote: Option<Value>,
        mentions: Option<Value>,
    ) -> Result<Value, String> {
        self.send_text_with_styles(thread_id, text, quote, mentions, None)
            .await
    }

    /// Gửi tin nhắn văn bản kèm quote/mention và tuỳ chọn định dạng Rich Text (`textProperties.styles`).
    pub async fn send_text_with_styles(
        &self,
        thread_id: &str,
        text: &str,
        quote: Option<Value>,
        mentions: Option<Value>,
        styles: Option<Value>,
    ) -> Result<Value, String> {
        self.send_text_with_id(thread_id, text, now_millis(), quote, mentions, styles)
            .await
            .map(|(value, _)| value)
    }

    /// Giữ cùng clientId cho tin tạm, các lần thử và bản lưu trong DB.
    pub async fn send_text_with_id(
        &self,
        thread_id: &str,
        text: &str,
        client_id: i64,
        mut quote: Option<Value>,
        mentions: Option<Value>,
        styles: Option<Value>,
    ) -> Result<(Value, bool), String> {
        let parts = self.session_parts()?;
        let guard = self.session_guard_for_uid(parts.uid.clone());
        let my_uid = parts.uid.clone();
        let mut ctx: Context = parts.ctx;
        ctx.api_type = PC_API_TYPE;
        ctx.api_version = PC_API_VERSION;
        let secret = parts.secret;
        let cookies = parts.cookies;
        let imei = ctx.imei.clone().unwrap_or_default();
        let is_group = self.is_group(thread_id);

        let text_props_str = styles
            .as_ref()
            .filter(|s| s.as_array().is_some_and(|a| !a.is_empty()))
            .map(|s| json!({ "styles": s, "ver": 0 }).to_string());
        let mut without_quote = false;
        let inner = loop {
            let (host_keys, fallback_host, path, mut payload) = build_send_route(
                is_group,
                thread_id,
                text,
                client_id,
                &imei,
                quote.as_ref(),
                mentions.as_ref(),
            );
            if let Some(tp) = text_props_str.as_ref() {
                payload["textProperties"] = Value::String(tp.clone());
            }
            let host = zalo_core::api::resolve_host(&self.service_map_value(), host_keys)
                .unwrap_or_else(|| fallback_host.to_string());
            let result =
                zalo_core::api::post_text(&ctx, &secret, &host, path, &payload, &cookies, || {
                    self.check_session_guard(&guard)
                })
                .await;
            if quote.as_ref().is_some_and(|q| !q.is_null()) && quote_rejected(&result) {
                quote = None;
                without_quote = true;
                continue;
            }
            // Lỗi transport nghi "phiên hết hạn" -> validate & force_logout nếu server xác nhận (#79).
            if let Err(e) = &result {
                self.note_session_error_if_auth(e);
            }
            let inner = result.map_err(|e| e.to_string())?;
            // Lỗi logic 600 (phiên hết hạn) từ chính response gửi tin -> validate (#79).
            let inner_ec = inner
                .get("error_code")
                .or_else(|| inner.pointer("/data/error_code"))
                .and_then(Value::as_i64)
                .unwrap_or(0);
            if inner_ec == 600 {
                self.spawn_session_validate();
            }
            check_zalo_ec(&inner, "Gửi tin nhắn")?;
            break inner;
        };

        // Lưu msgId server trả về (hỗ trợ cả string lẫn number, cả /data/msgId lẫn /msgId) + clientId.
        let sent_msg_id = inner
            .get("data")
            .and_then(|d| d.get("msgId"))
            .or_else(|| inner.get("msgId"))
            .map(|v| match v {
                Value::String(s) => s.clone(),
                Value::Number(n) => n.to_string(),
                _ => String::new(),
            })
            .unwrap_or_default();
        let cli_str = client_id.to_string();
        let base_content_val = match (quote.as_ref(), text_props_str.as_ref()) {
            (Some(q), Some(tp)) => Some(json!({
                "action": "rtf",
                "title": text,
                "text": text,
                "params": tp,
                "quote": q
            })),
            (None, Some(tp)) => Some(json!({
                "action": "rtf",
                "title": text,
                "text": text,
                "params": tp
            })),
            (Some(q), None) => Some(json!({ "text": text, "quote": q })),
            (None, None) => None,
        };
        let content_json = match (base_content_val, mentions.as_ref()) {
            (Some(v), m) => embed_meta_in_content(Some(&v), None, None, m),
            (None, Some(m)) => {
                let text_val = Value::String(text.to_string());
                let embedded = embed_meta_in_content(Some(&text_val), None, None, Some(m));
                if embedded == text {
                    String::new()
                } else {
                    embedded
                }
            }
            (None, None) => String::new(),
        };
        if self.check_session_guard(&guard) {
            self.db.cache_message_with_uid(
                thread_id,
                true,
                "",
                &my_uid,
                text,
                client_id,
                if sent_msg_id.is_empty() {
                    None
                } else {
                    Some(&sent_msg_id)
                },
                Some(&cli_str),
                "webchat",
                &content_json,
            );
            self.db.update_conversation_last(
                thread_id,
                if is_group { "group" } else { "user" },
                text,
                "webchat",
                client_id,
                &sent_msg_id,
                &cli_str,
            );
        }
        // Gửi xong thì hết "đang nhập".
        self.clear_typing(thread_id);
        Ok((
            json!({"ok": true, "msg": inner, "clientId": client_id, "msgId": sent_msg_id}),
            without_quote,
        ))
    }

    /// Gửi tín hiệu "đang soạn tin" (typing indicator):
    /// - Nhóm: `POST {group}/api/group/typing` (11196) `{grid, imei}`
    /// - 1-1:  `POST {chat}/api/message/typing` (11144) `{toid, destType: 3, imei}`
    pub async fn typing_start(&self, thread_id: &str) -> Result<Value, String> {
        if self.typing_throttled(thread_id) {
            return Ok(json!({"ok": true, "throttled": true}));
        }
        let parts = self.session_parts()?;
        let mut ctx: Context = parts.ctx;
        ctx.api_type = PC_API_TYPE;
        ctx.api_version = PC_API_VERSION;
        let imei = ctx.imei.clone().unwrap_or_default();
        let smap = self.service_map_value();
        let (host, path, payload) = if self.is_group(thread_id) {
            let host = zalo_core::api::resolve_host(&smap, &["group"])
                .unwrap_or_else(|| "https://tt-group-wpa.chat.zalo.me".to_string());
            (
                host,
                "/api/group/typing",
                json!({"grid": thread_id, "imei": imei}),
            )
        } else {
            let host = zalo_core::api::resolve_host(&smap, &["chat", "chat4"])
                .unwrap_or_else(|| "https://tt-chat4-wpa.chat.zalo.me".to_string());
            (
                host,
                "/api/message/typing",
                json!({"toid": thread_id, "destType": 3, "imei": imei}),
            )
        };
        zalo_core::api::pc_post(&ctx, &parts.secret, &host, path, &payload, Some(&parts.cookies))
            .await
            .map_err(|e| e.to_string())?;
        Ok(json!({"ok": true}))
    }

    /// Dừng trạng thái "đang soạn tin": xoá bộ đếm debounce cục bộ (máy chủ tự hết hạn
    /// trạng thái typing sau vài giây khi không nhận thêm tín hiệu mới).
    /// Trả về `{ok: true}` ngay lập tức.
    pub async fn typing_stop(&self, thread_id: &str) -> Result<Value, String> {
        let _ = self.session_parts()?;
        self.clear_typing(thread_id);
        Ok(json!({"ok": true}))
    }

    /// Báo đã nhận (`deliveredv2` 1-1 + group) theo đúng payload `msgInfos` của Zalo.
    pub async fn mark_delivered(
        &self,
        thread_id: &str,
        msg_ids: &[String],
    ) -> Result<Value, String> {
        let parts = self.session_parts()?;
        let mut ctx: Context = parts.ctx;
        ctx.api_type = PC_API_TYPE;
        ctx.api_version = PC_API_VERSION;
        let imei = ctx.imei.clone().unwrap_or_default();
        let is_group = self.is_group(thread_id);
        let Some(data) = self.build_seen_msg_items(thread_id, is_group, msg_ids) else {
            return Ok(json!({"ok": true, "skipped": true}));
        };
        let mut infos = json!({ "seen": 0, "data": data });
        if is_group {
            infos["grid"] = json!(thread_id);
        }
        let (host, path, payload) = if is_group {
            let host = zalo_core::api::resolve_host(&self.service_map_value(), &["group"])
                .unwrap_or_else(|| "https://tt-group-wpa.chat.zalo.me".to_string());
            (
                host,
                "/api/group/deliveredv2",
                json!({ "msgInfos": infos.to_string(), "imei": imei }),
            )
        } else {
            let host =
                zalo_core::api::resolve_host(&self.service_map_value(), &["chat", "chat4"])
                    .unwrap_or_else(|| "https://tt-chat4-wpa.chat.zalo.me".to_string());
            (
                host,
                "/api/message/deliveredv2",
                json!({ "msgInfos": infos.to_string() }),
            )
        };
        zalo_core::api::pc_post(&ctx, &parts.secret, &host, path, &payload, Some(&parts.cookies))
            .await
            .map_err(|e| e.to_string())
    }

    /// Báo đã xem (`seenv2` cho hội thoại 1-1 và nhóm) với cấu trúc `msgInfos`,
    /// đồng thời gỡ đánh dấu chưa đọc thủ công (`removeUnreadMark`) nếu có và cập nhật mốc đọc local.
    pub async fn mark_seen(&self, thread_id: &str, msg_ids: &[String]) -> Result<Value, String> {
        let parts = self.session_parts()?;
        let mut ctx: Context = parts.ctx;
        ctx.api_type = PC_API_TYPE;
        ctx.api_version = PC_API_VERSION;
        let imei = ctx.imei.clone().unwrap_or_default();
        let is_group = self.is_group(thread_id);
        let mut last_resp = json!({"ok": true});
        if let Some(data) = self.build_seen_msg_items(thread_id, is_group, msg_ids) {
            let infos = if is_group {
                json!({ "data": data, "grid": thread_id })
            } else {
                json!({ "data": data, "senderId": thread_id })
            };
            let (host, path, payload) = if is_group {
                let host = zalo_core::api::resolve_host(&self.service_map_value(), &["group"])
                    .unwrap_or_else(|| "https://tt-group-wpa.chat.zalo.me".to_string());
                (
                    host,
                    "/api/group/seenv2",
                    json!({ "msgInfos": infos.to_string(), "imei": imei }),
                )
            } else {
                let host =
                    zalo_core::api::resolve_host(&self.service_map_value(), &["chat", "chat4"])
                        .unwrap_or_else(|| "https://tt-chat4-wpa.chat.zalo.me".to_string());
                (
                    host,
                    "/api/message/seenv2",
                    json!({ "msgInfos": infos.to_string(), "imei": imei }),
                )
            };
            last_resp = zalo_core::api::pc_post(
                &ctx,
                &parts.secret,
                &host,
                path,
                &payload,
                Some(&parts.cookies),
            )
            .await
            .map_err(|e| e.to_string())?;
            // Cơ chế dự phòng xác nhận đã xem: nếu `seenv2` trả mã lỗi (`error_code != 0`)
            // hoặc nhóm thiếu `si` (uid người gửi số), gọi thêm endpoint v1 (`/api/group/seen`
            // hoặc `/api/message/seen`) chỉ cần `msg_ids` + `grid`/`senderId` để đồng bộ sang
            // các thiết bị khác trong tài khoản ngay lập tức.
            let v2_ec = last_resp
                .get("error_code")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let missing_group_si = is_group
                && data
                    .first()
                    .and_then(|x| x.get("si"))
                    .and_then(Value::as_str)
                    .map(|s| s.is_empty() || s == "0")
                    .unwrap_or(true);
            if v2_ec != 0 || missing_group_si {
                let numeric_ids: Vec<Value> = data
                    .iter()
                    .filter_map(|item| item.get("gmi").and_then(Value::as_str))
                    .filter(|s| !s.is_empty())
                    .map(|s| {
                        s.parse::<i64>()
                            .map(Value::from)
                            .unwrap_or_else(|_| Value::String(s.to_string()))
                    })
                    .collect();
                if !numeric_ids.is_empty() {
                    let (v1_path, v1_payload) = if is_group {
                        (
                            "/api/group/seen",
                            json!({
                                "msg_ids": numeric_ids,
                                "grid": thread_id.parse::<i64>().map(Value::from).unwrap_or_else(|_| json!(thread_id)),
                            }),
                        )
                    } else {
                        (
                            "/api/message/seen",
                            json!({
                                "msg_ids": numeric_ids,
                                "senderId": thread_id.parse::<i64>().map(Value::from).unwrap_or_else(|_| json!(thread_id)),
                            }),
                        )
                    };
                    if let Ok(v1_resp) = zalo_core::api::pc_post(
                        &ctx,
                        &parts.secret,
                        &host,
                        v1_path,
                        &v1_payload,
                        Some(&parts.cookies),
                    )
                    .await
                    {
                        if v2_ec != 0 {
                            last_resp = v1_resp;
                        }
                    }
                }
            }
        }
        // Gỡ nhãn "đánh dấu chưa đọc" thủ công trên server (best-effort) để
        // lần sync kế tiếp không khôi phục badge unread sau khi đã mở hội thoại.
        let _ = self.set_unread_mark(thread_id, false).await;
        self.db.mark_thread_read(thread_id);
        Ok(last_resp)
    }

    /// Xây mảng `msgInfos.data` chuẩn Zalo (`gmi`, `cmi`, `si`, `di`, `mt`, `st`, `at`, `cmd`, `ts`)
    /// từ DB local (hoặc danh sách `msg_ids` truyền vào).
    fn build_seen_msg_items(
        &self,
        thread_id: &str,
        is_group: bool,
        msg_ids: &[String],
    ) -> Option<Vec<Value>> {
        let info = self.db.latest_seen_info(thread_id);
        if !msg_ids.is_empty() {
            let (fallback_cmi, fallback_si, fallback_mt, fallback_ts) = info
                .as_ref()
                .map(|(_, cmi, si, mt, ts)| (cmi.clone(), si.clone(), mt.clone(), *ts))
                .unwrap_or_else(|| (String::new(), String::new(), "webchat".to_string(), 0));
            let si = if is_group {
                if !fallback_si.is_empty() && fallback_si.chars().all(|c| c.is_ascii_digit()) {
                    fallback_si
                } else {
                    "0".to_string()
                }
            } else {
                thread_id.to_string()
            };
            let di = if is_group { thread_id } else { "0" };
            let items: Vec<Value> = msg_ids
                .iter()
                .filter(|id| !id.trim().is_empty())
                .map(|gmi| {
                    json!({
                        "cmi": if fallback_cmi.is_empty() { gmi.as_str() } else { fallback_cmi.as_str() },
                        "gmi": gmi,
                        "si": si,
                        "di": di,
                        "mt": if fallback_mt.is_empty() { "webchat" } else { fallback_mt.as_str() },
                        "st": 0,
                        "at": 0,
                        "cmd": 0,
                        "ts": fallback_ts.max(0),
                    })
                })
                .collect();
            return (!items.is_empty()).then_some(items);
        }
        let (gmi, cmi, sender, mt, ts) = info?;
        if gmi.trim().is_empty() {
            return None;
        }
        let si = if is_group {
            if !sender.is_empty() && sender.chars().all(|c| c.is_ascii_digit()) {
                sender
            } else if let Some(uid) = self.db.find_uid_by_name(&sender) {
                uid
            } else {
                "0".to_string()
            }
        } else {
            thread_id.to_string()
        };
        let di = if is_group { thread_id } else { "0" };
        Some(vec![json!({
            "cmi": if cmi.is_empty() { gmi.as_str() } else { cmi.as_str() },
            "gmi": gmi,
            "si": si,
            "di": di,
            "mt": if mt.is_empty() { "webchat" } else { mt.as_str() },
            "st": 0,
            "at": 0,
            "cmd": 0,
            "ts": ts.max(0),
        })])
    }

    /// msgId mới nhất của thread trong DB local (mốc cho delivered/seen).
    pub fn latest_msg_id(&self, thread_id: &str) -> Option<String> {
        serde_json::from_str::<std::collections::HashMap<String, String>>(
            &self.db.local_msg_map(),
        )
        .ok()
        .and_then(|m| m.get(thread_id).cloned())
    }

    /// Đánh dấu thread đã đọc cục bộ: reset số chưa đọc registry + đẩy mốc
    /// đọc tới tin cuối đã biết. Không cần phiên (thuần DB) — UI gọi khi mở/
    /// focus thread hoặc khi `mark_seen` thành công để số đếm sống qua restart.
    pub fn mark_thread_read(&self, thread_id: &str) {
        self.db.mark_thread_read(thread_id);
    }

    /// Đọc nhanh danh sách watermark Đã xem / Đã nhận đã lưu trong SQLite (0ms, không gọi mạng).
    pub fn get_msg_status_cached(&self, thread_id: &str) -> Value {
        let rows = self.db.list_msg_status(thread_id);
        let entries: Vec<Value> = rows
            .into_iter()
            .map(|(uid, seen_id, deliv_id, updated_ts)| {
                let (name, avatar) = self.db.lookup_user_meta(&uid);
                json!({
                    "uid": uid,
                    "name": name,
                    "avatar": avatar,
                    "seenMsgId": seen_id,
                    "deliverMsgId": deliv_id,
                    "updatedTs": updated_ts,
                })
            })
            .collect();
        json!({ "entries": entries, "source": "cache" })
    }

    /// Truy vấn server trạng thái Đã nhận / Đã xem của từng người nhận trong hội thoại:
    /// - 1-1: `POST {chat}/api/message/getStatusMsg` (opcode 12016)
    /// - Nhóm: `POST {group}/api/group/getStatusMsg` (opcode 12017)
    /// Gộp đơn điệu vào bảng `conv_msg_status` và làm giàu tên + avatar thật.
    pub async fn get_msg_status(
        &self,
        thread_id: &str,
        member_ids: &[String],
    ) -> Result<Value, String> {
        let tid = thread_id.trim();
        if tid.is_empty() {
            return Err("thiếu threadId".to_string());
        }
        let parts = self.session_parts()?;
        let mut ctx: Context = parts.ctx;
        ctx.api_type = PC_API_TYPE;
        ctx.api_version = PC_API_VERSION;
        let me_uid = ctx.uid.clone().unwrap_or_default();
        let is_group = self.is_group(tid);
        let smap = self.service_map_value();

        let (host, path, inner_param) = if is_group {
            let mut ids: Vec<String> = member_ids
                .iter()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty() && s != "0" && s != &me_uid)
                .collect();
            if ids.is_empty() {
                if let Ok(info) = self.group_info(tid).await {
                    if let Some(mems) = info.get("members").and_then(Value::as_array) {
                        for m in mems {
                            if let Some(u) = m
                                .get("uid")
                                .or_else(|| m.get("id"))
                                .and_then(Value::as_str)
                            {
                                if !u.is_empty() && u != "0" && u != me_uid && !ids.contains(&u.to_string()) {
                                    ids.push(u.to_string());
                                }
                            }
                        }
                    }
                }
            }
            let host = zalo_core::api::resolve_host(&smap, &["group"])
                .unwrap_or_else(|| "https://tt-group-wpa.chat.zalo.me".to_string());
            (
                host,
                "/api/group/getStatusMsg",
                json!({ "data": [{ "tId": tid, "ids": ids }] }).to_string(),
            )
        } else {
            let host = zalo_core::api::resolve_host(&smap, &["chat"])
                .unwrap_or_else(|| "https://tt-chat2-wpa.chat.zalo.me".to_string());
            (
                host,
                "/api/message/getStatusMsg",
                json!({ "data": [{ "tId": tid }] }).to_string(),
            )
        };

        let mut resp = zalo_core::api::pc_post(
            &ctx,
            &parts.secret,
            &host,
            path,
            &json!({ "param": inner_param }),
            Some(&parts.cookies),
        )
        .await
        .map_err(|e| e.to_string())?;

        let now = now_millis();
        let mut parsed_entries = parse_status_msg_entries(&resp, tid, &me_uid);
        // Với 1-1: nếu payload chỉ gửi `[{tId}]` trả rỗng, thử thêm dạng `[{tId, ids: [tid]}]`
        // (một số cụm server chat yêu cầu `ids` rõ ràng tương tự group).
        if !is_group && parsed_entries.is_empty() {
            if let Ok(resp2) = zalo_core::api::pc_post(
                &ctx,
                &parts.secret,
                &host,
                path,
                &json!({ "param": json!({ "data": [{ "tId": tid, "ids": [tid] }] }).to_string() }),
                Some(&parts.cookies),
            )
            .await
            {
                let entries2 = parse_status_msg_entries(&resp2, tid, &me_uid);
                if !entries2.is_empty() {
                    parsed_entries = entries2;
                    resp = resp2;
                }
            }
        }
        if std::env::var_os("ZALUX_WS_DEBUG").is_some_and(|v| v == "1") {
            let preview: String = resp.to_string().chars().take(320).collect();
            eprintln!(
                "[chat] getStatusMsg({tid}, group={is_group}) entries={parsed_entries:?} raw={preview}"
            );
        }
        let mut unknown_uids: Vec<String> = Vec::new();
        for (uid, seen_id, deliv_id) in parsed_entries {
            self.db.upsert_msg_status(tid, &uid, seen_id, deliv_id, now);
            let (name, _) = self.db.lookup_user_meta(&uid);
            if name.trim().is_empty() && !unknown_uids.contains(&uid) {
                unknown_uids.push(uid);
            }
        }
        // Làm giàu tên + avatar cho các UID chưa có trong DB local (không thêm vào bảng conversations).
        let mut fetched_avatars: std::collections::HashMap<String, String> =
            std::collections::HashMap::new();
        if !unknown_uids.is_empty() {
            let phones: Vec<String> = unknown_uids.iter().map(|u| format!("{u}_0")).collect();
            let prof_host = zalo_core::api::resolve_host(&smap, &["profile"])
                .unwrap_or_else(|| "https://tt-profile-wpa.chat.zalo.me".to_string());
            if let Ok(pr) = zalo_core::api::pc_post(
                &ctx,
                &parts.secret,
                &prof_host,
                "/api/social/friend/getprofiles/v2",
                &json!({
                    "phonebook_version": 0,
                    "friend_pversion_map": phones,
                    "avatar_size": 120,
                    "language": "vi",
                    "show_online_status": 0,
                    "imei": parts.imei,
                }),
                Some(&parts.cookies),
            )
            .await
            {
                let mut pairs: Vec<(String, String)> = Vec::new();
                for bucket in ["/data/changed_profiles", "/data/unchanged_profiles", "/changed_profiles", "/unchanged_profiles"] {
                    if let Some(obj) = pr.pointer(bucket).and_then(Value::as_object) {
                        for (k, v) in obj {
                            let uid = k.split('_').next().unwrap_or(k).to_string();
                            let name = v
                                .get("displayName")
                                .or_else(|| v.get("zaloName"))
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .trim()
                                .to_string();
                            let av = v
                                .get("avatar")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .trim()
                                .to_string();
                            if !uid.is_empty() && !name.is_empty() {
                                pairs.push((uid.clone(), name.clone()));
                            }
                            if !uid.is_empty() && !av.is_empty() {
                                fetched_avatars.insert(uid, av);
                            }
                        }
                    }
                }
                for (uid, name) in &pairs {
                    self.db.remember_user(uid, name);
                }
            }
        }

        let mut out = self.get_msg_status_cached(tid);
        if !fetched_avatars.is_empty() {
            if let Some(arr) = out.get_mut("entries").and_then(Value::as_array_mut) {
                for e in arr.iter_mut() {
                    let av_empty = e.get("avatar").and_then(Value::as_str).unwrap_or("").is_empty();
                    if av_empty {
                        if let Some(uid) = e.get("uid").and_then(Value::as_str) {
                            if let Some(av) = fetched_avatars.get(uid) {
                                e["avatar"] = json!(av);
                            }
                        }
                    }
                }
            }
        }
        out["source"] = json!("server");
        Ok(out)
    }

    /// Đọc trạng thái cài đặt tài khoản Zalo `display_seen_status` từ máy chủ
    /// (`GET https://wpa.chat.zalo.me/api/setting/me`).
    pub async fn get_account_display_seen(&self) -> Result<bool, String> {
        let parts = self.session_parts()?;
        let mut ctx: Context = parts.ctx;
        ctx.api_type = PC_API_TYPE;
        ctx.api_version = PC_API_VERSION;
        let resp = zalo_core::api::pc_get_with_cookies(
            &ctx,
            &parts.secret,
            "https://wpa.chat.zalo.me",
            "/api/setting/me",
            &json!({}),
            Some(&parts.cookies),
        )
        .await
        .map_err(|e| e.to_string())?;
        parse_display_seen_status(&resp)
            .ok_or_else(|| "Không đọc được display_seen_status từ máy chủ Zalo".to_string())
    }

    /// Bật/tắt cài đặt tài khoản Zalo `display_seen_status` trên máy chủ
    /// (`GET https://wpa.chat.zalo.me/api/setting/update`, `1` = hiện, `0` = ẩn).
    pub async fn set_account_display_seen(&self, show: bool) -> Result<(), String> {
        let parts = self.session_parts()?;
        let mut ctx: Context = parts.ctx;
        ctx.api_type = PC_API_TYPE;
        ctx.api_version = PC_API_VERSION;
        let val = if show { 1 } else { 0 };
        let resp = zalo_core::api::pc_get_with_cookies(
            &ctx,
            &parts.secret,
            "https://wpa.chat.zalo.me",
            "/api/setting/update",
            &json!({ "display_seen_status": val }),
            Some(&parts.cookies),
        )
        .await
        .map_err(|e| e.to_string())?;
        let err_code = resp.get("error_code").and_then(Value::as_i64).unwrap_or(0);
        if err_code != 0 {
            let msg = resp
                .get("error_message")
                .and_then(Value::as_str)
                .unwrap_or("Không cập nhật được cài đặt tài khoản Zalo");
            return Err(format!("Zalo error {err_code}: {msg}"));
        }
        Ok(())
    }

    /// Đồng bộ mốc tin cuối chính mình đã đọc từ các thiết bị khác
    /// (`GET {chat}/api/preloadconvers/get-last-seen`, opcode 12009).
    pub async fn get_last_seen_bulk(
        &self,
        oneone: &[String],
        group: &[String],
    ) -> Result<Value, String> {
        let parts = self.session_parts()?;
        let mut ctx: Context = parts.ctx;
        ctx.api_type = PC_API_TYPE;
        ctx.api_version = PC_API_VERSION;
        let host = zalo_core::api::resolve_host(&self.service_map_value(), &["chat"])
            .unwrap_or_else(|| "https://tt-chat2-wpa.chat.zalo.me".to_string());
        let param = json!({ "group": group, "oneone": oneone }).to_string();
        let v = zalo_core::api::pc_get_with_cookies(
            &ctx,
            &parts.secret,
            &host,
            "/api/preloadconvers/get-last-seen",
            &json!({ "param": param }),
            Some(&parts.cookies),
        )
        .await
        .map_err(|e| e.to_string())?;
        Ok(v.get("data").cloned().unwrap_or(v))
    }

    // ── Nhóm thao tác tương tác trên tin nhắn & hội thoại ────────────────────
    // Bao gồm: thả cảm xúc `/api/message|group/reaction`, thu hồi `/api/message/undo` +
    // đoán): reaction `/api/message|group/reaction`, undo `/api/message/undo` +
    // `/api/group/undomsg`, delete `/api/message/delete` + `/api/group/deletemsg`,
    // forward `/api/message|group/mforward`, reminder `board/oneone|topic/*`.
    // Các thao tác ghim tin, đánh dấu sao cục bộ và lưu Cloud được cài đặt ở nhóm hàm bên dưới.
    // Mọi phản hồi đều kiểm tra `error_code` chặt chẽ.

    /// Thả cảm xúc (A5 thật). `msg_id` = globalMsgId số, `cli_msg_id` = client id
    /// lúc gửi (tin mình vừa gửi: clientId đã dùng). `emoji` map sang
    /// (rIcon, rType) kiểu Zalo (source=6).
    pub async fn send_reaction(
        &self,
        thread_id: &str,
        msg_id: &str,
        cli_msg_id: &str,
        emoji: &str,
    ) -> Result<Value, String> {
        if thread_id.is_empty() {
            return Err("thiếu tham số threadId".to_string());
        }
        if msg_id.is_empty() {
            return Err("thiếu tham số msgId".to_string());
        }
        if cli_msg_id.is_empty() {
            return Err("thiếu tham số cliMsgId (client id lúc gửi tin)".to_string());
        }
        let (r_icon, r_type) = reaction_code(emoji);
        let parts = self.session_parts()?;
        let mut ctx: Context = parts.ctx;
        ctx.api_type = PC_API_TYPE;
        ctx.api_version = PC_API_VERSION;
        let imei = ctx.imei.clone().unwrap_or_default();
        let inner_msg = json!({
            "rMsg": [{ "gMsgID": num_or_str(msg_id), "cMsgID": num_or_str(cli_msg_id), "msgType": 1 }],
            "rIcon": r_icon, "rType": r_type, "source": 6,
        });
        let react_list = vec![json!({
            "message": inner_msg.to_string(),
            "clientId": now_millis(),
        })];
        let (host, path, payload) = if self.is_group(thread_id) {
            let host =
                zalo_core::api::resolve_host(&self.service_map_value(), &["reaction"])
                    .unwrap_or_else(|| "https://reaction.chat.zalo.me".to_string());
            (
                host,
                "/api/group/reaction",
                json!({"react_list": react_list, "grid": thread_id, "imei": imei}),
            )
        } else {
            let host =
                zalo_core::api::resolve_host(&self.service_map_value(), &["reaction"])
                    .unwrap_or_else(|| "https://reaction.chat.zalo.me".to_string());
            (
                host,
                "/api/message/reaction",
                json!({"react_list": react_list, "toid": thread_id}),
            )
        };
        zalo_core::api::pc_post(&ctx, &parts.secret, &host, &path, &payload, Some(&parts.cookies))
            .await
            .map_err(|e| e.to_string())
    }

    /// Thu hồi tin đã gửi (1-1: `/api/message/undo`; nhóm: `/api/group/undomsg`).
    /// Kênh OA trả mã `211` theo đặc tả máy chủ.
    pub async fn recall_message(
        &self,
        thread_id: &str,
        msg_id: &str,
        cli_msg_id: &str,
    ) -> Result<Value, String> {
        if thread_id.is_empty() {
            return Err("thiếu tham số threadId".to_string());
        }
        if msg_id.is_empty() {
            return Err("thiếu tham số msgId".to_string());
        }
        if cli_msg_id.is_empty() {
            return Err("thiếu tham số cliMsgId".to_string());
        }
        let parts = self.session_parts()?;
        let mut ctx: Context = parts.ctx;
        ctx.api_type = PC_API_TYPE;
        ctx.api_version = PC_API_VERSION;
        let imei = ctx.imei.clone().unwrap_or_default();
        let mut payload = json!({
            "msgId": msg_id, "clientId": now_millis(), "cliMsgIdUndo": cli_msg_id,
        });
        let smap = self.service_map_value();
        let (host, path) = if self.is_group(thread_id) {
            payload["grid"] = json!(thread_id);
            payload["visibility"] = json!(0);
            payload["imei"] = json!(imei);
            let host = zalo_core::api::resolve_host(&smap, &["group"])
                .unwrap_or_else(|| "https://tt-group-wpa.chat.zalo.me".to_string());
            (host, "/api/group/undomsg")
        } else {
            payload["toid"] = json!(thread_id);
            let host = zalo_core::api::resolve_host(&smap, &["chat", "chat4"])
                .unwrap_or_else(|| "https://tt-chat4-wpa.chat.zalo.me".to_string());
            (host, "/api/message/undo")
        };
        zalo_core::api::pc_post(&ctx, &parts.secret, &host, path, &payload, Some(&parts.cookies))
            .await
            .map_err(|e| e.to_string())
    }

    /// Xoá tin nhắn phía tôi (1-1 luôn dùng `onlyMe=1`; nhóm theo `for_me`).
    /// `uid_from` rỗng thì lấy uid của phiên hiện tại.
    pub async fn delete_message(
        &self,
        thread_id: &str,
        msg_id: &str,
        cli_msg_id: &str,
        uid_from: &str,
        for_me: bool,
    ) -> Result<Value, String> {
        let eff_tid = normalize_group_id(thread_id);
        if eff_tid.is_empty() {
            return Err("thiếu tham số threadId".to_string());
        }
        if msg_id.is_empty() {
            return Err("thiếu tham số msgId".to_string());
        }
        if cli_msg_id.is_empty() {
            return Err("thiếu tham số cliMsgId".to_string());
        }
        let parts = self.session_parts()?;
        let mut ctx: Context = parts.ctx;
        ctx.api_type = PC_API_TYPE;
        ctx.api_version = PC_API_VERSION;
        let imei = ctx.imei.clone().unwrap_or_default();
        let owner = if uid_from.is_empty() {
            ctx.uid.clone().unwrap_or_default()
        } else {
            uid_from.to_string()
        };
        let is_grp = self.is_group(thread_id) || self.is_group(&eff_tid);
        let only_me = if is_grp { for_me } else { true };
        let mut payload = json!({
            "cliMsgId": now_millis(),
            "msgs": [{ "cliMsgId": num_or_str(cli_msg_id), "globalMsgId": num_or_str(msg_id),
                        "ownerId": owner, "destId": eff_tid }],
            "onlyMe": if only_me { 1 } else { 0 },
        });
        let smap = self.service_map_value();
        let (host, path) = if is_grp {
            payload["grid"] = json!(eff_tid);
            let host = zalo_core::api::resolve_host(&smap, &["group"])
                .unwrap_or_else(|| "https://tt-group-wpa.chat.zalo.me".to_string());
            (host, "/api/group/deletemsg")
        } else {
            payload["toid"] = json!(eff_tid);
            payload["imei"] = json!(imei);
            let host = zalo_core::api::resolve_host(&smap, &["chat", "chat4"])
                .unwrap_or_else(|| "https://tt-chat4-wpa.chat.zalo.me".to_string());
            (host, "/api/message/delete")
        };
        // Đánh dấu `trashed = 1` TRƯỚC khi gửi request để nếu echo `chat.delete` từ WS về
        // trước/song song phản hồi HTTP, bản ghi trong Thùng rác vẫn được bảo toàn không bị xoá cứng.
        let pre_trashed = self
            .db
            .set_message_trashed(&eff_tid, msg_id, cli_msg_id, 0, true)
            .unwrap_or(0);
        let res = match zalo_core::api::pc_post(
            &ctx,
            &parts.secret,
            &host,
            path,
            &payload,
            Some(&parts.cookies),
        )
        .await
        .map_err(|e| e.to_string())
        .and_then(|v| {
            check_zalo_ec(&v, "Xoá tin nhắn")?;
            Ok(v)
        }) {
            Ok(v) => v,
            Err(e) => {
                if pre_trashed > 0 {
                    let _ = self
                        .db
                        .set_message_trashed(&eff_tid, msg_id, cli_msg_id, 0, false);
                }
                return Err(e);
            }
        };
        Ok(res)
    }

    /// Tìm kiếm tin nhắn cục bộ trong SQLite (1 hội thoại hoặc toàn bộ DB).
    pub fn search_messages(
        &self,
        thread_id: Option<&str>,
        query: &str,
        limit: usize,
    ) -> Result<Vec<Value>, String> {
        self.db.search_messages(thread_id, query, limit)
    }

    pub fn filter_messages_global(
        &self,
        mode: &str,
        own_uid: &str,
        own_name: &str,
        limit: usize,
    ) -> Result<Vec<Value>, String> {
        self.db
            .filter_messages_global(mode, own_uid, own_name, limit)
    }

    /// Gửi danh thiếp (`msgType = 6`, `msgInfo = {contactUid, qrCodeUrl}`) của một người bạn vào hội thoại.
    /// Lấy `qrCodeUrl` qua `POST /api/friend/mget-qr`, rồi gửi bằng `/api/message/forward`
    /// (1-1) hoặc `/api/group/forward` (nhóm). Chỉ đính kèm `phone` khi người dùng chủ động bật tuỳ
    /// chọn gửi kèm SĐT (và SĐT đó là thông tin Zalo đã hiển thị cho người gửi).
    pub async fn send_contact_card(
        &self,
        thread_id: &str,
        contact_uid: &str,
        phone: Option<&str>,
    ) -> Result<Value, String> {
        let thread_id = thread_id.trim();
        let contact_uid = contact_uid.trim();
        if thread_id.is_empty() || contact_uid.is_empty() {
            return Err("thiếu hội thoại nhận hoặc người cần gửi danh thiếp".to_string());
        }
        let parts = self.session_parts()?;
        let mut ctx: Context = parts.ctx;
        ctx.api_type = PC_API_TYPE;
        ctx.api_version = PC_API_VERSION;
        let imei = ctx.imei.clone().unwrap_or_default();

        let friend_host = zalo_core::api::resolve_host(&self.service_map_value(), &["friend"])
            .unwrap_or_else(|| "https://tt-friend-wpa.chat.zalo.me".to_string());
        let qr_resp = zalo_core::api::pc_post(
            &ctx,
            &parts.secret,
            &friend_host,
            "/api/friend/mget-qr",
            &json!({ "fids": [contact_uid] }),
            Some(&parts.cookies),
        )
        .await
        .map_err(|e| e.to_string())?;
        check_zalo_ec(&qr_resp, "Lấy mã QR danh thiếp")?;
        let qr_url = extract_card_qr_url(&qr_resp, contact_uid)
            .ok_or_else(|| "Không lấy được mã QR của người này".to_string())?;

        let host = zalo_core::api::resolve_host(&self.service_map_value(), &["file"])
            .unwrap_or_else(|| "https://tt-files-wpa.chat.zalo.me".to_string());
        let msg_info = build_contact_card_msg_info(contact_uid, &qr_url, phone);
        let client_id = now_millis();
        let (path, payload) = if self.is_group(thread_id) {
            (
                "/api/group/forward",
                json!({
                    "grid": thread_id,
                    "clientId": client_id,
                    "ttl": 0,
                    "visibility": 0,
                    "msgType": 6,
                    "msgInfo": msg_info,
                }),
            )
        } else {
            (
                "/api/message/forward",
                json!({
                    "toId": thread_id,
                    "imei": imei,
                    "clientId": client_id,
                    "ttl": 0,
                    "msgType": 6,
                    "msgInfo": msg_info,
                }),
            )
        };
        let resp = zalo_core::api::pc_post(
            &ctx,
            &parts.secret,
            &host,
            path,
            &payload,
            Some(&parts.cookies),
        )
        .await
        .map_err(|e| e.to_string())?;
        check_zalo_ec(&resp, "Gửi danh thiếp")?;
        Ok(resp)
    }

    /// Chuyển tiếp tin nhắn & Lưu vào Cloud của tôi:
    /// - Text / Sticker / Link đa đích: `POST /api/message/mforward` (12440) / `/api/group/mforward` (12442)
    /// - Ảnh / Video / Tệp / GIF / Voice (hoặc chuyển tiếp đơn): `POST /api/message/forward` (11199) /
    ///   `/api/group/forward` (11818) với `MSGTYPE_FORWARD_*` đúng chuẩn (`1=FILE, 2=PHOTO, 3=VOICE, 4=GIF, 5=VIDEO, 8=TEXT, 9=STICKER, 10=LINK`).
    /// Luôn kiểm tra `error_code != 0` thay vì trả thành công giả!
    pub async fn forward_message(
        &self,
        thread_id: &str,
        message: &Value,
        targets: &[String],
        msg_type: &str,
        reference: Option<&Value>,
    ) -> Result<Value, String> {
        if thread_id.is_empty() {
            return Err("thiếu tham số threadId".to_string());
        }
        if targets.is_empty() {
            return Err("thiếu tham số targets (chọn hội thoại nhận)".to_string());
        }
        let parts = self.session_parts()?;
        let mut ctx: Context = parts.ctx;
        ctx.api_type = PC_API_TYPE;
        ctx.api_version = PC_API_VERSION;
        let imei = ctx.imei.clone().unwrap_or_default();
        let host = zalo_core::api::resolve_host(&self.service_map_value(), &["file"])
            .unwrap_or_else(|| "https://tt-files-wpa.chat.zalo.me".to_string());

        let (fw_kind, single_type, msg_info_obj) = build_forward_payload(msg_type, message);
        let mut msg_info = msg_info_obj;
        if let Some(r) = reference {
            msg_info["reference"] = json!({ "type": 3, "data": r.to_string() });
        }

        let mut group_targets = Vec::new();
        let mut user_targets = Vec::new();
        for t in targets {
            let clean = t.trim();
            if clean.is_empty() {
                continue;
            }
            if self.is_group(clean) {
                group_targets.push(clean.to_string());
            } else {
                user_targets.push(clean.to_string());
            }
        }

        let use_single_forward = matches!(single_type, 1 | 2 | 3 | 4 | 5);
        let mut last_resp = json!({"ok": true});

        if use_single_forward {
            for t in &user_targets {
                let cid = now_millis();
                let payload = json!({
                    "toId": t,
                    "imei": imei,
                    "clientId": cid,
                    "ttl": 0,
                    "msgType": single_type,
                    "msgInfo": msg_info.to_string(),
                });
                let resp = zalo_core::api::pc_post(
                    &ctx,
                    &parts.secret,
                    &host,
                    "/api/message/forward",
                    &payload,
                    Some(&parts.cookies),
                )
                .await
                .map_err(|e| e.to_string())?;
                check_zalo_ec(&resp, "Chuyển tiếp tin")?;
                last_resp = resp;
            }
            for g in &group_targets {
                let cid = now_millis();
                let payload = json!({
                    "grid": g,
                    "clientId": cid,
                    "ttl": 0,
                    "visibility": 0,
                    "msgType": single_type,
                    "msgInfo": msg_info.to_string(),
                });
                let resp = zalo_core::api::pc_post(
                    &ctx,
                    &parts.secret,
                    &host,
                    "/api/group/forward",
                    &payload,
                    Some(&parts.cookies),
                )
                .await
                .map_err(|e| e.to_string())?;
                check_zalo_ec(&resp, "Chuyển tiếp tin nhóm")?;
                last_resp = resp;
            }
            return Ok(last_resp);
        }

        let client_id = now_millis().to_string();
        let decor_log = match reference {
            Some(r) => {
                let ts = r.get("ts");
                let id = r.get("id").or_else(|| r.get("msgId"));
                json!({ "fw": {
                    "pmsg": { "st": 1, "ts": ts, "id": id },
                    "rmsg": { "st": 1, "ts": ts, "id": id },
                    "fwLvl": r.get("fwLvl"),
                }})
            }
            None => Value::Null,
        };
        if !user_targets.is_empty() {
            let payload = json!({
                "toIds": user_targets.iter().map(|t| json!({"clientId": client_id, "toUid": t, "ttl": 0})).collect::<Vec<_>>(),
                "imei": imei,
                "ttl": 0,
                "msgType": fw_kind,
                "totalIds": user_targets.len(),
                "msgInfo": msg_info.to_string(),
                "decorLog": decor_log.to_string(),
            });
            last_resp = zalo_core::api::pc_post(
                &ctx,
                &parts.secret,
                &host,
                "/api/message/mforward",
                &payload,
                Some(&parts.cookies),
            )
            .await
            .map_err(|e| e.to_string())?;
            check_zalo_ec(&last_resp, "Chuyển tiếp tin")?;
        }
        if !group_targets.is_empty() {
            let payload = json!({
                "grids": group_targets.iter().map(|t| json!({"clientId": client_id, "grid": t, "ttl": 0})).collect::<Vec<_>>(),
                "ttl": 0,
                "msgType": fw_kind,
                "totalIds": group_targets.len(),
                "msgInfo": msg_info.to_string(),
                "decorLog": decor_log.to_string(),
            });
            last_resp = zalo_core::api::pc_post(
                &ctx,
                &parts.secret,
                &host,
                "/api/group/mforward",
                &payload,
                Some(&parts.cookies),
            )
            .await
            .map_err(|e| e.to_string())?;
            check_zalo_ec(&last_resp, "Chuyển tiếp tin nhóm")?;
        }
        Ok(last_resp)
    }

    /// Chuyển tiếp 1 tin nhắn gốc từ SQLite theo `msg_id`/`cli_msg_id` tới danh sách hội thoại đích.
    pub async fn forward_message_by_id(
        &self,
        thread_id: &str,
        msg_id: &str,
        cli_msg_id: &str,
        targets: &[String],
    ) -> Result<Value, String> {
        let clean_targets: Vec<String> = targets
            .iter()
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty())
            .collect();
        if clean_targets.is_empty() {
            return Err("chưa chọn hội thoại đích để chuyển tiếp".to_string());
        }
        let Some((msg_type, text, content)) =
            self.db.find_message_raw_by_id(thread_id, msg_id, cli_msg_id)
        else {
            return Err("không tìm thấy tin nhắn gốc trong DB".to_string());
        };
        let payload = if content.trim_start().starts_with('{') {
            serde_json::from_str::<Value>(&content).unwrap_or_else(|_| json!({ "text": text }))
        } else {
            json!({ "text": text })
        };
        let eff_type = if msg_type.trim().is_empty() {
            "webchat"
        } else {
            msg_type.as_str()
        };
        self.forward_message(thread_id, &payload, &clean_targets, eff_type, None)
            .await
    }

    /// Chuyển tiếp trực tiếp 1 tin nhắn gốc từ SQLite sang Cloud (`My Documents`) theo `msg_id`/`cli_msg_id`
    /// bằng đúng API `/api/message/forward` (giữ nguyên preview ảnh/video/file như chuột phải ở chat).
    pub async fn forward_message_by_id_to_cloud(
        &self,
        thread_id: &str,
        msg_id: &str,
        cli_msg_id: &str,
        cloud_id: &str,
    ) -> Result<Value, String> {
        let target = cloud_id.trim();
        if target.is_empty() {
            return Err("chưa xác định được ID Cloud / My Documents".to_string());
        }
        self.forward_message_by_id(thread_id, msg_id, cli_msg_id, &[target.to_string()])
            .await
    }

    /// Lưu trực tiếp 1 URL ảnh / video / tệp vào Cloud (`My Documents`) bằng cách tải về tệp tạm
    /// rồi gửi lên `cloud_id` qua `send_file` — chuẩn hoá ảnh `.jxl`/không đuôi sang `.jpg`/`.png`
    /// để gửi bằng `photo_original/send` (có preview đầy đủ thay vì rơi thành tệp đính kèm).
    pub async fn save_media_url_to_cloud(
        &self,
        cloud_id: &str,
        url: &str,
        filename: &str,
    ) -> Result<Value, String> {
        let target = cloud_id.trim();
        if target.is_empty() {
            return Err("chưa xác định được ID Cloud / My Documents".to_string());
        }
        let clean_name: String = filename
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
            .collect();
        let fname = if clean_name.is_empty() {
            format!("zalux-cloud-{}.jpg", now_millis())
        } else {
            // Giữ tên gốc — "My Documents" hiển thị đúng tên file người dùng gửi.
            clean_name
        };
        let tmp_dir = crate::media::create_private_temp_dir("zalux-cloud-upload")?;
        let saved = match self.save_original_to_dir(url, &fname, &tmp_dir).await {
            Ok(p) => p,
            Err(e) => {
                let _ = std::fs::remove_dir_all(&tmp_dir);
                return Err(e);
            }
        };
        let upload_path = crate::media::normalize_image_for_upload(&saved, &tmp_dir);
        let res = self.send_file(target, &upload_path.to_string_lossy()).await;
        if upload_path != saved {
            let _ = std::fs::remove_file(&upload_path);
        }
        let _ = std::fs::remove_file(&saved);
        let _ = std::fs::remove_dir_all(&tmp_dir);
        res
    }

    /// Ghim tin nhắn (A5 thật). Web/PC dùng họ board:
    /// - nhóm: `POST {groupboard}/api/board/topic/createv2`;
    /// - 1-1 (đã verify live trên web): `GET {friendboard}/api/friendboard/create`
    ///   (gỡ ghim: `multi_unpin`) với cấu trúc tham số bảng tin tương ứng.
    /// `topic_type`/`msg_type`/`src` truyền vào để probe không cần rebuild.
    #[allow(clippy::too_many_arguments)]
    pub async fn pin_message(
        &self,
        thread_id: &str,
        msg_id: &str,
        cli_msg_id: &str,
        sender_uid: &str,
        sender_name: &str,
        title: &str,
        msg_type: &str,
        emoji: &str,
        topic_type: i64,
        src: i64,
    ) -> Result<Value, String> {
        if thread_id.is_empty() {
            return Err("thiếu tham số threadId".to_string());
        }
        if msg_id.is_empty() {
            return Err("thiếu tham số msgId".to_string());
        }
        if cli_msg_id.is_empty() {
            return Err("thiếu tham số cliMsgId".to_string());
        }
        if title.is_empty() {
            return Err("thiếu tham số title (nội dung tin)".to_string());
        }
        let parts = self.session_parts()?;
        let mut ctx: Context = parts.ctx;
        ctx.api_type = PC_API_TYPE;
        ctx.api_version = PC_API_VERSION;
        let imei = ctx.imei.clone().unwrap_or_default();
        let own_uid = ctx.uid.clone().unwrap_or_default();
        // Web lưu senderUid thật (uid mình nếu fromUid "0"), không dùng "0".
        let sender = if sender_uid.is_empty() || sender_uid == "0" {
            own_uid
        } else {
            sender_uid.to_string()
        };
        let emo = if emoji.is_empty() { "📌" } else { emoji };
        // `topic.params` là CHUỖI JSON, `msg_type` số (text = 1) — cả 1-1 và nhóm.
        let params = serde_json::to_string(&json!({
            "client_msg_id": cli_msg_id,
            "global_msg_id": num_or_str(msg_id),
            "senderUid": sender,
            "senderName": sender_name,
            "title": title,
            "msg_type": msg_type_num(msg_type),
        }))
        .unwrap_or_default();
        if self.is_group(thread_id) {
            // Nhóm: `createGroupTopicv2` — POST form, cùng shape web
            // (`needPin` bị xoá ở v2, giữ `pinAct`).
            let payload = json!({
                "grid": thread_id,
                "type": topic_type,
                "color": FRIENDBOARD_TOPIC_COLOR,
                "emoji": emo,
                "startTime": -1,
                "duration": -1,
                "params": params,
                "repeat": 0,
                "src": src,
                "imei": imei,
                "pinAct": 1,
            });
            let host = zalo_core::api::resolve_host(&self.service_map_value(), &["group_board"])
                .unwrap_or_else(|| "https://groupboard-wpa.chat.zalo.me".to_string());
            return zalo_core::api::pc_post(
                &ctx,
                &parts.secret,
                &host,
                "/api/board/topic/createv2",
                &payload,
                Some(&parts.cookies),
            )
            .await
            .map_err(|e| e.to_string());
        }
        // 1-1: `friendboard/create` GET — verify live 31/10/2026 (topic 1089356897).
        let host = "https://friendboard-wpa.chat.zalo.me";
        let payload = json!({
            "conversationId": thread_id,
            "topic": {
                "color": FRIENDBOARD_TOPIC_COLOR,
                "duration": -1,
                "emoji": emo,
                "params": params,
                "repeat": 0,
                "startTime": -1,
                "type": topic_type,
                "src": src,
                "pinAct": 1,
            },
            "version": self.friendboard_version(thread_id).await.unwrap_or(0),
            "lang": "vi",
        });
        zalo_core::api::pc_get_with_cookies(
            &ctx,
            &parts.secret,
            host,
            "/api/friendboard/create",
            &payload,
            Some(&parts.cookies),
        )
        .await
        .map_err(|e| e.to_string())
    }

    /// Gỡ ghim tin nhắn:
    /// - Nhóm: `GET {groupboard}/api/board/unpinv2`
    /// - 1-1:  `GET {friendboard}/api/friendboard/multi_unpin`
    pub async fn unpin_message(
        &self,
        thread_id: &str,
        topic_id: &str,
        topic_type: i64,
    ) -> Result<Value, String> {
        let parts = self.session_parts()?;
        let mut ctx: Context = parts.ctx;
        ctx.api_type = PC_API_TYPE;
        ctx.api_version = PC_API_VERSION;
        let ttype = if topic_type > 0 { topic_type } else { 2 };
        if self.is_group(thread_id) {
            let host = zalo_core::api::resolve_host(&self.service_map_value(), &["group_board"])
                .unwrap_or_else(|| "https://groupboard-wpa.chat.zalo.me".to_string());
            return zalo_core::api::pc_get_with_cookies(
                &ctx,
                &parts.secret,
                &host,
                "/api/board/unpinv2",
                &json!({
                    "grid": thread_id,
                    "topic": { "topicId": topic_id, "topicType": ttype },
                    "boardVersion": 0,
                    "imei": parts.imei,
                }),
                Some(&parts.cookies),
            )
            .await
            .map_err(|e| e.to_string());
        }
        let version = self.friendboard_version(thread_id).await.unwrap_or(0);
        zalo_core::api::pc_get_with_cookies(
            &ctx,
            &parts.secret,
            "https://friendboard-wpa.chat.zalo.me",
            "/api/friendboard/multi_unpin",
            &json!({
                "conversationId": thread_id,
                "topics": [{ "topicId": topic_id, "topicType": ttype }],
                "version": version,
                "lang": "vi",
            }),
            Some(&parts.cookies),
        )
        .await
        .map_err(|e| e.to_string())
    }

    /// Danh sách công việc (Giao việc / To-Do cá nhân): `GET /api/board/personal/list` (12416).
    /// Tự động bỏ qua `board-wpa` sau khi nhận `-69` (tài khoản đã chuyển sang `task.chat.zalo.me`)
    /// và gộp danh sách việc cục bộ + nhắc hẹn thật trong lịch sử chat.
    pub async fn todo_list(&self) -> Result<Value, String> {
        let mut local = self.db.todo_list_local();
        let local_ids: std::collections::HashSet<String> = local
            .iter()
            .filter_map(|x| x.get("id").and_then(Value::as_str).map(str::to_string))
            .collect();
        for rem in self.db.todo_list_from_chat_reminders() {
            let rid = rem.get("id").and_then(Value::as_str).unwrap_or("");
            if !rid.is_empty() && !local_ids.contains(rid) {
                local.push(rem);
            }
        }
        if self.board_migrated.load(std::sync::atomic::Ordering::Relaxed) {
            return Ok(json!({ "items": local, "migrated_to_web": true }));
        }
        let parts = self.session_parts()?;
        let mut ctx: Context = parts.ctx;
        ctx.api_type = PC_API_TYPE;
        ctx.api_version = PC_API_VERSION;
        let host = zalo_core::api::resolve_host(
            &self.service_map_value(),
            &["boards", "board", "group_board"],
        )
        .unwrap_or_else(|| "https://board-wpa.chat.zalo.me".to_string());
        let v = zalo_core::api::pc_get_with_cookies(
            &ctx,
            &parts.secret,
            &host,
            "/api/board/personal/list",
            &json!({
                "scrollId": "",
                "offset": 0,
                "limit": 50,
                "queries": "{\"role\":\"all\"}",
                "type": 1,
            }),
            Some(&parts.cookies),
        )
        .await;
        match v {
            Ok(resp) if resp.get("error_code").and_then(Value::as_i64).unwrap_or(0) == 0 => {
                let mut items = resp
                    .pointer("/data/items")
                    .or_else(|| resp.get("items"))
                    .or_else(|| resp.get("data"))
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                items.extend(local);
                Ok(json!({ "items": items }))
            }
            _ => {
                self.board_migrated
                    .store(true, std::sync::atomic::Ordering::Relaxed);
                Ok(json!({ "items": local, "migrated_to_web": true }))
            }
        }
    }

    /// Tạo công việc mới (`POST /api/board/personal/todo/create`, 12413),
    /// tự động lưu SQLite cục bộ khi `board-wpa` trả `-69`.
    pub async fn todo_create(
        &self,
        content: &str,
        assignees: &[String],
        due_ms: i64,
        thread_id: Option<&str>,
    ) -> Result<Value, String> {
        let trimmed = content.trim();
        if trimmed.is_empty() {
            return Err("vui lòng nhập nội dung công việc".to_string());
        }
        let tid_str = thread_id.unwrap_or("").trim();
        let parts = self.session_parts()?;
        let mut ctx: Context = parts.ctx;
        ctx.api_type = PC_API_TYPE;
        ctx.api_version = PC_API_VERSION;
        let host = zalo_core::api::resolve_host(
            &self.service_map_value(),
            &["boards", "board", "group_board"],
        )
        .unwrap_or_else(|| "https://board-wpa.chat.zalo.me".to_string());
        let own_uid = ctx.uid.clone().unwrap_or_default();
        let effective_assignees: Vec<String> = if assignees.is_empty() && !own_uid.is_empty() {
            vec![own_uid]
        } else {
            assignees.to_vec()
        };
        let extra = if !tid_str.is_empty() {
            json!({
                "toUid": tid_str,
                "isGroup": self.is_group(tid_str),
            })
            .to_string()
        } else {
            "{}".to_string()
        };
        let payload = json!({
            "content": trimmed,
            "description": "",
            "assignees": serde_json::to_string(&effective_assignees).unwrap_or_else(|_| "[]".into()),
            "watchers": "",
            "dueDate": if due_ms > 0 { due_ms } else { -1 },
            "dateDefaultType": 0,
            "status": 0,
            "src": -1,
            "extra": extra,
            "schedule": Value::Null,
            "imei": parts.imei,
        });
        match zalo_core::api::pc_post(
            &ctx,
            &parts.secret,
            &host,
            "/api/board/personal/todo/create",
            &payload,
            Some(&parts.cookies),
        )
        .await
        {
            Ok(resp) if resp.get("error_code").and_then(Value::as_i64).unwrap_or(0) == 0 => Ok(resp),
            _ => self.db.todo_insert_local(trimmed, due_ms, tid_str),
        }
    }

    /// Đổi trạng thái công việc (`GET /api/board/personal/todo/status`: 0 = đang làm, 2 = hoàn thành).
    pub async fn todo_update_status(&self, id: &str, done: bool) -> Result<Value, String> {
        if id.starts_with("local-") {
            self.db.todo_toggle_local(id, done)?;
            return Ok(json!({ "ok": true, "local": true }));
        }
        let parts = self.session_parts()?;
        let mut ctx: Context = parts.ctx;
        ctx.api_type = PC_API_TYPE;
        ctx.api_version = PC_API_VERSION;
        let host = zalo_core::api::resolve_host(
            &self.service_map_value(),
            &["boards", "board", "group_board"],
        )
        .unwrap_or_else(|| "https://board-wpa.chat.zalo.me".to_string());
        let resp = zalo_core::api::pc_get_with_cookies(
            &ctx,
            &parts.secret,
            &host,
            "/api/board/personal/todo/status",
            &json!({
                "id": id,
                "status": if done { 2 } else { 0 },
                "imei": parts.imei,
            }),
            Some(&parts.cookies),
        )
        .await
        .map_err(|e| e.to_string())?;
        check_zalo_ec(&resp, "Cập nhật công việc")?;
        Ok(resp)
    }

    /// Xoá công việc cá nhân (`GET /api/board/personal/delete` với `{id}`, không đính kèm `imei`).
    pub async fn todo_delete(&self, id: &str) -> Result<Value, String> {
        if id.starts_with("local-") {
            self.db.todo_delete_local(id)?;
            return Ok(json!({ "ok": true, "local": true }));
        }
        let parts = self.session_parts()?;
        let mut ctx: Context = parts.ctx;
        ctx.api_type = PC_API_TYPE;
        ctx.api_version = PC_API_VERSION;
        let host = zalo_core::api::resolve_host(
            &self.service_map_value(),
            &["boards", "board", "group_board"],
        )
        .unwrap_or_else(|| "https://board-wpa.chat.zalo.me".to_string());
        let resp = zalo_core::api::pc_get_with_cookies(
            &ctx,
            &parts.secret,
            &host,
            "/api/board/personal/delete",
            &json!({ "id": id }),
            Some(&parts.cookies),
        )
        .await
        .map_err(|e| e.to_string())?;
        check_zalo_ec(&resp, "Xoá công việc")?;
        Ok(resp)
    }

    // -----------------------------------------------------------------------
    // Bình chọn nhóm (Group Poll — opcode 12080..12089)
    // -----------------------------------------------------------------------

    /// Tạo bình chọn mới trong nhóm (`POST {group_poll}/api/poll/create`, 12080).
    #[allow(clippy::too_many_arguments)]
    pub async fn poll_create(
        &self,
        group_id: &str,
        question: &str,
        options: &[String],
        allow_multi: bool,
        allow_add: bool,
        hide_preview: bool,
        is_anonymous: bool,
        expired_time: i64,
    ) -> Result<Value, String> {
        let gid = normalize_group_id(group_id);
        let q = question.trim();
        let opts: Vec<String> = options
            .iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        if gid.is_empty() || q.is_empty() || opts.len() < 2 {
            return Err("Bình chọn cần câu hỏi và ít nhất 2 phương án".to_string());
        }
        let parts = self.session_parts()?;
        let mut ctx: Context = parts.ctx;
        ctx.api_type = PC_API_TYPE;
        ctx.api_version = PC_API_VERSION;
        let host = zalo_core::api::resolve_host(&self.service_map_value(), &["group_poll", "group"])
            .unwrap_or_else(|| "https://tt-group-wpa.chat.zalo.me".to_string());
        let payload = json!({
            "group_id": gid,
            "question": q,
            "options": opts,
            "allow_multi_choices": allow_multi,
            "allow_add_new_option": allow_add,
            "hide_vote_preview": hide_preview,
            "is_anonymous": is_anonymous,
            "poll_type": 0,
            "expired_time": expired_time.max(0),
            "pinAct": 0,
            "src": 1,
            "imei": parts.imei,
        });
        let resp = zalo_core::api::pc_post(
            &ctx,
            &parts.secret,
            &host,
            "/api/poll/create",
            &payload,
            Some(&parts.cookies),
        )
        .await
        .map_err(|e| e.to_string())?;
        check_zalo_ec(&resp, "Tạo bình chọn")?;
        Ok(resp.get("data").cloned().unwrap_or(resp))
    }

    /// Lấy chi tiết bình chọn (`GET {group_poll}/api/poll/detail`, 12081).
    pub async fn poll_detail(&self, poll_id: i64) -> Result<Value, String> {
        let parts = self.session_parts()?;
        let mut ctx: Context = parts.ctx;
        ctx.api_type = PC_API_TYPE;
        ctx.api_version = PC_API_VERSION;
        let host = zalo_core::api::resolve_host(&self.service_map_value(), &["group_poll", "group"])
            .unwrap_or_else(|| "https://tt-group-wpa.chat.zalo.me".to_string());
        let resp = zalo_core::api::pc_get_with_cookies(
            &ctx,
            &parts.secret,
            &host,
            "/api/poll/detail",
            &json!({ "poll_id": poll_id, "imei": parts.imei }),
            Some(&parts.cookies),
        )
        .await
        .map_err(|e| e.to_string())?;
        check_zalo_ec(&resp, "Chi tiết bình chọn")?;
        Ok(resp.get("data").cloned().unwrap_or(resp))
    }

    /// Bình chọn phương án (`GET {group_poll}/api/poll/vote`, 12084).
    pub async fn poll_vote(&self, poll_id: i64, option_ids: &[i64]) -> Result<Value, String> {
        let parts = self.session_parts()?;
        let mut ctx: Context = parts.ctx;
        ctx.api_type = PC_API_TYPE;
        ctx.api_version = PC_API_VERSION;
        let host = zalo_core::api::resolve_host(&self.service_map_value(), &["group_poll", "group"])
            .unwrap_or_else(|| "https://tt-group-wpa.chat.zalo.me".to_string());
        let resp = zalo_core::api::pc_get_with_cookies(
            &ctx,
            &parts.secret,
            &host,
            "/api/poll/vote",
            &json!({ "poll_id": poll_id, "option_ids": option_ids, "imei": parts.imei }),
            Some(&parts.cookies),
        )
        .await
        .map_err(|e| e.to_string())?;
        check_zalo_ec(&resp, "Bình chọn")?;
        Ok(resp.get("data").cloned().unwrap_or(resp))
    }

    /// Thêm phương án mới vào bình chọn (`GET {group_poll}/api/poll/option/add`, 12083).
    pub async fn poll_add_option(
        &self,
        poll_id: i64,
        new_options: &[String],
        voted_option_ids: &[i64],
    ) -> Result<Value, String> {
        let parts = self.session_parts()?;
        let mut ctx: Context = parts.ctx;
        ctx.api_type = PC_API_TYPE;
        ctx.api_version = PC_API_VERSION;
        let host = zalo_core::api::resolve_host(&self.service_map_value(), &["group_poll", "group"])
            .unwrap_or_else(|| "https://tt-group-wpa.chat.zalo.me".to_string());
        let resp = zalo_core::api::pc_get_with_cookies(
            &ctx,
            &parts.secret,
            &host,
            "/api/poll/option/add",
            &{
                // Zalo yêu cầu `new_options` là CHUỖI JSON của array object
                // `{ content, voted }` (không phải array string).
                let opts: Vec<Value> = new_options
                    .iter()
                    .map(|content| json!({ "content": content, "voted": false }))
                    .collect();
                json!({
                    "poll_id": poll_id,
                    "new_options": Value::Array(opts).to_string(),
                    "voted_option_ids": voted_option_ids,
                })
            },
            Some(&parts.cookies),
        )
        .await
        .map_err(|e| e.to_string())?;
        check_zalo_ec(&resp, "Thêm phương án bình chọn")?;
        Ok(resp.get("data").cloned().unwrap_or(resp))
    }

    /// Khoá bình chọn (`POST {group_poll}/api/poll/end`, 12089).
    pub async fn poll_lock(&self, poll_id: i64) -> Result<Value, String> {
        let parts = self.session_parts()?;
        let mut ctx: Context = parts.ctx;
        ctx.api_type = PC_API_TYPE;
        ctx.api_version = PC_API_VERSION;
        let host = zalo_core::api::resolve_host(&self.service_map_value(), &["group_poll", "group"])
            .unwrap_or_else(|| "https://tt-group-wpa.chat.zalo.me".to_string());
        let resp = zalo_core::api::pc_post(
            &ctx,
            &parts.secret,
            &host,
            "/api/poll/end",
            &json!({ "poll_id": poll_id, "imei": parts.imei }),
            Some(&parts.cookies),
        )
        .await
        .map_err(|e| e.to_string())?;
        check_zalo_ec(&resp, "Khoá bình chọn")?;
        Ok(resp.get("data").cloned().unwrap_or(resp))
    }

    pub fn set_message_hidden(
        &self,
        thread_id: &str,
        msg_id: &str,
        cli_msg_id: &str,
        ts: i64,
        hidden: bool,
    ) -> Result<usize, String> {
        self.db
            .set_message_hidden(thread_id, msg_id, cli_msg_id, ts, hidden)
    }

    pub fn set_message_trashed(
        &self,
        thread_id: &str,
        msg_id: &str,
        cli_msg_id: &str,
        ts: i64,
        trashed: bool,
    ) -> Result<usize, String> {
        self.db
            .set_message_trashed(thread_id, msg_id, cli_msg_id, ts, trashed)
    }

    pub fn permanently_delete_trashed_message(
        &self,
        thread_id: &str,
        msg_id: &str,
        cli_msg_id: &str,
        ts: i64,
    ) -> Result<usize, String> {
        self.db
            .permanently_delete_trashed_message(thread_id, msg_id, cli_msg_id, ts)
    }

    pub fn clear_all_trashed_messages(&self) -> Result<usize, String> {
        self.db.clear_all_trashed_messages()
    }

    pub fn hidden_or_trashed_messages(&self, limit: usize) -> Vec<Value> {
        self.db.list_hidden_or_trashed_messages(limit)
    }

    pub fn recalled_messages_page(
        &self,
        before_ts: Option<i64>,
        limit: usize,
    ) -> (Vec<Value>, usize) {
        self.db.list_recalled_messages_page(before_ts, limit)
    }

    pub fn thread_interaction_stats(&self) -> Vec<crate::db::ThreadInteractionStat> {
        self.db.thread_interaction_stats()
    }

    pub fn recent_activity_events(&self, my_name: &str, limit: usize) -> Vec<Value> {
        self.db.recent_activity_events(my_name, limit)
    }

    /// Danh sách tin đang ghim của hội thoại (1-1 `friendboard/list`,
    /// nhóm `board/pin/list`), chuẩn hoá cho banner đầu khung chat.
    pub async fn get_pinned(&self, thread_id: &str) -> Result<Value, String> {
        let parts = self.session_parts()?;
        let mut ctx: Context = parts.ctx;
        ctx.api_type = PC_API_TYPE;
        ctx.api_version = PC_API_VERSION;
        if self.is_group(thread_id) {
            let host = zalo_core::api::resolve_host(&self.service_map_value(), &["group_board"])
                .unwrap_or_else(|| "https://groupboard-wpa.chat.zalo.me".to_string());
            let v = zalo_core::api::pc_get_with_cookies(
                &ctx,
                &parts.secret,
                &host,
                "/api/board/pin/list",
                &json!({"groupId": thread_id, "boardVersion": 0, "imei": parts.imei}),
                Some(&parts.cookies),
            )
            .await
            .map_err(|e| e.to_string())?;
            let items = v
                .pointer("/data/items")
                .and_then(|x| x.as_array())
                .cloned()
                .unwrap_or_default();
            return Ok(json!({"items": items.into_iter().map(normalize_topic).collect::<Vec<_>>()}));
        }
        let v = zalo_core::api::pc_get_with_cookies(
            &ctx,
            &parts.secret,
            "https://friendboard-wpa.chat.zalo.me",
            "/api/friendboard/list",
            &json!({"conversationId": thread_id, "version": 0}),
            Some(&parts.cookies),
        )
        .await
        .map_err(|e| e.to_string())?;
        let items = v
            .pointer("/data/data")
            .and_then(|x| x.as_array())
            .cloned()
            .unwrap_or_default();
        Ok(json!({"items": items.into_iter().map(normalize_topic).collect::<Vec<_>>()}))
    }

    /// Danh sách hội thoại đang ghim (sidebar) — `pinconvers/list`.
    pub async fn get_pin_conversations(&self) -> Result<Value, String> {
        let parts = self.session_parts()?;
        let mut ctx: Context = parts.ctx;
        ctx.api_type = PC_API_TYPE;
        ctx.api_version = PC_API_VERSION;
        let host = zalo_core::api::resolve_host(&self.service_map_value(), &["conversation"])
            .unwrap_or_else(|| "https://tt-convers-wpa.chat.zalo.me".to_string());
        let v = zalo_core::api::pc_get_with_cookies(
            &ctx,
            &parts.secret,
            &host,
            "/api/pinconvers/list",
            &json!({"imei": parts.imei}),
            Some(&parts.cookies),
        )
        .await
        .map_err(|e| e.to_string())?;
        Ok(v.get("data").cloned().unwrap_or(v))
    }

    /// Trạng thái mute của các hội thoại — `social/profile/getmute`.
    pub async fn get_mute(&self) -> Result<Value, String> {
        let parts = self.session_parts()?;
        let mut ctx: Context = parts.ctx;
        ctx.api_type = PC_API_TYPE;
        ctx.api_version = PC_API_VERSION;
        let host = zalo_core::api::resolve_host(&self.service_map_value(), &["profile"])
            .unwrap_or_else(|| "https://tt-profile-wpa.chat.zalo.me".to_string());
        let v = zalo_core::api::pc_get_with_cookies(
            &ctx,
            &parts.secret,
            &host,
            "/api/social/profile/getmute",
            &json!({"imei": parts.imei}),
            Some(&parts.cookies),
        )
        .await
        .map_err(|e| e.to_string())?;
        Ok(v.get("data").cloned().unwrap_or(v))
    }

    /// Ghim/bỏ ghim hội thoại trong sidebar (`pinconvers/updatev2`).
    pub async fn set_pin_conversation(&self, thread_id: &str, pinned: bool) -> Result<Value, String> {
        let parts = self.session_parts()?;
        let mut ctx: Context = parts.ctx;
        ctx.api_type = PC_API_TYPE;
        ctx.api_version = PC_API_VERSION;
        let prefix = if self.is_group(thread_id) { "g" } else { "u" };
        let host = zalo_core::api::resolve_host(&self.service_map_value(), &["conversation"])
            .unwrap_or_else(|| "https://tt-convers-wpa.chat.zalo.me".to_string());
        let r = zalo_core::api::pc_post(
            &ctx,
            &parts.secret,
            &host,
            "/api/pinconvers/updatev2",
            &json!({
                "actionType": if pinned { 1 } else { 2 },
                "conversations": [format!("{prefix}{thread_id}")],
                "tab": 1,
            }),
            Some(&parts.cookies),
        )
        .await
        .map_err(|e| e.to_string());
        if r.is_ok() {
            self.db.set_conversation_flags(thread_id, None, None, Some(pinned), None);
        }
        r
    }

    /// Mute/unmute hội thoại. `action`: 1 = mute, 3 = unmute; `duration` giây
    /// (-1 = mãi mãi).
    pub async fn set_mute(&self, thread_id: &str, action: i64, duration: i64) -> Result<Value, String> {
        let parts = self.session_parts()?;
        let mut ctx: Context = parts.ctx;
        ctx.api_type = PC_API_TYPE;
        ctx.api_version = PC_API_VERSION;
        let host = zalo_core::api::resolve_host(&self.service_map_value(), &["profile"])
            .unwrap_or_else(|| "https://tt-profile-wpa.chat.zalo.me".to_string());
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        let r = zalo_core::api::pc_post(
            &ctx,
            &parts.secret,
            &host,
            "/api/social/profile/setmute",
            &json!({
                "toid": thread_id,
                "duration": duration,
                "action": action,
                "startTime": now,
                "muteType": if self.is_group(thread_id) { 2 } else { 1 },
                "imei": parts.imei,
            }),
            Some(&parts.cookies),
        )
        .await
        .map_err(|e| e.to_string());
        if r.is_ok() {
            // action 1 = mute, 3 = unmute (các action khác: không đổi cờ).
            let muted = match action {
                1 => Some(true),
                3 => Some(false),
                _ => None,
            };
            if let Some(m) = muted {
                self.db.set_conversation_flags(thread_id, None, Some(m), None, None);
            }
        }
        r
    }

    /// Ẩn/hiện hội thoại (`hiddenconvers/add-remove`).
    pub async fn set_hidden(&self, thread_id: &str, hidden: bool) -> Result<Value, String> {
        let parts = self.session_parts()?;
        let mut ctx: Context = parts.ctx;
        ctx.api_type = PC_API_TYPE;
        ctx.api_version = PC_API_VERSION;
        let host = zalo_core::api::resolve_host(&self.service_map_value(), &["conversation"])
            .unwrap_or_else(|| "https://tt-convers-wpa.chat.zalo.me".to_string());
        let is_group = if self.is_group(thread_id) { 1 } else { 0 };
        // Chuẩn web `updateItemHiddenChat`: add/del_threads là CHUỖI JSON của
        // mảng object `{thread_id, is_group}` — ẩn server-side (đồng bộ mọi thiết bị).
        let list = json!([{ "thread_id": thread_id, "is_group": is_group }]).to_string();
        let payload = if hidden {
            json!({ "add_threads": list, "del_threads": "[]", "imei": parts.imei })
        } else {
            json!({ "add_threads": "[]", "del_threads": list, "imei": parts.imei })
        };
        let r = zalo_core::api::pc_post(
            &ctx,
            &parts.secret,
            &host,
            "/api/hiddenconvers/add-remove",
            &payload,
            Some(&parts.cookies),
        )
        .await
        .map_err(|e| e.to_string())?;
        // Trung thực với server: ẩn THẤT BẠI phải báo rõ (trước đây nuốt lỗi +
        // trả Ok giả → hội thoại vẫn hiện trên điện thoại mà UI báo đã ẩn).
        check_zalo_ec(&r, "Ẩn hội thoại")?;
        // Cờ ẩn cục bộ chỉ ghi khi server đã xác nhận (để UI khớp mọi thiết bị).
        self.db
            .set_conversation_flags(thread_id, Some(hidden), None, None, None);
        Ok(r)
    }

    /// Đặt mã ẩn trò chuyện CẤP TÀI KHOẢN trên server
    /// (`GET {conversation}/api/hiddenconvers/update-pin`, opcode 10050,
    /// mã hoá MD5): gửi `{new_pin: md5(pin), imei}` —
    /// tuyệt đối KHÔNG gửi mã PIN dạng thô lên máy chủ.
    /// PIN này áp dụng cho hội thoại đã ẩn trên MỌI thiết bị.
    pub async fn set_hidden_chat_pin(&self, new_pin: &str) -> Result<Value, String> {
        let pin = new_pin.trim();
        if pin.len() != 4 || !pin.chars().all(|c| c.is_ascii_digit()) {
            return Err("Mã ẩn trò chuyện gồm đúng 4 chữ số".to_string());
        }
        // Chuẩn web: server nhận MD5 hex của PIN (zalo-app đã phụ thuộc md5).
        let pin_md5 = format!("{:x}", md5::compute(pin.as_bytes()));
        let parts = self.session_parts()?;
        let mut ctx: Context = parts.ctx;
        ctx.api_type = PC_API_TYPE;
        ctx.api_version = PC_API_VERSION;
        let host = zalo_core::api::resolve_host(&self.service_map_value(), &["conversation"])
            .unwrap_or_else(|| "https://tt-convers-wpa.chat.zalo.me".to_string());
        let resp = zalo_core::api::pc_get_with_cookies(
            &ctx,
            &parts.secret,
            &host,
            "/api/hiddenconvers/update-pin",
            &json!({ "new_pin": pin_md5, "imei": parts.imei }),
            Some(&parts.cookies),
        )
        .await
        .map_err(|e| e.to_string())?;
        check_zalo_ec(&resp, "Đặt mã ẩn trò chuyện")?;
        Ok(resp)
    }

    /// DEBUG probe: `hiddenconvers/add-remove` no-op (add+del rỗng — không đổi
    /// gì trên tài khoản) tới lần lượt host CONVERSATION thật và host DEV
    /// (`dev-wpa.chat.zalo.me` — web dùng host này khi flag `live_hidden_chat`
    /// tắt). Timeout 8s từng host, trả log text để in ra stdout.
    pub async fn probe_hidden_hosts(&self) -> String {
        let parts = match self.session_parts() {
            Ok(p) => p,
            Err(e) => return format!("session err: {e}"),
        };
        let mut ctx: Context = parts.ctx;
        ctx.api_type = PC_API_TYPE;
        ctx.api_version = PC_API_VERSION;
        let hosts = [
            zalo_core::api::resolve_host(&self.service_map_value(), &["conversation"])
                .unwrap_or_else(|| "https://tt-convers-wpa.chat.zalo.me".to_string()),
            "https://dev-wpa.chat.zalo.me".to_string(),
        ];
        let mut out = String::new();
        for host in hosts {
            let t0 = std::time::Instant::now();
            let payload = json!({ "add_threads": "[]", "del_threads": "[]", "imei": parts.imei });
            let fut = zalo_core::api::pc_post(
                &ctx,
                &parts.secret,
                &host,
                "/api/hiddenconvers/add-remove",
                &payload,
                Some(&parts.cookies),
            );
            let res = match tokio::time::timeout(std::time::Duration::from_secs(8), fut).await {
                Err(_) => "TIMEOUT sau 8s".to_string(),
                Ok(Err(e)) => format!("LỖI: {e}"),
                Ok(Ok(v)) => format!("resp={v}"),
            };
            out.push_str(&format!(
                "[hidden-probe] {host} ({}ms): {res}\n",
                t0.elapsed().as_millis()
            ));
        }
        out
    }

    /// Danh sách hội thoại đã ẩn từ server (`hiddenconvers/get-all`).
    pub async fn get_hidden_conversations(&self) -> Result<Value, String> {
        let parts = self.session_parts()?;
        let mut ctx: Context = parts.ctx;
        ctx.api_type = PC_API_TYPE;
        ctx.api_version = PC_API_VERSION;
        let host = zalo_core::api::resolve_host(&self.service_map_value(), &["conversation"])
            .unwrap_or_else(|| "https://tt-convers-wpa.chat.zalo.me".to_string());
        let v = zalo_core::api::pc_get_with_cookies(
            &ctx,
            &parts.secret,
            &host,
            "/api/hiddenconvers/get-all",
            &json!({"imei": parts.imei}),
            Some(&parts.cookies),
        )
        .await
        .map_err(|e| e.to_string())?;
        Ok(v.get("data").cloned().unwrap_or(v))
    }

    /// Đặt / xoá mật mã ẩn hội thoại (cục bộ, 4 chữ số). `pin = None` → xoá.
    /// Trả lỗi khi PIN không đúng định dạng 4 chữ số.
    pub fn set_thread_pin(&self, thread_id: &str, pin: Option<&str>) -> Result<(), String> {
        if let Some(p) = pin.map(str::trim).filter(|p| !p.is_empty()) {
            if p.len() != 4 || !p.chars().all(|c| c.is_ascii_digit()) {
                return Err("Mật mã hội thoại gồm đúng 4 chữ số".to_string());
            }
        }
        self.db.set_conversation_pin(thread_id, pin);
        Ok(())
    }

    /// Danh sách id hội thoại đã đặt mật mã (cho `Thread.pin_protected`).
    pub fn thread_pin_ids(&self) -> Vec<String> {
        self.db.conversation_pin_ids()
    }

    /// Kiểm tra PIN nhập vào có khớp mật mã đã đặt của hội thoại (Argon2id, tương thích ngược MD5).
    /// FAIL-CLOSED tuyệt đối: từ chối ngay (`false`) nếu `thread_id` rỗng, `pin` không đúng 4 chữ số ASCII,
    /// hội thoại chưa có hàng PIN hoặc DB lỗi/đang khoá. Chỉ tự nâng cấp MD5 -> Argon2id khi khớp và DB có `owner_uid`.
    pub fn verify_thread_pin(&self, thread_id: &str, pin: &str) -> bool {
        if thread_id.trim().is_empty()
            || pin.len() != 4
            || !pin.bytes().all(|b| b.is_ascii_digit())
        {
            return false;
        }
        let Ok(Some((salt, hash))) = self.db.verify_conversation_pin_status(thread_id) else {
            return false;
        };
        let (matched, needs_upgrade) = crate::vault::verify_pin_hash(&salt, &hash, pin);
        if matched && needs_upgrade && self.db.current_owner_uid().is_some() {
            self.db.set_conversation_pin(thread_id, Some(pin));
        }
        matched
    }

    /// Đọc danh sách cấu hình tin nhắn tự xóa (`/api/conv/autodelete/getConvers`, opcode 12022).
    pub async fn get_auto_delete_convers(&self) -> Result<std::collections::HashMap<String, i64>, String> {
        let parts = self.session_parts()?;
        let mut ctx: Context = parts.ctx;
        ctx.api_type = PC_API_TYPE;
        ctx.api_version = PC_API_VERSION;
        let host = zalo_core::api::resolve_host(&self.service_map_value(), &["conversation", "label"])
            .unwrap_or_else(|| "https://tt-convers-wpa.chat.zalo.me".to_string());
        let v = zalo_core::api::pc_get_with_cookies(
            &ctx,
            &parts.secret,
            &host,
            "/api/conv/autodelete/getConvers",
            &json!({}),
            Some(&parts.cookies),
        )
        .await
        .map_err(|e| e.to_string())?;
        let mut out = std::collections::HashMap::new();
        let data = v.get("data").unwrap_or(&v);
        if let Some(arr) = data.get("convers").and_then(|x| x.as_array()).or_else(|| data.as_array()) {
            for item in arr {
                let id = item
                    .get("destId")
                    .or_else(|| item.get("threadId"))
                    .or_else(|| item.get("id"))
                    .and_then(|x| x.as_str().map(str::to_string).or_else(|| x.as_i64().map(|n| n.to_string())))
                    .unwrap_or_default();
                let ttl = item.get("ttl").and_then(|x| x.as_i64()).unwrap_or(0);
                if !id.is_empty() {
                    out.insert(id, ttl);
                }
            }
        }
        Ok(out)
    }

    /// Cập nhật thời gian tự xóa tin nhắn cho hội thoại (`/api/conv/autodelete/updateConvers`, opcode 12023).
    /// `ttl` tính bằng ms (`0` = Không bao giờ, `86_400_000` = 1 ngày, `604_800_000` = 7 ngày, `2_592_000_000` = 30 ngày).
    pub async fn update_auto_delete_convers(
        &self,
        thread_id: &str,
        ttl_ms: i64,
    ) -> Result<Value, String> {
        let parts = self.session_parts()?;
        let mut ctx: Context = parts.ctx;
        ctx.api_type = PC_API_TYPE;
        ctx.api_version = PC_API_VERSION;
        let is_group = if self.is_group(thread_id) { 1 } else { 0 };
        let host = zalo_core::api::resolve_host(&self.service_map_value(), &["conversation", "label"])
            .unwrap_or_else(|| "https://tt-convers-wpa.chat.zalo.me".to_string());
        let payload = json!({
            "threadId": thread_id,
            "isGroup": is_group,
            "ttl": ttl_ms.max(0),
            "clientLang": "vi",
        });
        let v = zalo_core::api::pc_post(
            &ctx,
            &parts.secret,
            &host,
            "/api/conv/autodelete/updateConvers",
            &payload,
            Some(&parts.cookies),
        )
        .await
        .map_err(|e| e.to_string())?;
        Ok(v.get("data").cloned().unwrap_or(v))
    }

    /// Danh sách hội thoại thuộc mục "Khác" (`archivedchat/list` trên host `label`).
    pub async fn get_archived_conversations(&self) -> Result<Value, String> {
        let parts = self.session_parts()?;
        let mut ctx: Context = parts.ctx;
        ctx.api_type = PC_API_TYPE;
        ctx.api_version = PC_API_VERSION;
        let host = zalo_core::api::resolve_host(&self.service_map_value(), &["label"])
            .unwrap_or_else(|| "https://tt-label-wpa.chat.zalo.me".to_string());
        let v = zalo_core::api::pc_get_with_cookies(
            &ctx,
            &parts.secret,
            &host,
            "/api/archivedchat/list",
            &json!({"version": 1, "imei": parts.imei}),
            Some(&parts.cookies),
        )
        .await
        .map_err(|e| e.to_string())?;
        Ok(v.get("data").cloned().unwrap_or(v))
    }

    /// Chuyển hội thoại sang "Khác" (`archived = true`, `actionType = 0`) hoặc
    /// về "Ưu tiên" (`archived = false`, `actionType = 1`) qua `archivedchat/update` (host `label`).
    pub async fn set_archived_conversation(
        &self,
        thread_id: &str,
        archived: bool,
    ) -> Result<Value, String> {
        let parts = self.session_parts()?;
        let mut ctx: Context = parts.ctx;
        ctx.api_type = PC_API_TYPE;
        ctx.api_version = PC_API_VERSION;
        let host = zalo_core::api::resolve_host(&self.service_map_value(), &["label"])
            .unwrap_or_else(|| "https://tt-label-wpa.chat.zalo.me".to_string());
        let conv_type = if self.is_group(thread_id) { 1 } else { 0 };
        let cur_ver = self
            .get_archived_conversations()
            .await
            .ok()
            .and_then(|v| {
                v.get("version")
                    .or_else(|| v.pointer("/data/version"))
                    .and_then(|x| x.as_i64())
            })
            .unwrap_or(0);
        let payload = json!({
            "actionType": if archived { 0 } else { 1 },
            "ids": [{"id": thread_id, "type": conv_type}],
            "version": cur_ver + 1,
            "imei": parts.imei,
        });
        zalo_core::api::pc_post(
            &ctx,
            &parts.secret,
            &host,
            "/api/archivedchat/update",
            &payload,
            Some(&parts.cookies),
        )
        .await
        .map_err(|e| e.to_string())
    }

    /// Danh sách thẻ phân loại hội thoại (`convlabel/get`).
    pub async fn get_conversation_labels(&self) -> Result<Value, String> {
        let parts = self.session_parts()?;
        let mut ctx: Context = parts.ctx;
        ctx.api_type = PC_API_TYPE;
        ctx.api_version = PC_API_VERSION;
        let host = zalo_core::api::resolve_host(&self.service_map_value(), &["label"])
            .unwrap_or_else(|| "https://tt-label-wpa.chat.zalo.me".to_string());
        let v = zalo_core::api::pc_get_with_cookies(
            &ctx,
            &parts.secret,
            &host,
            "/api/convlabel/get",
            &json!({"imei": parts.imei}),
            Some(&parts.cookies),
        )
        .await
        .map_err(|e| e.to_string())?;
        Ok(v.get("data").cloned().unwrap_or(v))
    }

    /// Cập nhật gán thẻ phân loại hội thoại (`convlabel/update`).
    pub async fn update_conversation_labels(
        &self,
        label_data: &str,
        version: i64,
    ) -> Result<Value, String> {
        let parts = self.session_parts()?;
        let mut ctx: Context = parts.ctx;
        ctx.api_type = PC_API_TYPE;
        ctx.api_version = PC_API_VERSION;
        let host = zalo_core::api::resolve_host(&self.service_map_value(), &["label"])
            .unwrap_or_else(|| "https://tt-label-wpa.chat.zalo.me".to_string());
        zalo_core::api::pc_post(
            &ctx,
            &parts.secret,
            &host,
            "/api/convlabel/update",
            &json!({
                "labelData": label_data,
                "version": version,
                "imei": parts.imei,
            }),
            Some(&parts.cookies),
        )
        .await
        .map_err(|e| e.to_string())
    }

    /// Lấy danh sách hội thoại đang bị đánh dấu "Chưa đọc" thủ công (`GET /api/conv/getUnreadMark`).
    pub async fn get_unread_marks(&self) -> Result<Vec<String>, String> {
        let parts = self.session_parts()?;
        let mut ctx: Context = parts.ctx;
        ctx.api_type = PC_API_TYPE;
        ctx.api_version = PC_API_VERSION;
        let host = zalo_core::api::resolve_host(&self.service_map_value(), &["conversation"])
            .unwrap_or_else(|| "https://tt-convers-wpa.chat.zalo.me".to_string());
        let v = zalo_core::api::pc_get_with_cookies(
            &ctx,
            &parts.secret,
            &host,
            "/api/conv/getUnreadMark",
            &json!({}),
            Some(&parts.cookies),
        )
        .await
        .map_err(|e| e.to_string())?;
        let data = v.get("data").cloned().unwrap_or(v);
        let inner = match data.get("data") {
            Some(Value::String(s)) => serde_json::from_str::<Value>(s).unwrap_or(Value::Null),
            Some(other) => other.clone(),
            None => data,
        };
        let mut ids = Vec::new();
        for key in ["convsUser", "convsGroup"] {
            if let Some(arr) = inner.get(key).and_then(|x| x.as_array()) {
                for item in arr {
                    let id = match item.get("id") {
                        Some(Value::String(s)) => s.clone(),
                        Some(Value::Number(n)) => n.to_string(),
                        _ => item.as_str().unwrap_or("").to_string(),
                    };
                    if !id.is_empty() && id != "0" {
                        ids.push(id);
                    }
                }
            }
        }
        Ok(ids)
    }

    /// Đánh dấu chưa đọc / đã đọc hội thoại (`conv/addUnreadMark` | `conv/removeUnreadMark`)
    /// theo cấu trúc bọc `{"param": JSON.stringify(...)}`.
    pub async fn set_unread_mark(&self, thread_id: &str, unread: bool) -> Result<Value, String> {
        let parts = self.session_parts()?;
        let mut ctx: Context = parts.ctx;
        ctx.api_type = PC_API_TYPE;
        ctx.api_version = PC_API_VERSION;
        let host = zalo_core::api::resolve_host(&self.service_map_value(), &["conversation"])
            .unwrap_or_else(|| "https://tt-convers-wpa.chat.zalo.me".to_string());
        let is_group = self.is_group(thread_id);
        let ts = now_millis();
        let (path, payload) = if unread {
            let entry = json!({
                "id": thread_id,
                "cliMsgId": ts.to_string(),
                "fromUid": "0",
                "ts": ts,
            });
            (
                "/api/conv/addUnreadMark",
                json!({
                    "param": json!({
                        "convsGroup": if is_group { json!([entry]) } else { json!([]) },
                        "convsUser": if is_group { json!([]) } else { json!([entry]) },
                        "imei": parts.imei,
                    }).to_string(),
                }),
            )
        } else {
            let data_entry = json!({ "id": thread_id, "ts": ts });
            (
                "/api/conv/removeUnreadMark",
                json!({
                    "param": json!({
                        "convsGroup": if is_group { json!([thread_id]) } else { json!([]) },
                        "convsUser": if is_group { json!([]) } else { json!([thread_id]) },
                        "convsGroupData": if is_group { json!([data_entry]) } else { json!([]) },
                        "convsUserData": if is_group { json!([]) } else { json!([data_entry]) },
                    }).to_string(),
                }),
            )
        };
        let r = zalo_core::api::pc_post(
            &ctx,
            &parts.secret,
            &host,
            path,
            &payload,
            Some(&parts.cookies),
        )
        .await
        .map_err(|e| e.to_string());
        if r.is_ok() {
            if unread {
                self.db
                    .set_conversation_flags(thread_id, None, None, None, Some(1));
            } else {
                self.db.mark_thread_read(thread_id);
            }
        }
        r
    }

    /// Xoá lịch sử hội thoại phía máy này (`message/deleteconver` hoặc `group/deleteconver`).
    pub async fn delete_conversation(&self, thread_id: &str) -> Result<Value, String> {
        let parts = self.session_parts()?;
        let guard = self.session_guard_for_uid(parts.uid.clone());
        let thread_id = thread_id.trim();
        if thread_id.is_empty() {
            return Err("Thiếu mã hội thoại".into());
        }
        let mut ctx: Context = parts.ctx;
        ctx.api_type = PC_API_TYPE;
        ctx.api_version = PC_API_VERSION;
        let is_group = self.is_group(thread_id);
        let cutoff = self.db.thread_delete_cutoff(thread_id)?;
        let latest = self.db.history(thread_id, None, None, 1)?.pop();
        if !self.check_session_guard(&guard) {
            return Err("phiên đã thay đổi".into());
        }
        let last_msg_id = latest
            .as_ref()
            .and_then(|m| m.get("msgId").or_else(|| m.get("msg_id")).and_then(|x| x.as_str()))
            .filter(|s| !s.is_empty())
            .unwrap_or("0")
            .to_string();
        let last_cli_id = latest
            .as_ref()
            .and_then(|m| m.get("cliMsgId").or_else(|| m.get("cli_msg_id")).and_then(|x| x.as_str()))
            .filter(|s| !s.is_empty())
            .unwrap_or("0")
            .to_string();
        let last_ts = latest
            .as_ref()
            .and_then(|m| m.get("ts").and_then(|x| x.as_i64()))
            .unwrap_or(0);
        let owner_id = latest
            .as_ref()
            .and_then(|m| m.get("senderUid").and_then(|x| x.as_str()))
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| {
                let from_me = latest
                    .as_ref()
                    .and_then(|m| m.get("from").and_then(|x| x.as_str()))
                    == Some("me");
                if from_me {
                    ctx.uid.clone().unwrap_or_else(|| "0".to_string())
                } else {
                    thread_id.to_string()
                }
            });
        let conver = json!({
            "ownerId": owner_id,
            "cliMsgId": last_cli_id,
            "globalMsgId": last_msg_id,
            "ts": last_ts,
        });
        let smap = self.service_map_value();
        let (host, path, payload) = if is_group {
            let host = zalo_core::api::resolve_host(&smap, &["group"])
                .unwrap_or_else(|| "https://tt-group-wpa.chat.zalo.me".to_string());
            (
                host,
                "/api/group/deleteconver",
                json!({
                    "grid": thread_id,
                    "cliMsgId": last_cli_id,
                    "conver": conver,
                    "onlyMe": 1,
                    "imei": parts.imei,
                }),
            )
        } else {
            let host = zalo_core::api::resolve_host(&smap, &["chat", "chat4"])
                .unwrap_or_else(|| "https://tt-chat4-wpa.chat.zalo.me".to_string());
            (
                host,
                "/api/message/deleteconver",
                json!({
                    "toid": thread_id,
                    "cliMsgId": last_cli_id,
                    "conver": conver,
                    "onlyMe": 1,
                    "imei": parts.imei,
                }),
            )
        };
        let r = zalo_core::api::pc_post(
            &ctx,
            &parts.secret,
            &host,
            path,
            &payload,
            Some(&parts.cookies),
        )
        .await
        .map_err(|e| e.to_string())?;
        if !self.check_session_guard(&guard) {
            return Err("phiên đã thay đổi".into());
        }
        self.db
            .delete_thread_local(thread_id, cutoff, guard.db_gen)
            .map_err(|e| format!("Chưa xoá được lịch sử trên máy: {e}"))?;
        Ok(r)
    }

    fn alias_cache_slot() -> &'static std::sync::Mutex<((u64, String), std::collections::HashMap<String, String>)> {
        static ALIAS_CACHE: std::sync::OnceLock<
            std::sync::Mutex<((u64, String), std::collections::HashMap<String, String>)>,
        > = std::sync::OnceLock::new();
        ALIAS_CACHE.get_or_init(|| {
            std::sync::Mutex::new(((0, String::new()), std::collections::HashMap::new()))
        })
    }

    fn alias_cache_key(&self) -> (u64, String) {
        let guard = self.session_guard();
        (guard.session_gen, guard.uid)
    }

    pub(crate) fn replace_alias_cache(&self, map: &std::collections::HashMap<String, String>) {
        let key = self.alias_cache_key();
        if let Ok(mut g) = Self::alias_cache_slot().lock() {
            *g = (key, map.clone());
        }
        if let Ok(js) = serde_json::to_string(map) {
            self.db.set_setting("user_aliases", &js);
        }
    }

    pub fn cached_aliases_for_session(&self) -> std::collections::HashMap<String, String> {
        let key = self.alias_cache_key();
        Self::alias_cache_slot()
            .lock()
            .ok()
            .filter(|g| g.0 == key && !g.1.is_empty())
            .map(|g| g.1.clone())
            .or_else(|| {
                self.db
                    .setting("user_aliases")
                    .and_then(|s| serde_json::from_str(&s).ok())
            })
            .unwrap_or_default()
    }

    pub(crate) fn update_alias_cache_entry(&self, user_id: &str, alias: &str) {
        let uid = user_id.trim();
        if uid.is_empty() {
            return;
        }
        let key = self.alias_cache_key();
        let clean = alias.trim();
        let serialized = {
            let Ok(mut g) = Self::alias_cache_slot().lock() else {
                return;
            };
            if g.0 != key {
                let loaded: std::collections::HashMap<String, String> = self
                    .db
                    .setting("user_aliases")
                    .and_then(|s| serde_json::from_str(&s).ok())
                    .unwrap_or_default();
                *g = (key, loaded);
            }
            if clean.is_empty() {
                g.1.remove(uid);
            } else {
                g.1.insert(uid.to_string(), clean.to_string());
            }
            serde_json::to_string(&g.1).ok()
        };
        if let Some(js) = serialized {
            self.db.set_setting("user_aliases", &js);
        }
    }

    /// Danh sách tên gợi nhớ đã đặt cho bạn bè (`GET {alias}/api/alias/list/v2`, 12205).
    /// Phân trang đầy đủ (`page 1..=20`, mỗi trang 200) và kiểm tra `error_code` để không xoá nhầm cache khi API lỗi.
    pub async fn get_aliases(&self) -> Result<std::collections::HashMap<String, String>, String> {
        let parts = self.session_parts()?;
        let mut ctx: Context = parts.ctx;
        ctx.api_type = PC_API_TYPE;
        ctx.api_version = PC_API_VERSION;
        let host = zalo_core::api::resolve_host(&self.service_map_value(), &["alias"])
            .unwrap_or_else(|| "https://alias-wpa.chat.zalo.me".to_string());
        let mut map = std::collections::HashMap::new();
        const PAGE_SIZE: usize = 200;
        const MAX_PAGES: u32 = 20;
        for page in 1..=MAX_PAGES {
            let v = match zalo_core::api::pc_get_with_cookies(
                &ctx,
                &parts.secret,
                &host,
                "/api/alias/list/v2",
                &json!({ "page": page, "count": PAGE_SIZE, "src": -1, "imei": parts.imei }),
                Some(&parts.cookies),
            )
            .await
            {
                Ok(v) => v,
                Err(e) if page == 1 => return Err(e.to_string()),
                Err(_) => break,
            };
            if let Err(e) = check_zalo_ec(&v, "Tải tên gợi nhớ") {
                if page == 1 {
                    return Err(e);
                }
                break;
            }
            let items = v
                .pointer("/data/items")
                .or_else(|| v.get("items"))
                .and_then(Value::as_array);
            let Some(arr) = items else {
                break;
            };
            let before = map.len();
            for item in arr {
                let uid = item
                    .get("userId")
                    .or_else(|| item.get("friendId"))
                    .or_else(|| item.get("uid"))
                    .or_else(|| item.get("id"))
                    .map(|x| match x {
                        Value::String(s) => s.trim().to_string(),
                        Value::Number(n) => n.to_string(),
                        _ => String::new(),
                    })
                    .unwrap_or_default();
                let alias = item
                    .get("alias")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_string();
                if !uid.is_empty() && !alias.is_empty() {
                    map.insert(uid, alias);
                }
            }
            if arr.len() < PAGE_SIZE || map.len() == before {
                break;
            }
        }
        Ok(map)
    }

    /// Đặt/xoá tên gợi nhớ cho bạn (`GET /api/alias/update` 12201 | `GET /api/alias/remove` 12202).
    pub async fn set_alias(&self, user_id: &str, alias: &str) -> Result<Value, String> {
        let parts = self.session_parts()?;
        let mut ctx: Context = parts.ctx;
        ctx.api_type = PC_API_TYPE;
        ctx.api_version = PC_API_VERSION;
        let host = zalo_core::api::resolve_host(&self.service_map_value(), &["alias"])
            .unwrap_or_else(|| "https://alias-wpa.chat.zalo.me".to_string());
        let clean = alias.trim();
        let (path, payload) = if clean.is_empty() {
            (
                "/api/alias/remove",
                json!({ "friendId": user_id, "imei": parts.imei }),
            )
        } else {
            (
                "/api/alias/update",
                json!({ "friendId": user_id, "alias": clean, "imei": parts.imei }),
            )
        };
        let resp = zalo_core::api::pc_get_with_cookies(
            &ctx,
            &parts.secret,
            &host,
            path,
            &payload,
            Some(&parts.cookies),
        )
        .await
        .map_err(|e| e.to_string())?;
        check_zalo_ec(&resp, "Đặt tên gợi nhớ")?;
        self.update_alias_cache_entry(user_id, clean);
        self.invalidate_friends_cache();
        Ok(resp)
    }

    /// Endpoint `/api/social/friend/onlines` (11290) đã bị Zalo đóng (HTTP 404 Not Found).
    /// Giữ chữ ký tương thích trả danh sách rỗng để không bắn request 404 dư thừa; trạng thái
    /// hoạt động thực tế dùng `/api/social/profile/lastOnline` (12090) + `lastActionTime`.
    pub async fn get_friend_onlines(&self) -> Result<Value, String> {
        Ok(json!({ "onlines": [], "retired": true }))
    }

    /// Trạng thái hoạt động / lần truy cập cuối của 1 người (`GET {profile}/api/social/profile/lastOnline`, 12090).
    /// Quy ước `conv_type`: `1` cho hội thoại 1-1 (`0` = nhóm, `2` = OA).
    pub async fn get_last_online(&self, uid: &str) -> Result<Value, String> {
        if uid.trim().is_empty() {
            return Err("thiếu uid".to_string());
        }
        let parts = self.session_parts()?;
        let mut ctx: Context = parts.ctx;
        ctx.api_type = PC_API_TYPE;
        ctx.api_version = PC_API_VERSION;
        let host = zalo_core::api::resolve_host(&self.service_map_value(), &["profile"])
            .unwrap_or_else(|| "https://tt-profile-wpa.chat.zalo.me".to_string());
        let v = zalo_core::api::pc_get_with_cookies(
            &ctx,
            &parts.secret,
            &host,
            "/api/social/profile/lastOnline",
            &json!({ "uid": uid.trim(), "conv_type": 1, "imei": parts.imei }),
            Some(&parts.cookies),
        )
        .await
        .map_err(|e| e.to_string())?;
        Ok(v.get("data").cloned().unwrap_or(v))
    }

    /// Phân tích preview liên kết (`GET {file}/api/message/parselink`, 11285),
    /// có fallback lấy OpenGraph `<title>`/`og:title`/`og:description`/`og:image`
    /// hoặc giải mã tên tệp cho link file trực tiếp nếu máy chủ Zalo không trả về tiêu đề.
    pub async fn parse_link(&self, url: &str) -> Result<Value, String> {
        let clean_url = url.trim();
        if clean_url.is_empty() {
            return Err("thiếu link".to_string());
        }
        let mut parsed_data: Option<Value> = None;
        if let Ok(parts) = self.session_parts() {
            let mut ctx: Context = parts.ctx;
            ctx.api_type = PC_API_TYPE;
            ctx.api_version = PC_API_VERSION;
            let host = zalo_core::api::resolve_host(&self.service_map_value(), &["file"])
                .unwrap_or_else(|| "https://tt-files-wpa.chat.zalo.me".to_string());
            if let Ok(v) = zalo_core::api::pc_get_with_cookies(
                &ctx,
                &parts.secret,
                &host,
                "/api/message/parselink",
                &json!({ "link": clean_url, "version": 1, "imei": parts.imei }),
                Some(&parts.cookies),
            )
            .await
            {
                let d = v.get("data").cloned().unwrap_or(v);
                let has_title = d
                    .get("title")
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.trim().is_empty());
                let has_desc = d
                    .get("description")
                    .or_else(|| d.get("desc"))
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.trim().is_empty());
                if has_title || has_desc {
                    return Ok(d);
                }
                parsed_data = Some(d);
            }
        }
        if let Some(og) = self.fetch_link_og_fallback(clean_url).await {
            return Ok(og);
        }
        parsed_data.ok_or_else(|| "không lấy được thông tin liên kết".to_string())
    }

    async fn fetch_link_og_fallback(&self, url: &str) -> Option<Value> {
        let parsed = url::Url::parse(url).ok()?;
        if !matches!(parsed.scheme(), "https" | "http") {
            return None;
        }
        let host = parsed.host_str()?.to_string();
        if host.eq_ignore_ascii_case("localhost")
            || host.starts_with("127.")
            || host.starts_with("10.")
            || host.starts_with("192.168.")
            || host == "::1"
        {
            return None;
        }
        // Link tải tệp trực tiếp (PDF/Office/Zip/Media...): giải mã tên tệp đẹp ngay lập tức.
        if let Some(seg) = parsed.path_segments().and_then(|s| s.last()) {
            let low = seg.to_ascii_lowercase();
            let file_exts = [
                ".pdf", ".doc", ".docx", ".xls", ".xlsx", ".ppt", ".pptx", ".zip", ".rar", ".7z",
                ".csv", ".txt", ".apk", ".dmg", ".exe", ".deb", ".AppImage",
            ];
            if file_exts.iter().any(|ext| low.ends_with(&ext.to_ascii_lowercase())) {
                let decoded = urlencoding_decode_lossy(seg);
                if !decoded.is_empty() {
                    let ext_label = decoded
                        .rsplit('.')
                        .next()
                        .unwrap_or("")
                        .to_ascii_uppercase();
                    return Some(json!({
                        "title": decoded,
                        "description": format!("Tệp đính kèm ({ext_label})"),
                        "host": host,
                        "url": url,
                    }));
                }
            }
        }
        let client = self.http_client().ok()?;
        let resp = client
            .get(url)
            .timeout(std::time::Duration::from_secs(4))
            .header(
                reqwest::header::USER_AGENT,
                "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0.0.0 Safari/537.36",
            )
            .header(reqwest::header::ACCEPT, "text/html,application/xhtml+xml;q=0.9,*/*;q=0.1")
            .send()
            .await
            .ok()?;
        if !resp.status().is_success() {
            return None;
        }
        let ctype = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();
        if !ctype.contains("text/html") && !ctype.contains("xhtml") {
            return None;
        }
        let bytes = resp.bytes().await.ok()?;
        let cap = bytes.len().min(65_536);
        let html = String::from_utf8_lossy(&bytes[..cap]);
        let og_title = extract_html_meta(&html, "og:title")
            .or_else(|| extract_html_meta(&html, "twitter:title"))
            .or_else(|| extract_html_title_tag(&html))
            .unwrap_or_default();
        let og_desc = extract_html_meta(&html, "og:description")
            .or_else(|| extract_html_meta(&html, "twitter:description"))
            .or_else(|| extract_html_meta(&html, "description"))
            .unwrap_or_default();
        let og_img = extract_html_meta(&html, "og:image")
            .or_else(|| extract_html_meta(&html, "twitter:image"))
            .unwrap_or_default();
        if og_title.is_empty() && og_desc.is_empty() {
            return None;
        }
        Some(json!({
            "title": og_title,
            "description": og_desc,
            "image": og_img,
            "host": host,
            "url": url,
        }))
    }

    /// Đăng xuất phía máy chủ Zalo (`POST https://wpa.chat.zalo.me/api/v2/login/logOut`, 12743).
    pub async fn logout_server(&self) -> Result<Value, String> {
        let parts = self.session_parts()?;
        let mut ctx: Context = parts.ctx;
        ctx.api_type = PC_API_TYPE;
        ctx.api_version = PC_API_VERSION;
        let now_s = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        zalo_core::api::pc_post(
            &ctx,
            &parts.secret,
            "https://wpa.chat.zalo.me",
            "/api/v2/login/logOut",
            &json!({
                "time": now_s,
                "imei": parts.imei,
                "computer_name": "Zalux Linux",
                "language": "vi",
            }),
            Some(&parts.cookies),
        )
        .await
        .map_err(|e| e.to_string())
    }

    /// Board version hiện tại của hội thoại 1-1 (`friendboard/list`).
    pub async fn friendboard_version(&self, thread_id: &str) -> Result<i64, String> {
        let parts = self.session_parts()?;
        let mut ctx: Context = parts.ctx;
        ctx.api_type = PC_API_TYPE;
        ctx.api_version = PC_API_VERSION;
        let v = zalo_core::api::pc_get_with_cookies(
            &ctx,
            &parts.secret,
            "https://friendboard-wpa.chat.zalo.me",
            "/api/friendboard/list",
            &json!({"conversationId": thread_id, "version": 0}),
            Some(&parts.cookies),
        )
        .await
        .map_err(|e| e.to_string())?;
        Ok(v.pointer("/data/version")
            .and_then(Value::as_i64)
            .unwrap_or(0))
    }

    /// Đánh dấu / bỏ đánh dấu tin — LOCAL-ONLY (xem `Db::toggle_starred`).
    pub fn toggle_star(
        &self,
        thread_id: &str,
        ts: i64,
        text: &str,
    ) -> Result<Value, String> {
        if thread_id.is_empty() {
            return Err("thiếu tham số threadId".to_string());
        }
        if text.is_empty() {
            return Err("thiếu tham số text".to_string());
        }
        match self.db.toggle_starred(thread_id, ts, text) {
            Some(true) => Ok(json!({"ok": true, "starred": true})),
            Some(false) => Ok(json!({"ok": true, "starred": false})),
            None => Err("không tìm thấy tin trong DB local".to_string()),
        }
    }

    /// Tạo nhắc hẹn (menu "Tạo nhắc hẹn"). 1-1: `board/oneone/create`,
    /// nhóm: `board/topic/createv2`. Trả về gồm reminderId để xoá sau.
    pub async fn reminder_create(
        &self,
        thread_id: &str,
        title: &str,
        start_ms: i64,
        emoji: &str,
    ) -> Result<Value, String> {
        if thread_id.is_empty() {
            return Err("thiếu tham số threadId".to_string());
        }
        if title.is_empty() {
            return Err("thiếu tham số title".to_string());
        }
        let parts = self.session_parts()?;
        let mut ctx: Context = parts.ctx;
        ctx.api_type = PC_API_TYPE;
        ctx.api_version = PC_API_VERSION;
        let imei = ctx.imei.clone().unwrap_or_default();
        let uid = ctx.uid.clone().unwrap_or_default();
        let start = if start_ms > 0 { start_ms } else { now_millis() };
        let emo = if emoji.is_empty() { "⏰" } else { emoji };
        let host = zalo_core::api::resolve_host(&self.service_map_value(), &["group_board"])
            .unwrap_or_else(|| "https://groupboard-wpa.chat.zalo.me".to_string());
        let (path, payload) = if self.is_group(thread_id) {
            (
                "/api/board/topic/createv2",
                json!({
                    "grid": thread_id, "type": 0, "color": -16245706, "emoji": emo,
                    "startTime": start, "duration": -1,
                    "params": serde_json::to_string(&json!({"title": title})).unwrap_or_default(),
                    "repeat": 0, "src": 1, "imei": imei, "pinAct": 0,
                }),
            )
        } else {
            (
                "/api/board/oneone/create",
                json!({
                    "objectData": serde_json::to_string(&json!({
                        "toUid": thread_id, "type": 0, "color": -16245706, "emoji": emo,
                        "startTime": start, "duration": -1,
                        "params": { "title": title }, "needPin": false, "repeat": 0,
                        "creatorUid": uid, "src": 1,
                    }))
                    .unwrap_or_default(),
                    "imei": imei,
                }),
            )
        };
        zalo_core::api::pc_post(&ctx, &parts.secret, &host, path, &payload, Some(&parts.cookies))
            .await
            .map_err(|e| e.to_string())
    }

    /// Xoá nhắc hẹn đã tạo (dọn sau probe / menu sau này).
    pub async fn reminder_remove(
        &self,
        thread_id: &str,
        reminder_id: &str,
    ) -> Result<Value, String> {
        if thread_id.is_empty() {
            return Err("thiếu tham số threadId".to_string());
        }
        if reminder_id.is_empty() {
            return Err("thiếu tham số reminderId".to_string());
        }
        let parts = self.session_parts()?;
        let mut ctx: Context = parts.ctx;
        ctx.api_type = PC_API_TYPE;
        ctx.api_version = PC_API_VERSION;
        let imei = ctx.imei.clone().unwrap_or_default();
        let host = zalo_core::api::resolve_host(&self.service_map_value(), &["group_board"])
            .unwrap_or_else(|| "https://groupboard-wpa.chat.zalo.me".to_string());
        let (path, payload) = if self.is_group(thread_id) {
            (
                "/api/board/topic/remove",
                json!({"grid": thread_id, "topicId": reminder_id, "imei": imei}),
            )
        } else {
            (
                "/api/board/oneone/remove",
                json!({"uid": thread_id, "reminderId": reminder_id}),
            )
        };
        zalo_core::api::pc_post(&ctx, &parts.secret, &host, path, &payload, Some(&parts.cookies))
            .await
            .map_err(|e| e.to_string())
    }

    /// Dò endpoint (dev only, gate `ZALO_SIDECAR_DEBUG=1` ở dispatch):
    /// POST/GET thô tuỳ ý qua session hiện tại. Không dùng cho prod.
    pub async fn debug_raw(
        &self,
        host_key: &str,
        path: &str,
        method: &str,
        payload: &Value,
    ) -> Result<Value, String> {
        let parts = self.session_parts()?;
        let mut ctx: Context = parts.ctx;
        ctx.api_type = PC_API_TYPE;
        ctx.api_version = PC_API_VERSION;
        let keys: Vec<&str> = host_key.split(',').collect();
        let host = if host_key == "login" {
            "https://wpa.chat.zalo.me".to_string()
        } else if host_key.starts_with("http") {
            host_key.to_string()
        } else {
            zalo_core::api::resolve_host(&self.service_map_value(), &keys)
                .ok_or_else(|| format!("không có host cho key {host_key}"))?
        };
        if method == "GET" {
            zalo_core::api::pc_get_with_cookies(&ctx, &parts.secret, &host, path, payload, Some(&parts.cookies))
                .await
                .map_err(|e| e.to_string())
        } else {
            zalo_core::api::pc_post(&ctx, &parts.secret, &host, path, payload, Some(&parts.cookies))
                .await
                .map_err(|e| e.to_string())
        }
    }

    /// Giải `params` (b64url AES) của request web đã bắt được bằng secret session
    /// hiện tại — dev only, gate `ZALO_SIDECAR_DEBUG=1` ở dispatch.
    pub fn debug_decode(&self, data: &str) -> Result<Value, String> {
        let parts = self.session_parts()?;
        let plain = zalo_core::crypto::decode_aes_secret(&parts.secret, data)
            .map_err(|e| e.to_string())?;
        match serde_json::from_str::<Value>(&plain) {
            Ok(v) => Ok(v),
            Err(_) => Ok(json!({ "plain": plain })),
        }
    }
    pub async fn reminder_list(&self, thread_id: &str) -> Result<Value, String> {
        if thread_id.is_empty() {
            return Err("thiếu tham số threadId".to_string());
        }
        let parts = self.session_parts()?;
        let mut ctx: Context = parts.ctx;
        ctx.api_type = PC_API_TYPE;
        ctx.api_version = PC_API_VERSION;
        let imei = ctx.imei.clone().unwrap_or_default();
        let host = zalo_core::api::resolve_host(&self.service_map_value(), &["group_board"])
            .unwrap_or_else(|| "https://groupboard-wpa.chat.zalo.me".to_string());
        let (path, payload) = if self.is_group(thread_id) {
            (
                "/api/board/listReminder",
                json!({"objectData": serde_json::to_string(&json!({
                    "group_id": thread_id, "board_type": 1, "page": 1,
                    "count": 20, "last_id": 0, "last_type": 0,
                }))
                .unwrap_or_default(), "imei": imei}),
            )
        } else {
            (
                "/api/board/oneone/list",
                json!({"objectData": serde_json::to_string(&json!({
                    "uid": thread_id, "board_type": 1, "page": 1,
                    "count": 20, "last_id": 0, "last_type": 0,
                }))
                .unwrap_or_default()}),
            )
        };
        let resp = zalo_core::api::pc_get_with_cookies(
            &ctx,
            &parts.secret,
            &host,
            path,
            &payload,
            Some(&parts.cookies),
        )
        .await
        .map_err(|e| e.to_string())?;
        // Nhóm chưa từng có nhắc hẹn: Zalo trả `{"error_code":-1,"data":"[]"}` — chuẩn hoá thành danh sách rỗng hợp lệ.
        if resp.get("error_code").and_then(Value::as_i64) == Some(-1)
            && resp
                .get("data")
                .map(|d| d.as_str() == Some("[]") || d.as_array().is_some_and(Vec::is_empty))
                .unwrap_or(false)
        {
            return Ok(json!({ "error_code": 0, "data": [] }));
        }
        Ok(resp)
    }

    /// Thông tin + thành viên nhóm: ưu tiên `GET /api/group/getgi/v2` (trả đầy đủ
    /// `currentMems[]` kèm tên + avatar thành viên), fallback `POST /api/group/getmg-v2`.
    pub async fn group_info(&self, group_id: &str) -> Result<Value, String> {
        let group_id = normalize_group_id(group_id);
        if group_id.is_empty() {
            return Err("id nhóm trống".to_string());
        }
        let parts = self.session_parts()?;
        let mut ctx: Context = parts.ctx;
        ctx.api_type = PC_API_TYPE;
        ctx.api_version = PC_API_VERSION;
        let host = zalo_core::api::resolve_host(&self.service_map_value(), &["group"])
            .unwrap_or_else(|| "https://tt-group-wpa.chat.zalo.me".to_string());
        let mut used_getmg = false;
        let fetch_getmg = || async {
            let mut grid = serde_json::Map::new();
            grid.insert(group_id.clone(), json!(0));
            let payload = json!({
                "gridVerMap": Value::Object(grid).to_string(),
                "imei": parts.imei,
            });
            zalo_core::api::pc_post(
                &ctx,
                &parts.secret,
                &host,
                "/api/group/getmg-v2",
                &payload,
                Some(&parts.cookies),
            )
            .await
            .map_err(|e| e.to_string())
        };
        let has_valid_gi = |v: &Value| -> bool {
            let ec = v.get("error_code").and_then(Value::as_i64).unwrap_or(0);
            if ec != 0 {
                return false;
            }
            v.pointer("/data/gridInfoMap")
                .and_then(Value::as_object)
                .is_some_and(|m| !m.is_empty())
                || v.pointer("/data/groupInfoMap")
                    .and_then(Value::as_object)
                    .is_some_and(|m| !m.is_empty())
                || v.get("data")
                    .and_then(Value::as_object)
                    .is_some_and(|o| {
                        o.get("name").is_some()
                            || o.get("gname").is_some()
                            || o.get("currentMems").is_some()
                            || o.get("memVerList").is_some()
                            || o.get("totalMember").is_some()
                    })
        };
        let mut raw = match zalo_core::api::pc_get_with_cookies(
            &ctx,
            &parts.secret,
            &host,
            "/api/group/getgi/v2",
            &json!({
                "grid": group_id,
                "avatar_size": 120,
                "member_avatar_size": 60,
                "mpage": 1,
                "mcount": 100,
                "imei": parts.imei,
            }),
            Some(&parts.cookies),
        )
        .await
        {
            Ok(v) if has_valid_gi(&v) => v,
            _ => {
                used_getmg = true;
                fetch_getmg().await?
            }
        };
        let mut out = normalize_group_info(&raw, &group_id);
        let mems_empty = out
            .get("members")
            .and_then(Value::as_array)
            .map(|a| a.is_empty())
            .unwrap_or(true);
        let desc_field_present = raw
            .pointer("/data/desc")
            .or_else(|| raw.pointer("/data/gdesc"))
            .or_else(|| raw.pointer("/data/description"))
            .or_else(|| raw.pointer(&format!("/data/gridInfoMap/{group_id}/desc")))
            .or_else(|| raw.pointer(&format!("/data/gridInfoMap/{group_id}/gdesc")))
            .is_some();
        let desc_empty = out
            .get("desc")
            .and_then(Value::as_str)
            .map(|s| s.trim().is_empty())
            .unwrap_or(true);
        let mut mg_raw_extra: Option<Value> = None;
        if (mems_empty || (desc_empty && !desc_field_present)) && !used_getmg {
            if let Ok(mg_raw) = fetch_getmg().await {
                if has_valid_gi(&mg_raw) {
                    let mg_out = normalize_group_info(&mg_raw, &group_id);
                    let mg_has_mems = mg_out
                        .get("members")
                        .and_then(Value::as_array)
                        .is_some_and(|a| !a.is_empty());
                    if (mems_empty && mg_has_mems)
                        || out.get("name").and_then(Value::as_str).unwrap_or("").is_empty()
                    {
                        raw = mg_raw;
                        out = mg_out;
                    } else {
                        // Bổ sung `desc` (và `avatar`/`total` nếu thiếu) từ `getmg-v2` vì `getgi/v2`
                        // thường bỏ trống mô tả nhóm.
                        if desc_empty {
                            if let Some(d) = mg_out
                                .get("desc")
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                            {
                                out["desc"] = json!(d);
                            }
                        }
                        // Giữ thêm payload `getmg-v2` để trích `memVerList`/`memberIds`/`adminIds`
                        // cho các nhóm cộng đồng bật `lockViewMember = 1` (như THÔNG TIN BQT-BQL).
                        mg_raw_extra = Some(mg_raw);
                    }
                }
            }
        }

        // Bổ sung hồ sơ thật cho các thành viên thiếu avatar/tên hoặc từ `memVerList`/`memberIds`/`adminIds`/`creatorId`
        // (khi `getgi/v2` / `getmg-v2` chỉ trả ID hoặc nhóm cộng đồng bật `lockViewMember = 1`).
        let mut missing_uids: Vec<String> = Vec::new();
        let mut known_uids: std::collections::HashSet<String> = std::collections::HashSet::new();
        if let Some(mems) = out.get("members").and_then(Value::as_array) {
            for m in mems {
                let uid = m.get("uid").and_then(Value::as_str).unwrap_or("").trim();
                if uid.is_empty() {
                    continue;
                }
                known_uids.insert(uid.to_string());
                let mname = m.get("name").and_then(Value::as_str).unwrap_or("").trim();
                let mav = m.get("avatar").and_then(Value::as_str).unwrap_or("").trim();
                if mav.is_empty() || mname.is_empty() || mname == uid {
                    missing_uids.push(uid.to_string());
                }
            }
        }
        // Trích thêm UID từ `memVerList`, `memberIds`, `adminIds`, `creatorId` của cả `getgi/v2` lẫn `getmg-v2`.
        if known_uids.len() < 40 {
            let mut push_uid = |raw_u: &str| {
                let uid = raw_u.split('_').next().unwrap_or("").trim();
                if !uid.is_empty()
                    && uid != "0"
                    && !known_uids.contains(uid)
                    && !missing_uids.iter().any(|x| x == uid)
                {
                    missing_uids.push(uid.to_string());
                }
            };
            // Luôn ưu tiên trưởng nhóm + phó nhóm từ `out` trước (kể cả khi `lockViewMember = 1`).
            if let Some(cid) = out.get("creator_id").and_then(Value::as_str) {
                push_uid(cid);
            }
            if let Some(aids) = out.get("admin_ids").and_then(Value::as_array) {
                for v in aids {
                    push_uid(&id_text(Some(v)));
                }
            }
            for src in std::iter::once(&raw).chain(mg_raw_extra.iter()) {
                let info_obj = src
                    .pointer("/data/gridInfoMap")
                    .or_else(|| src.pointer("/data/groupInfoMap"))
                    .or_else(|| src.pointer("/gridInfoMap"))
                    .or_else(|| src.pointer("/groupInfoMap"))
                    .and_then(Value::as_object)
                    .and_then(|m| m.get(&group_id).or_else(|| m.values().next()))
                    .or_else(|| src.get("data"));
                if let Some(o) = info_obj {
                    if let Some(cid) = o.get("creatorId").or_else(|| o.get("creator")) {
                        push_uid(&id_text(Some(cid)));
                    }
                    for arr_key in ["adminIds", "memberIds", "memVerList", "topMember"] {
                        if let Some(arr) = o.get(arr_key).and_then(Value::as_array) {
                            for item in arr.iter().take(100) {
                                push_uid(&id_text(Some(item)));
                            }
                        }
                    }
                }
            }
        }
        if !missing_uids.is_empty() {
            missing_uids.truncate(100);
            let mut hydrated = self.user_profiles_bulk(&missing_uids).await;
            let still_unhydrated: Vec<String> = missing_uids
                .iter()
                .filter(|uid| {
                    hydrated
                        .get(*uid)
                        .map(|prof| {
                            let pname = prof
                                .get("dName")
                                .or_else(|| prof.get("displayName"))
                                .or_else(|| prof.get("zaloName"))
                                .or_else(|| prof.get("name"))
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .unwrap_or("");
                            let pav = prof
                                .get("avatar")
                                .or_else(|| prof.get("avt"))
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .unwrap_or("");
                            pname.is_empty() || pname == uid.as_str() || pav.is_empty()
                        })
                        .unwrap_or(true)
                })
                .cloned()
                .collect();
            if !still_unhydrated.is_empty() {
                let grp_hydrated = self.group_member_profiles_bulk(&still_unhydrated).await;
                for (k, v) in grp_hydrated {
                    hydrated.entry(k).or_insert(v);
                }
            }
            let local_names = self.db.user_names();
            if !hydrated.is_empty() || !local_names.is_empty() {
                let creator_id = out
                    .get("creator_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let admin_ids: Vec<String> = out
                    .get("admin_ids")
                    .and_then(Value::as_array)
                    .map(|a| {
                        a.iter()
                            .filter_map(Value::as_str)
                            .map(str::to_string)
                            .collect()
                    })
                    .unwrap_or_default();
                if let Some(mems) = out.get_mut("members").and_then(Value::as_array_mut) {
                    let mut present: std::collections::HashSet<String> =
                        std::collections::HashSet::new();
                    for m in mems.iter_mut() {
                        let uid = m
                            .get("uid")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        present.insert(uid.clone());
                        if let Some(prof) = hydrated.get(&uid) {
                            let pname = prof
                                .get("dName")
                                .or_else(|| prof.get("displayName"))
                                .or_else(|| prof.get("zaloName"))
                                .or_else(|| prof.get("name"))
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .unwrap_or("");
                            let pav = clean_media_url(
                                prof.get("avatar")
                                    .or_else(|| prof.get("avt"))
                                    .and_then(Value::as_str)
                                    .unwrap_or(""),
                            );
                            let pgid = prof
                                .get("globalId")
                                .or_else(|| prof.get("global_id"))
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            if let Some(obj) = m.as_object_mut() {
                                let cur_n = obj.get("name").and_then(Value::as_str).unwrap_or("");
                                if !pname.is_empty() && (cur_n.is_empty() || cur_n == uid) {
                                    obj.insert("name".to_string(), json!(pname));
                                }
                                let cur_av =
                                    obj.get("avatar").and_then(Value::as_str).unwrap_or("");
                                if !pav.is_empty() && cur_av.is_empty() {
                                    obj.insert("avatar".to_string(), json!(pav));
                                }
                                let cur_g =
                                    obj.get("global").and_then(Value::as_str).unwrap_or("");
                                if !pgid.is_empty() && cur_g.is_empty() {
                                    obj.insert("global".to_string(), json!(pgid));
                                }
                            }
                        }
                        if let Some(obj) = m.as_object_mut() {
                            let cur_n = obj
                                .get("name")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .trim()
                                .to_string();
                            if cur_n.is_empty() || cur_n == uid {
                                if let Some(ln) = local_names
                                    .get(&uid)
                                    .map(|s| s.trim())
                                    .filter(|s| !s.is_empty() && *s != uid)
                                {
                                    obj.insert("name".to_string(), json!(ln));
                                }
                            }
                        }
                    }
                    for uid in &missing_uids {
                        if present.contains(uid) {
                            continue;
                        }
                        if let Some(prof) = hydrated.get(uid) {
                            let pname = prof
                                .get("dName")
                                .or_else(|| prof.get("displayName"))
                                .or_else(|| prof.get("zaloName"))
                                .or_else(|| prof.get("name"))
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .unwrap_or(uid.as_str());
                            let pav = clean_media_url(
                                prof.get("avatar")
                                    .or_else(|| prof.get("avt"))
                                    .and_then(Value::as_str)
                                    .unwrap_or(""),
                            );
                            let pgid = prof
                                .get("globalId")
                                .or_else(|| prof.get("global_id"))
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            let admin =
                                admin_ids.iter().any(|a| a == uid) || creator_id == *uid;
                            mems.push(json!({
                                "uid": uid,
                                "name": pname,
                                "avatar": pav,
                                "global": pgid,
                                "admin": admin,
                            }));
                            present.insert(uid.clone());
                        } else if let Some(ln) = local_names
                            .get(uid)
                            .map(|s| s.trim())
                            .filter(|s| !s.is_empty() && *s != uid.as_str())
                        {
                            let admin =
                                admin_ids.iter().any(|a| a == uid) || creator_id == *uid;
                            mems.push(json!({
                                "uid": uid,
                                "name": ln,
                                "avatar": "",
                                "global": "",
                                "admin": admin,
                            }));
                            present.insert(uid.clone());
                        }
                    }
                }
                // Cập nhật lại `member_avatars` (tối đa 4 avatar khác rỗng) sau khi đã hydrate.
                let mut refreshed_avs: Vec<String> = Vec::new();
                if let Some(mems) = out.get("members").and_then(Value::as_array) {
                    for m in mems {
                        let av = clean_media_url(
                            m.get("avatar").and_then(Value::as_str).unwrap_or(""),
                        );
                        if !av.is_empty() && !refreshed_avs.iter().any(|x| x == &av) {
                            refreshed_avs.push(av);
                            if refreshed_avs.len() >= 4 {
                                break;
                            }
                        }
                    }
                }
                if !refreshed_avs.is_empty() {
                    if let Some(obj) = out.as_object_mut() {
                        obj.insert("member_avatars".to_string(), json!(refreshed_avs));
                    }
                }
            }
        }
        let gname = out.get("name").and_then(Value::as_str).unwrap_or("");
        let gavatar = out.get("avatar").and_then(Value::as_str).unwrap_or("");
        let gtotal = out.get("total").and_then(Value::as_i64).unwrap_or(0);
        if let Some(ggid) = out
            .get("global")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty() && *s != group_id)
        {
            self.db.migrate_global_ids(
                &[(ggid.to_string(), group_id.clone(), gname.to_string())],
                "",
            );
        }
        if let Some(mems) = out.get("members").and_then(Value::as_array) {
            let mut pairs: Vec<(String, String)> = Vec::new();
            for m in mems {
                let uid = m.get("uid").and_then(Value::as_str).unwrap_or("");
                let mname = m.get("name").and_then(Value::as_str).unwrap_or("");
                let mgid = m.get("global").and_then(Value::as_str).unwrap_or("");
                if !uid.is_empty() && !mname.is_empty() && mname != uid {
                    pairs.push((uid.to_string(), mname.to_string()));
                    if !mgid.is_empty() && mgid != uid {
                        pairs.push((mgid.to_string(), mname.to_string()));
                    }
                }
            }
            if !pairs.is_empty() {
                let _ = self.db.resolve_sender_names(&pairs);
            }
        }
        self.db.remember_group(&group_id, gname, gavatar, gtotal);
        let mem_avs: Vec<String> = out
            .get("member_avatars")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        if !mem_avs.is_empty() {
            self.db.set_group_avatars(&group_id, &mem_avs);
        }
        Ok(out)
    }

    /// Thông tin NHIỀU nhóm trong MỘT lượt `getmg-v2`
    /// (`gridVerMap: {"<grid>":0, ...}`, chunk ≤ 50 id) — dùng để backfill
    /// tên/avatar/sĩ số nhóm thiếu tên. Mỗi kết quả persist vào registry.
    pub async fn group_infos_bulk(&self, ids: &[String]) -> Vec<Value> {
        let ids: Vec<String> = ids
            .iter()
            .map(|s| normalize_group_id(s))
            .filter(|s| !s.is_empty())
            .collect();
        if ids.is_empty() {
            return Vec::new();
        }
        let parts = match self.session_parts() {
            Ok(p) => p,
            Err(_) => return Vec::new(),
        };
        let mut ctx: Context = parts.ctx;
        ctx.api_type = PC_API_TYPE;
        ctx.api_version = PC_API_VERSION;
        let host = zalo_core::api::resolve_host(&self.service_map_value(), &["group"])
            .unwrap_or_else(|| "https://tt-group-wpa.chat.zalo.me".to_string());
        let mut out = Vec::new();
        for chunk in ids.chunks(50) {
            let mut grid = serde_json::Map::new();
            for id in chunk {
                grid.insert(id.clone(), json!(0));
            }
            let payload = json!({
                "gridVerMap": Value::Object(grid).to_string(),
                "imei": parts.imei,
            });
            let Ok(raw) = zalo_core::api::pc_post(
                &ctx,
                &parts.secret,
                &host,
                "/api/group/getmg-v2",
                &payload,
                Some(&parts.cookies),
            )
            .await
            else {
                continue;
            };
            let map = normalize_group_info_map(&raw);
            for id in chunk {
                let Some(info) = map.get(id.as_str()) else {
                    continue;
                };
                if info.is_null() {
                    continue;
                }
                let name = info.get("name").and_then(Value::as_str).unwrap_or("");
                let avatar = info.get("avatar").and_then(Value::as_str).unwrap_or("");
                let total = info.get("total").and_then(Value::as_i64).unwrap_or(0);
                if let Some(ggid) = info
                    .get("global")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty() && *s != id)
                {
                    self.db
                        .migrate_global_ids(&[(ggid.to_string(), id.clone(), name.to_string())], "");
                }
                let mem_avs: Vec<String> = info
                    .get("member_avatars")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .map(str::to_string)
                            .collect()
                    })
                    .unwrap_or_default();
                if name.is_empty() && avatar.is_empty() && total <= 0 && mem_avs.is_empty() {
                    continue;
                }
                self.db.remember_group(id, name, avatar, total);
                if !mem_avs.is_empty() {
                    self.db.set_group_avatars(id, &mem_avs);
                }
                out.push(json!({
                    "id": id,
                    "name": name,
                    "avatar": avatar,
                    "total": total,
                    "memberAvatars": mem_avs,
                }));
            }
        }
        out
    }

    /// Trang cá nhân của mình (`social/profile/me-v2`): tên + avatar hiển thị
    /// ở rail/self card. Trả shape phẳng `{uid,global,name,avatar,status}`,
    /// lỗi → Err (UI giữ fallback chữ cái đầu, không tự chế dữ liệu).
    pub async fn own_profile(&self) -> Result<Value, String> {
        let parts = self.session_parts()?;
        let mut ctx: Context = parts.ctx;
        ctx.api_type = PC_API_TYPE;
        ctx.api_version = PC_API_VERSION;
        let host = zalo_core::api::resolve_host(&self.service_map_value(), &["profile"])
            .unwrap_or_else(|| "https://tt-profile-wpa.chat.zalo.me".to_string());
        let raw = zalo_core::api::pc_get_with_cookies(
            &ctx,
            &parts.secret,
            &host,
            "/api/social/profile/me-v2",
            &json!({"avatar_size": 240, "imei": parts.imei}),
            Some(&parts.cookies),
        )
        .await
        .map_err(|e| e.to_string())?;
        let uid = ctx.uid.clone().unwrap_or_default();
        let mut out = normalize_own_profile(&raw, &uid);
        // Lưu ảnh gốc nét cao từ `/api/social/profile/avatar` vào `full_avatar` (dùng khi bấm phóng to),
        // giữ nguyên `avatar` vuông đã cắt chuẩn của Zalo (`s240-ava-talk`) để hiển thị đúng khung tròn;
        // chỉ dùng `full_avatar` làm fallback nếu `me-v2` chưa trả `avatar`.
        if !uid.is_empty() {
            if let Ok(full_av) = self.full_avatar_url(&uid).await {
                if !full_av.is_empty() {
                    if let Some(obj) = out.as_object_mut() {
                        let has_cropped = obj
                            .get("avatar")
                            .and_then(|v| v.as_str())
                            .is_some_and(|s| !s.trim().is_empty() && !s.trim().ends_with("/default"));
                        if !has_cropped {
                            obj.insert("avatar".into(), Value::String(full_av.clone()));
                        }
                        obj.insert("full_avatar".into(), Value::String(full_av));
                    }
                }
            }
        }
        Ok(out)
    }

    /// Nguồn dữ liệu duy nhất (singleflight + TTL 30s) cho `/api/social/friend/getfriends`.
    /// Dùng chung cho `threads()`, `friends_list()`, `friend_global_ids()` và `sync` để
    /// đồng bộ xuyên suốt và tránh spam rate-limit của máy chủ Zalo.
    pub(crate) async fn fetch_friends_raw(&self, force: bool) -> Result<Vec<Value>, String> {
        const TTL: std::time::Duration = std::time::Duration::from_secs(30);
        if !force {
            if let Ok(g) = self.friends_raw_cache.lock() {
                if let Some((at, list)) = g.as_ref() {
                    if at.elapsed() < TTL {
                        return Ok(list.clone());
                    }
                }
            }
        }
        let _guard = self.friends_fetch_lock.lock().await;
        if !force {
            if let Ok(g) = self.friends_raw_cache.lock() {
                if let Some((at, list)) = g.as_ref() {
                    if at.elapsed() < TTL {
                        return Ok(list.clone());
                    }
                }
            }
        }

        let parts = self.session_parts()?;
        let guard = self.session_guard_for_uid(parts.uid.clone());
        let mut ctx: Context = parts.ctx;
        ctx.api_type = PC_API_TYPE;
        ctx.api_version = PC_API_VERSION;
        let host = zalo_core::api::resolve_host(&self.service_map_value(), &["profile"])
            .unwrap_or_else(|| "https://tt-profile-wpa.chat.zalo.me".to_string());

        let mut all = Vec::new();
        let mut seen = std::collections::HashSet::<String>::new();
        for page in 1..=5u32 {
            // Tham số truy vấn danh bạ đầy đủ (`count: 20000, incInvalid: 1, actiontime: 0`):
            // lấy trọn danh bạ trong đúng 1 HTTP round-trip thay vì phân trang dày đặc.
            let payload = json!({
                "incInvalid": 1,
                "page": page,
                "count": 20000,
                "avatar_size": 120,
                "actiontime": 0,
                "imei": parts.imei,
            });
            let v = match zalo_core::api::pc_get_with_cookies(
                &ctx,
                &parts.secret,
                &host,
                "/api/social/friend/getfriends",
                &payload,
                Some(&parts.cookies),
            )
            .await
            {
                Ok(v) => v,
                Err(e) if page == 1 => {
                    // Dự phòng cache cũ nếu máy chủ tạm bận (429/timeout) để UI không bị vỡ trắng.
                    if self.check_session_guard(&guard) {
                        if let Ok(g) = self.friends_raw_cache.lock() {
                            if let Some((_, stale)) = g.as_ref() {
                                return Ok(stale.clone());
                            }
                        }
                    }
                    return Err(e.to_string());
                }
                Err(_) => break,
            };
            let Some(arr) = v.get("data").and_then(Value::as_array) else {
                break;
            };
            if arr.is_empty() {
                break;
            }
            for item in arr {
                let uid = id_text(item.get("userId").or_else(|| item.get("uid")));
                if !uid.is_empty() && seen.insert(uid) {
                    all.push(item.clone());
                }
            }
            if arr.len() < 20000 {
                break;
            }
        }
        if !self.check_session_guard(&guard) {
            return Err("phiên đã thay đổi".into());
        }
        if let Ok(mut g) = self.friends_raw_cache.lock() {
            *g = Some((std::time::Instant::now(), all.clone()));
        }
        Ok(all)
    }

    /// Bản đồ uid ngắn → uid dài (globalId) từ danh sách bạn dùng chung, dùng cho `12433 partners`.
    pub async fn friend_global_ids(&self) -> std::collections::HashMap<String, String> {
        let mut out = std::collections::HashMap::new();
        let Ok(arr) = self.fetch_friends_raw(false).await else {
            return out;
        };
        for f in &arr {
            let uid = f.get("userId").and_then(|x| x.as_str()).unwrap_or("");
            let gid = f.get("globalId").and_then(|x| x.as_str()).unwrap_or("");
            if !uid.is_empty() && !gid.is_empty() {
                out.insert(uid.to_string(), gid.to_string());
            }
        }
        out
    }

    /// Đổi tên nhóm (`group/updateinfo`). Thành công thì persist registry:
    /// getlg/v3 có thể trả tên cũ tới vài lượt refresh sau.
    pub async fn rename_group(&self, group_id: &str, name: &str) -> Result<Value, String> {
        self.update_group_info(group_id, name, None).await
    }

    /// Cập nhật tên và/hoặc mô tả nhóm (`POST /api/group/updateinfo`).
    pub async fn update_group_info(
        &self,
        group_id: &str,
        name: &str,
        desc: Option<&str>,
    ) -> Result<Value, String> {
        let group_id = normalize_group_id(group_id);
        let name = name.trim();
        if group_id.is_empty() || name.is_empty() {
            return Err("Thiếu id/tên nhóm".to_string());
        }
        let parts = self.session_parts()?;
        let mut ctx: Context = parts.ctx;
        ctx.api_type = PC_API_TYPE;
        ctx.api_version = PC_API_VERSION;
        let host = zalo_core::api::resolve_host(&self.service_map_value(), &["group"])
            .unwrap_or_else(|| "https://tt-group-wpa.chat.zalo.me".to_string());
        let mut payload = json!({ "grid": group_id, "gname": name, "imei": parts.imei });
        if let Some(d) = desc {
            payload["gdesc"] = json!(d.trim());
        }
        let out = zalo_core::api::pc_post(
            &ctx,
            &parts.secret,
            &host,
            "/api/group/updateinfo",
            &payload,
            Some(&parts.cookies),
        )
        .await
        .map_err(|e| e.to_string())?;
        check_zalo_ec(&out, "Cập nhật thông tin nhóm")?;
        self.db.remember_group(&group_id, name, "", 0);
        Ok(out)
    }

    // -----------------------------------------------------------------------
    // Hồ sơ người dùng / Cá nhân / Giải mã globalId (`tt-profile-wpa`)
    // -----------------------------------------------------------------------

    /// Giải mã danh sách `globalId` 32 ký tự sang `uid` số qua `GET /api/gid/decrypt`
    /// (`globalUids` là JSON-stringified array, trả `data.data = { "<gid>": "<uid>" }`).
    pub async fn decrypt_global_ids(
        &self,
        gids: &[String],
    ) -> std::collections::HashMap<String, String> {
        let mut out = std::collections::HashMap::new();
        let mut clean: Vec<String> = Vec::new();
        for s in gids {
            let trimmed = s.trim();
            if looks_like_global_id(trimmed) && !clean.iter().any(|x| x == trimmed) {
                clean.push(trimmed.to_string());
            }
        }
        if clean.is_empty() {
            return out;
        }
        let Ok(parts) = self.session_parts() else {
            return out;
        };
        let mut ctx: Context = parts.ctx;
        ctx.api_type = PC_API_TYPE;
        ctx.api_version = PC_API_VERSION;
        let host = zalo_core::api::resolve_host(&self.service_map_value(), &["profile"])
            .unwrap_or_else(|| "https://tt-profile-wpa.chat.zalo.me".to_string());

        for chunk in clean.chunks(50) {
            let Ok(encoded) = serde_json::to_string(chunk) else {
                continue;
            };
            let Ok(raw) = zalo_core::api::pc_get_with_cookies(
                &ctx,
                &parts.secret,
                &host,
                "/api/gid/decrypt",
                &json!({"globalUids": encoded}),
                Some(&parts.cookies),
            )
            .await
            else {
                continue;
            };
            let map = raw
                .pointer("/data/data")
                .or_else(|| raw.get("data"))
                .and_then(Value::as_object);
            if let Some(map) = map {
                for (gid, v) in map {
                    let uid = id_text(Some(v));
                    if !gid.is_empty() && !uid.is_empty() && uid != "0" {
                        out.insert(gid.clone(), uid);
                    }
                }
            }
        }
        out
    }

    /// UID hội thoại Cloud / My Documents (`send2me_id`) của tài khoản hiện tại.
    pub fn send2me_id(&self) -> Option<String> {
        self.db
            .setting("send2me_id")
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                self.db
                    .conversations()
                    .into_iter()
                    .find(|r| r.conv_type == "cloud" && !r.id.trim().is_empty())
                    .map(|r| r.id)
            })
    }

    /// Tải hồ sơ nhiều người dùng qua `POST /api/social/friend/getprofiles/v2`
    /// (`friend_pversion_map: ["<uid>_0", ...]`, chunk ≤ 50). Nếu nhận vào `globalId`
    /// 32 ký tự thì tự giải mã qua `decrypt_global_ids` trước.
    pub async fn user_profiles_bulk(
        &self,
        uids: &[String],
    ) -> std::collections::HashMap<String, Value> {
        let mut out = std::collections::HashMap::new();
        let mut clean: Vec<String> = Vec::new();
        let mut gids: Vec<String> = Vec::new();
        for s in uids {
            let trimmed = s.trim();
            if trimmed.is_empty() || trimmed == "0" {
                continue;
            }
            if looks_like_global_id(trimmed) {
                if !gids.iter().any(|x| x == trimmed) {
                    gids.push(trimmed.to_string());
                }
            } else if !clean.iter().any(|x| x == trimmed) {
                clean.push(trimmed.to_string());
            }
        }
        let gid_to_uid = if gids.is_empty() {
            std::collections::HashMap::new()
        } else {
            let dec = self.decrypt_global_ids(&gids).await;
            for uid in dec.values() {
                if !clean.iter().any(|x| x == uid) {
                    clean.push(uid.clone());
                }
            }
            dec
        };
        if clean.is_empty() {
            return out;
        }
        let Ok(parts) = self.session_parts() else {
            return out;
        };
        let guard = self.session_guard_for_uid(parts.uid.clone());
        let mut ctx: Context = parts.ctx;
        ctx.api_type = PC_API_TYPE;
        ctx.api_version = PC_API_VERSION;
        let host = zalo_core::api::resolve_host(&self.service_map_value(), &["profile"])
            .unwrap_or_else(|| "https://tt-profile-wpa.chat.zalo.me".to_string());

        let mut send2me_id_found: Option<String> = None;
        let mut db_ops: Vec<FriendDbEntry> = Vec::new();
        for chunk in clean.chunks(50) {
            let pver: Vec<String> = chunk.iter().map(|id| format!("{id}_0")).collect();
            let payload = json!({
                "phonebook_version": 0,
                "friend_pversion_map": pver,
                "avatar_size": 240,
                "language": "vi",
                "show_online_status": 1,
                "imei": parts.imei,
            });
            let Ok(raw) = zalo_core::api::pc_post(
                &ctx,
                &parts.secret,
                &host,
                "/api/social/friend/getprofiles/v2",
                &payload,
                Some(&parts.cookies),
            )
            .await
            else {
                continue;
            };
            if !self.check_session_guard(&guard) {
                return out;
            }
            let containers = [
                raw.pointer("/data/changed_profiles"),
                raw.pointer("/data/unchanged_profiles"),
                raw.get("data"),
            ];
            for cont in containers.into_iter().flatten() {
                if let Some(map) = cont.as_object() {
                    for (k, v) in map {
                        let Some(obj) = v.as_object() else { continue };
                        let uid = id_text(obj.get("userId").or_else(|| obj.get("uid")));
                        let key_uid = k.split('_').next().unwrap_or(k).to_string();
                        let uid = if uid.is_empty() { key_uid } else { uid };
                        if uid.is_empty() {
                            continue;
                        }
                        let norm = normalize_user_profile(v, &uid);
                        let name = norm.get("name").and_then(Value::as_str).unwrap_or("");
                        let avatar = norm.get("avatar").and_then(Value::as_str).unwrap_or("");
                        let is_cloud = norm.get("cloud").and_then(Value::as_bool).unwrap_or(false);
                        let is_oa = norm.get("oa").and_then(Value::as_bool).unwrap_or(false);
                        if is_cloud {
                            send2me_id_found = Some(uid.clone());
                        }
                        if !name.is_empty() && name != uid {
                            let mode = if self.is_group(&uid) {
                                // Không bao giờ để hồ sơ cá nhân ghi đè lên hội thoại nhóm có ID số trùng.
                                FriendConvMode::None
                            } else if is_cloud {
                                FriendConvMode::Cloud
                            } else if is_oa {
                                FriendConvMode::Oa
                            } else {
                                // Không chèn hàng trăm thành viên nhóm (chưa từng nhắn 1-1)
                                // thành hội thoại rỗng trong bảng `conversations`.
                                FriendConvMode::ExistingUser
                            };
                            db_ops.push(FriendDbEntry {
                                uid: uid.clone(),
                                name: name.to_string(),
                                avatar: avatar.to_string(),
                                mode,
                            });
                        }
                        out.insert(uid, norm);
                    }
                }
            }
        }
        if (send2me_id_found.is_some() || !db_ops.is_empty()) && self.check_session_guard(&guard) {
            batch_persist_friend_identities(&self.db, send2me_id_found.as_deref(), &db_ops);
        }
        for (gid, uid) in gid_to_uid {
            if let Some(norm) = out.get(&uid).cloned() {
                out.insert(gid, norm);
            }
        }
        out
    }

    /// Tải hồ sơ thành viên nhóm ngoài danh bạ qua chuỗi 2 endpoint:
    /// 1) `POST {profile}/api/social/group/members` (cmd `12030`, `friend_pversion_map: ["<uid>_0"]`)
    /// 2) Fallback `POST {profile}/api/social/friend/getminiprofiles` (cmd `12134`, `friend_ids: [...]`).
    pub async fn group_member_profiles_bulk(
        &self,
        uids: &[String],
    ) -> std::collections::HashMap<String, Value> {
        let mut out = std::collections::HashMap::new();
        let mut clean: Vec<String> = Vec::new();
        let mut gids: Vec<String> = Vec::new();
        for s in uids {
            let trimmed = s.trim();
            if trimmed.is_empty() || trimmed == "0" {
                continue;
            }
            if looks_like_global_id(trimmed) {
                if !gids.iter().any(|x| x == trimmed) {
                    gids.push(trimmed.to_string());
                }
            } else if !clean.iter().any(|x| x == trimmed) {
                clean.push(trimmed.to_string());
            }
        }
        let gid_to_uid = if gids.is_empty() {
            std::collections::HashMap::new()
        } else {
            let dec = self.decrypt_global_ids(&gids).await;
            for uid in dec.values() {
                if !uid.is_empty() && uid != "0" && !clean.iter().any(|x| x == uid) {
                    clean.push(uid.clone());
                }
            }
            dec
        };
        if clean.is_empty() {
            return out;
        }
        let Ok(parts) = self.session_parts() else {
            return out;
        };
        let guard = self.session_guard_for_uid(parts.uid.clone());
        let mut ctx: Context = parts.ctx;
        ctx.api_type = PC_API_TYPE;
        ctx.api_version = PC_API_VERSION;
        let host = zalo_core::api::resolve_host(&self.service_map_value(), &["profile"])
            .unwrap_or_else(|| "https://tt-profile-wpa.chat.zalo.me".to_string());

        let mut user_ops: Vec<FriendDbEntry> = Vec::new();
        let mut ingest_profiles = |raw: &Value, out: &mut std::collections::HashMap<String, Value>| {
            let containers = [
                raw.pointer("/data/profiles"),
                raw.pointer("/data/changed_profiles"),
                raw.pointer("/data/unchanged_profiles"),
                raw.pointer("/data/data"),
                raw.get("data"),
            ];
            for cont in containers.into_iter().flatten() {
                if let Some(map) = cont.as_object() {
                    for (k, v) in map {
                        let Some(obj) = v.as_object() else { continue };
                        let uid = id_text(
                            obj.get("userId")
                                .or_else(|| obj.get("uid"))
                                .or_else(|| obj.get("id")),
                        );
                        let key_uid = k.split('_').next().unwrap_or(k).to_string();
                        let uid = if uid.is_empty() { key_uid } else { uid };
                        if uid.is_empty() {
                            continue;
                        }
                        let norm = normalize_user_profile(v, &uid);
                        let name = norm.get("name").and_then(Value::as_str).unwrap_or("");
                        let avatar = norm.get("avatar").and_then(Value::as_str).unwrap_or("");
                        if (!name.is_empty() && name != uid) || !avatar.is_empty() {
                            user_ops.push(FriendDbEntry {
                                uid: uid.clone(),
                                name: if !name.is_empty() && name != uid {
                                    name.to_string()
                                } else {
                                    String::new()
                                },
                                avatar: avatar.to_string(),
                                mode: FriendConvMode::None,
                            });
                            out.insert(uid, norm);
                        }
                    }
                } else if let Some(arr) = cont.as_array() {
                    for v in arr {
                        let Some(obj) = v.as_object() else { continue };
                        let uid = id_text(
                            obj.get("userId")
                                .or_else(|| obj.get("uid"))
                                .or_else(|| obj.get("id")),
                        );
                        if uid.is_empty() {
                            continue;
                        }
                        let norm = normalize_user_profile(v, &uid);
                        let name = norm.get("name").and_then(Value::as_str).unwrap_or("");
                        let avatar = norm.get("avatar").and_then(Value::as_str).unwrap_or("");
                        if (!name.is_empty() && name != uid) || !avatar.is_empty() {
                            user_ops.push(FriendDbEntry {
                                uid: uid.clone(),
                                name: if !name.is_empty() && name != uid {
                                    name.to_string()
                                } else {
                                    String::new()
                                },
                                avatar: avatar.to_string(),
                                mode: FriendConvMode::None,
                            });
                            out.insert(uid, norm);
                        }
                    }
                }
            }
        };

        // 1) `/api/social/group/members` (cmd 12030)
        for chunk in clean.chunks(50) {
            let pver: Vec<String> = chunk.iter().map(|id| format!("{id}_0")).collect();
            let payload = json!({ "friend_pversion_map": pver });
            if let Ok(raw) = zalo_core::api::pc_post(
                &ctx,
                &parts.secret,
                &host,
                "/api/social/group/members",
                &payload,
                Some(&parts.cookies),
            )
            .await
            {
                if !self.check_session_guard(&guard) {
                    return out;
                }
                ingest_profiles(&raw, &mut out);
            }
        }

        // 2) Fallback `/api/social/friend/getminiprofiles` (cmd 12134) cho các UID còn sót.
        let still_missing: Vec<String> = clean
            .into_iter()
            .filter(|uid| !out.contains_key(uid))
            .collect();
        for chunk in still_missing.chunks(50) {
            let payload = json!({
                "friend_ids": chunk,
                "avatar_size": 120,
                "incInvalid": 1,
                "srcReq": -1,
            });
            if let Ok(raw) = zalo_core::api::pc_post(
                &ctx,
                &parts.secret,
                &host,
                "/api/social/friend/getminiprofiles",
                &payload,
                Some(&parts.cookies),
            )
            .await
            {
                if !self.check_session_guard(&guard) {
                    return out;
                }
                ingest_profiles(&raw, &mut out);
            }
        }
        if !user_ops.is_empty() && self.check_session_guard(&guard) {
            batch_persist_friend_identities(&self.db, None, &user_ops);
        }
        for (gid, uid) in gid_to_uid {
            if let Some(norm) = out.get(&uid).cloned() {
                out.insert(gid, norm);
            }
        }
        out
    }

    /// Hồ sơ chi tiết 1 người dùng qua `/api/social/friend/getprofiles/v2`,
    /// tự động bổ sung best-effort từ `/api/social/profile/extra` nếu thiếu cover/status/phone/sdob.
    pub async fn user_profile(&self, uid: &str) -> Result<Value, String> {
        let uid = uid.trim();
        if uid.is_empty() {
            return Err("Thiếu uid người dùng".into());
        }
        let map = self.user_profiles_bulk(&[uid.to_string()]).await;
        let mut prof = map
            .get(uid)
            .cloned()
            .ok_or_else(|| "Không tải được hồ sơ người dùng".to_string())?;
        // Nếu `uid` truyền vào là `globalId` hoặc chuỗi không thuần số, ưu tiên `uid` chuẩn
        // đã phân giải trong `prof` trước khi gọi `profile_extra` & `full_avatar_url`.
        let resolved_uid = prof
            .get("uid")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty() && s.chars().all(|c| c.is_ascii_digit()))
            .unwrap_or(uid)
            .to_string();
        // Gọi song song `profile_extra` và `full_avatar_url` thay vì tuần tự để giảm 50% độ trễ mở thẻ hồ sơ.
        let (extra_res, full_av_res) = tokio::join!(
            self.profile_extra(&resolved_uid),
            self.full_avatar_url(&resolved_uid),
        );
        if let Ok(extra) = extra_res {
            merge_profile_extra(&mut prof, &extra);
        }
        // Lưu ảnh gốc (`full_avatar`) riêng cho Lightbox phóng to, giữ nguyên `avatar` vuông đã cắt
        // của Zalo (`getprofiles/v2`) cho vòng tròn đại diện; chỉ fallback sang `full_avatar` khi thiếu.
        if let Ok(full_av) = full_av_res {
            if !full_av.is_empty() {
                if let Some(obj) = prof.as_object_mut() {
                    let has_cropped = obj
                        .get("avatar")
                        .and_then(|v| v.as_str())
                        .is_some_and(|s| !s.trim().is_empty() && !s.trim().ends_with("/default"));
                    if !has_cropped {
                        obj.insert("avatar".into(), Value::String(full_av.clone()));
                    }
                    obj.insert("full_avatar".into(), Value::String(full_av));
                }
            }
        }
        Ok(prof)
    }

    /// Lấy URL avatar gốc độ phân giải đầy đủ (`GET /api/social/profile/avatar`, cmd 11860).
    pub async fn full_avatar_url(&self, uid: &str) -> Result<String, String> {
        let uid = uid.trim();
        if uid.is_empty() {
            return Err("Thiếu uid".into());
        }
        let parts = self.session_parts()?;
        let mut ctx: Context = parts.ctx;
        ctx.api_type = PC_API_TYPE;
        ctx.api_version = PC_API_VERSION;
        let host = zalo_core::api::resolve_host(&self.service_map_value(), &["profile"])
            .unwrap_or_else(|| "https://tt-profile-wpa.chat.zalo.me".to_string());
        let raw = zalo_core::api::pc_get_with_cookies(
            &ctx,
            &parts.secret,
            &host,
            "/api/social/profile/avatar",
            &json!({"fid": uid, "imei": parts.imei}),
            Some(&parts.cookies),
        )
        .await
        .map_err(|e| e.to_string())?;
        let url = raw
            .pointer("/data/full_avatar")
            .or_else(|| raw.pointer("/data/fullAvatar"))
            .or_else(|| raw.pointer("/data/avatar_full"))
            .or_else(|| raw.get("full_avatar"))
            .or_else(|| raw.get("fullAvatar"))
            .or_else(|| raw.pointer("/data/avatar"))
            .or_else(|| raw.pointer("/data/url"))
            .and_then(|v| v.as_str())
            .map(clean_media_url)
            .unwrap_or_default();
        Ok(url)
    }

    /// Hồ sơ mở rộng của 1 người dùng (`GET /api/social/profile/extra`).
    pub async fn profile_extra(&self, uid: &str) -> Result<Value, String> {
        let uid = uid.trim();
        if uid.is_empty() {
            return Err("Thiếu uid".into());
        }
        let parts = self.session_parts()?;
        let mut ctx: Context = parts.ctx;
        ctx.api_type = PC_API_TYPE;
        ctx.api_version = PC_API_VERSION;
        let host = zalo_core::api::resolve_host(&self.service_map_value(), &["profile"])
            .unwrap_or_else(|| "https://tt-profile-wpa.chat.zalo.me".to_string());
        zalo_core::api::pc_get_with_cookies(
            &ctx,
            &parts.secret,
            &host,
            "/api/social/profile/extra",
            &json!({"profile_id": uid, "imei": parts.imei}),
            Some(&parts.cookies),
        )
        .await
        .map_err(|e| e.to_string())
    }

    /// Cập nhật thông tin cá nhân của chính mình (`POST /api/social/profile/update`).
    /// `gender`: 0 = Nam, 1 = Nữ; `dob`: "YYYY-MM-DD" (vd: "1996-05-20").
    pub async fn update_own_profile(
        &self,
        name: &str,
        gender: i64,
        dob: &str,
    ) -> Result<Value, String> {
        let name = name.trim();
        if name.is_empty() {
            return Err("Tên hiển thị không được trống".into());
        }
        let parts = self.session_parts()?;
        let mut ctx: Context = parts.ctx;
        ctx.api_type = PC_API_TYPE;
        ctx.api_version = PC_API_VERSION;
        let host = zalo_core::api::resolve_host(&self.service_map_value(), &["profile"])
            .unwrap_or_else(|| "https://tt-profile-wpa.chat.zalo.me".to_string());
        let dob_clean = if dob.trim().is_empty() {
            "1990-01-01"
        } else {
            dob.trim()
        };
        let payload = json!({
            "profile": json!({
                "name": name,
                "dob": dob_clean,
                "gender": gender.clamp(0, 1),
            })
            .to_string(),
            "biz": "{}",
            "language": "vi",
        });
        zalo_core::api::pc_post(
            &ctx,
            &parts.secret,
            &host,
            "/api/social/profile/update",
            &payload,
            Some(&parts.cookies),
        )
        .await
        .map_err(|e| e.to_string())
    }

    /// Cắt ảnh đại diện thành hình vuông 400×400 JPEG theo khung crop `(zoom, off_x, off_y)`
    /// (`zoom` ∈ `[1.0, 3.5]`, `off_x`/`off_y` ∈ `[-0.5, 0.5]` theo tỉ lệ cạnh nhỏ).
    pub fn crop_avatar_jpeg(
        path: &std::path::Path,
        zoom: f32,
        off_x: f32,
        off_y: f32,
    ) -> Result<(Vec<u8>, u32, u32), String> {
        let img = image::open(path).map_err(|e| format!("Không đọc được ảnh: {e}"))?;
        let (w, h) = (img.width(), img.height());
        if w == 0 || h == 0 {
            return Err("Kích thước ảnh không hợp lệ".into());
        }
        let z = zoom.clamp(1.0, 3.5);
        let min_dim = w.min(h) as f32;
        let side = (min_dim / z).round().clamp(32.0, min_dim) as u32;
        let cx = (w as f32 * 0.5) - off_x.clamp(-0.5, 0.5) * min_dim;
        let cy = (h as f32 * 0.5) - off_y.clamp(-0.5, 0.5) * min_dim;
        let x0 = (cx - side as f32 * 0.5)
            .round()
            .clamp(0.0, (w.saturating_sub(side)) as f32) as u32;
        let y0 = (cy - side as f32 * 0.5)
            .round()
            .clamp(0.0, (h.saturating_sub(side)) as f32) as u32;
        let cropped = img.crop_imm(x0, y0, side, side);
        let resized = cropped.resize_exact(400, 400, image::imageops::FilterType::Lanczos3);
        let rgb = resized.to_rgb8();
        let mut out = Vec::new();
        let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 90);
        enc.encode_image(&rgb)
            .map_err(|e| format!("Nén JPEG avatar lỗi: {e}"))?;
        Ok((out, 400, 400))
    }

    /// Tải ảnh đại diện đã crop lên Zalo (`POST /api/profile/upavatar`, 11819).
    pub async fn upload_profile_avatar(
        &self,
        path: &std::path::Path,
        zoom: f32,
        off_x: f32,
        off_y: f32,
    ) -> Result<Value, String> {
        let path_owned = path.to_path_buf();
        let (jpeg, w, h) = tokio::task::spawn_blocking(move || {
            Self::crop_avatar_jpeg(&path_owned, zoom, off_x, off_y)
        })
        .await
        .map_err(|e| format!("crop task: {e}"))??;

        let parts = self.session_parts()?;
        let mut ctx: Context = parts.ctx;
        ctx.api_type = PC_API_TYPE;
        ctx.api_version = PC_API_VERSION;
        let imei = ctx.imei.clone().unwrap_or_default();
        let client_id = now_millis();

        let params_json = json!({
            "avatarSize": 120,
            "clientId": format!("{imei}_{client_id}"),
            "language": "vi",
            "originWidth": w,
            "originHeight": h,
            "imei": imei,
        })
        .to_string();
        let enc = zalo_core::crypto::encode_aes_secret(&parts.secret, params_json.as_bytes())
            .map_err(|e| format!("mã hoá params upavatar: {e}"))?;
        let enc_q: String = enc
            .bytes()
            .map(|b| match b {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                    (b as char).to_string()
                }
                _ => format!("%{b:02X}"),
            })
            .collect();

        let host = zalo_core::api::resolve_host(&self.service_map_value(), &["file", "profile"])
            .unwrap_or_else(|| "https://tt-files-wpa.chat.zalo.me".to_string());
        let url = format!(
            "{}/api/profile/upavatar?zpw_ver={}&zpw_type={}&params={}",
            host.trim_end_matches('/'),
            ctx.api_version,
            ctx.api_type,
            enc_q
        );

        let boundary = format!("----ZaluxAvatar{}", client_id);
        let mut body = Vec::with_capacity(jpeg.len() + 256);
        body.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"fileContent\"; filename=\"avatar.jpg\"\r\nContent-Type: image/jpeg\r\n\r\n"
            )
            .as_bytes(),
        );
        body.extend_from_slice(&jpeg);
        body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());

        let client = zalo_core::proxy::client_builder()
            .user_agent(zalo_core::context::PC_USER_AGENT)
            .build()
            .map_err(|e| e.to_string())?;
        let resp = client
            .post(&url)
            .header("origin", "https://chat.zalo.me")
            .header("referer", "https://chat.zalo.me/")
            .header("cookie", &parts.cookies)
            .header("content-type", format!("multipart/form-data; boundary={boundary}"))
            .body(body)
            .send()
            .await
            .map_err(|e| format!("gửi upavatar: {e}"))?;
        let raw = resp.text().await.unwrap_or_default();
        let mut parsed: Value = serde_json::from_str(&raw).unwrap_or_else(|_| json!({"raw": raw}));
        if let Some(enc_data) = parsed.get("data").and_then(Value::as_str) {
            if let Ok(dec) = zalo_core::crypto::decode_aes_secret(&parts.secret, enc_data) {
                if let Ok(dv) = serde_json::from_str::<Value>(&dec) {
                    parsed["data"] = dv;
                }
            }
        }
        let ec = parsed
            .get("error_code")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        if ec != 0 {
            let msg = parsed
                .get("error_message")
                .and_then(Value::as_str)
                .unwrap_or("Không thể cập nhật ảnh đại diện");
            return Err(format!("{msg} (mã {ec})"));
        }
        Ok(parsed)
    }

    /// Tải ảnh đại diện nhóm lên Zalo (`POST /api/group/upavatar`), sau đó làm mới
    /// `group_info` để DB và UI nhận ngay URL ảnh mới. Trả URL ảnh đại diện nhóm.
    pub async fn upload_group_avatar(
        &self,
        group_id: &str,
        jpeg_bytes: Vec<u8>,
        size: u32,
    ) -> Result<String, String> {
        let grid = normalize_group_id(group_id);
        if grid.is_empty() {
            return Err("Thiếu id nhóm".into());
        }
        if jpeg_bytes.is_empty() {
            return Err("Dữ liệu ảnh đại diện nhóm trống".into());
        }
        let parts = self.session_parts()?;
        let mut ctx: Context = parts.ctx;
        ctx.api_type = PC_API_TYPE;
        ctx.api_version = PC_API_VERSION;
        let ts = now_millis();

        let params_json = json!({
            "grid": grid,
            "avatarSize": size.clamp(120, 480),
            "clientId": format!("g{grid}{ts}"),
            "imei": parts.imei,
        })
        .to_string();
        let enc = zalo_core::crypto::encode_aes_secret(&parts.secret, params_json.as_bytes())
            .map_err(|e| format!("mã hoá params group upavatar: {e}"))?;
        let enc_q: String = enc
            .bytes()
            .map(|b| match b {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                    (b as char).to_string()
                }
                _ => format!("%{b:02X}"),
            })
            .collect();

        let host = zalo_core::api::resolve_host(&self.service_map_value(), &["file"])
            .unwrap_or_else(|| "https://tt-files-wpa.chat.zalo.me".to_string());
        let url = format!(
            "{}/api/group/upavatar?zpw_ver={}&zpw_type={}&params={}",
            host.trim_end_matches('/'),
            ctx.api_version,
            ctx.api_type,
            enc_q
        );

        let boundary = format!("----ZaluxGroupAvatar{}", ts);
        let mut body = Vec::with_capacity(jpeg_bytes.len() + 256);
        body.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"fileContent\"; filename=\"avatar.jpg\"\r\nContent-Type: image/jpeg\r\n\r\n"
            )
            .as_bytes(),
        );
        body.extend_from_slice(&jpeg_bytes);
        body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());

        let builder = zalo_core::proxy::client_builder()
            .timeout(std::time::Duration::from_secs(30))
            .user_agent(zalo_core::context::PC_USER_AGENT);
        let client = builder.build().map_err(|e| e.to_string())?;
        let resp = client
            .post(&url)
            .header("origin", "https://chat.zalo.me")
            .header("referer", "https://chat.zalo.me/")
            .header("cookie", &parts.cookies)
            .header(
                "content-type",
                format!("multipart/form-data; boundary={boundary}"),
            )
            .body(body)
            .send()
            .await
            .map_err(|e| format!("gửi group upavatar: {}", e.without_url()))?;
        let status = resp.status();
        let raw = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(format!("Không thể cập nhật ảnh đại diện nhóm (HTTP {})", status.as_u16()));
        }
        let mut parsed: Value = serde_json::from_str(&raw)
            .map_err(|_| "Phản hồi máy chủ không hợp lệ khi cập nhật ảnh nhóm".to_string())?;
        if let Some(enc_data) = parsed.get("data").and_then(Value::as_str) {
            if let Ok(dec) = zalo_core::crypto::decode_aes_secret(&parts.secret, enc_data) {
                if let Ok(dv) = serde_json::from_str::<Value>(&dec) {
                    parsed["data"] = dv;
                }
            }
        }
        let ec = parsed
            .get("error_code")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        if ec != 0 {
            let msg = parsed
                .get("error_message")
                .and_then(Value::as_str)
                .unwrap_or("Không thể cập nhật ảnh đại diện nhóm");
            return Err(format!("{msg} (mã {ec})"));
        }

        let mut av_url = clean_media_url(
            parsed
                .pointer("/data/fullAvt")
                .or_else(|| parsed.pointer("/data/avt"))
                .or_else(|| parsed.pointer("/data/avatar"))
                .or_else(|| parsed.pointer("/data/url"))
                .or_else(|| parsed.get("avatar"))
                .or_else(|| parsed.get("avt"))
                .and_then(Value::as_str)
                .unwrap_or(""),
        );
        if let Ok(info) = self.group_info(&grid).await {
            let refreshed =
                clean_media_url(info.get("avatar").and_then(Value::as_str).unwrap_or(""));
            if !refreshed.is_empty() {
                av_url = refreshed;
            }
        } else if !av_url.is_empty() {
            self.db.remember_group(&grid, "", &av_url, 0);
        }
        Ok(av_url)
    }

    // -----------------------------------------------------------------------
    // Bạn bè & Lời mời kết bạn (`tt-profile-wpa` + `tt-friend-wpa`)
    // -----------------------------------------------------------------------

    /// Danh sách bạn bè đầy đủ từ cache singleflight `/api/social/friend/getfriends`
    /// (đồng nhất với `threads()`, tự lọc OA & Cloud và đối chiếu trạng thái online).
    pub async fn friends_list(&self) -> Result<Vec<Value>, String> {
        self.friends_list_refresh(false).await
    }

    pub async fn friends_list_refresh(&self, force: bool) -> Result<Vec<Value>, String> {
        let guard = self.session_guard();
        let raw_friends = self.fetch_friends_raw(force).await?;
        if !self.check_session_guard(&guard) {
            return Err("phiên đã thay đổi".into());
        }
        let mut aliases_map = self.cached_aliases_for_session();
        if force || aliases_map.is_empty() {
            if let Ok(fresh) = self.get_aliases().await {
                if self.check_session_guard(&guard) {
                    self.replace_alias_cache(&fresh);
                    aliases_map = fresh;
                }
            }
        }
        let mut out = Vec::new();
        let mut seen = std::collections::HashSet::<String>::new();
        let mut user_ops: Vec<FriendDbEntry> = Vec::with_capacity(raw_friends.len());
        let now_ms = now_millis();
        for f in &raw_friends {
            let uid = id_text(f.get("userId").or_else(|| f.get("uid")));
            if uid.is_empty() || !seen.insert(uid.clone()) {
                continue;
            }
            let ftype = f.get("type").and_then(Value::as_i64).unwrap_or(0);
            let raw_name = f
                .get("displayName")
                .or_else(|| f.get("zaloName"))
                .or_else(|| f.get("username"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(&uid)
                .to_string();
            let alias = aliases_map
                .get(&uid)
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .unwrap_or("");
            let name = if !alias.is_empty() {
                alias.to_string()
            } else {
                raw_name.clone()
            };
            let avatar = clean_media_url(f.get("avatar").and_then(Value::as_str).unwrap_or(""));
            if is_my_documents_profile(f, &raw_name, &avatar) || friend_is_oa(f, &raw_name, ftype) {
                continue;
            }
            let status = f.get("status").and_then(Value::as_str).unwrap_or("");
            let last_act = f
                .get("lastActionTime")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let last_act_ms = if last_act > 0 && last_act < 10_000_000_000 {
                last_act * 1000
            } else {
                last_act
            };
            let recent_online = last_act_ms > 0 && now_ms.saturating_sub(last_act_ms) < 180_000;
            let online = recent_online
                || f.get("isActiveWeb").and_then(Value::as_i64).unwrap_or(0) > 0
                || matches!(status, "online" | "1");
            let sdob = clean_sdob(
                f.get("sdob").and_then(Value::as_str).unwrap_or(""),
                f.get("dob").and_then(Value::as_i64),
            );
            let phone = f
                .get("phoneNumber")
                .or_else(|| f.get("phone"))
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            user_ops.push(FriendDbEntry {
                uid: uid.clone(),
                name: name.clone(),
                avatar: String::new(),
                mode: FriendConvMode::None,
            });
            out.push(json!({
                "uid": uid,
                "name": name,
                "zalo_name": f.get("zaloName").and_then(Value::as_str).unwrap_or(&raw_name),
                "alias": alias,
                "avatar": avatar,
                "status": status,
                "online": online,
                "gender": f.get("gender").and_then(Value::as_i64).unwrap_or(0),
                "sdob": sdob,
                "phone": phone,
            }));
        }
        if !user_ops.is_empty() {
            let db_fr = self.db.clone();
            let core_chk = self.clone();
            let guard_chk = guard.clone();
            let _ = tokio::task::spawn_blocking(move || {
                if core_chk.check_session_guard(&guard_chk) {
                    batch_persist_friend_identities(&db_fr, None, &user_ops);
                }
            })
            .await;
        }
        Ok(out)
    }

    /// Lời mời kết bạn ĐÃ NHẬN (và gợi ý kết bạn) từ `GET /api/friend/recommendsv2/list`.
    /// Máy chủ trả `data.recommItems[]`, trong đó `dataInfo.recommType == 2` là lời mời kết bạn nhận được.
    pub async fn friend_requests_incoming(&self) -> Result<Vec<Value>, String> {
        let parts = self.session_parts()?;
        let mut ctx: Context = parts.ctx;
        ctx.api_type = PC_API_TYPE;
        ctx.api_version = PC_API_VERSION;
        let host = zalo_core::api::resolve_host(&self.service_map_value(), &["friend"])
            .unwrap_or_else(|| "https://tt-friend-wpa.chat.zalo.me".to_string());
        let raw = zalo_core::api::pc_get_with_cookies(
            &ctx,
            &parts.secret,
            &host,
            "/api/friend/recommendsv2/list",
            &json!({"imei": parts.imei}),
            Some(&parts.cookies),
        )
        .await
        .map_err(|e| e.to_string())?;
        Ok(normalize_incoming_requests(&raw))
    }

    /// Lời mời kết bạn ĐÃ GỬI từ `GET /api/friend/requested/list`.
    /// Khi không có lời mời nào đang chờ, Zalo server trả `error_code: 112` ("Invalid parameter")
    /// thay vì mảng rỗng — chuyển về `Ok(vec![])`.
    pub async fn friend_requests_sent(&self) -> Result<Vec<Value>, String> {
        let parts = self.session_parts()?;
        let mut ctx: Context = parts.ctx;
        ctx.api_type = PC_API_TYPE;
        ctx.api_version = PC_API_VERSION;
        let host = zalo_core::api::resolve_host(&self.service_map_value(), &["friend"])
            .unwrap_or_else(|| "https://tt-friend-wpa.chat.zalo.me".to_string());
        match zalo_core::api::pc_get_with_cookies(
            &ctx,
            &parts.secret,
            &host,
            "/api/friend/requested/list",
            &json!({"imei": parts.imei}),
            Some(&parts.cookies),
        )
        .await
        {
            Ok(raw) => Ok(normalize_sent_requests(&raw)),
            Err(e) => {
                let s = e.to_string();
                if s.contains("112") {
                    Ok(Vec::new())
                } else {
                    Err(s)
                }
            }
        }
    }

    /// Tìm người dùng theo số điện thoại (`GET /api/friend/profile/get`).
    pub async fn find_user_by_phone(&self, phone: &str) -> Result<Value, String> {
        let digits: String = phone.chars().filter(|c| c.is_ascii_digit()).collect();
        if digits.len() < 8 {
            return Err("Số điện thoại không hợp lệ".into());
        }
        let normalized = if let Some(rest) = digits.strip_prefix('0') {
            format!("84{rest}")
        } else {
            digits
        };
        let parts = self.session_parts()?;
        let mut ctx: Context = parts.ctx;
        ctx.api_type = PC_API_TYPE;
        ctx.api_version = PC_API_VERSION;
        let host = zalo_core::api::resolve_host(&self.service_map_value(), &["friend"])
            .unwrap_or_else(|| "https://tt-friend-wpa.chat.zalo.me".to_string());
        let raw = zalo_core::api::pc_get_with_cookies(
            &ctx,
            &parts.secret,
            &host,
            "/api/friend/profile/get",
            &json!({
                "phone": normalized,
                "avatar_size": 240,
                "language": "vi",
                "imei": parts.imei,
            }),
            Some(&parts.cookies),
        )
        .await
        .map_err(|e| e.to_string())?;
        check_zalo_ec(&raw, "Tìm theo số điện thoại")?;
        let data = raw.get("data").unwrap_or(&raw);
        let uid = id_text(data.get("uid").or_else(|| data.get("userId")));
        if uid.is_empty() {
            return Err("Không tìm thấy tài khoản Zalo với số điện thoại này".into());
        }
        Ok(normalize_user_profile(data, &uid))
    }

    /// Gửi lời mời kết bạn (`POST /api/friend/sendreq`).
    pub async fn send_friend_request(&self, to_uid: &str, msg: &str) -> Result<Value, String> {
        let to_uid = to_uid.trim();
        if to_uid.is_empty() {
            return Err("Thiếu uid người nhận".into());
        }
        let parts = self.session_parts()?;
        let mut ctx: Context = parts.ctx;
        ctx.api_type = PC_API_TYPE;
        ctx.api_version = PC_API_VERSION;
        let host = zalo_core::api::resolve_host(&self.service_map_value(), &["friend"])
            .unwrap_or_else(|| "https://tt-friend-wpa.chat.zalo.me".to_string());
        let text = if msg.trim().is_empty() {
            "Xin chào, mình muốn kết bạn với bạn!"
        } else {
            msg.trim()
        };
        zalo_core::api::pc_post(
            &ctx,
            &parts.secret,
            &host,
            "/api/friend/sendreq",
            &json!({
                "toid": to_uid,
                "msg": text,
                "reqsrc": 30,
                "imei": parts.imei,
                "language": "vi",
            }),
            Some(&parts.cookies),
        )
        .await
        .map_err(|e| e.to_string())
    }

    /// Đồng ý lời mời kết bạn (`POST /api/friend/accept`).
    pub async fn accept_friend_request(&self, fid: &str) -> Result<Value, String> {
        let fid = fid.trim();
        if fid.is_empty() {
            return Err("Thiếu fid".into());
        }
        let parts = self.session_parts()?;
        let mut ctx: Context = parts.ctx;
        ctx.api_type = PC_API_TYPE;
        ctx.api_version = PC_API_VERSION;
        let host = zalo_core::api::resolve_host(&self.service_map_value(), &["friend"])
            .unwrap_or_else(|| "https://tt-friend-wpa.chat.zalo.me".to_string());
        let res = zalo_core::api::pc_post(
            &ctx,
            &parts.secret,
            &host,
            "/api/friend/accept",
            &json!({"fid": fid, "language": "vi"}),
            Some(&parts.cookies),
        )
        .await
        .map_err(|e| e.to_string())?;
        self.invalidate_friends_cache();
        Ok(res)
    }

    /// Từ chối lời mời kết bạn (`POST /api/friend/reject`).
    pub async fn reject_friend_request(&self, fid: &str) -> Result<Value, String> {
        let fid = fid.trim();
        if fid.is_empty() {
            return Err("Thiếu fid".into());
        }
        let parts = self.session_parts()?;
        let mut ctx: Context = parts.ctx;
        ctx.api_type = PC_API_TYPE;
        ctx.api_version = PC_API_VERSION;
        let host = zalo_core::api::resolve_host(&self.service_map_value(), &["friend"])
            .unwrap_or_else(|| "https://tt-friend-wpa.chat.zalo.me".to_string());
        zalo_core::api::pc_post(
            &ctx,
            &parts.secret,
            &host,
            "/api/friend/reject",
            &json!({"fid": fid}),
            Some(&parts.cookies),
        )
        .await
        .map_err(|e| e.to_string())
    }

    /// Thu hồi lời mời kết bạn đã gửi (`POST /api/friend/undo`).
    pub async fn undo_friend_request(&self, fid: &str) -> Result<Value, String> {
        let fid = fid.trim();
        if fid.is_empty() {
            return Err("Thiếu fid".into());
        }
        let parts = self.session_parts()?;
        let mut ctx: Context = parts.ctx;
        ctx.api_type = PC_API_TYPE;
        ctx.api_version = PC_API_VERSION;
        let host = zalo_core::api::resolve_host(&self.service_map_value(), &["friend"])
            .unwrap_or_else(|| "https://tt-friend-wpa.chat.zalo.me".to_string());
        zalo_core::api::pc_post(
            &ctx,
            &parts.secret,
            &host,
            "/api/friend/undo",
            &json!({"fid": fid}),
            Some(&parts.cookies),
        )
        .await
        .map_err(|e| e.to_string())
    }

    /// Huỷ kết bạn (`POST /api/friend/remove`).
    pub async fn remove_friend(&self, fid: &str) -> Result<Value, String> {
        let fid = fid.trim();
        if fid.is_empty() {
            return Err("Thiếu fid".into());
        }
        let parts = self.session_parts()?;
        let mut ctx: Context = parts.ctx;
        ctx.api_type = PC_API_TYPE;
        ctx.api_version = PC_API_VERSION;
        let host = zalo_core::api::resolve_host(&self.service_map_value(), &["friend"])
            .unwrap_or_else(|| "https://tt-friend-wpa.chat.zalo.me".to_string());
        let res = zalo_core::api::pc_post(
            &ctx,
            &parts.secret,
            &host,
            "/api/friend/remove",
            &json!({"fid": fid, "imei": parts.imei}),
            Some(&parts.cookies),
        )
        .await
        .map_err(|e| e.to_string())?;
        self.invalidate_friends_cache();
        Ok(res)
    }

    /// Chặn / Bỏ chặn người dùng (`POST /api/friend/block` hoặc `/unblock`).
    pub async fn set_block_friend(&self, fid: &str, block: bool) -> Result<Value, String> {
        let fid = fid.trim();
        if fid.is_empty() {
            return Err("Thiếu fid".into());
        }
        let parts = self.session_parts()?;
        let mut ctx: Context = parts.ctx;
        ctx.api_type = PC_API_TYPE;
        ctx.api_version = PC_API_VERSION;
        let host = zalo_core::api::resolve_host(&self.service_map_value(), &["friend"])
            .unwrap_or_else(|| "https://tt-friend-wpa.chat.zalo.me".to_string());
        let path = if block {
            "/api/friend/block"
        } else {
            "/api/friend/unblock"
        };
        let res = zalo_core::api::pc_post(
            &ctx,
            &parts.secret,
            &host,
            path,
            &json!({"fid": fid, "imei": parts.imei}),
            Some(&parts.cookies),
        )
        .await
        .map_err(|e| e.to_string())?;
        self.invalidate_friends_cache();
        Ok(res)
    }

    /// Chặn / Bỏ chặn xem Nhật ký của bạn bè (`POST /api/friend/feed/block`).
    pub async fn set_block_feed(&self, fid: &str, block: bool) -> Result<Value, String> {
        let fid = fid.trim();
        if fid.is_empty() {
            return Err("Thiếu fid".into());
        }
        let parts = self.session_parts()?;
        let mut ctx: Context = parts.ctx;
        ctx.api_type = PC_API_TYPE;
        ctx.api_version = PC_API_VERSION;
        let host = zalo_core::api::resolve_host(&self.service_map_value(), &["friend"])
            .unwrap_or_else(|| "https://tt-friend-wpa.chat.zalo.me".to_string());
        zalo_core::api::pc_post(
            &ctx,
            &parts.secret,
            &host,
            "/api/friend/feed/block",
            &json!({
                "fid": fid,
                "isBlockFeed": if block { 1 } else { 0 },
                "imei": parts.imei,
            }),
            Some(&parts.cookies),
        )
        .await
        .map_err(|e| e.to_string())
    }

    /// Lấy danh sách ID nhóm chung với 1 người dùng (`POST /api/friend/group/related`).
    pub async fn related_groups(&self, fid: &str) -> Result<Vec<String>, String> {
        let fid = fid.trim();
        if fid.is_empty() {
            return Ok(Vec::new());
        }
        let parts = self.session_parts()?;
        let mut ctx: Context = parts.ctx;
        ctx.api_type = PC_API_TYPE;
        ctx.api_version = PC_API_VERSION;
        let host = zalo_core::api::resolve_host(&self.service_map_value(), &["friend"])
            .unwrap_or_else(|| "https://tt-friend-wpa.chat.zalo.me".to_string());
        // Endpoint `11439 getRelatedGroup`: trường `friend_ids` là chuỗi JSON mảng (`JSON.stringify([fid])`).
        let friend_ids_str = serde_json::to_string(&[fid]).unwrap_or_else(|_| "[]".into());
        let resp = zalo_core::api::pc_post(
            &ctx,
            &parts.secret,
            &host,
            "/api/friend/group/related",
            &json!({"friend_ids": friend_ids_str, "imei": parts.imei}),
            Some(&parts.cookies),
        )
        .await
        .map_err(|e| e.to_string())?;
        Ok(parse_related_group_ids(&resp, fid))
    }

    // -----------------------------------------------------------------------
    // Quản trị Nhóm chat (`tt-group-wpa`)
    // -----------------------------------------------------------------------

    /// Tạo nhóm chat mới (`GET /api/group/create/v2`). Trả `{ groupId, name }`.
    pub async fn create_group(&self, name: &str, members: &[String]) -> Result<Value, String> {
        let members: Vec<String> = members
            .iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        if members.len() < 2 {
            return Err("Chọn ít nhất 2 thành viên để tạo nhóm".into());
        }
        let parts = self.session_parts()?;
        let mut ctx: Context = parts.ctx;
        ctx.api_type = PC_API_TYPE;
        ctx.api_version = PC_API_VERSION;
        let host = zalo_core::api::resolve_host(&self.service_map_value(), &["group"])
            .unwrap_or_else(|| "https://tt-group-wpa.chat.zalo.me".to_string());
        let gname = name.trim();
        let member_types: Vec<i64> = vec![-1; members.len()];
        let payload = json!({
            "clientId": now_millis(),
            "gname": gname,
            "gdesc": Value::Null,
            "members": members,
            "memberTypes": member_types,
            "nameChanged": if gname.is_empty() { 0 } else { 1 },
            "createLink": 1,
            "clientLang": "vi",
            "imei": parts.imei,
            "groupType": 1,
        });
        let raw = zalo_core::api::pc_get_with_cookies(
            &ctx,
            &parts.secret,
            &host,
            "/api/group/create/v2",
            &payload,
            Some(&parts.cookies),
        )
        .await
        .map_err(|e| e.to_string())?;
        check_zalo_ec(&raw, "Tạo nhóm")?;
        let gid = id_text(raw.pointer("/data/groupId").or_else(|| raw.get("groupId")));
        if !gid.is_empty() {
            let gid = normalize_group_id(&gid);
            self.db.merge_group_ids(std::slice::from_ref(&gid));
            self.db
                .remember_group(&gid, gname, "", (members.len() + 1) as i64);
        }
        Ok(raw)
    }

    /// Mời thêm thành viên vào nhóm (`POST /api/group/invite/v2`).
    pub async fn group_invite_members(
        &self,
        group_id: &str,
        members: &[String],
    ) -> Result<Value, String> {
        let grid = normalize_group_id(group_id);
        let members: Vec<String> = members
            .iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        if grid.is_empty() || members.is_empty() {
            return Err("Thiếu id nhóm hoặc thành viên cần thêm".into());
        }
        let parts = self.session_parts()?;
        let mut ctx: Context = parts.ctx;
        ctx.api_type = PC_API_TYPE;
        ctx.api_version = PC_API_VERSION;
        let host = zalo_core::api::resolve_host(&self.service_map_value(), &["group"])
            .unwrap_or_else(|| "https://tt-group-wpa.chat.zalo.me".to_string());
        let member_types: Vec<i64> = vec![-1; members.len()];
        zalo_core::api::pc_post(
            &ctx,
            &parts.secret,
            &host,
            "/api/group/invite/v2",
            &json!({
                "grid": grid,
                "members": members,
                "memberTypes": member_types,
                "imei": parts.imei,
                "clientLang": "vi",
            }),
            Some(&parts.cookies),
        )
        .await
        .map_err(|e| e.to_string())
    }

    /// Mời thành viên ra khỏi nhóm (`POST /api/group/kickout`).
    pub async fn group_remove_members(
        &self,
        group_id: &str,
        members: &[String],
    ) -> Result<Value, String> {
        let grid = normalize_group_id(group_id);
        let members: Vec<String> = members
            .iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        if grid.is_empty() || members.is_empty() {
            return Err("Thiếu id nhóm hoặc thành viên".into());
        }
        let parts = self.session_parts()?;
        let mut ctx: Context = parts.ctx;
        ctx.api_type = PC_API_TYPE;
        ctx.api_version = PC_API_VERSION;
        let host = zalo_core::api::resolve_host(&self.service_map_value(), &["group"])
            .unwrap_or_else(|| "https://tt-group-wpa.chat.zalo.me".to_string());
        zalo_core::api::pc_post(
            &ctx,
            &parts.secret,
            &host,
            "/api/group/kickout",
            &json!({
                "grid": grid,
                "members": members,
                "imei": parts.imei,
            }),
            Some(&parts.cookies),
        )
        .await
        .map_err(|e| e.to_string())
    }

    /// Rời nhóm (`POST /api/group/leave`).
    pub async fn group_leave(&self, group_id: &str, silent: bool) -> Result<Value, String> {
        let grid = normalize_group_id(group_id);
        if grid.is_empty() {
            return Err("Thiếu id nhóm".into());
        }
        let parts = self.session_parts()?;
        let mut ctx: Context = parts.ctx;
        ctx.api_type = PC_API_TYPE;
        ctx.api_version = PC_API_VERSION;
        let host = zalo_core::api::resolve_host(&self.service_map_value(), &["group"])
            .unwrap_or_else(|| "https://tt-group-wpa.chat.zalo.me".to_string());
        zalo_core::api::pc_post(
            &ctx,
            &parts.secret,
            &host,
            "/api/group/leave",
            &json!({
                "grids": [grid],
                "imei": parts.imei,
                "silent": if silent { 1 } else { 0 },
                "language": "vi",
            }),
            Some(&parts.cookies),
        )
        .await
        .map_err(|e| e.to_string())
    }

    /// Giải tán nhóm (`POST /api/group/disperse` — chỉ trưởng nhóm).
    pub async fn group_disperse(&self, group_id: &str) -> Result<Value, String> {
        let grid = normalize_group_id(group_id);
        if grid.is_empty() {
            return Err("Thiếu id nhóm".into());
        }
        let parts = self.session_parts()?;
        let mut ctx: Context = parts.ctx;
        ctx.api_type = PC_API_TYPE;
        ctx.api_version = PC_API_VERSION;
        let host = zalo_core::api::resolve_host(&self.service_map_value(), &["group"])
            .unwrap_or_else(|| "https://tt-group-wpa.chat.zalo.me".to_string());
        zalo_core::api::pc_post(
            &ctx,
            &parts.secret,
            &host,
            "/api/group/disperse",
            &json!({
                "grid": grid,
                "imei": parts.imei,
            }),
            Some(&parts.cookies),
        )
        .await
        .map_err(|e| e.to_string())
    }

    /// Lấy / tạo mới / tắt link tham gia nhóm (`GET /api/group/link/{detail|new|disable}`).
    pub async fn group_link(&self, group_id: &str, action: &str) -> Result<String, String> {
        let grid = normalize_group_id(group_id);
        if grid.is_empty() {
            return Err("Thiếu id nhóm".into());
        }
        let parts = self.session_parts()?;
        let mut ctx: Context = parts.ctx;
        ctx.api_type = PC_API_TYPE;
        ctx.api_version = PC_API_VERSION;
        let host = zalo_core::api::resolve_host(&self.service_map_value(), &["group"])
            .unwrap_or_else(|| "https://tt-group-wpa.chat.zalo.me".to_string());
        let (path, payload) = match action {
            "new" | "enable" => ("/api/group/link/new", json!({"grid": grid, "imei": parts.imei})),
            "disable" => ("/api/group/link/disable", json!({"grid": grid})),
            _ => ("/api/group/link/detail", json!({"grid": grid, "imei": parts.imei})),
        };
        let raw = zalo_core::api::pc_get_with_cookies(
            &ctx,
            &parts.secret,
            &host,
            path,
            &payload,
            Some(&parts.cookies),
        )
        .await
        .map_err(|e| e.to_string())?;
        let link = raw
            .pointer("/data/link")
            .or_else(|| raw.get("link"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        Ok(link)
    }

    /// Cập nhật cài đặt nhóm (`GET /api/group/setting/update`, và `/api/group/link/{new|disable}`
    /// nếu có `enableLink` trong `patch`). Tự nạp cấu hình hiện tại qua `group_info` khi `patch`
    /// chỉ đổi 1-vài cờ để không ghi đè các cài đặt còn lại của nhóm.
    pub async fn update_group_settings(
        &self,
        group_id: &str,
        patch: &Value,
    ) -> Result<Value, String> {
        let grid = normalize_group_id(group_id);
        if grid.is_empty() {
            return Err("Thiếu id nhóm".into());
        }
        let mut link_result: Option<(bool, String)> = None;
        if patch.get("enableLink").is_some() {
            let on = setting_flag(patch, "enableLink");
            let link = self
                .group_link(&grid, if on { "enable" } else { "disable" })
                .await?;
            link_result = Some((on, link));
        }

        const SETTING_KEYS: &[&str] = &[
            "blockName",
            "signAdminMsg",
            "addMemberOnly",
            "setTopicOnly",
            "enableMsgHistory",
            "lockCreatePost",
            "lockCreatePoll",
            "joinAppr",
            "lockSendMsg",
            "bannFeature",
            "dirtyMedia",
            "banDuration",
        ];
        let has_setting_patch = SETTING_KEYS.iter().any(|k| patch.get(*k).is_some());
        if !has_setting_patch {
            if let Some((on, link)) = link_result {
                return Ok(json!({
                    "error_code": 0,
                    "enableLink": on,
                    "link": link,
                }));
            }
            return Ok(json!({"error_code": 0}));
        }

        let has_all_keys = SETTING_KEYS.iter().all(|k| patch.get(*k).is_some());
        let current = if has_all_keys {
            Value::Null
        } else {
            let info = self.group_info(&grid).await?;
            info.get("setting").cloned().unwrap_or(Value::Null)
        };
        let params = build_group_setting_params(&grid, &current, patch);

        let parts = self.session_parts()?;
        let mut ctx: Context = parts.ctx;
        ctx.api_type = PC_API_TYPE;
        ctx.api_version = PC_API_VERSION;
        let host = zalo_core::api::resolve_host(&self.service_map_value(), &["group"])
            .unwrap_or_else(|| "https://tt-group-wpa.chat.zalo.me".to_string());
        let mut raw = zalo_core::api::pc_get_with_cookies(
            &ctx,
            &parts.secret,
            &host,
            "/api/group/setting/update",
            &params,
            Some(&parts.cookies),
        )
        .await
        .map_err(|e| e.to_string())?;
        let ec = raw.get("error_code").and_then(Value::as_i64).unwrap_or(0);
        if ec != 0 {
            let msg = raw
                .get("error_message")
                .and_then(Value::as_str)
                .unwrap_or("Không thể cập nhật cài đặt nhóm");
            return Err(format!("{msg} (mã {ec})"));
        }
        if let Some((on, link)) = link_result {
            if let Some(obj) = raw.as_object_mut() {
                obj.insert("enableLink".into(), json!(on));
                obj.insert("link".into(), json!(link));
            }
        }
        Ok(raw)
    }

    /// Bộ kiểm tra sức khoẻ toàn bộ API đọc (không ghi/gửi tin thật) trên phiên hiện hành.
    /// Dùng cho `--api-check`, self-test định kỳ và kiểm chứng trực tiếp ở dev mode.
    pub async fn probe_all_apis(&self) -> Value {
        let mut checks: Vec<Value> = Vec::new();
        let mut push_check = |name: &str, ms: u128, res: Result<String, String>| {
            let (ok, detail) = match res {
                Ok(d) => (true, d),
                Err(e) => (false, e),
            };
            checks.push(json!({
                "name": name,
                "ok": ok,
                "ms": ms as u64,
                "detail": detail,
            }));
        };

        macro_rules! probe {
            ($name:expr, $expr:expr, |$v:ident| $fmt:expr) => {{
                let t0 = std::time::Instant::now();
                let r = ($expr).await.map(|$v| $fmt);
                push_check($name, t0.elapsed().as_millis(), r);
            }};
        }

        let sess = self.session_status().await;
        let logged_in = sess.get("logged_in").and_then(Value::as_bool) == Some(true);
        push_check(
            "session_status",
            0,
            if logged_in {
                Ok("logged_in=true".into())
            } else {
                Err("not_logged_in".into())
            },
        );
        if !logged_in {
            return json!({
                "ok": false,
                "passed": 0,
                "failed": 1,
                "total": 1,
                "checks": checks,
            });
        }

        probe!("own_profile", self.own_profile(), |v| {
            format!("name={}", v["name"].as_str().unwrap_or(""))
        });

        let t0 = std::time::Instant::now();
        let threads_res = self.threads().await;
        let threads_list = threads_res.clone().unwrap_or_default();
        push_check(
            "threads",
            t0.elapsed().as_millis(),
            threads_res.map(|v| format!("count={}", v.len())),
        );

        probe!("friends_list", self.friends_list(), |v| {
            format!("count={}", v.len())
        });
        probe!("friend_requests_incoming", self.friend_requests_incoming(), |v| {
            let inc = v.iter().filter(|x| x["incoming"].as_bool() == Some(true)).count();
            format!("total={} incoming={inc}", v.len())
        });
        probe!("friend_requests_sent", self.friend_requests_sent(), |v| {
            format!("count={}", v.len())
        });
        probe!("get_aliases", self.get_aliases(), |v| format!("count={}", v.len()));
        probe!("get_pin_conversations", self.get_pin_conversations(), |v| {
            let n = v.get("conversations").and_then(Value::as_array).map(|a| a.len()).unwrap_or(0);
            format!("pins={n}")
        });
        probe!("get_mute", self.get_mute(), |v| {
            let n = v.get("chatEntries").and_then(Value::as_array).map(|a| a.len()).unwrap_or(0);
            format!("muted={n}")
        });
        probe!("get_hidden_conversations", self.get_hidden_conversations(), |v| {
            let n = v.get("threads").and_then(Value::as_array).map(|a| a.len()).unwrap_or(0);
            format!("hidden={n}")
        });
        probe!("get_archived_conversations", self.get_archived_conversations(), |v| {
            let n = v.get("items").and_then(Value::as_array).map(|a| a.len()).unwrap_or(0);
            format!("archived={n}")
        });
        probe!("get_conversation_labels", self.get_conversation_labels(), |v| {
            format!("has_data={}", v.get("labelData").is_some())
        });
        probe!("get_unread_marks", self.get_unread_marks(), |v| format!("count={}", v.len()));
        probe!("get_auto_delete_convers", self.get_auto_delete_convers(), |v| {
            format!("count={}", v.len())
        });
        probe!("parse_link", self.parse_link("https://zalo.me"), |v| {
            let t = v
                .pointer("/data/title")
                .or_else(|| v.get("title"))
                .and_then(Value::as_str)
                .unwrap_or("");
            format!("title={}", t.chars().take(40).collect::<String>())
        });
        probe!("get_sticker_hello", self.get_sticker_hello(), |v| {
            let n = v.get("stickers").and_then(Value::as_array).map(|a| a.len()).unwrap_or(0);
            format!("stickers={n}")
        });
        probe!("sticker_store", self.sticker_store(), |v| {
            let n = v.get("packs").and_then(Value::as_array).map(|a| a.len()).unwrap_or(0);
            format!("packs={n}")
        });
        probe!("my_sticker_packs", self.my_sticker_packs(), |v| {
            let n = v.get("catIds").and_then(Value::as_array).map(|a| a.len()).unwrap_or(0);
            format!("packs={n}")
        });
        probe!("gif_trending", self.gif_trending(0, 12), |v| {
            let n = v.get("data_list").and_then(Value::as_array).map(|a| a.len()).unwrap_or(0);
            format!("items={n}")
        });
        probe!("gif_search", self.gif_search("hello", 0, 12), |v| {
            let n = v.get("data_list").and_then(Value::as_array).map(|a| a.len()).unwrap_or(0);
            format!("items={n}")
        });

        let friend_tid = threads_list
            .iter()
            .find(|t| {
                t["group"].as_bool() != Some(true)
                    && t["oa"].as_bool() != Some(true)
                    && t["cloud"].as_bool() != Some(true)
            })
            .and_then(|t| t["id"].as_str())
            .map(str::to_string);
        let group_tid = threads_list
            .iter()
            .find(|t| t["group"].as_bool() == Some(true))
            .and_then(|t| t["id"].as_str())
            .map(str::to_string);

        if let Some(ref fid) = friend_tid {
            probe!("user_profile", self.user_profile(fid), |v| {
                format!("name={}", v["name"].as_str().unwrap_or(""))
            });
            probe!("profile_extra", self.profile_extra(fid), |v| {
                format!("keys={}", v.as_object().map(|o| o.len()).unwrap_or(0))
            });
            probe!("related_groups", self.related_groups(fid), |v| {
                format!("groups={}", v.len())
            });
            probe!("get_last_online", self.get_last_online(fid), |v| {
                format!("lastOnline={}", v["lastOnline"])
            });
            probe!("get_pinned_1on1", self.get_pinned(fid), |v| {
                let n = v.get("items").and_then(Value::as_array).map(|a| a.len()).unwrap_or(0);
                format!("items={n}")
            });
            probe!("reminder_list_1on1", self.reminder_list(fid), |v| {
                format!("ec={}", v.get("error_code").and_then(Value::as_i64).unwrap_or(0))
            });
            probe!("get_msg_status_1on1", self.get_msg_status(fid, &[]), |v| {
                let n = v.get("entries").and_then(Value::as_array).map(|a| a.len()).unwrap_or(0);
                format!("entries={n}")
            });
        }
        if let Some(ref gid) = group_tid {
            probe!("group_info", self.group_info(gid), |v| {
                let n = v.get("members").and_then(Value::as_array).map(|a| a.len()).unwrap_or(0);
                format!("members={n}")
            });
            probe!("group_link_detail", self.group_link(gid, "detail"), |v| {
                format!("has_link={}", !v.is_empty())
            });
            probe!("get_pinned_group", self.get_pinned(gid), |v| {
                let n = v.get("items").and_then(Value::as_array).map(|a| a.len()).unwrap_or(0);
                format!("items={n}")
            });
            probe!("reminder_list_group", self.reminder_list(gid), |v| {
                format!("ec={}", v.get("error_code").and_then(Value::as_i64).unwrap_or(0))
            });
            probe!("get_msg_status_group", self.get_msg_status(gid, &[]), |v| {
                let n = v.get("entries").and_then(Value::as_array).map(|a| a.len()).unwrap_or(0);
                format!("entries={n}")
            });
        }
        let gids: Vec<String> = group_tid.into_iter().collect();
        let fids: Vec<String> = friend_tid.into_iter().collect();
        probe!("get_last_seen_bulk", self.get_last_seen_bulk(&fids, &gids), |v| {
            format!("status={}", v.get("status").and_then(Value::as_i64).unwrap_or(0))
        });

        let passed = checks.iter().filter(|c| c["ok"].as_bool() == Some(true)).count();
        let failed = checks.len().saturating_sub(passed);
        json!({
            "ok": failed == 0,
            "passed": passed,
            "failed": failed,
            "total": checks.len(),
            "checks": checks,
        })
    }
}

fn id_text(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

/// Map mọi nhóm trong phản hồi `getmg-v2`: `data.gridInfoMap` (shape live
/// đã verify). Chấp nhận biến thể `data.groupInfoMap` và `gridInfoMap` ở
/// gốc khi server đổi shape — key là grid trần.
fn normalize_group_info_map(raw: &Value) -> std::collections::HashMap<String, Value> {
    let mut out = std::collections::HashMap::new();
    for pointer in [
        "/data/gridInfoMap",
        "/data/groupInfoMap",
        "/gridInfoMap",
        "/groupInfoMap",
    ] {
        if let Some(map) = raw.pointer(pointer).and_then(Value::as_object) {
            for k in map.keys() {
                out.insert(k.clone(), normalize_group_info(&raw, k));
            }
            if !out.is_empty() {
                return out;
            }
        }
    }
    out
}

pub(crate) fn clean_media_url(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.ends_with("/default") {
        String::new()
    } else {
        trimmed.to_string()
    }
}

fn clean_sdob(raw: &str, dob: Option<i64>) -> String {
    let trimmed = raw.trim();
    if dob == Some(0) || trimmed.is_empty() || trimmed == "01/01/1970" || trimmed == "1970-01-01" {
        String::new()
    } else {
        trimmed.to_string()
    }
}

/// Đọc cờ `display_seen_status` (`0|1` hoặc `bool`) từ phản hồi `GET /api/setting/me`.
pub(crate) fn parse_display_seen_status(resp: &Value) -> Option<bool> {
    let unwrap_json = |v: &Value| -> Value {
        match v {
            Value::String(s) => serde_json::from_str::<Value>(s.trim()).unwrap_or(Value::Null),
            other => other.clone(),
        }
    };
    let mut roots = vec![resp.clone()];
    if let Some(d) = resp.get("data") {
        let p = unwrap_json(d);
        if let Some(s) = p.get("setting") {
            roots.push(unwrap_json(s));
        }
        if let Some(d2) = p.get("data") {
            let p2 = unwrap_json(d2);
            if let Some(s2) = p2.get("setting") {
                roots.push(unwrap_json(s2));
            }
            roots.push(p2);
        }
        roots.push(p);
    }
    if let Some(s) = resp.get("setting") {
        roots.push(unwrap_json(s));
    }
    for r in roots {
        if let Some(v) = r.get("display_seen_status") {
            if let Some(b) = v.as_bool() {
                return Some(b);
            }
            if let Some(n) = v.as_i64() {
                return Some(n != 0);
            }
            if let Some(s) = v.as_str() {
                match s.trim().to_ascii_lowercase().as_str() {
                    "1" | "true" => return Some(true),
                    "0" | "false" => return Some(false),
                    _ => {}
                }
            }
        }
    }
    None
}

/// Phân tích phản hồi `getStatusMsg` (1-1 và nhóm) hỗ trợ cả dạng có mảng con `ids[]`
/// lẫn dạng 1-1 phẳng `{tId, seen, deliver}` / `{seenMsgId, deliverMsgId}` trực tiếp trên `statusInfos[]` hoặc `data`.
pub(crate) fn parse_status_msg_entries(
    resp: &Value,
    tid: &str,
    me_uid: &str,
) -> Vec<(String, i64, i64)> {
    let unwrap_json = |v: &Value| -> Value {
        match v {
            Value::String(s) => serde_json::from_str::<Value>(s.trim()).unwrap_or(Value::Null),
            other => other.clone(),
        }
    };
    let mut root_val = resp.clone();
    if let Some(d) = resp.get("data") {
        let parsed = unwrap_json(d);
        if let Some(inner_d) = parsed.get("data") {
            let inner_parsed = unwrap_json(inner_d);
            if inner_parsed.is_object() || inner_parsed.is_array() {
                root_val = inner_parsed;
            } else if parsed.is_object() || parsed.is_array() {
                root_val = parsed;
            }
        } else if parsed.is_object() || parsed.is_array() {
            root_val = parsed;
        }
    }

    let read_i64 = |obj: &Value, keys: &[&str]| -> i64 {
        for k in keys {
            if let Some(v) = obj.get(*k) {
                let n = v
                    .as_i64()
                    .or_else(|| v.as_str().and_then(|s| s.trim().parse::<i64>().ok()))
                    .unwrap_or(0);
                if n > 0 {
                    return n;
                }
            }
        }
        0
    };
    let read_uid = |obj: &Value, keys: &[&str]| -> String {
        for k in keys {
            if let Some(v) = obj.get(*k) {
                let s = v
                    .as_str()
                    .map(|x| x.trim().to_string())
                    .or_else(|| v.as_i64().map(|n| n.to_string()))
                    .unwrap_or_default();
                if !s.is_empty() && s != "0" && s != me_uid {
                    return s;
                }
            }
        }
        String::new()
    };

    let mut out: Vec<(String, i64, i64)> = Vec::new();
    let push_item = |out: &mut Vec<(String, i64, i64)>, item: &Value, fallback_uid: &str| {
        let seen_id = read_i64(item, &["seen", "seenMsgId", "lastSeenMsgId", "seen_msg_id"]);
        let deliv_id = read_i64(
            item,
            &["deliver", "deliverMsgId", "delivered", "lastDeliverMsgId", "deliver_msg_id"],
        );
        if seen_id <= 0 && deliv_id <= 0 {
            return;
        }
        let mut uid = read_uid(item, &["id", "uid", "userId", "idTo", "tId"]);
        if uid.is_empty() && !fallback_uid.is_empty() && fallback_uid != "0" && fallback_uid != me_uid
        {
            uid = fallback_uid.to_string();
        }
        if !uid.is_empty() && uid != "0" && uid != me_uid {
            out.push((uid, seen_id, deliv_id));
        }
    };

    let infos = root_val
        .get("statusInfos")
        .or_else(|| root_val.pointer("/data/statusInfos"))
        .or_else(|| resp.pointer("/data/statusInfos"))
        .or_else(|| resp.get("statusInfos"))
        .and_then(Value::as_array)
        .or_else(|| root_val.as_array())
        .cloned()
        .unwrap_or_default();

    for info in &infos {
        if let Some(arr) = info.get("ids").and_then(Value::as_array) {
            for item in arr {
                push_item(&mut out, item, "");
            }
        } else {
            // 1-1 `getStatusMsg` trả phẳng `{tId, seen, deliver}` trực tiếp trên từng phần tử `statusInfos`.
            push_item(&mut out, info, tid);
        }
    }
    if out.is_empty() {
        if let Some(by_tid) = root_val.get(tid) {
            push_item(&mut out, by_tid, tid);
        } else if root_val.is_object() {
            push_item(&mut out, &root_val, tid);
        }
    }
    out
}

/// Nhận diện hội thoại Cloud của tôi / My Documents / Truyền File hệ thống (`send2me_id`,
/// `displayName == "My Documents" | "Cloud của tôi" | "My Cloud"`, `zaloName == "Truyền File"`,
/// `username == "t_m7e0gb8n8z"`).
pub(crate) fn is_my_documents_profile(v: &Value, name: &str, avatar: &str) -> bool {
    let zname = v
        .get("zaloName")
        .or_else(|| v.get("zalo_name"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let uname = v.get("username").and_then(Value::as_str).unwrap_or("").trim();
    let n = name.trim();
    let av = avatar.to_ascii_lowercase();
    n.eq_ignore_ascii_case("My Documents")
        || n.eq_ignore_ascii_case("My Cloud")
        || n.to_lowercase() == "cloud của tôi"
        || n.to_lowercase() == "truyền file"
        || zname.eq_ignore_ascii_case("My Documents")
        || zname.to_lowercase() == "truyền file"
        || zname.to_lowercase() == "cloud của tôi"
        || uname == "t_m7e0gb8n8z"
        || av.contains("my_documents")
        || av.contains("zds_cic_cloud")
}

/// `getgi/v2` / `getmg-v2` trả `data.gridInfoMap[grid]`; danh sách thành viên nằm
/// ở `currentMems` (`getgi/v2`) hoặc `members` (`getmg-v2` cũ). Chuẩn hoá phẳng cho UI.
fn normalize_group_info(raw: &Value, group_id: &str) -> Value {
    let map = raw
        .pointer("/data/gridInfoMap")
        .or_else(|| raw.pointer("/data/groupInfoMap"))
        .or_else(|| raw.pointer("/gridInfoMap"))
        .or_else(|| raw.pointer("/groupInfoMap"))
        .and_then(|x| x.as_object());
    let info = map
        .and_then(|m| m.get(group_id))
        .or_else(|| map.and_then(|m| m.values().next()))
        .or_else(|| raw.get("data"))
        .cloned()
        .unwrap_or(Value::Null);

    let admin_ids: Vec<String> = info
        .get("adminIds")
        .and_then(|x| x.as_array())
        .map(|a| a.iter().map(|v| id_text(Some(v))).collect())
        .unwrap_or_default();
    let creator = id_text(info.get("creatorId").or_else(|| info.get("creator")));

    let mut members: Vec<Value> = Vec::new();
    let mem_arr = info
        .get("currentMems")
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
        .or_else(|| info.get("members").and_then(Value::as_array));
    if let Some(arr) = mem_arr {
        for m in arr {
            let uid = id_text(
                m.get("id")
                    .or_else(|| m.get("userId"))
                    .or_else(|| m.get("uid")),
            );
            if uid.is_empty() {
                continue;
            }
            let name = m
                .get("dName")
                .or_else(|| m.get("displayName"))
                .or_else(|| m.get("zaloName"))
                .or_else(|| m.get("name"))
                .and_then(|x| x.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(&uid)
                .to_string();
            let avatar = clean_media_url(
                m.get("avatar")
                    .or_else(|| m.get("avt"))
                    .and_then(|x| x.as_str())
                    .unwrap_or(""),
            );
            let global = m
                .get("globalId")
                .or_else(|| m.get("global_id"))
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string();
            let admin = admin_ids.iter().any(|a| a == &uid) || creator == uid;
            members.push(json!({
                "uid": uid,
                "name": name,
                "avatar": avatar,
                "global": global,
                "admin": admin,
            }));
        }
    }
    members.sort_by(|a, b| {
        let aa = a.get("admin").and_then(|x| x.as_bool()).unwrap_or(false);
        let bb = b.get("admin").and_then(|x| x.as_bool()).unwrap_or(false);
        bb.cmp(&aa)
    });

    let name = info
        .get("name")
        .or_else(|| info.get("gname"))
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string();
    let desc = info
        .get("desc")
        .or_else(|| info.get("gdesc"))
        .or_else(|| info.get("description"))
        .or_else(|| info.get("groupDesc"))
        .or_else(|| info.get("group_description"))
        .or_else(|| info.get("subDesc"))
        .or_else(|| info.get("status"))
        .and_then(|x| x.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("null"))
        .unwrap_or("")
        .to_string();
    if std::env::var_os("ZALUX_WS_DEBUG").is_some_and(|v| v == "1") {
        let keys: Vec<&str> = info
            .as_object()
            .map(|o| o.keys().map(String::as_str).collect())
            .unwrap_or_default();
        eprintln!(
            "[group-info] gid={group_id} name={name:?} desc={desc:?} total={total_dbg} keys={keys:?}",
            total_dbg = info.get("totalMember").and_then(Value::as_i64).unwrap_or(-1),
        );
    }
    let avatar = clean_media_url(
        info.get("avt")
            .or_else(|| info.get("avatar"))
            .and_then(|x| x.as_str())
            .unwrap_or(""),
    );
    let global = info
        .get("globalId")
        .or_else(|| info.get("global_id"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let total = info
        .get("totalMember")
        .and_then(|x| x.as_i64())
        .unwrap_or(members.len() as i64);

    let raw_setting = info.get("setting").unwrap_or(&Value::Null);
    let enable_link = if raw_setting.get("enableLink").is_some() {
        setting_flag(raw_setting, "enableLink")
    } else if info.get("enableLink").is_some() {
        setting_flag(&info, "enableLink")
    } else if let Some(ld) = info.get("linkDetail") {
        setting_flag(ld, "enabled") || setting_flag(ld, "enableLink")
    } else {
        false
    };
    let setting = json!({
        "blockName": setting_flag(raw_setting, "blockName"),
        "signAdminMsg": setting_flag(raw_setting, "signAdminMsg"),
        "setTopicOnly": setting_flag(raw_setting, "setTopicOnly"),
        "enableMsgHistory": setting_flag(raw_setting, "enableMsgHistory"),
        "lockCreatePost": setting_flag(raw_setting, "lockCreatePost"),
        "lockCreatePoll": setting_flag(raw_setting, "lockCreatePoll"),
        "lockSendMsg": setting_flag(raw_setting, "lockSendMsg"),
        "lockViewMember": setting_flag(raw_setting, "lockViewMember"),
        "joinAppr": setting_flag(raw_setting, "joinAppr"),
        "addMemberOnly": setting_flag(raw_setting, "addMemberOnly"),
        "enableLink": enable_link,
        "bannFeature": setting_flag(raw_setting, "bannFeature"),
        "dirtyMedia": setting_flag(raw_setting, "dirtyMedia"),
        "banDuration": raw_setting.get("banDuration").and_then(Value::as_i64).unwrap_or(0),
    });

    let mut member_avatars: Vec<String> = Vec::new();
    for m in &members {
        let av = clean_media_url(m.get("avatar").and_then(Value::as_str).unwrap_or(""));
        if !av.is_empty() && !member_avatars.iter().any(|x| x == &av) {
            member_avatars.push(av);
            if member_avatars.len() >= 4 {
                break;
            }
        }
    }
    if member_avatars.is_empty() {
        member_avatars = extract_group_member_avatars(&info);
    }

    json!({
        "id": group_id,
        "global": global,
        "name": name,
        "desc": desc,
        "avatar": avatar,
        "total": total,
        "creator": creator,
        "creator_id": creator,
        "admins": admin_ids,
        "admin_ids": admin_ids,
        "setting": setting,
        "member_avatars": member_avatars,
        "members": members,
    })
}

fn setting_flag(obj: &Value, key: &str) -> bool {
    match obj.get(key) {
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_i64().map(|v| v != 0).unwrap_or(false),
        Some(Value::String(s)) => matches!(s.trim().to_ascii_lowercase().as_str(), "1" | "true"),
        _ => false,
    }
}

/// Dựng payload cập nhật cấu hình nhóm cho `GET /api/group/setting/update`:
/// gộp `patch` đè lên `current`, quy đổi mọi cờ boolean/int về 0/1.
fn build_group_setting_params(group_id: &str, current: &Value, patch: &Value) -> Value {
    let pick_flag = |key: &str, default_val: bool| -> i64 {
        let b = if patch.get(key).is_some() {
            setting_flag(patch, key)
        } else if current.get(key).is_some() {
            setting_flag(current, key)
        } else {
            default_val
        };
        if b { 1 } else { 0 }
    };
    let ban_duration = patch
        .get("banDuration")
        .or_else(|| current.get("banDuration"))
        .and_then(|v| v.as_i64().or_else(|| v.as_str().and_then(|s| s.parse().ok())))
        .unwrap_or(0);
    json!({
        "grid": group_id,
        "blockName": pick_flag("blockName", false),
        "signAdminMsg": pick_flag("signAdminMsg", false),
        "addMemberOnly": pick_flag("addMemberOnly", false),
        "setTopicOnly": pick_flag("setTopicOnly", false),
        "enableMsgHistory": pick_flag("enableMsgHistory", true),
        "lockCreatePost": pick_flag("lockCreatePost", false),
        "lockCreatePoll": pick_flag("lockCreatePoll", false),
        "joinAppr": pick_flag("joinAppr", false),
        "lockSendMsg": pick_flag("lockSendMsg", false),
        "bannFeature": pick_flag("bannFeature", false),
        "dirtyMedia": pick_flag("dirtyMedia", false),
        "banDuration": ban_duration,
    })
}

/// Trích tối đa 4 URL avatar thành viên hợp lệ (không rỗng, không `/default`) từ
/// object nhóm trong `getlg/v3` / `getgi/v2` / `getmg-v2`.
fn extract_group_member_avatars(gr: &Value) -> Vec<String> {
    let mut avs: Vec<String> = Vec::new();
    for key in ["avtList", "memberAvatars", "memList", "currentMems", "members"] {
        let Some(arr) = gr.get(key).and_then(Value::as_array) else {
            continue;
        };
        for item in arr {
            let raw = match item {
                Value::String(s) => s.as_str(),
                Value::Object(obj) => obj
                    .get("avatar")
                    .or_else(|| obj.get("avt"))
                    .and_then(Value::as_str)
                    .unwrap_or(""),
                _ => "",
            };
            let cleaned = clean_media_url(raw);
            if cleaned.is_empty() || avs.iter().any(|x| x == &cleaned) {
                continue;
            }
            avs.push(cleaned);
            if avs.len() >= 4 {
                return avs;
            }
        }
        if !avs.is_empty() {
            return avs;
        }
    }
    avs
}

/// Dựng dòng hội thoại cho một bản ghi từ `/api/social/friend/getfriends`,
/// gắn cờ `isFriend` rõ ràng (chỉ `true` với bạn bè cá nhân, `false` với OA & Cloud).
fn build_friend_thread_row(
    f: &Value,
    id: &str,
    name: &str,
    avatar: &str,
    ftype: i64,
    is_oa: bool,
    is_cloud: bool,
) -> Value {
    json!({
        "id": id,
        "name": name,
        "last": "",
        "presence": f.get("status").and_then(|x| x.as_str()).unwrap_or(""),
        "is_active": f.get("isActive").and_then(|x| x.as_i64()).unwrap_or(0),
        "last_active": f.get("lastActionTime").and_then(|x| x.as_i64()).unwrap_or(0),
        "avatar": avatar,
        "type": ftype,
        "oa": is_oa,
        "cloud": is_cloud,
        "isFriend": !is_oa && !is_cloud,
    })
}

/// Số dạng chuỗi của Zalo (`globalMsgId`/`cliMsgId`) → giữ dạng số nguyên khi parse được,
/// ngược lại giữ chuỗi gốc.
fn num_or_str(s: &str) -> Value {
    s.parse::<i64>().map(Value::from).unwrap_or_else(|_| Value::String(s.to_string()))
}

/// `me-v2` → shape phẳng cho UI: `{uid,global,name,avatar,status}`.
/// Name ưu tiên `displayName` → `zaloName`; uid từ `userId` (số hoặc chuỗi)
/// fallback `fallback_uid`; mọi trường thiếu → rỗng (UI tự fallback chữ cái).
fn normalize_own_profile(raw: &Value, fallback_uid: &str) -> Value {
    let p = raw
        .pointer("/data/profile")
        .or_else(|| raw.get("profile"))
        .or_else(|| raw.get("data"))
        .cloned()
        .unwrap_or(Value::Null);
    let uid = id_text(
        p.get("userId")
            .or_else(|| p.get("uid"))
            .filter(|x| !id_text(Some(x)).is_empty()),
    );
    let uid = if uid.is_empty() {
        fallback_uid.to_string()
    } else {
        uid
    };
    let name = p
        .get("displayName")
        .or_else(|| p.get("zaloName"))
        .or_else(|| p.get("name"))
        .and_then(|x| x.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(&uid)
        .to_string();
    let avatar = clean_media_url(
        p.get("avatar")
            .or_else(|| p.get("avt"))
            .and_then(|x| x.as_str())
            .unwrap_or(""),
    );
    let global = p
        .get("globalId")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string();
    let status = p
        .get("status")
        .or_else(|| p.get("personalSignature"))
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string();
    let cover = clean_media_url(p.get("cover").and_then(|x| x.as_str()).unwrap_or(""));
    let gender = p.get("gender").and_then(|x| x.as_i64()).unwrap_or(0);
    let sdob = clean_sdob(
        p.get("sdob").and_then(|x| x.as_str()).unwrap_or(""),
        p.get("dob").and_then(|x| x.as_i64()),
    );
    let phone = p
        .get("phoneNumber")
        .or_else(|| p.get("phone"))
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string();
    json!({
        "uid": uid,
        "global": global,
        "name": name,
        "avatar": avatar,
        "status": status,
        "cover": cover,
        "gender": gender,
        "sdob": sdob,
        "phone": phone,
    })
}

fn normalize_user_profile(v: &Value, fallback_uid: &str) -> Value {
    let uid = id_text(v.get("userId").or_else(|| v.get("uid")));
    let uid = if uid.is_empty() {
        fallback_uid.to_string()
    } else {
        uid
    };
    let name = v
        .get("displayName")
        .or_else(|| v.get("zaloName"))
        .or_else(|| v.get("display_name"))
        .or_else(|| v.get("zalo_name"))
        .or_else(|| v.get("name"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(&uid)
        .to_string();
    let zalo_name = v
        .get("zaloName")
        .or_else(|| v.get("zalo_name"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let avatar = clean_media_url(
        v.get("avatar")
            .or_else(|| v.get("avt"))
            .and_then(Value::as_str)
            .unwrap_or(""),
    );
    let cover = clean_media_url(
        v.get("cover")
            .or_else(|| v.get("bgavatar"))
            .and_then(Value::as_str)
            .unwrap_or(""),
    );
    let status = v
        .get("status")
        .or_else(|| v.get("personalSignature"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let sdob = clean_sdob(
        v.get("sdob").and_then(Value::as_str).unwrap_or(""),
        v.get("dob").and_then(Value::as_i64),
    );
    let phone = v
        .get("phoneNumber")
        .or_else(|| v.get("phone"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let gender = v.get("gender").and_then(Value::as_i64).unwrap_or(-1);
    let ftype = v.get("type").and_then(Value::as_i64).unwrap_or(0);
    let is_cloud = is_my_documents_profile(v, &name, &avatar);
    let is_oa = !is_cloud && friend_is_oa(v, &name, ftype);
    let is_friend = v.get("isFr").and_then(Value::as_i64).unwrap_or(0) == 1;
    let online = v
        .get("isActiveWeb")
        .or_else(|| v.get("isActive"))
        .and_then(Value::as_i64)
        .unwrap_or(0)
        > 0;
    json!({
        "uid": uid,
        "name": name,
        "zalo_name": zalo_name,
        "avatar": avatar,
        "cover": cover,
        "status": status,
        "sdob": sdob,
        "phone": phone,
        "gender": gender,
        "is_friend": is_friend,
        "online": online,
        "oa": is_oa,
        "cloud": is_cloud,
    })
}

/// Bổ sung các trường còn thiếu vào hồ sơ đã chuẩn hoá từ phản hồi `/api/social/profile/extra`.
fn merge_profile_extra(prof: &mut Value, extra: &Value) {
    let Some(dst) = prof.as_object_mut() else {
        return;
    };
    let src = extra
        .pointer("/data/profile")
        .or_else(|| extra.get("data"))
        .unwrap_or(extra);
    let Some(obj) = src.as_object() else {
        return;
    };
    let is_empty_field = |m: &serde_json::Map<String, Value>, k: &str| {
        m.get(k).and_then(Value::as_str).unwrap_or("").trim().is_empty()
    };
    if is_empty_field(dst, "cover") {
        let cov = clean_media_url(
            obj.get("cover")
                .or_else(|| obj.get("bgavatar"))
                .and_then(Value::as_str)
                .unwrap_or(""),
        );
        if !cov.is_empty() {
            dst.insert("cover".into(), Value::String(cov));
        }
    }
    if is_empty_field(dst, "status") {
        let st = obj
            .get("status")
            .or_else(|| obj.get("personalSignature"))
            .or_else(|| obj.get("bio"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        if !st.is_empty() {
            dst.insert("status".into(), Value::String(st));
        }
    }
    if is_empty_field(dst, "sdob") {
        let sd = clean_sdob(
            obj.get("sdob").and_then(Value::as_str).unwrap_or(""),
            obj.get("dob").and_then(Value::as_i64),
        );
        if !sd.is_empty() {
            dst.insert("sdob".into(), Value::String(sd));
        }
    }
    if is_empty_field(dst, "phone") {
        let ph = obj
            .get("phoneNumber")
            .or_else(|| obj.get("phone"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        if !ph.is_empty() {
            dst.insert("phone".into(), Value::String(ph));
        }
    }
}

/// Trích danh sách group ID chung từ phản hồi `/api/friend/group/related`.
fn parse_related_group_ids(resp: &Value, fid: &str) -> Vec<String> {
    let root = resp.get("data").unwrap_or(resp);
    let arr = root
        .get("groupRelateds")
        .and_then(|g| g.get(fid))
        .or_else(|| root.get(fid))
        .or_else(|| root.get("gids"))
        .or_else(|| root.get("groups"))
        .and_then(Value::as_array);
    let mut out = Vec::new();
    if let Some(items) = arr {
        for it in items {
            let id = match it {
                Value::String(s) => s.trim().to_string(),
                Value::Number(n) => n.to_string(),
                Value::Object(m) => id_text(m.get("groupId").or_else(|| m.get("gid")).or_else(|| m.get("id"))),
                _ => String::new(),
            };
            if !id.is_empty() && !out.contains(&id) {
                out.push(id);
            }
        }
    }
    out
}

fn normalize_incoming_requests(raw: &Value) -> Vec<Value> {
    let mut out = Vec::new();
    let Some(items) = raw
        .pointer("/data/recommItems")
        .or_else(|| raw.get("recommItems"))
        .and_then(Value::as_array)
    else {
        return out;
    };
    for it in items {
        let d = it.get("dataInfo").unwrap_or(it);
        let rtype = d
            .get("recommType")
            .or_else(|| it.get("recommType"))
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let uid = id_text(d.get("userId").or_else(|| d.get("uid")));
        if uid.is_empty() {
            continue;
        }
        let name = d
            .get("displayName")
            .or_else(|| d.get("zaloName"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(&uid)
            .to_string();
        let avatar = clean_media_url(d.get("avatar").and_then(Value::as_str).unwrap_or(""));
        let msg = d
            .get("recommInfo")
            .and_then(|r| r.get("message"))
            .or_else(|| d.get("message"))
            .or_else(|| d.get("desc"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let ts = d
            .get("recommTime")
            .or_else(|| d.get("time"))
            .and_then(Value::as_i64)
            .unwrap_or(0);
        // `dataInfo.recommType == 2` là lời mời kết bạn đã nhận; `recommType == 1` là gợi ý
        // kết bạn (cũng có `isSeenFriendReq: false` nên KHÔNG dùng `isSeenFriendReq` để phân loại).
        let incoming = rtype == 2;
        out.push(json!({
            "uid": uid,
            "name": name,
            "avatar": avatar,
            "msg": msg,
            "ts": ts,
            "incoming": incoming,
        }));
    }
    out
}

fn normalize_sent_requests(raw: &Value) -> Vec<Value> {
    let mut out = Vec::new();
    let Some(data) = raw.get("data") else {
        return out;
    };
    if let Some(map) = data.as_object() {
        for (k, v) in map {
            let Some(obj) = v.as_object() else { continue };
            let uid = id_text(obj.get("userId").or_else(|| obj.get("uid")));
            let uid = if uid.is_empty() { k.clone() } else { uid };
            if uid.is_empty() {
                continue;
            }
            let name = obj
                .get("displayName")
                .or_else(|| obj.get("zaloName"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(&uid)
                .to_string();
            let avatar = obj.get("avatar").and_then(Value::as_str).unwrap_or("");
            let msg = obj
                .get("fReqInfo")
                .and_then(|r| r.get("message"))
                .or_else(|| obj.get("message"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let ts = obj
                .get("fReqInfo")
                .and_then(|r| r.get("time"))
                .or_else(|| obj.get("time"))
                .and_then(Value::as_i64)
                .unwrap_or(0);
            out.push(json!({
                "uid": uid,
                "name": name,
                "avatar": avatar,
                "msg": msg,
                "ts": ts,
            }));
        }
    } else if let Some(arr) = data.as_array() {
        for v in arr {
            let uid = id_text(v.get("userId").or_else(|| v.get("uid")));
            if uid.is_empty() {
                continue;
            }
            let name = v
                .get("displayName")
                .or_else(|| v.get("zaloName"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(&uid)
                .to_string();
            let avatar = v.get("avatar").and_then(Value::as_str).unwrap_or("");
            let msg = v.get("message").and_then(Value::as_str).unwrap_or("");
            let ts = v.get("time").and_then(Value::as_i64).unwrap_or(0);
            out.push(json!({
                "uid": uid,
                "name": name,
                "avatar": avatar,
                "msg": msg,
                "ts": ts,
            }));
        }
    }
    out
}

/// `settings.group.topic_colors[0]` mặc định của web (xám xanh).
const FRIENDBOARD_TOPIC_COLOR: i64 = -14540254;

/// Rút mảng `mentions` (`[{uid, pos, len, type}]`) từ bản tin Zalo (cấp ngoài `mentions` /
/// `mentionInfo`, bên trong `propertyExt` hoặc `params`).
pub(crate) fn extract_mentions_from_msg(m: &Value) -> Option<Value> {
    fn pick_arr(v: &Value) -> Option<Value> {
        match v {
            Value::Array(arr) if !arr.is_empty() => Some(Value::Array(arr.clone())),
            Value::String(s) => {
                let t = s.trim();
                if t.is_empty() {
                    return None;
                }
                let parsed = serde_json::from_str::<Value>(t).ok()?;
                match parsed {
                    Value::Array(arr) if !arr.is_empty() => Some(Value::Array(arr)),
                    Value::Object(map) => {
                        for k in ["mentions", "mentionInfo", "ext"] {
                            if let Some(sub) = map.get(k) {
                                if let Some(found) = pick_arr(sub) {
                                    return Some(found);
                                }
                            }
                        }
                        None
                    }
                    _ => None,
                }
            }
            Value::Object(map) => {
                for k in ["mentions", "mentionInfo", "ext"] {
                    if let Some(sub) = map.get(k) {
                        if let Some(found) = pick_arr(sub) {
                            return Some(found);
                        }
                    }
                }
                None
            }
            _ => None,
        }
    }

    for key in ["mentions", "mentionInfo", "propertyExt", "params"] {
        if let Some(v) = m.get(key) {
            if let Some(found) = pick_arr(v) {
                return Some(found);
            }
        }
    }
    None
}

/// Gộp `quote`, `propertyExt`, và `mentions` cấp ngoài của Zalo server vào chuỗi `content` JSON
/// để SQLite và UI (`bubbles::quote_of`, `rtf::parse_rtf`, mention highlight) luôn thấy đủ
/// kể cả khi `content` gốc là chuỗi plain text hoặc mảng OA (`chat.list.action`).
pub(crate) fn embed_meta_in_content(
    content: Option<&Value>,
    quote: Option<&Value>,
    property_ext: Option<&Value>,
    mentions: Option<&Value>,
) -> String {
    let valid_quote = quote.filter(|q| match q {
        Value::Object(m) => !m.is_empty(),
        Value::String(s) => s.trim().starts_with('{'),
        _ => false,
    });
    let valid_prop = property_ext.filter(|p| !p.is_null());
    let valid_mentions: Option<Value> = mentions.and_then(|m| match m {
        Value::Array(a) if !a.is_empty() => Some(Value::Array(a.clone())),
        Value::String(s) => serde_json::from_str::<Value>(s.trim()).ok().and_then(|v| {
            if v.as_array().is_some_and(|a| !a.is_empty()) {
                Some(v)
            } else {
                None
            }
        }),
        _ => None,
    });

    if valid_quote.is_none() && valid_prop.is_none() && valid_mentions.is_none() {
        return match content {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Null) | None => String::new(),
            Some(other) => other.to_string(),
        };
    }

    let array_to_map = |items: Vec<Value>| -> serde_json::Map<String, Value> {
        let mut m = items
            .first()
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        if !items.is_empty() {
            m.insert("attaches".to_string(), Value::Array(items));
        }
        m
    };

    let mut map = match content {
        Some(Value::Object(o)) => o.clone(),
        Some(Value::Array(items)) => array_to_map(items.clone()),
        Some(Value::String(s)) => match serde_json::from_str::<Value>(s.trim()) {
            Ok(Value::Object(o)) => o,
            Ok(Value::Array(items)) => array_to_map(items),
            _ => {
                let mut m = serde_json::Map::new();
                if !s.is_empty() {
                    m.insert("text".into(), Value::String(s.clone()));
                }
                m
            }
        },
        _ => serde_json::Map::new(),
    };
    if let Some(q) = valid_quote {
        let qv = match q {
            Value::String(s) => serde_json::from_str::<Value>(s.trim()).unwrap_or_else(|_| q.clone()),
            _ => q.clone(),
        };
        map.entry("quote".to_string()).or_insert(qv);
    }
    if let Some(p) = valid_prop {
        map.entry("propertyExt".to_string()).or_insert_with(|| p.clone());
    }
    if let Some(ms) = valid_mentions {
        map.entry("mentions".to_string()).or_insert(ms);
    }
    Value::Object(map).to_string()
}

/// Bảo toàn các trường cấu trúc OA (`attaches`, `params`, `extraData`, `zinstantData`, `zinstantMsg`,
/// `extInfo`, `remains`, `extra`) khi server gửi ở cấp ngoài của object tin nhắn `m` thay vì bên trong `content`.
pub(crate) fn embed_oa_extras_in_content(base: String, m: &Value) -> String {
    const OA_KEYS: [&str; 8] = [
        "attaches",
        "params",
        "extraData",
        "zinstantData",
        "zinstantMsg",
        "extInfo",
        "remains",
        "extra",
    ];
    let has_extra = OA_KEYS.iter().any(|k| {
        m.get(*k).is_some_and(|v| match v {
            Value::Null => false,
            Value::String(s) => !s.trim().is_empty(),
            Value::Array(a) => !a.is_empty(),
            Value::Object(o) => !o.is_empty(),
            _ => true,
        })
    });
    if !has_extra {
        return base;
    }
    let mut map = match serde_json::from_str::<Value>(base.trim()) {
        Ok(Value::Object(o)) => o,
        Ok(Value::Array(items)) => {
            let mut m0 = items
                .first()
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            if !items.is_empty() {
                m0.insert("attaches".to_string(), Value::Array(items));
            }
            m0
        }
        _ => {
            let mut m0 = serde_json::Map::new();
            if !base.trim().is_empty() {
                m0.insert("text".to_string(), Value::String(base.clone()));
            }
            m0
        }
    };
    for k in OA_KEYS {
        if let Some(v) = m.get(k) {
            let usable = match v {
                Value::Null => false,
                Value::String(s) => !s.trim().is_empty(),
                Value::Array(a) => !a.is_empty(),
                Value::Object(o) => !o.is_empty(),
                _ => true,
            };
            if usable {
                map.entry(k.to_string()).or_insert_with(|| v.clone());
            }
        }
    }
    // Nếu có `attaches[0]` dạng object mà top-level chưa có title/description/thumb/href -> nâng lên.
    if let Some(first) = map
        .get("attaches")
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .and_then(Value::as_object)
        .cloned()
    {
        for k in ["title", "description", "thumb", "href", "action", "params"] {
            if let Some(v) = first.get(k) {
                if !v.is_null() && v.as_str().map(|s| !s.trim().is_empty()).unwrap_or(true) {
                    map.entry(k.to_string()).or_insert_with(|| v.clone());
                }
            }
        }
    }
    Value::Object(map).to_string()
}

/// Rút văn bản hiển thị an toàn từ trường `content` bất kể là String, Object hay Array (OA broadcast).
pub(crate) fn content_value_text(content: Option<&Value>, msg_type: &str) -> String {
    match content {
        Some(Value::Object(o)) => object_content_text(o, msg_type),
        Some(Value::Array(items)) => items
            .first()
            .and_then(Value::as_object)
            .map(|o| object_content_text(o, msg_type))
            .unwrap_or_else(|| media_label(msg_type).to_string()),
        Some(Value::String(t)) => {
            let trimmed = t.trim();
            if trimmed.starts_with('[') || trimmed.starts_with('{') {
                if let Ok(parsed) = serde_json::from_str::<Value>(trimmed) {
                    match parsed {
                        Value::Object(o) => return object_content_text(&o, msg_type),
                        Value::Array(items) => {
                            if let Some(o) = items.first().and_then(Value::as_object) {
                                return object_content_text(o, msg_type);
                            }
                        }
                        _ => {}
                    }
                }
            }
            t.clone()
        }
        _ => String::new(),
    }
}

/// Chuẩn hoá danh sách thread ID đang bị tắt thông báo (active mute) từ phản hồi
/// `/api/social/profile/getmute` (hỗ trợ cả `chatEntries`, `groupChatEntries` và lớp bọc `data`).
pub(crate) fn parse_muted_ids(v: &Value, now_sec: i64) -> Vec<String> {
    let root = v
        .get("data")
        .filter(|d| d.is_object())
        .unwrap_or(v);
    let parse_i64 = |val: Option<&Value>| -> Option<i64> {
        match val? {
            Value::Number(n) => n.as_i64(),
            Value::String(s) => s.trim().parse::<i64>().ok(),
            _ => None,
        }
    };
    let to_sec = |t: i64| -> i64 {
        if t > 10_000_000_000 { t / 1000 } else { t }
    };
    let normalize_mute_id = |raw: &str| -> String {
        let s = raw
            .trim()
            .strip_prefix("group/")
            .or_else(|| raw.trim().strip_prefix("oneone/"))
            .or_else(|| raw.trim().strip_prefix("oa/"))
            .or_else(|| raw.trim().strip_prefix("page/"))
            .unwrap_or(raw.trim());
        if let Some(rest) = s.strip_prefix('g').or_else(|| s.strip_prefix('u')) {
            if !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()) {
                return rest.to_string();
            }
        }
        s.to_string()
    };

    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for key in ["chatEntries", "groupChatEntries", "muteEntries"] {
        let Some(arr) = root.get(key).and_then(Value::as_array) else {
            continue;
        };
        for entry in arr {
            let raw_id = match entry {
                Value::String(s) => s.clone(),
                Value::Number(n) => n.to_string(),
                Value::Object(_) => id_text(
                    entry
                        .get("id")
                        .or_else(|| entry.get("uid"))
                        .or_else(|| entry.get("grid"))
                        .or_else(|| entry.get("toid"))
                        .or_else(|| entry.get("threadId"))
                        .or_else(|| entry.get("groupId")),
                ),
                _ => String::new(),
            };
            let id = normalize_mute_id(&raw_id);
            if id.is_empty() || id == "0" {
                continue;
            }
            let active = if let Some(obj) = entry.as_object() {
                let ref_now = parse_i64(obj.get("currentTime"))
                    .map(to_sec)
                    .filter(|&t| t > 0)
                    .unwrap_or(now_sec);
                let end_time = parse_i64(
                    obj.get("endTime")
                        .or_else(|| obj.get("muteEndTime"))
                        .or_else(|| obj.get("expireTime")),
                )
                .map(to_sec)
                .unwrap_or(0);
                if end_time > 0 {
                    end_time > ref_now
                } else if let Some(dur) = parse_i64(obj.get("duration")) {
                    let start = parse_i64(obj.get("startTime").or_else(|| obj.get("start_time")))
                        .map(to_sec)
                        .unwrap_or(0);
                    if dur < 0 || dur == 0 {
                        true
                    } else if start > 0 {
                        start.saturating_add(dur) > ref_now
                    } else if dur > 1_000_000_000 {
                        // Một số phiên bản trả timestamp hết hạn trực tiếp vào `duration`.
                        to_sec(dur) > ref_now
                    } else {
                        dur > 0
                    }
                } else {
                    true
                }
            } else {
                true
            };
            if active && seen.insert(id.clone()) {
                out.push(id);
            }
        }
    }
    out
}

/// Nhận diện chuỗi JSON thô (`{"phone":...,"qrCodeUrl":...}` hoặc mảng object)
/// để các đường rút `description`/`title` không bao giờ ghi payload JSON vào cột `text` hiển thị.
pub(crate) fn looks_like_raw_json(s: &str) -> bool {
    let t = s.trim();
    if t.len() < 2 {
        return false;
    }
    let is_obj = t.starts_with('{') && t.ends_with('}');
    let is_arr = t.starts_with('[') && t.ends_with(']') && t.contains("\":");
    if !is_obj && !is_arr {
        return false;
    }
    serde_json::from_str::<Value>(t)
        .map(|v| v.is_object() || v.is_array())
        .unwrap_or(false)
}

/// Rút text hiển thị từ `content` dạng object mà không để `"description": ""` che mất `"title"`
/// hoặc ghi nhầm chuỗi JSON thô (`{"phone":...,"qrCodeUrl":...}`) vào cột `text`.
pub(crate) fn object_content_text(o: &serde_json::Map<String, Value>, msg_type: &str) -> String {
    let action = o
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let is_rtf = action.eq_ignore_ascii_case("rtf");
    let is_contact = action.eq_ignore_ascii_case("recommened.user")
        || action.eq_ignore_ascii_case("recommend.user")
        || matches!(msg_type, "chat.contact" | "chat.vcard");
    let non_empty = |k: &str| {
        o.get(k)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty() && !looks_like_raw_json(s))
            .map(str::to_string)
    };
    if is_contact {
        let cap_from_desc = o
            .get("description")
            .and_then(Value::as_str)
            .filter(|s| looks_like_raw_json(s))
            .and_then(|s| serde_json::from_str::<Value>(s.trim()).ok())
            .and_then(|v| {
                v.get("caption")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|c| !c.is_empty() && !looks_like_raw_json(c))
                    .map(str::to_string)
            });
        return cap_from_desc
            .or_else(|| non_empty("title").map(|nm| format!("[Danh thiếp] {nm}")))
            .unwrap_or_else(|| "[Danh thiếp]".to_string());
    }
    if action.eq_ignore_ascii_case("zinstant.bankcard") {
        return "[Tài khoản ngân hàng]".to_string();
    }
    let action_low = action.to_ascii_lowercase();
    let raw_title = o.get("title").and_then(Value::as_str).map(str::trim).unwrap_or("");
    let is_call = action_low.contains("call")
        || raw_title.eq_ignore_ascii_case("sendBubbleMessage")
        || raw_title.eq_ignore_ascii_case("sendGroupCallMessage");
    if is_call {
        return non_empty("description")
            .filter(|d| {
                !d.eq_ignore_ascii_case("sendBubbleMessage")
                    && !d.eq_ignore_ascii_case("sendGroupCallMessage")
            })
            .unwrap_or_else(|| "[Cuộc gọi]".to_string());
    }
    let found = if is_rtf {
        non_empty("title").or_else(|| non_empty("description"))
    } else {
        non_empty("description").or_else(|| non_empty("title"))
    };
    found.unwrap_or_else(|| media_label(msg_type).to_string())
}

/// Chuẩn hoá số điện thoại đính kèm danh thiếp (tối đa 32 ký tự, chỉ cho phép số và ký tự định dạng SĐT).
fn sanitize_contact_card_phone(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 32 {
        return None;
    }
    if trimmed.chars().any(|c| {
        c.is_control()
            || !(c.is_ascii_digit() || matches!(c, '+' | '-' | ' ' | '(' | ')' | '.'))
    }) {
        return None;
    }
    if !trimmed.chars().any(|c| c.is_ascii_digit()) {
        return None;
    }
    Some(trimmed.to_string())
}

/// Dựng chuỗi JSON `msgInfo` gửi danh thiếp (`msgType = 6`), tuỳ chọn đính kèm `phone`.
fn build_contact_card_msg_info(contact_uid: &str, qr_url: &str, phone: Option<&str>) -> String {
    let mut obj = serde_json::Map::new();
    obj.insert("contactUid".into(), json!(contact_uid));
    obj.insert("qrCodeUrl".into(), json!(qr_url));
    if let Some(p) = phone.and_then(sanitize_contact_card_phone) {
        obj.insert("phone".into(), json!(p));
    }
    Value::Object(obj).to_string()
}

/// Kiểm tra `error_code` từ phản hồi API (khác 0 → trả lỗi rõ ràng kèm thông điệp).
/// Rút `qrCodeUrl` của `uid` từ phản hồi `mget-qr` (máy chủ có thể bọc trong `data`, kể cả dạng chuỗi JSON).
fn extract_card_qr_url(resp: &Value, uid: &str) -> Option<String> {
    fn pick(v: &Value, uid: &str) -> Option<String> {
        v.get(uid)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|u| !u.is_empty())
            .map(str::to_string)
    }
    if let Some(u) = pick(resp, uid) {
        return Some(u);
    }
    let data = resp.get("data")?;
    if let Some(u) = pick(data, uid) {
        return Some(u);
    }
    let parsed: Value = serde_json::from_str(data.as_str()?).ok()?;
    pick(&parsed, uid).or_else(|| parsed.get("data").and_then(|d| pick(d, uid)))
}

fn quote_rejected(result: &zalo_core::Result<Value>) -> bool {
    match result {
        // pc_decode_envelope dùng -1 khi thiếu error_code. Không gửi lại nếu chưa rõ kết quả.
        Err(zalo_core::ZaloApiError::Coded { code, .. }) => !matches!(code, -1 | 0),
        Ok(inner) => check_zalo_ec(inner, "Gửi tin nhắn").is_err(),
        Err(_) => false,
    }
}

fn check_zalo_ec(resp: &Value, op: &str) -> Result<(), String> {
    let ec = resp
        .get("error_code")
        .or_else(|| resp.pointer("/data/error_code"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    if ec != 0 {
        let msg = resp
            .get("error_message")
            .or_else(|| resp.pointer("/data/error_message"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if msg.is_empty() {
            return Err(format!("{op} thất bại (mã lỗi {ec})"));
        }
        return Err(format!("{op} thất bại ({ec}): {msg}"));
    }
    Ok(())
}

/// Xây dựng bộ tham số `(mforward_type, single_forward_type, msgInfo)` theo loại nội dung chuyển tiếp.
fn build_forward_payload(msg_type: &str, message: &Value) -> (&'static str, i64, Value) {
    let kind = msg_type.trim().to_ascii_lowercase();
    let clean_url = |u: &str| -> String {
        let s = u.trim().trim_start_matches("jxl://");
        if let Some(rest) = s.strip_prefix("http://") {
            format!("https://{rest}")
        } else {
            s.to_string()
        }
    };
    let sfield = |keys: &[&str]| -> String {
        for k in keys {
            if let Some(v) = message.get(*k).and_then(Value::as_str) {
                if !v.trim().is_empty() {
                    return v.trim().to_string();
                }
            }
        }
        String::new()
    };
    let params: Value = match message.get("params") {
        Some(Value::String(s)) => serde_json::from_str(s).unwrap_or(Value::Null),
        Some(v @ Value::Object(_)) => v.clone(),
        _ => Value::Null,
    };
    let pnum = |k: &str| -> i64 {
        params
            .get(k)
            .or_else(|| message.get(k))
            .and_then(|x| x.as_i64().or_else(|| x.as_str()?.parse().ok()))
            .unwrap_or(0)
    };
    let pstr = |k: &str| -> String {
        params
            .get(k)
            .or_else(|| message.get(k))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string()
    };

    match kind.as_str() {
        "chat.photo" | "chat.doodle" | "2" => {
            let ori = clean_url(&sfield(&["href", "oriUrl", "hdUrl", "rawUrl", "url", "thumb"]));
            let thumb = clean_url(&sfield(&["thumb", "thumbUrl", "href", "url"]));
            let hd = clean_url(&sfield(&["hdUrl", "href", "oriUrl", "url"]));
            let info = json!({
                "title": sfield(&["title", "description"]),
                "oriUrl": ori,
                "thumbUrl": thumb,
                "hdUrl": if hd.is_empty() { ori } else { hd },
                "width": pnum("width").max(1),
                "height": pnum("height").max(1),
                "fileSize": pnum("fileSize"),
                "hdSize": pnum("hdSize"),
                "thumbSize": pnum("thumbSize"),
            });
            ("1", 2, info)
        }
        "share.file" | "1" if !sfield(&["href", "url"]).is_empty() && kind == "share.file" => {
            let title = sfield(&["title", "fileName"]);
            let ext = title.rsplit('.').next().unwrap_or("").to_string();
            let f_type = pnum("fType").max(1);
            let mut info = json!({
                "url": clean_url(&sfield(&["href", "url"])),
                "fileName": title,
                "extension": if pstr("fileExt").is_empty() { ext } else { pstr("fileExt") },
                "checksum": pstr("checksum"),
                "size": pnum("fileSize").max(pnum("size")).max(pnum("totalSize")),
                "fType": f_type,
            });
            let fdata = match params.get("fdata").or_else(|| message.get("fdata")) {
                Some(Value::String(s)) => s.trim().to_string(),
                Some(v @ Value::Object(_)) => v.to_string(),
                _ => String::new(),
            };
            if !fdata.is_empty() {
                info["fdata"] = json!(fdata);
            }
            let file_count = pnum("fileCount");
            if file_count > 0 {
                info["fileCount"] = json!(file_count);
            }
            ("1", 1, info)
        }
        "chat.video.msg" | "5" => {
            let info = json!({
                "videoUrl": clean_url(&sfield(&["href", "videoUrl", "url"])),
                "thumbUrl": clean_url(&sfield(&["thumb", "thumbUrl"])),
                "duration": pnum("duration"),
                "width": pnum("video_width").max(pnum("width")),
                "height": pnum("video_height").max(pnum("height")),
                "fileSize": pnum("fileSize"),
                "title": sfield(&["title", "description"]),
            });
            ("1", 5, info)
        }
        "chat.gif" | "4" => {
            let info = json!({
                "gifUrl": clean_url(&sfield(&["href", "gifUrl", "url"])),
                "thumbUrl": clean_url(&sfield(&["thumb", "thumbUrl", "href"])),
                "width": pnum("width"),
                "height": pnum("height"),
                "fileSize": pnum("fileSize"),
            });
            ("1", 4, info)
        }
        "chat.voice" | "chat.voice.msg" | "3" => {
            let info = json!({
                "voiceUrl": clean_url(&sfield(&["href", "voiceUrl", "url"])),
                "duration": pnum("duration").max(pnum("length")),
            });
            ("1", 3, info)
        }
        "chat.sticker" | "9" => {
            let info = json!({
                "emoId": pnum("id").max(pnum("emoId")),
                "catId": pnum("catId").max(pnum("cateId")),
                "type": pnum("type").max(7),
                "extInfo": "",
            });
            ("2", 9, info)
        }
        "chat.link" | "chat.recommended" | "10" if !sfield(&["href", "link", "url"]).is_empty() => {
            let link = sfield(&["href", "link", "url"]);
            let title = sfield(&["title"]);
            let info = json!({
                "link": link,
                "linkTitle": if title.is_empty() { link.clone() } else { title.clone() },
                "linkDesc": sfield(&["description", "linkDesc"]),
                "linkThumb": clean_url(&sfield(&["thumb", "linkThumb"])),
                "linkType": 0,
                "extData": message.get("params").cloned().unwrap_or(Value::String(String::new())),
                "message": if title.is_empty() { link } else { title },
            });
            ("3", 10, info)
        }
        _ => {
            let plain = match message {
                Value::String(s) => s.clone(),
                Value::Object(_) => sfield(&["text", "message", "title", "description"]),
                other => other.to_string(),
            };
            ("1", 8, json!({ "message": plain }))
        }
    }
}

/// Bảng ánh xạ mã số `CLI_MSG_TYPE_*` dùng cho `qmsgType` và `topic.params`.
fn msg_type_num(msg_type: &str) -> i64 {
    let t = msg_type.trim().to_ascii_lowercase();
    if let Ok(n) = t.parse::<i64>() {
        return n;
    }
    match t.as_str() {
        "" | "text" | "webchat" => 1,
        "chat.voice" => 31,
        "chat.photo" => 32,
        "chat.sticker" => 36,
        "chat.doodle" => 37,
        "chat.recommended" => 38,
        "chat.link" => 40,
        "chat.location.new" | "chat.location" => 43,
        "chat.video.msg" => 44,
        "chat.undo" => 45,
        "share.file" => 46,
        "chat.gif" => 49,
        "chat.webcontent" => 52,
        "chat.webcontent.v2" => 61,
        _ => 1,
    }
}

/// Map emoji UI sang (rIcon, rType) kiểu Zalo (source luôn 6).
/// Bảng ánh xạ đầy đủ các biểu tượng cảm xúc hỗ trợ trên tin nhắn.
fn reaction_code(emoji: &str) -> (&str, i64) {
    match emoji {
        // rỗng = gỡ tất cả cảm xúc của mình trên tin (chuẩn giao thức: rIcon "", rType -1;
        // rType 0 là HAHA `:>` nên KHÔNG dùng 0 khi gỡ cảm xúc!).
        "" => ("", -1),
        "❤" | "️❤" | "❤️" | "/-heart" => ("/-heart", 5),
        "👍" | "/-strong" => ("/-strong", 3),
        "👎" | "/-weak" => ("/-weak", 4),
        "😂" | ":')" => (":')", 7),
        "😮" | ":o" => (":o", 32),
        "😢" | ":-(" | ":-(( " | ":-(((" => (":-(( ", 2),
        // Picker gửi mã không có dấu cách cuối; server canonical là `:-(( `.
        other if other == concat!(":-", "(", "(") => (":-(( ", 2),
        "😡" | ":-h" => (":-h", 20),
        "😆" | ":>" => (":>", 0),
        "😘" | ":-*" => (":-*", 8),
        ";xx" => (";xx", 29),
        "/-rose" => ("/-rose", 120),
        "/-beer" => ("/-beer", 99),
        "/-ok" => ("/-ok", 68),
        "/-thanks" => ("/-thanks", 70),
        "/-clap" | ":handclap" => (":handclap", 46),
        "/-v" => ("/-v", 69),
        "/-cake" | "/-bd" => ("/-bd", 126),
        "/-coffee" => ("/-coffee", 98),
        "/-punch" => ("/-punch", 71),
        "/-share" => ("/-share", 72),
        "/-dig" | ":-dig" => (":-dig", 42),
        "/-fade" => ("/-fade", 121),
        "/-li" => ("/-li", 67),
        "/-bome" => ("/-bome", 127),
        "/-shit" => ("/-shit", 66),
        "/-break" => ("/-break", 65),
        "/-no" => ("/-no", 131),
        "/-bad" => ("/-bad", 132),
        "/-loveu" => ("/-loveu", 133),
        "_()_" => ("_()_", 73),
        ":d" | ";-d" => (";-d", 23),
        ";)" | ";-)" => (";-)", 45),
        ":p" | ";-/" => (";-/", 51),
        "b-)" => ("b-)", 26),
        ":$" | ";-s" => (";-s", 54),
        "x-)" => ("x-)", 21),
        "8-)" => ("8-)", 22),
        ":))" => (":))", 62),
        "$-)" => ("$-)", 63),
        // Mã Zalo thô khác: giữ nguyên, rType 0.
        other if other.starts_with("/-") || other.starts_with(':') || other.starts_with(';') || other.starts_with('_') => (other, 0),
        _ => ("/-heart", 5),
    }
}

/// Nhận diện bạn/OA từ metadata danh bạ. `type != 0` là tín hiệu chính (hành
/// vi cũ); thêm các cờ official phổ biến trong case server gắn trường rõ ràng;
/// fallback theo tên chỉ khớp mẫu đặc trưng — không suy đoán từ mọi tên có
/// chữ "OA" để tránh dương tính trên tài khoản cá nhân.
pub(crate) fn friend_is_oa(f: &Value, name: &str, ftype: i64) -> bool {
    if ftype != 0 {
        return true;
    }
    let truthy = |k: &str| match f.get(k) {
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_i64().unwrap_or(0) != 0,
        Some(Value::String(s)) => !s.is_empty() && s != "0",
        _ => false,
    };
    let has_oa_info = f
        .get("oaInfo")
        .map(|v| v.is_object() && !v.as_object().map(|o| o.is_empty()).unwrap_or(true))
        .unwrap_or(false);
    truthy("isOfficial")
        || truthy("isOA")
        || truthy("oa")
        || truthy("officialAccount")
        || has_oa_info
        || oa_name_hint(name)
}

/// Tên chỉ là OA khi mở đầu bằng mẫu rất đặc trưng ("OA ...", "oa-...") hoặc
/// chuỗi chính thức của Zalo.
fn oa_name_hint(name: &str) -> bool {
    let lower = name.trim().to_lowercase();
    lower.starts_with("oa ")
        || lower.starts_with("oa-")
        || lower.contains("official account")
        || lower.contains("tài khoản chính thức")
}

/// Tín hiệu OA trong payload tin: `chat.webcontent[.v2]`/ZInstant chứa trường
/// cấu trúc của OA (`oaId`, `bizId`, domain oa.zalo.me). Webchat thường không
/// được soi — liên kết ngẫu nhiên không thành OA.
pub(crate) fn content_hints_oa(msg_type: &str, content: &str) -> bool {
    // Thẻ số tài khoản ngân hàng cá nhân (`zinstant.bankcard`) gửi giữa người với người
    // dùng chung khung ZInstant nên tuyệt đối không coi là OA.
    if content.contains("zinstant.bankcard") || content.contains("\"bankcard\"") {
        return false;
    }
    let is_card = msg_type == "chat.webcontent"
        || msg_type == "chat.webcontent.v2"
        || msg_type == "chat.list.action"
        || content.contains("zinstantData")
        || content.contains("zinstantMsg")
        || content.contains("l.a.header.only");
    if !is_card {
        return false;
    }
    content.contains("oaId")
        || content.contains("\"bizId\"")
        || content.contains("oa.zalo.me")
        || content.contains("official-account")
        || content.contains("broadcastId")
        || content.contains("zinst-stc.zadn.vn")
        || content.contains("zinstantdata_id")
        || content.contains("l.a.header.only")
}

/// Định dạng dòng xem trước tin nhắn cuối ở danh sách hội thoại:
/// - Tin của chính mình → `Bạn: <nội dung>`
/// - Tin nhóm của người khác (có tên thật, không phải globalId/uid thô) → `<Tên>: <nội dung>`
pub(crate) fn format_sidebar_preview(
    is_group: bool,
    direction: &str,
    sender: &str,
    text: &str,
) -> String {
    let body = text.trim();
    if body.is_empty() {
        return String::new();
    }
    if direction == "me" {
        if body.starts_with("Bạn:") || body.starts_with("You:") {
            body.to_string()
        } else {
            format!("Bạn: {body}")
        }
    } else if is_group {
        let s = sender.trim();
        let valid_name = !s.is_empty()
            && !looks_like_global_id(s)
            && !s.bytes().all(|b| b.is_ascii_digit());
        if valid_name && !body.starts_with(&format!("{s}:")) {
            format!("{s}: {body}")
        } else {
            body.to_string()
        }
    } else {
        body.to_string()
    }
}

/// Nhóm? Bản thuần function của `AppCore::is_group` (registry + heuristic).
fn thread_is_group(thread_id: &str, group_ids: &std::collections::HashSet<String>) -> bool {
    is_group_thread(thread_id) || group_ids.contains(thread_id)
}

/// Gộp mọi nguồn thread thành danh sách duy nhất, deterministic:
/// - `out` (bạn bè/nhóm từ API) nhận overlay registry: `hidden`/muted/pinned/
///   oa/cloud, avatar + tên đã nhớ, preview khi server thiếu.
/// - Thêm id chỉ có trong `last_by_thread` (người lạ, Cloud của tôi) hoặc chỉ
///   có trong registry sync — thread đồng bộ từ điện thoại mà
///   `get-last-msgs` không trả vẫn hiện.
/// - Mọi dòng đều có khoá `hidden` (backend không lọc ẩn; UI quyết định).
/// - Preview lấy từ bản tin mới nhất còn hiệu lực: so ts giữa server/registry/
///   SQLite (`latest_preview` đã bỏ `chat.delete` và tin bị xoá).
/// - Số chưa đọc: nguồn nào cũng không được cộng dồn (tránh đếm kép giữa
///   server `get-last-msgs`, registry và cache SQLite) — lấy MAX:
///   * mốc đọc server (`clearUnreads[].lastMsgId`) là căn cứ chính thức: số
///     tin `them` trong cache có ts SAU mốc, tối thiểu floor 1 khi server
///     báo thread còn unread;
///   * không có mốc: dùng bộ đếm registry (tăng theo tin realtime, reset khi
///     mở thread) và gợi ý `paramsExt.countUnread` của server — MAX của chúng,
///     không cộng.
/// - Kết quả được ghi ngược registry để số đếm sống qua restart và khớp giữa
///   các lần refresh.
/// Sắp xếp: lastTs giảm dần, rồi tên, rồi id — ổn định tuyệt đối.
#[allow(clippy::too_many_arguments)]
pub(crate) fn merge_thread_sources(
    out: &mut Vec<Value>,
    last_by_thread: &std::collections::HashMap<String, (String, i64, i64)>,
    unread: &std::collections::HashSet<String>,
    watermarks: &std::collections::HashMap<String, String>,
    registry: &[crate::db::ConversationRow],
    db: &crate::db::Db,
    me_uid: &str,
    names: &std::collections::HashMap<String, String>,
    group_ids: &std::collections::HashSet<String>,
) {
    let reg: std::collections::HashMap<&str, &crate::db::ConversationRow> =
        registry.iter().map(|r| (r.id.as_str(), r)).collect();

    // 1) Overlay registry lên các dòng API đã có.
    for t in out.iter_mut() {
        let id = t
            .get("id")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string();
        let r = reg.get(id.as_str());
        let hidden = t.get("hidden").and_then(Value::as_bool).unwrap_or(false)
            || r.map(|x| x.hidden).unwrap_or(false);
        t["hidden"] = json!(hidden);
        let Some(r) = r else { continue };
        if r.muted {
            t["muted"] = json!(true);
        }
        if r.pinned {
            t["pinned"] = json!(true);
        }
        if r.conv_type == "oa" {
            t["oa"] = json!(true);
        }
        if r.conv_type == "group" {
            t["group"] = json!(true);
        }
        if r.conv_type == "cloud" || (!me_uid.is_empty() && id == me_uid) {
            t["cloud"] = json!(true);
        }
        if t.get("avatar")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .is_empty()
            && !r.avatar.trim().is_empty()
        {
            t["avatar"] = json!(r.avatar.clone());
        }
        // Sĩ số nhóm đã persist (getlg/getmg) — header hiện "N thành viên"
        // ngay cả khi chưa mở panel thông tin.
        if t.get("group").and_then(Value::as_bool).unwrap_or(false)
            && t.get("member").and_then(Value::as_i64).unwrap_or(0) <= 0
            && r.member_count > 0
        {
            t["member"] = json!(r.member_count);
        }
        // Avatar ghép nhóm đã persist (tối đa 4 thành viên) nếu dòng chưa có.
        if t.get("group").and_then(Value::as_bool).unwrap_or(false) && !r.member_avatars.is_empty() {
            let has_avs = t
                .get("memberAvatars")
                .and_then(Value::as_array)
                .map(|a| !a.is_empty())
                .unwrap_or(false);
            if !has_avs {
                t["memberAvatars"] = json!(r.member_avatars);
            }
        }
        // API fallback tên = id; registry nhớ tên thật (sync/bạn bè cũ).
        let name_is_fallback = t.get("name").and_then(|x| x.as_str()) == Some(id.as_str())
            || t.get("name").and_then(|x| x.as_str()).unwrap_or("").trim().is_empty();
        if name_is_fallback && !r.name.trim().is_empty() {
            t["name"] = json!(r.name.clone());
        }
        // Server thiếu tin cuối → dùng bản registry lưu (sync kể cả khi
        // get-last-msgs bỏ sót thread này), NHƯNG tuyệt đối bỏ qua nếu tin cuối
        // trong `conversations` đang trỏ tới một tin đã bị người dùng ẩn/xoá (`[MED-01]`).
        let reg_last_suppressed = registry_last_is_hidden_or_deleted(db, r);
        let cur_ts = t.get("lastTs").and_then(|x| x.as_i64()).unwrap_or(0);
        if !reg_last_suppressed {
            if r.last_ts > cur_ts {
                t["lastTs"] = json!(r.last_ts);
                if !r.last_text.trim().is_empty() {
                    t["last"] = json!(r.last_text.clone());
                }
            } else if r.last_ts == cur_ts
                && t.get("last")
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .trim()
                    .is_empty()
                && !r.last_text.trim().is_empty()
            {
                t["last"] = json!(r.last_text.clone());
            }
        }
    }

    // Số chưa đọc + ghi ngược registry (một lần mỗi thread, gồm cả dòng
    // derived bên dưới — key là id thread).
    let mut computed: std::collections::HashMap<String, i64> =
        std::collections::HashMap::new();
    for t in out.iter_mut() {
        let id = t
            .get("id")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string();
        let hint = last_by_thread
            .get(&id)
            .map(|(_, _, c)| *c)
            .unwrap_or(0);
        let n = resolve_unread(
            reg.get(id.as_str()).copied(),
            hint,
            unread.contains(&id),
            watermarks.get(&id).map(String::as_str),
            db,
            &id,
        );
        t["unread"] = json!(n);
        computed.insert(id, n);
    }
    persist_unread(db, &computed, &reg);

    // 2) Bổ sung id chưa có trong `out`.
    let known: std::collections::HashSet<String> = out
        .iter()
        .filter_map(|t| t.get("id").and_then(|x| x.as_str()).map(str::to_string))
        .collect();
    let mut candidates: std::collections::BTreeSet<&str> = std::collections::BTreeSet::new();
    for id in last_by_thread.keys().map(|k| k.as_str()) {
        candidates.insert(id);
    }
    for r in registry {
        candidates.insert(&r.id);
    }
    let extra_ids: Vec<String> = candidates
        .iter()
        .copied()
        .filter(|id| !id.is_empty() && *id != "0" && !known.contains(*id))
        .map(str::to_string)
        .collect();
    let extra_previews = db.latest_previews_batch(&extra_ids);
    for id in candidates {
        if id.is_empty() || id == "0" || known.contains(id) {
            continue;
        }
        let r = reg.get(id);
        // Preview = nguồn có ts lớn nhất; bằng ts thì ưu tiên server, rồi
        // registry, rồi SQLite. SQLite qua `latest_previews_batch` (đã loại
        // `chat.delete` + tin bị xoá).
        let mut preview = String::new();
        let mut ts = 0i64;
        let mut count = 0i64;
        if let Some((text, t2, c)) = last_by_thread.get(id) {
            ts = *t2;
            count = *c;
            if !text.trim().is_empty() {
                preview = text.chars().take(120).collect();
            }
        }
        if let Some(r) = r {
            if !registry_last_is_hidden_or_deleted(db, r)
                && (r.last_ts > ts || (r.last_ts == ts && preview.trim().is_empty()))
            {
                if r.last_ts >= ts && !r.last_text.trim().is_empty() {
                    preview = r.last_text.clone();
                }
                ts = ts.max(r.last_ts);
            }
            // Lưu ý: KHÔNG gộp r.unread vào `count` — bộ đếm registry đi qua
            // `resolve_unread` riêng (nguồn registry), gộp vào hint sẽ đếm kép.
        }
        let cloud = (!me_uid.is_empty() && id == me_uid)
            || r.map(|x| x.conv_type == "cloud").unwrap_or(false);
        let group = r.map(|x| x.conv_type == "group").unwrap_or(false)
            || thread_is_group(id, group_ids);
        let oa = r.map(|x| x.conv_type == "oa").unwrap_or(false);
        if let Some((mt, text, t2, dir, sender)) = extra_previews.get(id) {
            let t2 = *t2;
            if t2 > 0 && t2 >= ts {
                let label = if text.trim().is_empty() || text == "[Tin nhắn]" {
                    media_label(mt).to_string()
                } else {
                    text.chars().take(120).collect()
                };
                let formatted = format_sidebar_preview(group, dir, sender, &label);
                if !formatted.is_empty() {
                    preview = formatted;
                }
                ts = t2;
            }
        }
        let remembered = r
            .map(|x| x.name.clone())
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                names
                    .get(id)
                    .filter(|s| !s.trim().is_empty())
                    .cloned()
            });
        let name = if !me_uid.is_empty() && id == me_uid {
            "Cloud của tôi".to_string()
        } else if cloud {
            remembered.unwrap_or_else(|| "Cloud của tôi".to_string())
        } else if let Some(n) = remembered {
            n
        } else if group {
            format!("Nhóm {id}")
        } else if id.len() > 6 {
            format!("Người dùng …{}", &id[id.len() - 4..])
        } else {
            format!("Người dùng {id}")
        };
        // Không có gì để hiển thị và registry không nói gì về thread → bỏ
        // (thread sync thuần vẫn có last_ts/tên từ conversation phase).
        if ts == 0 && preview.is_empty() && r.map(|x| x.name.is_empty() && !x.hidden).unwrap_or(true)
        {
            continue;
        }
        let hidden = r.map(|x| x.hidden).unwrap_or(false);
        // Cùng công thức với dòng API phía trên — không đếm kép giữa
        // server/registry/cache; kết quả ghi ngược registry.
        let unread_n = resolve_unread(
            r.copied(),
            count,
            unread.contains(id),
            watermarks.get(id).map(String::as_str),
            db,
            id,
        );
        computed.insert(id.to_string(), unread_n);
        let member_avatars: Vec<String> = if group {
            r.map(|x| x.member_avatars.clone()).unwrap_or_default()
        } else {
            Vec::new()
        };
        out.push(json!({
            "id": id,
            "name": name,
            "last": preview,
            "lastTs": ts,
            "unread": unread_n,
            "avatar": r.map(|x| x.avatar.clone()).unwrap_or_default(),
            "memberAvatars": member_avatars,
            "group": group,
            "oa": oa,
            "cloud": cloud,
            "isFriend": false,
            "hidden": hidden,
            "muted": r.map(|x| x.muted).unwrap_or(false),
            "pinned": r.map(|x| x.pinned).unwrap_or(false),
            "member": r.map(|x| x.member_count).unwrap_or(0),
            "derived": true,
        }));
    }
    persist_unread(db, &computed, &reg);

    out.sort_by(|a, b| {
        let ta = a["lastTs"].as_i64().unwrap_or(0);
        let tb = b["lastTs"].as_i64().unwrap_or(0);
        tb.cmp(&ta).then_with(|| {
            a["name"]
                .as_str()
                .unwrap_or("")
                .cmp(b["name"].as_str().unwrap_or(""))
        }).then_with(|| {
            a["id"]
                .as_str()
                .unwrap_or("")
                .cmp(b["id"].as_str().unwrap_or(""))
        })
    });
}

enum FriendConvMode {
    None,
    Cloud,
    Oa,
    ExistingUser,
}

struct FriendDbEntry {
    uid: String,
    name: String,
    avatar: String,
    mode: FriendConvMode,
}

/// Lưu hàng loạt `send2me_id`, `user_names` và `conversations` cho hàng nghìn bạn bè / hồ sơ
/// trong ĐÚNG 1 transaction `Immediate` (~2ms cho 2.000 dòng thay vì 4.000–10.000 lệnh autocommit).
fn batch_persist_friend_identities(
    db: &crate::db::Db,
    send2me_id: Option<&str>,
    entries: &[FriendDbEntry],
) {
    if send2me_id.is_none() && entries.is_empty() {
        return;
    }
    let Ok(mut conn) = db.conn.lock() else {
        return;
    };
    let Ok(tx) = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate) else {
        return;
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    if let Some(cid) = send2me_id.filter(|s| !s.trim().is_empty()) {
        let _ = tx.execute(
            "INSERT INTO settings (key, value) VALUES ('send2me_id', ?1)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            rusqlite::params![cid.trim()],
        );
    }
    {
        let mut ins_user = tx
            .prepare_cached(
                "INSERT INTO user_names (uid, name) VALUES (?1, ?2)
                 ON CONFLICT(uid) DO UPDATE SET name = excluded.name",
            )
            .ok();
        let mut up_conv = tx
            .prepare_cached(
                "INSERT INTO conversations (id, name, avatar, conv_type, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(id) DO UPDATE SET
                    name = CASE WHEN conversations.conv_type = 'group' OR trim(excluded.name) = '' THEN conversations.name ELSE excluded.name END,
                    avatar = CASE WHEN conversations.conv_type = 'group' OR trim(excluded.avatar) = '' THEN conversations.avatar ELSE excluded.avatar END,
                    conv_type = CASE
                        WHEN excluded.conv_type = 'unknown' THEN conversations.conv_type
                        WHEN excluded.conv_type = 'cloud' AND conversations.conv_type IN ('unknown', 'user') THEN 'cloud'
                        WHEN excluded.conv_type = 'oa' AND conversations.conv_type IN ('unknown', 'user') THEN 'oa'
                        WHEN excluded.conv_type = 'group' AND conversations.conv_type IN ('unknown', 'user') THEN 'group'
                        WHEN conversations.conv_type = 'unknown' OR excluded.conv_type = conversations.conv_type THEN excluded.conv_type
                        ELSE conversations.conv_type END,
                    updated_at = excluded.updated_at",
            )
            .ok();
        let mut upd_existing = tx
            .prepare_cached(
                "UPDATE conversations SET
                    name = CASE WHEN trim(?2) = '' THEN name ELSE ?2 END,
                    avatar = CASE WHEN trim(?3) = '' THEN avatar ELSE ?3 END,
                    conv_type = CASE WHEN conv_type IN ('unknown', 'oa') THEN 'user' ELSE conv_type END,
                    updated_at = ?4
                 WHERE id = ?1 AND conv_type NOT IN ('group', 'cloud')",
            )
            .ok();
        for e in entries {
            let uid = e.uid.trim();
            let name = e.name.trim();
            if uid.is_empty() || uid == "0" {
                continue;
            }
            if !name.is_empty() {
                if let Some(ref mut st) = ins_user {
                    let _ = st.execute(rusqlite::params![uid, name]);
                }
            }
            let av = {
                let a = e.avatar.trim();
                if a.ends_with("/default") { "" } else { a }
            };
            match e.mode {
                FriendConvMode::None => {}
                FriendConvMode::Cloud => {
                    if let Some(ref mut st) = up_conv {
                        let _ = st.execute(rusqlite::params![uid, name, av, "cloud", now]);
                    }
                }
                FriendConvMode::Oa => {
                    if let Some(ref mut st) = up_conv {
                        let _ = st.execute(rusqlite::params![uid, name, av, "oa", now]);
                    }
                }
                FriendConvMode::ExistingUser => {
                    if let Some(ref mut st) = upd_existing {
                        let _ = st.execute(rusqlite::params![uid, name, av, now]);
                    }
                }
            }
        }
    }
    let _ = tx.commit();
}

/// Kiểm tra nhanh (O(1) RAM) xem `conversations.last_*` đang trỏ tới một tin nhắn đã bị ẩn,
/// chuyển vào thùng rác hoặc xoá hay không để không bao giờ lộ nội dung ẩn lên sidebar (`[MED-01]`).
fn registry_last_is_hidden_or_deleted(
    db: &crate::db::Db,
    r: &crate::db::ConversationRow,
) -> bool {
    if r.last_ts <= 0 && r.last_msg_id.trim().is_empty() && r.last_cli_msg_id.trim().is_empty() {
        return false;
    }
    let mid = (!r.last_msg_id.trim().is_empty() && r.last_msg_id != "0")
        .then_some(r.last_msg_id.as_str());
    let cid = (!r.last_cli_msg_id.trim().is_empty() && r.last_cli_msg_id != "0")
        .then_some(r.last_cli_msg_id.as_str());
    db.is_message_trashed_or_hidden(&r.id, mid, cid, r.last_ts)
        || db.is_message_deleted(&r.id, mid, cid, r.last_ts)
}

/// Kiểm tra trên kết nối đọc WAL xem tin `(thread_id, msg_id / cli_msg_id)` trong SQLite đã mang
/// trạng thái thu hồi (`chat.undo` / `recall`) hay chưa, dùng 2 truy vấn đơn khóa B-Tree `O(log N)`
/// (tuyệt đối không dùng mệnh đề `OR` có điều kiện) để chặn tin gốc đến trễ ghi đè lại văn bản nhạy cảm.
pub(crate) fn is_message_recalled_in_db(
    db: &crate::db::Db,
    thread_id: &str,
    msg_id: Option<&str>,
    cli_msg_id: Option<&str>,
) -> bool {
    let mid = msg_id.map(str::trim).filter(|s| !s.is_empty() && *s != "0");
    let cid = cli_msg_id
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "0");
    if mid.is_none() && cid.is_none() {
        return false;
    }
    db.with_read(|conn| {
        if let Some(m) = mid {
            let mt: Option<String> = conn
                .query_row(
                    "SELECT COALESCE(msg_type,'') FROM messages WHERE thread_id = ?1 AND msg_id = ?2 LIMIT 1",
                    rusqlite::params![thread_id, m],
                    |r| r.get(0),
                )
                .ok();
            if matches!(mt.as_deref(), Some("chat.undo" | "recall")) {
                return true;
            }
        }
        if let Some(c) = cid {
            let mt: Option<String> = conn
                .query_row(
                    "SELECT COALESCE(msg_type,'') FROM messages WHERE thread_id = ?1 AND cli_msg_id = ?2 LIMIT 1",
                    rusqlite::params![thread_id, c],
                    |r| r.get(0),
                )
                .ok();
            if matches!(mt.as_deref(), Some("chat.undo" | "recall")) {
                return true;
            }
        }
        false
    })
    .unwrap_or(false)
}

type PreloadIngestResult = (
    std::collections::HashSet<String>,
    std::collections::HashMap<String, (String, i64, i64)>,
    std::collections::HashMap<String, i64>,
    std::collections::HashMap<String, i64>,
    bool,
    bool,
);

/// Nạp toàn bộ danh sách tin `preloadconvers/get-last-msgs` trên luồng `spawn_blocking`:
/// - Kiểm tra `SessionGuard` chống ghi chéo tài khoản (`[CRIT-02]`);
/// - Gom ghi `user_names` / đăng ký nhóm / `conversations.last_*` theo lô (`[HIGH-01]`);
/// - Ghi nhận `prev_local_ts` cho TẤT CẢ nhóm có `tip_ts > prev_local_ts` trước khi lưu tin ngọn (`[HIGH-04]`);
/// - Bảo toàn `sender_uid` và trạng thái `chat.undo` đã thu hồi (`[CRIT-06]`, `[HIGH-05]`).
fn ingest_preload_messages_blocking(
    core: &AppCore,
    guard: &crate::core::SessionGuard,
    me_uid: &str,
    local_ts_before: &std::collections::HashMap<String, i64>,
    preload_msgs: Vec<(Value, bool, bool)>,
) -> Option<PreloadIngestResult> {
    if !core.check_session_guard(guard) {
        return None;
    }
    let preload_known_names = core.db.user_names();
    let mut unread = std::collections::HashSet::new();
    let mut last_by_thread: std::collections::HashMap<String, (String, i64, i64)> =
        std::collections::HashMap::new();
    let mut new_group_gaps: std::collections::HashMap<String, i64> =
        std::collections::HashMap::new();
    let mut group_tip_ts: std::collections::HashMap<String, i64> =
        std::collections::HashMap::new();
    let mut had_new_1v1 = false;
    let mut had_new_oa = false;
    let mut discovered_groups: Vec<String> = Vec::new();
    let mut user_ops: Vec<FriendDbEntry> = Vec::new();
    let mut conv_last_ops: Vec<(String, String, String, i64, String, String, bool)> = Vec::new();

    for (m, force_group, force_oa) in &preload_msgs {
        if !core.check_session_guard(guard) {
            return None;
        }
        let s = |k: &str| {
            m.get(k)
                .map(|x| match x {
                    Value::String(v) => v.clone(),
                    Value::Number(n) => n.to_string(),
                    _ => String::new(),
                })
                .unwrap_or_default()
        };
        let from = {
            let f = s("uidFrom");
            if !f.is_empty() {
                f
            } else if *force_oa {
                let oa = s("oaId");
                if !oa.is_empty() { oa } else { s("pageId") }
            } else {
                String::new()
            }
        };
        let to = s("idTo");
        let group_flag =
            *force_group || m.get("isGroup").and_then(|x| x.as_bool()).unwrap_or(false);
        let msg_key = s("msgKey");
        let key_is_group = !*force_oa && (msg_key.starts_with("group/") || group_flag);
        let mut thread = if key_is_group {
            if msg_key.is_empty() {
                to.clone()
            } else {
                normalize_group_id(&msg_key)
            }
        } else if *force_oa {
            if !msg_key.is_empty() {
                msg_key
                    .strip_prefix("oa/")
                    .or_else(|| msg_key.strip_prefix("page/"))
                    .or_else(|| msg_key.strip_prefix("oneone/"))
                    .unwrap_or(&msg_key)
                    .to_string()
            } else if from == me_uid || from == "0" {
                to.clone()
            } else if !from.is_empty() {
                from.clone()
            } else {
                to.clone()
            }
        } else if from == me_uid || from == "0" {
            to.clone()
        } else {
            from.clone()
        };
        if let Some(gid) = thread
            .strip_prefix("group/")
            .or_else(|| thread.strip_prefix("oneone/"))
            .or_else(|| thread.strip_prefix("oa/"))
            .or_else(|| thread.strip_prefix("page/"))
        {
            thread = gid.to_string();
        }
        if thread.is_empty() || thread == "0" {
            continue;
        }
        if key_is_group && !discovered_groups.iter().any(|g| g == &thread) {
            discovered_groups.push(thread.clone());
        }
        let msg_type = s("msgType");
        let mentions_val = extract_mentions_from_msg(m);
        let content = embed_oa_extras_in_content(
            embed_meta_in_content(
                m.get("content"),
                m.get("quote"),
                m.get("propertyExt"),
                mentions_val.as_ref(),
            ),
            m,
        );
        let mut text = content_value_text(m.get("content"), &msg_type);
        if should_decode_text(&msg_type, &content, &text) {
            if let Some(decoded) = decode_action_text(&msg_type, &content, &text) {
                if !decoded.trim().is_empty() {
                    text = decoded;
                }
            }
        }
        if text.trim().is_empty() {
            text = media_label(&msg_type).to_string();
        }
        let ts = s("ts").parse::<i64>().unwrap_or(0);
        let count = m
            .pointer("/paramsExt/countUnread")
            .and_then(|x| x.as_i64())
            .unwrap_or(0);
        let prev_local_ts = local_ts_before.get(&thread).copied().unwrap_or(0);
        if ts > prev_local_ts {
            if key_is_group {
                new_group_gaps.entry(thread.clone()).or_insert(prev_local_ts);
                group_tip_ts
                    .entry(thread.clone())
                    .and_modify(|cur| {
                        if ts > *cur {
                            *cur = ts;
                        }
                    })
                    .or_insert(ts);
            } else if *force_oa {
                had_new_oa = true;
            } else {
                had_new_1v1 = true;
            }
        }
        if !text.is_empty() && ts > 0 {
            let mid = {
                let m1 = s("msgId");
                if !m1.is_empty() {
                    m1
                } else {
                    let m2 = s("globalMsgId");
                    if !m2.is_empty() { m2 } else { s("realMsgId") }
                }
            };
            let cid = s("cliMsgId");
            let me = from == me_uid || from == "0";
            if from == "0" && to.is_empty() {
                continue;
            }
            let dname = s("dName");
            let person = if from == "0" {
                me_uid.to_string()
            } else {
                from.clone()
            };
            if !dname.is_empty() && !person.is_empty() && person != "0" {
                user_ops.push(FriendDbEntry {
                    uid: person,
                    name: dname.clone(),
                    avatar: String::new(),
                    mode: FriendConvMode::None,
                });
            }
            if msg_type == "chat.delete" {
                let ids = deleted_ids_from_content(&content);
                if !ids.is_empty() {
                    let (_, touched_tids) = core.db.delete_messages_by_ids_with_threads(&ids);
                    core.db.refresh_conversation_last(&thread);
                    let mut notify_tids = touched_tids;
                    if !thread.trim().is_empty()
                        && thread != "0"
                        && !notify_tids.iter().any(|t| t == &thread)
                    {
                        notify_tids.push(thread.clone());
                    }
                    for dtid in notify_tids {
                        core.emit(
                            "chat-event",
                            json!({
                                "type": "delete",
                                "thread_id": dtid,
                                "ids": ids,
                            }),
                        );
                    }
                }
                continue;
            }
            let mid_opt = if mid.is_empty() { None } else { Some(mid.as_str()) };
            let cid_opt = if cid.is_empty() { None } else { Some(cid.as_str()) };
            if core.db.is_message_deleted(&thread, mid_opt, cid_opt, ts)
                || core.db.is_message_trashed_or_hidden(&thread, mid_opt, cid_opt, ts)
            {
                continue;
            }
            if msg_type == "chat.undo" {
                let ids = recalled_ids_from_content(&content);
                if !ids.is_empty() && core.db.recall_messages_by_ids(&ids) > 0 {
                    text = "Tin nhắn đã được thu hồi".to_string();
                    conv_last_ops.push((
                        thread.clone(),
                        text.clone(),
                        msg_type.clone(),
                        ts,
                        mid,
                        cid,
                        false,
                    ));
                    if count > 0 {
                        unread.insert(thread.clone());
                    }
                    last_by_thread.insert(thread, (text, ts, count));
                    continue;
                }
            }
            let preload_sender: String = if me {
                String::new()
            } else if !dname.is_empty() {
                dname.clone()
            } else if !from.is_empty() && from != "0" {
                preload_known_names
                    .get(&from)
                    .filter(|n| !n.trim().is_empty())
                    .cloned()
                    .unwrap_or_else(|| from.clone())
            } else {
                String::new()
            };
            let sender_uid = if me {
                me_uid.to_string()
            } else {
                from.clone()
            };
            let inserted = core.db.cache_message_with_uid(
                &thread,
                me,
                &preload_sender,
                &sender_uid,
                &text,
                ts,
                mid_opt,
                cid_opt,
                &msg_type,
                &content,
            );
            // Tin tự gửi lưu tạm theo giờ máy này: đổi sang giờ máy chủ (không phát sự kiện:
            // preload chạy nền, giao diện đọc lại từ DB khi mở hội thoại).
            if !matches!(msg_type.as_str(), "chat.delete" | "chat.undo" | "recall") {
                core.db.adopt_server_ts(&thread, mid_opt, ts);
            }
            let already_recalled =
                !inserted && is_message_recalled_in_db(&core.db, &thread, mid_opt, cid_opt);
            if already_recalled {
                text = "Tin nhắn đã được thu hồi".to_string();
            }
            if msg_type != "chat.delete" {
                let eff_type = if already_recalled {
                    "chat.undo".to_string()
                } else {
                    msg_type.clone()
                };
                let label: String = text.chars().take(120).collect();
                let hint_oa = *force_oa || content_hints_oa(&msg_type, &content);
                conv_last_ops.push((thread.clone(), label, eff_type, ts, mid, cid, hint_oa));
            }
        }
        if count > 0 {
            unread.insert(thread.clone());
        }
        last_by_thread.insert(thread, (text, ts, count));
    }

    if !core.check_session_guard(guard) {
        return None;
    }
    if !discovered_groups.is_empty() {
        core.db.merge_group_ids(&discovered_groups);
    }
    if !user_ops.is_empty() || !discovered_groups.is_empty() || !conv_last_ops.is_empty() {
        if let Ok(mut conn) = core.db.conn.lock() {
            if let Ok(tx) =
                conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            {
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs() as i64)
                    .unwrap_or(0);
                {
                    if let Ok(mut ins_u) = tx.prepare_cached(
                        "INSERT INTO user_names (uid, name) VALUES (?1, ?2)
                         ON CONFLICT(uid) DO UPDATE SET name = excluded.name",
                    ) {
                        for u in &user_ops {
                            let uid = u.uid.trim();
                            let nm = u.name.trim();
                            if !uid.is_empty() && !nm.is_empty() {
                                let _ = ins_u.execute(rusqlite::params![uid, nm]);
                            }
                        }
                    }
                    if let Ok(mut ins_grp) = tx.prepare_cached(
                        "INSERT INTO conversations (id, name, avatar, conv_type, updated_at)
                         VALUES (?1, '', '', 'group', ?2)
                         ON CONFLICT(id) DO UPDATE SET
                            conv_type = CASE WHEN conversations.conv_type IN ('unknown', 'user') THEN 'group' ELSE conversations.conv_type END,
                            updated_at = excluded.updated_at",
                    ) {
                        for gid in &discovered_groups {
                            let _ = ins_grp.execute(rusqlite::params![gid, now]);
                        }
                    }
                    if let Ok(mut upd_last) = tx.prepare_cached(
                        "INSERT INTO conversations (id, conv_type, last_text, last_msg_type, last_ts, last_msg_id, last_cli_msg_id, updated_at)
                         VALUES (?1, 'unknown', ?2, ?3, ?4, ?5, ?6, ?7)
                         ON CONFLICT(id) DO UPDATE SET
                            last_text = CASE WHEN excluded.last_ts >= conversations.last_ts AND trim(excluded.last_text) != ''
                                             THEN excluded.last_text ELSE conversations.last_text END,
                            last_msg_type = CASE WHEN excluded.last_ts >= conversations.last_ts
                                             THEN excluded.last_msg_type ELSE conversations.last_msg_type END,
                            last_ts = CASE WHEN excluded.last_ts >= conversations.last_ts THEN excluded.last_ts ELSE conversations.last_ts END,
                            last_msg_id = CASE WHEN excluded.last_ts >= conversations.last_ts AND trim(excluded.last_msg_id) != ''
                                             THEN excluded.last_msg_id ELSE conversations.last_msg_id END,
                            last_cli_msg_id = CASE WHEN excluded.last_ts >= conversations.last_ts AND trim(excluded.last_cli_msg_id) != ''
                                             THEN excluded.last_cli_msg_id ELSE conversations.last_cli_msg_id END,
                            updated_at = excluded.updated_at",
                    ) {
                        for (tid, label, mtype, ts, mid, cid, _) in &conv_last_ops {
                            let _ = upd_last.execute(rusqlite::params![
                                tid.trim(),
                                label.trim(),
                                mtype.trim(),
                                ts,
                                mid.trim(),
                                cid.trim(),
                                now
                            ]);
                        }
                    }
                    if let Ok(mut hint_st) = tx.prepare_cached(
                        "UPDATE conversations SET conv_type = 'oa', updated_at = ?2
                         WHERE id = ?1 AND conv_type = 'unknown'",
                    ) {
                        for (tid, _, _, _, _, _, hint_oa) in &conv_last_ops {
                            if *hint_oa {
                                let _ = hint_st.execute(rusqlite::params![tid.trim(), now]);
                            }
                        }
                    }
                }
                let _ = tx.commit();
            }
        }
    }
    Some((
        unread,
        last_by_thread,
        new_group_gaps,
        group_tip_ts,
        had_new_1v1,
        had_new_oa,
    ))
}

/// Dựng dòng nhóm từ một trang `getlg/v3` `data.groups` + persist danh tính
/// theo lô 1 transaction (tên/avatar/sĩ số thật; fallback id KHÔNG được ghi đè tên đã nhớ).
/// Trả danh sách gid để merge vào registry nhóm.
fn collect_getlg_groups(core: &AppCore, arr: &[Value], out: &mut Vec<Value>) -> Vec<String> {
    let mut group_ids = Vec::with_capacity(arr.len());
    let mut mig_pairs: Vec<(String, String, String)> = Vec::new();
    let mut batch_rows: Vec<(String, String, String, i64, Option<String>)> =
        Vec::with_capacity(arr.len());

    for gr in arr {
        let id = gr
            .get("groupId")
            .and_then(Value::as_str)
            .map(normalize_group_id)
            .unwrap_or_default();
        if id.is_empty() {
            continue;
        }
        group_ids.push(id.clone());
        let total = gr.get("totalMember").and_then(Value::as_i64).unwrap_or(0);
        let server_name = gr
            .get("name")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty());
        let avatar = clean_media_url(
            gr.get("avt")
                .or_else(|| gr.get("avatar"))
                .and_then(Value::as_str)
                .unwrap_or(""),
        );
        if let Some(ggid) = gr
            .get("globalId")
            .or_else(|| gr.get("global_id"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty() && *s != id)
        {
            mig_pairs.push((
                ggid.to_string(),
                id.clone(),
                server_name.unwrap_or("").to_string(),
            ));
        }
        let mem_avs = extract_group_member_avatars(gr);
        let cleaned_avs: Vec<String> = {
            let mut c = Vec::new();
            for raw in &mem_avs {
                let u = raw.trim();
                if !u.is_empty() && !u.ends_with("/default") && !c.iter().any(|x| x == u) {
                    c.push(u.to_string());
                    if c.len() >= 4 {
                        break;
                    }
                }
            }
            c
        };
        let avs_json = (!cleaned_avs.is_empty())
            .then(|| serde_json::to_string(&cleaned_avs).ok())
            .flatten();
        let clean_av = if avatar.trim().ends_with("/default") {
            String::new()
        } else {
            avatar.trim().to_string()
        };
        batch_rows.push((
            id.clone(),
            server_name.unwrap_or("").trim().to_string(),
            clean_av,
            total,
            avs_json,
        ));
        let name = server_name.map(str::to_string).unwrap_or_else(|| id.clone());
        out.push(json!({
            "id": id,
            "name": name,
            "last": "",
            "avatar": avatar,
            "memberAvatars": mem_avs,
            "group": true,
            "isFriend": false,
            "member": total,
        }));
    }
    if !mig_pairs.is_empty() {
        core.db.migrate_global_ids(&mig_pairs, "");
    }
    if !batch_rows.is_empty() {
        if let Ok(mut conn) = core.db.conn.lock() {
            if let Ok(tx) =
                conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            {
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs() as i64)
                    .unwrap_or(0);
                {
                    let mut up_g = tx
                        .prepare_cached(
                            "INSERT INTO conversations (id, name, avatar, conv_type, member_count, updated_at)
                             VALUES (?1, ?2, ?3, 'group', MAX(0, ?4), ?5)
                             ON CONFLICT(id) DO UPDATE SET
                                name = CASE WHEN trim(excluded.name) = '' THEN conversations.name ELSE excluded.name END,
                                avatar = CASE WHEN trim(excluded.avatar) = '' THEN conversations.avatar ELSE excluded.avatar END,
                                conv_type = 'group',
                                member_count = CASE WHEN ?4 > 0 THEN MAX(conversations.member_count, ?4) ELSE conversations.member_count END,
                                updated_at = excluded.updated_at",
                        )
                        .ok();
                    let mut up_avs = tx
                        .prepare_cached(
                            "UPDATE conversations SET member_avatars = ?2 WHERE id = ?1",
                        )
                        .ok();
                    for (id, gname, gav, total, avs_json) in &batch_rows {
                        if let Some(ref mut st) = up_g {
                            let _ = st.execute(rusqlite::params![id, gname, gav, total, now]);
                        }
                        if let (Some(ref mut st), Some(js)) = (&mut up_avs, avs_json.as_deref()) {
                            let _ = st.execute(rusqlite::params![id, js]);
                        }
                    }
                }
                let _ = tx.commit();
            }
        }
    }
    group_ids
}

/// Gid của các dòng nhóm mà tên vẫn là fallback: rỗng, chính id, hay
/// "Nhóm <id>" sinh từ registry. Pure để test.
pub(crate) fn missing_group_name_ids(out: &[Value]) -> Vec<String> {
    let mut ids = Vec::new();
    for t in out {
        let id = t.get("id").and_then(Value::as_str).unwrap_or("").trim();
        if id.is_empty() || !t.get("group").and_then(Value::as_bool).unwrap_or(false) {
            continue;
        }
        let name = t.get("name").and_then(Value::as_str).unwrap_or("").trim();
        let fallback = name.is_empty()
            || name == id
            || name == format!("Nhóm {id}")
            || name == format!("Người dùng {id}");
        if fallback && !ids.iter().any(|x| x == id) {
            ids.push(id.to_string());
        }
    }
    ids
}

/// Preview dạng "N thành viên" do getlg/v3 tự sinh (chỉ thay khi biết sĩ số).
fn is_member_count_preview(s: &str) -> bool {
    let Some(rest) = s.strip_suffix(" thành viên") else {
        return false;
    };
    !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit())
}

/// Backfill tên/avatar/sĩ số nhóm thiếu tên: `getmg-v2` gộp một lượt,
/// persist registry rồi áp vào danh sách đang trả về. Tự giới hạn:
/// - chỉ id còn fallback tên;
/// - cooldown 10 phút mỗi gid khi server không trả (AppCore::group_enrich_cooling).
pub(crate) async fn enrich_missing_group_names(core: &AppCore, out: &mut [Value]) {
    let ids: Vec<String> = missing_group_name_ids(out)
        .into_iter()
        .filter(|id| !core.group_enrich_cooling(id))
        .collect();
    if ids.is_empty() {
        return;
    }
    for id in &ids {
        core.mark_group_enrich(id);
    }
    let infos = core.group_infos_bulk(&ids).await;
    let map: std::collections::HashMap<&str, &Value> = infos
        .iter()
        .filter_map(|g| {
            let id = g.get("id").and_then(Value::as_str)?;
            (!id.is_empty()).then_some((id, g))
        })
        .collect();
    if map.is_empty() {
        return;
    }
    for t in out.iter_mut() {
        let id = t.get("id").and_then(Value::as_str).unwrap_or("").to_string();
        let Some(g) = map.get(id.as_str()) else { continue };
        let name = g.get("name").and_then(Value::as_str).unwrap_or("").trim();
        if !name.is_empty() {
            t["name"] = json!(name);
        }
        let avatar = g.get("avatar").and_then(Value::as_str).unwrap_or("");
        if !avatar.is_empty()
            && t.get("avatar")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .is_empty()
        {
            t["avatar"] = json!(avatar);
        }
        if let Some(avs) = g
            .get("memberAvatars")
            .and_then(Value::as_array)
            .filter(|a| !a.is_empty())
        {
            let has_avs = t
                .get("memberAvatars")
                .and_then(Value::as_array)
                .map(|a| !a.is_empty())
                .unwrap_or(false);
            if !has_avs {
                t["memberAvatars"] = json!(avs);
            }
        }
        let total = g.get("total").and_then(Value::as_i64).unwrap_or(0);
        if total > 0 {
            t["member"] = json!(total);
            let last = t.get("last").and_then(Value::as_str).unwrap_or("");
            if is_member_count_preview(last) {
                t["last"] = json!("");
            }
        }
    }
}

/// Backfill tên/avatar cho người dùng chưa có tên thật ("Người dùng …xxxx" hoặc
/// trùng id): gọi gộp `POST /api/social/friend/getprofiles/v2` cho uid số, và
/// fallback tên người gửi gần nhất trong DB (`latest_sender_name`) cho globalId.
pub(crate) async fn enrich_missing_user_names(core: &AppCore, out: &mut [Value]) {
    let mut need_uids = Vec::new();
    for t in out.iter_mut() {
        let is_group = t.get("group").and_then(Value::as_bool).unwrap_or(false);
        let is_cloud = t.get("cloud").and_then(Value::as_bool).unwrap_or(false);
        if is_group || is_cloud {
            continue;
        }
        let id = t.get("id").and_then(Value::as_str).unwrap_or("").trim().to_string();
        if id.is_empty() {
            continue;
        }
        let name = t.get("name").and_then(Value::as_str).unwrap_or("").trim();
        let is_fallback = name.is_empty()
            || name == id
            || name.starts_with("Người dùng ")
            || name.starts_with("Nhóm ")
            || looks_like_global_id(&id);
        if !is_fallback {
            continue;
        }
        if !need_uids.iter().any(|x| x == &id) {
            need_uids.push(id);
        }
    }
    if need_uids.is_empty() {
        return;
    }
    let map = core.user_profiles_bulk(&need_uids).await;
    for t in out.iter_mut() {
        let id = t.get("id").and_then(Value::as_str).unwrap_or("").to_string();
        let Some(p) = map.get(&id) else {
            if !id.is_empty()
                && t.get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .starts_with("Người dùng ")
            {
                if let Some(sname) = core.db.latest_sender_name(&id) {
                    t["name"] = json!(sname);
                    core.db.remember_conversation(&id, &sname, "", "");
                }
            }
            continue;
        };
        if let Some(real_uid) = p.get("uid").and_then(Value::as_str).filter(|u| !u.is_empty() && *u != id) {
            t["id"] = json!(real_uid);
        }
        let name = p.get("name").and_then(Value::as_str).unwrap_or("").trim();
        if !name.is_empty() && name != id {
            t["name"] = json!(name);
        }
        let avatar = p.get("avatar").and_then(Value::as_str).unwrap_or("");
        if !avatar.is_empty()
            && t.get("avatar")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .is_empty()
        {
            t["avatar"] = json!(avatar);
        }
        if p.get("oa").and_then(Value::as_bool).unwrap_or(false) {
            t["oa"] = json!(true);
        }
        if p.get("cloud").and_then(Value::as_bool).unwrap_or(false) {
            t["cloud"] = json!(true);
        }
    }
}

/// Số chưa đọc của một thread theo đúng thứ tự ưu tiên, không cộng dồn nguồn:
/// 1. Mốc đọc server (`clearUnreads[].lastMsgId`) khi có: là căn cứ chính thức
///    (đọc trên thiết bị nào đó cũng được server ghi nhận) — đếm tin `them`
///    trong cache có ts SAU mốc (quy đổi msgId → ts qua cache); không quy đổi
///    được và mốc ≥ tin cuối registry → server xác nhận đã đọc hết → 0.
/// 2. Không mốc, đã đọc hết ở máy này (`last_seen_ts >= last_ts`): 0 — trạng
///    thái đọc cục bộ thắng gợi ý server (app PC chính thức cũng gate tin
///    `countUnread=1` bằng `isRead(watermark)` trước khi đếm).
/// 3. Không mốc, có mốc đọc cục bộ nhưng tin mới đã đến sau mốc: đếm từ cache
///    sau mốc cục bộ, MAX với bộ đếm registry (tăng theo tin realtime).
/// 4. Không mốc, chưa từng đọc ở máy này: bộ đếm registry.
/// Gợi ý server `paramsExt.countUnread` > 0 nâng số đếm lên giá trị của nó
/// (MAX, không cộng — tránh đếm kép giữa registry/server/cache).
fn resolve_unread(
    r: Option<&crate::db::ConversationRow>,
    hint: i64,
    in_unread_set: bool,
    watermark: Option<&str>,
    db: &crate::db::Db,
    id: &str,
) -> i64 {
    let reg_row = r;
    // Đã mở/đọc tới tin cuối ở máy này (kể cả tự chữa các hàng DB cũ còn kẹt `unread > 0`
    // dù `last_seen_ts >= last_ts`), trừ khi người dùng chủ động đánh dấu unread (`in_unread_set`).
    let locally_read = reg_row
        .map(|r| r.last_seen_ts > 0 && r.last_ts <= r.last_seen_ts)
        .unwrap_or(false);
    // Thread hoàn toàn trống (chưa có bất kỳ tin nhắn nào trong cache/server) không được kẹt unread cũ.
    let empty_thread = reg_row
        .map(|r| r.last_ts == 0 && r.last_msg_id.trim().is_empty())
        .unwrap_or(false)
        && hint == 0
        && !in_unread_set;
    if empty_thread {
        return 0;
    }
    let reg_n = match reg_row {
        Some(r) if !locally_read => r.unread.max(0),
        _ => 0,
    };
    let mut n;
    if locally_read {
        // Người dùng đã mở/đọc tới tin cuối ở máy này: watermark/hint cũ từ server
        // KHÔNG được kéo số đếm sống lại.
        n = 0;
    } else if let Some(w) = watermark {
        let local_seen_ts = reg_row.map(|r| r.last_seen_ts).unwrap_or(0);
        n = match db.msg_ts_by_id(id, w) {
            Some(ts_w) => db.count_unread_after(id, ts_w.max(local_seen_ts)),
            None => {
                let last_id = reg_row
                    .map(|r| numeric_id_or_zero(&r.last_msg_id))
                    .unwrap_or(0);
                if last_id > 0 && numeric_id_or_zero(w) >= last_id {
                    // Mốc server ≥ tin cuối ta có → server xác nhận hết unread
                    // (kể cả trường hợp đọc trên thiết bị khác).
                    0
                } else {
                    reg_n
                }
            }
        };
    } else if let Some(ts_seen) = reg_row.map(|r| r.last_seen_ts).filter(|t| *t > 0) {
        // Tin mới sau mốc đọc cục bộ: đếm từ cache (tin sync/import sau này
        // cũng được tính đúng), MAX với counter registry để chống drift.
        n = db.count_unread_after(id, ts_seen).max(reg_n);
    } else {
        n = reg_n;
    }
    if hint > 0 && !locally_read {
        // Gợi ý `countUnread` của server nâng số đếm lên giá trị của nó
        // (MAX, không cộng — tránh đếm kép giữa registry/server/cache).
        // Bỏ qua khi trạng thái đọc cục bộ đã phủ tin cuối (hint có thể
        // là bản stale chụp trước khi mark_seen tới server).
        n = n.max(hint);
    }
    // Floor 1 khi server báo thread còn unread mà mọi nguồn khác đang 0;
    // bỏ qua khi trạng thái đọc cục bộ đã phủ (đang mở/xem thread).
    let floor = if !locally_read && (hint > 0 || in_unread_set) {
        1
    } else {
        0
    };
    n.max(floor)
}

/// Ghi số chưa đọc đã tính ngược registry (khi khác giá trị cũ) trong 1 transaction duy nhất —
/// bộ đếm cục bộ sống qua restart và luôn khớp những gì sidebar hiển thị mà không gây N autocommit.
fn persist_unread(
    db: &crate::db::Db,
    computed: &std::collections::HashMap<String, i64>,
    reg: &std::collections::HashMap<&str, &crate::db::ConversationRow>,
) {
    let diffs: Vec<(&str, i64)> = computed
        .iter()
        .filter_map(|(id, n)| {
            let trimmed = id.trim();
            if trimmed.is_empty() || trimmed == "0" {
                return None;
            }
            let cur = reg.get(trimmed).map(|r| r.unread).unwrap_or(0);
            (*n != cur).then_some((trimmed, *n))
        })
        .collect();
    if diffs.is_empty() {
        return;
    }
    let Ok(mut conn) = db.conn.lock() else {
        return;
    };
    let Ok(tx) = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate) else {
        return;
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    if let Ok(mut st) = tx.prepare_cached(
        "INSERT INTO conversations (id, unread, updated_at)
         VALUES (?1, ?2, ?3)
         ON CONFLICT(id) DO UPDATE SET
            unread = excluded.unread,
            updated_at = excluded.updated_at",
    ) {
        for (id, n) in diffs {
            let _ = st.execute(rusqlite::params![id, n, now]);
        }
    }
    let _ = tx.commit();
}

/// So sánh id tin dạng chữ số (globalMsgId). Trả 0 khi không phải số dương.
fn numeric_id_or_zero(id: &str) -> i64 {
    id.trim().parse::<i64>().unwrap_or(0)
}

/// Nhận diện `globalId` 32 ký tự chữ HOA + số từ `transfer-sync-v2` (user/OA/Cloud).
/// Những ID này KHÔNG phải id nhóm kiểu cũ.
pub(crate) fn looks_like_global_id(id: &str) -> bool {
    id.len() == 32
        && id
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
}

/// ID nhóm kiểu cũ (dài >15 ký tự và không toàn số) — chỉ còn là fallback:
/// id nhóm Zalo thật cũng có thể toàn chữ số nên phải dựa vào registry
/// (`getlg/v3` lưu ở `Db::save_group_ids`), xem `AppCore::is_group`.
/// Loại trừ `globalId` 32 ký tự viết hoa từ sync-v2 (vốn là user/OA/Cloud).
pub(crate) fn is_group_thread(thread_id: &str) -> bool {
    if looks_like_global_id(thread_id) {
        return false;
    }
    thread_id.len() > 15 && !thread_id.chars().all(|c| c.is_ascii_digit())
}

/// Chuẩn hoá id nhóm: cắt tiền tố `group/` (msgKey của sync/preload/WS) và
/// khoảng trắng. getlg/v3, getmg-v2, group/history… đều cần grid trần.
pub(crate) fn normalize_group_id(thread_id: &str) -> String {
    thread_id
        .trim()
        .strip_prefix("group/")
        .unwrap_or(thread_id.trim())
        .to_string()
}

/// Định tuyến endpoint và dựng payload gửi tin nhắn văn bản cho `send_text_with`:
/// - 1-1 plain text → `/api/message/sms` (11151)
/// - Nhóm plain text → `/api/group/sendmsg` (11163)
/// - 1-1 quote → `/api/message/quote` (11771)
/// - Nhóm quote → `/api/group/quote` (11197)
/// - Nhóm mention (không quote) → `/api/group/mention` (11198)
fn build_send_route(
    is_group: bool,
    thread_id: &str,
    text: &str,
    client_id: i64,
    imei: &str,
    quote: Option<&Value>,
    mentions: Option<&Value>,
) -> (&'static [&'static str], &'static str, &'static str, Value) {
    let valid_quote = quote.filter(|q| !q.is_null());
    let valid_mentions = mentions.filter(|m| {
        !m.is_null() && m.as_array().map(|a| !a.is_empty()).unwrap_or(true)
    });

    if let Some(q) = valid_quote {
        let q_owner = q
            .get("fromUid")
            .or_else(|| q.get("qmsgOwner"))
            .or_else(|| q.get("ownerId"))
            .or_else(|| q.get("owner"))
            .and_then(|v| v.as_str().map(str::to_string).or_else(|| v.as_i64().map(|n| n.to_string())))
            .unwrap_or_default();
        let q_msg_id = q
            .get("msgId")
            .or_else(|| q.get("qmsgId"))
            .and_then(|v| v.as_str().map(str::to_string).or_else(|| v.as_i64().map(|n| n.to_string())))
            .unwrap_or_default();
        let q_cli_id = q
            .get("cliMsgId")
            .or_else(|| q.get("qmsgCliId"))
            .and_then(|v| v.as_str().map(str::to_string).or_else(|| v.as_i64().map(|n| n.to_string())))
            .unwrap_or_default();
        let q_ts = q
            .get("ts")
            .or_else(|| q.get("qmsgTs"))
            .and_then(|v| v.as_i64().or_else(|| v.as_str().and_then(|s| s.parse().ok())))
            .unwrap_or(0);
        let q_msg = q
            .get("msg")
            .or_else(|| q.get("qmsg"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let q_type = q
            .get("cliMsgType")
            .or_else(|| q.get("qmsgType"))
            .map(|v| {
                v.as_i64()
                    .unwrap_or_else(|| msg_type_num(v.as_str().unwrap_or("webchat")))
            })
            .unwrap_or(1);

        let q_attach = q
            .get("attach")
            .or_else(|| q.get("qmsgAttach"))
            .and_then(|v| {
                v.as_str()
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .or_else(|| v.is_object().then(|| v.to_string()))
            });

        if is_group {
            let clean_grid = normalize_group_id(thread_id);
            let grid_id = clean_grid.strip_prefix('g').unwrap_or(&clean_grid);
            let mut payload = json!({
                "grid": grid_id,
                "message": text,
                "clientId": client_id,
                "language": "vi",
                "qmsgOwner": num_or_str(&q_owner),
                "qmsgId": num_or_str(&q_msg_id),
                "qmsgCliId": num_or_str(&q_cli_id),
                "qmsgType": q_type,
                "qmsgTs": q_ts,
                "qmsg": q_msg,
                "visibility": 0,
                "imei": imei,
            });
            if let Some(att) = q_attach {
                payload["qmsgAttach"] = Value::String(att);
            }
            if let Some(m) = valid_mentions {
                payload["mentionInfo"] = json!(m.to_string());
            }
            return (
                &["group"],
                "https://tt-group-wpa.chat.zalo.me",
                "/api/group/quote",
                payload,
            );
        }
        let q_id_1v1 = if q_msg_id.is_empty() { "1" } else { q_msg_id.as_str() };
        let mut payload = json!({
            "toid": thread_id,
            "message": text,
            "clientId": client_id,
            "qmsgOwner": num_or_str(&q_owner),
            "qmsgId": num_or_str(q_id_1v1),
            "qmsgCliId": num_or_str(&q_cli_id),
            "qmsgType": q_type,
            "qmsgTs": q_ts,
            "qmsg": q_msg,
            "imei": imei,
            "ttl": 0,
        });
        if let Some(att) = q_attach {
            payload["qmsgAttach"] = Value::String(att);
        }
        return (
            &["chat", "chat4"],
            "https://tt-chat4-wpa.chat.zalo.me",
            "/api/message/quote",
            payload,
        );
    }

    if is_group {
        let clean_grid = normalize_group_id(thread_id);
        let grid_id = clean_grid.strip_prefix('g').unwrap_or(&clean_grid);
        if let Some(m) = valid_mentions {
            return (
                &["group"],
                "https://tt-group-wpa.chat.zalo.me",
                "/api/group/mention",
                json!({
                    "grid": grid_id,
                    "message": text,
                    "clientId": client_id,
                    "mentionInfo": m.to_string(),
                    "language": "vi",
                    "visibility": 0,
                    "imei": imei,
                    "ttl": 0,
                }),
            );
        }
        return (
            &["group"],
            "https://tt-group-wpa.chat.zalo.me",
            "/api/group/sendmsg",
            json!({
                "grid": grid_id,
                "message": text,
                "clientId": client_id,
                "visibility": 0,
                "imei": imei,
                "ttl": 0,
            }),
        );
    }

    (
        &["chat", "chat4"],
        "https://tt-chat4-wpa.chat.zalo.me",
        "/api/message/sms",
        build_send_payload(thread_id, text, client_id, imei, None, None),
    )
}

/// Dựng envelope `/api/message/sms`. Không quote/mentions → đúng shape cũ.
fn build_send_payload(
    thread_id: &str,
    text: &str,
    client_id: i64,
    imei: &str,
    quote: Option<&Value>,
    mentions: Option<&Value>,
) -> Value {
    let mut payload = json!({
        "message": text,
        "clientId": client_id,
        "imei": imei,
        "ttl": 0,
        "toid": thread_id,
    });
    if let Some(q) = quote {
        if !q.is_null() {
            payload["quote"] = q.clone();
        }
    }
    if let Some(m) = mentions {
        if !m.is_null() {
            payload["mentions"] = m.clone();
        }
    }
    payload
}

fn now_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn urlencoding_decode_lossy(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let h1 = (bytes[i + 1] as char).to_digit(16);
            let h2 = (bytes[i + 2] as char).to_digit(16);
            if let (Some(a), Some(b)) = (h1, h2) {
                out.push(((a << 4) | b) as u8);
                i += 3;
                continue;
            }
        }
        if bytes[i] == b'+' {
            out.push(b' ');
        } else {
            out.push(bytes[i]);
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).trim().to_string()
}

fn decode_basic_html_entities(raw: &str) -> String {
    raw.replace("&quot;", "\"")
        .replace("&#34;", "\"")
        .replace("&apos;", "'")
        .replace("&#39;", "'")
        .replace("&#x27;", "'")
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&nbsp;", " ")
        .trim()
        .to_string()
}

fn extract_html_attr(tag: &str, attr_name: &str) -> Option<String> {
    let low = tag.to_ascii_lowercase();
    let needle = format!("{attr_name}=");
    let pos = low.find(&needle)?;
    let rest = &tag[pos + needle.len()..].trim_start();
    let (quote, after_q) = if let Some(s) = rest.strip_prefix('"') {
        ('"', s)
    } else if let Some(s) = rest.strip_prefix('\'') {
        ('\'', s)
    } else {
        let end = rest
            .find(|c: char| c.is_whitespace() || c == '>' || c == '/')
            .unwrap_or(rest.len());
        return Some(decode_basic_html_entities(&rest[..end]));
    };
    let end = after_q.find(quote)?;
    Some(decode_basic_html_entities(&after_q[..end]))
}

fn extract_html_meta(html: &str, target_key: &str) -> Option<String> {
    let low = html.to_ascii_lowercase();
    let mut cursor = 0usize;
    while let Some(rel) = low[cursor..].find("<meta") {
        let start = cursor + rel;
        let end = match low[start..].find('>') {
            Some(e) => start + e + 1,
            None => break,
        };
        let tag = &html[start..end];
        let prop = extract_html_attr(tag, "property")
            .or_else(|| extract_html_attr(tag, "name"))
            .unwrap_or_default();
        if prop.eq_ignore_ascii_case(target_key) {
            if let Some(val) = extract_html_attr(tag, "content") {
                if !val.trim().is_empty() {
                    return Some(val);
                }
            }
        }
        cursor = end;
    }
    None
}

fn extract_html_title_tag(html: &str) -> Option<String> {
    let low = html.to_ascii_lowercase();
    let open = low.find("<title")?;
    let gt = low[open..].find('>')? + open + 1;
    let close = low[gt..].find("</title>")? + gt;
    let val = decode_basic_html_entities(&html[gt..close]);
    (!val.is_empty()).then_some(val)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn send_payload_without_quote_matches_legacy_shape() {
        let p = build_send_payload("u1", "hi", 123, "imei1", None, None);
        assert_eq!(
            p,
            json!({
                "message": "hi",
                "clientId": 123,
                "imei": "imei1",
                "ttl": 0,
                "toid": "u1",
            })
        );
        assert!(p.get("quote").is_none());
        assert!(p.get("mentions").is_none());
    }

    #[test]
    fn quote_fallback_requires_a_server_rejection() {
        use zalo_core::ZaloApiError;
        let coded = |code| {
            Err(ZaloApiError::Coded {
                code,
                message: String::new(),
            })
        };
        assert!(quote_rejected(&coded(111)));
        assert!(quote_rejected(&Ok(json!({"data": {"error_code": 102}}))));
        assert!(!quote_rejected(&coded(-1)));
        assert!(!quote_rejected(&Err(ZaloApiError::Message(
            "timeout".into()
        ))));
        assert!(!quote_rejected(&Ok(json!({"msgId": "ok"}))));
    }

    #[test]
    fn build_send_route_matches_pc_bundle_endpoints_and_payloads() {
        // 1) 1-1 plain text -> /api/message/sms
        let (hk, _, path, p) = build_send_route(false, "111", "chào", 10, "im", None, None);
        assert_eq!(hk, &["chat", "chat4"]);
        assert_eq!(path, "/api/message/sms");
        assert_eq!(p["toid"], "111");

        // 2) Group plain text -> /api/group/sendmsg
        let (hk, _, path, p) = build_send_route(true, "999", "chào nhóm", 11, "im", None, None);
        assert_eq!(hk, &["group"]);
        assert_eq!(path, "/api/group/sendmsg");
        assert_eq!(p["grid"], "999");
        assert_eq!(p["visibility"], 0);

        // 3) 1-1 quote -> /api/message/quote (flat qmsg* fields)
        let q = json!({"fromUid": "222", "msgId": "333", "cliMsgId": "444", "cliMsgType": "webchat", "ts": 555, "msg": "gốc"});
        let (_, _, path, p) = build_send_route(false, "111", "trả lời", 12, "im", Some(&q), None);
        assert_eq!(path, "/api/message/quote");
        assert_eq!(p["toid"], "111");
        assert_eq!(p["qmsgOwner"], 222);
        assert_eq!(p["qmsgId"], 333);
        assert_eq!(p["qmsgCliId"], 444);
        assert_eq!(p["qmsgType"], 1);
        assert_eq!(p["qmsg"], "gốc");

        // 4) Group quote -> /api/group/quote
        let (_, _, path, p) = build_send_route(true, "999", "trả lời nhóm", 13, "im", Some(&q), None);
        assert_eq!(path, "/api/group/quote");
        assert_eq!(p["clientId"], 13);
        assert_eq!(p["grid"], "999");
        assert_eq!(p["qmsgId"], 333);

        // 5) Group mention -> /api/group/mention
        let m = json!([{"uid": "222", "pos": 0, "len": 4, "type": 0}]);
        let (_, _, path, p) = build_send_route(true, "999", "@Anh hi", 14, "im", None, Some(&m));
        assert_eq!(path, "/api/group/mention");
        assert_eq!(p["grid"], "999");
        assert!(p["mentionInfo"].is_string());
    }

    #[test]
    fn send_payload_carries_quote_and_mentions() {
        let quote = json!({"msgId": "m1", "text": "gốc"});
        let mentions = json!([{"uid": "u2", "pos": 0, "len": 3}]);
        let p = build_send_payload("u1", "hi @An", 7, "im", Some(&quote), Some(&mentions));
        assert_eq!(p["quote"], quote);
        assert_eq!(p["mentions"], mentions);
        // Base shape giữ nguyên.
        assert_eq!(p["message"], "hi @An");
        assert_eq!(p["toid"], "u1");
    }

    #[test]
    fn send_payload_ignores_null_quote() {
        let p = build_send_payload("u1", "hi", 1, "im", Some(&Value::Null), None);
        assert!(p.get("quote").is_none());
    }

    #[test]
    fn group_detection_matches_tauri() {
        assert!(is_group_thread("12345678901234567g"));
        assert!(is_group_thread("grp-123456789012345"));
        assert!(!is_group_thread("12345678901234567890"));
        assert!(!is_group_thread("12345"));
    }

    #[test]
    fn normalize_group_id_strips_prefix_and_trims() {
        assert_eq!(normalize_group_id("2000000000000000001"), "2000000000000000001");
        assert_eq!(
            normalize_group_id("group/2000000000000000001"),
            "2000000000000000001"
        );
        assert_eq!(normalize_group_id(" group/g123 "), "g123");
        assert_eq!(normalize_group_id("group/"), "");
        assert_eq!(normalize_group_id("  "), "");
        // oneone/ KHÔNG được cắt ở đây (dùng cho thread 1-1, không phải grid).
        assert_eq!(normalize_group_id("oneone/me1"), "oneone/me1");
        // Id toàn chữ số (gid thật) giữ nguyên — input của getmg-v2.
        assert_eq!(normalize_group_id("12345678901234567890"), "12345678901234567890");
    }

    #[test]
    fn missing_group_name_ids_detects_fallbacks_only() {
        let out = vec![
            // Nhóm với tên thật → không cần backfill.
            json!({"id": "g1", "name": "Dự án Zalux", "group": true}),
            // Nhóm fallback "Nhóm <id>" (derived registry) → cần backfill.
            json!({"id": "2000000000000000001", "name": "Nhóm 2000000000000000001", "group": true}),
            // Nhóm từ getlg thất bại tên = id → cần backfill.
            json!({"id": "g123", "name": "g123", "group": true}),
            // Nhóm không tên nào → cần backfill.
            json!({"id": "g456", "name": "", "group": true}),
            // Thread người dùng trùng tình huống tên=id → KHÔNG nhóm, bỏ qua.
            json!({"id": "u9", "name": "u9", "group": false}),
            // Nhóm trùng gid → dedupe.
            json!({"id": "2000000000000000001", "name": "Nhóm 2000000000000000001", "group": true}),
        ];
        assert_eq!(
            missing_group_name_ids(&out),
            vec![
                "2000000000000000001".to_string(),
                "g123".to_string(),
                "g456".to_string(),
            ]
        );
    }

    #[test]
    fn member_count_preview_matches_getlg_shape() {
        assert!(is_member_count_preview("0 thành viên"));
        assert!(is_member_count_preview("12 thành viên"));
        assert!(!is_member_count_preview("12 thành viên nhắn tin"));
        assert!(!is_member_count_preview("thành viên"));
        assert!(!is_member_count_preview(""));
    }

    #[test]
    fn normalize_group_info_map_matches_each_grid_key() {
        // getmg-v2 gộp: mỗi gid phải map đúng nhóm của nó.
        let raw = json!({
            "data": {
                "gridInfoMap": {
                    "2000000000000000001": {"name": "Nhóm A", "totalMember": 3},
                    "1234567890123456789": {"name": "Nhóm B", "avt": "https://avt/b.jpg"}
                }
            }
        });
        let map = normalize_group_info_map(&raw);
        assert_eq!(map.len(), 2);
        assert_eq!(
            map.get("2000000000000000001").unwrap()["name"],
            json!("Nhóm A")
        );
        assert_eq!(map.get("1234567890123456789").unwrap()["avatar"], json!("https://avt/b.jpg"));
        // Shape biến thể `groupInfoMap` (server đổi tên trường) vẫn đọc được.
        let alt = json!({
            "data": {"groupInfoMap": {"g9": {"name": "Nhóm C"}}}
        });
        let map = normalize_group_info_map(&alt);
        assert_eq!(map.get("g9").unwrap()["name"], json!("Nhóm C"));
        // Shape rác → map rỗng, không panic.
        assert!(normalize_group_info_map(&json!({"error_code": 999})).is_empty());
    }

    #[test]
    fn typing_throttle_blocks_second_call_within_4s() {
        let dir = std::env::temp_dir().join(format!(
            "zalo-app-chat-typing-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let core = crate::core::AppCore::new(dir.clone(), tx).expect("AppCore::new");
        assert!(!core.typing_throttled("t1"), "lần đầu phải qua");
        assert!(core.typing_throttled("t1"), "lần 2 trong 4s phải chặn");
        assert!(!core.typing_throttled("t2"), "thread khác không bị chặn");
        core.clear_typing("t1");
        assert!(!core.typing_throttled("t1"), "clear xong phải qua lại");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn latest_msg_id_reads_local_map() {        let dir = std::env::temp_dir().join(format!(
            "zalo-app-chat-mid-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let core = crate::core::AppCore::new(dir.clone(), tx).expect("AppCore::new");
        assert!(core.latest_msg_id("u9").is_none());
        core.db.cache_message("u9", "them", "An", "chào", 1_000, Some("m9"), Some("c9"), "chat.text", "");
        assert_eq!(core.latest_msg_id("u9").as_deref(), Some("m9"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn temp_core(tag: &str) -> (crate::core::AppCore, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "zalo-app-chat-a5-{}-{}-{}",
            tag,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let core = crate::core::AppCore::new(dir.clone(), tx).expect("AppCore::new");
        (core, dir)
    }

    #[test]
    fn reaction_code_maps_ui_emoji() {
        assert_eq!(reaction_code("❤"), ("/-heart", 5));
        assert_eq!(reaction_code("👍"), ("/-strong", 3));
        assert_eq!(reaction_code("😂"), (":')", 7));
        assert_eq!(reaction_code("😮"), (":o", 32));
        assert_eq!(reaction_code("lạ"), ("/-heart", 5));
        assert_eq!(reaction_code(""), ("", -1));
        assert_eq!(reaction_code("/-beer"), ("/-beer", 99));
        assert_eq!(reaction_code("/-rose"), ("/-rose", 120));
        assert_eq!(reaction_code("/-ok"), ("/-ok", 68));
        assert_eq!(reaction_code(":-*"), (":-*", 8));
        assert_eq!(reaction_code(";xx"), (";xx", 29));
        // num_or_str giữ số nguyên khi parse được.
        assert_eq!(num_or_str("123"), json!(123));
        assert_eq!(num_or_str("m1"), json!("m1"));
    }

    #[test]
    fn reaction_code_sad_variants_map_to_canonical() {
        assert_eq!(reaction_code("😢"), (":-(( ", 2));
        assert_eq!(reaction_code(":-("), (":-(( ", 2));
        // Picker gửi mã không space cuối.
        assert_eq!(reaction_code(concat!(":-", "(", "(")), (":-(( ", 2));
        // Mã biểu tượng chuẩn từ máy chủ có khoảng trắng ở cuối.
        assert_eq!(reaction_code(":-(( "), (":-(( ", 2));
        assert_eq!(reaction_code(":-((("), (":-(( ", 2));
    }

    #[test]
    fn pin_topic_msg_type_is_numeric() {
        // `topic.params.msg_type` của web là số: text = 1.
        assert_eq!(msg_type_num(""), 1);
        assert_eq!(msg_type_num("text"), 1);
        assert_eq!(msg_type_num("webchat"), 1);
        assert_eq!(msg_type_num("2"), 2);
        assert_eq!(msg_type_num("chat.photo"), 32);
        assert_eq!(msg_type_num("chat.video.msg"), 44);
        assert_eq!(msg_type_num("share.file"), 46);
        assert_eq!(msg_type_num("unknown.custom"), 1);
    }

    #[test]
    fn decode_action_text_pin_unpin_and_reminder() {
        // Fixture pin thật (rút gọn uid): params là JSON string lồng.
        let pin = json!({
            "action": "msginfo.actionlist",
            "description": "",
            "href": "",
            "params": json!({
                "msg": {
                    "vi": "%1$s đã ghim tin nhắn %2$s.",
                    "en": "%1$s pinned %2$s."
                },
                "highLightsV2": [
                    {"uid": 636, "dpn": "Dô La"},
                    {"uid": 777, "dpn": "gì thế ku?"}
                ]
            }).to_string()
        })
        .to_string();
        assert_eq!(
            decode_action_text("webchat", &pin, "[Tin nhắn]").as_deref(),
            Some("Dô La đã ghim tin nhắn gì thế ku.")
        );

        // Fixture unpin: params là object (không bị escape).
        let unpin = json!({
            "action": "msginfo.actionlist",
            "params": {
                "msg": {"vi": "%1$s đã bỏ ghim tin nhắn %2$s."},
                "highLightsV2": [{"dpn": "An"}, {"dpn": "nhé"}]
            }
        })
        .to_string();
        assert_eq!(
            decode_action_text("chat.list.action", &unpin, "[Tin nhắn]").as_deref(),
            Some("An đã bỏ ghim tin nhắn nhé.")
        );

        // Nhắc hẹn: 3 tham số.
        let reminder = json!({
            "action": "msginfo.actionlist",
            "params": {
                "msg": {"vi": "%1$s tạo nhắc hẹn mới %2$s - %3$s."},
                "highLightsV2": [{"dpn": "An"}, {"dpn": "Họp"}, {"dpn": "9:00"}]
            }
        })
        .to_string();
        assert_eq!(
            decode_action_text("webchat", &reminder, "[Tin nhắn]").as_deref(),
            Some("An tạo nhắc hẹn mới Họp - 9:00.")
        );
    }

    #[test]
    fn decode_action_text_missing_arg_leaves_no_placeholder() {
        let content = json!({
            "action": "msginfo.actionlist",
            "params": {
                "msg": {"vi": "%1$s đã ghim tin nhắn %2$s."},
                "highLightsV2": [{"dpn": "An"}]
            }
        })
        .to_string();
        let text = decode_action_text("webchat", &content, "[Tin nhắn]")
            .expect("vẫn decode được phần còn lại");
        assert_eq!(text, "An đã ghim tin nhắn.");
        assert!(!text.contains('%'), "còn placeholder: {text}");
    }

    #[test]
    fn decode_action_text_keeps_highlight_indexes_and_skips_empty_entries() {
        // Entry rỗng đầu tiên vẫn chiếm slot %1$s để %2$s lấy đúng "B".
        let content = json!({
            "action": "msginfo.actionlist",
            "params": {
                "msg": {"vi": "%2$s"},
                "highLightsV2": [{}, {"dpn": "B"}]
            }
        })
        .to_string();
        assert_eq!(
            decode_action_text("webchat", &content, "[Tin nhắn]").as_deref(),
            Some("B")
        );

        // highLightsV2 rỗng/hết sạch → fallback args.
        let fallback = json!({
            "action": "msginfo.actionlist",
            "params": {
                "msg": {"vi": "%2$s"},
                "highLightsV2": [{}],
                "args": ["A", "B"]
            }
        })
        .to_string();
        assert_eq!(
            decode_action_text("webchat", &fallback, "[Tin nhắn]").as_deref(),
            Some("B")
        );
    }

    #[test]
    fn decode_action_text_webcontent_zinstant_item() {
        // Row zinstant thật: params.item, không có customMsg.
        let zinstant = json!({
            "params": {
                "item": {"zinstantdata_id": "1", "data_url": "https://x", "type": 1}
            }
        })
        .to_string();
        assert_eq!(
            decode_action_text("chat.webcontent", &zinstant, "[Tin nhắn]").as_deref(),
            Some("Thẻ Zalo")
        );
        assert_eq!(
            decode_action_text("chat.webcontent.v2", &zinstant, "[Tin nhắn]").as_deref(),
            Some("Thẻ Zalo")
        );

        // Có description/title thì dùng thay vì nhãn chung.
        let titled = json!({
            "description": "Thiệp mời sinh nhật",
            "params": {"item": {"type": 1}}
        })
        .to_string();
        assert_eq!(
            decode_action_text("chat.webcontent", &titled, "[Tin nhắn]").as_deref(),
            Some("Thiệp mời sinh nhật")
        );
    }

    #[test]
    fn group_history_text_decodes_object_content_and_delete() {
        // Content object (không phải string) vẫn decode notice ghim.
        let pin = json!({
            "action": "msginfo.actionlist",
            "params": {
                "msg": {"vi": "%1$s đã ghim tin nhắn %2$s."},
                "highLightsV2": [{"dpn": "Dô La"}, {"dpn": "gì thế ku?"}]
            }
        });
        assert_eq!(
            group_history_text("webchat", &pin).as_deref(),
            Some("Dô La đã ghim tin nhắn gì thế ku.")
        );
        // Ảnh object: lấy description, thiếu thì nhãn media (không "[Tin nhắn]").
        assert_eq!(
            group_history_text("chat.photo", &json!({"description": "ảnh đẹp"}))
                .as_deref(),
            Some("ảnh đẹp")
        );
        assert_eq!(
            group_history_text("chat.photo", &json!({"href": "https://x"})).as_deref(),
            Some("[Ảnh]")
        );
        // chat.delete → None để caller xoá target thay vì cache notice.
        assert_eq!(group_history_text("chat.delete", &json!([])), None);
    }

    #[test]
    fn decode_action_text_webcontent_and_garbage_fallback() {
        let web = json!({
            "params": json!({
                "customMsg": {"msg": {"vi": "Minh Anh đã đồng ý kết bạn"}}
            }).to_string()
        })
        .to_string();
        assert_eq!(
            decode_action_text("chat.webcontent", &web, "[Tin nhắn]").as_deref(),
            Some("Minh Anh đã đồng ý kết bạn")
        );

        // Rác/None → fallback nguyên văn.
        assert_eq!(
            decode_action_text("webchat", "không phải json", "[Tin nhắn]").as_deref(),
            Some("[Tin nhắn]")
        );
        assert_eq!(
            decode_action_text("webchat", "", "gốc").as_deref(),
            Some("gốc")
        );
        // Action-list thiếu template → None để caller dùng fallback.
        let no_template = json!({"action": "msginfo.actionlist", "params": {}}).to_string();
        assert_eq!(decode_action_text("webchat", &no_template, "[Tin nhắn]"), None);
    }

    #[test]
    fn deleted_ids_content_reads_both_global_and_client_id() {
        let content = r#"[{"actionType":0,"clientDelMsgId":987654321,"globalDelMsgId":8434473835257,"type":1,"uidFrom":1,"uidTo":2}]"#;
        let ids = deleted_ids_from_content(content);
        assert!(ids.contains(&"8434473835257".to_string()));
        assert!(ids.contains(&"987654321".to_string()));
        // Content rác không panic.
        assert!(deleted_ids_from_content("rác").is_empty());
    }

    #[tokio::test]
    async fn a5_methods_require_login() {
        let (core, dir) = temp_core("login");
        // Chưa login → lỗi đăng nhập (không chạm mạng).
        let e = core.send_reaction("t", "1", "2", "❤").await.unwrap_err();
        assert!(e.contains("đăng nhập"), "unexpected: {e}");
        let e = core.recall_message("t", "1", "2").await.unwrap_err();
        assert!(e.contains("đăng nhập"), "unexpected: {e}");
        let e = core.delete_message("t", "1", "2", "", true).await.unwrap_err();
        assert!(e.contains("đăng nhập"), "unexpected: {e}");
        let e = core
            .forward_message("t", &json!({"text": "x"}), &["u2".to_string()], "", None)
            .await
            .unwrap_err();
        assert!(e.contains("đăng nhập"), "unexpected: {e}");
        let e = core
            .pin_message("t", "1", "2", "", "An", "chào", "text", "", 2, 1)
            .await
            .unwrap_err();
        assert!(e.contains("đăng nhập"), "unexpected: {e}");
        let e = core.toggle_star("t", 1, "x").unwrap_err();
        assert!(e.contains("không tìm thấy"), "unexpected: {e}");
        let e = core.reminder_create("t", "nhắc", 0, "").await.unwrap_err();
        assert!(e.contains("đăng nhập"), "unexpected: {e}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // -----------------------------------------------------------------------
    // threads() merge: registry sync + hidden + OA + dedupe + preview DB
    // -----------------------------------------------------------------------

    fn temp_db(tag: &str) -> (crate::db::Db, std::path::PathBuf) {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "zalux-merge-{tag}-{}-{n}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let db = crate::db::Db::open(&dir).expect("open db");
        (db, dir)
    }

    fn reg_row(id: &str, name: &str, conv_type: &str) -> crate::db::ConversationRow {
        crate::db::ConversationRow {
            id: id.to_string(),
            name: name.to_string(),
            conv_type: conv_type.to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn merge_applies_persisted_group_identity_member_and_avatar() {
        // Nhóm chỉ biết từ nguồn phụ (preload isGroup / sync conv_type=2):
        // registry hội thoại phải giữ tên/avatar/sĩ số đã persist qua
        // getlg/v3 + getmg-v2, `threads()` render đúng ngay từ lượt đầu.
        let (db, dir) = temp_db("group-identity");
        db.remember_group("2000000000000000001", "Dự án Zalux", "https://avt/z.png", 7);
        db.update_conversation_last(
            "2000000000000000001",
            "group",
            "họp lúc 9h",
            "webchat",
            12_000,
            "m1",
            "c1",
        );
        let registry = db.conversations();
        let mut out: Vec<Value> = Vec::new();
        merge_thread_sources(
            &mut out,
            &Default::default(),
            &Default::default(),
            &Default::default(),
            &registry,
            &db,
            "me1",
            &Default::default(),
            &db.group_ids(),
        );
        let t = out
            .iter()
            .find(|t| t["id"] == "2000000000000000001")
            .expect("nhóm phải hiện trong threads");
        assert_eq!(t["group"], true);
        assert_eq!(t["name"], "Dự án Zalux");
        assert_eq!(t["avatar"], "https://avt/z.png");
        assert_eq!(t["member"], 7);
        assert_eq!(t["last"], "họp lúc 9h");
        // Không còn là fallback tên → enrich_missing_group_names bỏ qua.
        assert!(!missing_group_name_ids(&out).contains(&"2000000000000000001".to_string()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn merge_materializes_local_only_synced_threads() {        let (db, dir) = temp_db("local-only");
        let mut r = reg_row("1100000123", "Người Lạ", "user");
        r.last_text = "Chào bạn".into();
        r.last_ts = 9_000;
        let registry = vec![r.clone()];
        let mut out = vec![json!({"id": "u1", "name": "An", "last": "", "avatar": ""})];
        merge_thread_sources(
            &mut out,
            &Default::default(),
            &Default::default(),
            &Default::default(),
            &registry,
            &db,
            "me1",
            &Default::default(),
            &Default::default(),
        );
        assert_eq!(out.len(), 2, "thread chỉ có trong registry phải hiện");
        let t = out.iter().find(|t| t["id"] == "1100000123").expect("thread sync");
        assert_eq!(t["name"], "Người Lạ");
        assert_eq!(t["last"], "Chào bạn");
        assert_eq!(t["lastTs"], 9_000);
        assert_eq!(t["derived"], true);
        assert_eq!(t["hidden"], false, "mọi dòng đều có khoá hidden");
        assert_eq!(out[0]["hidden"], false, "bạn bè API cũng có hidden");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn merge_keeps_hidden_conversations_and_overlays_flags() {
        let (db, dir) = temp_db("hidden");
        let mut hidden_row = reg_row("u9", "Bạn Ẩn", "user");
        hidden_row.hidden = true;
        hidden_row.muted = true;
        let mut oa_row = reg_row("u1", "An", "oa");
        oa_row.last_text = "Tin qua registry".into();
        oa_row.last_ts = 800;
        let registry = vec![oa_row.clone(), hidden_row.clone()];

        // Registry phải persist thực sự qua Db (không chỉ in-memory).
        db.remember_conversation("u1", "An", "", "oa");
        db.update_conversation_last("u1", "oa", "Tin qua registry", "webchat", 800, "m1", "");
        db.remember_conversation("u9", "Bạn Ẩn", "", "user");
        db.set_conversation_flags("u9", Some(true), Some(true), None, None);
        let loaded = db.conversations();
        assert_eq!(loaded.len(), 2, "registry persist qua cùng connection");

        // Bạn API: server không trả tin cuối (thread ẩn bị get-last-msgs bỏ).
        let mut out = vec![
            json!({"id": "u1", "name": "An", "last": "", "avatar": "", "oa": false}),
            json!({"id": "uX", "name": "Không liên quan", "last": "", "avatar": ""}),
        ];
        merge_thread_sources(
            &mut out,
            &Default::default(),
            &Default::default(),
            &Default::default(),
            &registry,
            &db,
            "me1",
            &Default::default(),
            &Default::default(),
        );
        let u1 = out.iter().find(|t| t["id"] == "u1").expect("u1");
        assert_eq!(u1["oa"], true, "registry conv_type=oa nâng cấp bạn thường");
        assert_eq!(u1["last"], "Tin qua registry");
        assert_eq!(u1["lastTs"], 800);
        assert_eq!(u1["hidden"], false);
        // Thread ẩn: không bị lọc, trả về kèm hidden=true.
        let u9 = out.iter().find(|t| t["id"] == "u9").expect("hidden thread");
        assert_eq!(u9["hidden"], true);
        assert_eq!(u9["muted"], true);
        assert_eq!(u9["name"], "Bạn Ẩn");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn merge_dedupes_and_fills_names_for_fallback_ids() {
        let (db, dir) = temp_db("dedupe");
        // Bạn API không có tên thật (name == id) — registry nhớ tên.
        let mut out = vec![json!({"id": "u2", "name": "u2", "last": "", "avatar": ""})];
        let registry = vec![reg_row("u2", "Bình", "user")];
        let mut last = std::collections::HashMap::new();
        // id trùng cũng nằm trong last_by_thread → không được nhân đôi.
        last.insert("u2".to_string(), ("xin".to_string(), 500i64, 0i64));
        merge_thread_sources(
            &mut out,
            &last,
            &Default::default(),
            &Default::default(),
            &registry,
            &db,
            "me1",
            &Default::default(),
            &Default::default(),
        );
        assert_eq!(out.len(), 1, "dedupe theo id, không nhân đôi");
        assert_eq!(out[0]["name"], "Bình");
        // Tên từ API có trước, không bị registry đè.
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn merge_numeric_group_ids_stay_groups_and_named() {
        let (db, dir) = temp_db("group");
        let gid = "2000000000000000001";
        // Heuristic is_group_thread fail trên id toàn số → registry + group_ids cứu.
        assert!(!is_group_thread(gid));
        let mut group_ids = std::collections::HashSet::new();
        group_ids.insert(gid.to_string());
        let mut r = reg_row(gid, "", "group");
        r.last_text = "Tin nhóm".into();
        r.last_ts = 1_200;
        let mut names = std::collections::HashMap::new();
        names.insert(gid.to_string(), "Nhóm Dev".to_string());
        let mut out: Vec<Value> = Vec::new();
        let mut last = std::collections::HashMap::new();
        last.insert(gid.to_string(), ("Tin nhóm".to_string(), 1_200i64, 2i64));
        merge_thread_sources(
            &mut out,
            &last,
            &Default::default(),
            &Default::default(),
            &[r],
            &db,
            "me1",
            &names,
            &group_ids,
        );
        assert_eq!(out.len(), 1);
        assert_eq!(out[0]["id"], gid, "id số không bị biến dạng");
        assert_eq!(out[0]["group"], true);
        assert_eq!(out[0]["name"], "Nhóm Dev", "DB nhớ tên nhóm → không fallback");
        assert_eq!(out[0]["last"], "Tin nhóm");
        assert_eq!(out[0]["unread"], 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn merge_does_not_double_count_server_hint_and_registry() {
        let (db, dir) = temp_db("dup-unread");
        // Registry đã đếm 5 (tin realtime). Server `paramsExt.countUnread`=2
        // cho tin cuối. Không mốc đọc → MAX(5, 2) = 5, KHÔNG được 7 (cộng dồn).
        let mut r = reg_row("u1", "An", "user");
        r.unread = 5;
        r.last_ts = 2_000;
        let mut out: Vec<Value> = Vec::new();
        let mut last = std::collections::HashMap::new();
        last.insert("u1".to_string(), ("xin".to_string(), 2_000i64, 2i64));
        merge_thread_sources(
            &mut out,
            &last,
            &Default::default(),
            &Default::default(),
            &[r],
            &db,
            "me1",
            &Default::default(),
            &Default::default(),
        );
        assert_eq!(out.len(), 1);
        assert_eq!(
            out[0]["unread"], 5,
            "server hint + registry phải lấy MAX, không cộng (đếm kép)"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn merge_watermark_clears_stale_unread() {
        let (db, dir) = temp_db("stale");
        // Registry còn sót 7 "ghost" (đọc trên điện thoại, app không hay biết).
        let mut r = reg_row("u2", "Bình", "user");
        r.unread = 7;
        r.last_ts = 9_000;
        r.last_msg_id = "9000".into();
        // Cache có đủ tin của thread; server trả mốc đọc = chính tin cuối
        // (`clearUnreads` {idTo:"u2", lastMsgId:"9000"}) → hết unread.
        db.cache_message("u2", "them", "Bình", "tin cuối", 9_000, Some("9000"), None, "webchat", "");
        db.update_conversation_last("u2", "user", "tin cuối", "webchat", 9_000, "9000", "");
        let mut out: Vec<Value> = Vec::new();
        let mut watermarks = std::collections::HashMap::new();
        watermarks.insert("u2".to_string(), "9000".to_string());
        merge_thread_sources(
            &mut out,
            &Default::default(),
            &Default::default(),
            &watermarks,
            &[r],
            &db,
            "me1",
            &Default::default(),
            &Default::default(),
        );
        assert_eq!(
            out[0]["unread"], 0,
            "mốc đọc server phủ tin cuối → xoá số đếm stale"
        );
        // Ghi ngược registry: lần refresh sau (hoặc restart) cũng 0.
        let row = db
            .conversations()
            .into_iter()
            .find(|x| x.id == "u2")
            .expect("registry");
        assert_eq!(row.unread, 0, "số stale phải được persist về 0");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn merge_watermark_counts_unread_from_cache() {
        let (db, dir) = temp_db("watermark-count");
        // Thread chưa từng đọc ở máy này (last_seen_ts=0). Điện thoại đã đọc
        // đến mốc "3000" — các tin sau mốc là chưa đọc thật sự.
        db.cache_message("u3", "them", "Cường", "tin 1", 1_000, Some("1000"), None, "webchat", "");
        db.cache_message("u3", "them", "Cường", "tin 2", 2_000, Some("2000"), None, "webchat", "");
        db.cache_message("u3", "them", "Cường", "mốc đã đọc", 3_000, Some("3000"), None, "webchat", "");
        db.cache_message("u3", "them", "Cường", "tin mới 1", 4_000, Some("4000"), None, "webchat", "");
        db.cache_message("u3", "them", "Cường", "tin mới 2", 5_000, Some("5000"), None, "webchat", "");
        // Notice xoá sau mốc không được tính vào unread.
        let del = r#"[{"globalDelMsgId":"5000","clientDelMsgId":0}]"#;
        db.cache_message("u3", "them", "Cường", "[Tin nhắn]", 6_000, Some("6000"), None, "chat.delete", del);
        db.update_conversation_last("u3", "user", "", "", 6_000, "6000", "");
        let r = reg_row("u3", "Cường", "user");
        let mut out: Vec<Value> = Vec::new();
        let mut watermarks = std::collections::HashMap::new();
        watermarks.insert("u3".to_string(), "3000".to_string());
        let mut unread_set = std::collections::HashSet::new();
        unread_set.insert("u3".to_string());
        merge_thread_sources(
            &mut out,
            &Default::default(),
            &unread_set,
            &watermarks,
            &[r],
            &db,
            "me1",
            &Default::default(),
            &Default::default(),
        );
        assert_eq!(
            out[0]["unread"], 1,
            "đếm tin `them` sau mốc đọc từ cache; notice xoá/tin dưới mốc bị loại"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn merge_hidden_thread_stays_hidden_even_with_unread() {
        let (db, dir) = temp_db("hidden-unread");
        let mut hidden_row = reg_row("u7", "Bạn Ẩn", "user");
        hidden_row.hidden = true;
        hidden_row.unread = 3;
        hidden_row.last_ts = 5_000;
        let registry = vec![hidden_row];
        db.remember_conversation("u7", "Bạn Ẩn", "", "user");
        db.set_conversation_flags("u7", Some(true), None, None, Some(3));
        let mut out = vec![json!({"id": "u7", "name": "u7", "last": "", "avatar": ""})];
        merge_thread_sources(
            &mut out,
            &Default::default(),
            &Default::default(),
            &Default::default(),
            &registry,
            &db,
            "me1",
            &Default::default(),
            &Default::default(),
        );
        let t = out.iter().find(|t| t["id"] == "u7").expect("hidden thread");
        assert_eq!(t["hidden"], true, "thread ẩn có tin chưa đọc vẫn phải ẩn");
        assert_eq!(t["unread"], 3, "ẩn chỉ đổi thứ tự/hiện diện, không xoá đếm");
        assert_eq!(t["muted"].as_bool().unwrap_or(false), false);
        assert_eq!(t["name"], "Bạn Ẩn");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn merge_local_read_state_wins_over_stale_server_hint() {
        let (db, dir) = temp_db("local-read");
        // Người dùng vừa mở thread ở máy này (mốc đọc phủ tin cuối); get-last-
        // msgs chạy trước mark_seen nên còn gợi ý countUnread=1 → không được
        // phục hồi badge ngay sau khi mở.
        let mut r = reg_row("u4", "Dũng", "user");
        r.last_ts = 4_000;
        r.last_msg_id = "4000".into();
        r.last_seen_ts = 4_000;
        db.remember_conversation("u4", "Dũng", "", "user");
        db.mark_thread_read("u4");
        let mut out: Vec<Value> = Vec::new();
        let mut last = std::collections::HashMap::new();
        last.insert("u4".to_string(), ("chào".to_string(), 4_000i64, 1i64));
        let mut unread_set = std::collections::HashSet::new();
        unread_set.insert("u4".to_string());
        merge_thread_sources(
            &mut out,
            &last,
            &unread_set,
            &Default::default(),
            &[r],
            &db,
            "me1",
            &Default::default(),
            &Default::default(),
        );
        assert_eq!(
            out[0]["unread"], 0,
            "đã mở/xem thread ở máy này thì hint stale của server không đè"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn merge_preview_excludes_chat_delete_rows() {
        let (db, dir) = temp_db("preview");
        // DB: tin visible ts 1000, tin bị xoá ts 1500 (notice xoá nhắm vào nó),
        // notice chat.delete ts 3000 — preview phải là "tin visible", không
        // phải notice "[Tin nhắn]" hay tin đã bị xoá.
        assert!(db.cache_message("u8", "them", "A", "tin visible", 1_000, Some("m1"), Some("c1"), "webchat", ""));
        assert!(db.cache_message("u8", "them", "A", "tin bị xoá", 1_500, Some("m2"), Some("c2"), "webchat", ""));
        let del_content = r#"[{"globalDelMsgId":"m2","clientDelMsgId":0}]"#;
        assert!(db.cache_message("u8", "them", "A", "[Tin nhắn]", 3_000, Some("m3"), Some("c3"), "chat.delete", del_content));
        // Registry rỗng preview → merge phải suy từ SQLite (`latest_preview`).
        let r = reg_row("u8", "Bạn Tám", "user");
        let mut out: Vec<Value> = Vec::new();
        merge_thread_sources(
            &mut out,
            &Default::default(),
            &Default::default(),
            &Default::default(),
            &[r],
            &db,
            "me1",
            &Default::default(),
            &Default::default(),
        );
        let t = out.iter().find(|t| t["id"] == "u8").expect("u8");
        assert_eq!(t["last"], "tin visible", "bỏ notice chat.delete + tin đã xoá");
        assert_ne!(t["last"], "[Tin nhắn]");
        assert_eq!(t["lastTs"], 1_000);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cloud_thread_named_from_registry_type() {
        let (db, dir) = temp_db("cloud");
        let mut r = reg_row("me1", "", "cloud");
        r.last_text = "ghi chú".into();
        r.last_ts = 700;
        let mut out: Vec<Value> = Vec::new();
        merge_thread_sources(
            &mut out,
            &Default::default(),
            &Default::default(),
            &Default::default(),
            &[r],
            &db,
            "me1",
            &Default::default(),
            &Default::default(),
        );
        assert_eq!(out.len(), 1);
        assert_eq!(out[0]["name"], "Cloud của tôi");
        assert_eq!(out[0]["cloud"], true);
        assert_eq!(out[0]["last"], "ghi chú");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn friend_and_content_oa_detection_avoids_false_positives() {
        // ftype != 0 — tín hiệu danh bạ (hành vi cũ vẫn đúng).
        assert!(friend_is_oa(&json!({"type": 3}), "An", 3));
        // Cờ official tường minh trên metadata.
        assert!(friend_is_oa(&json!({"type": 0, "isOfficial": true}), "An", 0));
        assert!(friend_is_oa(&json!({"type": 0, "oaInfo": {"id": 1}}), "An", 0));
        // Tên đặc trưng "OA ...".
        assert!(friend_is_oa(&json!({"type": 0}), "OA Shopee", 0));
        assert!(friend_is_oa(&json!({"type": 0}), "Tài khoản chính thức ABC", 0));
        // Dương tính giả phải bị chặn.
        assert!(!friend_is_oa(&json!({"type": 0}), "Bảo Oanh", 0));
        assert!(!friend_is_oa(&json!({"type": 0, "isOfficial": false}), "An", 0));
        assert!(!friend_is_oa(&json!({"type": 0, "oaInfo": {}}), "An", 0));
        assert!(!friend_is_oa(&json!({}), "", 0));

        // Payload tin: chỉ card webcontent/ZInstant có trường OA mới tính.
        assert!(content_hints_oa("chat.webcontent", r#"{"oaId":"123","href":"x"}"#));
        assert!(content_hints_oa("chat.webcontent.v2", "https://oa.zalo.me/abc"));
        assert!(content_hints_oa("webchat", r#"{"zinstantData":{"bizId":"9"}}"#));
        // Webchat thường chứa "oaId" như một substring lạc (vd "loadAll") —
        // không phải card thì bỏ qua.
        assert!(!content_hints_oa("webchat", "tải loadAll nhé"));
        assert!(!content_hints_oa("chat.photo", r#"{"oaId":1}"#));
    }
}

/// Nhãn hiển thị cho tin không phải text.
/// Chuẩn hoá topic ghim (1-1 `friendboard/list`, nhóm `board/pin/list`) cho UI.
fn normalize_topic(t: Value) -> Value {
    let params: Value = match t.get("params") {
        Some(Value::String(s)) => serde_json::from_str(s).unwrap_or(Value::Null),
        Some(v @ Value::Object(_)) => v.clone(),
        _ => Value::Null,
    };
    json!({
        "topicId": t.get("id").cloned().unwrap_or(Value::Null),
        "topicType": t.get("type").cloned().unwrap_or(Value::Null),
        "msgId": params.get("global_msg_id").cloned().unwrap_or(Value::Null),
        "cliMsgId": params.get("client_msg_id").cloned().unwrap_or(Value::Null),
        "title": params.get("title").cloned().unwrap_or(Value::Null),
        "senderName": params.get("senderName").cloned().unwrap_or(Value::Null),
        "ts": t.get("editTime").or_else(|| t.get("createTime")).cloned().unwrap_or(Value::Null),
    })
}

/// `true` khi text đang là nhãn thay thế và cần giải mã từ `content`.
/// Webcontent/action-list luôn giải mã vì text gốc có thể là chuỗi JSON thô.
pub(crate) fn should_decode_text(msg_type: &str, content: &str, text: &str) -> bool {
    let t = text.trim();
    t.is_empty()
        || t == "[Tin nhắn]"
        || matches!(
            msg_type.trim(),
            "chat.webcontent" | "chat.webcontent.v2" | "chat.list.action" | "group.poll"
        )
        || content_has_action(content)
}

fn content_has_action(content: &str) -> bool {
    parse_jsonish(content)
        .and_then(|v| {
            v.as_object()
                .and_then(|o| o.get("action"))
                .and_then(Value::as_str)
                .map(|a| !a.trim().is_empty())
        })
        .unwrap_or(false)
}

/// Giải mã text của các tin hệ thống từ JSON `content`.
///
/// - `msginfo.actionlist`: template `%n$s` trong `params.msg.vi` (fallback `en`),
///   tham số lấy từ `params.highLightsV2[*].dpn` (fallback `params.args/values`).
/// - `chat.webcontent(.v2)`: `params.customMsg.msg.vi/en`.
/// - action khác: `description` rồi `title`.
///
/// Trả `None` khi action-list không có template (caller dùng fallback); các
/// trường hợp không giải mã được khác trả nguyên `fallback`.
pub(crate) fn decode_action_text(
    msg_type: &str,
    content: &str,
    fallback: &str,
) -> Option<String> {
    match decode_action_text_inner(msg_type, content) {
        Some(text) => Some(text),
        None if is_action_list(content) => None,
        None if fallback.is_empty() => None,
        None => Some(fallback.to_string()),
    }
}

fn decode_action_text_inner(msg_type: &str, content: &str) -> Option<String> {
    let root = parse_jsonish(content)?;
    let obj = root.as_object()?;
    let msg_type = msg_type.trim().to_lowercase();
    let action = obj
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_lowercase();

    if action == "msginfo.actionlist" || msg_type == "group.poll" {
        if let Some(params) = parse_json_field(obj.get("params")) {
            if let Some(msg) = parse_json_field(params.get("msg")) {
                if let Some(template) = localized_text(&msg) {
                    let args = action_args(&params);
                    let filled = normalize_action_text(&fill_template(&template, &args));
                    if !filled.is_empty() {
                        return Some(filled);
                    }
                }
            }
            if msg_type == "group.poll" {
                if let Some(q) = params
                    .pointer("/pollDetail/question")
                    .or_else(|| params.get("question"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    return Some(format!("Bình chọn: {q}"));
                }
            }
        }
        if action == "msginfo.actionlist" {
            return None;
        }
    }

    let is_webcontent = matches!(msg_type.as_str(), "chat.webcontent" | "chat.webcontent.v2");
    if is_webcontent {
        let params = parse_json_field(obj.get("params"));
        let custom = params
            .as_ref()
            .and_then(|p| parse_json_field(p.get("customMsg")))
            .or_else(|| parse_json_field(obj.get("customMsg")));
        if let Some(custom) = custom {
            if let Some(msg) = parse_json_field(custom.get("msg")) {
                if let Some(text) = localized_text(&msg) {
                    return Some(normalize_action_text(&fill_template(&text, &[])));
                }
            }
        }
        // zinstant: row thật có `params.item` (`zinstantdata_id`, `data_url`,
        // `type`) nhưng không có `customMsg` → trước đây rơi về "[Tin nhắn]".
        let item = params
            .as_ref()
            .and_then(|p| p.get("item"))
            .or_else(|| obj.get("item"))
            .and_then(|v| parse_json_field(Some(v)))
            .filter(|v| !v.is_null());
        if let Some(item) = item {
            let text = ["description", "title"].iter().find_map(|key| {
                obj.get(*key)
                    .or_else(|| item.get(*key))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && !looks_like_raw_json(s))
                    .map(str::to_string)
            });
            return Some(match text {
                Some(text) => normalize_action_text(&text),
                None => "Thẻ Zalo".to_string(),
            });
        }
        return None;
    }

    for key in ["description", "title"] {
        if let Some(text) = obj.get(key).and_then(Value::as_str) {
            let text = text.trim();
            if !text.is_empty() && !looks_like_raw_json(text) {
                return Some(normalize_action_text(text));
            }
        }
    }
    None
}

fn is_action_list(content: &str) -> bool {
    parse_jsonish(content)
        .and_then(|v| {
            v.as_object()
                .and_then(|o| o.get("action"))
                .and_then(Value::as_str)
                .map(|a| a.trim().eq_ignore_ascii_case("msginfo.actionlist"))
        })
        .unwrap_or(false)
}

/// Đọc `content` (chuỗi JSON, object hoặc chuỗi lồng JSON) thành `Value`.
pub(crate) fn parse_jsonish(raw: &str) -> Option<Value> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut value: Value = serde_json::from_str(trimmed).ok()?;
    // `content`/`params` đôi khi bị escape 2 lần (JSON string chứa JSON).
    for _ in 0..2 {
        let next = match &value {
            Value::String(s) if looks_like_json(s) => {
                serde_json::from_str::<Value>(s.trim()).ok()
            }
            _ => None,
        };
        match next {
            Some(v) => value = v,
            None => break,
        }
    }
    Some(value)
}

fn looks_like_json(s: &str) -> bool {
    let t = s.trim();
    (t.starts_with('{') && t.ends_with('}')) || (t.starts_with('[') && t.ends_with(']'))
}

fn parse_json_field(value: Option<&Value>) -> Option<Value> {
    match value? {
        Value::String(s) => parse_jsonish(s),
        other => Some(other.clone()),
    }
}

/// Lấy chuỗi bản địa (`vi` rồi `en`) từ object text; nhận cả chuỗi thuần.
fn localized_text(value: &Value) -> Option<String> {
    if let Value::String(s) = value {
        let t = s.trim();
        if !t.is_empty() && !looks_like_json(t) {
            return Some(t.to_string());
        }
    }
    let obj = parse_json_field(Some(value))?;
    let obj = obj.as_object()?;
    for key in ["vi", "en"] {
        if let Some(text) = obj.get(key).and_then(Value::as_str) {
            let text = text.trim();
            if !text.is_empty() {
                return Some(text.to_string());
            }
        }
    }
    None
}

fn push_arg(out: &mut Vec<String>, value: &Value) {
    // Luôn giữ đúng 1 slot cho mỗi entry `highLightsV2`: entry rỗng vẫn push
    // placeholder để `%2$s`, `%3$s` không bị lệch index.
    match value {
        Value::String(s) => out.push(s.trim().to_string()),
        Value::Number(n) => out.push(n.to_string()),
        Value::Object(_) => {
            let arg = ["dpn", "value", "text", "name"]
                .iter()
                .find_map(|key| value.get(*key).and_then(Value::as_str))
                .map(str::trim)
                .unwrap_or("");
            out.push(arg.to_string());
        }
        _ => out.push(String::new()),
    }
}

/// Tham số cho template action-list, theo thứ tự `%1$s`, `%2$s`, ...
fn action_args(params: &Value) -> Vec<String> {
    let mut args = Vec::new();
    if let Some(hl) = parse_json_field(params.get("highLightsV2")) {
        if let Some(arr) = hl.as_array() {
            for item in arr {
                push_arg(&mut args, item);
            }
        }
    }
    // Chỉ fallback `args/values` khi không có highLightsV2 hữu ích (không
    // tồn tại hoặc mọi slot đều rỗng); nếu có thì giữ nguyên index.
    if args.iter().all(|a| a.trim().is_empty()) {
        args.clear();
        for key in ["args", "values"] {
            if let Some(v) = parse_json_field(params.get(key)) {
                if let Some(arr) = v.as_array() {
                    for item in arr {
                        push_arg(&mut args, item);
                    }
                }
            }
            if !args.is_empty() {
                break;
            }
        }
    }
    args
}

/// Thay `%n$s`; thiếu tham số thì bỏ placeholder (không để `%n$s` sót lại).
fn fill_template(template: &str, args: &[String]) -> String {
    let bytes = template.as_bytes();
    let mut out = String::with_capacity(template.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let start = i + 1;
            let mut j = start;
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                j += 1;
            }
            if j > start
                && j + 1 < bytes.len()
                && bytes[j] == b'$'
                && matches!(bytes[j + 1], b's' | b'S')
            {
                let n = template[start..j].parse::<usize>().unwrap_or(0);
                if n >= 1 && n <= args.len() {
                    out.push_str(&args[n - 1]);
                }
                i = j + 2;
                continue;
            }
        }
        let ch = template[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Gộp khoảng trắng, bỏ space trước dấu câu và gộp dấu câu lặp ở cuối
/// (`gì thế ku?.` → `gì thế ku.`).
fn normalize_action_text(text: &str) -> String {
    let mut collapsed = String::with_capacity(text.len());
    let mut pending_space = false;
    for ch in text.chars() {
        if ch.is_whitespace() {
            if !collapsed.is_empty() {
                pending_space = true;
            }
            continue;
        }
        if pending_space && !collapsed.is_empty() && !is_space_punct(ch) {
            collapsed.push(' ');
        }
        pending_space = false;
        collapsed.push(ch);
    }
    let mut chars: Vec<char> = collapsed.trim().chars().collect();
    // Gộp cặp dấu kết câu trộn (`ku?.` → `ku.`) nhưng giữ `...` và `)`/`]`.
    while chars.len() > 1 {
        let last = chars[chars.len() - 1];
        let prev = chars[chars.len() - 2];
        if matches!((prev, last), ('?' | '!', '.') | ('.', '?' | '!')) {
            chars.remove(chars.len() - 2);
        } else {
            break;
        }
    }
    chars.into_iter().collect()
}

fn is_space_punct(ch: char) -> bool {
    matches!(ch, '.' | ',' | '!' | '?' | ':' | ';' | ')' | ']')
}

/// Các id tin bị xoá trong `content` của một bản ghi `chat.delete`
/// (hỗ trợ cả mảng, object đơn, lẫn payload lồng trong `params`/`data`/`content`).
pub(crate) fn deleted_ids_from_content(content: &str) -> Vec<String> {
    fn collect(v: &Value, out: &mut Vec<String>) {
        match v {
            Value::Array(arr) => {
                for item in arr {
                    collect(item, out);
                }
            }
            Value::Object(obj) => {
                for key in [
                    "globalDelMsgId",
                    "clientDelMsgId",
                    "globalMsgId",
                    "msgId",
                    "cliMsgId",
                    "realMsgId",
                ] {
                    let Some(value) = obj.get(key) else {
                        continue;
                    };
                    let id = match value {
                        Value::String(s) => s.trim().to_string(),
                        Value::Number(n) => n.to_string(),
                        _ => String::new(),
                    };
                    if !id.is_empty() && id != "0" && !out.contains(&id) {
                        out.push(id);
                    }
                }
                for nested in ["params", "data", "content", "msgs"] {
                    if let Some(val) = obj.get(nested) {
                        match val {
                            Value::String(s) => {
                                if let Some(parsed) = parse_jsonish(s) {
                                    collect(&parsed, out);
                                }
                            }
                            other => collect(other, out),
                        }
                    }
                }
            }
            _ => {}
        }
    }
    let Some(root) = parse_jsonish(content) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    collect(&root, &mut out);
    out
}

/// Các id tin bị thu hồi trong `content` của một bản ghi `chat.undo`
/// (object `{"globalMsgId":..., "cliMsgId":..., "deleteMsg":0}` hoặc mảng/nested `params`).
pub(crate) fn recalled_ids_from_content(content: &str) -> Vec<String> {
    fn collect(v: &Value, out: &mut Vec<String>) {
        match v {
            Value::Object(obj) => {
                for key in ["globalMsgId", "cliMsgId", "msgId", "clientMsgId", "globalDelMsgId", "clientDelMsgId"] {
                    if let Some(value) = obj.get(key) {
                        let id = match value {
                            Value::String(s) => s.trim().to_string(),
                            Value::Number(n) => n.to_string(),
                            _ => String::new(),
                        };
                        if !id.is_empty() && id != "0" && !out.contains(&id) {
                            out.push(id);
                        }
                    }
                }
                for nested in ["params", "data", "content"] {
                    if let Some(child) = obj.get(nested) {
                        match child {
                            Value::String(s) => {
                                if let Some(parsed) = parse_jsonish(s) {
                                    collect(&parsed, out);
                                }
                            }
                            _ => collect(child, out),
                        }
                    }
                }
            }
            Value::Array(arr) => {
                for item in arr {
                    collect(item, out);
                }
            }
            _ => {}
        }
    }
    let Some(root) = parse_jsonish(content) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    collect(&root, &mut out);
    out
}

/// Text cache/hiển thị cho 1 dòng `/api/group/history`.
///
/// `content` có thể là chuỗi text, object (`chat.photo`, notice action-list)
/// hoặc mảng (`chat.delete`). Object JSON trước đây bị bỏ nên notice ghim/
/// đổi tên/xoá nhóm không cache; nay giải mã như luồng 1-1.
/// Trả `None` với `chat.delete` (caller xoá target thay vì cache notice).
pub(crate) fn group_history_text(msg_type: &str, content: &Value) -> Option<String> {
    if msg_type.trim().eq_ignore_ascii_case("chat.delete") {
        return None;
    }
    let raw = match content {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    };
    let mut text = match content {
        Value::String(t) => t.clone(),
        Value::Object(o) => object_content_text(o, msg_type),
        _ => String::new(),
    };
    if should_decode_text(msg_type, &raw, &text) {
        if let Some(decoded) = decode_action_text(msg_type, &raw, &text) {
            if !decoded.trim().is_empty() {
                text = decoded;
            }
        }
    }
    if text.trim().is_empty() {
        text = media_label(msg_type).to_string();
    }
    Some(text)
}

pub(crate) fn media_label(msg_type: &str) -> &'static str {
    match msg_type {
        "chat.photo" => "[Ảnh]",
        "chat.sticker" => "[Sticker]",
        "chat.gif" => "[GIF]",
        "chat.location.new" | "chat.location" => "[Vị trí]",
        "chat.voice" | "chat.voice.msg" => "[Tin nhắn thoại]",
        "chat.video" | "chat.video.msg" => "[Video]",
        "chat.file" | "share.file" => "[Tệp]",
        "chat.doodle" => "[Hình vẽ]",
        "chat.recommended" => "[Cuộc gọi]",
        _ => "[Tin nhắn]",
    }
}

#[cfg(test)]
mod group_info_tests {
    use super::normalize_group_info;
    use serde_json::json;

    #[test]
    fn normalizes_members_and_puts_admins_first() {
        let raw = json!({
            "data": {
                "gridInfoMap": {
                    "123": {
                        "name": "Nhóm thử",
                        "avt": "https://example.test/g.jpg",
                        "totalMember": 3,
                        "creatorId": "u1",
                        "adminIds": ["u1"],
                        "members": [
                            {"id": "u2", "dName": "Bình", "avatar": "a2"},
                            {"id": "u1", "dName": "An", "avatar": "a1"},
                            {"id": "u3"}
                        ]
                    }
                }
            }
        });
        let out = normalize_group_info(&raw, "123");
        assert_eq!(out["name"], "Nhóm thử");
        assert_eq!(out["total"], 3);
        let members = out["members"].as_array().unwrap();
        assert_eq!(members.len(), 3);
        assert_eq!(members[0]["uid"], "u1");
        assert_eq!(members[0]["admin"], true);
        assert_eq!(members[1]["admin"], false);
        assert_eq!(members[2]["name"], "u3");
    }

    #[test]
    fn falls_back_when_grid_key_differs() {
        let raw = json!({
            "data": {"gridInfoMap": {"999": {"name": "Khác", "members": []}}}
        });
        let out = normalize_group_info(&raw, "123");
        assert_eq!(out["name"], "Khác");
        assert_eq!(out["id"], "123");
        assert!(out["members"].as_array().unwrap().is_empty());
    }

    #[test]
    fn normalize_group_info_extracts_creator_admins_setting_and_member_avatars() {
        let raw = json!({
            "data": {
                "gridInfoMap": {
                    "g55": {
                        "name": "Nhóm Cài Đặt",
                        "avt": "",
                        "totalMember": 5,
                        "creatorId": "u1",
                        "adminIds": ["u1", "u2"],
                        "setting": {
                            "blockName": 1,
                            "signAdminMsg": 1,
                            "setTopicOnly": 0,
                            "enableMsgHistory": 1,
                            "lockCreatePost": true,
                            "lockCreatePoll": 0,
                            "lockSendMsg": 1,
                            "joinAppr": 1,
                            "addMemberOnly": 0,
                            "bannFeature": 0,
                            "dirtyMedia": 1,
                            "banDuration": 24
                        },
                        "linkDetail": { "enabled": 1 },
                        "currentMems": [
                            {"id": "u1", "dName": "A", "avatar": "https://avt/1.jpg"},
                            {"id": "u2", "dName": "B", "avatar": "https://avt/default"},
                            {"id": "u3", "dName": "C", "avatar": "https://avt/2.jpg"},
                            {"id": "u4", "dName": "D", "avatar": "https://avt/3.jpg"},
                            {"id": "u5", "dName": "E", "avatar": "https://avt/4.jpg"},
                            {"id": "u6", "dName": "F", "avatar": "https://avt/5.jpg"}
                        ]
                    }
                }
            }
        });
        let out = normalize_group_info(&raw, "g55");
        assert_eq!(out["creator_id"], "u1");
        assert_eq!(out["admin_ids"], json!(["u1", "u2"]));
        assert_eq!(out["setting"]["blockName"], true);
        assert_eq!(out["setting"]["signAdminMsg"], true);
        assert_eq!(out["setting"]["setTopicOnly"], false);
        assert_eq!(out["setting"]["enableMsgHistory"], true);
        assert_eq!(out["setting"]["lockCreatePost"], true);
        assert_eq!(out["setting"]["lockCreatePoll"], false);
        assert_eq!(out["setting"]["lockSendMsg"], true);
        assert_eq!(out["setting"]["joinAppr"], true);
        assert_eq!(out["setting"]["addMemberOnly"], false);
        assert_eq!(out["setting"]["enableLink"], true);
        assert_eq!(out["setting"]["dirtyMedia"], true);
        assert_eq!(out["setting"]["banDuration"], 24);
        assert_eq!(
            out["member_avatars"],
            json!([
                "https://avt/1.jpg",
                "https://avt/2.jpg",
                "https://avt/3.jpg",
                "https://avt/4.jpg"
            ])
        );
    }

    #[test]
    fn build_group_setting_params_merges_single_toggle_without_clobbering() {
        let current = json!({
            "blockName": true,
            "signAdminMsg": true,
            "addMemberOnly": false,
            "setTopicOnly": true,
            "enableMsgHistory": true,
            "lockCreatePost": false,
            "lockCreatePoll": true,
            "joinAppr": true,
            "lockSendMsg": false,
            "bannFeature": false,
            "dirtyMedia": true,
            "banDuration": 12
        });
        let patch = json!({
            "lockSendMsg": true
        });
        let params = super::build_group_setting_params("g77", &current, &patch);
        assert_eq!(params["grid"], "g77");
        assert_eq!(params["lockSendMsg"], 1);
        assert_eq!(params["blockName"], 1);
        assert_eq!(params["signAdminMsg"], 1);
        assert_eq!(params["addMemberOnly"], 0);
        assert_eq!(params["setTopicOnly"], 1);
        assert_eq!(params["enableMsgHistory"], 1);
        assert_eq!(params["lockCreatePost"], 0);
        assert_eq!(params["lockCreatePoll"], 1);
        assert_eq!(params["joinAppr"], 1);
        assert_eq!(params["dirtyMedia"], 1);
        assert_eq!(params["banDuration"], 12);
    }

    #[test]
    fn collect_getlg_groups_leaves_last_empty_and_extracts_member_avatars() {
        let dir = std::env::temp_dir().join(format!(
            "zalux-getlg-{}-{}",
            std::process::id(),
            super::now_millis()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let core = super::AppCore::new(dir.clone(), tx).expect("core");
        let arr = vec![
            json!({
                "groupId": "g_str_list",
                "name": "Nhóm Chuỗi",
                "totalMember": 12,
                "avt": "",
                "avtList": [
                    "https://avt/a.jpg",
                    "https://avt/default",
                    "",
                    "https://avt/b.jpg",
                    "https://avt/c.jpg",
                    "https://avt/d.jpg",
                    "https://avt/e.jpg"
                ]
            }),
            json!({
                "groupId": "g_obj_list",
                "name": "Nhóm Obj",
                "totalMember": 4,
                "avt": "https://avt/g.jpg",
                "memList": [
                    {"avatar": "https://avt/m1.jpg"},
                    {"avt": "https://avt/m2.jpg"},
                    {"avt": "https://avt/default"}
                ]
            }),
        ];
        let mut out = Vec::new();
        let ids = super::collect_getlg_groups(&core, &arr, &mut out);
        assert_eq!(ids, vec!["g_str_list", "g_obj_list"]);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0]["last"], "", "không được sinh preview giả 'N thành viên'");
        assert_eq!(out[0]["member"], 12);
        assert_eq!(out[0]["isFriend"], false);
        assert_eq!(
            out[0]["memberAvatars"],
            json!([
                "https://avt/a.jpg",
                "https://avt/b.jpg",
                "https://avt/c.jpg",
                "https://avt/d.jpg"
            ])
        );
        assert_eq!(out[1]["last"], "");
        assert_eq!(
            out[1]["memberAvatars"],
            json!(["https://avt/m1.jpg", "https://avt/m2.jpg"])
        );
        let rows = core.db.conversations();
        let g1 = rows.iter().find(|r| r.id == "g_str_list").expect("g_str_list in db");
        assert_eq!(g1.member_avatars.len(), 4);
        assert_eq!(g1.member_avatars[0], "https://avt/a.jpg");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn friend_rows_and_merge_set_is_friend_and_overlay_member_avatars() {
        let dir = std::env::temp_dir().join(format!(
            "zalux-isfriend-{}-{}",
            std::process::id(),
            super::now_millis()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let db = crate::db::Db::open(&dir).expect("db");

        let friend_row = super::build_friend_thread_row(
            &json!({"status": "online"}),
            "u_friend",
            "An",
            "https://avt/an.jpg",
            0,
            false,
            false,
        );
        let oa_row = super::build_friend_thread_row(
            &json!({}),
            "u_oa",
            "Báo Mới",
            "https://avt/oa.jpg",
            5,
            true,
            false,
        );
        let cloud_row = super::build_friend_thread_row(
            &json!({}),
            "u_cloud",
            "My Documents",
            "",
            0,
            false,
            true,
        );
        assert_eq!(friend_row["isFriend"], true);
        assert_eq!(oa_row["isFriend"], false);
        assert_eq!(cloud_row["isFriend"], false);

        let mut g_reg = crate::db::ConversationRow {
            id: "g_persisted".into(),
            name: "Nhóm Đã Lưu".into(),
            conv_type: "group".into(),
            last_text: "Chào nhóm".into(),
            last_ts: 5000,
            member_count: 5,
            member_avatars: vec!["https://avt/1.jpg".into(), "https://avt/2.jpg".into()],
            ..Default::default()
        };
        let mut stranger_reg = crate::db::ConversationRow {
            id: "u_stranger".into(),
            name: "Người Lạ".into(),
            conv_type: "user".into(),
            last_text: "Xin chào".into(),
            last_ts: 4000,
            ..Default::default()
        };
        g_reg.pinned = false;
        stranger_reg.pinned = false;
        let registry = vec![g_reg, stranger_reg];

        let mut out = vec![
            friend_row,
            oa_row,
            cloud_row,
            json!({"id": "g_persisted", "name": "Nhóm Đã Lưu", "group": true, "last": ""}),
        ];
        super::merge_thread_sources(
            &mut out,
            &Default::default(),
            &Default::default(),
            &Default::default(),
            &registry,
            &db,
            "me1",
            &Default::default(),
            &Default::default(),
        );
        let g = out.iter().find(|t| t["id"] == "g_persisted").unwrap();
        assert_eq!(
            g["memberAvatars"],
            json!(["https://avt/1.jpg", "https://avt/2.jpg"])
        );
        let s = out.iter().find(|t| t["id"] == "u_stranger").unwrap();
        assert_eq!(s["isFriend"], false);
        assert_eq!(s["derived"], true);
        let _ = std::fs::remove_dir_all(&dir);
    }

}

#[cfg(test)]
mod own_profile_tests {
    use super::normalize_own_profile;
    use serde_json::json;

    #[test]
    fn reads_data_profile_fields() {
        let raw = json!({
            "error_message": "Successful",
            "data": {"profile": {
                "userId": "8812345678901234567",
                "globalId": "g-abc",
                "displayName": "Nguyễn Văn An",
                "avatar": "https://s120-ava-talk.zadn.vn/ava.jpg",
                "status": "Chào buổi sáng",
            }}
        });
        let out = normalize_own_profile(&raw, "000");
        assert_eq!(out["uid"], "8812345678901234567");
        assert_eq!(out["global"], "g-abc");
        assert_eq!(out["name"], "Nguyễn Văn An");
        assert_eq!(out["avatar"], "https://s120-ava-talk.zadn.vn/ava.jpg");
        assert_eq!(out["status"], "Chào buổi sáng");
    }

    #[test]
    fn falls_back_to_session_uid_and_zalo_name() {
        // Không có displayName → dùng zaloName; không có userId → uid phiên.
        let raw = json!({
            "data": {"profile": {"zaloName": "Bình", "avt": "https://a.zdn.vn/b.jpg"}}
        });
        let out = normalize_own_profile(&raw, "sess-uid");
        assert_eq!(out["uid"], "sess-uid");
        assert_eq!(out["name"], "Bình");
        assert_eq!(out["avatar"], "https://a.zdn.vn/b.jpg");
        assert_eq!(out["global"], "");
        assert_eq!(out["status"], "");
    }

    #[test]
    fn empty_profile_keeps_all_fields_empty() {
        let out = normalize_own_profile(&json!({}), "u1");
        assert_eq!(out["uid"], "u1");
        assert_eq!(out["name"], "u1");
        assert_eq!(out["avatar"], "");
        assert_eq!(out["global"], "");
        assert_eq!(out["status"], "");
    }
    #[test]
    fn sanitizes_default_avatar_and_epoch_sdob() {
        let raw = json!({
            "data": {"profile": {
                "userId": "636",
                "displayName": "Dô La",
                "avatar": "https://s160-ava-talk.zadn.vn/default",
                "cover": "https://cover-talk.zadn.vn/default",
                "dob": 0,
                "sdob": "01/01/1970"
            }}
        });
        let out = normalize_own_profile(&raw, "636");
        assert_eq!(out["avatar"], "");
        assert_eq!(out["cover"], "");
        assert_eq!(out["sdob"], "");
    }

    #[test]
    fn detects_my_documents_as_cloud_and_oa_with_oainfo() {
        let my_docs = json!({
            "userId": "4511173271240897382",
            "displayName": "My Documents",
            "zaloName": "Truyền File",
            "username": "t_m7e0gb8n8z",
            "avatar": "https://res-zalo.zadn.vn/zds/v1.0.158/zds_cic_my_documents_container_56.png",
            "type": 0
        });
        let p_doc = super::normalize_user_profile(&my_docs, "");
        assert_eq!(p_doc["cloud"], true);
        assert_eq!(p_doc["oa"], false);
        assert_eq!(p_doc["name"], "My Documents");

        let bao_moi = json!({
            "userId": "3598357340985395475",
            "displayName": "Báo Mới",
            "avatar": "https://s120-ava-talk.zadn.vn/baomoi.jpg",
            "type": 5,
            "oaInfo": {"cateName": "Báo chí"}
        });
        let p_oa = super::normalize_user_profile(&bao_moi, "");
        assert_eq!(p_oa["oa"], true);
        assert_eq!(p_oa["cloud"], false);
        assert_eq!(p_oa["name"], "Báo Mới");
    }

    #[test]
    fn incoming_requests_distinguish_recomm_type_2_from_suggestions() {
        let raw = json!({
            "data": {
                "recommItems": [
                    {
                        "dataInfo": {
                            "userId": "111",
                            "displayName": "Gợi Ý",
                            "recommType": 1,
                            "isSeenFriendReq": false
                        }
                    },
                    {
                        "dataInfo": {
                            "userId": "222",
                            "displayName": "Lời Mời Thật",
                            "recommType": 2,
                            "isSeenFriendReq": false,
                            "recommInfo": {"message": "Kết bạn nhé"}
                        }
                    }
                ]
            }
        });
        let list = super::normalize_incoming_requests(&raw);
        assert_eq!(list.len(), 2);
        assert_eq!(list[0]["incoming"], false);
        assert_eq!(list[1]["incoming"], true);
        assert_eq!(list[1]["msg"], "Kết bạn nhé");
    }
}

#[cfg(test)]
mod live_debug_tests {
    use super::*;
    use std::sync::Arc;

    #[tokio::test]
    #[ignore]
    async fn live_verify_threads_oa_cloud_and_groups() {
        let dir = crate::default_data_dir().expect("data_dir");
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let core = Arc::new(AppCore::new(dir, tx).expect("core"));
        let sess = core.session_status().await;
        if sess.get("logged_in").and_then(Value::as_bool) != Some(true) {
            println!("[live_verify] skipped: session not logged in");
            return;
        }

        let threads = core.threads().await.expect("threads()");
        println!("[live_verify] threads count = {}", threads.len());
        let mut unresolved = Vec::new();
        for t in &threads {
            let id = t.get("id").and_then(Value::as_str).unwrap_or("");
            let name = t.get("name").and_then(Value::as_str).unwrap_or("");
            let oa = t.get("oa").and_then(Value::as_bool).unwrap_or(false);
            let cloud = t.get("cloud").and_then(Value::as_bool).unwrap_or(false);
            let group = t.get("group").and_then(Value::as_bool).unwrap_or(false);
            let avt = t.get("avatar").and_then(Value::as_str).unwrap_or("");
            println!(
                "  thread id={id} name={name:?} group={group} oa={oa} cloud={cloud} avt_len={}",
                avt.len()
            );
            if looks_like_global_id(id)
                || name.starts_with("Người dùng ")
                || (group && name.starts_with("Nhóm ") && name.len() > 20)
            {
                unresolved.push(format!("{id}:{name}"));
            }
            assert!(
                !avt.ends_with("/default"),
                "avatar URL must not end with /default: {avt}"
            );
            if !avt.is_empty() {
                let thumb = core.photo_thumb(avt, 96).await;
                assert!(
                    thumb.is_ok(),
                    "photo_thumb failed for thread {id} ({name}) url={avt}: {thumb:?}"
                );
            }
        }
        assert!(
            unresolved.is_empty(),
            "unresolved fallback threads remained: {unresolved:?}"
        );

        let friends = core.friends_list().await.expect("friends_list()");
        let incoming = core
            .friend_requests_incoming()
            .await
            .expect("friend_requests_incoming()");
        let sent = core
            .friend_requests_sent()
            .await
            .expect("friend_requests_sent()");
        println!(
            "[live_verify] friends={} incoming_and_suggestions={} sent={}",
            friends.len(),
            incoming.len(),
            sent.len()
        );

        for t in threads
            .iter()
            .filter(|t| t.get("group").and_then(Value::as_bool) == Some(true))
        {
            let gid = t.get("id").and_then(Value::as_str).unwrap_or("");
            let ginfo = core.group_info(gid).await.expect("group_info()");
            let mem_len = ginfo
                .get("members")
                .and_then(Value::as_array)
                .map(|a| a.len())
                .unwrap_or(0);
            println!(
                "[live_verify] group {gid} name={:?} total={:?} members_loaded={mem_len}",
                ginfo.get("name"),
                ginfo.get("total")
            );
            assert!(mem_len > 0, "group_info({gid}) returned 0 members!");
        }
    }

    #[tokio::test]
    #[ignore]
    async fn live_audit_all_apis() {
        let dir = crate::default_data_dir().expect("data_dir");
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let core = Arc::new(AppCore::new(dir, tx).expect("core"));
        let sess = core.session_status().await;
        if sess.get("logged_in").and_then(Value::as_bool) != Some(true) {
            println!("[live_audit] skipped: not logged in");
            return;
        }

        // 1) Sticker packs: Zameo Rốn Lồi (12045) + Greeting (10651) + distinct photo_thumb cache!
        for cid in [12045i64, 10651i64] {
            let pk = core.get_pack_stickers(cid).await.expect("get_pack_stickers");
            let arr = pk.get("stickers").and_then(Value::as_array).expect("stickers array");
            println!("[live_audit] pack {cid}: {} stickers, first={:?}", arr.len(), arr.first());
            assert!(arr.len() >= 2, "pack {cid} must have >=2 stickers");
            let id0 = arr[0]["id"].as_i64().unwrap();
            let id1 = arr[1]["id"].as_i64().unwrap();
            assert_ne!(id0, id1);
            let u0 = format!("https://zalo-api.zadn.vn/api/emoticon/sticker/webpc?eid={id0}&size=130");
            let u1 = format!("https://zalo-api.zadn.vn/api/emoticon/sticker/webpc?eid={id1}&size=130");
            let p0 = core.photo_thumb(&u0, 130).await.expect("thumb 0");
            let p1 = core.photo_thumb(&u1, 130).await.expect("thumb 1");
            assert_ne!(p0, p1, "sticker cache paths MUST differ for distinct eids!");
            let b0 = std::fs::read(&p0).unwrap();
            let b1 = std::fs::read(&p1).unwrap();
            assert_ne!(b0, b1, "sticker PNG bytes MUST differ for distinct eids!");
            println!("[live_audit] pack {cid} thumbs DISTINCT: {} ({}B) vs {} ({}B)", p0.display(), b0.len(), p1.display(), b1.len());
        }
        let my_packs = core.my_sticker_packs().await;
        println!("[live_audit] my_sticker_packs: {:?}", my_packs);
        let detail = core.sticker_pack_detail(12045).await;
        println!("[live_audit] sticker_pack_detail(12045): {:?}", detail.as_ref().map(|v| v.to_string().chars().take(200).collect::<String>()));

        // 2) GIF store trending & search
        let gt = core.gif_trending(0, 12).await;
        println!("[live_audit] gif_trending: {:?}", gt.as_ref().map(|v| {
            let n = v.get("data_list").and_then(Value::as_array).map(|a| a.len()).unwrap_or(0);
            format!("data_list.len={n} sample={}", v.to_string().chars().take(260).collect::<String>())
        }));
        let gs = core.gif_search("hello", 0, 12).await;
        println!("[live_audit] gif_search('hello'): {:?}", gs.as_ref().map(|v| {
            let n = v.get("data_list").and_then(Value::as_array).map(|a| a.len()).unwrap_or(0);
            format!("data_list.len={n} sample={}", v.to_string().chars().take(260).collect::<String>())
        }));

        // 3) Context menu & organization APIs
        println!("[live_audit] archived: {:?}", core.get_archived_conversations().await.map(|v| v.to_string().chars().take(200).collect::<String>()));
        println!("[live_audit] labels: {:?}", core.get_conversation_labels().await.map(|v| v.to_string().chars().take(200).collect::<String>()));
        println!("[live_audit] hidden: {:?}", core.get_hidden_conversations().await.map(|v| v.to_string().chars().take(200).collect::<String>()));
        println!("[live_audit] unread_marks: {:?}", core.get_unread_marks().await);
        println!("[live_audit] todo_list: {:?}", core.todo_list().await.map(|v| v.to_string().chars().take(220).collect::<String>()));

        // 4) Unread + mark_seen live verification on a read/safe thread
        let threads = core.threads().await.expect("threads");
        for t in &threads {
            println!(
                "[live_audit] thread id={} name={:?} unread={} lastTs={}",
                t["id"].as_str().unwrap_or(""),
                t["name"].as_str().unwrap_or(""),
                t["unread"],
                t["lastTs"]
            );
        }
        if let Some(t) = threads.iter().find(|t| t["oa"].as_bool() == Some(true) || t["cloud"].as_bool() == Some(true)) {
            let tid = t["id"].as_str().unwrap_or("");
            let seen_res = core.mark_seen(tid, &[]).await;
            println!("[live_audit] mark_seen({tid}): {:?}", seen_res);
            assert!(seen_res.is_ok(), "mark_seen({tid}) failed: {seen_res:?}");
            let deliv_res = core.mark_delivered(tid, &[]).await;
            println!("[live_audit] mark_delivered({tid}): {:?}", deliv_res);
        }
    }

    /// Smoke test toàn diện toàn bộ API đã sửa + API chưa dùng + call short_uid +
    /// kiểm tra gửi/quote/react/thu hồi an toàn **CHỈ** trên hội thoại Cloud (`My Documents`).
    #[tokio::test]
    #[ignore]
    async fn live_smoke_all_apis() {
        let dir = crate::default_data_dir().expect("data_dir");
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let core = Arc::new(AppCore::new(dir, tx).expect("core"));
        let sess = core.session_status().await;
        if sess.get("logged_in").and_then(Value::as_bool) != Some(true) {
            println!("[smoke] skipped: not logged in");
            return;
        }
        let me_uid = core.session_parts().ok().and_then(|p| p.ctx.uid).unwrap_or_default();

        // 1) Call short_uid (nguyên nhân gốc gây our_short=0 → lỗi -106 khi nhận cuộc gọi!)
        let short_uid = crate::call_engine::resolve_own_short_uid(&core).await;
        println!("[smoke] resolve_own_short_uid -> {short_uid}");
        assert!(short_uid > 0, "resolve_own_short_uid MUST return > 0 for calls to work!");

        // 2) Threads + Aliases + Last-seen + Online + Parse-link
        let threads = core.threads().await.expect("threads()");
        println!("[smoke] threads = {}", threads.len());
        assert!(!threads.is_empty(), "threads() must not be empty");

        let aliases = core.get_aliases().await;
        println!("[smoke] get_aliases(12205) -> {:?}", aliases.as_ref().map(|m| m.len()));
        assert!(aliases.is_ok(), "get_aliases failed: {aliases:?}");

        let onlines = core.get_friend_onlines().await;
        println!(
            "[smoke] get_friend_onlines(11290) -> {:?}",
            onlines.as_ref().map(|v| v.to_string().chars().take(180).collect::<String>())
        );

        let parsed = core.parse_link("https://zalo.me").await;
        println!(
            "[smoke] parse_link(11285) -> {:?}",
            parsed.as_ref().map(|v| v.to_string().chars().take(180).collect::<String>())
        );

        let todo = core.todo_list().await;
        println!(
            "[smoke] todo_list(12416) -> {:?}",
            todo.as_ref().map(|v| v.to_string().chars().take(200).collect::<String>())
        );

        let archived = core.get_archived_conversations().await;
        println!(
            "[smoke] archived(12076) -> {:?}",
            archived.as_ref().map(|v| v.to_string().chars().take(160).collect::<String>())
        );

        let labels = core.get_conversation_labels().await;
        println!(
            "[smoke] labels -> {:?}",
            labels.as_ref().map(|v| v.to_string().chars().take(160).collect::<String>())
        );

        let pins = core.get_pin_conversations().await;
        println!(
            "[smoke] pins -> {:?}",
            pins.as_ref().map(|v| v.to_string().chars().take(160).collect::<String>())
        );

        let mutes = core.get_mute().await;
        println!(
            "[smoke] mute -> {:?}",
            mutes.as_ref().map(|v| v.to_string().chars().take(160).collect::<String>())
        );

        // 3) get_msg_status (12016/12017) + get_last_seen_bulk (12009) + reminder_list (GET) + get_last_online (12090)
        let friend_t = threads
            .iter()
            .find(|t| {
                t["group"].as_bool() != Some(true)
                    && t["oa"].as_bool() != Some(true)
                    && t["cloud"].as_bool() != Some(true)
            });
        let group_t = threads.iter().find(|t| t["group"].as_bool() == Some(true));

        let mut oneone_ids = Vec::new();
        if let Some(ft) = friend_t {
            let fid = ft["id"].as_str().unwrap_or("").to_string();
            oneone_ids.push(fid.clone());
            let st1 = core.get_msg_status(&fid, &[]).await;
            println!("[smoke] get_msg_status 1-1({fid}) -> {:?}", st1.as_ref().map(|v| v.to_string().chars().take(200).collect::<String>()));

            let lo = core.get_last_online(&fid).await;
            println!("[smoke] get_last_online({fid}) -> {:?}", lo.as_ref().map(|v| v.to_string().chars().take(180).collect::<String>()));

            let rem1 = core.reminder_list(&fid).await;
            println!("[smoke] reminder_list 1-1 GET({fid}) -> {:?}", rem1.as_ref().map(|v| v.to_string().chars().take(180).collect::<String>()));
        }
        let mut group_ids = Vec::new();
        if let Some(gt) = group_t {
            let gid = gt["id"].as_str().unwrap_or("").to_string();
            group_ids.push(gid.clone());
            let stg = core.get_msg_status(&gid, &[]).await;
            println!("[smoke] get_msg_status group({gid}) -> {:?}", stg.as_ref().map(|v| v.to_string().chars().take(220).collect::<String>()));

            let remg = core.reminder_list(&gid).await;
            println!("[smoke] reminder_list group GET({gid}) -> {:?}", remg.as_ref().map(|v| v.to_string().chars().take(180).collect::<String>()));
        }
        let ls = core.get_last_seen_bulk(&oneone_ids, &group_ids).await;
        println!("[smoke] get_last_seen_bulk(12009) -> {:?}", ls.as_ref().map(|v| v.to_string().chars().take(200).collect::<String>()));

        // Kiểm tra thêm service_map keys & host cho boards/profile/friend
        let smap = core.service_map_value();
        println!(
            "[smoke] hosts: boards={:?} todoUrl={:?} group_board={:?} profile={:?} friend={:?}",
            smap.get("boards"),
            smap.get("todoUrl"),
            smap.get("group_board"),
            smap.get("profile"),
            smap.get("friend")
        );

        // 4) Safe send → quote → react → recall round-trip ONLY on self-cloud (`My Documents`)
        let cloud_t = threads
            .iter()
            .find(|t| t["cloud"].as_bool() == Some(true) || t["name"].as_str() == Some("My Documents"));
        println!("[smoke] self-cloud thread found = {:?}", cloud_t.map(|t| (&t["id"], &t["name"])));
        if let Some(cloud_t) = cloud_t {
            let cid = cloud_t["id"].as_str().unwrap_or("");
            println!("[smoke] testing write/quote/react/recall on self-cloud thread={cid}");
            let s1 = core
                .send_text(cid, "[zalux-smoke] ping")
                .await
                .expect("send_text on self-cloud");
            let ec1 = s1.pointer("/msg/error_code").and_then(Value::as_i64).unwrap_or(-1);
            let mid1 = s1
                .pointer("/msg/data/msgId")
                .map(|v| match v {
                    Value::String(s) => s.clone(),
                    Value::Number(n) => n.to_string(),
                    _ => String::new(),
                })
                .unwrap_or_default();
            let cli1 = s1
                .get("clientId")
                .map(|v| match v {
                    Value::String(s) => s.clone(),
                    Value::Number(n) => n.to_string(),
                    _ => String::new(),
                })
                .unwrap_or_default();
            println!("[smoke] send_text -> ec={ec1} msgId={mid1} cliId={cli1}");
            assert_eq!(ec1, 0, "send_text error_code != 0: {s1}");
            assert!(!mid1.is_empty(), "send_text must return msgId");

            let q_obj = json!({
                "fromUid": me_uid,
                "msgId": mid1,
                "cliMsgId": cli1,
                "cliMsgType": "webchat",
                "ts": now_millis(),
                "msg": "[zalux-smoke] ping",
            });
            let s2 = core
                .send_text_with(cid, "[zalux-smoke] quote reply", Some(q_obj), None)
                .await
                .expect("send_text_with quote on self-cloud");
            let ec2 = s2.pointer("/msg/error_code").and_then(Value::as_i64).unwrap_or(-1);
            let mid2 = s2
                .pointer("/msg/data/msgId")
                .map(|v| match v {
                    Value::String(s) => s.clone(),
                    Value::Number(n) => n.to_string(),
                    _ => String::new(),
                })
                .unwrap_or_default();
            let cli2 = s2
                .get("clientId")
                .map(|v| match v {
                    Value::String(s) => s.clone(),
                    Value::Number(n) => n.to_string(),
                    _ => String::new(),
                })
                .unwrap_or_default();
            println!("[smoke] send_text_with(quote) -> ec={ec2} msgId={mid2}");
            assert_eq!(ec2, 0, "send_text_with quote failed: {s2}");

            let rx = core.send_reaction(cid, &mid1, &cli1, "/-heart").await;
            println!("[smoke] send_reaction -> {:?}", rx.as_ref().map(|v| v.get("error_code")));
            assert!(rx.is_ok(), "send_reaction failed: {rx:?}");

            // Thu hồi sạch cả 2 tin test khỏi My Documents.
            let u2 = core.recall_message(cid, &mid2, &cli2).await;
            let u1 = core.recall_message(cid, &mid1, &cli1).await;
            println!("[smoke] cleanup recall -> u2={:?} u1={:?}", u2.as_ref().map(|v| v.get("error_code")), u1.as_ref().map(|v| v.get("error_code")));
            assert!(u2.is_ok() && u1.is_ok(), "cleanup recall failed: u2={u2:?} u1={u1:?}");
            let _ = core.delete_message(cid, &mid2, &cli2, &me_uid, true).await;
            let _ = core.delete_message(cid, &mid1, &cli1, &me_uid, true).await;
        }
    }

    #[tokio::test]
    #[ignore]
    async fn live_probe_all_apis() {
        let dir = crate::default_data_dir().expect("data_dir");
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let core = Arc::new(AppCore::new(dir, tx).expect("core"));
        let report = core.probe_all_apis().await;
        for c in report["checks"].as_array().into_iter().flatten() {
            let status = if c["ok"].as_bool() == Some(true) { "OK  " } else { "FAIL" };
            println!(
                "[api-probe] {status} {:28} {:>4}ms  {}",
                c["name"].as_str().unwrap_or(""),
                c["ms"].as_u64().unwrap_or(0),
                c["detail"].as_str().unwrap_or(""),
            );
        }
        println!(
            "[api-probe] SUMMARY: {}/{} passed (failed={})",
            report["passed"], report["total"], report["failed"]
        );
        assert_eq!(report["failed"].as_u64(), Some(0), "some APIs failed: {report}");
    }

    #[test]
    fn normalize_profile_handles_phone_bgavatar_and_missing_gender() {
        let raw = json!({
            "userId": "12345",
            "displayName": "Minh",
            "bgavatar": "https://cover.zdn.vn/c1.jpg",
            "phoneNumber": "0901234567",
            "personalSignature": "Xin chào"
        });
        let p = normalize_user_profile(&raw, "12345");
        assert_eq!(p["cover"], "https://cover.zdn.vn/c1.jpg");
        assert_eq!(p["phone"], "0901234567");
        assert_eq!(p["status"], "Xin chào");
        assert_eq!(p["gender"], -1);
    }

    #[test]
    fn merge_profile_extra_fills_only_missing_fields() {
        let mut prof = json!({
            "uid": "u1",
            "cover": "",
            "status": "Bio cũ",
            "sdob": "",
            "phone": ""
        });
        let extra = json!({
            "data": {
                "profile": {
                    "cover": "https://cover.zdn.vn/new.jpg",
                    "status": "Bio mới",
                    "sdob": "15/08/1995",
                    "phone": "0912345678"
                }
            }
        });
        merge_profile_extra(&mut prof, &extra);
        assert_eq!(prof["cover"], "https://cover.zdn.vn/new.jpg");
        assert_eq!(prof["status"], "Bio cũ");
        assert_eq!(prof["sdob"], "15/08/1995");
        assert_eq!(prof["phone"], "0912345678");
    }

    #[test]
    fn parse_status_msg_entries_handles_nested_group_and_flat_1on1_shapes() {
        // Nhóm: statusInfos[].ids[]
        let g = json!({
            "data": {
                "statusInfos": [{
                    "tId": "g1",
                    "ids": [
                        {"id": "u1", "seen": "1005", "deliver": "1008"},
                        {"id": "me1", "seen": "1009", "deliver": "1009"}
                    ]
                }]
            }
        });
        assert_eq!(
            parse_status_msg_entries(&g, "g1", "me1"),
            vec![("u1".to_string(), 1005, 1008)]
        );

        // 1-1 phẳng trực tiếp trên statusInfos[] (không có ids[])
        let flat = json!({
            "data": "{\"statusInfos\":[{\"tId\":\"dola1\",\"seen\":\"77001\",\"deliver\":\"77002\"}]}"
        });
        assert_eq!(
            parse_status_msg_entries(&flat, "dola1", "me1"),
            vec![("dola1".to_string(), 77001, 77002)]
        );
    }

    #[test]
    fn parse_display_seen_status_handles_numeric_bool_and_nested_shapes() {
        assert_eq!(
            parse_display_seen_status(&json!({"error_code": 0, "data": {"display_seen_status": 0}})),
            Some(false)
        );
        assert_eq!(
            parse_display_seen_status(&json!({"error_code": 0, "data": {"setting": {"display_seen_status": 1}}})),
            Some(true)
        );
        assert_eq!(
            parse_display_seen_status(&json!({"data": "{\"display_seen_status\":false}"})),
            Some(false)
        );
        assert_eq!(parse_display_seen_status(&json!({"error_code": 0, "data": {}})), None);
    }

    #[test]
    fn parse_related_group_ids_extracts_unique_ids() {
        let resp = json!({
            "data": {
                "groupRelateds": {
                    "u99": ["g1", 2002, {"groupId": "g3"}, "g1"]
                }
            }
        });
        let ids = parse_related_group_ids(&resp, "u99");
        assert_eq!(ids, vec!["g1", "2002", "g3"]);
    }

    #[tokio::test]
    #[ignore]
    async fn live_inspect_recommendsv2_raw() {
        let dir = crate::default_data_dir().expect("data_dir");
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let core = Arc::new(AppCore::new(dir, tx).expect("core"));
        let sess = core.session_status().await;
        if sess.get("logged_in").and_then(Value::as_bool) != Some(true) {
            println!("[recommendsv2] skipped: not logged in");
            return;
        }
        let parts = core.session_parts().expect("session_parts");
        let mut ctx = parts.ctx;
        ctx.api_type = PC_API_TYPE;
        ctx.api_version = PC_API_VERSION;
        let host = zalo_core::api::resolve_host(&core.service_map_value(), &["friend"])
            .unwrap_or_else(|| "https://tt-friend-wpa.chat.zalo.me".to_string());
        let raw = zalo_core::api::pc_get_with_cookies(
            &ctx,
            &parts.secret,
            &host,
            "/api/friend/recommendsv2/list",
            &json!({"imei": parts.imei}),
            Some(&parts.cookies),
        )
        .await
        .expect("recommendsv2/list");
        let items = raw
            .pointer("/data/recommItems")
            .or_else(|| raw.get("recommItems"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        println!(
            "[recommendsv2] error_code={:?} total_items={}",
            raw.get("error_code"),
            items.len()
        );
        let mut type_counts: std::collections::BTreeMap<(i64, i64), usize> =
            std::collections::BTreeMap::new();
        for (idx, it) in items.iter().enumerate() {
            let d = it.get("dataInfo").unwrap_or(it);
            let outer_type = it
                .get("recommItemType")
                .or_else(|| it.get("recommType"))
                .and_then(Value::as_i64)
                .unwrap_or(-1);
            let inner_type = d
                .get("recommType")
                .and_then(Value::as_i64)
                .unwrap_or(-1);
            *type_counts.entry((outer_type, inner_type)).or_default() += 1;
            if idx == 0 || idx == 3 {
                println!("  FULL item[{idx}]: {it}");
            }
        }
        println!("[recommendsv2] (outer_type, inner_type) counts = {type_counts:?}");
        let norm = normalize_incoming_requests(&raw);
        let inc_cnt = norm
            .iter()
            .filter(|x| x.get("incoming").and_then(Value::as_bool) == Some(true))
            .count();
        println!(
            "[recommendsv2] normalized total={} incoming_true={} suggestions={}",
            norm.len(),
            inc_cnt,
            norm.len().saturating_sub(inc_cnt)
        );
    }

    #[test]
    fn parse_muted_ids_handles_chat_and_group_entries_and_expiry() {
        let now = 1_700_000_000i64;
        let payload = json!({
            "data": {
                "chatEntries": [
                    {"id": "u1001", "duration": -1, "startTime": 1_699_000_000},
                    {"uid": "1002", "duration": 3600, "startTime": 1_699_998_000}, // active: +1600s
                    {"id": "1003", "duration": 600, "startTime": 1_699_990_000},  // expired
                    {"id": "1004", "duration": 0}
                ],
                "groupChatEntries": [
                    {"id": "g2001", "duration": -1},
                    {"grid": "2002", "endTime": 1_700_005_000_000i64}, // ms active
                    {"grid": "2003", "endTime": 1_699_000_000},        // sec expired
                    {"id": "group/2004", "duration": -1}
                ]
            }
        });
        let ids = parse_muted_ids(&payload, now);
        assert_eq!(ids, vec!["1001", "1002", "1004", "2001", "2002", "2004"]);

        // Cũng hỗ trợ phản hồi đã bóc lớp `data` (như `get_mute()` trả về).
        let unwrapped = payload.get("data").unwrap();
        assert_eq!(parse_muted_ids(unwrapped, now), ids);
    }

    #[test]
    fn embed_meta_in_content_preserves_mentions_and_extract_mentions_handles_shapes() {
        let m1 = json!({
            "content": "Chào @An",
            "mentions": [{"uid": "u2", "pos": 5, "len": 3, "type": 0}]
        });
        let extracted = extract_mentions_from_msg(&m1).expect("mentions array");
        let embedded = embed_meta_in_content(
            m1.get("content"),
            m1.get("quote"),
            m1.get("propertyExt"),
            Some(&extracted),
        );
        let parsed: Value = serde_json::from_str(&embedded).unwrap();
        assert_eq!(parsed["text"], "Chào @An");
        assert_eq!(parsed["mentions"][0]["uid"], "u2");
        assert_eq!(parsed["mentions"][0]["pos"], 5);
        assert_eq!(parsed["mentions"][0]["len"], 3);

        // `propertyExt` chứa chuỗi JSON `ext` có `mentions`
        let m2 = json!({
            "content": "@All họp",
            "propertyExt": {"ext": r#"{"mentions":[{"uid":"-1","pos":0,"len":4,"type":1}]}"#}
        });
        let extracted2 = extract_mentions_from_msg(&m2).expect("mentions in propertyExt.ext");
        assert_eq!(extracted2[0]["uid"], "-1");

        // `params` chứa chuỗi JSON có `mentions`
        let m3 = json!({
            "content": "Hi @Bình",
            "params": r#"{"mentions":[{"uid":"u9","pos":3,"len":5,"type":0}]}"#
        });
        let extracted3 = extract_mentions_from_msg(&m3).expect("mentions in params");
        assert_eq!(extracted3[0]["uid"], "u9");
    }

    #[test]
    fn verify_thread_pin_is_fail_closed_and_upgrades_legacy_md5_when_owned() {
        let dir = std::env::temp_dir().join(format!(
            "zalo-app-chat-pin-test-{}-{}",
            std::process::id(),
            now_millis()
        ));
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let core = AppCore::new(dir.clone(), tx).expect("AppCore::new");
        core.db
            .switch_account(&dir, "1000777")
            .expect("switch_account");

        // 1) Hội thoại chưa đặt PIN hoặc thread_id rỗng / PIN sai định dạng -> BẮT BUỘC fail-closed (`false`).
        assert!(!core.verify_thread_pin("", "1234"));
        assert!(!core.verify_thread_pin("t_nopin", "1234"));
        assert!(!core.verify_thread_pin("t_nopin", "123"));
        assert!(!core.verify_thread_pin("t_nopin", "12a4"));

        // 2) Đặt PIN Argon2id chuẩn -> chỉ khớp đúng 4 số đã đặt.
        core.set_thread_pin("t_secret", Some("2468"))
            .expect("set_thread_pin");
        assert!(!core.verify_thread_pin("t_secret", "0000"));
        assert!(!core.verify_thread_pin("t_secret", " 2468 "));
        assert!(core.verify_thread_pin("t_secret", "2468"));

        // 3) PIN MD5 cũ trong DB của tài khoản có owner_uid -> xác thực đúng và tự nâng cấp lên Argon2id.
        let legacy_salt = "deadbeef";
        let legacy_md5 = format!("{:x}", md5::compute(format!("{legacy_salt}9876").as_bytes()));
        {
            let conn = core.db.conn.lock().unwrap();
            conn.execute(
                "INSERT INTO conversations (id, pin_salt, pin_hash, hidden, updated_at)
                 VALUES ('t_legacy', ?1, ?2, 1, 100)",
                rusqlite::params![legacy_salt, legacy_md5],
            )
            .unwrap();
        }
        assert!(!core.verify_thread_pin("t_legacy", "1111"));
        assert!(core.verify_thread_pin("t_legacy", "9876"));
        let (_, upgraded_hash) = core.db.conversation_pin("t_legacy").expect("upgraded pin");
        assert!(
            upgraded_hash.starts_with("argon2id$"),
            "PIN MD5 cũ phải được nâng cấp lên Argon2id: {upgraded_hash}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn merge_thread_sources_never_surfaces_hidden_message_preview() {
        let dir = std::env::temp_dir().join(format!(
            "zalo-app-chat-hidden-preview-{}-{}",
            std::process::id(),
            now_millis()
        ));
        let db = crate::db::Db::open(&dir).expect("Db::open");
        assert!(db.cache_message(
            "u_hid",
            "them",
            "An",
            "Tin hiển thị hợp lệ",
            1_000,
            Some("m_vis"),
            Some("c_vis"),
            "webchat",
            "",
        ));
        assert!(db.cache_message(
            "u_hid",
            "them",
            "An",
            "Mật khẩu ngân hàng tối mật",
            2_000,
            Some("m_hid"),
            Some("c_hid"),
            "webchat",
            "",
        ));
        db.update_conversation_last(
            "u_hid",
            "user",
            "Mật khẩu ngân hàng tối mật",
            "webchat",
            2_000,
            "m_hid",
            "c_hid",
        );
        // Ẩn tin mới nhất (ts = 2000).
        let _ = db.set_message_hidden("u_hid", "m_hid", "c_hid", 2_000, true);

        // Giả lập cả trường hợp row `conversations` cũ trên đĩa vẫn còn kẹt `last_text` của tin ẩn.
        {
            let conn = db.conn.lock().unwrap();
            conn.execute(
                "UPDATE conversations SET last_text = 'Mật khẩu ngân hàng tối mật', last_ts = 2000, last_msg_id = 'm_hid' WHERE id = 'u_hid'",
                [],
            )
            .unwrap();
        }

        let mut out = vec![json!({
            "id": "u_hid",
            "name": "An",
            "last": "Tin hiển thị hợp lệ",
            "lastTs": 1_000,
            "group": false,
        })];
        let registry = db.conversations();
        merge_thread_sources(
            &mut out,
            &Default::default(),
            &Default::default(),
            &Default::default(),
            &registry,
            &db,
            "me1",
            &Default::default(),
            &Default::default(),
        );
        assert_eq!(out[0]["last"], "Tin hiển thị hợp lệ");
        assert_ne!(out[0]["last"], "Mật khẩu ngân hàng tối mật");

        // Kể cả nhánh derived thread (chưa có sẵn trong `out`) cũng phải lấy tin hiển thị hợp lệ `m_vis`.
        let mut derived_out = Vec::new();
        merge_thread_sources(
            &mut derived_out,
            &Default::default(),
            &Default::default(),
            &Default::default(),
            &registry,
            &db,
            "me1",
            &Default::default(),
            &Default::default(),
        );
        assert_eq!(derived_out.len(), 1);
        assert!(
            !derived_out[0]["last"]
                .as_str()
                .unwrap_or("")
                .contains("Mật khẩu ngân hàng"),
            "derived preview={}",
            derived_out[0]["last"]
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn embed_meta_and_oa_extras_preserve_array_broadcast_with_property_ext() {
        let oa_arr = json!([
            {
                "title": "+20% Viettel - Thứ Năm may mắn",
                "description": "Tặng 20% giá trị thẻ nạp",
                "thumb": "https://cdn.zadn.vn/vt.jpg",
                "href": "https://oa.zalo.me/vt"
            },
            {
                "title": "Nạp ngay trên Zalo",
                "description": "null",
                "thumb": "https://cdn.zadn.vn/topup.png",
                "href": "https://oa.zalo.me/topup"
            }
        ]);
        let prop = json!({ "type": 0, "subType": 0 });
        // 1. content là Value::Array kèm propertyExt.
        let out_arr = embed_meta_in_content(Some(&oa_arr), None, Some(&prop), None);
        let parsed: Value = serde_json::from_str(&out_arr).expect("valid json");
        assert_eq!(parsed["title"], "+20% Viettel - Thứ Năm may mắn");
        assert_eq!(parsed["thumb"], "https://cdn.zadn.vn/vt.jpg");
        assert_eq!(parsed["attaches"].as_array().unwrap().len(), 2);

        // 2. content là chuỗi JSON array kèm propertyExt.
        let arr_str = Value::String(oa_arr.to_string());
        let out_str = embed_meta_in_content(Some(&arr_str), None, Some(&prop), None);
        let parsed2: Value = serde_json::from_str(&out_str).expect("valid json");
        assert_eq!(parsed2["attaches"].as_array().unwrap().len(), 2);
        assert_eq!(content_value_text(Some(&oa_arr), "chat.list.action"), "Tặng 20% giá trị thẻ nạp");

        // 3. content là plain text nhưng `m` mang `attaches` cấp ngoài.
        let msg_top = json!({
            "content": "+20% Viettel - Thứ Năm may mắn",
            "attaches": oa_arr
        });
        let merged = embed_oa_extras_in_content("+20% Viettel - Thứ Năm may mắn".into(), &msg_top);
        let p3: Value = serde_json::from_str(&merged).expect("valid json");
        assert_eq!(p3["thumb"], "https://cdn.zadn.vn/vt.jpg");
        assert_eq!(p3["attaches"].as_array().unwrap().len(), 2);
    }

    #[tokio::test]
    #[ignore]
    async fn live_inspect_get_mute_shape() {
        let dir = crate::default_data_dir().expect("data_dir");
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let core = Arc::new(AppCore::new(dir, tx).expect("core"));
        let sess = core.session_status().await;
        if sess.get("logged_in").and_then(Value::as_bool) != Some(true) {
            println!("[get_mute] not logged in");
            return;
        }
        let v = core.get_mute().await.expect("get_mute");
        let now_sec = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        let parsed = parse_muted_ids(&v, now_sec);
        println!("[get_mute] raw={v}");
        println!("[get_mute] parsed_active_count={} ids={parsed:?}", parsed.len());
    }
}

#[cfg(test)]
mod send_card_tests {
    use super::{build_contact_card_msg_info, extract_card_qr_url};
    use serde_json::{Value, json};

    #[test]
    fn extracts_card_qr_url_from_every_known_response_shape() {
        let url = "https://zalo.me/g/abc";
        assert_eq!(
            extract_card_qr_url(&json!({ "123": url }), "123").as_deref(),
            Some(url)
        );
        assert_eq!(
            extract_card_qr_url(&json!({ "data": { "123": url } }), "123").as_deref(),
            Some(url)
        );
        assert_eq!(
            extract_card_qr_url(&json!({ "data": "{\"123\":\"https://zalo.me/g/abc\"}" }), "123")
                .as_deref(),
            Some(url)
        );
        assert_eq!(extract_card_qr_url(&json!({ "data": { "123": "  " } }), "123"), None);
        assert_eq!(extract_card_qr_url(&json!({ "data": { "999": url } }), "123"), None);
        assert_eq!(extract_card_qr_url(&json!({}), "123"), None);
    }

    #[test]
    fn builds_contact_card_msg_info_with_optional_phone() {
        let no_phone: Value =
            serde_json::from_str(&build_contact_card_msg_info("u1", "https://qr", None)).unwrap();
        assert_eq!(no_phone["contactUid"], "u1");
        assert_eq!(no_phone["qrCodeUrl"], "https://qr");
        assert!(no_phone.get("phone").is_none());

        let blank_phone: Value =
            serde_json::from_str(&build_contact_card_msg_info("u1", "https://qr", Some("   ")))
                .unwrap();
        assert!(blank_phone.get("phone").is_none());

        let with_phone: Value = serde_json::from_str(&build_contact_card_msg_info(
            "u1",
            "https://qr",
            Some(" +84368983631 "),
        ))
        .unwrap();
        assert_eq!(with_phone["phone"], "+84368983631");

        // Từ chối chuỗi chứa ký tự điều khiển hoặc quá dài (>32 ký tự).
        let bad_ctrl: Value = serde_json::from_str(&build_contact_card_msg_info(
            "u1",
            "https://qr",
            Some("0909\n123456"),
        ))
        .unwrap();
        assert!(bad_ctrl.get("phone").is_none());

        let too_long = "0".repeat(40);
        let bad_len: Value = serde_json::from_str(&build_contact_card_msg_info(
            "u1",
            "https://qr",
            Some(&too_long),
        ))
        .unwrap();
        assert!(bad_len.get("phone").is_none());
    }
}
