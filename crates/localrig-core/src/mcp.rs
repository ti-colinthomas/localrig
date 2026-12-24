//! MCP (Model Context Protocol) client: JSON-RPC 2.0 over stdio
//! and Streamable HTTP. See issue #14.

use crate::config::McpServerConfig;
use crate::tools::{PermissionClass, Tool, ToolContext};
use crate::{CoreError, CoreResult, ToolOutput};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::Mutex;

pub enum McpTransport {
    Stdio { command: String, args: Vec<String> },
    Http { url: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpTool {
    pub name: String,
    pub description: String,
    pub json_schema: serde_json::Value,
}

/// Boxed futures (not `async fn`) so the trait is dyn-compatible
/// for `Arc<dyn McpClient>`.
pub type McpFuture<'a, T> = Pin<Box<dyn Future<Output = CoreResult<T>> + Send + 'a>>;

pub trait McpClient: Send + Sync {
    fn initialize(&self) -> McpFuture<'_, ()>;
    fn list_tools(&self) -> McpFuture<'_, Vec<McpTool>>;
    fn call_tool(&self, name: &str, args: serde_json::Value) -> McpFuture<'_, ToolOutput>;
}

fn request_body(id: u64, method: &str, params: serde_json::Value) -> serde_json::Value {
    serde_json::json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": method,
        "params": params,
    })
}

fn notification_body(method: &str, params: serde_json::Value) -> serde_json::Value {
    serde_json::json!({ "jsonrpc": "2.0", "method": method, "params": params })
}

fn initialize_params() -> serde_json::Value {
    serde_json::json!({
        "protocolVersion": "2025-03-26",
        "capabilities": {},
        "clientInfo": {
            "name": "localrig",
            "version": env!("CARGO_PKG_VERSION"),
        },
    })
}

/// Extract `result` from a response frame, mapping JSON-RPC
/// `error` to [`CoreError::Mcp`].
fn result_of(frame: &serde_json::Value) -> CoreResult<serde_json::Value> {
    if let Some(error) = frame.get("error") {
        let code = error.get("code").map_or(0, |c| c.as_i64().unwrap_or(0));
        let message = error
            .get("message")
            .and_then(|m| m.as_str())
            .unwrap_or("unknown error");
        return Err(CoreError::Mcp(format!("JSON-RPC error {code}: {message}")));
    }
    frame
        .get("result")
        .cloned()
        .ok_or_else(|| CoreError::Mcp("response has neither result nor error".to_string()))
}

fn parse_tools(result: &serde_json::Value) -> CoreResult<Vec<McpTool>> {
    let tools = result
        .get("tools")
        .and_then(|t| t.as_array())
        .ok_or_else(|| CoreError::Mcp("tools/list result has no tools array".to_string()))?;
    tools
        .iter()
        .map(|tool| {
            Ok(McpTool {
                name: tool
                    .get("name")
                    .and_then(|n| n.as_str())
                    .ok_or_else(|| CoreError::Mcp("tool entry missing name".to_string()))?
                    .to_string(),
                description: tool
                    .get("description")
                    .and_then(|d| d.as_str())
                    .unwrap_or("")
                    .to_string(),
                json_schema: tool
                    .get("inputSchema")
                    .cloned()
                    .unwrap_or_else(|| serde_json::json!({})),
            })
        })
        .collect()
}

fn parse_tool_result(result: &serde_json::Value) -> ToolOutput {
    let text = result
        .get("content")
        .and_then(|c| c.as_array())
        .map(|blocks| {
            blocks
                .iter()
                .filter(|b| b.get("type").and_then(|t| t.as_str()) == Some("text"))
                .filter_map(|b| b.get("text").and_then(|t| t.as_str()))
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default();
    ToolOutput {
        content: text,
        is_error: result
            .get("isError")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
    }
}

// ---------------------------------------------------------------------
// Stdio transport
// ---------------------------------------------------------------------

/// Bound on one stdio request: a server that never replies must
/// not park a tokio worker (or the agent loop's tool timeout,
/// which drops the future) forever. Applies to `build_tools`
/// `initialize`/`list_tools` as well, which share this path.
const DEFAULT_MCP_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

pub struct McpStdioClient {
    stdin: Mutex<ChildStdin>,
    stdout: Mutex<BufReader<ChildStdout>>,
    child: Mutex<Option<Child>>,
    next_id: AtomicU64,
    request_lock: Mutex<()>,
    request_timeout: Duration,
}

impl McpStdioClient {
    pub fn spawn(command: &str, args: &[String]) -> CoreResult<Self> {
        Self::spawn_with_timeout(command, args, DEFAULT_MCP_REQUEST_TIMEOUT)
    }

    pub fn spawn_with_timeout(
        command: &str,
        args: &[String],
        request_timeout: Duration,
    ) -> CoreResult<Self> {
        let mut child = Command::new(command)
            .args(args)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::inherit())
            .spawn()
            .map_err(|e| CoreError::Mcp(format!("failed to spawn MCP server {command}: {e}")))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| CoreError::Mcp("MCP server stdin not piped".to_string()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| CoreError::Mcp("MCP server stdout not piped".to_string()))?;
        Ok(Self {
            stdin: Mutex::new(stdin),
            stdout: Mutex::new(BufReader::new(stdout)),
            child: Mutex::new(Some(child)),
            next_id: AtomicU64::new(0),
            request_lock: Mutex::new(()),
            request_timeout,
        })
    }

    async fn ensure_alive(&self) -> CoreResult<()> {
        let mut child = self.child.lock().await;
        if let Some(inner) = child.as_mut() {
            match inner.try_wait() {
                Ok(Some(status)) => {
                    *child = None;
                    return Err(CoreError::Mcp(format!(
                        "MCP server process exited with {status}"
                    )));
                }
                Ok(None) => {}
                Err(e) => return Err(CoreError::Io(e)),
            }
        }
        Ok(())
    }

    async fn request(
        &self,
        method: &str,
        params: serde_json::Value,
    ) -> CoreResult<serde_json::Value> {
        let _guard = self.request_lock.lock().await;
        tokio::time::timeout(self.request_timeout, self.request_inner(method, params))
            .await
            .map_err(|_| CoreError::Mcp(format!("MCP request {method} timed out")))?
    }

    async fn request_inner(
        &self,
        method: &str,
        params: serde_json::Value,
    ) -> CoreResult<serde_json::Value> {
        self.ensure_alive().await?;
        let id = self.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        let line =
            serde_json::to_string(&request_body(id, method, params)).map_err(CoreError::Json)?;
        {
            let mut stdin = self.stdin.lock().await;
            stdin
                .write_all(line.as_bytes())
                .await
                .map_err(CoreError::Io)?;
            stdin.write_all(b"\n").await.map_err(CoreError::Io)?;
            stdin.flush().await.map_err(CoreError::Io)?;
        }
        let mut stdout = self.stdout.lock().await;
        loop {
            let mut raw = String::new();
            match stdout.read_line(&mut raw).await {
                Ok(0) => {
                    return Err(CoreError::Mcp(
                        "MCP server process exited (EOF on stdout)".to_string(),
                    ));
                }
                Ok(_) => {}
                Err(e) => return Err(CoreError::Io(e)),
            }
            let Ok(frame) = serde_json::from_str::<serde_json::Value>(raw.trim()) else {
                continue; // skip non-JSON lines
            };
            if !frame.get("id").is_some_and(|v| v.as_u64() == Some(id)) {
                continue; // notification or another request's response
            }
            return result_of(&frame);
        }
    }

    async fn notify(&self, method: &str, params: serde_json::Value) -> CoreResult<()> {
        let line =
            serde_json::to_string(&notification_body(method, params)).map_err(CoreError::Json)?;
        let mut stdin = self.stdin.lock().await;
        stdin
            .write_all(line.as_bytes())
            .await
            .map_err(CoreError::Io)?;
        stdin.write_all(b"\n").await.map_err(CoreError::Io)?;
        stdin.flush().await.map_err(CoreError::Io)
    }
}

impl McpClient for McpStdioClient {
    fn initialize(&self) -> McpFuture<'_, ()> {
        Box::pin(async move {
            self.request("initialize", initialize_params()).await?;
            self.notify("notifications/initialized", serde_json::json!({}))
                .await
        })
    }

    fn list_tools(&self) -> McpFuture<'_, Vec<McpTool>> {
        Box::pin(async move {
            let result = self.request("tools/list", serde_json::json!({})).await?;
            parse_tools(&result)
        })
    }

    fn call_tool(&self, name: &str, args: serde_json::Value) -> McpFuture<'_, ToolOutput> {
        let name = name.to_string();
        Box::pin(async move {
            let result = self
                .request(
                    "tools/call",
                    serde_json::json!({ "name": name, "arguments": args }),
                )
                .await?;
            Ok(parse_tool_result(&result))
        })
    }
}

impl Drop for McpStdioClient {
    fn drop(&mut self) {
        // `start_kill` is synchronous (SIGKILL on Unix) and safe in
        // Drop; the async `kill` would wait and must not run here.
        if let Ok(mut child) = self.child.try_lock() {
            if let Some(mut child) = child.take() {
                let _ = child.start_kill();
            }
        }
    }
}

// ---------------------------------------------------------------------
// Streamable HTTP transport
// ---------------------------------------------------------------------

pub struct McpHttpClient {
    url: String,
    client: reqwest::Client,
    session_id: Mutex<Option<String>>,
    next_id: AtomicU64,
}

impl McpHttpClient {
    pub fn new(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            client: reqwest::Client::new(),
            session_id: Mutex::new(None),
            next_id: AtomicU64::new(0),
        }
    }

    async fn post(&self, body: serde_json::Value) -> CoreResult<(Option<String>, String)> {
        let mut request = self
            .client
            .post(&self.url)
            .header(
                reqwest::header::ACCEPT,
                "application/json, text/event-stream",
            )
            .json(&body);
        if let Some(session) = self.session_id.lock().await.clone() {
            request = request.header("Mcp-Session-Id", session);
        }
        let response = request
            .send()
            .await
            .map_err(|e| CoreError::Mcp(format!("MCP HTTP request failed: {e}")))?;
        let session = response
            .headers()
            .get("Mcp-Session-Id")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        if let Some(session) = session.clone() {
            *self.session_id.lock().await = Some(session);
        }
        let status = response.status();
        let text = response
            .text()
            .await
            .map_err(|e| CoreError::Mcp(format!("failed to read MCP response: {e}")))?;
        if !status.is_success() {
            // Truncate by char, not byte: slicing at byte 200 can
            // land inside a multi-byte character and panic.
            let preview: String = text.chars().take(200).collect();
            return Err(CoreError::Mcp(format!("MCP HTTP {status}: {preview}")));
        }
        Ok((session, text))
    }

    async fn request(
        &self,
        method: &str,
        params: serde_json::Value,
    ) -> CoreResult<serde_json::Value> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        let (_, text) = self.post(request_body(id, method, params)).await?;
        let frame = if text.trim_start().starts_with('{') {
            serde_json::from_str(&text).map_err(CoreError::Json)?
        } else {
            // SSE: first `data:` frame carrying a result or error.
            let mut found = None;
            for line in text.lines() {
                if let Some(data) = line.strip_prefix("data:") {
                    if let Ok(value) = serde_json::from_str::<serde_json::Value>(data.trim()) {
                        if value.get("result").is_some() || value.get("error").is_some() {
                            found = Some(value);
                            break;
                        }
                    }
                }
            }
            found.ok_or_else(|| {
                CoreError::Mcp("SSE response had no result/error frame".to_string())
            })?
        };
        result_of(&frame)
    }
}

impl McpClient for McpHttpClient {
    fn initialize(&self) -> McpFuture<'_, ()> {
        Box::pin(async move {
            self.request("initialize", initialize_params()).await?;
            let _ = self
                .post(notification_body(
                    "notifications/initialized",
                    serde_json::json!({}),
                ))
                .await;
            Ok(())
        })
    }

    fn list_tools(&self) -> McpFuture<'_, Vec<McpTool>> {
        Box::pin(async move {
            let result = self.request("tools/list", serde_json::json!({})).await?;
            parse_tools(&result)
        })
    }

    fn call_tool(&self, name: &str, args: serde_json::Value) -> McpFuture<'_, ToolOutput> {
        let name = name.to_string();
        Box::pin(async move {
            let result = self
                .request(
                    "tools/call",
                    serde_json::json!({ "name": name, "arguments": args }),
                )
                .await?;
            Ok(parse_tool_result(&result))
        })
    }
}

// ---------------------------------------------------------------------
// Tool adapter + factory
// ---------------------------------------------------------------------

/// Exposes one MCP tool as a local [`Tool`], namespaced as
/// `mcp__<server>__<tool>`. Always [`PermissionClass::Mutating`] —
/// MCP tools go through the allowlist gate like shell tools.
pub struct McpToolAdapter {
    client: Arc<dyn McpClient>,
    namespaced: String,
    tool: McpTool,
}

impl McpToolAdapter {
    pub fn new(client: Arc<dyn McpClient>, server_name: impl Into<String>, tool: McpTool) -> Self {
        let server_name = server_name.into();
        let namespaced = format!("mcp__{}__{}", server_name, tool.name);
        Self {
            client,
            namespaced,
            tool,
        }
    }
}

impl Tool for McpToolAdapter {
    fn name(&self) -> &str {
        &self.namespaced
    }

    fn description(&self) -> &str {
        &self.tool.description
    }

    fn permission(&self) -> PermissionClass {
        PermissionClass::Mutating
    }

    fn json_schema(&self) -> serde_json::Value {
        self.tool.json_schema.clone()
    }

    fn call<'a>(
        &'a self,
        args: serde_json::Value,
        _ctx: &'a ToolContext,
    ) -> Pin<Box<dyn Future<Output = CoreResult<ToolOutput>> + Send + 'a>> {
        let client = Arc::clone(&self.client);
        let name = self.tool.name.clone();
        Box::pin(async move { client.call_tool(&name, args).await })
    }
}

/// Build a client for one configured server.
pub fn connect(config: &McpServerConfig) -> CoreResult<Arc<dyn McpClient>> {
    match config {
        McpServerConfig::Stdio { command, args, .. } => {
            Ok(Arc::new(McpStdioClient::spawn(command, args)?))
        }
        McpServerConfig::Http { url, .. } => Ok(Arc::new(McpHttpClient::new(url.clone()))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::McpServerConfig;
    use crate::tools::Tool;
    use std::sync::Mutex as StdMutex;
    use wiremock::matchers::{body_string_contains, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    // --- stdio against a scripted Python fake server -----------------

    const FAKE_SERVER: &str = r#"#!/usr/bin/env python3
import sys, json
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    try:
        req = json.loads(line)
    except Exception:
        continue
    if "id" not in req:
        continue
    method = req.get("method")
    rid = req["id"]
    if method == "initialize":
        print("not json at all", flush=True)
        print(json.dumps({"jsonrpc": "2.0", "method": "notifications/message", "params": {}}), flush=True)
        print(json.dumps({"jsonrpc": "2.0", "id": rid, "result": {"protocolVersion": "2025-03-26", "capabilities": {}, "serverInfo": {"name": "fake", "version": "0.1"}}}), flush=True)
    elif method == "tools/list":
        print(json.dumps({"jsonrpc": "2.0", "id": rid, "result": {"tools": [{"name": "echo", "description": "echoes", "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}}}}]}}), flush=True)
    elif method == "tools/call":
        if req["params"]["name"] == "boom":
            print(json.dumps({"jsonrpc": "2.0", "id": rid, "error": {"code": -32602, "message": "boom failed"}}), flush=True)
        else:
            print(json.dumps({"jsonrpc": "2.0", "id": rid, "result": {"content": [{"type": "text", "text": "got: " + req["params"]["arguments"].get("text", "")}], "isError": False}}), flush=True)
"#;

    const HANG_SERVER: &str = r#"#!/usr/bin/env python3
import sys, time
sys.stdin.readline()  # accept initialize, never reply
time.sleep(30)
"#;

    #[tokio::test]
    async fn stdio_request_times_out_instead_of_blocking() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("hang_mcp.py");
        std::fs::write(&script, HANG_SERVER).unwrap();
        let client = McpStdioClient::spawn_with_timeout(
            "python3",
            &[script.to_string_lossy().into_owned()],
            Duration::from_millis(200),
        )
        .unwrap();
        let started = std::time::Instant::now();
        let err = client.initialize().await.unwrap_err();
        let CoreError::Mcp(m) = &err else {
            panic!("expected Mcp error, got {err:?}")
        };
        assert!(m.contains("timed out"), "{err:?}");
        assert!(started.elapsed() < Duration::from_secs(3));
    }

    #[tokio::test]
    async fn http_error_body_with_non_ascii_does_not_panic() {
        let server = http_server().await;
        Mock::given(method("POST"))
            .and(path("/mcp"))
            .respond_with(ResponseTemplate::new(500).set_body_string("€".repeat(300)))
            .mount(&server)
            .await;
        let client = McpHttpClient::new(format!("{}/mcp", server.uri()));
        let err = client.initialize().await.unwrap_err();
        let CoreError::Mcp(m) = &err else {
            panic!("expected Mcp error, got {err:?}")
        };
        assert!(m.contains("MCP HTTP 500"), "{err:?}");
    }

    #[tokio::test]
    async fn stdio_round_trip_and_error() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("fake_mcp.py");
        std::fs::write(&script, FAKE_SERVER).unwrap();
        let config = McpServerConfig::Stdio {
            name: "fake".to_string(),
            command: "python3".to_string(),
            args: vec![script.to_string_lossy().into_owned()],
        };
        let client = connect(&config).unwrap();
        client.initialize().await.unwrap();
        let tools = client.list_tools().await.unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name, "echo");
        assert_eq!(tools[0].description, "echoes");
        let output = client
            .call_tool("echo", serde_json::json!({ "text": "hi" }))
            .await
            .unwrap();
        assert_eq!(output.content, "got: hi");
        assert!(!output.is_error);
        let err = client
            .call_tool("boom", serde_json::json!({}))
            .await
            .unwrap_err();
        assert!(
            matches!(err, CoreError::Mcp(ref m) if m.contains("-32602") && m.contains("boom failed")),
            "got {err:?}"
        );
    }

    // --- HTTP against wiremock ---------------------------------------

    async fn http_server() -> MockServer {
        MockServer::start().await
    }

    fn json_result(id: u64, result: serde_json::Value) -> serde_json::Value {
        serde_json::json!({ "jsonrpc": "2.0", "id": id, "result": result })
    }

    #[tokio::test]
    async fn http_json_response_and_session_header_echo() {
        let server = http_server().await;
        Mock::given(method("POST"))
            .and(path("/mcp"))
            .and(body_string_contains("\"method\":\"initialize\""))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("Mcp-Session-Id", "sess-123")
                    .set_body_json(json_result(
                        1,
                        serde_json::json!({
                            "protocolVersion": "2025-03-26",
                            "capabilities": {},
                            "serverInfo": { "name": "fake", "version": "0.1" }
                        }),
                    )),
            )
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/mcp"))
            .and(body_string_contains("\"notifications/initialized\""))
            .respond_with(ResponseTemplate::new(202))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/mcp"))
            .and(body_string_contains("\"tools/call\""))
            .respond_with(ResponseTemplate::new(200).set_body_json(json_result(
                2,
                serde_json::json!({
                    "content": [{ "type": "text", "text": "http ok" }],
                    "isError": false
                }),
            )))
            .expect(1)
            .mount(&server)
            .await;

        let client = McpHttpClient::new(format!("{}/mcp", server.uri()));
        client.initialize().await.unwrap();
        let output = client
            .call_tool("echo", serde_json::json!({ "text": "hi" }))
            .await
            .unwrap();
        assert_eq!(output.content, "http ok");

        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 3);
        for req in &requests[1..] {
            assert_eq!(
                req.headers
                    .get("Mcp-Session-Id")
                    .and_then(|v| v.to_str().ok()),
                Some("sess-123"),
                "later requests must echo the session header"
            );
        }
    }

    #[tokio::test]
    async fn http_sse_response() {
        let server = http_server().await;
        Mock::given(method("POST"))
            .and(path("/mcp"))
            .and(body_string_contains("\"method\":\"initialize\""))
            .respond_with(ResponseTemplate::new(200).set_body_json(json_result(
                1,
                serde_json::json!({ "protocolVersion": "2025-03-26", "capabilities": {} }),
            )))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/mcp"))
            .and(body_string_contains("\"notifications/initialized\""))
            .respond_with(ResponseTemplate::new(202))
            .mount(&server)
            .await;
        let sse = format!(
            "data: {}\n\n",
            serde_json::json!({
                "jsonrpc": "2.0",
                "id": 2,
                "result": {
                    "content": [{ "type": "text", "text": "sse ok" }],
                    "isError": true
                }
            })
        );
        Mock::given(method("POST"))
            .and(path("/mcp"))
            .and(body_string_contains("\"tools/call\""))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("Content-Type", "text/event-stream")
                    .set_body_raw(sse, "text/event-stream"),
            )
            .mount(&server)
            .await;

        let client = McpHttpClient::new(format!("{}/mcp", server.uri()));
        client.initialize().await.unwrap();
        let output = client
            .call_tool("echo", serde_json::json!({}))
            .await
            .unwrap();
        assert_eq!(output.content, "sse ok");
        assert!(output.is_error);
    }

    // --- adapter ------------------------------------------------------

    struct StubClient {
        calls: StdMutex<Vec<(String, serde_json::Value)>>,
    }

    impl McpClient for StubClient {
        fn initialize(&self) -> McpFuture<'_, ()> {
            Box::pin(async { Ok(()) })
        }

        fn list_tools(&self) -> McpFuture<'_, Vec<McpTool>> {
            Box::pin(async { Ok(vec![]) })
        }

        fn call_tool(&self, name: &str, args: serde_json::Value) -> McpFuture<'_, ToolOutput> {
            self.calls.lock().unwrap().push((name.to_string(), args));
            Box::pin(async {
                Ok(ToolOutput {
                    content: "stubbed".to_string(),
                    is_error: true,
                })
            })
        }
    }

    #[tokio::test]
    async fn adapter_namespaces_and_maps_is_error() {
        let stub = Arc::new(StubClient {
            calls: StdMutex::new(Vec::new()),
        });
        let adapter = McpToolAdapter::new(
            stub.clone(),
            "fs",
            McpTool {
                name: "read".to_string(),
                description: "reads".to_string(),
                json_schema: serde_json::json!({ "type": "object" }),
            },
        );
        assert_eq!(adapter.name(), "mcp__fs__read");
        assert_eq!(adapter.permission(), PermissionClass::Mutating);
        let ctx = ToolContext::new(std::env::temp_dir());
        let output = adapter
            .call(serde_json::json!({ "path": "x" }), &ctx)
            .await
            .unwrap();
        assert!(output.is_error);
        assert_eq!(output.content, "stubbed");
        assert_eq!(
            stub.calls.lock().unwrap().as_slice(),
            [("read".to_string(), serde_json::json!({ "path": "x" }))]
        );
    }
}
