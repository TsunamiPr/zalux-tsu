//! Quản lý phiên đăng nhập, xác thực mã QR và lưu trữ khoá phiên qua OS Keyring.
//!
//! - Secret Service: service `me.zalo.lite.unofficial`, user `session`.
//! - Cảnh báo khi chưa thể mã hoá thông tin đăng nhập trong `session.json` cũ.
//! - Không log `secret_key`/cookie.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use zalo_core::context::{create_pc_context, PC_USER_AGENT};
use zalo_core::qr::{self, HttpClient};

use crate::core::AppCore;

#[cfg(not(test))]
const KEYRING_SERVICE: &str = "me.zalo.lite.unofficial";
#[cfg(not(test))]
const KEYRING_USER: &str = "session";
const SESSION_FILE: &str = "session.json";

/// Giới hạn số lần tự tạo lại phiên QR trong suốt khi phiên chết giữa chừng
/// (`18010`/`18012` — server xoay QR với nhịp ngắn, phiên xoay sống ~15s nếu không
/// ai quét kịp, #79). Xoay `-20` bình thường KHÔNG đếm (hiển thị QR mới trong cùng
/// phiên). Vượt giới hạn thì dừng và trả nút "Lấy mã mới" về người dùng.
const MAX_QR_AUTO_RESTARTS: u32 = 4;

// Cùng định dạng với ảnh base64_qr của reqqr. URL chỉ là nội dung QR,
// không thực hiện HTTP và không gửi token cho dịch vụ tạo ảnh bên ngoài.
fn render_login_qr(token: &str) -> Option<String> {
    use base64::Engine as _;
    use image::{ImageBuffer, ImageFormat, Luma};
    use qrcodegen::{QrCode, QrCodeEcc};

    const MAX_TOKEN_BYTES: usize = 512;
    if !(1..=MAX_TOKEN_BYTES).contains(&token.len())
        || !token
            .bytes()
            .all(|b| b.is_ascii_graphic() && !matches!(b, b'&' | b'#' | b'?'))
    {
        return None;
    }
    let payload = format!("http://zaloapp.com/qr/l?tk={token}");
    let code = QrCode::encode_text(&payload, QrCodeEcc::Medium).ok()?;
    const BORDER: i32 = 4;
    const SCALE: u32 = 6;
    let side = (code.size() + 2 * BORDER) as u32 * SCALE;
    let image = ImageBuffer::from_fn(side, side, |x, y| {
        let dark = code.get_module((x / SCALE) as i32 - BORDER, (y / SCALE) as i32 - BORDER);
        Luma([if dark { 0u8 } else { 255u8 }])
    });
    let mut png = std::io::Cursor::new(Vec::new());
    image.write_to(&mut png, ImageFormat::Png).ok()?;
    Some(base64::engine::general_purpose::STANDARD.encode(png.into_inner()))
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct SessionFile {
    #[serde(default)]
    uid: String,
    /// Bó `{secret_key, cookies}` đã mã hoá AES-256-GCM bằng `HKDF(master_key, "session-v1")` (AAD = `uid`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    encrypted_secrets: Option<String>,
    /// Chỉ còn khi OS Keyring không khả dụng (fallback plaintext hoặc phiên cũ trước khi migrate).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    secret_key: Option<String>,
    #[serde(default)]
    imei: Option<String>,
    /// Rỗng khi đã mã hoá trong `encrypted_secrets`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    cookies: String,
    #[serde(default)]
    service_map: Value,
    #[serde(default)]
    zpw_ws: Vec<String>,
}

pub fn session_path(data_dir: &Path) -> PathBuf {
    data_dir.join(SESSION_FILE)
}

#[cfg(not(test))]
fn keyring_entry() -> Result<keyring::Entry, keyring::Error> {
    keyring::Entry::new(KEYRING_SERVICE, KEYRING_USER)
}

/// Đọc secret bản cũ (`user="session"`) từ keyring để migrate mượt sang `master_key_v1`.
fn load_legacy_secret() -> Option<String> {
    #[cfg(test)]
    {
        return None;
    }
    #[cfg(not(test))]
    {
        let entry = keyring_entry().ok()?;
        match entry.get_password() {
            Ok(s) if !s.is_empty() => Some(s),
            _ => None,
        }
    }
}

fn clear_legacy_secret() {
    #[cfg(not(test))]
    {
        if let Ok(e) = keyring_entry() {
            let _ = e.delete_credential();
        }
    }
}

pub(crate) fn peek_session_uid(data_dir: &Path) -> Option<String> {
    read_session(data_dir)
        .map(|s| s.uid)
        .filter(|u| !u.trim().is_empty())
}

fn read_session(data_dir: &Path) -> Option<SessionFile> {
    let path = session_path(data_dir);
    let raw = std::fs::read(&path).ok()?;
    match serde_json::from_slice::<SessionFile>(&raw) {
        Ok(s) if !s.uid.is_empty() => Some(s),
        Ok(_) => None,
        Err(e) => {
            // Không in nội dung file (có thể chứa secret/cookie).
            eprintln!("[session] session.json không hợp lệ: {e}");
            None
        }
    }
}

fn write_session(data_dir: &Path, sess: &SessionFile) -> Result<(), String> {
    use std::io::Write as _;

    let path = session_path(data_dir);
    let tmp = data_dir.join(format!("{SESSION_FILE}.tmp"));
    let raw = serde_json::to_vec_pretty(sess).map_err(|e| e.to_string())?;
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).write(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600);
    }
    let mut f = opts
        .open(&tmp)
        .map_err(|e| format!("mở {}: {e}", tmp.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        if let Ok(md) = f.metadata() {
            let mut p = md.permissions();
            if p.mode() & 0o777 != 0o600 {
                p.set_mode(0o600);
                let _ = f.set_permissions(p);
            }
        }
    }
    f.write_all(&raw)
        .and_then(|()| f.sync_all())
        .map_err(|e| format!("ghi {}: {e}", tmp.display()))?;
    drop(f);
    std::fs::rename(&tmp, &path).map_err(|e| format!("đổi tên {}: {e}", path.display()))?;
    Ok(())
}

/// Chỉ xoá khoá cũ sau khi đã thay thế session.json thành công.
fn restore_legacy_secrets(
    data_dir: &Path,
    sess: &mut SessionFile,
    master_key: Option<&[u8; 32]>,
    events: &crate::EventTx,
) -> Option<(String, String)> {
    let cookies = std::mem::take(&mut sess.cookies);
    let file_secret = sess.secret_key.take().filter(|s| !s.is_empty());
    let secret = match load_legacy_secret().or(file_secret) {
        Some(secret) if !cookies.is_empty() => secret,
        _ => {
            let _ = events.send(("legacy-session-incomplete".into(), Value::Null));
            return None;
        }
    };
    let migration = master_key
        .ok_or_else(|| "OS Keyring chưa sẵn sàng".to_string())
        .and_then(|key| crate::vault::encrypt_session_secrets(key, &sess.uid, &secret, &cookies))
        .and_then(|enc| {
            sess.encrypted_secrets = Some(enc);
            write_session(data_dir, sess)
        });
    match migration {
        Ok(()) => clear_legacy_secret(),
        Err(e) => {
            eprintln!("[session] chưa mã hoá được session.json cũ: {e}");
            let _ = events.send(("legacy-session-unencrypted".into(), Value::Null));
        }
    }
    Some((secret, cookies))
}

impl AppCore {
    pub async fn qr_status(&self) -> Value {
        self.last_status_value()
    }

    pub async fn qr_cancel(&self) -> Result<(), String> {
        self.set_cancel(true);
        Ok(())
    }

    /// Bắt đầu quy trình đăng nhập bằng mã QR (tương thích ngược với luồng `qr_start`).
    pub async fn login_qr(&self) -> Result<Value, String> {
        Err("dùng qr_start (màn hình QR mới)".into())
    }

    /// Tạo lại toàn bộ phiên QR (như `qr_start` nhưng không reset trạng thái UI).
    /// Dùng khi server xoay QR giữa chừng: phiên sau xoay ngắn ngủi nên ta tạo
    /// phiên mới có cửa sổ hợp lệ đầy đủ trong suốt với người dùng (#79).
    async fn restart_qr_session(
        &self,
        client: &HttpClient,
    ) -> Result<zalo_core::qr::QrBegin, String> {
        let mut work_ctx = {
            let mut ctx = Self::lock(&self.ctx).map_err(|e| e.to_string())?;
            *ctx = create_pc_context(None);
            ctx.imei = Some(zalo_core::utils::new_imei(PC_USER_AGENT));
            ctx.secret_key = None;
            ctx.uid = None;
            ctx.clone()
        };
        let begun = qr::request_qr(client, &mut work_ctx)
            .await
            .map_err(|e| e.to_string())?;
        {
            let mut ctx = Self::lock(&self.ctx).map_err(|e| e.to_string())?;
            *ctx = work_ctx;
        }
        Ok(begun)
    }

    /// Bắt đầu QR PC flow. Poll loop chạy nền và emit `qr-status`/`qr-done`.
    pub async fn qr_start(&self) -> Result<Value, String> {
        eprintln!("[qr] qr_start (pc flow)");
        // Xoá cookie / HTTP client của phiên trước để không dính phiên cũ khi quét tài khoản khác.
        // Dùng `qr_http_client()` (không bật `cookie_store(true)`) để tránh `reqwest` gửi 2 header `Cookie:`
        // lẫn lộn giữa `wpa.chat.zalo.me` và `qr.id.zalo.me` gây lỗi `getLoginInfo error_code: 102`.
        self.reset_account_caches();
        let client = qr::qr_http_client().map_err(|e| e.to_string())?;
        let mut work_ctx = {
            let mut ctx = Self::lock(&self.ctx)?;
            *ctx = create_pc_context(None);
            ctx.imei = Some(zalo_core::utils::new_imei(PC_USER_AGENT));
            ctx.secret_key = None;
            ctx.uid = None;
            ctx.clone()
        };
        self.set_cancel(false);
        let generation = self.next_qr_generation();
        self.set_last_status(json!({"state": "starting"}));

        let begun = qr::request_qr(&client, &mut work_ctx).await.map_err(|e| {
            eprintln!("[qr] reqqr thất bại: {e}");
            e.to_string()
        })?;
        eprintln!(
            "[qr] pc QR ok img_len={} timeout={}",
            begun.qr_image_b64.len(),
            begun.timeout_secs
        );
        {
            let mut ctx = Self::lock(&self.ctx)?;
            *ctx = work_ctx;
        }

        let image = begun.qr_image_b64.clone();
        let expires_in = begun.timeout_secs;
        let poll_interval = begun.retry_secs.max(2);
        // Báo waiting + ảnh NGAY (không đợi poll_scan đầu tiên, vì mạng chậm/timeout
        // sẽ khiến `qr_status` kẹt ở `starting` và UI mất QR).
        self.emit_status(json!({"state": "waiting", "qr_image": image}));

        let core = self.clone();
        tokio::spawn(async move {
            core.qr_poll_loop(client, begun, generation).await;
        });

        Ok(json!({
            "qr_image": image,
            "expires_in": expires_in,
            "poll_interval": poll_interval,
        }))
    }

    async fn qr_poll_loop(self, client: HttpClient, mut qr: qr::QrBegin, generation: u64) {
        let mut deadline = Instant::now() + Duration::from_secs(qr.timeout_secs.clamp(60, 150) as u64);
        qr.retry_secs = qr.retry_secs.max(2);
        let mut early_confirm: Option<Value> = None;
        let mut qr_auto_restarts: u32 = 0;

        loop {
            if generation != self.current_qr_generation() {
                return;
            }
            if self.cancel_flag() {
                self.emit_status(json!({"state": "cancelled"}));
                return;
            }
            if Instant::now() > deadline {
                self.emit_status(json!({"state": "expired"}));
                return;
            }
            let result = qr::poll_scan(&client, &qr.scan_url).await;
            if generation != self.current_qr_generation() {
                return;
            }
            if self.cancel_flag() {
                self.emit_status(json!({"state": "cancelled"}));
                return;
            }
            match result {
                Ok(qr::QrStatus::NewQr {
                    qr_image_b64,
                    token,
                    retry_secs,
                    scan_url,
                    confirm_url,
                }) => {
                    // Một số tài khoản chỉ nhận ntk, không kèm base64_qr (#111).
                    qr.qr_image_b64 = if !qr_image_b64.is_empty() {
                        qr_image_b64
                    } else if let Some(image) = render_login_qr(&token).filter(|_| token != qr.token_id) {
                        image
                    } else {
                        self.emit_status(json!({"state": "expired"}));
                        return;
                    };
                    if !token.is_empty() {
                        qr.token_id = token;
                    }
                    qr.scan_url = scan_url;
                    qr.confirm_url = confirm_url;
                    qr.retry_secs = retry_secs.clamp(1, 60);
                    deadline = Instant::now() + Duration::from_secs(qr.timeout_secs.clamp(60, 150) as u64);
                    self.emit_status(json!({
                        "state": "waiting",
                        "qr_image": qr.qr_image_b64,
                        "refreshed": true,
                    }));
                }
                Ok(qr::QrStatus::Confirmed(data)) => {
                    early_confirm = Some(data);
                    break;
                }
                Ok(qr::QrStatus::Waiting) => {
                    self.emit_status(json!({"state": "waiting"}));
                }
                Ok(qr::QrStatus::Scanned { avatar, name }) => {
                    self.emit_status(json!({
                        "state": "scanned",
                        "avatar": avatar,
                        "name": name,
                    }));
                    break;
                }
                Ok(qr::QrStatus::Expired) => {
                    // Phiên chết giữa chừng (`18010 Expired` / `18012 Invalid status`):
                    // server xoay QR với nhịp ngắn đối với client bị flag, phiên xoay
                    // chỉ sống ~15s nếu không ai quét kịp (#79). Tự tạo phiên mới
                    // TRONG SUỐT (không emit `expired` để UI không xoá QR/nháy lỗi —
                    // người dùng chỉ thấy QR thay đổi và quét tiếp như thường).
                    qr_auto_restarts = qr_auto_restarts.saturating_add(1);
                    eprintln!(
                        "[qr] phiên chết sau xoay, tự tạo phiên mới trong suốt lần {qr_auto_restarts}/{MAX_QR_AUTO_RESTARTS}"
                    );
                    if qr_auto_restarts > MAX_QR_AUTO_RESTARTS {
                        eprintln!("[qr] tự tạo phiên quá nhiều lần -> trả quyền chủ động về người dùng");
                        self.emit_status(json!({
                            "state": "error",
                            "message": "Mã QR liên tục được server làm mới. Bấm “Lấy mã mới”.",
                        }));
                        return;
                    }
                    match Self::restart_qr_session(&self, &client).await {
                        Ok(begun) => {
                            qr = begun;
                            qr.retry_secs = qr.retry_secs.max(2);
                            deadline = Instant::now()
                                + Duration::from_secs(qr.timeout_secs.clamp(60, 150) as u64);
                            self.emit_status(json!({
                                "state": "waiting",
                                "qr_image": qr.qr_image_b64,
                                "refreshed": true,
                            }));
                        }
                        Err(e) => {
                            eprintln!("[qr] tạo lại phiên QR thất bại: {e}");
                            self.emit_status(json!({"state": "expired"}));
                            return;
                        }
                    }
                }
                Err(e) => {
                    eprintln!("[qr] scan poll: {e}");
                    self.emit_status(json!({"state": "waiting"}));
                }
            }
            tokio::time::sleep(Duration::from_secs(qr.retry_secs as u64)).await;
        }

        let confirm_data = if let Some(data) = early_confirm {
            data
        } else {
            let confirm_deadline = Instant::now() + Duration::from_secs(90);
            loop {
                if generation != self.current_qr_generation() {
                    return;
                }
                if self.cancel_flag() {
                    self.emit_status(json!({"state": "cancelled"}));
                    return;
                }
                if Instant::now() > confirm_deadline {
                    self.emit_status(json!({"state": "expired"}));
                    return;
                }
                match qr::poll_confirm(&client, &qr.confirm_url).await {
                    Ok(qr::QrStatus::Confirmed(data)) => {
                        break data;
                    }
                    Ok(qr::QrStatus::Expired) | Ok(qr::QrStatus::NewQr { .. }) => {
                        self.emit_status(json!({"state": "expired"}));
                        return;
                    }
                    Ok(_) => {}
                    Err(e) => eprintln!("[qr] confirm poll: {e}"),
                }
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
        };

        self.emit_status(json!({"state": "confirmed"}));
        eprintln!("[qr] confirmed -> complete_login");

        let mut work_ctx = match Self::lock(&self.ctx) {
            Ok(ctx) => ctx.clone(),
            Err(e) => {
                self.emit_status(json!({"state": "error", "message": e}));
                return;
            }
        };
        match qr::complete_login(&client, &mut work_ctx).await {
            Ok(sess) => {
                // 1) Dừng ngay vòng lặp WS cũ, nâng `session_gen` và cô lập tuyệt đối theo tài khoản
                // trước khi chuyển SQLite sang `<data_dir>/accounts/<uid>/zalo-lite.db`.
                self.stop_live();
                self.bump_session_gen();
                if let Err(e) = self.db.switch_account(&self.data_dir, &sess.uid) {
                    eprintln!("[session] không chuyển được DB theo uid: {e}");
                    self.emit_status(json!({"state": "error", "message": e}));
                    return;
                }
                let cookies = zalo_core::webqr::cookie_header();
                self.reset_account_caches();
                zalo_core::webqr::seed_cookie_string(&cookies);
                crate::sync::reset_state(&self);

                if let Ok(mut ctx) = Self::lock(&self.ctx) {
                    *ctx = work_ctx.clone();
                }
                let encrypted_secrets = crate::vault::load_or_create_master_key().and_then(|mk| {
                    crate::vault::encrypt_session_secrets(&mk, &sess.uid, &sess.secret_key, &cookies)
                        .ok()
                });
                let sealed = encrypted_secrets.is_some();
                if sealed {
                    clear_legacy_secret();
                }
                let allow_plain = crate::vault::allow_unencrypted_storage();
                let ram_only = !sealed && !allow_plain;
                eprintln!(
                    "[session] lưu phiên uid_len={} sealed_in_vault={} ram_only={} cookies_len={} services={}",
                    sess.uid.len(),
                    sealed,
                    ram_only,
                    cookies.len(),
                    sess.service_map
                        .as_object()
                        .map(|o| o.len())
                        .unwrap_or(0)
                );

                let imei_val = Some(if sess.imei.is_empty() {
                    work_ctx.imei.clone().unwrap_or_default()
                } else {
                    sess.imei.clone()
                });
                if ram_only {
                    // Chính sách an toàn mặc định: khi OS Keyring không khả dụng và người dùng
                    // chưa chủ động bật lưu không mã hoá, TUYỆT ĐỐI không ghi secret/cookie dạng rõ
                    // xuống `session.json` — chỉ giữ phiên trong RAM và cảnh báo rõ lên giao diện.
                    self.emit(
                        "keyring-warning",
                        json!({
                            "ram_only": true,
                            "reason": crate::vault::keyring_unavailable_reason().unwrap_or_default(),
                        }),
                    );
                } else {
                    let file = SessionFile {
                        uid: sess.uid.clone(),
                        encrypted_secrets,
                        secret_key: if sealed {
                            None
                        } else {
                            Some(sess.secret_key.clone())
                        },
                        imei: imei_val.clone(),
                        cookies: if sealed {
                            String::new()
                        } else {
                            cookies.clone()
                        },
                        service_map: sess.service_map.clone(),
                        zpw_ws: sess.zpw_ws.clone(),
                    };
                    if let Err(e) = write_session(&self.data_dir, &file) {
                        // Vẫn dùng được trong RAM; chỉ mất phiên khi khởi động lại.
                        eprintln!("[session] không ghi được session.json: {e}");
                    }
                }

                {
                    if let Ok(mut ctx) = Self::lock(&self.ctx) {
                        ctx.uid = Some(sess.uid.clone());
                        ctx.secret_key = Some(sess.secret_key.clone());
                        ctx.imei = imei_val;
                    }
                    if let Ok(mut c) = Self::lock(&self.cookies) {
                        *c = cookies;
                    }
                    if let Ok(mut sm) = Self::lock(&self.service_map) {
                        *sm = sess.service_map.clone();
                    }
                    if let Ok(mut ws) = Self::lock(&self.zpw_ws) {
                        *ws = sess.zpw_ws.clone();
                    }
                }

                // 1b) Lưu ngay `send2me_id` (Cloud của tôi / My Documents) nếu `getLoginInfo` trả về
                // để tài khoản mới vẫn thấy hội thoại Cloud ngay cả khi `getAllFriends` không trả My Documents.
                if let Some(s2m) = extract_send2me_id(&sess.raw_login_info) {
                    self.db.set_setting("send2me_id", &s2m);
                    self.db
                        .remember_conversation(&s2m, "Cloud của tôi", "", "cloud");
                }

                // 2) Phát hiện tuỳ chọn tick đồng bộ từ điện thoại (hoặc DB tài khoản mới chưa đồng bộ).
                let sync_intent = qr::detect_mobile_sync_intent(&confirm_data, &sess.raw_login_info);
                let fresh_db = self.db.setting("initial_sync_done").is_none()
                    && self.db.message_count() == 0;
                let auto_sync = match sync_intent.enabled {
                    Some(true) => true,
                    Some(false) => {
                        self.db.set_setting("initial_sync_done", "skipped");
                        false
                    }
                    None => fresh_db,
                };
                eprintln!(
                    "[session] qr sync intent: enabled={:?} src={:?} has_temp_key={} fresh_db={} -> auto_sync={}",
                    sync_intent.enabled,
                    sync_intent.source_key,
                    sync_intent.temp_key.is_some(),
                    fresh_db,
                    auto_sync
                );

                self.emit(
                    "qr-done",
                    json!({"uid": sess.uid, "ws": sess.zpw_ws, "auto_sync": auto_sync}),
                );
                // Bắt đầu nhận tin realtime ngay sau khi có phiên.
                let core_arc = Arc::new(self.clone());
                crate::live::start(core_arc.clone());
                if auto_sync {
                    // Luôn truyền `syncType = 0` trong yêu cầu khởi tạo phiên đồng bộ kể cả khi
                    // đồng bộ tự động sau QR với `tempKey = dkey` (`status = 5 BypassConfirmed`).
                    crate::sync::spawn_initial_sync(
                        core_arc,
                        sess.uid.clone(),
                        0,
                        sync_intent.temp_key,
                    );
                }
            }
            Err(e) => {
                eprintln!("[qr] complete_login thất bại: {e}");
                self.emit_status(json!({"state": "error", "message": e.to_string()}));
            }
        }
    }

    /// Trạng thái phiên: RAM → `session.json` (keyring/migrate) → validate API nhẹ.
    /// Cấu trúc trả về: `{logged_in, uid}` / `{logged_in: false}` /
    /// `{logged_in:false, expired:true}`.
    pub async fn session_status(&self) -> Value {
        // 1) Fast path: RAM đã có phiên dùng được.
        {
            let ram_uid = {
                let ctx = match Self::lock(&self.ctx) {
                    Ok(c) => c,
                    Err(_) => return json!({"logged_in": false}),
                };
                match (ctx.uid.clone(), ctx.secret_key.clone()) {
                    (Some(uid), Some(secret)) if !uid.is_empty() && !secret.is_empty() => Some(uid),
                    _ => None,
                }
            };
            if let Some(uid) = ram_uid {
                let cookies_ok = Self::lock(&self.cookies)
                    .map(|c| !c.is_empty())
                    .unwrap_or(false);
                if cookies_ok {
                    crate::live::start(Arc::new(self.clone()));
                    return json!({"logged_in": true, "uid": uid});
                }
            }
        }

        // 2-4) Đọc session.json + keyring + mở SQLite riêng của tài khoản trong `spawn_blocking`
        // để TUYỆT ĐỐI không chặn luồng UI / Tokio khi DB lớn chạy WAL recovery hoặc tạo index.
        let prev_uid = self
            .current_uid()
            .or_else(|| self.db.current_owner_uid());
        let data_dir = self.data_dir.clone();
        let db = self.db.clone();
        let events = self.events.clone();
        let loaded = tokio::task::spawn_blocking(move || {
            let mut sess = read_session(&data_dir)?;
            let master_key = crate::vault::load_or_create_master_key();

            let (secret, cookies) = if let Some(ref enc) = sess.encrypted_secrets {
                let mk = master_key?;
                match crate::vault::decrypt_session_secrets(&mk, &sess.uid, enc) {
                    Ok(pair) => pair,
                    Err(e) => {
                        eprintln!("[session] {e}");
                        return None;
                    }
                }
            } else {
                restore_legacy_secrets(&data_dir, &mut sess, master_key.as_ref(), &events)?
            };

            if secret.is_empty() || cookies.is_empty() {
                return None;
            }
            if let Err(e) = db.switch_account(&data_dir, &sess.uid) {
                eprintln!("[session] không mở được DB riêng cho phiên: {e}");
                return None;
            }
            Some((sess, secret, cookies))
        })
        .await
        .ok()
        .flatten();

        let Some((sess, secret, cookies)) = loaded else {
            return json!({"logged_in": false});
        };

        if prev_uid.as_deref() != Some(sess.uid.as_str()) {
            if prev_uid.is_some() {
                self.stop_live();
                crate::sync::reset_state(self);
            }
            self.bump_session_gen();
            self.reset_account_caches();
        }

        {
            let mut ctx = match Self::lock(&self.ctx) {
                Ok(c) => c,
                Err(_) => return json!({"logged_in": false}),
            };
            ctx.uid = Some(sess.uid.clone());
            ctx.secret_key = Some(secret);
            ctx.imei = sess.imei.clone();
        }
        if let Ok(mut c) = Self::lock(&self.cookies) {
            *c = cookies.clone();
        }
        if let Ok(mut sm) = Self::lock(&self.service_map) {
            *sm = sess.service_map.clone();
        }
        if let Ok(mut ws) = Self::lock(&self.zpw_ws) {
            *ws = sess.zpw_ws.clone();
        }
        zalo_core::webqr::seed_cookie_string(&cookies);

        // Khởi động lạc quan (optimistic startup): trả logged_in ngay lập tức để UI hiện Tầng 1
        // từ SQLite trong < 50ms mà không bị treo chờ HTTP `validate_session()` tới 6 giây.
        // Kiểm tra tính hợp lệ phiên chạy ngầm; nếu server báo hết hạn (code 600) → `force_logout()`
        // tự phát `session-expired` đưa UI về QR.
        let core_arc = Arc::new(self.clone());
        crate::live::start(Arc::clone(&core_arc));
        tokio::spawn(async move {
            if matches!(core_arc.validate_session().await, Some(false)) {
                core_arc.force_logout();
            }
        });
        json!({"logged_in": true, "uid": sess.uid})
    }

    /// Gọi API nhẹ để kiểm tra phiên. `None` = không kết luận được (lỗi mạng).
    /// Gọi từ các đường API (đặc biệt gửi tin) khi gặp lỗi có thể do phiên hết hạn.
    /// Chỉ `force_logout` khi `validate_session` kết luận chắc chắn (600/401/403);
    /// lỗi mạng thường không kết luận được nên không đụng phiên (#57/#79 phản hồi user:
    /// "đứt session cần quay lại màn QR, không thể cứ nằm trong shell mà gửi không được").
    /// Có cooldown 5s + guard chống chạy song song để không spam khi nhiều tin lỗi dồn dập.
    pub(crate) fn spawn_session_validate(&self) {
        static STATE: std::sync::Mutex<Option<Instant>> = std::sync::Mutex::new(None);
        static INFLIGHT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        use std::sync::atomic::Ordering;

        let mut last = match STATE.lock() {
            Ok(g) => g,
            Err(_) => return,
        };
        if let Some(t) = *last {
            if t.elapsed() < Duration::from_secs(5) {
                return;
            }
        }
        if INFLIGHT
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            return;
        }
        *last = Some(Instant::now());
        drop(last);
        let core = self.clone();
        tokio::spawn(async move {
            let verdict = tokio::time::timeout(Duration::from_secs(10), core.validate_session())
                .await
                .ok()
                .flatten();
            INFLIGHT.store(false, Ordering::Release);
            if verdict == Some(false) {
                eprintln!("[session] validate sau lỗi API: phiên đã hết hạn -> force_logout");
                core.force_logout();
            }
        });
    }

    /// Nhận biết lỗi transport có phải "phiên hết hạn" không bàn cãi hay không.
    pub(crate) fn note_session_error_if_auth(&self, err: &zalo_core::error::ZaloApiError) {
        let auth = matches!(
            err,
            zalo_core::error::ZaloApiError::Coded { code, .. } if *code == 600
        ) || matches!(
            err,
            zalo_core::error::ZaloApiError::Http(h)
                if h.status().is_some_and(|s| matches!(s.as_u16(), 401 | 403))
        );
        if auth {
            self.spawn_session_validate();
        }
    }

    pub(crate) async fn validate_session(&self) -> Option<bool> {
        let (secret, cookies, imei, uid) = {
            let ctx = Self::lock(&self.ctx).ok()?;
            let secret = ctx.secret_key.clone()?;
            let imei = ctx.imei.clone().unwrap_or_default();
            let uid = ctx.uid.clone().unwrap_or_default();
            let cookies = Self::lock(&self.cookies).ok()?.clone();
            (secret, cookies, imei, uid)
        };
        if cookies.is_empty() {
            return Some(false);
        }
        let mut ctx = create_pc_context(None);
        ctx.uid = Some(uid);
        ctx.secret_key = Some(secret.clone());
        ctx.imei = Some(imei.clone());
        ctx.user_agent = Some(PC_USER_AGENT.into());
        let params = json!({"threadIdLocalMsgId": "{}", "imei": imei});
        let fut = zalo_core::api::pc_get_with_cookies(
            &ctx,
            &secret,
            "https://tt-convers-wpa.chat.zalo.me",
            "/api/preloadconvers/get-last-msgs",
            &params,
            Some(&cookies),
        );
        match tokio::time::timeout(Duration::from_secs(6), fut).await {
            Ok(Ok(_)) => Some(true),
            Ok(Err(zalo_core::error::ZaloApiError::Coded { code, .. })) if code == 600 => {
                Some(false)
            }
            Ok(Err(zalo_core::error::ZaloApiError::Http(e)))
                if e.status()
                    .is_some_and(|s| matches!(s.as_u16(), 401 | 403)) =>
            {
                Some(false)
            }
            Ok(Err(zalo_core::error::ZaloApiError::Message(msg)))
                if msg.contains("HTTP 401") || msg.contains("HTTP 403") =>
            {
                Some(false)
            }
            _ => None,
        }
    }

    /// Xoá phiên khi server báo hết hạn; emit `session-expired`.
    pub(crate) fn force_logout(&self) {
        self.bump_session_gen();
        self.set_cancel(true);
        let _ = self.call.hangup();
        crate::group_engine::force_stop(self);
        crate::sync::reset_state(self);
        self.stop_live();
        let _ = self.clear_session_state();
        let _ = self.db.switch_to_empty();
        if let Err(e) = std::fs::remove_file(session_path(&self.data_dir)) {
            if e.kind() != std::io::ErrorKind::NotFound {
                eprintln!("[session] không xoá được session.json: {e}");
            }
        }
        clear_legacy_secret();
        self.emit("session-expired", json!({}));
    }

    /// Đăng xuất. `wipe=true` xoá luôn toàn bộ DB, tệp (`files/`), ảnh đệm (`thumbs/`) và log của tài khoản hiện tại trên máy.
    /// Thiết kế không bao giờ treo trên Windows NTFS:
    /// 1. Dừng sync/WS + gọi `db.interrupt_all()` (lock-free `sqlite3_interrupt()`) ngay lập tức.
    /// 2. Giới hạn `logout_server()` tối đa 2 giây.
    /// 3. Bỏ qua `db.wipe_all()` (`DELETE + VACUUM` hàng trăm nghìn dòng thừa) khi xoá thẳng thư mục `accounts/<uid>/`.
    /// 4. Đóng sạch mọi handle SQLite bằng `switch_to_empty()`, rồi xoá thư mục với cơ chế retry + đổi tên `.trash-*`
    ///    dự phòng nếu Windows Defender đang quét thoáng qua tệp trên NTFS.
    pub async fn logout(&self, wipe: bool) -> Result<(), String> {
        let acct_dir = self.account_data_dir();
        let data_dir = self.data_dir.clone();

        // 1. Dừng ngay toàn bộ sync, cuộc gọi, và ngắt mọi truy vấn SQLite đang kẹt TRƯỚC khi chờ mạng.
        self.set_cancel(true);
        let _ = self.call.hangup();
        crate::group_engine::force_stop(self);
        crate::sync::reset_state(self);
        self.db.interrupt_all();

        // 2. Báo máy chủ Zalo thu hồi phiên best-effort với timeout cứng 2 giây (tránh treo khi mạng yếu).
        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), self.logout_server()).await;

        self.bump_session_gen();
        self.stop_live();
        self.next_qr_generation();
        self.clear_session_state()?;

        let accounts_root = data_dir.join("accounts");
        let is_isolated_account_dir =
            acct_dir != data_dir && acct_dir.starts_with(&accounts_root);

        // 3. Đóng toàn bộ handle SQLite (`conn`, `read_conn`, `bg_read_conn`, `search_conn`) trên `spawn_blocking`.
        //    CHỈ chạy `wipe_all()` khi không có thư mục tài khoản riêng (fallback hiếm trên DB legacy/in-memory).
        let db_close = self.db.clone();
        let wipe_fallback_sql = wipe && !is_isolated_account_dir;
        let db_result = tokio::task::spawn_blocking(move || {
            let result = if wipe_fallback_sql {
                db_close.wipe_all()
            } else {
                Ok(())
            };
            result.and(db_close.switch_to_empty())
        })
        .await
        .unwrap_or_else(|e| Err(e.to_string()));

        // 4. Xoá thư mục tài khoản + tệp tạm trên luồng blocking (an toàn trên Windows NTFS).
        let data_result = if wipe {
            tokio::task::spawn_blocking(move || {
                // Giữ lỗi đầu tiên nhưng vẫn tiếp tục dọn các tệp còn lại.
                let mut result = db_result;
                if is_isolated_account_dir {
                    result = result.and(remove_dir_windows_safe(&acct_dir, &accounts_root));
                }
                for name in [
                    "sync.log",
                    "sync.log.1",
                    "ws.log",
                    "call.log",
                    "call.log.1",
                    "group.log",
                    "ui.log",
                    "app.log.old",
                    "zalux-packs.json",
                ] {
                    if is_isolated_account_dir {
                        let removed = std::fs::remove_file(acct_dir.join(name));
                        result = result.and(cleanup_result(name, removed));
                    }
                    let removed = std::fs::remove_file(data_dir.join(name));
                    result = result.and(cleanup_result(name, removed));
                }
                // `app.log` đang được stderr của tiến trình ghi vào → cắt rỗng thay vì xoá.
                let truncate = std::fs::OpenOptions::new()
                    .write(true)
                    .open(data_dir.join("app.log"))
                    .and_then(|f| f.set_len(0));
                result = result.and(cleanup_result("app.log", truncate));
                for sub in ["rich-cache", "paste"] {
                    let removed = std::fs::remove_dir_all(data_dir.join(sub));
                    result = result.and(cleanup_result(sub, removed));
                }
                result
            })
            .await
            .unwrap_or_else(|e| Err(e.to_string()))
        } else {
            db_result
        };
        let removed = std::fs::remove_file(session_path(&self.data_dir));
        clear_legacy_secret();
        if let Err(e) = cleanup_result(SESSION_FILE, removed) {
            self.emit("logged-out", json!({}));
            if let Err(data_error) = data_result {
                eprintln!("[session] lỗi dọn dữ liệu khi đăng xuất: {data_error}");
            }
            return Err(format!(
                "Không xoá được {e}. Ứng dụng có thể tự nạp lại phiên khi mở lần sau."
            ));
        }
        if let Err(e) = data_result {
            self.emit("logged-out", json!({}));
            return Err(if wipe {
                format!("Đã thoát phiên trên máy nhưng chưa xoá hết dữ liệu: {e}")
            } else {
                format!("Đã thoát phiên nhưng chưa đóng được cơ sở dữ liệu tài khoản: {e}")
            });
        }
        if wipe {
            self.emit("data-wiped", json!({}));
        }
        Ok(())
    }

    fn emit_status(&self, value: Value) {
        self.set_last_status(value.clone());
        self.emit("qr-status", value);
    }
}

fn cleanup_result(name: &str, result: std::io::Result<()>) -> Result<(), String> {
    match result {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("{name}: {e}")),
    }
}

fn remove_dir_or_absent(dir: &Path) -> bool {
    std::fs::remove_dir_all(dir).is_ok() || matches!(dir.try_exists(), Ok(false))
}

/// Xoá thư mục tài khoản an toàn trên Windows NTFS:
/// thử xoá trực tiếp tối đa 4 nhịp (cách 80ms) để vượt qua khoá tạm của Windows Defender;
/// nếu vẫn vướng handle, đổi tên sang `accounts/.trash-<ts>` rồi dọn ở nền / lần khởi động sau
/// để người dùng thoát ngay trong `< 300ms`.
pub(crate) fn remove_dir_windows_safe(dir: &Path, accounts_root: &Path) -> Result<(), String> {
    for attempt in 0..4 {
        if remove_dir_or_absent(dir) {
            return Ok(());
        }
        if attempt < 3 {
            std::thread::sleep(std::time::Duration::from_millis(80));
        }
    }
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let stem = dir
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("acct");
    let trash_dir = accounts_root.join(format!(".trash-{stem}-{ts}"));
    if let Err(e) = std::fs::rename(dir, &trash_dir) {
        if matches!(dir.try_exists(), Ok(false)) {
            return Ok(());
        }
        return Err(format!("không thể xoá hoặc đổi tên thư mục tài khoản: {e}"));
    }
    if remove_dir_or_absent(&trash_dir) {
        return Ok(());
    }
    std::thread::spawn(move || {
        for _ in 0..10 {
            std::thread::sleep(std::time::Duration::from_secs(2));
            if remove_dir_or_absent(&trash_dir) {
                break;
            }
        }
    });
    Err("thư mục tài khoản đang chờ xoá. Ứng dụng sẽ thử lại ở nền và khi mở lại.".into())
}

/// Dọn mọi thư mục `accounts/.trash-*` còn sót lại từ lượt đăng xuất xoá DB trước (chạy nền lúc khởi động).
pub fn cleanup_trashed_account_dirs(data_dir: &Path) {
    let accounts_root = data_dir.join("accounts");
    let Ok(rd) = std::fs::read_dir(&accounts_root) else {
        return;
    };
    for ent in rd.flatten() {
        let name = ent.file_name().to_string_lossy().to_string();
        if name.starts_with(".trash-") {
            let _ = std::fs::remove_dir_all(ent.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_qr_render_is_a_png_and_changes_with_token() {
        use base64::Engine as _;
        for bad in ["", "a&b", "a#b", "a?b", "a b", "a\0b", "a\x7f", "a\n", "mã"] {
            assert!(render_login_qr(bad).is_none());
        }
        assert!(render_login_qr(&"x".repeat(513)).is_none());
        assert!(render_login_qr(&"x".repeat(512)).is_some());
        let first = render_login_qr("test-token-1").unwrap();
        assert_ne!(first, render_login_qr("test-token-2").unwrap());
        let png = base64::engine::general_purpose::STANDARD.decode(first).unwrap();
        assert!(image::load_from_memory(&png).is_ok());
    }

    fn test_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "zalo-app-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&dir).unwrap();
        dir
    }

    #[test]
    fn legacy_session_warns_until_encrypted_copy_is_committed() {
        let dir = test_dir("legacy-session");
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let legacy = SessionFile {
            uid: "1000000001".into(),
            secret_key: Some("test-key".into()),
            cookies: "test=cookie".into(),
            ..Default::default()
        };
        write_session(&dir, &legacy).unwrap();
        let original = std::fs::read(session_path(&dir)).unwrap();
        let credentials = (legacy.secret_key.unwrap(), legacy.cookies);
        let key = [7; 32];
        let tmp = dir.join("session.json.tmp");
        // Chặn ghi tệp tạm ngay cả khi đã lấy được khoá.
        std::fs::create_dir(&tmp).unwrap();
        for master_key in [None, Some(&key)] {
            let mut sess = read_session(&dir).unwrap();
            let restored = restore_legacy_secrets(&dir, &mut sess, master_key, &tx);
            assert_eq!(restored.unwrap(), credentials);
            assert_eq!(
                rx.try_recv().unwrap(),
                ("legacy-session-unencrypted".into(), Value::Null)
            );
            assert_eq!(std::fs::read(session_path(&dir)).unwrap(), original);
        }

        std::fs::remove_dir(tmp).unwrap();
        let mut sess = read_session(&dir).unwrap();
        let restored = restore_legacy_secrets(&dir, &mut sess, Some(&key), &tx);
        assert_eq!(restored.unwrap(), credentials);
        assert!(rx.try_recv().is_err());
        let saved = read_session(&dir).unwrap();
        assert!(saved.secret_key.is_none() && saved.cookies.is_empty());
        let enc = saved.encrypted_secrets.unwrap();
        assert_eq!(
            crate::vault::decrypt_session_secrets(&key, &saved.uid, &enc).unwrap(),
            credentials
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn incomplete_legacy_session_requests_qr_instead_of_keyring_retry() {
        let dir = test_dir("incomplete-legacy");
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        for (secret_key, cookies) in [(Some("test-key".into()), ""), (None, "test=cookie")] {
            let mut sess = SessionFile {
                uid: "1000000001".into(),
                secret_key,
                cookies: cookies.into(),
                ..Default::default()
            };
            assert!(restore_legacy_secrets(&dir, &mut sess, Some(&[7; 32]), &tx).is_none());
            assert_eq!(
                rx.try_recv().unwrap(),
                ("legacy-session-incomplete".into(), Value::Null)
            );
            assert!(rx.try_recv().is_err());
            assert!(!session_path(&dir).exists());
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn session_path_is_inside_data_dir() {
        let dir = PathBuf::from("/tmp/zalo-data");
        assert_eq!(session_path(&dir), dir.join("session.json"));
    }

    #[test]
    fn session_file_roundtrip_has_tauri_keys() {
        let dir = std::env::temp_dir().join(format!(
            "zalo-app-session-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let sess = SessionFile {
            uid: "123".into(),
            encrypted_secrets: None,
            secret_key: Some("plain-fallback".into()),
            imei: Some("imei".into()),
            cookies: "a=b".into(),
            service_map: json!({"chat": ["https://example"]}),
            zpw_ws: vec!["wss://ws".into()],
        };
        write_session(&dir, &sess).unwrap();
        let loaded = read_session(&dir).expect("read back");
        assert_eq!(loaded.uid, "123");
        assert_eq!(loaded.cookies, "a=b");
        assert_eq!(loaded.zpw_ws, vec!["wss://ws".to_string()]);
        // Tệp lưu ở dạng JSON object phẳng để đảm bảo tương thích định dạng lưu trữ giữa các phiên bản.
        let raw = std::fs::read_to_string(session_path(&dir)).unwrap();
        let v: Value = serde_json::from_str(&raw).unwrap();
        assert!(v.get("uid").is_some());
        assert!(v.get("cookies").is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_session_returns_none() {
        let dir = std::env::temp_dir().join(format!(
            "zalo-app-session-missing-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        assert!(read_session(&dir).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn write_session_enforces_mode_0600_atomically() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = std::env::temp_dir().join(format!(
            "zalo-app-session-mode0600-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let sess = SessionFile {
            uid: "u999".into(),
            encrypted_secrets: Some("sealed-payload".into()),
            ..Default::default()
        };
        write_session(&dir, &sess).expect("write_session");
        let md = std::fs::metadata(session_path(&dir)).expect("metadata");
        assert_eq!(md.permissions().mode() & 0o777, 0o600);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn logout_wipe_removes_account_files_thumbs_and_db_directory() {
        let dir = std::env::temp_dir().join(format!(
            "zalo-app-session-wipe-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let core = AppCore::new(dir.clone(), tx).expect("AppCore::new");

        let uid_a = "1000000001";
        let uid_b = "1000000002";
        core.db
            .switch_account(&dir, uid_a)
            .expect("switch_account uid_a");
        {
            let mut ctx = AppCore::lock(&core.ctx).unwrap();
            ctx.uid = Some(uid_a.to_string());
        }
        write_session(
            &dir,
            &SessionFile {
                uid: uid_a.to_string(),
                secret_key: Some("sk".into()),
                cookies: "a=b".into(),
                ..Default::default()
            },
        )
        .expect("write_session");

        let acct_a = core.account_data_dir();
        assert_eq!(acct_a, dir.join("accounts").join(uid_a));
        let files_dir = acct_a.join("files").join("t1");
        let thumbs_dir = acct_a.join("thumbs");
        std::fs::create_dir_all(&files_dir).unwrap();
        std::fs::create_dir_all(&thumbs_dir).unwrap();
        std::fs::write(files_dir.join("sensitive.pdf"), b"secret-doc").unwrap();
        std::fs::write(thumbs_dir.join("photo-orig.bin"), b"secret-img").unwrap();
        std::fs::write(acct_a.join("sync.log"), b"log").unwrap();

        // Tài khoản khác trên cùng máy phải được bảo toàn tuyệt đối.
        let acct_b = dir.join("accounts").join(uid_b);
        std::fs::create_dir_all(acct_b.join("files")).unwrap();
        std::fs::write(acct_b.join("files").join("keep.txt"), b"keep").unwrap();

        let gen_before = core.current_session_gen();
        core.logout(true).await.expect("logout(wipe=true)");
        assert!(std::iter::from_fn(|| rx.try_recv().ok()).any(|(event, _)| event == "data-wiped"));

        assert!(core.current_session_gen() > gen_before);
        assert!(
            !acct_a.exists(),
            "toàn bộ thư mục accounts/<uid> (files, thumbs, .db, -wal, -shm, log) phải bị xoá sạch"
        );
        assert!(!session_path(&dir).exists());
        assert!(
            acct_b.join("files").join("keep.txt").is_file(),
            "không được đụng tới dữ liệu của tài khoản khác"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn logout_warns_of_session_restore_when_session_file_cannot_be_removed() {
        for wipe in [false, true] {
            let dir = test_dir("session-removal");
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            let core = AppCore::new(dir.clone(), tx).unwrap();
            AppCore::lock(&core.ctx).unwrap().uid = Some("1000000001".into());
            // Buộc remove_file thất bại trên mọi nền tảng.
            std::fs::create_dir(session_path(&dir)).unwrap();
            let error = core.logout(wipe).await.unwrap_err();
            assert!(error.contains("session.json") && error.contains("nạp lại phiên"));
            assert!(!error.contains("Đã thoát phiên"));
            assert!(core.current_uid().is_none());
            let events: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok())
                .map(|(event, _)| event)
                .collect();
            assert!(events.iter().any(|e| e == "logged-out"));
            assert!(!events.iter().any(|e| e == "data-wiped"));
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[tokio::test]
    async fn normal_logout_reports_db_close_failure_and_still_removes_session() {
        let dir = test_dir("logout-db-error");
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let core = AppCore::new(dir.clone(), tx).unwrap();
        std::fs::write(session_path(&dir), b"{}").unwrap();
        // Làm hỏng khoá riêng của DB thử nghiệm để switch_to_empty() trả lỗi.
        let conn = core.db.conn.clone();
        let thread = std::thread::spawn(move || {
            let _guard = conn.lock().unwrap();
            panic!("poison test DB lock");
        });
        assert!(thread.join().is_err());
        let error = core.logout(false).await.unwrap_err();
        assert!(error.contains("SQLite"));
        assert!(!session_path(&dir).exists());
        assert!(std::iter::from_fn(|| rx.try_recv().ok()).any(|(event, _)| event == "logged-out"));
        drop(core);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn incomplete_wipe_logs_out_without_reporting_data_wiped() {
        let dir = test_dir("incomplete-wipe");
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let core = AppCore::new(dir.clone(), tx).unwrap();
        let uid = "1000000001";
        core.db.switch_account(&dir, uid).unwrap();
        AppCore::lock(&core.ctx).unwrap().uid = Some(uid.into());
        write_session(
            &dir,
            &SessionFile {
                uid: uid.into(),
                ..Default::default()
            },
        )
        .unwrap();
        // remove_file phải báo lỗi khi gặp thư mục, kể cả khi test có quyền root.
        std::fs::create_dir(dir.join("sync.log")).unwrap();
        std::fs::create_dir(dir.join("paste")).unwrap();
        let error = core.logout(true).await.unwrap_err();
        assert!(error.contains("sync.log"));
        assert!(core.current_uid().is_none());
        assert!(!session_path(&dir).exists());
        assert!(!dir.join("paste").exists());
        let events: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok())
            .map(|(event, _)| event)
            .collect();
        assert!(events.iter().any(|e| e == "logged-out"));
        assert!(!events.iter().any(|e| e == "data-wiped"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn locked_account_directory_does_not_report_wipe_success() {
        use std::os::windows::fs::OpenOptionsExt;

        let root = test_dir("locked-account");
        let account = root.join("1000000001");
        std::fs::create_dir(&account).unwrap();
        let locked = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .share_mode(0)
            .open(account.join("locked.db"))
            .unwrap();
        assert!(remove_dir_windows_safe(&account, &root).is_err());
        drop(locked);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn extract_send2me_id_reads_root_data_and_extra_variants() {
        assert_eq!(
            extract_send2me_id(&json!({"send2me_id": "24000001"})).as_deref(),
            Some("24000001")
        );
        assert_eq!(
            extract_send2me_id(&json!({"data": {"send2me_id": 24000002}})).as_deref(),
            Some("24000002")
        );
        assert_eq!(
            extract_send2me_id(&json!({"data": {"extra": {"send2me_id": "24000003"}}})).as_deref(),
            Some("24000003")
        );
        assert_eq!(extract_send2me_id(&json!({"send2me_id": "0"})), None);
    }
}

/// Trích `send2me_id` (UID hội thoại Cloud của tôi / My Documents) từ payload `getLoginInfo`.
pub(crate) fn extract_send2me_id(raw_login_info: &Value) -> Option<String> {
    let candidates = [
        raw_login_info.get("send2me_id"),
        raw_login_info.get("send2meId"),
        raw_login_info.pointer("/data/send2me_id"),
        raw_login_info.pointer("/data/send2meId"),
        raw_login_info.pointer("/extra/send2me_id"),
        raw_login_info.pointer("/data/extra/send2me_id"),
    ];
    for val in candidates.into_iter().flatten() {
        let s = match val {
            Value::String(s) => s.trim().to_string(),
            Value::Number(n) => n.to_string(),
            _ => continue,
        };
        if !s.is_empty() && s != "0" {
            return Some(s);
        }
    }
    None
}
