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
    Http(#[from] reqwest::Error),
}

pub type Result<T> = std::result::Result<T, ZaloApiError>;
