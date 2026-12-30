# Glint Core

> **Open-source local-first Rust engine & CLI for inspecting AI Agents, LLM prompts, MCP, ACP, A2A, AG-UI/A2UI, and OpenTelemetry GenAI traffic.**
> Dual-licensed under **MIT OR Apache-2.0**. Zero telemetry. Zero cloud uploads.

`glint-core` is the completely decoupled open-source engine and command-line toolkit behind **Glint**. Every byte of local traffic interception, protocol decoding, config takeover, SQLite + Zstd storage, security linting, and multi-model replay lives transparently in this repository.

---

## Architecture (10 Open-Source Crates)

| Crate | Purpose |
| :--- | :--- |
| `crates/glint-protocol` | `UnifiedTurn` IR, Open Responses v2, MCP 2026-07-28, Zed ACP, A2A v1.0, AG-UI/A2UI, bidirectional OTel GenAI OTLP, OWASP Agentic Top 10 (ASI01–ASI08), Auth/402 header decoder, regex redactor, pricing |
| `crates/glint-adapters` | Zero-copy SSE / NDJSON / WebSocket adapters for Anthropic, OpenAI (Chat + Responses v2), Gemini, Ollama + `tiktoken` counting |
| `crates/glint-tree` | Merkle SHA-256 prompt-prefix tree builder with parallel `tool_result` & context-compaction branch handling |
| `crates/glint-storage` | Local SQLite (WAL) + Zstd content-addressed blob deduplication (`blobs(sha256)`) + FTS5 search + retention cleanup |
| `crates/glint-proxy` | Local `hyper` + `tokio-rustls` MITM & cert-free reverse proxy (`:9090`), universal custom-agent upstream proxy, IPC receiver (`:9091`), and OTLP/HTTP receiver (`:4318`) |
| `crates/glint-replay` | Concurrent multi-model replay engine with Mock Tool Results, history muting, and `CancellationToken` stop-loss |
| `crates/glint-platform` | Atomic SHA-256 One-Click Takeover & two-phase surgical restore for 8 AI clients + Workspace Context & Skills Auditor (`AGENTS.md` / `CLAUDE.md` / `SKILL.md` / Agent Plugins 1.0) |
| `crates/glint-tap` | Zero-dependency dual-protocol stdio JSON-RPC tap (`MCP 2026-07-28` + `Zed ACP`) with fail-open passthrough |
| `crates/glint-hook` | Sub-20ms fail-open lifecycle hook binary (`PreToolUse`, `PostToolUse`, `Stop`, etc.) |
| `crates/glint-cli` | All-in-one `glint` CLI (`proxy`, `tap`, `hook`, `takeover`, `restore`, `audit`, `export`, `env`) |

---

## Quick Start

### Build & Test
```bash
cargo test --workspace
cargo build --release -p glint-cli -p glint-tap -p glint-hook
```

### Start Local Proxy + IPC + OTLP Engine
```bash
glint proxy
# Proxy :9090 | IPC (Hooks / MCP / ACP) :9091 | OTel OTLP/HTTP :4318
```

### Inspect Your Own Self-Built Agent (Cert-Free, Zero SDK Changes)
Point your Python / TypeScript / Go agent's `base_url` to Glint with optional agent tagging:

```bash
# Official OpenAI / Anthropic / Gemini / Ollama SDKs
export OPENAI_BASE_URL="http://127.0.0.1:9090/proxy/agent/my-agent/openai/v1"
export ANTHROPIC_BASE_URL="http://127.0.0.1:9090/proxy/agent/my-agent/anthropic"

# Any OpenAI-compatible provider or local vLLM / SGLang / DeepSeek / OpenRouter relay
export OPENAI_BASE_URL="http://127.0.0.1:9090/proxy/agent/my-agent/upstream/https/api.deepseek.com/v1"

# Or tag via request headers (automatically stripped before forwarding upstream):
#   X-Glint-Agent: my-research-agent
#   X-Glint-Workspace: /path/to/repo
#   X-Glint-Target: https://openrouter.ai/api/v1

# OpenTelemetry GenAI traces (LangGraph, CrewAI, PydanticAI, Strands, etc.)
export OTEL_EXPORTER_OTLP_TRACES_ENDPOINT="http://127.0.0.1:4318/v1/traces"
```

### Tap Stdio MCP / Zed ACP Servers
```bash
glint tap --protocol auto --pretty -- npx -y @modelcontextprotocol/server-filesystem .
```

### Audit Workspace Context & Skills Bloat
```bash
glint audit --path .
```

### Export Redacted Traces or OTel OTLP JSON
```bash
glint export --session <SESSION_ID> --format otlp --output trace.otlp.json
```

---

## Desktop GUI

Looking for the native macOS / Windows / Linux desktop app with interactive Context Bloat Curve, visual Multi-Model Diff & MergeView, and Security Radar? **Glint Desktop** is built on top of `glint-core` as a separate commercial desktop distribution.

---

## License

Dual-licensed under either of:

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
- MIT License ([LICENSE-MIT](LICENSE-MIT))

at your option.
