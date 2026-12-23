use thiserror::Error;

#[derive(Debug, Error)]
pub enum WireJackError {
    #[error("render error: {0}")]
    Render(String),

    #[error("request error: {0}")]
    Request(#[from] reqwest::Error),

    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    #[error("blocked by policy: {0}")]
    Blocked(String),
}

pub type Result<T> = std::result::Result<T, WireJackError>;
