//! UI-agnostic agent core.
//!
//! Scaffold only: domain types, providers, tools, permissions, sessions,
//! the agent loop, MCP and PTY land in issues #8–#15. Keep this crate free
//! of HTTP and UI dependencies.

/// Crate version, mirrored from the workspace manifest.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

#[cfg(test)]
mod tests {
    #[test]
    fn version_is_non_empty() {
        assert!(!super::VERSION.is_empty());
    }
}
