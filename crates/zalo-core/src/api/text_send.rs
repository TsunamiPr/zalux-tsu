//! Chỉ thử lại khi chưa kết nối được. Một lần POST có thể đã thành công
//! ngay cả khi client không nhận được phản hồi.
use super::{decode_pc_post, pc_post_request, Context, Result, ZaloApiError};
use std::sync::OnceLock;
use std::time::Duration;

pub async fn post_text(
    ctx: &Context,
    secret: &str,
    host: &str,
    path: &str,
    payload: &serde_json::Value,
    cookies: &str,
    current: impl Fn() -> bool,
) -> Result<serde_json::Value> {
    // Lỗi kết nối sau redirect không có nghĩa POST đầu tiên chưa tới đích.
    static CLIENT: OnceLock<reqwest::Result<reqwest::Client>> = OnceLock::new();
    let client = CLIENT
        .get_or_init(|| {
            crate::proxy::client_builder()
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(Duration::from_secs(5))
                .timeout(Duration::from_secs(20))
                .http1_only()
                .user_agent(crate::context::PC_USER_AGENT)
                .build()
        })
        .as_ref()
        .map_err(|e| ZaloApiError::Message(e.to_string()))?;
    let req = pc_post_request(client, ctx, secret, host, path, payload, Some(cookies))?;
    let resp = send(req, current, &[1, 2, 4, 8, 15, 30]).await?;
    if !resp.status().is_success() {
        return Err(ZaloApiError::Message(format!(
            "Gửi tin nhắn: HTTP {}",
            resp.status()
        )));
    }
    decode_pc_post(resp, path, secret).await
}

async fn send(
    req: reqwest::RequestBuilder,
    current: impl Fn() -> bool,
    delays: &[u64],
) -> Result<reqwest::Response> {
    let mut delays = delays.iter();
    loop {
        if !current() {
            return Err(ZaloApiError::Message("Phiên đăng nhập đã thay đổi".into()));
        }
        // Clone đúng form đã mã hoá để giữ nguyên clientId, quote, mention và định dạng.
        let attempt = req
            .try_clone()
            .ok_or_else(|| ZaloApiError::Message("Không thể tạo yêu cầu gửi tin".into()))?;
        match attempt.send().await {
            Err(e) if e.is_connect() => {
                let Some(&secs) = delays.next() else {
                    return Err(ZaloApiError::Message(
                        "Không kết nối được để gửi tin nhắn".into(),
                    ));
                };
                tokio::time::sleep(Duration::from_secs(secs)).await;
            }
            result => return Ok(result?),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpSocket};

    fn reserved() -> (TcpSocket, reqwest::RequestBuilder) {
        let socket = TcpSocket::new_v4().unwrap();
        socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let url = format!("http://{}/", socket.local_addr().unwrap());
        let req = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(3))
            .build()
            .unwrap()
            .post(url)
            .body("params=same-form");
        (socket, req)
    }

    async fn serve_once(server: TcpListener, response: &[u8]) {
        let (mut stream, _) = server.accept().await.unwrap();
        let mut buf = [0; 1024];
        let mut n = 0;
        while !buf[..n].ends_with(b"params=same-form") {
            let read = stream.read(&mut buf[n..]).await.unwrap();
            assert!(read > 0);
            n += read;
        }
        stream.write_all(response).await.unwrap();
    }

    #[tokio::test]
    async fn stale_session_never_starts_a_post() {
        let err = post_text(
            &Context::default(),
            "AAAAAAAAAAAAAAAAAAAAAA==",
            "http://127.0.0.1",
            "/api/message/sms",
            &serde_json::json!({"clientId": 123}),
            "",
            || false,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("Phiên đăng nhập đã thay đổi"));
    }

    #[tokio::test]
    async fn reconnect_keeps_the_form_and_stops_at_first_response() {
        let (socket, req) = reserved();
        let socket = Cell::new(Some(socket));
        let calls = Cell::new(0);
        let resp = send(
            req,
            || {
                calls.set(calls.get() + 1);
                if calls.get() == 2 {
                    let server = socket.take().unwrap().listen(1).unwrap();
                    tokio::spawn(serve_once(
                        server,
                        b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n",
                    ));
                }
                true
            },
            &[0, 0],
        )
        .await
        .unwrap();
        assert_eq!(resp.status(), 200);
        assert_eq!(calls.get(), 2);
    }

    #[tokio::test]
    async fn stops_on_session_change_or_exhaustion() {
        for valid in [true, false] {
            let (_socket, req) = reserved();
            let calls = Cell::new(0);
            let result = send(
                req,
                || {
                    calls.set(calls.get() + 1);
                    valid || calls.get() == 1
                },
                &[0, 0],
            )
            .await;
            assert!(result.is_err());
            assert_eq!(calls.get(), if valid { 3 } else { 2 });
        }
    }

    #[tokio::test]
    async fn never_repeat_after_server_read_even_if_reply_is_lost() {
        for response in [
            b"".as_slice(),
            b"HTTP/1.1 503 Busy\r\nContent-Length: 0\r\n\r\n",
        ] {
            let (socket, req) = reserved();
            let server = tokio::spawn(serve_once(socket.listen(1).unwrap(), response));
            let calls = Cell::new(0);
            let result = send(
                req,
                || {
                    calls.set(calls.get() + 1);
                    true
                },
                &[0, 0],
            )
            .await;
            server.await.unwrap();
            assert_eq!(calls.get(), 1);
            if response.is_empty() {
                assert!(result.is_err());
            } else {
                assert_eq!(result.unwrap().status(), 503);
            }
        }
    }
}
