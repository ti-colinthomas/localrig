//! The agent loop: stream a provider turn, gate and execute any
//! tool calls, record the conversation, repeat until the model is
//! done, turns run out, or the caller cancels. UI-agnostic — the
//! server implements [`EventSink`] over WebSocket. See issue #13.

use crate::tools::ToolContext;
use crate::{
    ApprovalRequest, Approver, ChatRequest, CoreError, CoreResult, GateDecision, Message,
    ModelProvider, PermissionGate, Role, SessionEvent, SessionId, SessionStore, StreamEvent,
    ToolCall, ToolOutput, ToolRegistry, Usage,
};
use futures_util::StreamExt;
use serde::Serialize;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentEvent {
    TextDelta(String),
    ToolCallStarted(ToolCall),
    ApprovalRequested(ApprovalRequest),
    ToolCallDenied(ToolCall),
    ToolResult(ToolOutput),
    Usage(Usage),
    Done,
    Error(CoreError),
}

pub trait EventSink: Send + Sync {
    fn on_event(&self, event: AgentEvent);
}

#[derive(Debug, Clone)]
pub struct LoopConfig {
    pub model: String,
    pub max_turns: usize,
    pub workspace_root: PathBuf,
    pub tool_timeout: Duration,
}

impl Default for LoopConfig {
    fn default() -> Self {
        Self {
            model: String::new(),
            max_turns: 25,
            workspace_root: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            tool_timeout: Duration::from_secs(60),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LoopOutcome {
    pub turns: usize,
    pub usage: Usage,
}

pub struct AgentLoop<P: ModelProvider, A: Approver> {
    provider: P,
    tools: ToolRegistry,
    gate: PermissionGate,
    approver: A,
    session: Option<Arc<dyn SessionStore>>,
    config: LoopConfig,
}

impl<P: ModelProvider, A: Approver> AgentLoop<P, A> {
    pub fn new(
        provider: P,
        tools: ToolRegistry,
        gate: PermissionGate,
        approver: A,
        config: LoopConfig,
    ) -> Self {
        Self {
            provider,
            tools,
            gate,
            approver,
            session: None,
            config,
        }
    }

    pub fn with_session(mut self, session: Arc<dyn SessionStore>) -> Self {
        self.session = Some(session);
        self
    }

    async fn record(&self, session_id: &SessionId, event: &SessionEvent) -> CoreResult<()> {
        if let Some(store) = &self.session {
            store.append(session_id.clone(), event).await?;
        }
        Ok(())
    }

    pub async fn run(
        &self,
        session_id: SessionId,
        prompt: &str,
        sink: &dyn EventSink,
        cancel: &CancellationToken,
    ) -> CoreResult<LoopOutcome> {
        // Resume from the session store when present: a fresh `run`
        // per user message must not forget earlier turns. Tool results
        // are recorded as `ToolResult` events, not messages, so they
        // are rebuilt as `Tool` messages (name from the call map).
        let mut history: Vec<Message> = Vec::new();
        if let Some(store) = &self.session {
            let events = store.load(session_id.clone()).await?;
            let mut call_names: HashMap<String, String> = HashMap::new();
            for event in &events {
                match event {
                    SessionEvent::ToolCall(call) => {
                        call_names.insert(call.id.clone(), call.name.clone());
                    }
                    SessionEvent::Message(message) => {
                        for call in &message.tool_calls {
                            call_names.insert(call.id.clone(), call.name.clone());
                        }
                    }
                    _ => {}
                }
            }
            for event in events {
                match event {
                    SessionEvent::Message(message) => history.push(message),
                    SessionEvent::ToolResult { call_id, output } => history.push(Message {
                        role: Role::Tool,
                        content: output.content,
                        tool_calls: vec![],
                        tool_call_id: Some(call_id.clone()),
                        name: call_names.get(&call_id).cloned(),
                    }),
                    _ => {}
                }
            }
        }
        history.push(Message {
            role: Role::User,
            content: prompt.to_string(),
            tool_calls: vec![],
            tool_call_id: None,
            name: None,
        });
        self.record(
            &session_id,
            &SessionEvent::Message(history[history.len() - 1].clone()),
        )
        .await?;
        let mut turns = 0;
        let mut total_usage = Usage {
            prompt_tokens: 0,
            completion_tokens: 0,
        };

        loop {
            if cancel.is_cancelled() {
                return Ok(LoopOutcome {
                    turns,
                    usage: total_usage,
                });
            }
            if turns >= self.config.max_turns {
                let message = "max turns exceeded";
                sink.on_event(AgentEvent::Error(CoreError::Tool(message.to_string())));
                return Err(CoreError::Tool(message.to_string()));
            }
            turns += 1;
            let request = ChatRequest {
                model: self.config.model.clone(),
                messages: history.clone(),
                tools: self.tools.specs(),
            };
            let mut stream = match self.provider.chat(request).await {
                Ok(stream) => stream,
                Err(e) => {
                    sink.on_event(AgentEvent::Error(CoreError::Provider(e.to_string())));
                    return Err(e);
                }
            };
            let mut text = String::new();
            let mut pending: Vec<ToolCall> = Vec::new();
            while let Some(item) = stream.next().await {
                match item {
                    Ok(StreamEvent::TextDelta(delta)) => {
                        text.push_str(&delta);
                        sink.on_event(AgentEvent::TextDelta(delta));
                    }
                    Ok(StreamEvent::ToolCall(call)) => pending.push(call),
                    Ok(StreamEvent::Usage(usage)) => {
                        total_usage.prompt_tokens += usage.prompt_tokens;
                        total_usage.completion_tokens += usage.completion_tokens;
                        sink.on_event(AgentEvent::Usage(usage));
                        self.record(&session_id, &SessionEvent::Usage(usage))
                            .await?;
                    }
                    Ok(StreamEvent::Done) => break,
                    Err(e) => {
                        sink.on_event(AgentEvent::Error(CoreError::Provider(e.to_string())));
                        return Err(e);
                    }
                }
            }
            if !text.is_empty() || !pending.is_empty() {
                let assistant = Message {
                    role: Role::Assistant,
                    content: text,
                    tool_calls: pending.clone(),
                    tool_call_id: None,
                    name: None,
                };
                history.push(assistant.clone());
                self.record(&session_id, &SessionEvent::Message(assistant))
                    .await?;
            }
            if pending.is_empty() {
                sink.on_event(AgentEvent::Done);
                return Ok(LoopOutcome {
                    turns,
                    usage: total_usage,
                });
            }
            for call in &pending {
                let output = self.execute(session_id.clone(), call, sink).await?;
                history.push(Message {
                    role: Role::Tool,
                    content: output.content,
                    tool_calls: vec![],
                    tool_call_id: Some(call.id.clone()),
                    name: Some(call.name.clone()),
                });
            }
        }
    }

    /// Gate, maybe ask, run one tool call; always returns a
    /// [`ToolOutput`] (denials and errors become `is_error` results
    /// so the loop can continue).
    async fn execute(
        &self,
        session_id: SessionId,
        call: &ToolCall,
        sink: &dyn EventSink,
    ) -> CoreResult<ToolOutput> {
        sink.on_event(AgentEvent::ToolCallStarted(call.clone()));
        self.record(&session_id, &SessionEvent::ToolCall(call.clone()))
            .await?;
        let output = match self.gate.decide(&call.name) {
            GateDecision::Allow => self.run_tool(call).await,
            GateDecision::Deny => self.deny(call, sink),
            GateDecision::Ask => {
                let request = ApprovalRequest {
                    id: Uuid::new_v4(),
                    session_id: session_id.clone(),
                    tool_call: call.clone(),
                };
                sink.on_event(AgentEvent::ApprovalRequested(request.clone()));
                match self.approver.approve(request).await {
                    Ok(true) => self.run_tool(call).await,
                    Ok(false) => self.deny(call, sink),
                    Err(e) => {
                        sink.on_event(AgentEvent::ToolCallDenied(call.clone()));
                        ToolOutput {
                            content: format!("approval error: {e}"),
                            is_error: true,
                        }
                    }
                }
            }
        };
        sink.on_event(AgentEvent::ToolResult(output.clone()));
        self.record(
            &session_id,
            &SessionEvent::ToolResult {
                call_id: call.id.clone(),
                output: output.clone(),
            },
        )
        .await?;
        Ok(output)
    }

    fn deny(&self, call: &ToolCall, sink: &dyn EventSink) -> ToolOutput {
        sink.on_event(AgentEvent::ToolCallDenied(call.clone()));
        ToolOutput {
            content: serde_json::json!({ "error": "denied by user" }).to_string(),
            is_error: true,
        }
    }

    async fn run_tool(&self, call: &ToolCall) -> ToolOutput {
        let Some(tool) = self.tools.get(&call.name) else {
            return ToolOutput {
                content: serde_json::json!({ "error": format!("unknown tool: {}", call.name) })
                    .to_string(),
                is_error: true,
            };
        };
        let ctx = ToolContext {
            workspace_root: self.config.workspace_root.clone(),
            timeout: self.config.tool_timeout,
        };
        match tokio::time::timeout(ctx.timeout, tool.call(call.arguments.clone(), &ctx)).await {
            Ok(Ok(output)) => output,
            Ok(Err(e)) => ToolOutput {
                content: e.to_string(),
                is_error: true,
            },
            Err(_) => ToolOutput {
                content: "tool timed out".to_string(),
                is_error: true,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::PermissionConfig;
    use crate::paths::ENV_LOCK;
    use crate::session::FileSessionStore;
    use crate::tools::{PermissionClass, Tool};
    use futures_util::stream::Stream;
    use std::collections::VecDeque;
    use std::pin::Pin;
    use std::sync::Mutex;

    struct FakeProvider {
        scripts: Mutex<VecDeque<Vec<StreamEvent>>>,
        requests: Mutex<Vec<ChatRequest>>,
    }

    impl FakeProvider {
        fn new(scripts: Vec<Vec<StreamEvent>>) -> Self {
            Self {
                scripts: Mutex::new(scripts.into_iter().collect()),
                requests: Mutex::new(Vec::new()),
            }
        }
    }

    impl ModelProvider for FakeProvider {
        fn name(&self) -> &str {
            "fake"
        }

        fn chat(
            &self,
            req: ChatRequest,
        ) -> impl std::future::Future<
            Output = CoreResult<Pin<Box<dyn Stream<Item = CoreResult<StreamEvent>> + Send>>>,
        > + Send {
            let events = self.scripts.lock().unwrap().pop_front().unwrap_or_default();
            self.requests.lock().unwrap().push(req);
            async move {
                let stream: Pin<Box<dyn Stream<Item = CoreResult<StreamEvent>> + Send>> =
                    Box::pin(futures_util::stream::iter(events.into_iter().map(Ok)));
                Ok(stream)
            }
        }
    }

    struct EchoTool;

    impl Tool for EchoTool {
        fn name(&self) -> &str {
            "echo"
        }
        fn description(&self) -> &str {
            "echoes the text argument"
        }
        fn permission(&self) -> PermissionClass {
            PermissionClass::ReadOnly
        }
        fn json_schema(&self) -> serde_json::Value {
            serde_json::json!({ "type": "object", "properties": { "text": { "type": "string" } } })
        }
        fn call<'a>(
            &'a self,
            args: serde_json::Value,
            _ctx: &'a ToolContext,
        ) -> Pin<Box<dyn std::future::Future<Output = CoreResult<ToolOutput>> + Send + 'a>>
        {
            Box::pin(async move {
                Ok(ToolOutput {
                    content: args
                        .get("text")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string(),
                    is_error: false,
                })
            })
        }
    }

    struct RecordingSink {
        events: Mutex<Vec<String>>,
    }

    impl RecordingSink {
        fn new() -> Self {
            Self {
                events: Mutex::new(Vec::new()),
            }
        }
        fn rendered(&self) -> Vec<String> {
            self.events.lock().unwrap().clone()
        }
    }

    impl EventSink for RecordingSink {
        fn on_event(&self, event: AgentEvent) {
            self.events.lock().unwrap().push(format!("{event:?}"));
        }
    }

    struct FakeApprover {
        answers: Mutex<VecDeque<bool>>,
        calls: Mutex<usize>,
    }

    impl FakeApprover {
        fn new(answers: Vec<bool>) -> Self {
            Self {
                answers: Mutex::new(answers.into_iter().collect()),
                calls: Mutex::new(0),
            }
        }
    }

    impl Approver for FakeApprover {
        async fn approve(&self, _req: ApprovalRequest) -> CoreResult<bool> {
            *self.calls.lock().unwrap() += 1;
            Ok(self.answers.lock().unwrap().pop_front().unwrap_or(false))
        }
    }

    fn call(id: &str, text: &str) -> ToolCall {
        ToolCall {
            id: id.to_string(),
            name: "echo".to_string(),
            arguments: serde_json::json!({ "text": text }),
        }
    }

    fn loop_with(
        provider: FakeProvider,
        approver: FakeApprover,
        allow: &[&str],
        deny: &[&str],
    ) -> AgentLoop<FakeProvider, FakeApprover> {
        let mut tools = ToolRegistry::new();
        tools.register(Arc::new(EchoTool));
        let gate = PermissionGate::from_config(&PermissionConfig {
            allow: allow.iter().map(|s| s.to_string()).collect(),
            deny: deny.iter().map(|s| s.to_string()).collect(),
        });
        AgentLoop::new(
            provider,
            tools,
            gate,
            approver,
            LoopConfig {
                model: "fake-model".to_string(),
                ..Default::default()
            },
        )
    }

    // ENV_LOCK must span the awaits so the temp home stays put.
    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn second_run_resumes_prior_history_and_tool_results() {
        let dir = tempfile::tempdir().unwrap();
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let saved = std::env::var("LOCALRIG_HOME").ok();
        std::env::set_var("LOCALRIG_HOME", dir.path());
        let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new().unwrap());
        let id = store.create("fake-model").await.unwrap();
        let agent = loop_with(
            FakeProvider::new(vec![
                vec![StreamEvent::ToolCall(call("c1", "ping")), StreamEvent::Done],
                vec![StreamEvent::TextDelta("pong".into()), StreamEvent::Done],
                vec![StreamEvent::TextDelta("second".into()), StreamEvent::Done],
            ]),
            FakeApprover::new(vec![]),
            &["echo"],
            &[],
        )
        .with_session(store.clone());
        agent
            .run(
                id.clone(),
                "echo ping",
                &RecordingSink::new(),
                &CancellationToken::new(),
            )
            .await
            .unwrap();
        agent
            .run(
                id,
                "second prompt",
                &RecordingSink::new(),
                &CancellationToken::new(),
            )
            .await
            .unwrap();
        let requests = agent.provider.requests.lock().unwrap();
        let second = requests.last().unwrap();
        assert_eq!(second.messages.first().unwrap().content, "echo ping");
        assert!(second.messages.iter().any(|m| m.role == Role::Tool
            && m.tool_call_id.as_deref() == Some("c1")
            && m.name.as_deref() == Some("echo")));
        assert_eq!(second.messages.last().unwrap().content, "second prompt");
        match saved {
            Some(v) => std::env::set_var("LOCALRIG_HOME", v),
            None => std::env::remove_var("LOCALRIG_HOME"),
        }
    }

    #[tokio::test]
    async fn plain_text_turn_ends_with_done() {
        let agent = loop_with(
            FakeProvider::new(vec![vec![
                StreamEvent::TextDelta("hi".into()),
                StreamEvent::TextDelta(" there".into()),
                StreamEvent::Usage(Usage {
                    prompt_tokens: 2,
                    completion_tokens: 3,
                }),
                StreamEvent::Done,
            ]]),
            FakeApprover::new(vec![]),
            &[],
            &[],
        );
        let sink = RecordingSink::new();
        let outcome = agent
            .run(SessionId::new(), "hello", &sink, &CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(outcome.turns, 1);
        assert_eq!(outcome.usage.completion_tokens, 3);
        let events = sink.rendered();
        assert!(events.iter().any(|e| e.contains("TextDelta(\"hi\")")));
        assert_eq!(events.last().unwrap(), "Done");
    }

    #[tokio::test]
    async fn tool_call_turn_feeds_result_into_second_request() {
        let provider = FakeProvider::new(vec![
            vec![StreamEvent::ToolCall(call("c1", "ping")), StreamEvent::Done],
            vec![StreamEvent::TextDelta("pong".into()), StreamEvent::Done],
        ]);
        let agent = loop_with(provider, FakeApprover::new(vec![]), &["echo"], &[]);
        let sink = RecordingSink::new();
        let outcome = agent
            .run(
                SessionId::new(),
                "echo ping",
                &sink,
                &CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(outcome.turns, 2);
        let second = &agent.provider.requests.lock().unwrap()[1];
        assert!(second.messages.iter().any(|m| m.role == Role::Tool
            && m.content == "ping"
            && m.tool_call_id.as_deref() == Some("c1")));
        let events = sink.rendered();
        assert!(events.iter().any(|e| e.contains("ToolCallStarted")));
        assert!(events.iter().any(|e| e.contains("ToolResult")));
        assert_eq!(events.last().unwrap(), "Done");
    }

    #[tokio::test]
    async fn allowlisted_tool_never_asks_approver() {
        let agent = loop_with(
            FakeProvider::new(vec![
                vec![StreamEvent::ToolCall(call("c1", "x")), StreamEvent::Done],
                vec![StreamEvent::Done],
            ]),
            FakeApprover::new(vec![]),
            &["echo"],
            &[],
        );
        agent
            .run(
                SessionId::new(),
                "go",
                &RecordingSink::new(),
                &CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(*agent.approver.calls.lock().unwrap(), 0);
    }

    #[tokio::test]
    async fn unlisted_tool_asks_and_runs_on_approve() {
        let agent = loop_with(
            FakeProvider::new(vec![
                vec![StreamEvent::ToolCall(call("c1", "x")), StreamEvent::Done],
                vec![StreamEvent::Done],
            ]),
            FakeApprover::new(vec![true]),
            &[],
            &[],
        );
        let sink = RecordingSink::new();
        agent
            .run(SessionId::new(), "go", &sink, &CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(*agent.approver.calls.lock().unwrap(), 1);
        assert!(sink
            .rendered()
            .iter()
            .any(|e| e.contains("ApprovalRequested")));
        assert!(sink
            .rendered()
            .iter()
            .any(|e| e.contains("ToolResult(ToolOutput { content: \"x\"")));
    }

    #[tokio::test]
    async fn denied_approval_feeds_is_error_result() {
        let agent = loop_with(
            FakeProvider::new(vec![
                vec![StreamEvent::ToolCall(call("c1", "x")), StreamEvent::Done],
                vec![StreamEvent::Done],
            ]),
            FakeApprover::new(vec![false]),
            &[],
            &[],
        );
        let sink = RecordingSink::new();
        agent
            .run(SessionId::new(), "go", &sink, &CancellationToken::new())
            .await
            .unwrap();
        assert!(sink.rendered().iter().any(|e| e.contains("ToolCallDenied")));
        let second = &agent.provider.requests.lock().unwrap()[1];
        assert!(second
            .messages
            .iter()
            .any(|m| m.role == Role::Tool && m.content.contains("denied by user")));
    }

    #[tokio::test]
    async fn deny_listed_tool_never_asks() {
        let agent = loop_with(
            FakeProvider::new(vec![
                vec![StreamEvent::ToolCall(call("c1", "x")), StreamEvent::Done],
                vec![StreamEvent::Done],
            ]),
            FakeApprover::new(vec![]),
            &[],
            &["echo"],
        );
        agent
            .run(
                SessionId::new(),
                "go",
                &RecordingSink::new(),
                &CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(*agent.approver.calls.lock().unwrap(), 0);
    }

    #[tokio::test]
    async fn max_turns_errors() {
        let mut agent = loop_with(
            FakeProvider::new(vec![
                vec![StreamEvent::ToolCall(call("c1", "x")), StreamEvent::Done],
                vec![StreamEvent::ToolCall(call("c2", "x")), StreamEvent::Done],
            ]),
            FakeApprover::new(vec![]),
            &["echo"],
            &[],
        );
        agent.config.max_turns = 1;
        let result = agent
            .run(
                SessionId::new(),
                "go",
                &RecordingSink::new(),
                &CancellationToken::new(),
            )
            .await;
        assert!(matches!(result, Err(CoreError::Tool(ref m)) if m == "max turns exceeded"));
    }

    #[tokio::test]
    async fn pre_cancelled_returns_ok_with_zero_turns() {
        let agent = loop_with(
            FakeProvider::new(vec![vec![StreamEvent::Done]]),
            FakeApprover::new(vec![]),
            &[],
            &[],
        );
        let cancel = CancellationToken::new();
        cancel.cancel();
        let outcome = agent
            .run(SessionId::new(), "go", &RecordingSink::new(), &cancel)
            .await
            .unwrap();
        assert_eq!(outcome.turns, 0);
    }

    // ENV_LOCK must span the awaits so the temp home stays put.
    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn session_records_events_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let saved = std::env::var("LOCALRIG_HOME").ok();
        std::env::set_var("LOCALRIG_HOME", dir.path());
        let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new().unwrap());
        let id = store.create("fake-model").await.unwrap();
        let agent = loop_with(
            FakeProvider::new(vec![
                vec![StreamEvent::ToolCall(call("c1", "ping")), StreamEvent::Done],
                vec![StreamEvent::TextDelta("pong".into()), StreamEvent::Done],
            ]),
            FakeApprover::new(vec![]),
            &["echo"],
            &[],
        )
        .with_session(store.clone());
        agent
            .run(
                id.clone(),
                "echo ping",
                &RecordingSink::new(),
                &CancellationToken::new(),
            )
            .await
            .unwrap();
        let events = store.load(id).await.unwrap();
        let kinds: Vec<&str> = events
            .iter()
            .map(|e| match e {
                SessionEvent::Header { .. } => "header",
                SessionEvent::Message(m) => match m.role {
                    Role::User => "user",
                    Role::Assistant => "assistant",
                    _ => "message",
                },
                SessionEvent::ToolCall(_) => "tool_call",
                SessionEvent::ToolResult { .. } => "tool_result",
                SessionEvent::Usage(_) => "usage",
                SessionEvent::Error { .. } => "error",
            })
            .collect();
        assert_eq!(
            kinds,
            vec![
                "header",
                "user",
                "assistant",
                "tool_call",
                "tool_result",
                "assistant"
            ]
        );
        match saved {
            Some(v) => std::env::set_var("LOCALRIG_HOME", v),
            None => std::env::remove_var("LOCALRIG_HOME"),
        }
    }
}
