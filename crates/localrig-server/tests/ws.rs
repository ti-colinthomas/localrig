//! End-to-end WebSocket tests against a real server bound to a
//! loopback port, with a scripted fake `ModelProvider`.

use futures_util::{SinkExt, StreamExt};
use localrig_core::tools::ToolRegistry;
use localrig_core::{
    ChatRequest, CoreResult, FileSessionStore, ModelProvider, PermissionGate, StreamEvent, ToolCall,
};
use localrig_server::{app, AppState};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, Once};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::Message;

#[derive(Clone)]
struct FakeProvider {
    scripts: Arc<Mutex<VecDeque<Vec<StreamEvent>>>>,
}

impl FakeProvider {
    fn new(scripts: Vec<Vec<StreamEvent>>) -> Self {
        Self {
            scripts: Arc::new(Mutex::new(scripts.into_iter().collect())),
        }
    }
}

impl ModelProvider for FakeProvider {
    fn name(&self) -> &str {
        "fake"
    }

    fn chat(
        &self,
        _req: ChatRequest,
    ) -> impl Future<
        Output = CoreResult<
            Pin<Box<dyn futures_util::Stream<Item = CoreResult<StreamEvent>> + Send>>,
        >,
    > + Send {
        let script = self.scripts.lock().unwrap().pop_front().unwrap_or_default();
        async move {
            let stream: Pin<Box<dyn futures_util::Stream<Item = CoreResult<StreamEvent>> + Send>> =
                Box::pin(futures_util::stream::iter(script.into_iter().map(Ok)));
            Ok(stream)
        }
    }
}

static HOME_SET: Once = Once::new();

fn ensure_home() {
    HOME_SET.call_once(|| {
        std::env::set_var(
            "LOCALRIG_HOME",
            std::env::temp_dir().join(format!("localrig-ws-test-{}", std::process::id())),
        );
    });
}

async fn start_server<P: ModelProvider + Clone + 'static>(provider: P) -> (u16, Arc<AppState<P>>) {
    ensure_home();
    let state = Arc::new(AppState {
        store: Arc::new(FileSessionStore::new().unwrap()),
        tools: ToolRegistry::new(),
        gate: PermissionGate::default(),
        model: "fake-model".to_string(),
        workspace_root: std::env::temp_dir(),
        provider,
        system_prompt: None,
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let state_for_server = state.clone();
    tokio::spawn(async move {
        axum::serve(listener, app(state_for_server, "test-token"))
            .await
            .unwrap();
    });
    (port, state)
}

async fn connect(
    port: u16,
    path: &str,
) -> impl futures_util::Stream<Item = Result<Message, tokio_tungstenite::tungstenite::Error>>
       + futures_util::Sink<Message, Error = tokio_tungstenite::tungstenite::Error>
       + Unpin {
    let mut request = format!("ws://127.0.0.1:{port}{path}")
        .into_client_request()
        .unwrap();
    request
        .headers_mut()
        .insert("x-localrig-token", HeaderValue::from_static("test-token"));
    let (stream, _) = tokio_tungstenite::connect_async(request).await.unwrap();
    stream
}

async fn next_event<S>(ws: &mut S) -> Value
where
    S: futures_util::Stream<Item = Result<Message, tokio_tungstenite::tungstenite::Error>> + Unpin,
{
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match ws.next().await {
                Some(Ok(Message::Text(text))) => {
                    let value: Value = serde_json::from_str(&text).unwrap();
                    assert_eq!(value["type"], "agent_event", "frame: {text}");
                    return value["event"].clone();
                }
                Some(Ok(_)) => continue,
                other => panic!("unexpected frame: {other:?}"),
            }
        }
    })
    .await
    .expect("timed out waiting for agent event")
}

async fn http(port: u16, method: &str, path: &str) -> (u16, String) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    stream
        .write_all(
            format!("{method} {path} HTTP/1.1\r\nhost: 127.0.0.1:{port}\r\nx-localrig-token: test-token\r\nconnection: close\r\n\r\n")
            .as_bytes(),
        )
        .await
        .unwrap();
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).await.unwrap();
    let text = String::from_utf8(buf).unwrap();
    let status: u16 = text.split_whitespace().nth(1).unwrap().parse().unwrap();
    let body = text.split("\r\n\r\n").nth(1).unwrap_or("").to_string();
    (status, body)
}

#[tokio::test]
async fn chat_streams_text_deltas_then_done() {
    let (port, state) = start_server(FakeProvider::new(vec![vec![
        StreamEvent::TextDelta("hello ".to_string()),
        StreamEvent::TextDelta("world".to_string()),
        StreamEvent::Done,
    ]]))
    .await;
    let session_id = state.store.create("fake-model").await.unwrap();
    let mut ws = connect(port, "/ws/chat").await;
    ws.send(
        json!({
            "type": "user_message",
            "session_id": session_id.to_string(),
            "content": "hi",
        })
        .to_string()
        .into(),
    )
    .await
    .unwrap();
    assert_eq!(next_event(&mut ws).await, json!({ "text_delta": "hello " }));
    assert_eq!(next_event(&mut ws).await, json!({ "text_delta": "world" }));
    assert_eq!(next_event(&mut ws).await, json!("done"));
}

#[tokio::test]
async fn approval_denial_skips_tool_and_streams_back() {
    let (port, state) = start_server(FakeProvider::new(vec![
        vec![
            StreamEvent::ToolCall(ToolCall {
                id: "call-1".to_string(),
                name: "run_command".to_string(),
                arguments: json!({ "command": "echo should-not-run" }),
            }),
            StreamEvent::Done,
        ],
        vec![StreamEvent::Done],
    ]))
    .await;
    let session_id = state.store.create("fake-model").await.unwrap();
    let mut ws = connect(port, "/ws/chat").await;
    ws.send(
        json!({
            "type": "user_message",
            "session_id": session_id.to_string(),
            "content": "run it",
        })
        .to_string()
        .into(),
    )
    .await
    .unwrap();
    // ToolCallStarted, then ApprovalRequested with an id to answer.
    let started = next_event(&mut ws).await;
    assert_eq!(started["tool_call_started"]["name"], "run_command");
    let requested = next_event(&mut ws).await;
    let approval_id = requested["approval_requested"]["id"]
        .as_str()
        .expect("approval id")
        .to_string();
    ws.send(
        json!({ "type": "approval_response", "id": approval_id, "approved": false })
            .to_string()
            .into(),
    )
    .await
    .unwrap();
    let mut saw_denied = false;
    let mut saw_error_result = false;
    loop {
        let event = next_event(&mut ws).await;
        // Unit variants (Done) serialize as plain strings.
        if event == json!("done") {
            break;
        }
        let Value::Object(map) = &event else {
            panic!("expected object event, got {event}");
        };
        if map.contains_key("tool_call_denied") {
            saw_denied = true;
        } else if map.contains_key("tool_result") {
            saw_error_result = map["tool_result"]["is_error"].as_bool().unwrap_or(false);
        }
    }
    assert!(saw_denied, "expected a tool_call_denied event");
    assert!(saw_error_result, "expected an error tool_result");
}

#[tokio::test]
async fn terminal_echoes_command_output() {
    let (port, _) = start_server(FakeProvider::new(vec![])).await;
    let mut ws = connect(port, "/ws/terminal").await;
    ws.send(Message::Binary("echo hi\n".into())).await.unwrap();
    let mut accumulated = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline {
        let frame = tokio::time::timeout(Duration::from_secs(5), ws.next())
            .await
            .expect("timed out waiting for terminal output");
        if let Some(Ok(Message::Binary(bytes))) = frame {
            accumulated.extend_from_slice(&bytes);
            // `\r\nhi\r\n` is bash-specific: dash prints its prompt
            // between the echoed command and the output.
            if String::from_utf8_lossy(&accumulated).contains("hi\r\n") {
                return;
            }
        }
    }
    panic!(
        "expected shell output 'hi' in binary frames, got: {:?}",
        String::from_utf8_lossy(&accumulated)
    );
}

#[tokio::test]
async fn rest_sessions_create_then_list() {
    let (port, _) = start_server(FakeProvider::new(vec![])).await;
    let (status, body) = http(port, "POST", "/api/sessions").await;
    assert_eq!(status, 200);
    let created: Value = serde_json::from_str(&body).unwrap();
    let session_id = created["session_id"]
        .as_str()
        .expect("session_id in response")
        .to_string();
    let (status, body) = http(port, "GET", "/api/sessions").await;
    assert_eq!(status, 200);
    let listed: Vec<Value> = serde_json::from_str(&body).unwrap();
    assert!(
        listed
            .iter()
            .any(|entry| entry["id"].as_str() == Some(&session_id)),
        "created session {session_id} not in list: {body}"
    );
}
