# localrig

A local agentic AI harness for local models. Rig a model you already run
(Ollama, llama.cpp, vLLM) into an agent on your own hardware — nothing
leaves the machine.

**Phase 1: Linux and macOS first. Windows in a later phase.**
Single Rust binary, UI served on `127.0.0.1:8787`.

## Architecture

```mermaid
flowchart TB
    subgraph UI["Embedded frontend — Svelte 5 / Preact (baked into binary)"]
        CHAT["Chat + tool-call cards"]
        DIFF["Diff viewer"]
        TERM["xterm.js terminal (lazy-loaded)"]
    end
    subgraph SRV["Axum server — 127.0.0.1:8787"]
        REST["REST endpoints"]
        WS["WebSocket: streaming, tool events, terminal"]
        GUARD["Security guard: Host/Origin allowlist + per-run token"]
    end
    subgraph CORE["Rust core crate (UI-agnostic, headless-testable)"]
        LOOP["Agent loop"]
        TOOLS["Tool registry + permission gate"]
        MCP["MCP client"]
        PTY["PTY (portable-pty)"]
    end
    MODELS["Local models: Ollama / llama.cpp / vLLM"]

    UI <-->|HTTP + WebSocket| GUARD
    GUARD --> REST
    GUARD --> WS
    REST --> CORE
    WS --> CORE
    CORE -->|HTTP streaming| MODELS
    PTY -.->|bytes via WS| TERM
```

- **Rust core** — agent loop, tools with permission gating, MCP client,
  model adapters, PTY. Testable without a UI.
- **Axum server** — serves the embedded frontend, REST, and WebSocket.
- **Embedded frontend** — built by Vite, baked into the binary at compile
  time. No Node.js at runtime, no loose files to ship.
- **RAM first** — the model already eats the budget. The server targets
  ~15–40 MB idle; the total (server + browser) is measured, not assumed.
- **Loopback only** — binds `127.0.0.1:8787` only. `Host`/`Origin`
  allowlist and a per-run token guard against DNS-rebinding and CSRF.

## Status

Phase 1 (Rust core + Axum + embedded frontend) is in progress. See
[issue #1](https://github.com/ti-colinthomas/localrig/issues/1).

## Development

The issue tracker is the source of truth. **No code without an issue
referencing the functionality.** Use the provided templates:
epic, bug, chore, release, spike, subtask.

## License

Apache-2.0. See [LICENSE](LICENSE).
