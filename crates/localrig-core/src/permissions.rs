//! Permission gate: allowlist/denylist decisions plus the
//! approval-request shape the server answers over WebSocket.
//! See issue #11.

use crate::config::PermissionConfig;
use crate::{CoreResult, SessionId, ToolCall};
use serde::Serialize;
use std::collections::HashSet;
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GateDecision {
    Allow,
    Ask,
    Deny,
}

/// Exact-name allow/deny lists. Deny is checked first; anything
/// unlisted needs approval. [`crate::PermissionClass`] never
/// influences a decision — read-only tools are not auto-approved
/// unless explicitly allowed.
#[derive(Debug, Default, Clone)]
pub struct PermissionGate {
    allow: HashSet<String>,
    deny: HashSet<String>,
}

impl PermissionGate {
    pub fn from_config(config: &PermissionConfig) -> Self {
        Self {
            allow: config.allow.iter().cloned().collect(),
            deny: config.deny.iter().cloned().collect(),
        }
    }

    pub fn decide(&self, tool_name: &str) -> GateDecision {
        if self.deny.contains(tool_name) {
            GateDecision::Deny
        } else if self.allow.contains(tool_name) {
            GateDecision::Allow
        } else {
            GateDecision::Ask
        }
    }
}

/// One approval prompt for a gated tool call.
#[derive(Debug, Clone, Serialize)]
pub struct ApprovalRequest {
    pub id: Uuid,
    pub session_id: SessionId,
    pub tool_call: ToolCall,
}

/// Answers approval prompts. Implemented by the server over
/// WebSocket in a later issue; core tests use a recording fake.
#[allow(async_fn_in_trait)]
pub trait Approver: Send + Sync {
    async fn approve(&self, req: ApprovalRequest) -> CoreResult<bool>;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gate(allow: &[&str], deny: &[&str]) -> PermissionGate {
        PermissionGate::from_config(&PermissionConfig {
            allow: allow.iter().map(|s| s.to_string()).collect(),
            deny: deny.iter().map(|s| s.to_string()).collect(),
        })
    }

    #[test]
    fn decide_truth_table() {
        // Deny beats allow when a name is in both.
        assert_eq!(
            gate(&["read_file"], &["read_file"]).decide("read_file"),
            GateDecision::Deny
        );
        // Explicit allow.
        assert_eq!(
            gate(&["read_file"], &[]).decide("read_file"),
            GateDecision::Allow
        );
        // Explicit deny.
        assert_eq!(
            gate(&[], &["run_command"]).decide("run_command"),
            GateDecision::Deny
        );
        // Unlisted: ask, even for read-only names.
        assert_eq!(gate(&["grep"], &[]).decide("read_file"), GateDecision::Ask);
        // Namespaced MCP names are matched exactly.
        assert_eq!(
            gate(&["mcp__fs__read_file"], &[]).decide("mcp__fs__read_file"),
            GateDecision::Allow
        );
        assert_eq!(
            gate(&["mcp__fs__read_file"], &[]).decide("read_file"),
            GateDecision::Ask
        );
        // Empty config: ask for everything.
        let empty = gate(&[], &[]);
        for name in ["read_file", "grep", "run_command", "anything"] {
            assert_eq!(empty.decide(name), GateDecision::Ask, "{name}");
        }
    }
}
