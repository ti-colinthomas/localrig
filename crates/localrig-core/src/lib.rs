//! UI-agnostic agent core.
//!
//! Domain types, providers, tools, permissions, sessions, the agent
//! loop, MCP and PTY land in issues #8–#15. Keep this crate free of
//! HTTP and UI dependencies.

#[path = "loop.rs"]
pub mod agent_loop;
pub mod config;
pub mod context_files;
pub mod error;
pub mod mcp;
pub mod paths;
pub mod permissions;
pub mod provider;
pub mod pty;
pub mod session;
pub mod tools;
pub mod types;

pub use agent_loop::{AgentEvent, AgentLoop, EventSink, LoopConfig, LoopOutcome};
pub use config::{Config, McpConfig, McpServerConfig, ModelConfig, PermissionConfig, SystemConfig};
pub use context_files::{discover as discover_instruction_files, InstructionFile};
pub use error::{CoreError, CoreResult};
pub use mcp::{
    connect as connect_mcp, McpClient, McpHttpClient, McpStdioClient, McpTool, McpToolAdapter,
    McpTransport,
};
pub use permissions::{ApprovalRequest, Approver, GateDecision, PermissionGate};
pub use provider::{ChatRequest, ModelProvider, OpenAiCompatibleProvider, ToolSpec};
pub use pty::PtySession;
pub use session::{FileSessionStore, SessionStore, SessionSummary};
pub use tools::{PermissionClass, Tool, ToolCaps, ToolContext, ToolRegistry};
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
