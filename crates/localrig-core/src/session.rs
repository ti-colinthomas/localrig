//! Append-only JSONL session store, one file per session at
//! `<home>/sessions/<SessionId>.jsonl`. See issue #12.

use crate::paths;
use crate::{CoreError, CoreResult, SessionEvent, SessionId};
use serde::Serialize;
use std::future::Future;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::pin::Pin;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SessionSummary {
    pub id: SessionId,
    pub created_at: String,
    pub model: String,
    /// First line of the first user message, for sidebar titles.
    /// `None` for a session with no user message yet.
    pub preview: Option<String>,
    /// Number of recorded user/assistant messages.
    pub message_count: usize,
}

/// Boxed futures (not `async fn`) so the trait is dyn-compatible
/// for `Arc<dyn SessionStore>` in the agent loop.
pub trait SessionStore: Send + Sync {
    fn create(
        &self,
        model: &str,
    ) -> Pin<Box<dyn Future<Output = CoreResult<SessionId>> + Send + '_>>;

    /// Like [`SessionStore::create`], but records the instruction
    /// files discovered for this session in the header (issue #37).
    /// Default: plain [`SessionStore::create`].
    fn create_with_instructions(
        &self,
        model: &str,
        _instruction_files: Vec<String>,
    ) -> Pin<Box<dyn Future<Output = CoreResult<SessionId>> + Send + '_>> {
        self.create(model)
    }
    fn append(
        &self,
        id: SessionId,
        event: &SessionEvent,
    ) -> Pin<Box<dyn Future<Output = CoreResult<()>> + Send + '_>>;
    fn load(
        &self,
        id: SessionId,
    ) -> Pin<Box<dyn Future<Output = CoreResult<Vec<SessionEvent>>> + Send + '_>>;
    fn list(&self) -> Pin<Box<dyn Future<Output = CoreResult<Vec<SessionSummary>>> + Send + '_>>;
    fn delete(&self, id: SessionId) -> Pin<Box<dyn Future<Output = CoreResult<()>> + Send + '_>>;
}

fn path_for(root: &Path, id: &SessionId) -> PathBuf {
    root.join(format!("{id}.jsonl"))
}

pub struct FileSessionStore {
    root: PathBuf,
}

impl FileSessionStore {
    pub fn new() -> CoreResult<Self> {
        Ok(Self {
            root: paths::home().join("sessions"),
        })
    }
}

impl SessionStore for FileSessionStore {
    fn create(
        &self,
        model: &str,
    ) -> Pin<Box<dyn Future<Output = CoreResult<SessionId>> + Send + '_>> {
        self.create_with_instructions(model, Vec::new())
    }

    fn create_with_instructions(
        &self,
        model: &str,
        instruction_files: Vec<String>,
    ) -> Pin<Box<dyn Future<Output = CoreResult<SessionId>> + Send + '_>> {
        let root = self.root.clone();
        let model = model.to_string();
        Box::pin(async move {
            std::fs::create_dir_all(&root).map_err(CoreError::Io)?;
            let id = SessionId::new();
            let header = SessionEvent::Header {
                id: id.clone(),
                created_at: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
                model,
                instruction_files,
            };
            write_line(&path_for(&root, &id), &header)?;
            Ok(id)
        })
    }

    fn append(
        &self,
        id: SessionId,
        event: &SessionEvent,
    ) -> Pin<Box<dyn Future<Output = CoreResult<()>> + Send + '_>> {
        let root = self.root.clone();
        let event = event.clone();
        Box::pin(async move {
            let path = path_for(&root, &id);
            let bytes = std::fs::read(&path)
                .map_err(|_| CoreError::Session(format!("no such session: {id}")))?;
            // Torn-tail recovery: an unterminated last line that does
            // not parse is dropped by truncating back to the last
            // complete line before writing.
            if !bytes.is_empty() && !bytes.ends_with(b"\n") {
                let start = bytes.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
                let tail = &bytes[start..];
                if serde_json::from_slice::<SessionEvent>(tail).is_err() {
                    let file = std::fs::OpenOptions::new()
                        .write(true)
                        .open(&path)
                        .map_err(CoreError::Io)?;
                    file.set_len(start as u64).map_err(CoreError::Io)?;
                } else {
                    // Complete JSON but missing newline: terminate it
                    // so the new event starts on its own line.
                    let mut file = std::fs::OpenOptions::new()
                        .append(true)
                        .open(&path)
                        .map_err(CoreError::Io)?;
                    file.write_all(b"\n").map_err(CoreError::Io)?;
                    file.sync_all().map_err(CoreError::Io)?;
                }
            }
            write_line(&path, &event)
        })
    }

    fn load(
        &self,
        id: SessionId,
    ) -> Pin<Box<dyn Future<Output = CoreResult<Vec<SessionEvent>>> + Send + '_>> {
        let root = self.root.clone();
        Box::pin(async move {
            let path = path_for(&root, &id);
            let bytes = std::fs::read(&path).map_err(|e| match e.kind() {
                std::io::ErrorKind::NotFound => {
                    CoreError::Session(format!("no such session: {id}"))
                }
                _ => CoreError::Io(e),
            })?;
            let text = String::from_utf8_lossy(&bytes);
            let mut events = Vec::new();
            for chunk in text.split_inclusive('\n') {
                let terminated = chunk.ends_with('\n');
                let line = chunk.trim_end_matches('\n');
                match serde_json::from_str::<SessionEvent>(line) {
                    Ok(event) => events.push(event),
                    Err(e) if !terminated => {
                        // Torn tail from a crash: ignore the partial line.
                        let _ = e;
                    }
                    Err(e) => {
                        return Err(CoreError::Session(format!(
                            "corrupt session {id} at line {line:?}: {e}"
                        )));
                    }
                }
            }
            Ok(events)
        })
    }

    fn list(&self) -> Pin<Box<dyn Future<Output = CoreResult<Vec<SessionSummary>>> + Send + '_>> {
        let root = self.root.clone();
        Box::pin(async move {
            let entries = match std::fs::read_dir(&root) {
                Ok(entries) => entries,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
                Err(e) => return Err(CoreError::Io(e)),
            };
            let mut summaries = Vec::new();
            for entry in entries.filter_map(Result::ok) {
                let path = entry.path();
                if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                    continue;
                }
                let Ok(text) = std::fs::read_to_string(&path) else {
                    continue;
                };
                let Some(SessionEvent::Header {
                    id,
                    created_at,
                    model,
                    ..
                }) = text
                    .lines()
                    .next()
                    .and_then(|l| serde_json::from_str(l).ok())
                else {
                    continue;
                };
                let mut preview = None;
                let mut message_count = 0;
                for line in text.lines().skip(1) {
                    if let Ok(SessionEvent::Message(message)) = serde_json::from_str(line) {
                        if matches!(message.role, crate::Role::User | crate::Role::Assistant) {
                            message_count += 1;
                        }
                        if preview.is_none() && message.role == crate::Role::User {
                            preview = message.content.lines().next().map(|l| l.to_string());
                        }
                    }
                }
                summaries.push(SessionSummary {
                    id,
                    created_at,
                    model,
                    preview,
                    message_count,
                });
            }
            summaries.sort_by(|a, b| {
                b.created_at
                    .cmp(&a.created_at)
                    .then_with(|| a.id.to_string().cmp(&b.id.to_string()))
            });
            Ok(summaries)
        })
    }

    fn delete(&self, id: SessionId) -> Pin<Box<dyn Future<Output = CoreResult<()>> + Send + '_>> {
        let path = path_for(&self.root, &id);
        Box::pin(async move {
            let result = match std::fs::remove_file(&path) {
                Ok(()) => Ok(()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(e) => Err(CoreError::Io(e)),
            };
            // Spill files live until session delete (issue #36).
            // Best effort: a spill cleanup failure must not
            // resurrect or mask the session delete.
            let _ = std::fs::remove_dir_all(paths::home().join("spill").join(id.to_string()));
            result
        })
    }
}

fn write_line(path: &Path, event: &SessionEvent) -> CoreResult<()> {
    let mut line = serde_json::to_string(event).map_err(CoreError::Json)?;
    line.push('\n');
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(CoreError::Io)?;
    file.write_all(line.as_bytes()).map_err(CoreError::Io)?;
    file.sync_all().map_err(CoreError::Io)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::ENV_LOCK;
    use crate::{Message, Role, ToolCall, ToolOutput, Usage};

    // Tests only: the env lock must span the awaited closure.
    #[allow(clippy::await_holding_lock)]
    async fn with_home<F, Fut>(dir: &tempfile::TempDir, f: F) -> Fut::Output
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future,
    {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let saved = std::env::var("LOCALRIG_HOME").ok();
        std::env::set_var("LOCALRIG_HOME", dir.path());
        let result = f().await;
        match saved {
            Some(v) => std::env::set_var("LOCALRIG_HOME", v),
            None => std::env::remove_var("LOCALRIG_HOME"),
        }
        result
    }

    #[tokio::test]
    async fn round_trip_create_append_load_list() {
        let dir = tempfile::tempdir().unwrap();
        let appended = vec![
            SessionEvent::Message(Message {
                role: Role::User,
                content: "hello".to_string(),
                tool_calls: vec![],
                tool_call_id: None,
                name: None,
            }),
            SessionEvent::ToolCall(ToolCall {
                id: "c1".to_string(),
                name: "read_file".to_string(),
                arguments: serde_json::json!({"path": "a.txt"}),
            }),
            SessionEvent::ToolResult {
                call_id: "c1".to_string(),
                output: ToolOutput {
                    content: "body".to_string(),
                    is_error: false,
                },
            },
            SessionEvent::Usage(Usage {
                prompt_tokens: 5,
                completion_tokens: 6,
            }),
            SessionEvent::Error {
                message: "boom".to_string(),
            },
        ];
        let (id, loaded, summaries) = with_home(&dir, async || {
            let store = FileSessionStore::new().unwrap();
            let id = store.create("test-model").await.unwrap();
            for event in &appended {
                store.append(id.clone(), event).await.unwrap();
            }
            let loaded = store.load(id.clone()).await.unwrap();
            let summaries = store.list().await.unwrap();
            (id, loaded, summaries)
        })
        .await;
        assert_eq!(loaded.len(), appended.len() + 1);
        assert!(matches!(
            &loaded[0],
            SessionEvent::Header { id: header_id, model, created_at, .. }
                if header_id == &id && model == "test-model" && !created_at.is_empty()
        ));
        assert_eq!(loaded[1..], appended[..]);
        assert_eq!(summaries.len(), 1);
        assert_eq!(summaries[0].id, id);
        assert_eq!(summaries[0].model, "test-model");
    }

    #[tokio::test]
    async fn list_reports_preview_and_message_count_and_delete_removes() {
        let dir = tempfile::tempdir().unwrap();
        let (_id, summaries) = with_home(&dir, async || {
            let store = FileSessionStore::new().unwrap();
            let id = store.create("m").await.unwrap();
            store
                .append(
                    id.clone(),
                    &SessionEvent::Message(Message {
                        role: Role::User,
                        content: "fix the flaky test\nsecond line".into(),
                        tool_calls: vec![],
                        tool_call_id: None,
                        name: None,
                    }),
                )
                .await
                .unwrap();
            store
                .append(
                    id.clone(),
                    &SessionEvent::Message(Message {
                        role: Role::Assistant,
                        content: "on it".into(),
                        tool_calls: vec![],
                        tool_call_id: None,
                        name: None,
                    }),
                )
                .await
                .unwrap();
            let summaries = store.list().await.unwrap();
            (id, summaries)
        })
        .await;
        assert_eq!(summaries.len(), 1);
        assert_eq!(summaries[0].preview.as_deref(), Some("fix the flaky test"));
        assert_eq!(summaries[0].message_count, 2);

        let dir = tempfile::tempdir().unwrap();
        with_home(&dir, async || {
            let store = FileSessionStore::new().unwrap();
            let id = store.create("m").await.unwrap();
            store.delete(id.clone()).await.unwrap();
            store.delete(id).await.unwrap(); // idempotent
            assert!(store.list().await.unwrap().is_empty());
        })
        .await;
    }

    #[tokio::test]
    async fn delete_removes_spill_files() {
        let dir = tempfile::tempdir().unwrap();
        let spill = dir.path().join("spill");
        with_home(&dir, async || {
            let store = FileSessionStore::new().unwrap();
            let id = store.create("m").await.unwrap();
            std::fs::create_dir_all(spill.join(id.to_string())).unwrap();
            std::fs::write(spill.join(id.to_string()).join("1.txt"), "full output").unwrap();
            store.delete(id.clone()).await.unwrap();
            assert!(!spill.join(id.to_string()).exists());
        })
        .await;
    }

    #[tokio::test]
    async fn torn_tail_ignored_then_truncated_on_append() {
        let dir = tempfile::tempdir().unwrap();
        let message = SessionEvent::Message(Message {
            role: Role::User,
            content: "first".to_string(),
            tool_calls: vec![],
            tool_call_id: None,
            name: None,
        });
        let second = SessionEvent::Message(Message {
            role: Role::Assistant,
            content: "second".to_string(),
            tool_calls: vec![],
            tool_call_id: None,
            name: None,
        });
        let (id, path) = with_home(&dir, async || {
            let store = FileSessionStore::new().unwrap();
            let id = store.create("m").await.unwrap();
            store.append(id.clone(), &message).await.unwrap();
            let path = dir.path().join("sessions").join(format!("{id}.jsonl"));
            (id, path)
        })
        .await;
        // Simulate a crash mid-write: partial JSON, no newline.
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        file.write_all(b"{\"message\":{\"role\":\"user\",\"content\":\"par")
            .unwrap();
        drop(file);

        with_home(&dir, async || {
            let store = FileSessionStore::new().unwrap();
            let loaded = store.load(id.clone()).await.unwrap();
            assert_eq!(loaded.len(), 2, "header + first message only");
            store.append(id.clone(), &second).await.unwrap();
            let loaded = store.load(id.clone()).await.unwrap();
            assert_eq!(loaded.len(), 3);
            assert_eq!(loaded[2], second);
            let raw = std::fs::read_to_string(&path).unwrap();
            assert!(raw.ends_with('\n'));
        })
        .await;
    }

    #[tokio::test]
    async fn missing_session_errors_and_empty_list_is_ok() {
        let dir = tempfile::tempdir().unwrap();
        with_home(&dir, async || {
            let store = FileSessionStore::new().unwrap();
            let result = store.load(SessionId::new()).await;
            assert!(
                matches!(result, Err(CoreError::Session(_))),
                "got {result:?}"
            );
            let summaries = store.list().await.unwrap();
            assert!(summaries.is_empty());
        })
        .await;
    }
}
