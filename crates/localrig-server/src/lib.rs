//! HTTP/WebSocket boundary over `localrig-core` (issues #3, #16).
//!
//! Thin by design: handlers only construct core objects and
//! serialize frames. All agent/tool logic stays in `localrig-core`.
//! Security guards apply to every route, upgrades included.

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path as RoutePath, State};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::{
    routing::{get, post},
    Json, Router,
};
use futures_util::{SinkExt, StreamExt};
use localrig_core::tools::ToolRegistry;
use localrig_core::{
    connect_mcp as connect_mcp_client, AgentEvent, AgentLoop, ApprovalRequest, Approver, Config,
    CoreResult, EventSink, FileSessionStore, LoopConfig, McpServerConfig, McpToolAdapter,
    ModelProvider, OpenAiCompatibleProvider, PermissionGate, PtySession, SessionId, SessionStore,
};
use rust_embed::RustEmbed;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot, Mutex};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

pub const BIND: &str = "127.0.0.1";
pub const PORT: u16 = 8787;

#[derive(RustEmbed)]
#[folder = "../../frontend/dist/"]
struct Assets;

/// Server-side state, shared by every handler. `P` is the concrete
/// model provider (OpenAI-compatible in production, a fake in
/// tests); the trait is not object-safe, so it stays generic.
pub struct AppState<P: ModelProvider + Clone> {
    pub store: Arc<dyn SessionStore>,
    pub tools: ToolRegistry,
    pub gate: PermissionGate,
    pub model: String,
    pub workspace_root: PathBuf,
    pub provider: P,
    /// Base system prompt override resolved from `[system]` at
    /// startup; `None` uses the built-in default (issue #37).
    pub system_prompt: Option<String>,
}

impl<P: ModelProvider + Clone> AppState<P> {
    pub fn loop_config(&self) -> LoopConfig {
        LoopConfig {
            model: self.model.clone(),
            workspace_root: self.workspace_root.clone(),
            system_prompt: self.system_prompt.clone(),
            spill_dir: Some(localrig_core::paths::home().join("spill")),
            ..LoopConfig::default()
        }
    }
}

/// Built-in tools plus one [`McpToolAdapter`] per configured MCP
/// server tool. MCP failures are logged, never fatal.
pub async fn build_tools(config: &Config) -> ToolRegistry {
    use localrig_core::tools::builtin::*;
    let mut registry = ToolRegistry::new();
    registry.register(Arc::new(ReadFile));
    registry.register(Arc::new(WriteFile));
    registry.register(Arc::new(EditFile));
    registry.register(Arc::new(Patch));
    registry.register(Arc::new(Grep));
    registry.register(Arc::new(GlobSearch));
    registry.register(Arc::new(RunCommand));
    for server in &config.mcp.servers {
        let name = match server {
            McpServerConfig::Stdio { name, .. } | McpServerConfig::Http { name, .. } => {
                name.clone()
            }
        };
        let client = match connect_mcp_client(server) {
            Ok(client) => client,
            Err(e) => {
                eprintln!("warning: MCP server {name}: {e}");
                continue;
            }
        };
        if let Err(e) = client.initialize().await {
            eprintln!("warning: MCP server {name} initialize failed: {e}");
            continue;
        }
        match client.list_tools().await {
            Ok(tools) => {
                for tool in tools {
                    registry.register(Arc::new(McpToolAdapter::new(client.clone(), &name, tool)));
                }
            }
            Err(e) => eprintln!("warning: MCP server {name} tools/list failed: {e}"),
        }
    }
    registry
}

/// Production state from a loaded [`Config`].
pub async fn build_state(config: Config) -> AppState<OpenAiCompatibleProvider> {
    let model = std::env::var("LOCALRIG_MODEL").unwrap_or_else(|_| "local".to_string());
    let workspace_root = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let system_prompt = config.resolve_system_prompt(&workspace_root);
    AppState {
        store: Arc::new(FileSessionStore::new().expect("session store under ~/.localrig/sessions")),
        tools: build_tools(&config).await,
        gate: PermissionGate::from_config(&config.permissions),
        model,
        workspace_root,
        provider: OpenAiCompatibleProvider::new(config.models.base_url, config.models.api_key),
        system_prompt,
    }
}

// --- Security guards (#3) -------------------------------------------

/// Per-run credential, generated at startup and printed once.
#[derive(Clone)]
struct Guards {
    token: String,
}

fn host_allowed(host: &str) -> bool {
    let name = host.rsplit_once(':').map_or(host, |(name, _)| name);
    name == "127.0.0.1" || name == "localhost"
}

fn origin_allowed(origin: &str) -> bool {
    let Some(rest) = origin.strip_prefix("http://") else {
        return false;
    };
    let host = rest.split('/').next().unwrap_or("");
    host_allowed(host)
}

fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|v| v.to_str().ok())
}

/// Per-run token presented as the `x-localrig-token` header or, for
/// browser WebSockets (which cannot set custom headers), as the
/// `HttpOnly` cookie set by [`bootstrap`].
fn token_ok(headers: &HeaderMap, token: &str) -> bool {
    if header_str(headers, "x-localrig-token") == Some(token) {
        return true;
    }
    header_str(headers, "cookie").is_some_and(|cookies| {
        cookies
            .split(';')
            .any(|pair| pair.trim_start().strip_prefix("localrig_token=") == Some(token))
    })
}

async fn guard(
    State(state): State<Arc<Guards>>,
    req: axum::http::Request<axum::body::Body>,
    next: Next,
) -> Response {
    let headers = req.headers();
    match header_str(headers, "host") {
        Some(host) if host_allowed(host) => {}
        _ => return StatusCode::FORBIDDEN.into_response(),
    }
    if let Some(origin) = header_str(headers, "origin") {
        if !origin_allowed(origin) {
            return StatusCode::FORBIDDEN.into_response();
        }
    }
    let state_changing = matches!(
        req.method(),
        &Method::POST | &Method::PUT | &Method::PATCH | &Method::DELETE
    );
    let ws_upgrade =
        header_str(headers, "upgrade").is_some_and(|v| v.eq_ignore_ascii_case("websocket"));
    if (state_changing || ws_upgrade) && !token_ok(headers, &state.token) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    next.run(req).await
}

#[cfg(unix)]
pub fn write_token_file(path: &Path, token: &str) -> std::io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(token.as_bytes())
}

#[cfg(not(unix))]
pub fn write_token_file(path: &Path, token: &str) -> std::io::Result<()> {
    std::fs::write(path, token)
}

// --- Static assets ----------------------------------------------------

#[derive(Serialize)]
struct Health {
    ok: bool,
    model: String,
    workspace_root: String,
    tools: Vec<String>,
}

async fn health<P: ModelProvider + Clone>(State(state): State<Arc<AppState<P>>>) -> Json<Health> {
    Json(Health {
        ok: true,
        model: state.model.clone(),
        workspace_root: state.workspace_root.display().to_string(),
        tools: state
            .tools
            .specs()
            .into_iter()
            .map(|spec| spec.name)
            .collect(),
    })
}

/// Hand the per-run token to the same-origin page as an `HttpOnly`
/// session cookie, so fetch/WebSocket requests authenticate without
/// the token ever reaching JavaScript (no localStorage, no WS URL).
/// A `GET`, so the guard exempts it; Host/Origin checks still apply.
/// A non-browser local process could fetch it too, but it could
/// already read `~/.localrig/token` — this adds no new exposure.
async fn bootstrap(
    axum::extract::Extension(guards): axum::extract::Extension<Arc<Guards>>,
) -> Response {
    Response::builder()
        .header(
            "set-cookie",
            format!(
                "localrig_token={}; Path=/; HttpOnly; SameSite=Strict",
                guards.token
            ),
        )
        .body(axum::body::Body::from("ok"))
        .expect("static bootstrap response")
}

fn serve_asset(path: &str) -> Option<Response> {
    let key = if path.is_empty() || path == "/" {
        "index.html".to_string()
    } else {
        path.trim_start_matches('/').to_string()
    };
    let asset = Assets::get(&key).or_else(|| Assets::get("index.html"))?;
    let mime = mime_guess::from_path(&key)
        .first_or_octet_stream()
        .to_string();
    Response::builder()
        .header("Content-Type", mime)
        .body(axum::body::Body::from(asset.data.into_owned()))
        .ok()
}

async fn fallback(uri: axum::http::Uri) -> Response {
    let path = uri.path().to_string();
    if path.starts_with("/api/") || path.starts_with("/ws/") {
        return Response::builder()
            .status(StatusCode::NOT_FOUND)
            .body(axum::body::Body::empty())
            .expect("static 404 response");
    }
    serve_asset(&path).unwrap_or_else(|| {
        Response::builder()
            .status(StatusCode::SERVICE_UNAVAILABLE)
            .header("Content-Type", "text/plain; charset=utf-8")
            .body(axum::body::Body::from(format!(
                "localrig-server is running, but no frontend build was embedded.\n\
                 Build it first: cd frontend && npm install && npm run build\n\
                 (or use the dev server: npm run dev)\n\
                 localrig-core {}",
                localrig_core::VERSION
            )))
            .expect("static 503 response")
    })
}

// --- REST sessions ------------------------------------------------------

async fn create_session<P: ModelProvider + Clone>(
    State(state): State<Arc<AppState<P>>>,
) -> Result<Json<Value>, StatusCode> {
    let instruction_files = localrig_core::discover_instruction_files(&state.workspace_root)
        .iter()
        .map(|f| f.path.display().to_string())
        .collect();
    match state
        .store
        .create_with_instructions(&state.model, instruction_files)
        .await
    {
        Ok(id) => Ok(Json(json!({ "session_id": id.to_string() }))),
        Err(_) => Err(StatusCode::INTERNAL_SERVER_ERROR),
    }
}

async fn list_sessions<P: ModelProvider + Clone>(
    State(state): State<Arc<AppState<P>>>,
) -> Result<Json<Value>, StatusCode> {
    state
        .store
        .list()
        .await
        .map(|summaries| Json(json!(summaries)))
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}

async fn get_session<P: ModelProvider + Clone>(
    State(state): State<Arc<AppState<P>>>,
    RoutePath(id): RoutePath<SessionId>,
) -> Result<Json<Value>, StatusCode> {
    state.store.load(id).await.map_or_else(
        |e| {
            Err(if e.to_string().contains("no such session") {
                StatusCode::NOT_FOUND
            } else {
                StatusCode::INTERNAL_SERVER_ERROR
            })
        },
        |events| Ok(Json(json!(events))),
    )
}

async fn delete_session<P: ModelProvider + Clone>(
    State(state): State<Arc<AppState<P>>>,
    RoutePath(id): RoutePath<SessionId>,
) -> Result<StatusCode, StatusCode> {
    state
        .store
        .delete(id)
        .await
        .map(|()| StatusCode::NO_CONTENT)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}

// --- Chat WebSocket -----------------------------------------------------

type PendingApprovals = Arc<Mutex<HashMap<Uuid, oneshot::Sender<bool>>>>;

#[derive(Clone)]
struct WsApprover {
    pending: PendingApprovals,
}

/// Removes the pending entry when dropped, so a timeout (or a
/// cancelled `approve` future) never leaks the sender: a late
/// client response would otherwise find an entry that nobody
/// reads, and the map would grow forever.
struct ApprovalGuard {
    pending: PendingApprovals,
    id: Uuid,
}

impl Drop for ApprovalGuard {
    fn drop(&mut self) {
        if let Ok(mut map) = self.pending.try_lock() {
            map.remove(&self.id);
        }
    }
}

impl Approver for WsApprover {
    async fn approve(&self, req: ApprovalRequest) -> CoreResult<bool> {
        let (tx, rx) = oneshot::channel();
        let _guard = ApprovalGuard {
            pending: self.pending.clone(),
            id: req.id,
        };
        self.pending.lock().await.insert(req.id, tx);
        // 5-minute timeout counts as a denial.
        match tokio::time::timeout(Duration::from_secs(300), rx).await {
            Ok(Ok(approved)) => Ok(approved),
            _ => Ok(false),
        }
    }
}

#[derive(Clone)]
struct WsSink {
    tx: mpsc::UnboundedSender<Message>,
}

impl EventSink for WsSink {
    fn on_event(&self, event: AgentEvent) {
        if let Ok(frame) = serde_json::to_string(&json!({
            "type": "agent_event",
            "event": event,
        })) {
            let _ = self.tx.send(Message::Text(frame.into()));
        }
    }
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ChatFrame {
    UserMessage {
        session_id: SessionId,
        content: String,
    },
    ApprovalResponse {
        id: Uuid,
        approved: bool,
    },
    Cancel {
        session_id: SessionId,
    },
}

async fn chat_ws<P: ModelProvider + Clone + 'static>(
    ws: WebSocketUpgrade,
    State(state): State<Arc<AppState<P>>>,
) -> Response {
    ws.on_upgrade(move |socket| handle_chat(socket, state))
}

async fn handle_chat<P: ModelProvider + Clone + 'static>(
    socket: WebSocket,
    state: Arc<AppState<P>>,
) {
    let (mut sender, mut receiver) = socket.split();
    let (tx, mut rx) = mpsc::unbounded_channel::<Message>();
    tokio::spawn(async move {
        while let Some(message) = rx.recv().await {
            if sender.send(message).await.is_err() {
                break;
            }
        }
    });
    let sink = WsSink { tx };
    let pending: PendingApprovals = Arc::new(Mutex::new(HashMap::new()));
    let approver = WsApprover {
        pending: pending.clone(),
    };
    // Several runs of one session can overlap; each gets its own
    // token, keyed by run id, so a cancel hits every live run and
    // one run's completion never drops another run's token.
    type SessionCancels = HashMap<SessionId, Vec<(Uuid, CancellationToken)>>;
    let cancels: Arc<Mutex<SessionCancels>> = Arc::new(Mutex::new(HashMap::new()));
    while let Some(frame) = receiver.next().await {
        let Ok(Message::Text(text)) = frame else {
            continue;
        };
        match serde_json::from_str::<ChatFrame>(&text) {
            Ok(ChatFrame::UserMessage {
                session_id,
                content,
            }) => {
                let loop_ = AgentLoop::new(
                    state.provider.clone(),
                    state.tools.clone(),
                    state.gate.clone(),
                    approver.clone(),
                    state.loop_config(),
                )
                .with_session(state.store.clone());
                let cancel = CancellationToken::new();
                let run_id = Uuid::new_v4();
                cancels
                    .lock()
                    .await
                    .entry(session_id.clone())
                    .or_default()
                    .push((run_id, cancel.clone()));
                let sink = sink.clone();
                let cancels = cancels.clone();
                tokio::spawn(async move {
                    // Surface loop errors to the UI: `run` returns
                    // `Err` without emitting an `AgentEvent::Error`
                    // itself (it only records one in the session).
                    if let Err(e) = loop_
                        .run(session_id.clone(), &content, &sink, &cancel)
                        .await
                    {
                        sink.on_event(AgentEvent::Error(e));
                    }
                    let mut map = cancels.lock().await;
                    if let Some(runs) = map.get_mut(&session_id) {
                        runs.retain(|(id, _)| *id != run_id);
                        if runs.is_empty() {
                            map.remove(&session_id);
                        }
                    }
                });
            }
            Ok(ChatFrame::ApprovalResponse { id, approved }) => {
                if let Some(tx) = pending.lock().await.remove(&id) {
                    let _ = tx.send(approved);
                }
            }
            Ok(ChatFrame::Cancel { session_id }) => {
                if let Some(runs) = cancels.lock().await.get(&session_id) {
                    for (_, token) in runs {
                        token.cancel();
                    }
                }
            }
            Err(_) => {}
        }
    }
}

// --- Terminal WebSocket ---------------------------------------------------

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum TerminalFrame {
    Resize { rows: u16, cols: u16 },
}

async fn terminal_ws<P: ModelProvider + Clone + 'static>(
    ws: WebSocketUpgrade,
    State(state): State<Arc<AppState<P>>>,
) -> Response {
    ws.on_upgrade(move |socket| handle_terminal(socket, state))
}

async fn handle_terminal<P: ModelProvider + Clone + 'static>(
    socket: WebSocket,
    state: Arc<AppState<P>>,
) {
    let (mut sender, mut receiver) = socket.split();
    let mut pty = match PtySession::spawn("sh", &[], &state.workspace_root, 24, 80) {
        Ok(pty) => pty,
        Err(e) => {
            let _ = sender
                .send(Message::Text(format!("pty error: {e}").into()))
                .await;
            return;
        }
    };
    loop {
        tokio::select! {
            frame = receiver.next() => match frame {
                Some(Ok(Message::Binary(bytes))) => {
                    if pty.write(&bytes).is_err() {
                        break;
                    }
                }
                Some(Ok(Message::Text(text))) => {
                    if let Ok(TerminalFrame::Resize { rows, cols }) =
                        serde_json::from_str::<TerminalFrame>(&text)
                    {
                        let _ = pty.resize(rows, cols);
                    }
                }
                Some(Ok(Message::Ping(_))) => {
                    if sender.send(Message::Pong(Default::default())).await.is_err()
                    {
                        break;
                    }
                }
                _ => break,
            },
            _ = tokio::time::sleep(Duration::from_millis(8)) => {
                while let Some(chunk) = pty.try_recv() {
                    if sender.send(Message::Binary(chunk.into())).await.is_err() {
                        break;
                    }
                }
                // Stop polling once the shell has exited instead
                // of spinning on the 8 ms timer until disconnect.
                // `PtySession`'s `Drop` kills the process group.
                if pty.try_wait().is_some() {
                    break;
                }
            }
        }
    }
    let _ = pty.kill();
}

pub fn app<P>(state: Arc<AppState<P>>, token: &str) -> Router
where
    P: ModelProvider + Clone + 'static,
{
    let guards = Arc::new(Guards {
        token: token.to_string(),
    });
    Router::new()
        .route("/api/health", get(health))
        .route("/api/bootstrap", get(bootstrap))
        .route("/api/sessions", post(create_session).get(list_sessions))
        .route(
            "/api/sessions/{id}",
            get(get_session).delete(delete_session),
        )
        .route("/ws/chat", get(chat_ws))
        .route("/ws/terminal", get(terminal_ws))
        .fallback(fallback)
        .layer(axum::extract::Extension(guards.clone()))
        .layer(middleware::from_fn_with_state(guards, guard))
        .with_state(state)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use localrig_core::{ChatRequest, StreamEvent};
    use std::pin::Pin;
    use tower::ServiceExt;

    #[derive(Clone)]
    struct NoopProvider;

    impl ModelProvider for NoopProvider {
        fn name(&self) -> &str {
            "noop"
        }

        async fn chat(
            &self,
            _req: ChatRequest,
        ) -> CoreResult<Pin<Box<dyn futures_util::Stream<Item = CoreResult<StreamEvent>> + Send>>>
        {
            Ok(Box::pin(futures_util::stream::empty::<
                CoreResult<StreamEvent>,
            >()))
        }
    }

    fn test_state() -> Arc<AppState<NoopProvider>> {
        Arc::new(AppState {
            store: Arc::new(FileSessionStore::new().unwrap()),
            tools: ToolRegistry::new(),
            gate: PermissionGate::default(),
            model: "noop".to_string(),
            workspace_root: PathBuf::from("."),
            provider: NoopProvider,
            system_prompt: None,
        })
    }

    fn req(method: Method, uri: &str, token: Option<&str>) -> Request<Body> {
        let mut builder = Request::builder()
            .method(method)
            .uri(uri)
            .header("host", "127.0.0.1:8787");
        if let Some(token) = token {
            builder = builder.header("x-localrig-token", token);
        }
        builder.body(Body::empty()).unwrap()
    }

    #[tokio::test]
    async fn health_returns_ok() {
        let response = app(test_state(), "test-token")
            .oneshot(req(Method::GET, "/api/health", None))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn unknown_api_path_is_404() {
        let response = app(test_state(), "test-token")
            .oneshot(req(Method::GET, "/api/nope", None))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn disallowed_host_is_rejected() {
        let response = app(test_state(), "test-token")
            .oneshot(
                Request::builder()
                    .uri("/api/health")
                    .header("host", "evil.example.com:8787")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn disallowed_origin_is_rejected() {
        let response = app(test_state(), "test-token")
            .oneshot(
                Request::builder()
                    .uri("/api/health")
                    .header("host", "127.0.0.1:8787")
                    .header("origin", "https://evil.example.com")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn state_changing_request_requires_token() {
        let denied = app(test_state(), "test-token")
            .oneshot(req(Method::POST, "/api/sessions", None))
            .await
            .unwrap();
        assert_eq!(denied.status(), StatusCode::UNAUTHORIZED);
        // With the token the guard passes; the route is GET-only -> 405.
        let allowed = app(test_state(), "test-token")
            .oneshot(req(Method::POST, "/api/health", Some("test-token")))
            .await
            .unwrap();
        assert_eq!(allowed.status(), StatusCode::METHOD_NOT_ALLOWED);
    }

    #[tokio::test]
    async fn websocket_upgrade_requires_token() {
        let upgrade = Request::builder()
            .uri("/ws/chat")
            .header("host", "127.0.0.1:8787")
            .header("upgrade", "websocket")
            .body(Body::empty())
            .unwrap();
        let denied = app(test_state(), "test-token")
            .oneshot(upgrade)
            .await
            .unwrap();
        assert_eq!(denied.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn health_reports_model_workspace_and_tools() {
        let state = test_state();
        let response = app(state, "test-token")
            .oneshot(req(Method::GET, "/api/health", None))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = String::from_utf8(
            axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        let value: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(value["ok"], true);
        assert_eq!(value["model"], "noop");
        assert_eq!(value["workspace_root"], ".");
        assert_eq!(value["tools"], serde_json::json!([]));
    }

    #[tokio::test]
    async fn get_and_delete_session_round_trip() {
        let state = test_state();
        let created = app(state.clone(), "test-token")
            .oneshot(req(Method::POST, "/api/sessions", Some("test-token")))
            .await
            .unwrap();
        assert_eq!(created.status(), StatusCode::OK);
        let body = String::from_utf8(
            axum::body::to_bytes(created.into_body(), usize::MAX)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        let id = serde_json::from_str::<serde_json::Value>(&body).unwrap()["session_id"]
            .as_str()
            .unwrap()
            .to_string();

        let loaded = app(state.clone(), "test-token")
            .oneshot(req(Method::GET, &format!("/api/sessions/{id}"), None))
            .await
            .unwrap();
        assert_eq!(loaded.status(), StatusCode::OK);
        let events: Vec<serde_json::Value> = serde_json::from_slice(
            &axum::body::to_bytes(loaded.into_body(), usize::MAX)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(events.len(), 1); // header only

        // Malformed ids are rejected at deserialization (400) and
        // never reach the filesystem; a well-formed but unknown
        // id is a 404.
        let malformed = app(state.clone(), "test-token")
            .oneshot(req(Method::GET, "/api/sessions/doesnotexist", None))
            .await
            .unwrap();
        assert_eq!(malformed.status(), StatusCode::BAD_REQUEST);
        let missing = app(state.clone(), "test-token")
            .oneshot(req(
                Method::GET,
                "/api/sessions/0123456789abcdef0123456789abcdef",
                None,
            ))
            .await
            .unwrap();
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);

        let deleted = app(state.clone(), "test-token")
            .oneshot(req(
                Method::DELETE,
                &format!("/api/sessions/{id}"),
                Some("test-token"),
            ))
            .await
            .unwrap();
        assert_eq!(deleted.status(), StatusCode::NO_CONTENT);
        let gone = app(state, "test-token")
            .oneshot(req(Method::GET, &format!("/api/sessions/{id}"), None))
            .await
            .unwrap();
        assert_eq!(gone.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn bootstrap_sets_httponly_cookie() {
        let response = app(test_state(), "test-token")
            .oneshot(req(Method::GET, "/api/bootstrap", None))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let cookie = response
            .headers()
            .get("set-cookie")
            .and_then(|v| v.to_str().ok())
            .unwrap();
        assert_eq!(
            cookie,
            "localrig_token=test-token; Path=/; HttpOnly; SameSite=Strict"
        );
    }

    #[tokio::test]
    async fn cookie_token_satisfies_state_changing_requests() {
        let allowed = app(test_state(), "test-token")
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/health")
                    .header("host", "127.0.0.1:8787")
                    .header("cookie", "other=1; localrig_token=test-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        // Guard passes; route is GET-only.
        assert_eq!(allowed.status(), StatusCode::METHOD_NOT_ALLOWED);

        let denied = app(test_state(), "test-token")
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/health")
                    .header("host", "127.0.0.1:8787")
                    .header("cookie", "localrig_token=wrong")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(denied.status(), StatusCode::UNAUTHORIZED);
    }

    #[cfg(unix)]
    #[test]
    fn token_file_is_written_with_0600() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("token");
        write_token_file(&path, "secret").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "secret");
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
}
