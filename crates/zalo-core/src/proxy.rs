//! Proxy dùng chung cho mọi kết nối TCP (HTTP API, tải media, cập nhật, WebSocket).
//!
//! Nguồn cấu hình (ưu tiên từ trên xuống), **không có cài đặt trong ứng dụng**:
//! 1. biến môi trường `ZALUX_PROXY` (hoặc tên cũ `ZALO_LAB_PROXY`), chỉ dùng để ghi đè;
//! 2. proxy của hệ thống: `ALL_PROXY`/`HTTPS_PROXY`/`HTTP_PROXY`/`NO_PROXY`, rồi
//!    Windows (Internet Settings) hoặc macOS (System Settings → Network → Proxies).
//!    Linux chỉ đọc biến môi trường.
//!
//! Cấu hình chỉ đọc một lần khi khởi động; đổi proxy cần khởi động lại ứng dụng.
//! Máy đích nằm trong danh sách bỏ qua (`NO_PROXY` / `ProxyOverride`) và địa chỉ loopback đi thẳng.
//!
//! Nguyên tắc **fail-closed**: proxy đã khai báo nhưng sai cú pháp, hoặc thuộc loại chưa hỗ trợ
//! (PAC, SOCKS4, proxy HTTPS), thì kết nối thất bại, không bao giờ âm thầm đi thẳng.

use std::sync::OnceLock;

use hyper_util::client::proxy::matcher::{Intercept, Matcher};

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

/// Nguồn quyết định proxy cho từng đích.
pub(crate) enum Source {
    Matcher(Matcher),
    Invalid(String),
}

static SOURCE: OnceLock<Source> = OnceLock::new();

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

// Không derive: `Debug` mặc định sẽ in cả mật khẩu.
impl std::fmt::Debug for ProxyConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.redacted())
    }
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

fn env_override() -> Option<String> {
    ["ZALUX_PROXY", "ZALO_LAB_PROXY"]
        .iter()
        .find_map(|k| std::env::var(k).ok().filter(|v| !v.trim().is_empty()))
}

#[cfg_attr(not(windows), allow(dead_code))]
fn probe_uri() -> http::Uri {
    http::Uri::from_static("https://chat.zalo.me/")
}

fn source_from_override(value: &str) -> Source {
    match ProxyConfig::parse(value) {
        Ok(c) => Source::Matcher(Matcher::builder().all(c.url()).build()),
        Err(e) => Source::Invalid(format!("ZALUX_PROXY không hợp lệ: {e}")),
    }
}

/// Cài đặt proxy của Windows (Internet Settings), tách riêng để kiểm thử được trên mọi nền tảng.
#[derive(Default, Debug)]
#[cfg_attr(not(windows), allow(dead_code))]
struct IeSettings {
    enabled: bool,
    server: String,
    bypass: String,
    pac: String,
}

#[cfg(windows)]
fn read_ie_settings() -> Option<IeSettings> {
    let key = windows_registry::CURRENT_USER
        .open("Software\\Microsoft\\Windows\\CurrentVersion\\Internet Settings")
        .ok()?;
    Some(IeSettings {
        enabled: key.get_u32("ProxyEnable").unwrap_or(0) != 0,
        server: key.get_string("ProxyServer").unwrap_or_default(),
        bypass: key.get_string("ProxyOverride").unwrap_or_default(),
        pac: key.get_string("AutoConfigURL").unwrap_or_default(),
    })
}

/// `ProxyServer` dạng `http=a:1;https=b:2;socks=c:3` → (khóa viết thường, giá trị).
#[cfg_attr(not(windows), allow(dead_code))]
fn parse_protocol_list(server: &str) -> Vec<(String, String)> {
    server
        .split(';')
        .filter_map(|part| part.split_once('='))
        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string()))
        .filter(|(_, v)| !v.is_empty())
        .collect()
}

/// `ProxyOverride` (`a.com;*.b.com;10.*;<local>`) → danh sách kiểu `NO_PROXY`.
#[cfg_attr(not(windows), allow(dead_code))]
fn normalize_bypass(value: &str) -> String {
    value
        .split(';')
        .map(str::trim)
        .filter(|e| !e.is_empty())
        .collect::<Vec<_>>()
        .join(",")
        .replace("*.", "")
}

/// Phần Windows mà `Matcher::from_system()` xử lý chưa đủ an toàn: script PAC và dạng
/// danh sách theo giao thức. `None` = để `Matcher::from_system()` lo (dạng `host:port` đơn).
#[cfg_attr(not(windows), allow(dead_code))]
fn source_from_ie(ie: &IeSettings, env_proxy_set: bool) -> Option<Source> {
    // Biến môi trường luôn thắng cài đặt hệ thống (cùng thứ tự với `Matcher::from_system`).
    if env_proxy_set {
        return None;
    }
    if !ie.enabled {
        return (!ie.pac.trim().is_empty()).then(|| {
            Source::Invalid(
                "Windows đang dùng script proxy tự động (PAC), chưa được hỗ trợ. \
                 Hãy đặt proxy tĩnh trong Windows hoặc biến môi trường ZALUX_PROXY"
                    .into(),
            )
        });
    }
    if !ie.server.contains('=') {
        return None;
    }
    let list = parse_protocol_list(&ie.server);
    let pick = |key: &str| list.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone());
    let chosen = pick("https")
        .or_else(|| pick("http"))
        .or_else(|| pick("socks").map(|v| format!("socks5://{v}")));
    let Some(url) = chosen else {
        return Some(Source::Invalid("cấu hình proxy Windows không có mục http/https/socks".into()));
    };
    Some(Source::Matcher(
        Matcher::builder()
            .http(url.clone())
            .https(url)
            .no(normalize_bypass(&ie.bypass))
            .build(),
    ))
}

#[cfg_attr(test, allow(dead_code))]
fn source_from_system() -> Source {
    #[cfg(windows)]
    if let Some(src) = read_ie_settings().and_then(|ie| {
        let env_set = Matcher::from_env().intercept(&probe_uri()).is_some();
        source_from_ie(&ie, env_set)
    }) {
        return src;
    }
    Source::Matcher(Matcher::from_system())
}

pub(crate) fn source() -> &'static Source {
    SOURCE.get_or_init(|| match env_override() {
        // Test của crate này không được phụ thuộc proxy của máy đang chạy test.
        #[cfg(test)]
        None => Source::Matcher(Matcher::builder().build()),
        Some(v) => source_from_override(&v),
        #[cfg(not(test))]
        None => source_from_system(),
    })
}

/// Quyết định cho một đích cụ thể.
#[derive(Debug)]
pub(crate) enum Route {
    Direct,
    Proxy(ProxyConfig),
    /// Cấu hình proxy sai hoặc chưa hỗ trợ: từ chối kết nối thay vì đi thẳng.
    Blocked(String),
}

fn is_loopback(host: &str) -> bool {
    let h = host.trim_start_matches('[').trim_end_matches(']').to_ascii_lowercase();
    h == "localhost"
        || h.ends_with(".localhost")
        || h.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

fn config_from_intercept(i: &Intercept) -> std::result::Result<ProxyConfig, String> {
    let uri = i.uri();
    let (scheme, default_port) = match uri.scheme_str() {
        Some("http") => (Scheme::Http, 80),
        Some("socks5" | "socks5h") => (Scheme::Socks5, 1080),
        Some(other) => return Err(format!("loại proxy '{other}' chưa được hỗ trợ")),
        None => return Err("proxy thiếu giao thức".into()),
    };
    let host = uri.host().filter(|h| !h.is_empty()).ok_or("proxy thiếu máy chủ")?;
    let port = uri.port_u16().unwrap_or(default_port);
    let auth = if let Some((u, p)) = i.raw_auth() {
        Some((u.to_string(), p.to_string()))
    } else {
        i.basic_auth()
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Basic "))
            .and_then(|b| base64::engine::general_purpose::STANDARD.decode(b).ok())
            .and_then(|raw| String::from_utf8(raw).ok())
            .map(|s| match s.split_once(':') {
                Some((u, p)) => (u.to_string(), p.to_string()),
                None => (s, String::new()),
            })
    };
    Ok(ProxyConfig { scheme, host: host.to_string(), port, auth })
}

pub(crate) fn route_with(src: &Source, scheme: &str, host: &str) -> Route {
    if is_loopback(host) {
        return Route::Direct;
    }
    let m = match src {
        Source::Invalid(e) => return Route::Blocked(e.clone()),
        Source::Matcher(m) => m,
    };
    let authority = if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_string()
    };
    let Ok(uri) = format!("{scheme}://{authority}/").parse::<http::Uri>() else {
        return Route::Blocked("tên máy chủ đích không hợp lệ".into());
    };
    match m.intercept(&uri) {
        None => Route::Direct,
        Some(i) => match config_from_intercept(&i) {
            Ok(c) => Route::Proxy(c),
            Err(e) => Route::Blocked(e),
        },
    }
}

/// Gọi sớm trong `main()` để ghi log proxy đang dùng (đã ẩn mật khẩu) trước mọi kết nối mạng.
pub fn init() {
    match status() {
        None => eprintln!("[proxy] không dùng proxy (kết nối trực tiếp)"),
        Some(Ok(p)) => eprintln!("[proxy] dùng proxy {p}"),
        Some(Err(e)) => eprintln!("[proxy] cấu hình proxy lỗi, mọi kết nối bị chặn: {e}"),
    }
}

/// `true` khi lưu lượng Zalo sẽ đi qua proxy (kể cả khi cấu hình sai và bị chặn).
pub fn is_configured() -> bool {
    !matches!(route_with(source(), "https", "chat.zalo.me"), Route::Direct)
}

/// Mô tả trạng thái đang chạy (đã ẩn mật khẩu). `None` = kết nối trực tiếp.
pub fn status() -> Option<std::result::Result<String, String>> {
    match route_with(source(), "https", "chat.zalo.me") {
        Route::Direct => None,
        Route::Proxy(c) => Some(Ok(c.redacted())),
        Route::Blocked(e) => Some(Err(e)),
    }
}

fn client_builder_with(src: &'static Source) -> reqwest::ClientBuilder {
    // `no_proxy()` tắt cơ chế proxy riêng của reqwest để chỉ còn một nguồn quyết định duy nhất.
    reqwest::Client::builder().no_proxy().proxy(reqwest::Proxy::custom(move |url| {
        match route_with(src, url.scheme(), url.host_str()?) {
            Route::Direct => None,
            Route::Proxy(c) => Some(c.url()),
            Route::Blocked(_) => Some(DEAD_PROXY.to_string()),
        }
    }))
}

/// Thay cho `reqwest::Client::builder()`: mọi HTTP client phải đi qua hàm này.
pub fn client_builder() -> reqwest::ClientBuilder {
    client_builder_with(source())
}

/// Đường hầm cho kết nối thô (WebSocket `wss`, cổng 443). `None` = đi thẳng.
pub async fn connect_tunnel(host: &str, port: u16) -> Result<Option<TcpStream>> {
    match route_with(source(), "https", host) {
        Route::Direct => Ok(None),
        Route::Proxy(c) => c.tunnel(host, port).await.map(Some),
        Route::Blocked(e) => Err(ZaloApiError::Message(format!("cấu hình proxy sai: {e}"))),
    }
}

/// Cuộc gọi dùng UDP, không đi qua được proxy HTTP/SOCKS CONNECT. Khi có proxy thì chặn để
/// không lộ IP thật, trừ khi người dùng đặt `ZALUX_PROXY_ALLOW_DIRECT_CALLS=1`.
pub fn check_calls_allowed() -> std::result::Result<(), String> {
    let opted_in = std::env::var("ZALUX_PROXY_ALLOW_DIRECT_CALLS").as_deref() == Ok("1");
    if is_configured() && !opted_in {
        return Err("Đang dùng proxy: cuộc gọi bị tắt vì dùng UDP sẽ lộ IP thật".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    fn leak(s: Source) -> &'static Source {
        Box::leak(Box::new(s))
    }

    fn all(url: &str) -> Source {
        Source::Matcher(Matcher::builder().all(url).build())
    }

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
        let bad = source_from_override("garbage://x");
        assert!(matches!(route_with(&bad, "https", "chat.zalo.me"), Route::Blocked(_)));
    }

    #[test]
    fn system_style_proxy_values_are_routed() {
        let src = all("10.53.120.1:8080");
        let Route::Proxy(c) = route_with(&src, "https", "chat.zalo.me") else { panic!() };
        assert_eq!((c.scheme, c.host.as_str(), c.port), (Scheme::Http, "10.53.120.1", 8080));

        let src = all("http://user:p%40ss@proxy.local:3128");
        let Route::Proxy(c) = route_with(&src, "https", "chat.zalo.me") else { panic!() };
        assert_eq!(c.auth, Some(("user".into(), "p@ss".into())));
        assert_eq!(c.redacted(), "http://***@proxy.local:3128");

        let src = all("socks5://u:p@127.0.0.1:1080");
        let Route::Proxy(c) = route_with(&src, "https", "chat.zalo.me") else { panic!() };
        assert_eq!((c.scheme, c.auth), (Scheme::Socks5, Some(("u".into(), "p".into()))));
    }

    #[test]
    fn bypass_list_and_loopback_go_direct() {
        let src = Source::Matcher(
            Matcher::builder().all("http://p:8080").no("intranet.corp,10.0.0.0/8").build(),
        );
        assert!(matches!(route_with(&src, "https", "chat.zalo.me"), Route::Proxy(_)));
        assert!(matches!(route_with(&src, "https", "wiki.intranet.corp"), Route::Direct));
        assert!(matches!(route_with(&src, "https", "10.1.2.3"), Route::Direct));
        for h in ["localhost", "127.0.0.1", "[::1]", "::1", "foo.localhost"] {
            assert!(matches!(route_with(&src, "https", h), Route::Direct), "{h}");
        }
    }

    #[test]
    fn unsupported_or_invalid_proxy_fails_closed() {
        let src = all("socks4://1.2.3.4:1080");
        assert!(matches!(route_with(&src, "https", "chat.zalo.me"), Route::Blocked(_)));
        let src = Source::Invalid("x".into());
        assert!(matches!(route_with(&src, "https", "chat.zalo.me"), Route::Blocked(_)));
        // Ngay cả đích loopback cũng chỉ đi thẳng, không bao giờ qua proxy chết.
        assert!(matches!(route_with(&src, "http", "127.0.0.1"), Route::Direct));
    }

    fn source_from_ie_t(ie: &IeSettings) -> Option<Source> {
        source_from_ie(ie, false)
    }

    #[test]
    fn env_proxy_wins_over_windows_settings() {
        let ie = IeSettings { enabled: false, pac: "http://wpad/x.pac".into(), ..Default::default() };
        assert!(source_from_ie(&ie, true).is_none());
        assert!(source_from_ie(&ie, false).is_some());
    }

    #[test]
    fn windows_protocol_list_and_pac() {
        let ie = |enabled, server: &str, pac: &str| IeSettings {
            enabled,
            server: server.into(),
            bypass: "*.corp.local;10.*;<local>".into(),
            pac: pac.into(),
        };
        // Dạng đơn: để Matcher::from_system xử lý.
        assert!(source_from_ie_t(&ie(true, "1.2.3.4:8080", "")).is_none());
        // Tắt proxy và không có PAC: đi thẳng.
        assert!(source_from_ie_t(&ie(false, "1.2.3.4:8080", "")).is_none());
        // Chỉ có PAC: không đánh giá được nên chặn.
        assert!(matches!(
            source_from_ie_t(&ie(false, "", "http://wpad/proxy.pac")),
            Some(Source::Invalid(_))
        ));
        // Dạng danh sách: https thắng, rồi http, rồi socks.
        let src = source_from_ie_t(&ie(true, "http=1.1.1.1:80;https=2.2.2.2:443;socks=3.3.3.3:1", ""))
            .unwrap();
        let Route::Proxy(c) = route_with(&src, "https", "chat.zalo.me") else { panic!() };
        assert_eq!((c.host.as_str(), c.port), ("2.2.2.2", 443));
        assert!(matches!(route_with(&src, "https", "a.corp.local"), Route::Direct));
        let src = source_from_ie_t(&ie(true, "socks=3.3.3.3:1080", "")).unwrap();
        let Route::Proxy(c) = route_with(&src, "https", "chat.zalo.me") else { panic!() };
        assert_eq!(c.scheme, Scheme::Socks5);
        assert!(matches!(
            source_from_ie_t(&ie(true, "ftp=9.9.9.9:21", "")),
            Some(Source::Invalid(_))
        ));
        assert_eq!(normalize_bypass("a.com; *.b.com ;10.*"), "a.com,b.com,10.*");
    }

    #[tokio::test]
    async fn http_client_goes_through_the_proxy() {
        let (port, h) = fake_http_proxy("HTTP/1.1 403 Forbidden\r\n\r\n").await;
        let src = leak(all(&format!("http://127.0.0.1:{port}")));
        let client = client_builder_with(src).build().unwrap();
        assert!(client.get("https://chat.zalo.me/x").send().await.is_err());
        let head = h.await.unwrap();
        assert!(head.starts_with("CONNECT chat.zalo.me:443 HTTP/1.1\r\n"), "{head}");
    }

    #[tokio::test]
    async fn blocked_config_never_reaches_the_network() {
        let src = leak(Source::Invalid("sai".into()));
        let client = client_builder_with(src).build().unwrap();
        let err = client.get("https://chat.zalo.me/").send().await.err().unwrap();
        assert!(err.is_connect() || err.is_request(), "{err}");
    }

    /// Mọi HTTP client phải tạo qua `proxy::client_builder()`; một `reqwest::Client::builder()`
    /// trần sẽ âm thầm bỏ qua proxy (từng xảy ra với `api/text_send.rs`).
    #[test]
    fn no_raw_reqwest_client_builders_in_production_code() {
        fn scan(dir: &std::path::Path, bad: &mut Vec<String>) {
            for e in std::fs::read_dir(dir).unwrap().flatten() {
                let p = e.path();
                if p.is_dir() {
                    if p.file_name().is_some_and(|n| n == "target" || n == "tests") {
                        continue;
                    }
                    scan(&p, bad);
                } else if p.extension().is_some_and(|x| x == "rs") {
                    let text = std::fs::read_to_string(&p).unwrap();
                    let prod = text.split("#[cfg(test)]").next().unwrap_or("");
                    if prod.contains("reqwest::Client::builder()")
                        || prod.contains("reqwest::ClientBuilder::new()")
                    {
                        bad.push(p.display().to_string());
                    }
                }
            }
        }
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let mut bad = Vec::new();
        for d in ["crates/zalo-core/src", "crates/zalo-app/src", "crates/zalo-media/src", "src"] {
            let dir = root.join(d);
            if dir.exists() {
                scan(&dir, &mut bad);
            }
        }
        bad.retain(|p| !p.ends_with("zalo-core/src/proxy.rs") && !p.ends_with("zalo-core/src/proxy.rs\\"));
        assert!(bad.is_empty(), "client reqwest bỏ qua proxy: {bad:?}");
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
