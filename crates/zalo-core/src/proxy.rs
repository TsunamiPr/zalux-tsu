//! Cấu hình proxy dùng chung cho mọi kết nối TCP (HTTP API, tải media, cập nhật, WebSocket).
//!
//! Nguồn cấu hình (ưu tiên từ trên xuống): biến môi trường `ZALUX_PROXY`, `ZALO_LAB_PROXY`
//! (tên cũ), rồi giá trị đã lưu do ứng dụng truyền vào [`init`]. Cấu hình chỉ đọc một lần
//! khi khởi động; đổi proxy cần khởi động lại.
//!
//! Nguyên tắc **fail-closed**: proxy đã khai báo nhưng sai cú pháp hoặc không kết nối được
//! thì kết nối thất bại, không bao giờ âm thầm đi thẳng.

use std::sync::OnceLock;

use base64::Engine as _;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::error::{Result, ZaloApiError};

/// Cổng "discard" trên loopback: dùng khi cấu hình sai để mọi request đều lỗi thay vì đi thẳng.
const DEAD_PROXY: &str = "http://127.0.0.1:9";
const MAX_CONNECT_RESPONSE: usize = 8 * 1024;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Scheme {
    Http,
    Socks5,
}

#[derive(Clone, PartialEq, Eq)]
pub struct ProxyConfig {
    pub scheme: Scheme,
    pub host: String,
    pub port: u16,
    pub auth: Option<(String, String)>,
}

enum State {
    Direct,
    Active(ProxyConfig),
    Invalid(String),
}

static STATE: OnceLock<State> = OnceLock::new();

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            let hex = std::str::from_utf8(&b[i + 1..i + 3]).ok();
            if let Some(v) = hex.and_then(|h| u8::from_str_radix(h, 16).ok()) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn percent_encode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

impl ProxyConfig {
    /// Nhận `http://[user:pass@]host:port`, `socks5://…`, `socks5h://…`,
    /// `host:port` (hiểu là HTTP) hoặc `host:port:user:pass`.
    /// Thông báo lỗi cố ý không lặp lại chuỗi nhập để tránh lộ mật khẩu vào log.
    pub fn parse(raw: &str) -> std::result::Result<Self, String> {
        let raw = raw.trim();
        let mut auth = None;
        let text = if raw.contains("://") {
            raw.to_string()
        } else {
            let parts: Vec<&str> = raw.splitn(4, ':').collect();
            if parts.len() == 4 && !raw.contains('@') && !raw.starts_with('[') {
                auth = Some((parts[2].to_string(), parts[3].to_string()));
                format!("http://{}:{}", parts[0], parts[1])
            } else {
                format!("http://{raw}")
            }
        };
        let (scheme_name, rest) = text.split_once("://").ok_or("thiếu giao thức")?;
        let scheme = match scheme_name.to_ascii_lowercase().as_str() {
            "http" => Scheme::Http,
            "socks5" | "socks5h" => Scheme::Socks5,
            _ => return Err("chỉ hỗ trợ proxy http:// hoặc socks5://".into()),
        };
        // Phân tích dưới scheme giả để `url` không tự bỏ cổng mặc định (vd `:80`).
        let url = url::Url::parse(&format!("proxy://{rest}")).map_err(|_| "địa chỉ proxy không hợp lệ")?;
        let host = url.host_str().unwrap_or_default().to_string();
        if host.is_empty() {
            return Err("thiếu máy chủ proxy".into());
        }
        let port = url.port().filter(|p| *p != 0).ok_or("thiếu cổng proxy")?;
        if !url.path().trim_matches('/').is_empty() || url.query().is_some() {
            return Err("địa chỉ proxy không được có đường dẫn".into());
        }
        if !url.username().is_empty() {
            auth = Some((
                percent_decode(url.username()),
                percent_decode(url.password().unwrap_or_default()),
            ));
        }
        Ok(Self { scheme, host, port, auth })
    }

    fn build_url(&self, auth: Option<String>) -> String {
        let scheme = match self.scheme {
            Scheme::Http => "http",
            // `socks5h`: phân giải DNS phía proxy để không lộ tên miền qua DNS cục bộ.
            Scheme::Socks5 => "socks5h",
        };
        let auth = auth.map(|a| format!("{a}@")).unwrap_or_default();
        format!("{scheme}://{auth}{}:{}", self.host, self.port)
    }

    pub fn url(&self) -> String {
        self.build_url(
            self.auth
                .as_ref()
                .map(|(u, p)| format!("{}:{}", percent_encode(u), percent_encode(p))),
        )
    }

    /// Bản hiển thị/log: không chứa mật khẩu.
    pub fn redacted(&self) -> String {
        self.build_url(self.auth.as_ref().map(|_| "***".to_string()))
    }

    fn host_unbracketed(&self) -> &str {
        self.host.trim_start_matches('[').trim_end_matches(']')
    }

    /// Mở đường hầm TCP tới `host:port` xuyên qua proxy.
    pub async fn tunnel(&self, host: &str, port: u16) -> Result<TcpStream> {
        let fail = |m: String| ZaloApiError::Message(format!("proxy {}: {m}", self.redacted()));
        let host = host.trim_start_matches('[').trim_end_matches(']');
        let proxy_addr = (self.host_unbracketed(), self.port);
        match self.scheme {
            Scheme::Socks5 => {
                let stream = match &self.auth {
                    Some((u, p)) => {
                        tokio_socks::tcp::Socks5Stream::connect_with_password(
                            proxy_addr,
                            (host, port),
                            u,
                            p,
                        )
                        .await
                    }
                    None => tokio_socks::tcp::Socks5Stream::connect(proxy_addr, (host, port)).await,
                }
                .map_err(|e| fail(e.to_string()))?;
                Ok(stream.into_inner())
            }
            Scheme::Http => {
                let mut stream = TcpStream::connect(proxy_addr)
                    .await
                    .map_err(|e| fail(e.to_string()))?;
                let authority = if host.contains(':') {
                    format!("[{host}]:{port}")
                } else {
                    format!("{host}:{port}")
                };
                let mut req = format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n");
                if let Some((u, p)) = &self.auth {
                    let token = base64::engine::general_purpose::STANDARD.encode(format!("{u}:{p}"));
                    req.push_str(&format!("Proxy-Authorization: Basic {token}\r\n"));
                }
                req.push_str("\r\n");
                stream
                    .write_all(req.as_bytes())
                    .await
                    .map_err(|e| fail(e.to_string()))?;
                // Đọc từng byte để không nuốt mất dữ liệu TLS phía sau phần header.
                let mut head = Vec::with_capacity(128);
                while !head.ends_with(b"\r\n\r\n") {
                    if head.len() >= MAX_CONNECT_RESPONSE {
                        return Err(fail("phản hồi CONNECT quá dài".into()));
                    }
                    head.push(stream.read_u8().await.map_err(|e| fail(e.to_string()))?);
                }
                let status = String::from_utf8_lossy(&head);
                let status = status.lines().next().unwrap_or_default();
                if status.split_whitespace().nth(1) != Some("200") {
                    return Err(fail(format!("CONNECT bị từ chối ({status})")));
                }
                Ok(stream)
            }
        }
    }
}

fn env_value() -> Option<String> {
    ["ZALUX_PROXY", "ZALO_LAB_PROXY"]
        .iter()
        .find_map(|k| std::env::var(k).ok().filter(|v| !v.trim().is_empty()))
}

fn resolve(value: Option<String>) -> State {
    match value.filter(|v| !v.trim().is_empty()) {
        None => State::Direct,
        Some(v) => match ProxyConfig::parse(&v) {
            Ok(c) => State::Active(c),
            Err(e) => State::Invalid(e),
        },
    }
}

fn state() -> &'static State {
    STATE.get_or_init(|| resolve(env_value()))
}

/// Gọi ngay đầu `main()`, trước mọi kết nối mạng. `saved` là giá trị lưu từ giao diện.
pub fn init(saved: Option<String>) {
    let _ = STATE.set(resolve(env_value().or(saved)));
}

/// `true` khi người dùng đã khai báo proxy (kể cả khai báo sai).
pub fn is_configured() -> bool {
    !matches!(state(), State::Direct)
}

/// Mô tả trạng thái đang chạy để hiển thị (đã ẩn mật khẩu).
pub fn status() -> Option<std::result::Result<String, String>> {
    match state() {
        State::Direct => None,
        State::Active(c) => Some(Ok(c.redacted())),
        State::Invalid(e) => Some(Err(e.clone())),
    }
}

/// Thay cho `reqwest::Client::builder()`: mọi HTTP client phải đi qua hàm này.
pub fn client_builder() -> reqwest::ClientBuilder {
    let builder = reqwest::Client::builder();
    let url = match state() {
        State::Direct => return builder,
        State::Active(c) => c.url(),
        State::Invalid(_) => DEAD_PROXY.to_string(),
    };
    match reqwest::Proxy::all(url).or_else(|_| reqwest::Proxy::all(DEAD_PROXY)) {
        Ok(p) => builder.proxy(p),
        Err(_) => builder,
    }
}

/// Đường hầm cho kết nối thô (WebSocket). `None` = không cấu hình proxy, cứ kết nối thẳng.
pub async fn connect_tunnel(host: &str, port: u16) -> Result<Option<TcpStream>> {
    match state() {
        State::Direct => Ok(None),
        State::Active(c) => c.tunnel(host, port).await.map(Some),
        State::Invalid(e) => Err(ZaloApiError::Message(format!("cấu hình proxy sai: {e}"))),
    }
}

/// Cuộc gọi dùng UDP, không đi qua được proxy HTTP/SOCKS CONNECT. Khi có proxy thì chặn để
/// không lộ IP thật, trừ khi người dùng đặt `ZALUX_PROXY_ALLOW_DIRECT_CALLS=1`.
pub fn check_calls_allowed() -> std::result::Result<(), String> {
    let opted_in = std::env::var("ZALUX_PROXY_ALLOW_DIRECT_CALLS").as_deref() == Ok("1");
    if is_configured() && !opted_in {
        return Err("Đang bật proxy: cuộc gọi bị tắt vì dùng UDP sẽ lộ IP thật".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    #[test]
    fn parses_supported_forms() {
        let a = ProxyConfig::parse("127.0.0.1:8080").unwrap();
        assert_eq!((a.scheme, a.port, a.auth.clone()), (Scheme::Http, 8080, None));
        let b = ProxyConfig::parse("1.2.3.4:80:user:p@ss");
        // Có '@' thì không coi là dạng host:port:user:pass.
        assert!(b.is_err());
        let c = ProxyConfig::parse("1.2.3.4:80:user:pa:ss").unwrap();
        assert_eq!(c.port, 80);
        assert_eq!(c.auth, Some(("user".into(), "pa:ss".into())));
        let d = ProxyConfig::parse("socks5://u:p%40ss@[::1]:1080").unwrap();
        assert_eq!(d.scheme, Scheme::Socks5);
        assert_eq!(d.auth, Some(("u".into(), "p@ss".into())));
        assert_eq!(d.url(), "socks5h://u:p%40ss@[::1]:1080");
        assert_eq!(d.redacted(), "socks5h://***@[::1]:1080");
    }

    #[test]
    fn rejects_bad_input_without_echoing_it() {
        for bad in ["ftp://h:1", "http://hostonly", "https://h:443", "u:secret@", "h:0"] {
            let err = ProxyConfig::parse(bad).err().unwrap();
            assert!(!err.contains("secret"));
        }
        assert!(matches!(resolve(Some("garbage://x".into())), State::Invalid(_)));
        assert!(matches!(resolve(Some("  ".into())), State::Direct));
    }

    async fn fake_http_proxy(reply: &'static str) -> (u16, tokio::task::JoinHandle<String>) {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        let h = tokio::spawn(async move {
            let (mut s, _) = l.accept().await.unwrap();
            let mut head = Vec::new();
            while !head.ends_with(b"\r\n\r\n") {
                head.push(s.read_u8().await.unwrap());
            }
            s.write_all(reply.as_bytes()).await.unwrap();
            String::from_utf8(head).unwrap()
        });
        (port, h)
    }

    #[tokio::test]
    async fn http_connect_sends_auth_and_keeps_payload() {
        let (port, h) = fake_http_proxy("HTTP/1.1 200 OK\r\n\r\nXY").await;
        let cfg = ProxyConfig::parse(&format!("http://u:p@127.0.0.1:{port}")).unwrap();
        let mut s = cfg.tunnel("chat.zalo.me", 443).await.unwrap();
        let mut rest = [0u8; 2];
        s.read_exact(&mut rest).await.unwrap();
        assert_eq!(&rest, b"XY");
        let head = h.await.unwrap();
        assert!(head.starts_with("CONNECT chat.zalo.me:443 HTTP/1.1\r\n"));
        assert!(head.contains("Proxy-Authorization: Basic dTpw\r\n"));
    }

    #[tokio::test]
    async fn http_connect_refusal_is_an_error() {
        let (port, _h) = fake_http_proxy("HTTP/1.1 407 Auth Required\r\n\r\n").await;
        let cfg = ProxyConfig::parse(&format!("127.0.0.1:{port}")).unwrap();
        assert!(cfg.tunnel("chat.zalo.me", 443).await.is_err());
    }

    #[tokio::test]
    async fn socks5_sends_domain_name_to_proxy() {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        let h = tokio::spawn(async move {
            let (mut s, _) = l.accept().await.unwrap();
            let mut hello = [0u8; 3];
            s.read_exact(&mut hello).await.unwrap();
            s.write_all(&[5, 0]).await.unwrap();
            let mut head = [0u8; 5];
            s.read_exact(&mut head).await.unwrap();
            let mut rest = vec![0u8; head[4] as usize + 2];
            s.read_exact(&mut rest).await.unwrap();
            s.write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0]).await.unwrap();
            (head[3], rest)
        });
        let cfg = ProxyConfig::parse(&format!("socks5://127.0.0.1:{port}")).unwrap();
        cfg.tunnel("chat.zalo.me", 443).await.unwrap();
        let (atyp, rest) = h.await.unwrap();
        assert_eq!(atyp, 3, "phải gửi tên miền để proxy tự phân giải DNS");
        assert_eq!(&rest[..rest.len() - 2], b"chat.zalo.me");
    }
}
