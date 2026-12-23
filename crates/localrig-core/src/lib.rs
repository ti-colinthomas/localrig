//! UI-agnostic agent core.
//!
//! Domain types, providers, tools, permissions, sessions, the agent
//! loop, MCP and PTY land in issues #8–#15. Keep this crate free of
//! HTTP and UI dependencies.

pub mod error;
pub mod provider;
pub mod tools;
pub mod types;

pub use error::{CoreError, CoreResult};
pub use provider::{ChatRequest, ModelProvider, OpenAiCompatibleProvider, ToolSpec};
pub use tools::{PermissionClass, Tool, ToolContext, ToolRegistry};
pub use types::{Message, Role, SessionEvent, SessionId, StreamEvent, ToolCall, ToolOutput, Usage};

/// Crate version, mirrored from the workspace manifest.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

#[cfg(test)]
mod tests {
    #[test]
    fn version_is_non_empty() {
        assert!(!super::VERSION.is_empty());
    }
}
