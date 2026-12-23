//! Thin HTTP/WebSocket boundary over `localrig-core`.
//!
//! Serves the embedded frontend and `/api/health`; chat/terminal
//! WebSockets land in #16. Security guards (#3): loopback bind,
//! Host/Origin allowlists, and a per-run token on state-changing
//! requests and WebSocket upgrades. No agent or tool logic lives here.

use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::{routing::get, Json, Router};
use rust_embed::RustEmbed;
use serde::Serialize;
use std::io::Write as _;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::Path;
use std::sync::Arc;

const BIND: &str = "127.0.0.1";
const PORT: u16 = 8787;

#[derive(RustEmbed)]
#[folder = "../../frontend/dist/"]
struct Assets;

#[derive(Serialize)]
struct Health {
    ok: bool,
}

async fn health() -> Json<Health> {
    Json(Health { ok: true })
}

fn serve_asset(path: &str) -> Option<axum::response::Response> {
    let key = if path.is_empty() || path == "/" {
        "index.html".to_string()
    } else {
        path.trim_start_matches('/').to_string()
    };
    let asset = Assets::get(&key).or_else(|| Assets::get("index.html"))?;
    let mime = mime_guess::from_path(&key)
        .first_or_octet_stream()
        .to_string();
    axum::response::Response::builder()
        .header("Content-Type", mime)
        .body(axum::body::Body::from(asset.data.into_owned()))
        .ok()
}

async fn fallback(uri: axum::http::Uri) -> axum::response::Response {
    let path = uri.path().to_string();
    if path.starts_with("/api/") || path.starts_with("/ws/") {
        return axum::response::Response::builder()
            .status(axum::http::StatusCode::NOT_FOUND)
            .body(axum::body::Body::empty())
            .expect("static 404 response");
    }
    serve_asset(&path).unwrap_or_else(|| {
        axum::response::Response::builder()
            .status(axum::http::StatusCode::SERVICE_UNAVAILABLE)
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
    if (state_changing || ws_upgrade)
        && header_str(headers, "x-localrig-token") != Some(state.token.as_str())
    {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    next.run(req).await
}

#[cfg(unix)]
fn write_token_file(path: &Path, token: &str) -> std::io::Result<()> {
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
fn write_token_file(path: &Path, token: &str) -> std::io::Result<()> {
    std::fs::write(path, token)
}

fn app(token: &str) -> Router {
    Router::new()
        .route("/api/health", get(health))
        .fallback(fallback)
        .layer(middleware::from_fn_with_state(
            Arc::new(Guards {
                token: token.to_string(),
            }),
            guard,
        ))
}

#[tokio::main]
async fn main() {
    // Default is the spec port; LOCALRIG_PORT exists only so the server can
    // be run when :8787 is taken (e.g. by a dev tool). Binding stays loopback.
    let port = std::env::var("LOCALRIG_PORT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(PORT);
    let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)), port);
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .expect("bind 127.0.0.1:8787");
    let token = uuid::Uuid::new_v4().simple().to_string();
    println!("localrig-server listening on http://{BIND}:{port}");
    println!("localrig token: {token}");
    let token_path = localrig_core::paths::home().join("token");
    if let Some(parent) = token_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Err(e) = write_token_file(&token_path, &token) {
        eprintln!(
            "warning: could not write token file {}: {e}",
            token_path.display()
        );
    }
    axum::serve(listener, app(&token))
        .await
        .expect("server error");
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use tower::ServiceExt;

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
        let response = app("test-token")
            .oneshot(req(Method::GET, "/api/health", None))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn unknown_api_path_is_404() {
        let response = app("test-token")
            .oneshot(req(Method::GET, "/api/nope", None))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn disallowed_host_is_rejected() {
        let response = app("test-token")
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
        let response = app("test-token")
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
        let denied = app("test-token")
            .oneshot(req(Method::POST, "/api/health", None))
            .await
            .unwrap();
        assert_eq!(denied.status(), StatusCode::UNAUTHORIZED);
        // With the token the guard passes; the route is GET-only -> 405.
        let allowed = app("test-token")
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
        let denied = app("test-token").oneshot(upgrade).await.unwrap();
        assert_eq!(denied.status(), StatusCode::UNAUTHORIZED);
        let with_token = Request::builder()
            .uri("/ws/chat")
            .header("host", "127.0.0.1:8787")
            .header("upgrade", "websocket")
            .header("x-localrig-token", "test-token")
            .body(Body::empty())
            .unwrap();
        let allowed = app("test-token").oneshot(with_token).await.unwrap();
        assert_eq!(allowed.status(), StatusCode::NOT_FOUND);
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
