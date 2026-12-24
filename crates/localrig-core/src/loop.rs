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
    ReasoningDelta(String),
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
    /// Base system prompt override (`[system]` in config). `None`
    /// uses [`crate::context_files::DEFAULT_SYSTEM_PROMPT`].
    /// Discovered instruction files are appended either way.
    pub system_prompt: Option<String>,
    /// Base spill directory for over-cap tool output (issue #36).
    /// `None` disables spill; caps still apply.
    pub spill_dir: Option<PathBuf>,
}

impl Default for LoopConfig {
    fn default() -> Self {
        Self {
            model: String::new(),
            max_turns: 25,
            workspace_root: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            tool_timeout: Duration::from_secs(60),
            system_prompt: None,
            spill_dir: None,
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

    /// Best-effort `SessionEvent::Error` record, so a failed run
    /// leaves a trace in the session instead of poisoning resume.
    async fn record_error(&self, session_id: &SessionId, error: &CoreError) {
        let _ = self
            .record(
                session_id,
                &SessionEvent::Error {
                    message: error.to_string(),
                },
            )
            .await;
    }

    /// `record` that also logs the failure as a session error.
    async fn record_required(
        &self,
        session_id: &SessionId,
        event: &SessionEvent,
    ) -> CoreResult<()> {
        if let Err(e) = self.record(session_id, event).await {
            self.record_error(session_id, &e).await;
            return Err(e);
        }
        Ok(())
    }

    /// Record a synthetic `ToolResult` for every pending call that
    /// was not executed, so a resumed run never sends assistant
    /// `tool_calls` without following tool results (orphans the
    /// provider rejects). Best effort.
    async fn record_unexecuted(&self, session_id: &SessionId, pending: &[ToolCall], content: &str) {
        for call in pending {
            let _ = self
                .record(
                    session_id,
                    &SessionEvent::ToolResult {
                        call_id: call.id.clone(),
                        output: ToolOutput {
                            content: content.to_string(),
                            is_error: true,
                        },
                    },
                )
                .await;
        }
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
            let events = match store.load(session_id.clone()).await {
                Ok(events) => events,
                Err(e) => {
                    self.record_error(&session_id, &e).await;
                    return Err(e);
                }
            };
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
        // First run for this session: prepend the system prompt
        // (base + discovered instruction files, issue #37). On
        // resume the recorded system message is already in
        // history, so discovery runs once per session.
        if !history.iter().any(|m| m.role == Role::System) {
            let files = crate::context_files::discover(&self.config.workspace_root);
            let base = self
                .config
                .system_prompt
                .as_deref()
                .unwrap_or(crate::context_files::DEFAULT_SYSTEM_PROMPT);
            let system = Message {
                role: Role::System,
                content: crate::context_files::build_system_prompt(base, &files),
                tool_calls: vec![],
                tool_call_id: None,
                name: None,
            };
            history.insert(0, system.clone());
            self.record_required(&session_id, &SessionEvent::Message(system))
                .await?;
        }
        history.push(Message {
            role: Role::User,
            content: prompt.to_string(),
            tool_calls: vec![],
            tool_call_id: None,
            name: None,
        });
        self.record_required(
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
                // The caller (server chat handler) turns every `Err`
                // from `run` into an `AgentEvent::Error`.
                return Err(CoreError::Tool("max turns exceeded".to_string()));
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
                    self.record_error(&session_id, &e).await;
                    return Err(e);
                }
            };
            let mut text = String::new();
            let mut pending: Vec<ToolCall> = Vec::new();
            loop {
                // Cancel mid-stream, not just between turns: a
                // cancelled run discards the partial assistant
                // message entirely, so nothing is recorded that
                // could orphan tool calls on resume.
                let next = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        return Ok(LoopOutcome {
                            turns,
                            usage: total_usage,
                        });
                    }
                    next = stream.next() => next,
                };
                let Some(item) = next else { break };
                match item {
                    Ok(StreamEvent::TextDelta(delta)) => {
                        text.push_str(&delta);
                        sink.on_event(AgentEvent::TextDelta(delta));
                    }
                    Ok(StreamEvent::ReasoningDelta(delta)) => {
                        // Forward for display only; reasoning is
                        // never persisted as assistant text.
                        sink.on_event(AgentEvent::ReasoningDelta(delta));
                    }
                    Ok(StreamEvent::ToolCall(call)) => pending.push(call),
                    Ok(StreamEvent::Usage(usage)) => {
                        total_usage.prompt_tokens += usage.prompt_tokens;
                        total_usage.completion_tokens += usage.completion_tokens;
                        sink.on_event(AgentEvent::Usage(usage));
                        self.record_required(&session_id, &SessionEvent::Usage(usage))
                            .await?;
                    }
                    Ok(StreamEvent::Done) => break,
                    Err(e) => {
                        self.record_error(&session_id, &e).await;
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
                self.record_required(&session_id, &SessionEvent::Message(assistant))
                    .await?;
            }
            if pending.is_empty() {
                sink.on_event(AgentEvent::Done);
                return Ok(LoopOutcome {
                    turns,
                    usage: total_usage,
                });
            }
            for (index, call) in pending.iter().enumerate() {
                if cancel.is_cancelled() {
                    self.record_unexecuted(&session_id, &pending[index..], "cancelled by user")
                        .await;
                    return Ok(LoopOutcome {
                        turns,
                        usage: total_usage,
                    });
                }
                match self.execute(session_id.clone(), call, sink, cancel).await {
                    Ok(output) => history.push(Message {
                        role: Role::Tool,
                        content: output.content,
                        tool_calls: vec![],
                        tool_call_id: Some(call.id.clone()),
                        name: Some(call.name.clone()),
                    }),
                    Err(e) => {
                        // Recording failed mid-execution: repair the
                        // store with synthetic results for this and
                        // any unexecuted calls before propagating.
                        self.record_unexecuted(
                            &session_id,
                            &pending[index..],
                            "tool result not recorded",
                        )
                        .await;
                        self.record_error(&session_id, &e).await;
                        return Err(e);
                    }
                }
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
        cancel: &CancellationToken,
    ) -> CoreResult<ToolOutput> {
        sink.on_event(AgentEvent::ToolCallStarted(call.clone()));
        self.record_required(&session_id, &SessionEvent::ToolCall(call.clone()))
            .await?;
        let output = match self.gate.decide(&call.name) {
            GateDecision::Allow => self.run_tool(session_id.clone(), call, cancel).await,
            GateDecision::Deny => self.deny(call, sink),
            GateDecision::Ask => {
                let request = ApprovalRequest {
                    id: Uuid::new_v4(),
                    session_id: session_id.clone(),
                    tool_call: call.clone(),
                };
                sink.on_event(AgentEvent::ApprovalRequested(request.clone()));
                // Cancel while waiting for approval: treat as a
                // denial instead of parking until the approver
                // (or its timeout) answers.
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        sink.on_event(AgentEvent::ToolCallDenied(call.clone()));
                        ToolOutput {
                            content: "cancelled by user".to_string(),
                            is_error: true,
                        }
                    }
                    result = self.approver.approve(request) => match result {
                        Ok(true) => self
                            .run_tool(session_id.clone(), call, cancel)
                            .await,
                        Ok(false) => self.deny(call, sink),
                        Err(e) => {
                            sink.on_event(AgentEvent::ToolCallDenied(call.clone()));
                            ToolOutput {
                                content: format!("approval error: {e}"),
                                is_error: true,
                            }
                        }
                    },
                }
            }
        };
        sink.on_event(AgentEvent::ToolResult(output.clone()));
        self.record_required(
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

    async fn run_tool(
        &self,
        session_id: SessionId,
        call: &ToolCall,
        cancel: &CancellationToken,
    ) -> ToolOutput {
        let Some(tool) = self.tools.get(&call.name) else {
            return ToolOutput {
                content: serde_json::json!({ "error": format!("unknown tool: {}", call.name) })
                    .to_string(),
                is_error: true,
            };
        };
        let ctx = ToolContext::new(self.config.workspace_root.clone())
            .with_spill(session_id, self.config.spill_dir.clone());
        // Cancel mid-tool: dropping the future cancels the call
        // (and, via `kill_on_drop`, kills a `run_command` child).
        // The result is recorded by the caller, keeping resume
        // consistent.
        tokio::select! {
            biased;
            _ = cancel.cancelled() => ToolOutput {
                content: "cancelled by user".to_string(),
                is_error: true,
            },
            result = tokio::time::timeout(ctx.timeout, tool.call(call.arguments.clone(), &ctx)) => {
                match result {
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
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::PermissionConfig;
    use crate::paths::ENV_LOCK;
    use crate::session::{FileSessionStore, SessionSummary};
    use crate::tools::{PermissionClass, Tool};
    use futures_util::stream::Stream;
    use std::collections::VecDeque;
    use std::future::Future;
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

    struct SlowApprover;

    impl Approver for SlowApprover {
        async fn approve(&self, _req: ApprovalRequest) -> CoreResult<bool> {
            tokio::time::sleep(Duration::from_secs(30)).await;
            Ok(true)
        }
    }

    struct FailProvider;

    impl ModelProvider for FailProvider {
        fn name(&self) -> &str {
            "fail"
        }

        async fn chat(
            &self,
            _req: ChatRequest,
        ) -> CoreResult<Pin<Box<dyn Stream<Item = CoreResult<StreamEvent>> + Send>>> {
            Err(CoreError::Provider("provider down".to_string()))
        }
    }

    /// Wraps a store, failing the first `ToolResult` append so a run
    /// hits the orphan-repair path in `run`.
    struct FlakyStore {
        inner: FileSessionStore,
        failed_once: Mutex<bool>,
    }

    impl SessionStore for FlakyStore {
        fn create(
            &self,
            model: &str,
        ) -> Pin<Box<dyn Future<Output = CoreResult<SessionId>> + Send + '_>> {
            Box::pin(self.inner.create(model))
        }

        fn append(
            &self,
            id: SessionId,
            event: &SessionEvent,
        ) -> Pin<Box<dyn Future<Output = CoreResult<()>> + Send + '_>> {
            let fail = matches!(event, SessionEvent::ToolResult { .. })
                && !*self.failed_once.lock().unwrap();
            if fail {
                *self.failed_once.lock().unwrap() = true;
                Box::pin(async { Err(CoreError::Session("injected failure".to_string())) })
            } else {
                Box::pin(self.inner.append(id, event))
            }
        }

        fn load(
            &self,
            id: SessionId,
        ) -> Pin<Box<dyn Future<Output = CoreResult<Vec<SessionEvent>>> + Send + '_>> {
            Box::pin(self.inner.load(id))
        }

        fn list(
            &self,
        ) -> Pin<Box<dyn Future<Output = CoreResult<Vec<SessionSummary>>> + Send + '_>> {
            Box::pin(self.inner.list())
        }

        fn delete(
            &self,
            id: SessionId,
        ) -> Pin<Box<dyn Future<Output = CoreResult<()>> + Send + '_>> {
            Box::pin(self.inner.delete(id))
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
        // System prompt is prepended once; the first user turn follows.
        assert_eq!(second.messages.first().unwrap().role, Role::System);
        assert_eq!(second.messages[1].content, "echo ping");
        assert!(second.messages.iter().any(|m| m.role == Role::Tool
            && m.tool_call_id.as_deref() == Some("c1")
            && m.name.as_deref() == Some("echo")));
        assert_eq!(second.messages.last().unwrap().content, "second prompt");
        match saved {
            Some(v) => std::env::set_var("LOCALRIG_HOME", v),
            None => std::env::remove_var("LOCALRIG_HOME"),
        }
    }

    // ENV_LOCK must span the awaits so the temp home stays put.
    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn agents_md_discovered_once_and_persisted() {
        let workspace = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let saved = std::env::var("LOCALRIG_HOME").ok();
        std::env::set_var("LOCALRIG_HOME", home.path());
        std::fs::write(workspace.path().join("AGENTS.md"), "repo rule: use tabs").unwrap();
        let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new().unwrap());
        let id = store.create("fake-model").await.unwrap();
        let mut agent = loop_with(
            FakeProvider::new(vec![
                vec![StreamEvent::TextDelta("one".into()), StreamEvent::Done],
                vec![StreamEvent::TextDelta("two".into()), StreamEvent::Done],
            ]),
            FakeApprover::new(vec![]),
            &[],
            &[],
        )
        .with_session(store);
        agent.config.workspace_root = workspace.path().to_path_buf();
        agent
            .run(
                id.clone(),
                "first",
                &RecordingSink::new(),
                &CancellationToken::new(),
            )
            .await
            .unwrap();
        agent
            .run(
                id,
                "second",
                &RecordingSink::new(),
                &CancellationToken::new(),
            )
            .await
            .unwrap();
        let requests = agent.provider.requests.lock().unwrap();
        let system_count = requests
            .iter()
            .map(|r| r.messages.iter().filter(|m| m.role == Role::System).count())
            .collect::<Vec<_>>();
        assert_eq!(
            system_count,
            vec![1, 1],
            "system message duplicated on resume"
        );
        assert!(requests[0].messages[0]
            .content
            .contains("repo rule: use tabs"));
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
                "message", // system prompt, issue #37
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

    #[tokio::test]
    async fn cancel_during_approval_returns_promptly_without_running_tool() {
        let mut tools = ToolRegistry::new();
        tools.register(Arc::new(EchoTool));
        let gate = PermissionGate::from_config(&PermissionConfig::default());
        let agent = AgentLoop::new(
            FakeProvider::new(vec![vec![
                StreamEvent::ToolCall(call("c1", "ping")),
                StreamEvent::Done,
            ]]),
            tools,
            gate,
            SlowApprover,
            LoopConfig {
                model: "fake-model".to_string(),
                ..Default::default()
            },
        );
        let cancel = CancellationToken::new();
        tokio::spawn({
            let cancel = cancel.clone();
            async move {
                tokio::time::sleep(Duration::from_millis(50)).await;
                cancel.cancel();
            }
        });
        let started = std::time::Instant::now();
        let outcome = agent
            .run(SessionId::new(), "ping", &RecordingSink::new(), &cancel)
            .await
            .unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "cancel waited for approver"
        );
        assert_eq!(outcome.turns, 1);
    }

    // ENV_LOCK must span the awaits so the temp home stays put.
    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn provider_error_is_recorded_in_session() {
        let dir = tempfile::tempdir().unwrap();
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let saved = std::env::var("LOCALRIG_HOME").ok();
        std::env::set_var("LOCALRIG_HOME", dir.path());
        let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new().unwrap());
        let id = store.create("fake-model").await.unwrap();
        let mut tools = ToolRegistry::new();
        tools.register(Arc::new(EchoTool));
        let agent = AgentLoop::new(
            FailProvider,
            tools,
            PermissionGate::from_config(&PermissionConfig::default()),
            FakeApprover::new(vec![]),
            LoopConfig {
                model: "fake-model".to_string(),
                ..Default::default()
            },
        )
        .with_session(store.clone());
        let err = agent
            .run(
                id.clone(),
                "hi",
                &RecordingSink::new(),
                &CancellationToken::new(),
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("provider down"), "{err:?}");
        let events = store.load(id).await.unwrap();
        assert!(
            events
                .iter()
                .any(|e| matches!(e, SessionEvent::Error { message } if message.contains("provider down"))),
            "session events: {events:?}"
        );
        match saved {
            Some(v) => std::env::set_var("LOCALRIG_HOME", v),
            None => std::env::remove_var("LOCALRIG_HOME"),
        }
    }

    // ENV_LOCK must span the awaits so the temp home stays put.
    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn failed_tool_result_append_is_repaired_with_synthetic_result() {
        let dir = tempfile::tempdir().unwrap();
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let saved = std::env::var("LOCALRIG_HOME").ok();
        std::env::set_var("LOCALRIG_HOME", dir.path());
        let flaky = Arc::new(FlakyStore {
            inner: FileSessionStore::new().unwrap(),
            failed_once: Mutex::new(false),
        });
        let id = flaky.create("fake-model").await.unwrap();
        let mut tools = ToolRegistry::new();
        tools.register(Arc::new(EchoTool));
        let agent = AgentLoop::new(
            FakeProvider::new(vec![vec![
                StreamEvent::ToolCall(call("c1", "ping")),
                StreamEvent::Done,
            ]]),
            tools,
            PermissionGate::from_config(&PermissionConfig {
                allow: vec!["echo".to_string()],
                deny: vec![],
            }),
            FakeApprover::new(vec![]),
            LoopConfig {
                model: "fake-model".to_string(),
                ..Default::default()
            },
        )
        .with_session(flaky.clone() as Arc<dyn SessionStore>);
        let err = agent
            .run(
                id.clone(),
                "ping",
                &RecordingSink::new(),
                &CancellationToken::new(),
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("injected failure"), "{err:?}");
        let events = flaky.load(id).await.unwrap();
        assert!(
            events.iter().any(|e| matches!(
                e,
                SessionEvent::ToolResult { call_id, .. } if call_id == "c1"
            )),
            "no synthetic ToolResult for c1: {events:?}"
        );
        match saved {
            Some(v) => std::env::set_var("LOCALRIG_HOME", v),
            None => std::env::remove_var("LOCALRIG_HOME"),
        }
    }
}
