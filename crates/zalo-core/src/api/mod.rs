//! HTTP API — URLs + signed params + PC message envelope (verified live 2026-10-28).
//! PC: `zpw_ver=690`, `zpw_type=23`, host `tt-*-wpa.chat.zalo.me`.
//! Chat send: `POST .../api/message/sms` body `params=<base64 AES-128-CBC(secretKey)>`
//! với JSON `{message, clientId, imei, ttl, toid}`; đáp `{"msgId":...}` mã hóa cùng key.

use crate::context::Context;
use crate::crypto::{decode_aes_secret, encode_aes_secret};
use crate::error::{Result, ZaloApiError};
use crate::utils::make_url;
use std::collections::BTreeMap;

pub fn history_url(ctx: &Context, thread_id: &str, extra: &BTreeMap<String, String>) -> Result<String> {
    let mut p = extra.clone();
    p.insert("thread_id".into(), thread_id.into());
    // base path lấy từ zpw_service_map_v3.chat sau login; tạm dùng chat.zalo.me placeholder
    make_url(ctx, "https://wpa.chat.zalo.me/api/chat/history", &p, true)
}

pub fn send_message_url(ctx: &Context, extra: &BTreeMap<String, String>) -> Result<String> {
    make_url(ctx, "https://wpa.chat.zalo.me/api/chat/send", extra, true)
}

/// URL gửi tin PC: `POST tt-chat4-wpa.../api/message/sms?zpw_ver&zpw_type&nretry=0`.
pub fn pc_send_url(ctx: &Context) -> Result<String> {
    let mut p = BTreeMap::new();
    p.insert("nretry".into(), "0".into());
    make_url(ctx, "https://tt-chat4-wpa.chat.zalo.me/api/message/sms", &p, true)
}

/// Dựng envelope `params` cho message/sms (AES-128-CBC bằng session secretKey base64).
pub fn pc_send_envelope(secret_b64: &str, to_uid: &str, message: &str, imei: &str, client_id: i64) -> Result<String> {
    let payload = serde_json::json!({
        "message": message,
        "clientId": client_id,
        "imei": imei,
        "ttl": 0,
        "toid": to_uid,
    });
    encode_aes_secret(secret_b64, serde_json::to_string(&payload)?.as_bytes())
}

/// Giải envelope đáp `{"error_code":0,"data":"<b64>"}` của message/sms → JSON inner.
pub fn pc_decode_response(secret_b64: &str, data_b64: &str) -> Result<serde_json::Value> {
    let pt = decode_aes_secret(secret_b64, data_b64)?;
    Ok(serde_json::from_str(&pt)?)
}

pub fn upload_url(ctx: &Context, extra: &BTreeMap<String, String>) -> Result<String> {
    make_url(ctx, "https://wpa.chat.zalo.me/api/file/upload", extra, true)
}

/// Lấy host đầu tiên từ service map cho một trong các key ứng viên.
pub fn resolve_host(service_map: &serde_json::Value, keys: &[&str]) -> Option<String> {
    for k in keys {
        if let Some(arr) = service_map.get(*k).and_then(|v| v.as_array()) {
            for h in arr.iter().filter_map(|s| s.as_str()) {
                if h.starts_with("http") {
                    return Some(h.trim_end_matches('/').to_string());
                }
            }
        }
    }
    None
}

fn shared_client() -> Result<&'static reqwest::Client> {
    static CLIENT: std::sync::OnceLock<std::result::Result<reqwest::Client, String>> =
        std::sync::OnceLock::new();
    let res = CLIENT.get_or_init(|| {
        crate::proxy::client_builder()
            .timeout(std::time::Duration::from_secs(20))
            .pool_max_idle_per_host(6)
            .pool_idle_timeout(std::time::Duration::from_secs(45))
            .http1_only()
            .user_agent(crate::context::PC_USER_AGENT)
            .build()
            .map_err(|e| e.to_string())
    });
    match res {
        Ok(c) => Ok(c),
        Err(e) => Err(ZaloApiError::Message(e.clone())),
    }
}

fn decode_json_bytes(label: &str, status: reqwest::StatusCode, raw: &[u8]) -> Result<serde_json::Value> {
    use std::io::Read;
    if raw.is_empty() {
        return Err(ZaloApiError::Message(format!(
            "{label}: HTTP {} empty body",
            status.as_u16()
        )));
    }
    let decoded: Vec<u8> = if raw.starts_with(&[0x1f, 0x8b]) {
        let mut out = Vec::new();
        flate2::read::GzDecoder::new(raw)
            .read_to_end(&mut out)
            .map_err(|e| ZaloApiError::Message(format!("{label} gzip: {e}")))?;
        out
    } else {
        raw.to_vec()
    };
    match serde_json::from_slice::<serde_json::Value>(&decoded) {
        Ok(v) => Ok(v),
        Err(e) => {
            let preview: String = String::from_utf8_lossy(&decoded)
                .chars()
                .take(140)
                .collect();
            Err(ZaloApiError::Message(format!(
                "{label} HTTP {} json ({e}): {preview}",
                status.as_u16()
            )))
        }
    }
}

async fn send_get_json_retry(
    url: url::Url,
    cookie: Option<&str>,
    label: &str,
) -> Result<serde_json::Value> {
    let client = shared_client()?;
    let backoffs = [0u64, 300, 750];
    let mut last_err = None;
    for (attempt, delay_ms) in backoffs.iter().enumerate() {
        if *delay_ms > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(*delay_ms)).await;
        }
        let mut req = client
            .get(url.clone())
            .header("origin", "https://chat.zalo.me")
            .header("referer", "https://chat.zalo.me/")
            .header("accept", "application/json, text/plain, */*");
        if let Some(c) = cookie.filter(|c| !c.is_empty()) {
            req = req.header("cookie", c);
        }
        match req.send().await {
            Ok(resp) => {
                let status = resp.status();
                let bytes = match resp.bytes().await {
                    Ok(b) => b,
                    Err(e) => {
                        last_err = Some(ZaloApiError::Message(format!("{label} bytes: {e}")));
                        continue;
                    }
                };
                let retryable_status = matches!(status.as_u16(), 429 | 502 | 503 | 504);
                if (retryable_status || bytes.is_empty()) && attempt + 1 < backoffs.len() {
                    last_err = Some(ZaloApiError::Message(format!(
                        "{label}: HTTP {} ({} bytes)",
                        status.as_u16(),
                        bytes.len()
                    )));
                    continue;
                }
                return decode_json_bytes(label, status, &bytes);
            }
            Err(e) => {
                last_err = Some(ZaloApiError::Message(format!("{label}: {e}")));
                if attempt + 1 >= backoffs.len() {
                    break;
                }
            }
        }
    }
    Err(last_err.unwrap_or_else(|| ZaloApiError::Message(format!("{label}: failed"))))
}

/// GET API PC đã mã hoá: `?zpw_ver&zpw_type&params=<AES(secret)>`, đáp decrypt cùng key.
pub async fn pc_get(
    ctx: &Context,
    secret_b64: &str,
    host: &str,
    path: &str,
    payload: &serde_json::Value,
) -> Result<serde_json::Value> {
    pc_get_with_cookies(ctx, secret_b64, host, path, payload, None).await
}

/// GET API PC với Cookie header tường minh (server yêu cầu zpw_sek cookie).
/// Kho sticker: `category/list/v2` → `dataUrl` (getAllCate, có thể gzip) → mảng bộ.
pub async fn fetch_sticker_catalog(
    ctx: &Context,
    secret_b64: &str,
    cookie: &str,
) -> Result<serde_json::Value> {
    use std::io::Read;
    let host = "https://tt-sticker-wpa.chat.zalo.me";
    let v = pc_get_raw(
        ctx,
        secret_b64,
        host,
        "/api/message/sticker/category/list/v2",
        "",
        Some(cookie),
    )
    .await?;
    let data = v
        .get("data")
        .and_then(|x| x.as_str())
        .ok_or_else(|| ZaloApiError::Message("sticker store: thiếu data".into()))?;
    let pt = crate::crypto::decrypt_resp(secret_b64, data)?;
    let url = pt
        .pointer("/data/dataUrl")
        .and_then(|x| x.as_str())
        .ok_or_else(|| ZaloApiError::Message("sticker store: thiếu dataUrl".into()))?
        .to_string();
    let raw = shared_client()?
        .get(&url)
        .send()
        .await
        .map_err(|e| ZaloApiError::Message(format!("catalog: {e}")))?
        .bytes()
        .await
        .map_err(|e| ZaloApiError::Message(format!("catalog bytes: {e}")))?;
    if raw.starts_with(&[0x1f, 0x8b]) {
        let mut s = String::new();
        flate2::read::GzDecoder::new(&raw[..])
            .read_to_string(&mut s)
            .map_err(|e| ZaloApiError::Message(format!("catalog gz: {e}")))?;
        Ok(serde_json::from_str(&s)?)
    } else {
        Ok(serde_json::from_slice(&raw)?)
    }
}

/// Như `pc_get_with_cookies` nhưng mã hoá **plaintext thô** (một số API gửi `""`).
pub async fn pc_get_raw(
    ctx: &Context,
    secret_b64: &str,
    host: &str,
    path: &str,
    plaintext: &str,
    cookie: Option<&str>,
) -> Result<serde_json::Value> {
    let body = encode_aes_secret(secret_b64, plaintext.as_bytes())?;
    let mut url = url::Url::parse(&format!("{}{}", host.trim_end_matches('/'), path))
        .map_err(|e| ZaloApiError::Message(format!("bad host: {e}")))?;
    {
        let mut pairs = url.query_pairs_mut();
        pairs.append_pair("zpw_ver", &ctx.api_version.to_string());
        pairs.append_pair("zpw_type", &ctx.api_type.to_string());
        pairs.append_pair("params", &body);
    }
    send_get_json_retry(url, cookie, &format!("pc api {path}")).await
}

pub async fn pc_get_with_cookies(
    ctx: &Context,
    secret_b64: &str,
    host: &str,
    path: &str,
    payload: &serde_json::Value,
    cookie: Option<&str>,
) -> Result<serde_json::Value> {
    let body = encode_aes_secret(secret_b64, serde_json::to_string(payload)?.as_bytes())?;
    let mut url = url::Url::parse(&format!("{}{}", host.trim_end_matches('/'), path))
        .map_err(|e| ZaloApiError::Message(format!("bad host: {e}")))?;
    {
        let mut pairs = url.query_pairs_mut();
        pairs.append_pair("zpw_ver", &ctx.api_version.to_string());
        pairs.append_pair("zpw_type", &ctx.api_type.to_string());
        pairs.append_pair("params", &body);
    }
    let v = send_get_json_retry(url, cookie, &format!("pc api {path}")).await?;
    Ok(pc_decode_envelope(secret_b64, &v)?)
}

/// GET API PC không đính `params=` (chỉ `zpw_ver` + `zpw_type`, vd. `/api/group/getlg/v4`).
pub async fn pc_get_plain(
    ctx: &Context,
    secret_b64: &str,
    host: &str,
    path: &str,
    cookie: Option<&str>,
) -> Result<serde_json::Value> {
    let mut url = url::Url::parse(&format!("{}{}", host.trim_end_matches('/'), path))
        .map_err(|e| ZaloApiError::Message(format!("bad host: {e}")))?;
    {
        let mut pairs = url.query_pairs_mut();
        pairs.append_pair("zpw_ver", &ctx.api_version.to_string());
        pairs.append_pair("zpw_type", &ctx.api_type.to_string());
    }
    let v = send_get_json_retry(url, cookie, &format!("pc api {path}")).await?;
    Ok(pc_decode_envelope(secret_b64, &v)?)
}

/// POST API PC đặt `params=<AES(secret)>` trên query string, body rỗng (vd. `sendGif`).
pub async fn pc_post_query(
    ctx: &Context,
    secret_b64: &str,
    host: &str,
    path: &str,
    payload: &serde_json::Value,
    cookie: Option<&str>,
) -> Result<serde_json::Value> {
    let body = encode_aes_secret(secret_b64, serde_json::to_string(payload)?.as_bytes())?;
    let mut url = url::Url::parse(&format!("{}{}", host.trim_end_matches('/'), path))
        .map_err(|e| ZaloApiError::Message(format!("bad host: {e}")))?;
    {
        let mut pairs = url.query_pairs_mut();
        pairs.append_pair("zpw_ver", &ctx.api_version.to_string());
        pairs.append_pair("zpw_type", &ctx.api_type.to_string());
        pairs.append_pair("params", &body);
    }
    let mut req = shared_client()?
        .post(url)
        .header("origin", "https://chat.zalo.me")
        .header("referer", "https://chat.zalo.me/")
        .header("accept", "application/json, text/plain, */*");
    if let Some(c) = cookie.filter(|c| !c.is_empty()) {
        req = req.header("cookie", c);
    }
    let resp = req
        .send()
        .await
        .map_err(|e| ZaloApiError::Message(format!("pc post {path}: {e}")))?;
    let status = resp.status();
    let bytes = resp
        .bytes()
        .await
        .map_err(|e| ZaloApiError::Message(format!("pc post {path} bytes: {e}")))?;
    let v = decode_json_bytes(&format!("pc post {path}"), status, &bytes)?;
    pc_decode_envelope(secret_b64, &v)
}

/// POST dạng form `params=<AES(secret)>` (message/sms, ...) + cookie tuỳ chọn.
pub async fn pc_post(
    ctx: &Context,
    secret_b64: &str,
    host: &str,
    path: &str,
    payload: &serde_json::Value,
    cookie: Option<&str>,
) -> Result<serde_json::Value> {
    let req = pc_post_request(shared_client()?, ctx, secret_b64, host, path, payload, cookie)?;
    let resp = req
        .send()
        .await
        .map_err(|e| ZaloApiError::Message(format!("pc post {path}: {e}")))?;
    decode_pc_post(resp, path, secret_b64).await
}

fn pc_post_request(
    client: &reqwest::Client,
    ctx: &Context,
    secret_b64: &str,
    host: &str,
    path: &str,
    payload: &serde_json::Value,
    cookie: Option<&str>,
) -> Result<reqwest::RequestBuilder> {
    let body = encode_aes_secret(secret_b64, serde_json::to_string(payload)?.as_bytes())?;
    let form = format!(
        "params={}",
        urlencoding(&body)
    );
    let mut url = url::Url::parse(&format!("{}{}", host.trim_end_matches('/'), path))
        .map_err(|e| ZaloApiError::Message(format!("bad host: {e}")))?;
    {
        let mut pairs = url.query_pairs_mut();
        pairs.append_pair("zpw_ver", &ctx.api_version.to_string());
        pairs.append_pair("zpw_type", &ctx.api_type.to_string());
        pairs.append_pair("nretry", "0");
    }
    let mut req = client
        .post(url)
        .header("origin", "https://chat.zalo.me")
        .header("referer", "https://chat.zalo.me/")
        .header("accept", "application/json, text/plain, */*")
        .header("content-type", "application/x-www-form-urlencoded")
        .body(form);
    if let Some(c) = cookie.filter(|c| !c.is_empty()) {
        req = req.header("cookie", c);
    }
    Ok(req)
}

async fn decode_pc_post(
    resp: reqwest::Response,
    path: &str,
    secret_b64: &str,
) -> Result<serde_json::Value> {
    let status = resp.status();
    let bytes = resp
        .bytes()
        .await
        .map_err(|e| ZaloApiError::Message(format!("pc post {path} bytes: {e}")))?;
    let v = decode_json_bytes(&format!("pc post {path}"), status, &bytes)?;
    pc_decode_envelope(secret_b64, &v)
}

mod text_send;
pub use text_send::post_text;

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

/// Giải envelope `{"error_code":0,"data":"<b64>"}` bằng session secret.
pub fn pc_decode_envelope(secret_b64: &str, v: &serde_json::Value) -> Result<serde_json::Value> {
    if v.get("error_code").and_then(|c| c.as_i64()) != Some(0) {
        return Err(ZaloApiError::Coded {
            message: v
                .get("error_message")
                .and_then(|m| m.as_str())
                .unwrap_or("pc api error")
                .to_string(),
            code: v.get("error_code").and_then(|c| c.as_i64()).unwrap_or(-1),
        });
    }
    match v.get("data") {
        Some(serde_json::Value::String(s)) if !s.is_empty() => {
            let pt = decode_aes_secret(secret_b64, s)?;
            Ok(serde_json::from_slice(pt.as_bytes())?)
        }
        other => Ok(other.cloned().unwrap_or(serde_json::Value::Null)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::{create_pc_context, PC_API_TYPE, PC_API_VERSION};
    use base64::{engine::general_purpose::STANDARD as B64, Engine};

    #[test]
    fn pc_envelope_roundtrip() {
        let key = B64.encode([7u8; 16]);
        let params = pc_send_envelope(&key, "<PEER_UID>", "hello", "test-imei", 123).unwrap();
        let raw = B64.decode(params.as_bytes()).unwrap();
        assert_eq!(raw.len() % 16, 0);
        // Kiểm thử giải mã payload yêu cầu theo đúng cấu trúc khung chuẩn
        let pt = crate::crypto::decode_aes_secret(&key, &params).unwrap();
        let v: serde_json::Value = serde_json::from_str(&pt).unwrap();
        assert_eq!(v["toid"], "<PEER_UID>");
        assert_eq!(v["ttl"], 0);
    }

    #[test]
    fn pc_send_url_shape() {
        let ctx = create_pc_context(None);
        let u = pc_send_url(&ctx).unwrap();
        assert!(u.contains("message/sms"));
        assert!(u.contains(&PC_API_VERSION.to_string()));
        assert!(u.contains(&PC_API_TYPE.to_string()));
    }
}
