use std::io;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum SessionError {
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("VNC error: {0}")]
    Vnc(String),
    #[error("TLS error: {0}")]
    Tls(String),
    #[error("connection timed out")]
    Timeout,
    #[error("{0}")]
    Message(String),
}

impl From<openssl::error::ErrorStack> for SessionError {
    fn from(e: openssl::error::ErrorStack) -> Self {
        Self::Tls(e.to_string())
    }
}

impl SessionError {
    pub fn msg(text: impl Into<String>) -> Self {
        Self::Message(text.into())
    }

    pub fn from_io(err: io::Error) -> Self {
        if err.kind() == io::ErrorKind::UnexpectedEof {
            Self::Message("The server closed the connection".into())
        } else {
            Self::Io(err)
        }
    }
}
