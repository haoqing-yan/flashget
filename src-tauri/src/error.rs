//! Structured application errors. Internal layers return `AppResult` so callers
//! and logs can tell a bad URL from a disk failure. The Tauri command boundary
//! converts back to `String` to keep the front-end contract unchanged.

use std::fmt;

/// Broad category of a failure, used in structured logs and diagnostics.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ErrorKind {
    InvalidInput,
    NotFound,
    Config,
    Io,
    Network,
    Torrent,
    Shutdown,
    Other,
}

impl ErrorKind {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::InvalidInput => "invalid_input",
            Self::NotFound => "not_found",
            Self::Config => "config",
            Self::Io => "io",
            Self::Network => "network",
            Self::Torrent => "torrent",
            Self::Shutdown => "shutdown",
            Self::Other => "other",
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum AppError {
    #[error("{0}")]
    InvalidInput(String),
    #[error("{0}")]
    NotFound(String),
    #[error("{0}")]
    Config(String),
    #[error("{0}")]
    Io(String),
    #[error("{0}")]
    Network(String),
    #[error("{0}")]
    Torrent(String),
    #[error("{0}")]
    Shutdown(String),
    /// A failure that preserves the original cause for the log, while showing
    /// only a friendly context string to the user.
    #[error("{context}")]
    Caused {
        context: String,
        #[source]
        source: Box<dyn std::error::Error + Send + Sync>,
    },
    #[error("{0}")]
    Other(String),
}

impl AppError {
    pub(crate) fn kind(&self) -> ErrorKind {
        match self {
            Self::InvalidInput(_) => ErrorKind::InvalidInput,
            Self::NotFound(_) => ErrorKind::NotFound,
            Self::Config(_) => ErrorKind::Config,
            Self::Io(_) => ErrorKind::Io,
            Self::Network(_) => ErrorKind::Network,
            Self::Torrent(_) => ErrorKind::Torrent,
            Self::Shutdown(_) => ErrorKind::Shutdown,
            Self::Caused { .. } => ErrorKind::Other,
            Self::Other(_) => ErrorKind::Other,
        }
    }

    /// Wrap a lower-level error with a friendly context, retaining the source
    /// chain for `Display` on `{:#}` and for structured logs.
    pub(crate) fn caused<E>(context: impl Into<String>, source: E) -> Self
    where
        E: std::error::Error + Send + Sync + 'static,
    {
        Self::Caused {
            context: context.into(),
            source: Box::new(source),
        }
    }

    /// Emit one structured log line for this failure. Errors crossing a command
    /// boundary call this before converting to a user-facing string.
    pub(crate) fn log(&self, command: &str) {
        let kind = self.kind().as_str();
        match self {
            Self::Caused { source, .. } => {
                tracing::warn!(%command, %kind, error = %self, cause = %source, "命令执行失败");
            }
            _ => {
                tracing::warn!(%command, %kind, error = %self, "命令执行失败");
            }
        }
    }

    /// Log with the command name, then flatten to the user-facing message that
    /// the front end expects from a Tauri command's `Err` variant.
    pub(crate) fn into_user_string(self, command: &str) -> String {
        self.log(command);
        self.to_string()
    }
}

impl From<String> for AppError {
    fn from(message: String) -> Self {
        Self::Other(message)
    }
}

impl From<&str> for AppError {
    fn from(message: &str) -> Self {
        Self::Other(message.to_owned())
    }
}

impl fmt::Display for ErrorKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

pub(crate) type AppResult<T> = Result<T, AppError>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn string_errors_convert_with_other_kind() {
        let err: AppError = "出错了".into();
        assert_eq!(err.kind(), ErrorKind::Other);
        assert_eq!(err.to_string(), "出错了");
    }

    #[test]
    fn caused_error_keeps_source_chain() {
        use std::error::Error as _;
        let source = std::io::Error::new(std::io::ErrorKind::PermissionDenied, "denied");
        let err = AppError::caused("无法写入目标文件", source);
        assert_eq!(err.to_string(), "无法写入目标文件");
        let cause = err.source().expect("source chain preserved");
        assert!(cause.to_string().contains("denied"));
    }

    #[test]
    fn categories_have_stable_names() {
        assert_eq!(ErrorKind::Network.as_str(), "network");
        assert_eq!(ErrorKind::Torrent.as_str(), "torrent");
    }
}
