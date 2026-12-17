//! Đồng bộ tin nhắn từ điện thoại (Zalo "transfer-sync-v2").
//!
//! Trình tự giao thức đồng bộ:
//! 1. Client gửi WS `cmd 0x024e sub 0` `{syncId, ek, ik, req:{type,...}}`.
//! 2. Server báo `transfer_status` (3/4/5) và `upload_batch` qua WS control.
//! 3. Mỗi `upload_batch` có `msgUrl` tải blob: chuỗi `[u32 LE len][payload]`.
//! 4. `batchType=2` (metadata): giải mã bằng cặp `ik`/`ek` → `SessionProto`
//!    (session_id, session_key, aad) để giải mã các batch tin nhắn.
//!    `batchType=1` (message): giải mã bằng session_record rồi zstd → protobuf.
//!
//! Toàn bộ quá trình tải và giải nén đều giới hạn dung lượng an toàn chống tràn bộ nhớ.

pub mod proto;
pub mod zproto;

use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine as _;
use serde_json::{json, Value};

use crate::error::{Result, ZaloApiError};

pub const CMD_SYNC_REQUEST: u16 = 0x024e;
pub const CMD_SYNC_RELEASE: u16 = 0x024f;
pub const CMD_SYNC_WAKEUP: u16 = 0x0250;
pub const BATCH_MESSAGE: i64 = 1;
pub const BATCH_METADATA: i64 = 2;

pub const RELEASE_USER_CANCEL: u8 = 0;
pub const RELEASE_SUCCESS: u8 = 1;
pub const RELEASE_ERROR: u8 = 2;
pub const RELEASE_OUTDATED: u8 = 3;

/// Tách blob tải về thành các chunk `[u32 LE len][payload]`.
pub fn split_chunks(mut buf: &[u8]) -> Vec<&[u8]> {
    let mut out = Vec::new();
    while buf.len() >= 4 {
        let n = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
        if n == 0 || 4 + n > buf.len() {
            break;
        }
        out.push(&buf[4..4 + n]);
        buf = &buf[4 + n..];
    }
    out
}

/// Trần cứng dung lượng tải 1 gói blob đồng bộ từ CDN (`64 MiB`).
pub const MAX_SYNC_DOWNLOAD_BYTES: usize = 64 * 1024 * 1024;
/// Trần cứng dung lượng sau giải nén zstd của 1 chunk đồng bộ (`64 MiB`).
pub const MAX_SYNC_DECOMPRESSED_BYTES: usize = 64 * 1024 * 1024;

/// Giải nén zstd (payload sau khi giải mã), có trần bảo vệ chống zstd-bomb OOM.
pub fn decompress(data: &[u8]) -> Result<Vec<u8>> {
    use std::io::Read as _;
    let dec = zstd::stream::Decoder::new(std::io::Cursor::new(data))
        .map_err(|e| ZaloApiError::Crypto(format!("sync zstd init: {e}")))?;
    let mut out = Vec::new();
    let n = dec
        .take((MAX_SYNC_DECOMPRESSED_BYTES as u64) + 1)
        .read_to_end(&mut out)
        .map_err(|e| ZaloApiError::Crypto(format!("sync zstd: {e}")))?;
    if n > MAX_SYNC_DECOMPRESSED_BYTES {
        return Err(ZaloApiError::Crypto(format!(
            "sync zstd vượt quá giới hạn {} MiB",
            MAX_SYNC_DECOMPRESSED_BYTES / (1024 * 1024)
        )));
    }
    Ok(out)
}

/// Sinh chuỗi định danh phiên đồng bộ (`syncId`) ngẫu nhiên dài 32 ký tự chữ-số.
pub fn random_sync_id() -> String {
    use rand::Rng;
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
    let mut rng = rand::thread_rng();
    (0..32)
        .map(|_| ALPHABET[rng.gen_range(0..ALPHABET.len())] as char)
        .collect()
}

pub fn b64(bytes: &[u8]) -> String {
    B64.encode(bytes)
}

#[derive(Debug, Clone)]
pub struct SyncQuery {
    pub partition: String,
    pub from: i64,
    pub to: i64,
    pub limit: i64,
}

impl SyncQuery {
    pub fn all(partition: &str, to: i64) -> Self {
        Self { partition: partition.to_string(), from: 0, to, limit: 2_147_483_647 }
    }
}

/// Body `cmd 0x024e` để yêu cầu một phiên đồng bộ (`syncType = 0`, không có `tempKey`).
#[allow(clippy::too_many_arguments)]
pub fn request_body(
    sync_id: &str,
    ek: &[u8],
    ik: &[u8],
    device_name: &str,
    req_type: &str,
    priority: i32,
    queries: &[SyncQuery],
    ussidx: i64,
    req_id: &str,
) -> Value {
    request_body_full(
        sync_id,
        ek,
        ik,
        device_name,
        req_type,
        priority,
        queries,
        ussidx,
        req_id,
        0,
        "",
    )
}

/// Body `cmd 0x024e` có hỗ trợ `tempKey` từ phiên xác nhận QR (`syncType = 0`).
#[allow(clippy::too_many_arguments)]
pub fn request_body_with_temp_key(
    sync_id: &str,
    ek: &[u8],
    ik: &[u8],
    device_name: &str,
    req_type: &str,
    priority: i32,
    queries: &[SyncQuery],
    ussidx: i64,
    req_id: &str,
    temp_key: &str,
) -> Value {
    request_body_full(
        sync_id,
        ek,
        ik,
        device_name,
        req_type,
        priority,
        queries,
        ussidx,
        req_id,
        0,
        temp_key,
    )
}

/// Body `cmd 0x024e` đầy đủ, hỗ trợ cấu hình `syncType` (0 = thủ công / xác nhận,
/// 1 = đồng bộ tự động ngay sau QR login) và `tempKey`.
#[allow(clippy::too_many_arguments)]
pub fn request_body_full(
    sync_id: &str,
    ek: &[u8],
    ik: &[u8],
    device_name: &str,
    req_type: &str,
    priority: i32,
    queries: &[SyncQuery],
    ussidx: i64,
    req_id: &str,
    sync_type: i32,
    temp_key: &str,
) -> Value {
    let qs: Vec<Value> = queries
        .iter()
        .map(|q| {
            json!({
                "partition": q.partition,
                "from": q.from,
                "to": q.to,
                "limit": q.limit,
            })
        })
        .collect();
    json!({
        "data": {
            "syncId": sync_id,
            "syncType": sync_type,
            "ek": b64(ek),
            "ik": b64(ik),
            "toDevice": 0,
            "tempKey": temp_key,
            "deviceName": device_name,
            "req": {
                "type": req_type,
                "priority": priority,
                "queries": qs,
                "batchSize": 2000,
            },
            "ver": 1,
            "ussidx": ussidx,
        },
        "reqId": req_id,
    })
}

/// Body `cmd 0x024f` để kết thúc phiên đồng bộ kèm mã lý do (`ReleaseReason`:
/// (`0 = UserCancel`, `1 = SyncSuccess`, `2 = Error`, `3 = OutDated`).
pub fn release_body_with_reason(sync_id: &str, reason: u8, req_id: &str) -> Value {
    json!({
        "data": { "syncId": sync_id, "toDevice": 0, "reason": reason },
        "reqId": req_id,
    })
}

/// Body `cmd 0x024f` mặc định `reason = 1` (`SyncSuccess`).
pub fn release_body(sync_id: &str, req_id: &str) -> Value {
    release_body_with_reason(sync_id, RELEASE_SUCCESS, req_id)
}

/// Body `cmd 0x0250` (`REQUEST_MOBILE_WAKE_UP`) đánh thức app Zalo trên điện thoại khi ở trạng thái Idle.
pub fn wakeup_body(sync_id: &str, req_id: &str) -> Value {
    json!({
        "data": { "syncId": sync_id, "toDevice": 0 },
        "reqId": req_id,
    })
}

/// Một `upload_batch` server trả về.
#[derive(Debug, Clone)]
pub struct UploadBatch {
    pub sync_id: String,
    pub msg_url: String,
    pub batch_type: i64,
    pub idx: i64,
    pub is_last: bool,
    pub scopes: Vec<BatchScope>,
    pub err: i64,
}

#[derive(Debug, Clone)]
pub struct BatchScope {
    pub partition: String,
    pub from: i64,
    pub to: i64,
}

/// Đọc control `act_type:"transfer_sync2"` → (act, data JSON).
pub fn parse_transfer_control(control: &Value) -> Option<(String, Value)> {
    let content = control.get("content")?;
    if content.get("act_type").and_then(|v| v.as_str()) != Some("transfer_sync2") {
        return None;
    }
    let act = content.get("act").and_then(|v| v.as_str())?.to_string();
    let data = content.get("data")?;
    let data = if let Some(s) = data.as_str() {
        serde_json::from_str(s).ok()?
    } else {
        data.clone()
    };
    Some((act, data))
}

pub fn parse_upload_batch(data: &Value) -> UploadBatch {
    let s = |k: &str| data.get(k).and_then(|v| v.as_str()).unwrap_or("").to_string();
    let i = |k: &str| data.get(k).and_then(|v| v.as_i64()).unwrap_or(0);
    let scopes = data
        .get("scopes")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .map(|s| BatchScope {
                    partition: s.get("partition").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                    from: s.get("from").and_then(|v| v.as_i64()).unwrap_or(0),
                    to: s.get("to").and_then(|v| v.as_i64()).unwrap_or(0),
                })
                .collect()
        })
        .unwrap_or_default();
    UploadBatch {
        sync_id: s("syncId"),
        msg_url: s("msgUrl"),
        batch_type: i("batchType"),
        idx: i("idx"),
        is_last: i("isLast") != 0,
        scopes,
        err: i("err"),
    }
}

fn is_retryable_http_status(status: reqwest::StatusCode) -> bool {
    status.is_server_error() || status.as_u16() == 408 || status.as_u16() == 429
}

/// Tải blob đồng bộ. URL đã có `key/exp/sig` nên không cần cookie.
/// Dùng chung 1 `reqwest::Client` keep-alive để tái sử dụng kết nối TLS giữa các batch,
/// tự thử lại tối đa 2 lần khi gặp lỗi mạng thoáng qua / 5xx / 429.
pub async fn download(url: &str) -> Result<Vec<u8>> {
    static CLIENT: std::sync::OnceLock<std::result::Result<reqwest::Client, String>> =
        std::sync::OnceLock::new();
    let client = CLIENT
        .get_or_init(|| {
            crate::proxy::client_builder()
                .connect_timeout(std::time::Duration::from_secs(15))
                .timeout(std::time::Duration::from_secs(120))
                .pool_max_idle_per_host(8)
                .build()
                .map_err(|e| e.to_string())
        })
        .as_ref()
        .map_err(|e| ZaloApiError::Message(format!("sync http client: {e}")))?;

    const MAX_ATTEMPTS: usize = 3;
    let mut last_err: Option<ZaloApiError> = None;
    for attempt in 0..MAX_ATTEMPTS {
        if attempt > 0 {
            let backoff_ms = if attempt == 1 { 400 } else { 1200 };
            tokio::time::sleep(std::time::Duration::from_millis(backoff_ms)).await;
        }
        let mut res = match client.get(url).send().await {
            Ok(r) => r,
            Err(e) => {
                last_err = Some(e.into());
                continue;
            }
        };
        let status = res.status();
        if !status.is_success() {
            let err = ZaloApiError::Message(format!("sync download HTTP {status}"));
            if is_retryable_http_status(status) && attempt + 1 < MAX_ATTEMPTS {
                last_err = Some(err);
                continue;
            }
            return Err(err);
        }
        if let Some(len) = res.content_length() {
            if len > MAX_SYNC_DOWNLOAD_BYTES as u64 {
                return Err(ZaloApiError::Message(format!(
                    "sync download vượt quá giới hạn {} bytes (content-length={len})",
                    MAX_SYNC_DOWNLOAD_BYTES
                )));
            }
        }
        let init_cap = res
            .content_length()
            .map(|l| (l as usize).min(MAX_SYNC_DOWNLOAD_BYTES))
            .unwrap_or(0);
        let mut buf = Vec::with_capacity(init_cap);
        let mut chunk_err: Option<ZaloApiError> = None;
        loop {
            match res.chunk().await {
                Ok(Some(chunk)) => {
                    if buf.len().saturating_add(chunk.len()) > MAX_SYNC_DOWNLOAD_BYTES {
                        return Err(ZaloApiError::Message(format!(
                            "sync download vượt quá giới hạn {} bytes",
                            MAX_SYNC_DOWNLOAD_BYTES
                        )));
                    }
                    buf.extend_from_slice(&chunk);
                }
                Ok(None) => break,
                Err(e) => {
                    chunk_err = Some(e.into());
                    break;
                }
            }
        }
        if let Some(err) = chunk_err {
            last_err = Some(err);
            continue;
        }
        return Ok(buf);
    }
    Err(last_err.unwrap_or_else(|| ZaloApiError::Message("sync download failed".into())))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_body_variants_set_sync_type_and_temp_key() {
        let q = [SyncQuery::all("oneone/ABC", 12345)];
        let full = request_body_full("sid1", b"ek", b"ik", "host", "message", 1, &q, 3, "r1", 1, "tk1");
        assert_eq!(full["data"]["syncType"], 1);
        assert_eq!(full["data"]["tempKey"], "tk1");
        assert_eq!(full["data"]["req"]["priority"], 1);

        let with_tk = request_body_with_temp_key("sid2", b"ek", b"ik", "host", "conversation", 0, &q, 0, "r2", "tk2");
        assert_eq!(with_tk["data"]["syncType"], 0);
        assert_eq!(with_tk["data"]["tempKey"], "tk2");

        let plain = request_body("sid3", b"ek", b"ik", "host", "conversation", 0, &q, 0, "r3");
        assert_eq!(plain["data"]["syncType"], 0);
        assert_eq!(plain["data"]["tempKey"], "");
    }

    #[test]
    fn retryable_http_status_covers_transient_only() {
        assert!(is_retryable_http_status(reqwest::StatusCode::BAD_GATEWAY));
        assert!(is_retryable_http_status(reqwest::StatusCode::SERVICE_UNAVAILABLE));
        assert!(is_retryable_http_status(reqwest::StatusCode::TOO_MANY_REQUESTS));
        assert!(is_retryable_http_status(reqwest::StatusCode::REQUEST_TIMEOUT));
        assert!(!is_retryable_http_status(reqwest::StatusCode::NOT_FOUND));
        assert!(!is_retryable_http_status(reqwest::StatusCode::FORBIDDEN));
    }

    #[tokio::test]
    async fn download_enforces_64_mib_limit_upfront_and_streaming() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        // 1) Content-Length > 64 MiB bị từ chối ngay từ header mà không cần tải body.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut req_buf = [0u8; 512];
                let _ = sock.read(&mut req_buf).await;
                let hdr = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\nhi",
                    MAX_SYNC_DOWNLOAD_BYTES + 1024
                );
                let _ = sock.write_all(hdr.as_bytes()).await;
            }
        });
        let err = download(&format!("http://{addr}/big")).await.unwrap_err();
        assert!(err.to_string().contains("vượt quá giới hạn"));
        let _ = srv.await;

        // 2) Payload hợp lệ dưới ngưỡng tải trọn vẹn bình thường.
        let listener2 = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr2 = listener2.local_addr().unwrap();
        let srv2 = tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener2.accept().await {
                let mut req_buf = [0u8; 512];
                let _ = sock.read(&mut req_buf).await;
                let body = b"sync-ok-payload";
                let hdr = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = sock.write_all(hdr.as_bytes()).await;
                let _ = sock.write_all(body).await;
            }
        });
        let ok_bytes = download(&format!("http://{addr2}/small")).await.unwrap();
        assert_eq!(ok_bytes, b"sync-ok-payload");
        let _ = srv2.await;
    }
}
