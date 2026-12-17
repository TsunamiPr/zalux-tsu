//! Luồng đăng nhập mã QR cho phiên desktop (`reqqr` → `pc-status` → `getLoginInfo`).
//!
//! Flow:
//! 1. `GET wpa.chat.zalo.me/api/login/reqqr?zcid&zcid_ext&enc_ver&params`
//!    (`params` = AES-128-CBC JSON `{computer_name, imei, language, ts}` with a
//!    per-request key derived from `(zcid, zcid_ext)`, same ParamsEncryptor math
//!    as chat; response `data` decrypts with the same key).
//!    Inner: `{base64_qr, token_id, qr_timeout, qr_retry, chk_wait_scan, ...}`.
//! 2. Poll `GET qr.id.zalo.me/polling/qr/pc-status?src=pc&code=<token_id>`
//!    until `data` carries `uid` (scanned+confirmed).
//! 3. `GET .../api/login/getServerInfo` (unsigned, then signed with
//!    `signkey=MD5("zsecure"+"getserverinfo"+values)`), then
//!    `GET .../api/login/getLoginInfo?...&params=` (per-request key again)
//!    → `loginInfo {uid, zpw_enk, zpw_ws, zpw_service_map_v3, ...}`.
//!
//! Khoá giải mã phiên là `zpw_enk` (AES-128-CBC, IV = 0 cho thân gói tin API).

use crate::context::Context;
use crate::crypto::aes_cbc_decrypt_request_key;
use crate::login::encrypt_params;
use crate::error::{Result, ZaloApiError};
use crate::utils::make_url;
use std::collections::BTreeMap;
use std::time::{SystemTime, UNIX_EPOCH};

pub const REQQR_URL: &str = "https://wpa.chat.zalo.me/api/login/reqqr";
pub const QR_POLL_URL: &str = "https://qr.id.zalo.me/polling/qr/pc-status";
pub const GET_SERVER_INFO_URL: &str = "https://wpa.chat.zalo.me/api/login/getServerInfo";
pub const GET_LOGIN_INFO_URL: &str = "https://wpa.chat.zalo.me/api/login/getLoginInfo";

/// HTTP client dùng riêng cho phiên đăng nhập QR (giữ cookie xuyên suốt các bước xác thực).
pub type HttpClient = reqwest::Client;

fn millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn sanitize_hostname(raw: &str) -> String {
    let cleaned: String = raw
        .trim()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        .take(48)
        .collect();
    if cleaned.is_empty() {
        "Zalux".to_string()
    } else {
        cleaned
    }
}

fn hostname() -> String {
    if let Ok(s) = std::fs::read_to_string("/etc/hostname") {
        let trimmed = s.trim();
        if !trimmed.is_empty() {
            return sanitize_hostname(trimmed);
        }
    }
    for key in ["COMPUTERNAME", "HOSTNAME"] {
        if let Ok(v) = std::env::var(key) {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                return sanitize_hostname(trimmed);
            }
        }
    }
    "Zalux".to_string()
}

fn json_uid_string(v: Option<&serde_json::Value>) -> Option<String> {
    match v {
        Some(serde_json::Value::String(s)) if !s.trim().is_empty() && s.trim() != "0" => {
            Some(s.trim().to_string())
        }
        Some(serde_json::Value::Number(n)) => {
            let s = n.to_string();
            if !s.is_empty() && s != "0" {
                Some(s)
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Cấu trúc tham số yêu cầu đăng nhập phiên desktop:
/// `{"language","client_time"(sec),"imei","computer_name","logged_uids","self_g":0,"qr_form":0}`.
fn pc_login_payload(ctx: &Context, ts_sec: i64) -> serde_json::Value {
    serde_json::json!({
        "language": ctx.language,
        "client_time": ts_sec,
        "imei": ctx.imei.clone().unwrap_or_default(),
        "computer_name": hostname(),
        "logged_uids": ctx.uid.clone().unwrap_or_default(),
        "self_g": 0,
        "qr_form": 0,
    })
}

/// Lab-only HTTP(S) proxy (e.g. `ZALO_LAB_PROXY=http://127.0.0.1:8080`).
/// Cho phép định tuyến qua HTTPS proxy cục bộ khi biến môi trường proxy được cấu hình.
pub fn lab_proxy() -> Option<String> {
    std::env::var("ZALO_LAB_PROXY").ok().filter(|s| !s.is_empty())
}

pub fn http_client_ua(ua: &str) -> Result<reqwest::Client> {
    let mut b = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(20))
        .http1_only()
        .pool_idle_timeout(std::time::Duration::from_secs(15))
        .cookie_store(true)
        .user_agent(ua.to_string());
    if let Some(p) = lab_proxy() {
        b = b.proxy(reqwest::Proxy::all(p).map_err(|e| ZaloApiError::Message(e.to_string()))?);
    }
    b.build().map_err(|e| ZaloApiError::Message(e.to_string()))
}

/// HTTP client chuyên biệt cho luồng QR PC (`reqqr` → `pc-status` → `getLoginInfo`):
/// **KHÔNG bật `cookie_store(true)`** vì luồng QR đã tự quản lý và bắc cầu cookie xuyên domain
/// (`wpa.chat.zalo.me` ↔ `qr.id.zalo.me`) qua `webqr::absorb_cookies` + `webqr::cookie_header`.
/// Bật song song `cookie_store(true)` + `.header("cookie", ...)` làm `reqwest` gửi **2 header `Cookie:`**
/// (chứa `zpw_sek` cũ lẫn mới) khiến `getLoginInfo` trả lỗi `error_code: 102`!
pub fn qr_http_client() -> Result<reqwest::Client> {
    let mut b = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(20))
        .http1_only()
        .pool_idle_timeout(std::time::Duration::from_secs(15))
        .cookie_store(false)
        .user_agent(crate::context::PC_USER_AGENT);
    if let Some(p) = lab_proxy() {
        b = b.proxy(reqwest::Proxy::all(p).map_err(|e| ZaloApiError::Message(e.to_string()))?);
    }
    b.build().map_err(|e| ZaloApiError::Message(e.to_string()))
}

pub fn http_client() -> Result<reqwest::Client> {
    let mut b = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(20))
        // Zalo CDN đôi khi đóng HTTP/2 stream giữa poll → ép HTTP/1.1 cho ổn định.
        .http1_only()
        .pool_idle_timeout(std::time::Duration::from_secs(15))
        .cookie_store(true)
        .user_agent(crate::context::PC_USER_AGENT);
    if let Some(p) = lab_proxy() {
        b = b.proxy(reqwest::Proxy::all(p).map_err(|e| ZaloApiError::Message(e.to_string()))?);
    }
    b.build().map_err(|e| ZaloApiError::Message(e.to_string()))
}

#[derive(Debug, Clone)]
pub struct QrBegin {
    /// `chk_wait_scan` URL (poll while waiting for the phone to scan).
    pub scan_url: String,
    /// `chk_wait_cfirm` URL (poll until the phone confirms).
    pub confirm_url: String,
    /// `token_id` dùng poll `pc-status?src=pc&code=<token_id>` (luồng PC gốc).
    /// Server cấp token mới mỗi lần xoay QR — token này không bao giờ "hết hạn"
    /// như URL `chk_wait_scan` một-lần-dùng (#79).
    pub token_id: String,
    pub qr_image_b64: String,
    pub timeout_secs: i64,
    pub retry_secs: i64,
    pub imei: String,
}

#[allow(dead_code)]
fn find_code(v: &serde_json::Value) -> Option<String> {
    // token_id looks like `X3552.0.<ts>.<hex>`; accept any such string recursively.
    if let Some(s) = v.as_str() {
        if s.starts_with('X') && s.matches('.').count() >= 3 {
            return Some(s.to_string());
        }
        return None;
    }
    if let Some(o) = v.as_object() {
        for k in ["token_id", "code", "qr_code", "token"] {
            if let Some(s) = o.get(k).and_then(|x| x.as_str()) {
                return Some(s.to_string());
            }
        }
        for vv in o.values() {
            if let Some(s) = find_code(vv) {
                return Some(s);
            }
        }
    }
    if let Some(a) = v.as_array() {
        for vv in a {
            if let Some(s) = find_code(vv) {
                return Some(s);
            }
        }
    }
    None
}

/// Step 1: request a QR. Returns QR image (base64 PNG) + poll code.
pub async fn request_qr(client: &reqwest::Client, ctx: &mut Context) -> Result<QrBegin> {
    // Xoá sạch cookie jar của phiên QR/đăng nhập cũ để `has_session_cookie()` không bị dương tính giả.
    crate::webqr::clear_cookies();
    let imei = ctx.imei.clone().ok_or_else(|| ZaloApiError::MissingParam("imei".into()))?;
    let ts_ms = millis();
    let payload = pc_login_payload(ctx, ts_ms / 1000);
    // encryptParam faithful: per-request key (zcid từ Date.now ms) + type/ver + signkey tính sẵn.
    ctx.first_launch_ms = Some(ts_ms);
    let enc = encrypt_params(ctx, &payload, "reqqr", true)?;
    let encrypt_key = enc.enk.clone().ok_or_else(|| ZaloApiError::MissingParam("enk".into()))?;
    let p = enc.params;
    let url = make_url(ctx, REQQR_URL, &p, false)?;
    let http = client.get(&url).send().await?;
    crate::webqr::absorb_cookies(http.headers());
    let resp: serde_json::Value = http
        .json()
        .await
        .map_err(|e| ZaloApiError::Message(format!("reqqr http: {e}")))?;
    if resp.get("error_code").and_then(|c| c.as_i64()) != Some(0) {
        return Err(ZaloApiError::Message(format!("reqqr rejected: {resp}")));
    }
    let data_b64 = resp
        .get("data")
        .and_then(|d| d.as_str())
        .ok_or_else(|| ZaloApiError::Message("reqqr: missing data".into()))?;
    let inner: serde_json::Value =
        serde_json::from_slice(&aes_cbc_decrypt_request_key(&encrypt_key, data_b64)?)?;
    if inner.get("error_code").and_then(|c| c.as_i64()) != Some(0) {
        return Err(ZaloApiError::Message(format!("reqqr inner error: {inner}")));
    }
    let data = &inner["data"];
    let get = |k: &str| data.get(k).and_then(|v| v.as_str()).unwrap_or("").to_string();
    let scan_url = get("chk_wait_scan");
    let confirm_url = get("chk_wait_cfirm");
    if scan_url.is_empty() || confirm_url.is_empty() {
        return Err(ZaloApiError::Message(
            "reqqr: missing chk_wait_scan/chk_wait_cfirm".into(),
        ));
    }
    Ok(QrBegin {
        scan_url,
        confirm_url,
        token_id: find_code(data).unwrap_or_default(),
        qr_image_b64: get("base64_qr"),
        timeout_secs: data.get("qr_timeout").and_then(|n| n.as_i64()).unwrap_or(180),
        retry_secs: data.get("qr_retry").and_then(|n| n.as_i64()).unwrap_or(3),
        imei,
    })
}

#[derive(Debug, Clone)]
pub enum QrStatus {
    Waiting,
    Scanned { avatar: String, name: String },
    Confirmed(serde_json::Value),
    Expired,
    /// Server có thể chỉ gửi token thay vì ảnh PNG khi xoay mã.
    NewQr {
        qr_image_b64: String,
        token: String,
        retry_secs: i64,
        scan_url: String,
        confirm_url: String,
    },
}

/// Phân loại phản hồi từ `chk_wait_scan`:
/// - Trên iPhone (iOS Zalo), ngay khi vừa quét mã (CHƯA bấm xác nhận "Đăng nhập"), `chk_wait_scan`
///   có thể trả đồng thời `avatar`, `display_name` VÀ `uid`, nhưng server CHƯA cấp cookie phiên `zpw_sek`.
/// - Nếu đã có ĐỒNG THỜI `uid` hợp lệ VÀ cookie phiên `zpw_sek` (người dùng quét & bấm Xác nhận nhanh
///   trong cùng một cửa sổ poll), xác nhận ngay để tránh gọi lại `chk_wait_cfirm` đã bị tiêu thụ.
/// - Ngược lại, khi mới có `avatar`/`display_name` hoặc chưa có `zpw_sek`, trả `QrStatus::Scanned`
///   để vòng poll tiếp tục gọi `chk_wait_cfirm` (`poll_confirm`).
fn classify_scan_response(resp: &serde_json::Value, has_session_cookie: bool) -> QrStatus {
    if let Some(status) = rotation_status(resp) {
        return status;
    }
    let data = &resp["data"];
    let avatar = data
        .get("avatar")
        .and_then(|a| a.as_str())
        .unwrap_or("")
        .to_string();
    let name = data
        .get("display_name")
        .and_then(|n| n.as_str())
        .unwrap_or("")
        .to_string();
    let has_uid = json_uid_string(data.get("uid")).is_some();
    if has_uid && has_session_cookie {
        return QrStatus::Confirmed(data.clone());
    }
    let has_profile_preview = !avatar.is_empty() || !name.is_empty();
    if has_profile_preview || has_uid {
        return QrStatus::Scanned { avatar, name };
    }
    expired_or(resp)
}

/// Phân loại phản hồi từ `chk_wait_cfirm`:
/// - Chỉ xác nhận khi đã có cookie phiên `zpw_sek` (kèm `uid`, hoặc `error_code == 0` với object `data`).
/// - Nếu `uid` xuất hiện nhưng chưa có `zpw_sek`, giữ `QrStatus::Waiting` để tiếp tục poll thay vì gọi
///   `complete_login` sớm gây lỗi 102.
fn classify_confirm_response(resp: &serde_json::Value, has_session_cookie: bool) -> QrStatus {
    if let Some(status) = rotation_status(resp) {
        return status;
    }
    let data = &resp["data"];
    let has_uid = json_uid_string(data.get("uid")).is_some();
    let ok_ec = resp.get("error_code").and_then(|c| c.as_i64()) == Some(0);
    if has_session_cookie && (has_uid || (ok_ec && data.is_object())) {
        return QrStatus::Confirmed(data.clone());
    }
    if has_uid && !has_session_cookie {
        return QrStatus::Waiting;
    }
    expired_or(resp)
}

/// Step 2a: poll the `chk_wait_scan` URL. Scanned when avatar/display_name present.
pub async fn poll_scan(client: &reqwest::Client, scan_url: &str) -> Result<QrStatus> {
    let resp = fetch_json_tolerant(client, scan_url).await?;
    let Some(resp) = resp else { return Ok(QrStatus::Waiting) };
    Ok(classify_scan_response(
        &resp,
        crate::webqr::has_session_cookie(),
    ))
}

/// Step 2b: poll the `chk_wait_cfirm` URL. Confirmed when `zpw_sek` session cookie arrives.
pub async fn poll_confirm(client: &reqwest::Client, confirm_url: &str) -> Result<QrStatus> {
    let resp = fetch_json_tolerant(client, confirm_url).await?;
    let Some(resp) = resp else { return Ok(QrStatus::Waiting) };
    Ok(classify_confirm_response(
        &resp,
        crate::webqr::has_session_cookie(),
    ))
}

/// Kiểm tra trước uid vì phản hồi đổi QR cũng có thể chứa uid (#111).
fn rotation_status(resp: &serde_json::Value) -> Option<QrStatus> {
    let data = &resp["data"];
    let field = |key: &str| data[key].as_str().unwrap_or("").trim();
    let img = field("base64_qr");
    let scan = field("chk_wait_scan");
    let confirm = field("chk_wait_cfirm");
    // Giữ nguyên token để render_login_qr phát hiện cả ký tự điều khiển ở hai đầu.
    let token = data["ntk"].as_str().unwrap_or("");
    let rotates_token = !token.is_empty() && !scan.is_empty();
    if img.is_empty() && !rotates_token && resp["error_code"].as_i64() != Some(-20) {
        return None;
    }
    // Không dùng lại URL xác nhận của mã trước khi thiếu dữ liệu.
    if scan.is_empty() || confirm.is_empty() || (img.is_empty() && token.is_empty()) {
        return Some(QrStatus::Expired);
    }
    Some(QrStatus::NewQr {
        qr_image_b64: img.to_owned(),
        token: token.to_owned(),
        retry_secs: data["qr_retry"].as_i64().unwrap_or(3),
        scan_url: scan.to_owned(),
        confirm_url: confirm.to_owned(),
    })
}

fn expired_or(resp: &serde_json::Value) -> QrStatus {
    let err_code = resp.get("error_code").and_then(|c| c.as_i64()).unwrap_or(0);
    let msg = resp
        .get("error_message")
        .and_then(|m| m.as_str())
        .unwrap_or("")
        .to_lowercase();
    if msg.contains("expir")
        || msg.contains("timeout")
        || msg.contains("hết hạn")
        || msg.contains("het han")
        || msg.contains("reject")
        || msg.contains("cancel")
        || msg.contains("từ chối")
        || msg.contains("tu choi")
        || msg.contains("đã huỷ")
        || msg.contains("đã hủy")
        || msg.contains("invalid")
        || msg.contains("không hợp lệ")
        || (err_code != 0 && err_code != 8 && !msg.is_empty() && !msg.contains("wait") && !msg.contains("chờ"))
    {
        QrStatus::Expired
    } else {
        QrStatus::Waiting
    }
}

/// Kết quả phân tích ý định đồng bộ từ điện thoại khi xác nhận QR login.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MobileSyncIntent {
    /// `Some(true)` = điện thoại tick đồng bộ ngay; `Some(false)` = điện thoại tắt đồng bộ;
    /// `None` = server không trả cờ plaintext trong payload (vd. mã hoá trong `zpw_kt`).
    pub enabled: Option<bool>,
    /// `tempKey` / `sync_key` tạm thời nếu payload xác nhận có gửi kèm.
    pub temp_key: Option<String>,
    /// Tên trường đã khớp (không chứa secret, dùng cho log chẩn đoán).
    pub source_key: Option<String>,
}

fn parse_sync_bool(v: &serde_json::Value) -> Option<bool> {
    match v {
        serde_json::Value::Bool(b) => Some(*b),
        serde_json::Value::Number(n) => n.as_i64().map(|x| x != 0),
        serde_json::Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" => Some(true),
            "0" | "false" | "no" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

fn scan_sync_value(
    v: &serde_json::Value,
    depth: u8,
    out: &mut MobileSyncIntent,
    dkey_fallback: &mut Option<String>,
) {
    if depth > 3 {
        return;
    }
    let Some(obj) = v.as_object() else {
        return;
    };
    const SYNC_KEYS: &[&str] = &[
        "needSyncMsg",
        "need_sync_msg",
        "is_sync",
        "isSync",
        "is_sync_msg",
        "isSyncMsg",
        "sync_msg",
        "syncMsg",
        "allow_sync",
        "allowSync",
        "auto_sync",
        "autoSync",
        "sync_history",
        "syncHistory",
        "sync_recent",
        "syncRecent",
        "need_sync",
        "needSync",
        "enable_sync",
        "enableSync",
        "sync_data",
        "syncData",
        "sync",
    ];
    if out.enabled.is_none() {
        for k in SYNC_KEYS {
            if let Some(val) = obj.get(*k) {
                if let Some(b) = parse_sync_bool(val) {
                    out.enabled = Some(b);
                    out.source_key = Some((*k).to_string());
                    break;
                }
            }
        }
    }
    if out.temp_key.is_none() {
        for k in ["tempKey", "temp_key", "sync_temp_key", "syncTempKey"] {
            if let Some(s) = obj.get(k).and_then(|x| x.as_str()).map(str::trim) {
                if !s.is_empty() {
                    out.temp_key = Some(s.to_string());
                    break;
                }
            }
        }
    }
    if dkey_fallback.is_none() {
        if let Some(s) = obj.get("dkey").and_then(|x| x.as_str()).map(str::trim) {
            if !s.is_empty() {
                *dkey_fallback = Some(s.to_string());
            }
        }
    }
    for (k, val) in obj {
        if val.is_object()
            && !matches!(k.as_str(), "zpw_service_map_v3" | "service_map" | "extra_ver")
        {
            scan_sync_value(val, depth + 1, out, dkey_fallback);
        }
    }
}

/// Phát hiện tuỳ chọn "Đồng bộ tin nhắn gần đây" từ payload xác nhận QR (`chk_wait_cfirm`)
/// và phản hồi `getLoginInfo` (không log hay rò rỉ khoá bí mật).
pub fn detect_mobile_sync_intent(
    confirm_data: &serde_json::Value,
    login_info: &serde_json::Value,
) -> MobileSyncIntent {
    let mut out = MobileSyncIntent::default();
    let mut dkey_fallback = None;
    scan_sync_value(confirm_data, 0, &mut out, &mut dkey_fallback);
    scan_sync_value(login_info, 0, &mut out, &mut dkey_fallback);
    if out.temp_key.is_none() {
        out.temp_key = dkey_fallback;
    }
    out
}

/// Tóm tắt an toàn các key non-secret của phản hồi poll QR (tuyệt đối không in `dkey`/`zpw_kt`/`token`).
fn safe_poll_summary(v: &serde_json::Value) -> String {
    let err = v.get("error_message").and_then(|x| x.as_str()).unwrap_or("");
    let keys: Vec<String> = v
        .get("data")
        .and_then(|d| d.as_object())
        .map(|o| {
            o.iter()
                .map(|(k, val)| {
                    let low = k.to_ascii_lowercase();
                    let sensitive = low.contains("key")
                        || low.contains("kt")
                        || low.contains("token")
                        || low.contains("secret")
                        || low.contains("cookie")
                        || low.contains("base64")
                        || low.contains("chk_wait");
                    if sensitive {
                        format!("{k}:<redacted>")
                    } else if val.is_boolean() || val.is_number() {
                        format!("{k}={val}")
                    } else if let Some(s) = val.as_str() {
                        format!("{k}:str({}B)", s.len())
                    } else {
                        k.clone()
                    }
                })
                .collect()
        })
        .unwrap_or_default();
    format!("err={err:?} keys=[{}]", keys.join(","))
}

/// GET a poll URL; empty/non-JSON bodies mean "keep waiting", 5xx is a real error.
async fn fetch_json_tolerant(
    client: &reqwest::Client,
    url: &str,
) -> Result<Option<serde_json::Value>> {
    // Long-poll + cookie bắc cầu: cookie do reqqr cấp trên wpa.chat.zalo.me
    // phải gửi tường minh sang qr.id.zalo.me, nếu không server coi QR vô hiệu.
    let cookies = crate::webqr::cookie_header();
    let mut req = client
        .get(url)
        .timeout(std::time::Duration::from_secs(60));
    if !cookies.is_empty() {
        req = req.header("cookie", cookies);
    }
    let http = req
        .send()
        .await
        .map_err(|e| {
            let e = e.without_url();
            eprintln!("[qr] send err: {e}");
            ZaloApiError::Http(e)
        })?;
    crate::webqr::absorb_cookies(http.headers());
    let status = http.status();
    let raw = http.text().await.unwrap_or_default();
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        eprintln!("[qr] poll {status} 0B");
        return Ok(None);
    }
    match serde_json::from_str::<serde_json::Value>(trimmed) {
        Ok(v) => {
            eprintln!("[qr] poll {status} {}B {}", trimmed.len(), safe_poll_summary(&v));
            Ok(Some(v))
        }
        Err(_) => {
            eprintln!("[qr] poll {status} non-json {}B", trimmed.len());
            let low = trimmed.to_lowercase();
            if low.contains("expir") || low.contains("timeout") {
                return Ok(Some(serde_json::json!({"error_message": "expired"})));
            }
            if status.as_u16() >= 500 {
                return Err(ZaloApiError::Message(format!(
                    "qr poll {status}: non-json {}B",
                    trimmed.len()
                )));
            }
            Ok(None)
        }
    }
}

#[allow(dead_code)]
fn urlencoding(s: &str) -> String {
    let mut o = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
            o.push(b as char);
        } else {
            o.push_str(&format!("%{b:02X}"));
        }
    }
    o
}

#[derive(Debug, Clone)]
pub struct LoggedSession {
    pub uid: String,
    pub secret_key: String,
    pub imei: String,
    pub zpw_ws: Vec<String>,
    pub service_map: serde_json::Value,
    pub raw_login_info: serde_json::Value,
}

/// Step 3: after QR confirmed — getServerInfo (unsigned then signed) + getLoginInfo.
/// Luôn dùng `qr_http_client()` (`.cookie_store(false)`) để đảm bảo chỉ gửi ĐÚNG 1 header `Cookie:`
/// sạch từ `webqr::cookie_header()` (0% trùng lặp header Cookie gây lỗi `102`), kèm retry ngắn.
///
/// Bước init phiên QR giống client PC chính thức: `getServerInfo` unsigned rồi signed
/// **TRƯỚC khi `reqqr`** — thiết lập cookie trên `wpa.chat.zalo.me`. Thiếu bước này,
/// phiên QR được tạo khi jar rỗng có thể bị server coi là bất thường và xoay QR
/// liên tục (`error_code -20`) — nghi vấn gốc rễ của #79.
pub async fn qr_server_info(client: &reqwest::Client, ctx: &mut Context) -> Result<()> {
    eprintln!(
        "[login] getServerInfo unsigned (cookies={:?})",
        crate::webqr::cookie_names()
    );
    let mut p = BTreeMap::new();
    p.insert("imei".into(), ctx.imei.clone().unwrap_or_default());
    p.insert("type".into(), ctx.api_type.to_string());
    p.insert("client_version".into(), ctx.api_version.to_string());
    p.insert("computer_name".into(), hostname());
    let mut req1 = client.get(&make_url(ctx, GET_SERVER_INFO_URL, &p, false)?);
    let ck1 = crate::webqr::cookie_header();
    if !ck1.is_empty() {
        req1 = req1.header("cookie", ck1);
    }
    let http1 = req1.send().await?;
    crate::webqr::absorb_cookies(http1.headers());
    let _srv1: serde_json::Value = http1
        .json()
        .await
        .map_err(|e| ZaloApiError::Message(format!("getServerInfo(1): {e}")))?;
    eprintln!("[login] getServerInfo signed");
    let sign = crate::login::server_signkey_for(ctx, &hostname());
    let mut p2 = p.clone();
    p2.insert("signkey".into(), sign);
    let mut req2 = client.get(&make_url(ctx, GET_SERVER_INFO_URL, &p2, false)?);
    let ck2 = crate::webqr::cookie_header();
    if !ck2.is_empty() {
        req2 = req2.header("cookie", ck2);
    }
    let http2 = req2.send().await?;
    crate::webqr::absorb_cookies(http2.headers());
    let _srv2: serde_json::Value = http2
        .json()
        .await
        .map_err(|e| ZaloApiError::Message(format!("getServerInfo(2): {e}")))?;
    Ok(())
}

/// khi `wpa.chat.zalo.me` trễ đồng bộ phiên `zpw_sek` vài trăm ms ngay sau khi điện thoại xác nhận.
pub async fn complete_login(_client: &reqwest::Client, ctx: &mut Context) -> Result<LoggedSession> {
    let client = qr_http_client()?;
    qr_server_info(&client, ctx).await?;

    let imei = ctx.imei.clone().unwrap_or_default();
    let mut last_inner: Option<serde_json::Value> = None;
    let mut ok_inner: Option<serde_json::Value> = None;
    for attempt in 0..3u32 {
        if attempt > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(450 * attempt as u64)).await;
        }
        eprintln!(
            "[login] 3c getLoginInfo attempt={} cookies={:?}",
            attempt + 1,
            crate::webqr::cookie_names()
        );
        // 3c. getLoginInfo with a fresh per-request key (same encryptParam shape as reqqr).
        let payload = pc_login_payload(ctx, millis() / 1000);
        ctx.first_launch_ms = Some(millis());
        let enc = encrypt_params(ctx, &payload, "getlogininfo", true)?;
        let encrypt_key = enc
            .enk
            .clone()
            .ok_or_else(|| ZaloApiError::MissingParam("enk".into()))?;
        let url = make_url(ctx, GET_LOGIN_INFO_URL, &enc.params, false)?;
        let mut req3 = client.get(&url);
        let ck3 = crate::webqr::cookie_header();
        if !ck3.is_empty() {
            req3 = req3.header("cookie", ck3);
        }
        let http3 = req3.send().await?;
        crate::webqr::absorb_cookies(http3.headers());
        let resp: serde_json::Value = http3
            .json()
            .await
            .map_err(|e| ZaloApiError::Message(format!("getLoginInfo http: {e}")))?;
        if resp.get("error_code").and_then(|c| c.as_i64()) != Some(0) {
            return Err(ZaloApiError::Message(format!("getLoginInfo rejected: {resp}")));
        }
        let data_b64 = resp.get("data").and_then(|d| d.as_str()).ok_or_else(|| {
            ZaloApiError::Message("getLoginInfo: missing data".into())
        })?;
        let inner: serde_json::Value =
            serde_json::from_slice(&aes_cbc_decrypt_request_key(&encrypt_key, data_b64)?)?;
        let inner_code = inner.get("error_code").and_then(|c| c.as_i64());
        if inner_code == Some(0) {
            ok_inner = Some(inner);
            break;
        }
        last_inner = Some(inner);
        if inner_code != Some(102) {
            break;
        }
    }
    let inner = match ok_inner {
        Some(v) => v,
        None => {
            let err_v = last_inner.unwrap_or(serde_json::Value::Null);
            return Err(ZaloApiError::Message(format!("getLoginInfo inner: {err_v}")));
        }
    };
    eprintln!("[login] getLoginInfo ok, inner keys={}", inner["data"].as_object().map(|o| o.len()).unwrap_or(0));
    let info = inner["data"].clone();
    let uid = json_uid_string(info.get("uid")).unwrap_or_default();
    let secret_key = info.get("zpw_enk").and_then(|s| s.as_str()).unwrap_or("").to_string();
    if uid.is_empty() || secret_key.is_empty() {
        return Err(ZaloApiError::Message("getLoginInfo: missing uid/zpw_enk".into()));
    }
    ctx.uid = Some(uid.clone());
    ctx.secret_key = Some(secret_key.clone());
    let zpw_ws = info
        .get("zpw_ws")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|s| s.as_str().map(|x| x.to_string())).collect())
        .unwrap_or_default();
    Ok(LoggedSession {
        uid,
        secret_key,
        imei,
        zpw_ws,
        service_map: info.get("zpw_service_map_v3").cloned().unwrap_or(serde_json::Value::Null),
        raw_login_info: info,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn detect_mobile_sync_reads_confirm_and_login_flags() {
        let intent = detect_mobile_sync_intent(
            &json!({"is_pcweb": 1, "is_sync": 1, "tempKey": "tk-abc"}),
            &json!({}),
        );
        assert_eq!(intent.enabled, Some(true));
        assert_eq!(intent.temp_key.as_deref(), Some("tk-abc"));
        assert_eq!(intent.source_key.as_deref(), Some("is_sync"));

        let disabled = detect_mobile_sync_intent(&json!({"isSyncMsg": false}), &json!({}));
        assert_eq!(disabled.enabled, Some(false));

        let from_login = detect_mobile_sync_intent(
            &json!({"is_pcweb": 1}),
            &json!({"ext_info": {"allow_sync": "1"}}),
        );
        assert_eq!(from_login.enabled, Some(true));
        assert_eq!(from_login.source_key.as_deref(), Some("allow_sync"));

        let unknown = detect_mobile_sync_intent(&json!({"is_pcweb": 1}), &json!({}));
        assert_eq!(unknown.enabled, None);
    }

    #[test]
    fn detect_mobile_sync_reads_need_sync_msg_and_dkey_fallback() {
        // Shape khớp payload live `chk_wait_cfirm` của Zalo.
        let intent = detect_mobile_sync_intent(
            &json!({
                "is_pcweb": 1,
                "uid": "123456",
                "dkey": "dkey-live-token",
                "needSyncMsg": true,
            }),
            &json!({}),
        );
        assert_eq!(intent.enabled, Some(true));
        assert_eq!(intent.source_key.as_deref(), Some("needSyncMsg"));
        assert_eq!(intent.temp_key.as_deref(), Some("dkey-live-token"));

        let disabled = detect_mobile_sync_intent(
            &json!({
                "is_pcweb": 1,
                "dkey": "dkey-live-token",
                "needSyncMsg": false,
            }),
            &json!({}),
        );
        assert_eq!(disabled.enabled, Some(false));
        assert_eq!(disabled.source_key.as_deref(), Some("needSyncMsg"));

        // `tempKey` tường minh luôn ưu tiên hơn `dkey`.
        let prefer_temp = detect_mobile_sync_intent(
            &json!({"need_sync_msg": 1, "dkey": "dkey-fallback"}),
            &json!({"tempKey": "explicit-tk"}),
        );
        assert_eq!(prefer_temp.enabled, Some(true));
        assert_eq!(prefer_temp.source_key.as_deref(), Some("need_sync_msg"));
        assert_eq!(prefer_temp.temp_key.as_deref(), Some("explicit-tk"));

        // `dkey` rỗng / chỉ có khoảng trắng không được nhận.
        let blank_dkey = detect_mobile_sync_intent(
            &json!({"needSyncMsg": true, "dkey": "   "}),
            &json!({}),
        );
        assert_eq!(blank_dkey.temp_key, None);
    }

    #[test]
    fn safe_poll_summary_redacts_keys_and_tokens() {
        let s = safe_poll_summary(&json!({
            "error_message": "",
            "data": {"is_pcweb": 1, "dkey": "SECRET_DKEY", "zpw_kt": "SECRET_KT", "is_sync": 1}
        }));
        assert!(!s.contains("SECRET_DKEY"));
        assert!(!s.contains("SECRET_KT"));
        assert!(s.contains("dkey:<redacted>"));
        assert!(s.contains("zpw_kt:<redacted>"));
        assert!(s.contains("is_sync=1"));
    }

    #[test]
    fn qr_uid_and_expired_helpers_cover_numeric_uid_and_vi_messages() {
        assert_eq!(json_uid_string(Some(&json!("123456"))), Some("123456".into()));
        assert_eq!(json_uid_string(Some(&json!(987654321u64))), Some("987654321".into()));
        assert_eq!(json_uid_string(Some(&json!("0"))), None);
        assert_eq!(json_uid_string(Some(&json!(0))), None);

        assert!(matches!(
            expired_or(&json!({"error_code": -1, "error_message": "Mã QR đã hết hạn"})),
            QrStatus::Expired
        ));
        assert!(matches!(
            expired_or(&json!({"error_code": -2, "error_message": "Người dùng đã từ chối"})),
            QrStatus::Expired
        ));
        assert!(matches!(
            expired_or(&json!({"error_code": 8, "error_message": "waiting"})),
            QrStatus::Waiting
        ));
    }

    #[test]
    fn ios_scan_payload_with_uid_still_waits_for_confirm_cookie() {
        // Trên iOS, `chk_wait_scan` có thể trả kèm `uid` cùng `avatar`/`display_name`
        // ngay lúc mới quét (trước khi bấm xác nhận & trước khi có cookie `zpw_sek`).
        let ios_scan = json!({
            "error_code": 0,
            "data": {
                "uid": "123456789",
                "avatar": "https://s120-ava-talk.zadn.vn/a.jpg",
                "display_name": "Nguyen Van A"
            }
        });
        assert!(matches!(
            classify_scan_response(&ios_scan, false),
            QrStatus::Scanned { .. }
        ));
        // Khi vừa quét vừa bấm Xác nhận nhanh và server đã cấp `zpw_sek` + `uid`, xác nhận ngay.
        assert!(matches!(
            classify_scan_response(&ios_scan, true),
            QrStatus::Confirmed(_)
        ));

        // Ngay cả khi không có avatar/name nhưng chưa có cookie `zpw_sek`, vẫn bắt buộc đi qua `poll_confirm`.
        let uid_without_cookie = json!({"error_code": 0, "data": {"uid": "123456789"}});
        assert!(matches!(
            classify_scan_response(&uid_without_cookie, false),
            QrStatus::Scanned { .. }
        ));
        // Chỉ chấp nhận early confirm khi đã thực sự có cookie `zpw_sek`.
        assert!(matches!(
            classify_scan_response(&uid_without_cookie, true),
            QrStatus::Confirmed(_)
        ));

        // `poll_confirm` phải đợi cookie `zpw_sek` nếu `uid` về trước cookie, và chấp nhận `error_code==0` + `zpw_sek`.
        assert!(matches!(
            classify_confirm_response(&uid_without_cookie, false),
            QrStatus::Waiting
        ));
        assert!(matches!(
            classify_confirm_response(&uid_without_cookie, true),
            QrStatus::Confirmed(_)
        ));
        let cookie_without_uid = json!({"error_code": 0, "data": {"dkey": "tok"}});
        assert!(matches!(
            classify_confirm_response(&cookie_without_uid, true),
            QrStatus::Confirmed(_)
        ));
    }

    #[test]
    fn sanitize_hostname_strips_non_ascii_and_spaces() {
        assert_eq!(sanitize_hostname("Máy Tính Của Tuấn"), "MyTnhCaTun");
        assert_eq!(sanitize_hostname("   "), "Zalux");
        assert_eq!(sanitize_hostname("work-pc_01.local"), "work-pc_01.local");
    }

    #[test]
    fn rotation_with_uid_and_no_image_precedes_scan_and_confirm() {
        let mut response = json!({
            "error_code": -20, "error_message": "Vui lòng thử lại QR mới.",
            "data": {
                "uid": "1234", "regen_qr": 0, "token_id": "old", "ntk": "new",
                "chk_wait_scan": "scan2", "chk_wait_cfirm": "confirm2", "qr_retry": 1
            }
        });
        for cookie in [false, true] {
            for classify in [classify_scan_response, classify_confirm_response] {
                assert!(matches!(
                    classify(&response, cookie),
                    QrStatus::NewQr { token, scan_url, confirm_url, retry_secs: 1, .. }
                        if token == "new" && scan_url == "scan2" && confirm_url == "confirm2"
                ));
            }
        }
        response["error_code"] = json!(0);
        assert!(matches!(classify_scan_response(&response, false), QrStatus::NewQr { .. }));
        response["data"]["chk_wait_cfirm"] = json!("");
        assert!(matches!(classify_scan_response(&response, false), QrStatus::Expired));
    }

    /// Bug #79: server xoay QR với `error_code -20` kèm QR + URL poll mới
    /// ("Vui lòng thử lại QR mới.") — phải phân loại là `NewQr` để caller
    /// xử lý (tạo phiên mới trong suốt), không coi là Expired/Waiting.
    #[test]
    fn classify_scan_response_minus_20_with_fresh_qr_is_new_qr() {
        let resp = json!({
            "error_code": -20,
            "error_message": "Vui lòng thử lại QR mới.",
            "data": {
                "base64_qr": "IMGDATA",
                "chk_wait_scan": "https://qr.id.zalo.me/scan2",
                "chk_wait_cfirm": "https://qr.id.zalo.me/confirm2",
                "qr_timeout": 180,
                "qr_retry": 1
            }
        });
        match classify_scan_response(&resp, false) {
            QrStatus::NewQr { scan_url, confirm_url, .. } => {
                assert_eq!(scan_url, "https://qr.id.zalo.me/scan2");
                assert_eq!(confirm_url, "https://qr.id.zalo.me/confirm2");
            }
            other => panic!("expected NewQr, got {other:?}"),
        }
    }

    /// Bug #79: `18010 Expired QR Code` (phiên đã chết — thường gặp ngay sau xoay)
    /// phải là `Expired` chứ không phải `Waiting` (giữ người dùng đợi vô vọng).
    #[test]
    fn classify_scan_and_confirm_18010_are_expired() {
        let resp = json!({"error_code": 18010, "error_message": "Expired QR Code", "data": null});
        assert!(matches!(classify_scan_response(&resp, false), QrStatus::Expired));
        assert!(matches!(classify_confirm_response(&resp, false), QrStatus::Expired));
    }

    /// `-20` nhưng KHÔNG kèm QR mới (bất thường) -> không được nhận diện nhầm
    /// thành NewQr với URL rỗng; phải rơi về Waiting/Expired an toàn.
    #[test]
    fn classify_scan_response_minus_20_without_qr_is_not_new_qr() {
        let resp = json!({
            "error_code": -20,
            "error_message": "Vui lòng thử lại QR mới.",
            "data": null
        });
        assert!(!matches!(classify_scan_response(&resp, false), QrStatus::NewQr { .. }));
    }
}
