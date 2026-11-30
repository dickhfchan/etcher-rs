use std::io;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{context}")]
    Io {
        context: String,
        #[source]
        source: io::Error,
    },
    #[error("invalid image: {0}")]
    InvalidSource(String),
    #[error("download failed: {0}")]
    Http(String),
    #[error("stopped because the image could not be read")]
    SourceInterrupted,
    #[error("cancelled")]
    Cancelled,
    #[error("the target ran out of space after {written} bytes (image is larger than the drive)")]
    TargetTooSmall { written: u64 },
    #[error("verification failed: data read back from the target does not match the image")]
    VerifyMismatch,
    #[error("verification failed: read {read} bytes back, expected {expected}")]
    VerifyShortRead { read: u64, expected: u64 },
}

pub type Result<T> = std::result::Result<T, Error>;

/// `map_err` helper attaching a human-readable context to an io::Error.
pub(crate) fn io_ctx(context: impl Into<String>) -> impl FnOnce(io::Error) -> Error {
    let context = context.into();
    move |source| Error::Io { context, source }
}

impl Error {
    /// The error and all its causes, joined with ": ".
    pub fn chain(&self) -> String {
        let mut out = self.to_string();
        let mut cur = std::error::Error::source(self);
        while let Some(e) = cur {
            out.push_str(": ");
            out.push_str(&e.to_string());
            cur = e.source();
        }
        out
    }

    /// True if this is a permission problem (the user probably needs sudo).
    pub fn is_permission_denied(&self) -> bool {
        matches!(self, Error::Io { source, .. } if source.kind() == io::ErrorKind::PermissionDenied)
    }
}
