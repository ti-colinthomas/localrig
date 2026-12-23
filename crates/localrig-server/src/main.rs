//! Thin HTTP/WebSocket boundary over `localrig-core`.
//!
//! Scaffold only (#2): serves the embedded frontend and `/api/health`.
//! Chat/terminal WebSockets, security guards (#3), and core wiring (#16)
//! land in later issues. No agent or tool logic lives here.

use axum::{routing::get, Json, Router};
use rust_embed::RustEmbed;
use serde::Serialize;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};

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

fn app() -> Router {
    Router::new()
        .route("/api/health", get(health))
        .fallback(fallback)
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
    println!("localrig-server listening on http://{BIND}:{port}");
    axum::serve(listener, app()).await.expect("server error");
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use tower::ServiceExt;

    #[tokio::test]
    async fn health_returns_ok() {
        let response = app()
            .oneshot(
                Request::builder()
                    .uri("/api/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn unknown_api_path_is_404() {
        let response = app()
            .oneshot(
                Request::builder()
                    .uri("/api/nope")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }
}
