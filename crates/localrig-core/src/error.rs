//! Error model for `localrig-core`. See issue #8.

use serde::Serialize;
use thiserror::Error;

/// Everything that can fail inside the core, tagged by subsystem so
/// callers (agent loop, server) can decide how to surface it.
#[derive(Debug, Error)]
pub enum CoreError {
    #[error("provider error: {0}")]
    Provider(String),
    #[error("tool error: {0}")]
    Tool(String),
    #[error("permission denied: {0}")]
    PermissionDenied(String),
    #[error("session error: {0}")]
    Session(String),
    #[error("MCP error: {0}")]
    Mcp(String),
    #[error("PTY error: {0}")]
    Pty(String),
    #[error("config error: {0}")]
    Config(String),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
}

/// Result alias for core operations.
pub type CoreResult<T> = Result<T, CoreError>;

impl Serialize for CoreError {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(&self.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn from_conversions_and_messages() {
        let io: CoreError = std::io::Error::new(std::io::ErrorKind::NotFound, "missing").into();
        assert!(matches!(io, CoreError::Io(_)));
        assert!(io.to_string().contains("missing"));

        let json: CoreError = serde_json::from_str::<serde_json::Value>("{")
            .unwrap_err()
            .into();
        assert!(matches!(json, CoreError::Json(_)));

        assert_eq!(
            CoreError::PermissionDenied("shell not allowlisted".to_string()).to_string(),
            "permission denied: shell not allowlisted"
        );
    }
}
