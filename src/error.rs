//! Error type shared by all service layers.
//!
//! The Python services raised `DownloadError` / `DownloadCancelled` /
//! `ModlistError` / `KeyError` / `OSError` and let the Qt layer turn them
//! into toasts. The Rust port keeps the same split: a small enum, with
//! cancellation as a distinct variant so callers (and the GUI task
//! layer) can tell "user cancelled" apart from a real failure.

use std::fmt;

#[derive(Debug)]
pub enum Error {
    /// Operation aborted via the caller's cancel token.
    Cancelled,
    /// Download failed (after retries) or archive extraction was unsafe.
    Download(String),
    /// `index.json` (the modlist) could not be loaded.
    Modlist(String),
    Io(std::io::Error),
    Zip(String),
    Json(serde_json::Error),
    Other(String),
}

pub type Result<T> = std::result::Result<T, Error>;

impl Error {
    pub fn is_cancelled(&self) -> bool {
        matches!(self, Error::Cancelled)
    }

    pub fn other(msg: impl Into<String>) -> Error {
        Error::Other(msg.into())
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Cancelled => write!(f, "download cancelled"),
            Error::Download(m) => write!(f, "{m}"),
            Error::Modlist(m) => write!(f, "{m}"),
            Error::Io(e) => write!(f, "{e}"),
            Error::Zip(m) => write!(f, "zip error: {m}"),
            Error::Json(e) => write!(f, "json error: {e}"),
            Error::Other(m) => write!(f, "{m}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Error {
        Error::Io(e)
    }
}

impl From<serde_json::Error> for Error {
    fn from(e: serde_json::Error) -> Error {
        Error::Json(e)
    }
}

impl From<zip::result::ZipError> for Error {
    fn from(e: zip::result::ZipError) -> Error {
        match e {
            zip::result::ZipError::Io(io) => Error::Io(io),
            other => Error::Zip(other.to_string()),
        }
    }
}
