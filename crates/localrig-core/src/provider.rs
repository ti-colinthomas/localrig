//! Streaming model providers.
//!
//! One trait, one HTTP implementation. Ollama, llama.cpp and vLLM all
//! expose OpenAI-compatible `/v1/chat/completions`, so the adapter
//! differs only by `base_url`. Wire JSON is built and parsed in this
//! file only; the agent loop never sees it. See issue #9.

use crate::{CoreError, CoreResult, Message, Role, StreamEvent, ToolCall, Usage};
use futures_core::Stream;
use serde::Deserialize;
use std::collections::{BTreeMap, VecDeque};
use std::future::Future;
use std::pin::Pin;

/// A chat completion request, in core types.
#[derive(Debug, Clone, PartialEq)]
pub struct ChatRequest {
    pub model: String,
    pub messages: Vec<Message>,
    pub tools: Vec<ToolSpec>,
}

/// A tool the model may call, in core types.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub json_schema: serde_json::Value,
}

/// A streaming model backend.
pub trait ModelProvider: Send + Sync {
    fn name(&self) -> &str;
    // Desugared from `async fn` so the returned future is `Send`
    // (the trait itself is not object-safe regardless).
    fn chat(
        &self,
        req: ChatRequest,
    ) -> impl Future<Output = CoreResult<Pin<Box<dyn Stream<Item = CoreResult<StreamEvent>> + Send>>>>
           + Send;
}

/// OpenAI-compatible provider for Ollama, llama.cpp, vLLM, etc.
#[derive(Clone)]
pub struct OpenAiCompatibleProvider {
    base_url: String,
    api_key: Option<String>,
    client: reqwest::Client,
}

impl OpenAiCompatibleProvider {
    pub fn new(base_url: impl Into<String>, api_key: Option<String>) -> Self {
        // Contract: origin only. Tolerate a trailing slash and one
        // trailing `/v1` so configs written against the old default
        // (`http://host:port/v1`) don't hit `/v1/v1/chat/completions`.
        let mut base_url = base_url.into().trim_end_matches('/').to_string();
        if let Some(stripped) = base_url.strip_suffix("/v1") {
            base_url = stripped.to_string();
        }
        Self {
            base_url,
            api_key,
            client: reqwest::Client::new(),
        }
    }
}

impl ModelProvider for OpenAiCompatibleProvider {
    fn name(&self) -> &str {
        "openai-compatible"
    }

    // manual_async_fn: desugared so the returned future is `Send`.
    #[allow(clippy::manual_async_fn)]
    fn chat(
        &self,
        req: ChatRequest,
    ) -> impl Future<Output = CoreResult<Pin<Box<dyn Stream<Item = CoreResult<StreamEvent>> + Send>>>>
           + Send {
        async move {
            let url = format!("{}/v1/chat/completions", self.base_url);
            // Some servers reject `stream_options` outright. On a
            // 400 naming it, resend once without it (issue #38);
            // any other error is surfaced unchanged.
            let mut response = None;
            for include_stream_options in [true, false] {
                let mut request = self
                    .client
                    .post(&url)
                    .json(&request_body(&req, include_stream_options));
                if let Some(key) = &self.api_key {
                    request = request.bearer_auth(key);
                }
                let sent = request
                    .send()
                    .await
                    .map_err(|e| CoreError::Provider(e.to_string()))?;
                if sent.status().is_success() {
                    response = Some(sent);
                    break;
                }
                let status = sent.status();
                let body = sent.bytes().await.unwrap_or_default();
                let preview = String::from_utf8_lossy(&body[..body.len().min(200)]);
                if include_stream_options
                    && status == reqwest::StatusCode::BAD_REQUEST
                    && preview.to_lowercase().contains("stream_options")
                {
                    continue;
                }
                return Err(CoreError::Provider(format!("HTTP {status}: {preview}")));
            }
            let response = response
                .ok_or_else(|| CoreError::Provider("provider request failed".to_string()))?;
            let state = SseState {
                response: Some(response),
                buf: Vec::new(),
                pending: VecDeque::new(),
                tools: BTreeMap::new(),
                done: false,
            };
            let stream: Pin<Box<dyn Stream<Item = CoreResult<StreamEvent>> + Send>> =
                Box::pin(futures_util::stream::unfold(state, next_event));
            Ok(stream)
        }
    }
}

/// Convert a core [`ChatRequest`] to OpenAI wire JSON.
fn request_body(req: &ChatRequest, include_stream_options: bool) -> serde_json::Value {
    let mut body = serde_json::json!({
        "model": req.model,
        "messages": req.messages.iter().map(message_wire).collect::<Vec<_>>(),
        "stream": true,
    });
    if include_stream_options {
        body["stream_options"] = serde_json::json!({ "include_usage": true });
    }
    if !req.tools.is_empty() {
        body["tools"] = serde_json::Value::Array(
            req.tools
                .iter()
                .map(|t| {
                    serde_json::json!({
                        "type": "function",
                        "function": {
                            "name": t.name,
                            "description": t.description,
                            "parameters": t.json_schema,
                        }
                    })
                })
                .collect(),
        );
    }
    body
}

fn role_wire(role: Role) -> &'static str {
    match role {
        Role::System => "system",
        Role::User => "user",
        Role::Assistant => "assistant",
        Role::Tool => "tool",
    }
}

fn message_wire(msg: &Message) -> serde_json::Value {
    let mut wire = serde_json::json!({
        "role": role_wire(msg.role),
        "content": msg.content,
    });
    match msg.role {
        Role::Assistant if !msg.tool_calls.is_empty() => {
            wire["tool_calls"] = serde_json::Value::Array(
                msg.tool_calls
                    .iter()
                    .map(|c| {
                        serde_json::json!({
                            "id": c.id,
                            "type": "function",
                            "function": {
                                "name": c.name,
                                "arguments": serde_json::to_string(&c.arguments)
                                    .unwrap_or_else(|_| "{}".to_string()),
                            }
                        })
                    })
                    .collect(),
            );
        }
        Role::Tool => {
            wire["tool_call_id"] = msg
                .tool_call_id
                .clone()
                .map(serde_json::Value::String)
                .unwrap_or(serde_json::Value::Null);
            if let Some(name) = &msg.name {
                wire["name"] = serde_json::Value::String(name.clone());
            }
        }
        _ => {}
    }
    wire
}

// --- SSE parsing ---

#[derive(Default)]
struct ToolCallBuilder {
    id: String,
    name: String,
    arguments: String,
}

impl ToolCallBuilder {
    fn build(self) -> ToolCall {
        let arguments = parse_arguments(&self.arguments);
        ToolCall {
            id: self.id,
            name: self.name,
            arguments,
        }
    }
}

/// Parse accumulated tool-call `arguments`, repairing the two
/// malformations local models commonly emit: trailing commas and
/// unquoted keys. Unrepairable input degrades to a raw string
/// rather than dropping the call.
fn parse_arguments(raw: &str) -> serde_json::Value {
    if raw.trim().is_empty() {
        return serde_json::Value::Object(Default::default());
    }
    if let Ok(value) = serde_json::from_str(raw) {
        return value;
    }
    let repaired = repair_json(raw);
    if let Ok(value) = serde_json::from_str(&repaired) {
        return value;
    }
    let closed = close_unterminated(&repaired);
    if let Ok(value) = serde_json::from_str(&closed) {
        return value;
    }
    // Closing may have exposed a trailing comma the first pass
    // could not see (comma at end of the truncated input).
    if let Ok(value) = serde_json::from_str(&strip_trailing_commas(&closed)) {
        return value;
    }
    serde_json::Value::String(raw.to_string())
}

/// Append the closers a truncated document is missing: a closing
/// quote for an open string, then `}`/`]` for open braces/brackets
/// (innermost first). No-op for already-balanced input.
fn close_unterminated(text: &str) -> String {
    let mut out = text.to_string();
    let mut stack: Vec<u8> = Vec::new();
    let mut in_string = false;
    let mut escaped = false;
    for &b in text.as_bytes() {
        if in_string {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
            continue;
        }
        match b {
            b'"' => in_string = true,
            b'{' => stack.push(b'}'),
            b'[' => stack.push(b']'),
            b'}' | b']' => {
                stack.pop();
            }
            _ => {}
        }
    }
    if in_string {
        out.push('"');
    }
    for closer in stack.iter().rev() {
        out.push(*closer as char);
    }
    out
}

fn repair_json(raw: &str) -> String {
    let cleaned = strip_trailing_commas(raw);
    // Quote bare keys: `{` or `,` followed by an identifier then `:`.
    regex::Regex::new(r"(?m)(^|[{,]\s*)([A-Za-z_$][A-Za-z0-9_$-]*)\s*:")
        .expect("static regex")
        .replace_all(&cleaned, |caps: &regex::Captures| {
            format!("{}\"{}\":", &caps[1], &caps[2])
        })
        .into_owned()
}

/// Drop commas immediately before `}` or `]`, outside strings.
/// Byte-wise: only `"`/`\`/` ,`/`}`/`]` are special, everything
/// else (including UTF-8 continuation bytes) passes through.
fn strip_trailing_commas(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut in_string = false;
    let mut escaped = false;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if in_string {
            out.push(b);
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
            i += 1;
            continue;
        }
        match b {
            b'"' => {
                in_string = true;
                out.push(b);
                i += 1;
            }
            b',' => {
                let mut j = i + 1;
                while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                    j += 1;
                }
                if j < bytes.len() && (bytes[j] == b'}' || bytes[j] == b']') {
                    i += 1; // skip the comma
                } else {
                    out.push(b);
                    i += 1;
                }
            }
            _ => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8(out).unwrap_or_else(|_| raw.to_string())
}

struct SseState {
    response: Option<reqwest::Response>,
    /// Bytes of a not-yet-terminated SSE block.
    buf: Vec<u8>,
    pending: VecDeque<CoreResult<StreamEvent>>,
    /// Fragmented `delta.tool_calls`, keyed by `index`.
    tools: BTreeMap<usize, ToolCallBuilder>,
    done: bool,
}

#[derive(Debug, Deserialize)]
struct Chunk {
    #[serde(default)]
    choices: Vec<Choice>,
    #[serde(default)]
    usage: Option<WireUsage>,
}

#[derive(Debug, Deserialize)]
struct Choice {
    #[serde(default)]
    delta: Delta,
}

#[derive(Debug, Default, Deserialize)]
struct Delta {
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    reasoning_content: Option<String>,
    #[serde(default)]
    tool_calls: Option<Vec<ToolDelta>>,
}

#[derive(Debug, Deserialize)]
struct ToolDelta {
    #[serde(default)]
    index: usize,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    function: Option<FnDelta>,
}

#[derive(Debug, Default, Deserialize)]
struct FnDelta {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    arguments: Option<String>,
}

#[derive(Debug, Deserialize)]
struct WireUsage {
    prompt_tokens: u64,
    completion_tokens: u64,
}

/// One `unfold` step: drain queued events, else read the next chunk.
async fn next_event(mut state: SseState) -> Option<(CoreResult<StreamEvent>, SseState)> {
    loop {
        if let Some(event) = state.pending.pop_front() {
            return Some((event, state));
        }
        if state.done {
            return None;
        }
        let Some(response) = state.response.as_mut() else {
            state.done = true;
            continue;
        };
        match response.chunk().await {
            Ok(None) => {
                // EOF: flush any unterminated final block, then end.
                state.done = true;
                let block = std::mem::take(&mut state.buf);
                if !block.is_empty() {
                    parse_block(&block, &mut state);
                }
                flush_tools(&mut state);
            }
            Ok(Some(bytes)) => {
                state.buf.extend_from_slice(&bytes);
                drain_blocks(&mut state);
            }
            Err(e) => {
                state.done = true;
                return Some((Err(CoreError::Provider(e.to_string())), state));
            }
        }
    }
}

/// Split complete `\n\n`-terminated blocks out of the buffer and parse them.
fn drain_blocks(state: &mut SseState) {
    loop {
        let Some(at) = find_block_end(&state.buf) else {
            return;
        };
        let (block, rest) = state.buf.split_at(at);
        let block = block.to_vec();
        state.buf = rest.to_vec();
        parse_block(&block, state);
    }
}

fn find_block_end(buf: &[u8]) -> Option<usize> {
    // Return the index just past a `\n\n` or `\r\n\r\n` terminator.
    let mut i = 0;
    while i + 1 < buf.len() {
        if buf[i] == b'\n' && buf[i + 1] == b'\n' {
            return Some(i + 2);
        }
        if buf[i..].starts_with(b"\r\n\r\n") {
            return Some(i + 4);
        }
        i += 1;
    }
    None
}

fn parse_block(block: &[u8], state: &mut SseState) {
    let text = String::from_utf8_lossy(block);
    for line in text.lines() {
        let Some(data) = line.strip_prefix("data:") else {
            continue;
        };
        let data = data.trim();
        if data == "[DONE]" {
            flush_tools(state);
            state.pending.push_back(Ok(StreamEvent::Done));
            state.done = true;
            return;
        }
        if data.is_empty() {
            continue;
        }
        let Ok(chunk) = serde_json::from_str::<Chunk>(data) else {
            continue; // tolerate malformed keep-alive / comment payloads
        };
        for choice in chunk.choices {
            handle_delta(choice.delta, state);
        }
        if let Some(usage) = chunk.usage {
            state.pending.push_back(Ok(StreamEvent::Usage(Usage {
                prompt_tokens: usage.prompt_tokens,
                completion_tokens: usage.completion_tokens,
            })));
        }
    }
}

fn handle_delta(delta: Delta, state: &mut SseState) {
    // A delta may carry both text and tool-call fragments (some
    // servers emit narration with the first call chunk). Emit the
    // text first, then fold the fragments into the builders — never
    // discard one because the other is present.
    if let Some(reasoning) = &delta.reasoning_content {
        if !reasoning.is_empty() {
            state
                .pending
                .push_back(Ok(StreamEvent::ReasoningDelta(reasoning.clone())));
        }
    }
    match delta.tool_calls.filter(|d| !d.is_empty()) {
        Some(deltas) => {
            if let Some(content) = delta.content {
                if !content.is_empty() {
                    state.pending.push_back(Ok(StreamEvent::TextDelta(content)));
                }
            }
            // A call whose index stops appearing is complete.
            let present: Vec<usize> = deltas.iter().map(|d| d.index).collect();
            let finished: Vec<usize> = state
                .tools
                .keys()
                .filter(|i| !present.contains(i))
                .copied()
                .collect();
            for index in finished {
                if let Some(builder) = state.tools.remove(&index) {
                    state
                        .pending
                        .push_back(Ok(StreamEvent::ToolCall(builder.build())));
                }
            }
            for d in deltas {
                let builder = state.tools.entry(d.index).or_default();
                if let Some(id) = d.id {
                    if !id.is_empty() {
                        builder.id = id;
                    }
                }
                if let Some(function) = d.function {
                    if let Some(name) = function.name {
                        if !name.is_empty() {
                            builder.name = name;
                        }
                    }
                    if let Some(arguments) = function.arguments {
                        builder.arguments.push_str(&arguments);
                    }
                }
            }
        }
        None => {
            flush_tools(state);
            if let Some(content) = delta.content {
                if !content.is_empty() {
                    state.pending.push_back(Ok(StreamEvent::TextDelta(content)));
                }
            }
        }
    }
}

fn flush_tools(state: &mut SseState) {
    let builders = std::mem::take(&mut state.tools);
    for (_, builder) in builders {
        state
            .pending
            .push_back(Ok(StreamEvent::ToolCall(builder.build())));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::StreamExt;
    use serde_json::json;
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn user_message() -> Message {
        Message {
            role: Role::User,
            content: "hi".to_string(),
            tool_calls: vec![],
            tool_call_id: None,
            name: None,
        }
    }

    fn req(model: &str) -> ChatRequest {
        ChatRequest {
            model: model.to_string(),
            messages: vec![user_message()],
            tools: vec![],
        }
    }

    fn sse(template: &str) -> ResponseTemplate {
        ResponseTemplate::new(200)
            .insert_header("content-type", "text/event-stream")
            .set_body_raw(template.to_string(), "text/event-stream")
    }

    async fn collect(
        provider: &OpenAiCompatibleProvider,
        request: ChatRequest,
    ) -> Vec<StreamEvent> {
        provider
            .chat(request)
            .await
            .unwrap()
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .map(|event| event.unwrap())
            .collect()
    }

    #[test]
    fn parse_arguments_repairs_trailing_commas_and_bare_keys() {
        assert_eq!(
            parse_arguments(r#"{"path": "a.rs",}"#),
            json!({"path": "a.rs"})
        );
        assert_eq!(
            parse_arguments(r#"{path: "a.rs", recursive: true}"#),
            json!({"path": "a.rs", "recursive": true})
        );
        assert_eq!(
            parse_arguments(r#"{"items": [1, 2,],}"#),
            json!({"items": [1, 2]})
        );
        assert_eq!(parse_arguments(""), json!({}));
        // A comma inside a string value is not a trailing comma.
        assert_eq!(parse_arguments(r#"{"a": "x,}"#), json!({"a": "x,}"}));
        // Unrepairable input keeps the raw string.
        assert_eq!(parse_arguments("not json at all"), json!("not json at all"));
    }

    #[tokio::test]
    async fn reasoning_content_is_separate_and_not_text() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(sse(
                "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"thinking\"}}]}\n\n\
                 data: {\"choices\":[{\"delta\":{\"content\":\"answer\"}}]}\n\n\
                 data: [DONE]\n\n",
            ))
            .expect(1)
            .mount(&server)
            .await;
        let provider = OpenAiCompatibleProvider::new(server.uri(), None);
        let events = collect(&provider, req("m")).await;
        assert_eq!(
            events,
            vec![
                StreamEvent::ReasoningDelta("thinking".to_string()),
                StreamEvent::TextDelta("answer".to_string()),
                StreamEvent::Done,
            ]
        );
    }

    #[tokio::test]
    async fn stream_options_rejection_retries_without_it() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .and(wiremock::matchers::body_string_contains(
                "\"stream_options\"",
            ))
            .respond_with(
                ResponseTemplate::new(400).set_body_string("unknown field stream_options"),
            )
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(sse(
                "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n\n\
                 data: [DONE]\n\n",
            ))
            .expect(1)
            .mount(&server)
            .await;
        let provider = OpenAiCompatibleProvider::new(server.uri(), None);
        let events = collect(&provider, req("m")).await;
        assert_eq!(
            events,
            vec![StreamEvent::TextDelta("ok".to_string()), StreamEvent::Done,]
        );
    }

    #[tokio::test]
    async fn tool_call_arguments_are_repaired() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(sse(
                "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c1\",\"function\":{\"name\":\"read_file\",\"arguments\":\"{path: \\\"a.rs\\\",\"}}]}}]}\n\n\
                 data: [DONE]\n\n",
            ))
            .expect(1)
            .mount(&server)
            .await;
        let provider = OpenAiCompatibleProvider::new(server.uri(), None);
        let events = collect(&provider, req("m")).await;
        assert_eq!(
            events,
            vec![
                StreamEvent::ToolCall(ToolCall {
                    id: "c1".to_string(),
                    name: "read_file".to_string(),
                    arguments: json!({"path": "a.rs"}),
                }),
                StreamEvent::Done,
            ]
        );
    }

    #[test]
    fn request_body_maps_assistant_tool_calls_and_tool_results() {
        let request = ChatRequest {
            model: "m".to_string(),
            messages: vec![
                Message {
                    role: Role::Assistant,
                    content: String::new(),
                    tool_calls: vec![ToolCall {
                        id: "c1".to_string(),
                        name: "read_file".to_string(),
                        arguments: json!({"path": "a.rs"}),
                    }],
                    tool_call_id: None,
                    name: None,
                },
                Message {
                    role: Role::Tool,
                    content: "file body".to_string(),
                    tool_calls: vec![],
                    tool_call_id: Some("c1".to_string()),
                    name: Some("read_file".to_string()),
                },
            ],
            tools: vec![ToolSpec {
                name: "read_file".to_string(),
                description: "Read a file".to_string(),
                json_schema: json!({"type": "object"}),
            }],
        };
        let body = request_body(&request, true);
        assert_eq!(body["model"], json!("m"));
        assert_eq!(body["stream"], json!(true));
        assert_eq!(body["stream_options"]["include_usage"], json!(true));
        assert!(request_body(&request, false)
            .get("stream_options")
            .is_none());
        let messages = body["messages"].as_array().unwrap();
        assert_eq!(messages[0]["role"], json!("assistant"));
        assert_eq!(messages[0]["tool_calls"][0]["id"], json!("c1"));
        assert_eq!(messages[0]["tool_calls"][0]["type"], json!("function"));
        assert_eq!(
            messages[0]["tool_calls"][0]["function"]["name"],
            json!("read_file")
        );
        assert_eq!(
            messages[0]["tool_calls"][0]["function"]["arguments"],
            json!(r#"{"path":"a.rs"}"#)
        );
        assert_eq!(messages[1]["role"], json!("tool"));
        assert_eq!(messages[1]["tool_call_id"], json!("c1"));
        assert_eq!(messages[1]["content"], json!("file body"));
        assert_eq!(body["tools"][0]["type"], json!("function"));
        assert_eq!(body["tools"][0]["function"]["name"], json!("read_file"));
        assert_eq!(
            body["tools"][0]["function"]["parameters"],
            json!({"type": "object"})
        );
    }

    #[test]
    fn request_body_omits_tools_when_empty() {
        assert!(request_body(&req("m"), true).get("tools").is_none());
    }

    #[tokio::test]
    async fn text_deltas_stream_then_done() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(sse(
                "data: {\"choices\":[{\"delta\":{\"content\":\"Hello\"}}]}\n\n\
                 data: {\"choices\":[{\"delta\":{\"content\":\" world\"}}]}\n\n\
                 data: [DONE]\n\n",
            ))
            .mount(&server)
            .await;
        let provider = OpenAiCompatibleProvider::new(server.uri(), None);
        let events = collect(&provider, req("test-model")).await;
        assert_eq!(
            events,
            vec![
                StreamEvent::TextDelta("Hello".to_string()),
                StreamEvent::TextDelta(" world".to_string()),
                StreamEvent::Done,
            ]
        );
    }

    #[tokio::test]
    async fn v1_suffixed_base_url_does_not_double_the_prefix() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(sse(
                "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n\n\
                 data: [DONE]\n\n",
            ))
            .mount(&server)
            .await;
        // The pre-fix config default, with a trailing slash for good measure.
        let provider = OpenAiCompatibleProvider::new(format!("{}/v1/", server.uri()), None);
        let events = collect(&provider, req("m")).await;
        assert_eq!(
            events,
            vec![StreamEvent::TextDelta("ok".to_string()), StreamEvent::Done]
        );
    }

    #[tokio::test]
    async fn usage_chunk_emits_usage_before_done() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(sse(
                "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n\
                 data: {\"choices\":[],\"usage\":{\"prompt_tokens\":11,\"completion_tokens\":1}}\n\n\
                 data: [DONE]\n\n",
            ))
            .mount(&server)
            .await;
        let provider = OpenAiCompatibleProvider::new(server.uri(), None);
        let events = collect(&provider, req("m")).await;
        assert_eq!(
            events,
            vec![
                StreamEvent::TextDelta("hi".to_string()),
                StreamEvent::Usage(Usage {
                    prompt_tokens: 11,
                    completion_tokens: 1,
                }),
                StreamEvent::Done,
            ]
        );
    }

    #[tokio::test]
    async fn tool_call_split_across_three_chunks_reassembles() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(sse(
                "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call-1\",\"function\":{\"name\":\"read_file\",\"arguments\":\"{\\\"path\\\":\"}}]}}]}\n\n\
                 data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"\\\"src/\"}}]}}]}\n\n\
                 data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"main.rs\\\"}\"}}]}}]}\n\n\
                 data: [DONE]\n\n",
            ))
            .mount(&server)
            .await;
        let provider = OpenAiCompatibleProvider::new(server.uri(), None);
        let events = collect(&provider, req("m")).await;
        assert_eq!(
            events,
            vec![
                StreamEvent::ToolCall(ToolCall {
                    id: "call-1".to_string(),
                    name: "read_file".to_string(),
                    arguments: json!({"path": "src/main.rs"}),
                }),
                StreamEvent::Done,
            ]
        );
    }

    #[tokio::test]
    async fn delta_carrying_both_content_and_tool_calls_keeps_the_text() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(sse(
                "data: {\"choices\":[{\"delta\":{\"content\":\"Let me check…\",\"tool_calls\":[{\"index\":0,\"id\":\"call-1\",\"function\":{\"name\":\"read_file\",\"arguments\":\"{\\\"path\\\":\\\"a.rs\\\"}\"}}]}}]}\n\n\
                 data: [DONE]\n\n",
            ))
            .mount(&server)
            .await;
        let provider = OpenAiCompatibleProvider::new(server.uri(), None);
        let events = collect(&provider, req("test-model")).await;
        assert_eq!(
            events,
            vec![
                StreamEvent::TextDelta("Let me check…".to_string()),
                StreamEvent::ToolCall(ToolCall {
                    id: "call-1".to_string(),
                    name: "read_file".to_string(),
                    arguments: json!({"path": "a.rs"}),
                }),
                StreamEvent::Done,
            ]
        );
    }

    #[tokio::test]
    async fn http_500_becomes_provider_error_with_body() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(500).set_body_string("model not loaded"))
            .mount(&server)
            .await;
        let provider = OpenAiCompatibleProvider::new(server.uri(), None);
        let err = match provider.chat(req("m")).await {
            Ok(_) => panic!("expected provider error for HTTP 500"),
            Err(err) => err,
        };
        assert!(matches!(err, CoreError::Provider(_)));
        let message = err.to_string();
        assert!(message.contains("500"), "{message}");
        assert!(message.contains("model not loaded"), "{message}");
    }

    #[tokio::test]
    async fn api_key_is_sent_as_bearer_only_when_some() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .and(header("authorization", "Bearer test-key"))
            .respond_with(sse("data: [DONE]\n\n"))
            .mount(&server)
            .await;
        let provider = OpenAiCompatibleProvider::new(server.uri(), Some("test-key".to_string()));
        assert_eq!(collect(&provider, req("m")).await, vec![StreamEvent::Done]);

        // Without a key, the mock (which requires the header) must not match.
        let provider = OpenAiCompatibleProvider::new(server.uri(), None);
        assert!(provider.chat(req("m")).await.is_err());
    }
}
