use serde::Serialize;

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, thiserror::Error, Serialize)]
#[error("{code}: {message}")]
pub struct Error {
    pub code: &'static str,
    pub message: &'static str,
    pub retryable: bool,
}

impl Error {
    pub const fn new(code: &'static str, message: &'static str) -> Self {
        Self {
            code,
            message,
            retryable: false,
        }
    }

    pub const fn invalid(message: &'static str) -> Self {
        Self::new("INVALID_ARGUMENT", message)
    }

    pub const fn internal() -> Self {
        Self::new("INTERNAL_ERROR", "Internal operation failed")
    }
}

impl From<sqlx::Error> for Error {
    fn from(_: sqlx::Error) -> Self {
        Self::internal()
    }
}
