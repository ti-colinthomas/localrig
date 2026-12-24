//! Core domain types. No I/O, no HTTP, no UI types.
//!
//! Serializes to the JSON shapes the model providers and the JSONL
//! session store exchange; see issue #8.

use serde::de::Error as _;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Who produced a [`Message`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    System,
    User,
    Assistant,
    Tool,
}

/// One conversation turn. `tool_calls` holds the calls an assistant
/// message requested; `tool_call_id`/`name` identify the tool that
/// produced a `Tool` message.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Message {
    pub role: Role,
    pub content: String,
    #[serde(default)]
    pub tool_calls: Vec<ToolCall>,
    #[serde(default)]
    pub tool_call_id: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
}

/// A single tool invocation requested by the model.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: serde_json::Value,
}

/// Result of executing a [`ToolCall`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolOutput {
    pub content: String,
    pub is_error: bool,
}

/// Token counts reported by a provider for one completion.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
}

/// Incremental event from a streaming model provider.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StreamEvent {
    TextDelta(String),
    /// Model thinking, when the server streams `reasoning_content`.
    /// Displayed by the UI but never persisted as assistant text.
    ReasoningDelta(String),
    ToolCall(ToolCall),
    Usage(Usage),
    Done,
}

/// Stable identifier for a session. The inner value is a UUIDv4 in
/// simple (32-hex, no hyphens) form.
///
/// Deserialization validates that shape: ids are joined into a
/// filesystem path by the session store, so an unvalidated string
/// (e.g. `../../other/file`) would be a path traversal. The only
/// constructors are [`SessionId::new`] and this validated
/// deserializer, so every `SessionId` in the system is 32 hex chars.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
pub struct SessionId(String);

impl<'de> Deserialize<'de> for SessionId {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        if value.len() == 32 && value.bytes().all(|b| b.is_ascii_hexdigit()) {
            Ok(SessionId(value))
        } else {
            Err(D::Error::custom(
                "invalid session id: expected 32 hex characters",
            ))
        }
    }
}

impl SessionId {
    /// Mint a fresh, unique session id.
    pub fn new() -> Self {
        SessionId(Uuid::new_v4().simple().to_string())
    }
}

impl Default for SessionId {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Display for SessionId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// One line of a session's JSONL record (written by issue #12).
/// `created_at` is an RFC 3339 UTC timestamp string.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionEvent {
    Header {
        id: SessionId,
        created_at: String,
        model: String,
        /// Instruction files discovered at session creation
        /// (issue #37). Empty for sessions created before the
        /// field existed; the injected set is also recoverable
        /// from the recorded system message.
        #[serde(default)]
        instruction_files: Vec<String>,
    },
    Message(Message),
    ToolCall(ToolCall),
    ToolResult {
        call_id: String,
        output: ToolOutput,
    },
    Usage(Usage),
    Error {
        message: String,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    fn round_trip<T>(value: &T)
    where
        T: Serialize + for<'de> Deserialize<'de> + PartialEq + std::fmt::Debug,
    {
        let json = serde_json::to_string(value).unwrap();
        let back: T = serde_json::from_str(&json).unwrap();
        assert_eq!(&back, value, "round-trip failed for {json}");
    }

    fn sample_call() -> ToolCall {
        ToolCall {
            id: "call-1".to_string(),
            name: "read_file".to_string(),
            arguments: serde_json::json!({"path": "src/main.rs"}),
        }
    }

    fn sample_message() -> Message {
        Message {
            role: Role::Assistant,
            content: "reading the file".to_string(),
            tool_calls: vec![sample_call()],
            tool_call_id: None,
            name: None,
        }
    }

    #[test]
    fn role_round_trips_all_variants() {
        for role in [Role::System, Role::User, Role::Assistant, Role::Tool] {
            round_trip(&role);
        }
        assert_eq!(serde_json::to_string(&Role::User).unwrap(), "\"user\"");
    }

    #[test]
    fn message_round_trips_full_and_minimal() {
        round_trip(&sample_message());
        round_trip(&Message {
            role: Role::User,
            content: "hi".to_string(),
            tool_calls: vec![],
            tool_call_id: None,
            name: None,
        });
        // Optional fields may be omitted on the wire.
        let minimal: Message = serde_json::from_str(r#"{"role":"user","content":"hi"}"#).unwrap();
        assert_eq!(minimal.tool_calls, Vec::<ToolCall>::new());
        assert_eq!(minimal.tool_call_id, None);
        assert_eq!(minimal.name, None);
    }

    #[test]
    fn tool_call_and_output_round_trip() {
        round_trip(&sample_call());
        round_trip(&ToolOutput {
            content: "ok".to_string(),
            is_error: false,
        });
        round_trip(&ToolOutput {
            content: "boom".to_string(),
            is_error: true,
        });
    }

    #[test]
    fn usage_round_trips() {
        round_trip(&Usage {
            prompt_tokens: 11,
            completion_tokens: 7,
        });
    }

    #[test]
    fn stream_event_round_trips_all_variants() {
        round_trip(&StreamEvent::TextDelta("hello".to_string()));
        round_trip(&StreamEvent::ToolCall(sample_call()));
        round_trip(&StreamEvent::Usage(Usage {
            prompt_tokens: 1,
            completion_tokens: 2,
        }));
        round_trip(&StreamEvent::Done);
    }

    #[test]
    fn session_id_new_is_unique_32_hex() {
        let a = SessionId::new();
        let b = SessionId::new();
        assert_ne!(a, b);
        assert_eq!(a.to_string().len(), 32);
        assert!(
            a.to_string().chars().all(|c| c.is_ascii_hexdigit()),
            "not hex: {a}"
        );
        round_trip(&a);
    }

    #[test]
    fn session_id_deserialization_rejects_traversal_and_malformed() {
        for bad in [
            "../../other/file",
            "../secret",
            "abc",
            "g".repeat(32).as_str(),
            "01234567-89ab-cdef-0123-456789abcdef",
            "",
            "a".repeat(31).as_str(),
            "a".repeat(33).as_str(),
        ] {
            assert!(
                serde_json::from_str::<SessionId>(&format!("\"{bad}\"")).is_err(),
                "accepted malformed id: {bad:?}"
            );
        }
        assert!(serde_json::from_str::<SessionId>("\"0123456789abcdef0123456789abcdef\"").is_ok());
    }

    #[test]
    fn session_event_round_trips_all_variants() {
        round_trip(&SessionEvent::Header {
            id: SessionId::new(),
            created_at: "2026-12-23T15:00:00Z".to_string(),
            model: "llama3.1:8b".to_string(),
            instruction_files: vec!["/repo/AGENTS.md".to_string()],
        });
        // Pre-#37 headers without the field still deserialize.
        let old: SessionEvent = serde_json::from_str(
            r#"{"header":{"id":"0123456789abcdef0123456789abcdef","created_at":"2026-12-23T15:00:00Z","model":"m"}}"#,
        )
        .unwrap();
        assert!(matches!(
            old,
            SessionEvent::Header { instruction_files, .. } if instruction_files.is_empty()
        ));
        round_trip(&SessionEvent::Message(sample_message()));
        round_trip(&SessionEvent::ToolCall(sample_call()));
        round_trip(&SessionEvent::ToolResult {
            call_id: "call-1".to_string(),
            output: ToolOutput {
                content: "file contents".to_string(),
                is_error: false,
            },
        });
        round_trip(&SessionEvent::Usage(Usage {
            prompt_tokens: 3,
            completion_tokens: 4,
        }));
        round_trip(&SessionEvent::Error {
            message: "provider timeout".to_string(),
        });
    }
}
