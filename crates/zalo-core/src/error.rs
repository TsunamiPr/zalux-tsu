use thiserror::Error;

#[derive(Debug, Error)]
pub enum ZaloApiError {
    #[error("zalo api error: {0}")]
    Message(String),
    #[error("zalo api error {code}: {message}")]
    Coded { message: String, code: i64 },
    #[error("crypto error: {0}")]
    Crypto(String),
    #[error("missing param: {0}")]
    MissingParam(String),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Url(#[from] url::ParseError),
    #[error(transparent)]
    Http(reqwest::Error),
}

/// Bỏ URL khỏi lỗi HTTP: query chứa tham số đăng nhập/phiên, không được hiện lên UI hay log.
impl From<reqwest::Error> for ZaloApiError {
    fn from(e: reqwest::Error) -> Self {
        Self::Http(e.without_url())
    }
}

pub type Result<T> = std::result::Result<T, ZaloApiError>;
