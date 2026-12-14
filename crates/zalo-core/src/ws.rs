//! WebSocket realtime: bộ giải mã khung nhị phân và quản lý khoá phiên.
//!
//! Frame: 4 byte prefix + JSON `{key, encrypt, data}`.
//! `key` chỉ gửi một lần cho mỗi connection → `WsCodec` giữ key cho các frame sau.
//! encrypt: 0 = JSON, 1 = base64 + zlib/gzip, 2 = AES-GCM(IV16+AAD16) + inflate,
//! 3 = AES-GCM không inflate.

use base64::{engine::general_purpose::STANDARD as B64, Engine};
use futures_util::{SinkExt, StreamExt};
use serde_json::Value;
use std::io::Read;
use std::time::Duration;
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{connect_async, MaybeTlsStream, WebSocketStream};

use crate::crypto::decode_event_plain;
use crate::error::{Result, ZaloApiError};

#[derive(Debug, Clone)]
pub struct WsEvent {
    pub encrypt: i32,
    pub data: String,
}

pub fn decode_ws_event(ev: &WsEvent) -> Result<Value> {
    decode_event_plain(ev.encrypt, &ev.data)
}

/// Codec có trạng thái (key theo connection).
#[derive(Default)]
pub struct WsCodec {
    key: Option<Vec<u8>>,
}

impl WsCodec {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn decode(&mut self, raw: &[u8]) -> Result<Value> {
        if raw.len() < 5 {
            return Err(ZaloApiError::Message("ws frame too short".into()));
        }
        let cmd = u16::from_le_bytes([raw[1], raw[2]]);
        let sub_cmd = raw[3];
        let env: Value = serde_json::from_slice(&raw[4..])?;
        if let Some(k) = env
            .get("key")
            .and_then(|k| k.as_str())
            .map(str::trim)
            .filter(|k| !k.is_empty())
        {
            self.key = Some(B64.decode(k).map_err(|e| ZaloApiError::Crypto(format!("ws key: {e}")))?);
        }
        let encrypt = env.get("encrypt").and_then(|e| e.as_i64()).unwrap_or(0);
        let mut out = match env.get("data") {
            Some(Value::String(data)) => self.decode_event(encrypt, data)?,
            Some(Value::Object(_)) | Some(Value::Array(_)) if encrypt == 0 => env,
            _ if encrypt == 0 => serde_json::json!({}),
            _ => self.decode_event(encrypt, "")?,
        };
        // Bảo toàn `cmd` và `subCmd` từ 4-byte binary header vào JSON kết quả (nếu payload chưa có)
        // để tầng `live.rs` phân biệt chuẩn xác frame lịch sử `610/611` với push live `612`, `617`, `620`.
        if let Some(obj) = out.as_object_mut() {
            if cmd != 0 {
                obj.entry("cmd".to_string())
                    .or_insert_with(|| serde_json::json!(cmd));
            }
            obj.entry("subCmd".to_string())
                .or_insert_with(|| serde_json::json!(sub_cmd));
        }
        Ok(out)
    }

    fn decode_event(&self, encrypt: i64, data: &str) -> Result<Value> {
        match encrypt {
            0 => {
                if data.trim().is_empty() {
                    Ok(serde_json::json!({}))
                } else {
                    Ok(serde_json::from_str(data)?)
                }
            }
            1 => {
                let raw = decode_b64(data)?;
                let out = inflate(&raw)
                    .ok_or_else(|| ZaloApiError::Crypto("ws inflate(1) failed".into()))?;
                Ok(serde_json::from_slice(&out)?)
            }
            2 | 3 => {
                let key = self
                    .key
                    .as_ref()
                    .ok_or_else(|| ZaloApiError::Crypto("ws encrypt 2/3 thiếu key".into()))?;
                if key.len() != 16 {
                    return Err(ZaloApiError::Crypto(format!("ws key len {}", key.len())));
                }
                let raw = decode_b64(data)?;
                if raw.len() < 48 {
                    return Err(ZaloApiError::Crypto("ws gcm payload too short".into()));
                }
                let pt = gcm_decrypt16(key, &raw)?;
                if encrypt == 2 {
                    let out = inflate(&pt)
                        .ok_or_else(|| ZaloApiError::Crypto("ws inflate(2) failed".into()))?;
                    Ok(serde_json::from_slice(&out)?)
                } else {
                    Ok(serde_json::from_slice(&pt)?)
                }
            }
            other => Err(ZaloApiError::Crypto(format!("ws encrypt type {other}"))),
        }
    }
}

/// Stateless helper (giữ cho test cũ): key phải có trong envelope.
pub fn decode_frame(raw: &[u8]) -> Result<Value> {
    WsCodec::new().decode(raw)
}

fn decode_b64(s: &str) -> Result<Vec<u8>> {
    B64.decode(s.trim())
        .or_else(|_| {
            base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(s.trim())
        })
        .map_err(|e| ZaloApiError::Crypto(format!("ws base64: {e}")))
}

const MAX_WS_INFLATE_BYTES: u64 = 16 * 1024 * 1024;

fn inflate(bytes: &[u8]) -> Option<Vec<u8>> {
    let try_dec = |d: Box<dyn Read>| {
        let mut out = Vec::new();
        let mut limited = d.take(MAX_WS_INFLATE_BYTES + 1);
        let n = limited.read_to_end(&mut out).ok()?;
        if n == 0 || (n as u64) > MAX_WS_INFLATE_BYTES {
            None
        } else {
            Some(out)
        }
    };
    try_dec(Box::new(flate2::read::ZlibDecoder::new(bytes)))
        .or_else(|| try_dec(Box::new(flate2::read::DeflateDecoder::new(bytes))))
        .or_else(|| try_dec(Box::new(flate2::read::GzDecoder::new(bytes))))
}

fn gcm_decrypt16(key: &[u8], buf: &[u8]) -> Result<Vec<u8>> {
    use aes_gcm::aead::generic_array::GenericArray;
    use aes_gcm::aead::{Aead, Payload};
    use aes_gcm::KeyInit;
    let iv = GenericArray::from_slice(&buf[0..16]);
    let aad = &buf[16..32];
    let ct = &buf[32..];
    // Zalo/WebCrypto dùng IV 16 byte (non-standard) → AesGcm với NonceSize 16.
    let cipher = <aes_gcm::AesGcm<aes::Aes128, aes_gcm::aead::consts::U16>>::new(
        GenericArray::from_slice(key),
    );
    cipher
        .decrypt(iv, Payload { msg: ct, aad })
        .map_err(|_| ZaloApiError::Crypto("ws gcm decrypt failed".into()))
}

pub type WsStream = WebSocketStream<MaybeTlsStream<TcpStream>>;

type WsHandshake = (
    WsStream,
    tokio_tungstenite::tungstenite::handshake::client::Response,
);

/// Như `connect_async` nhưng đi qua proxy nếu có cấu hình; TLS vẫn end-to-end tới Zalo.
async fn connect_via_proxy(
    req: tokio_tungstenite::tungstenite::handshake::client::Request,
) -> std::result::Result<WsHandshake, String> {
    let uri = req.uri();
    let host = uri.host().ok_or("ws url thiếu host")?.to_string();
    let port = uri
        .port_u16()
        .unwrap_or(if uri.scheme_str() == Some("ws") { 80 } else { 443 });
    match crate::proxy::connect_tunnel(&host, port)
        .await
        .map_err(|e| e.to_string())?
    {
        Some(stream) => tokio_tungstenite::client_async_tls_with_config(req, stream, None, None)
            .await
            .map_err(|e| e.to_string()),
        None => connect_async(req).await.map_err(|e| e.to_string()),
    }
}

/// Kết quả mỗi lượt đọc WebSocket: phân biệt rõ event ứng dụng với tín hiệu sống (Ping/Pong)
/// để vòng `live.rs` cập nhật watchdog phát hiện socket half-open chính xác.
pub enum WsPoll {
    Event(Value),
    Alive,
    Closed,
}

pub struct WsConnection {
    stream: WsStream,
    codec: WsCodec,
}

impl WsConnection {
    pub async fn connect(url: &str, cookie: &str, user_agent: &str) -> Result<Self> {
        let mut req = url
            .into_client_request()
            .map_err(|e| ZaloApiError::Message(format!("ws url: {e}")))?;
        if !cookie.is_empty() {
            req.headers_mut().insert(
                "cookie",
                cookie
                    .parse()
                    .map_err(|e| ZaloApiError::Message(format!("ws cookie: {e}")))?,
            );
        }
        req.headers_mut()
            .insert("origin", "https://chat.zalo.me".parse().unwrap());
        req.headers_mut()
            .insert("referer", "https://chat.zalo.me/".parse().unwrap());
        req.headers_mut().insert(
            "user-agent",
            user_agent
                .parse()
                .map_err(|e| ZaloApiError::Message(format!("ws ua: {e}")))?,
        );
        let (stream, _) = tokio::time::timeout(Duration::from_secs(15), connect_via_proxy(req))
            .await
            .map_err(|_| ZaloApiError::Message("ws connect timeout (15s)".into()))?
            .map_err(|e| ZaloApiError::Message(format!("ws connect: {e}")))?;
        Ok(Self { stream, codec: WsCodec::new() })
    }

    /// Gửi lệnh dạng `[0x01, cmd_lo, cmd_hi, sub]` + JSON (giống client web;
    /// cmd là **little-endian**: 510 → `01 fe 01 01`, heartbeat `cmd=2, sub=1` → `01 02 00 01`).
    pub async fn send_cmd(&mut self, cmd: u16, sub: u8, body: &str) -> Result<()> {
        let mut buf = Vec::with_capacity(4 + body.len());
        buf.extend_from_slice(&[0x01, (cmd & 0xff) as u8, (cmd >> 8) as u8, sub]);
        buf.extend_from_slice(body.as_bytes());
        self.stream
            .send(Message::Binary(buf))
            .await
            .map_err(|e| ZaloApiError::Message(format!("ws send: {e}")))
    }

    /// Gửi WebSocket control frame `Ping` để kiểm chứng đường truyền còn sống (tránh socket half-open).
    pub async fn send_ping(&mut self) -> Result<()> {
        self.stream
            .send(Message::Ping(Vec::new()))
            .await
            .map_err(|e| ZaloApiError::Message(format!("ws ping: {e}")))
    }

    /// Đọc 1 bước từ socket, trả `WsPoll::Alive` khi nhận Ping/Pong để cập nhật mốc liveness.
    pub async fn next_poll(&mut self) -> Result<WsPoll> {
        match self.stream.next().await {
            Some(Ok(Message::Binary(b))) => self.codec.decode(&b).map(WsPoll::Event),
            Some(Ok(Message::Text(t))) => {
                if let Ok(v) = serde_json::from_str::<Value>(&t) {
                    return Ok(WsPoll::Event(v));
                }
                Ok(WsPoll::Alive)
            }
            Some(Ok(Message::Ping(p))) => {
                self.stream
                    .send(Message::Pong(p))
                    .await
                    .map_err(|e| ZaloApiError::Message(format!("ws pong: {e}")))?;
                Ok(WsPoll::Alive)
            }
            Some(Ok(Message::Pong(_))) | Some(Ok(Message::Frame(_))) => Ok(WsPoll::Alive),
            Some(Ok(Message::Close(_))) | None => Ok(WsPoll::Closed),
            Some(Err(e)) => Err(ZaloApiError::Message(format!("ws: {e}"))),
        }
    }

    /// Đọc event kế tiếp; `Ok(None)` khi connection đóng.
    pub async fn next_event(&mut self) -> Result<Option<Value>> {
        loop {
            match self.next_poll().await? {
                WsPoll::Event(v) => return Ok(Some(v)),
                WsPoll::Alive => continue,
                WsPoll::Closed => return Ok(None),
            }
        }
    }
}

/// Chạy WS forever, gửi event đã decode qua channel. Tự reconnect với backoff.
pub async fn run_forever(
    url: String,
    cookie: String,
    user_agent: String,
    tx: tokio::sync::mpsc::UnboundedSender<Value>,
) {
    let mut backoff = 1u64;
    loop {
        match WsConnection::connect(&url, &cookie, &user_agent).await {
            Ok(mut conn) => {
                backoff = 1;
                loop {
                    match conn.next_event().await {
                        Ok(Some(v)) => {
                            if tx.send(v).is_err() {
                                return;
                            }
                        }
                        Ok(None) | Err(_) => break,
                    }
                }
            }
            Err(_) => {}
        }
        tokio::time::sleep(Duration::from_secs(backoff)).await;
        backoff = (backoff * 2).min(30);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aes_gcm::aead::generic_array::GenericArray;
    use aes_gcm::aead::{Aead, Payload};
    use aes_gcm::KeyInit;

    #[test]
    fn decode_plain_frame_with_prefix() {
        let body = br#"{"encrypt":0,"data":"{\"a\":1}"}"#;
        let mut raw = vec![1, 2, 0, 1];
        raw.extend_from_slice(body);
        let v = decode_frame(&raw).unwrap();
        assert_eq!(v["a"], 1);
    }

    #[test]
    fn decode_inflate_frame() {
        use std::io::Write;
        let mut enc = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        enc.write_all(br#"{"msg":"hello"}"#).unwrap();
        let payload = B64.encode(enc.finish().unwrap());
        let body = serde_json::json!({"encrypt": 1, "data": payload}).to_string();
        let mut raw = vec![1, 2, 0, 1];
        raw.extend_from_slice(body.as_bytes());
        let v = decode_frame(&raw).unwrap();
        assert_eq!(v["msg"], "hello");
    }

    #[tokio::test]
    async fn ws_connection_decodes_binary() {
        use tokio::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let (sock, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(sock).await.unwrap();
            let body = serde_json::json!({"encrypt": 0, "data": "{\"x\":1}"}).to_string();
            let mut frame = vec![1u8, 2, 0, 1];
            frame.extend_from_slice(body.as_bytes());
            ws.send(Message::Binary(frame)).await.unwrap();
            ws.close(None).await.ok();
        });
        let mut conn = WsConnection::connect(&format!("ws://{addr}"), "a=b", "test-ua")
            .await
            .unwrap();
        let v = conn.next_event().await.unwrap().unwrap();
        assert_eq!(v["x"], 1);
        assert!(conn.next_event().await.unwrap().is_none());
        srv.await.unwrap();
    }

    #[test]
    fn key_state_across_frames() {
        let key = [7u8; 16];
        let iv = [9u8; 16];
        let aad = [3u8; 16];
        let pt = br#"{"n":1}"#;
        let cipher = <aes_gcm::AesGcm<aes::Aes128, aes_gcm::aead::consts::U16>>::new(
            GenericArray::from_slice(&key),
        );
        let ct = cipher
            .encrypt(GenericArray::from_slice(&iv), Payload { msg: pt, aad: &aad })
            .unwrap();
        let mut payload = Vec::new();
        payload.extend_from_slice(&iv);
        payload.extend_from_slice(&aad);
        payload.extend_from_slice(&ct);
        let data = B64.encode(&payload);

        let k = B64.encode(key);
        let first = serde_json::json!({"key": k, "encrypt": 3, "data": data}).to_string();
        let second = serde_json::json!({"encrypt": 3, "data": data}).to_string();
        let mut codec = WsCodec::new();
        let mut raw1 = vec![1, 1, 0, 1];
        raw1.extend_from_slice(first.as_bytes());
        assert_eq!(codec.decode(&raw1).unwrap()["n"], 1);
        let mut raw2 = vec![1, 2, 0, 1];
        raw2.extend_from_slice(second.as_bytes());
        assert_eq!(codec.decode(&raw2).unwrap()["n"], 1);
    }

    #[test]
    fn decode_empty_heartbeat_ack_without_error() {
        let mut raw = vec![1, 2, 0, 1];
        raw.extend_from_slice(br#"{"encrypt":0,"data":""}"#);
        let v = decode_frame(&raw).expect("heartbeat ack with empty data must not break WS loop");
        assert!(v.is_object());
    }

    #[test]
    fn inflate_rejects_oversized_payload_above_16_mib() {
        use std::io::Write;
        let mut enc = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
        let chunk = vec![b'a'; 1024 * 1024];
        for _ in 0..17 {
            enc.write_all(&chunk).unwrap();
        }
        let compressed = enc.finish().unwrap();
        assert!(
            inflate(&compressed).is_none(),
            "ws::inflate must reject payloads exceeding 16 MiB"
        );
    }
}
