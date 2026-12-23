//! Binary entry point: load config once, build server state,
//! print the per-run token, bind loopback only. All serving
//! logic lives in `localrig_server` (issue #16).

use localrig_server::{app, build_state, write_token_file, BIND, PORT};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;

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
    let config = localrig_core::Config::load().expect("load config.toml");
    let state = Arc::new(build_state(config).await);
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
    axum::serve(listener, app(state, &token))
        .await
        .expect("server error");
}
