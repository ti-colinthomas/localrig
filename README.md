# localrig

A local agentic AI harness for local models. Rig a model you already run
(Ollama, llama.cpp, vLLM) into an agent on your own hardware — nothing
leaves the machine.

**Phase 1: Linux and macOS first. Windows in a later phase.**
Single Rust binary, UI served on `127.0.0.1:8787`.

## Architecture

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
