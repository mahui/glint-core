# Glint Core

<p align="center">
  <strong>English</strong> | <a href="README.zh-CN.md">简体中文</a>
</p>

> **Open-source, local-first Rust engine & CLI for inspecting AI Agents, LLM prompts, MCP 2026-07-28, Zed ACP, A2A v1.0, AG-UI/A2UI, and OpenTelemetry GenAI traffic.**
> Dual-licensed under **MIT OR Apache-2.0**. Zero telemetry. Zero cloud uploads.

`glint-core` is the standalone, zero-coupling open-source engine and CLI toolkit behind **Glint**. Every byte of local traffic interception, protocol decoding, atomic client config takeover, SQLite + Zstd storage, OWASP Agentic Top 10 security linting, and concurrent multi-model replay lives transparently in this repository.

- 📖 **[Complete Usage Guide & End-to-End Case Studies (EN)](docs/guide.md)**
- 📖 **[完整使用指南与实战案例集（中文）](docs/guide.zh-CN.md)**
- 🧪 **[Runnable Examples (`examples/`)](examples/README.md)** — Python, Node.js, stdio MCP server, and embedded Rust inspector

---

## Architecture (10 Open-Source Crates)

| Crate | Purpose |
| :--- | :--- |
| [`crates/glint-protocol`](crates/glint-protocol) | `UnifiedTurn` IR, Open Responses v2, MCP 2026-07-28, Zed ACP, A2A v1.0, AG-UI/A2UI, bidirectional OTel GenAI OTLP, OWASP Agentic Top 10 (ASI01–ASI08), Auth/402 header decoder, regex redactor, pricing |
| [`crates/glint-adapters`](crates/glint-adapters) | Zero-copy SSE / NDJSON / WebSocket adapters for Anthropic, OpenAI (Chat + Responses v2), Gemini, Ollama + `tiktoken` counting |
| [`crates/glint-tree`](crates/glint-tree) | Merkle SHA-256 prompt-prefix tree builder with parallel `tool_result` & context-compaction branch handling |
| [`crates/glint-storage`](crates/glint-storage) | Local SQLite (WAL) + Zstd content-addressed blob deduplication (`blobs(sha256)`) + FTS5 full-text search + 30d/2GB retention cleanup |
| [`crates/glint-proxy`](crates/glint-proxy) | Local `hyper` + `tokio-rustls` MITM & cert-free reverse proxy (`:9090`), universal custom-agent upstream proxy, IPC receiver (`:9091`), and OTLP/HTTP receiver (`:4318`) |
| [`crates/glint-replay`](crates/glint-replay) | Concurrent multi-model replay engine with Mock Tool Results, history muting, and `CancellationToken` stop-loss |
| [`crates/glint-platform`](crates/glint-platform) | Atomic SHA-256 One-Click Takeover & two-phase surgical restore for 8 AI clients + Workspace Context & Skills Auditor (`AGENTS.md` / `CLAUDE.md` / `SKILL.md` / Agent Plugins 1.0) |
| [`crates/glint-tap`](crates/glint-tap) | Zero-dependency dual-protocol stdio JSON-RPC tap (`MCP 2026-07-28` + `Zed ACP`) with fail-open passthrough |
| [`crates/glint-hook`](crates/glint-hook) | Sub-20ms fail-open lifecycle hook binary (`SessionStart`, `PreToolUse`, `PostToolUse`, `Stop`, etc.) |
| [`crates/glint-cli`](crates/glint-cli) | All-in-one `glint` CLI (`proxy`, `tap`, `audit`, `replay`, `ca`, `takeover`, `export`, `stats`) |

---

## Installation

### Build from Source (Rust 1.80+)

```bash
git clone https://github.com/mahui/glint-core.git
cd glint-core

# Build optimized release binaries (`glint`, `glint-tap`, `glint-hook`)
cargo build --release -p glint-cli -p glint-tap -p glint-hook

# Or install directly into ~/.cargo/bin
cargo install --path crates/glint-cli
cargo install --path crates/glint-tap
cargo install --path crates/glint-hook
```

Verify installation:

```bash
glint --help
```

All local data (SQLite DB, Zstd blobs, Root CA, takeover manifests) is stored under `~/.glint` by default. Override with `--home <PATH>` or `GLINT_HOME=<PATH>`.

---

## Quick Start (60 Seconds)

### 1. Start the Local Engine

```bash
glint proxy
```

By default Glint starts three local-only listeners (`127.0.0.1` only):
- **Proxy**: `http://127.0.0.1:9090` (MITM HTTPS, cert-free reverse proxy, WebSocket, MCP/A2A/AG-UI, `/_glint/health`, `/_glint/ca.pem`, `/otlp/v1/traces`)
- **IPC**: `tcp://127.0.0.1:9091` (receives events from `glint tap` / `glint-tap` and `glint-hook`)
- **OTLP/HTTP JSON**: `http://127.0.0.1:4318/v1/traces` (receives OpenTelemetry `gen_ai.*`, `mcp.*`, and OpenInference `llm.*` spans)

### 2. Inspect Your Own Self-Built Agent (Cert-Free, Zero Code Changes)

Point any OpenAI / Anthropic / Gemini / Ollama SDK — or any custom OpenAI-compatible provider (DeepSeek, OpenRouter, Groq, Together, local vLLM/SGLang) — through Glint's certificate-free reverse proxy:

```bash
# Official OpenAI / Anthropic / Gemini / Ollama SDKs (with agent name tagging)
export OPENAI_BASE_URL="http://127.0.0.1:9090/proxy/agent/my-agent/openai/v1"
export ANTHROPIC_BASE_URL="http://127.0.0.1:9090/proxy/agent/my-agent/anthropic"

# Any OpenAI-compatible relay or self-hosted vLLM / SGLang (cert-free universal upstream)
export OPENAI_BASE_URL="http://127.0.0.1:9090/proxy/agent/my-agent/upstream/https/api.deepseek.com/v1"
export OPENAI_BASE_URL="http://127.0.0.1:9090/proxy/agent/local-vllm/upstream/http/127.0.0.1:8000/v1"

# OpenTelemetry GenAI traces (LangGraph, CrewAI, PydanticAI, Strands, Google ADK, OpenAI Agents SDK)
export OTEL_EXPORTER_OTLP_ENDPOINT="http://127.0.0.1:4318"
export OTEL_EXPORTER_OTLP_PROTOCOL="http/json"
```

You can also tag sessions with HTTP headers (automatically stripped before forwarding upstream):
- `X-Glint-Agent: my-research-agent` — groups traces under a custom client/agent name
- `X-Glint-Workspace: /path/to/repo` — links the session to a project workspace
- `X-Glint-Target: https://openrouter.ai/api/v1` — dynamically overrides the upstream base URL

### 3. One-Click Takeover for Existing AI Coding Agents

```bash
# Discover installed AI clients (Claude Code, Antigravity, Claude Desktop, Cursor, VS Code, Codex, Goose, Agent Plugins 1.0)
glint takeover status

# Atomically take over a specific client (creates SHA-256 backup manifest before editing)
glint takeover apply --target claude-code

# Surgically restore original configuration (two-phase restore)
glint takeover restore --target claude-code
```

### 4. Tap Any Stdio MCP 2026-07-28 or Zed ACP Server

```bash
glint tap --protocol auto --pretty -- npx -y @modelcontextprotocol/server-filesystem .
```

Try it immediately with the bundled zero-dependency mock MCP server:

```bash
glint tap --protocol auto --pretty -- node examples/mock_mcp_server.mjs
```

### 5. Audit Workspace Context & Skills Bloat (Local or CI)

```bash
glint audit .
glint audit . --json
```

Detects always-loaded token budgets across `AGENTS.md`, `CLAUDE.md`, `.cursorrules`, `.cursor/rules/*.mdc`, `SKILL.md`, and `.claude-plugin/plugin.json` — flagging Codex 32 KiB truncation, L2 skill bodies >5,000 tokens, and Silent Shadowing conflicts.

---

## Complete CLI Command Reference

Global flag available on every subcommand: `--home <PATH>` (or env `GLINT_HOME`, defaults to `~/.glint`).

| Command | Purpose & Key Flags |
| :--- | :--- |
| `glint proxy` | Start local proxy (`--port 9090`), IPC (`--ipc-port 9091`), and OTLP receiver (`--otlp-port 4318`, set `0` to disable standalone port). Optional: `--sni-allow <DOMAIN>` (repeatable), `--system-proxy` (RAII + watchdog auto-restore), `--pretty` (default `true`). |
| `glint tap` | Wrap any stdio MCP or Zed ACP server with zero-blocking passthrough. Flags: `--client <NAME>`, `--server <NAME>`, `--port 9091`, `--protocol auto\|mcp\|acp`, `--pretty`, `-- <CMD> [ARGS...]`. Also available as standalone `glint-tap`. |
| `glint audit [WORKSPACE]` | Audit workspace context files & skills (default `.`). Flag: `--json` for CI machine-readable output. |
| `glint replay <TURN_ID>` | Replay a captured turn concurrently across 1..N models. Flags: `-m/--model <provider:model>` (repeatable, e.g. `anthropic:claude-sonnet-4-5`, `openai:gpt-4.1`, `ollama:llama3.2`), `--system <TEXT>`, `--mock-tool <tool_call_id=replacement>` (repeatable), `--mute <INDEX>` (0-based, repeatable), `--base-url <URL>`, `--api-key <KEY>`. |
| `glint ca` | Manage local Root CA (`~/.glint/ca.pem`). Flags: `--port 9090`, `--install` (install into OS trust store), `--print-env` (print `HTTPS_PROXY`, `SSL_CERT_FILE`, `NODE_EXTRA_CA_CERTS`, `OTEL_EXPORTER_OTLP_*` snippets). |
| `glint takeover [ACTION]` | Discover (`status`), atomically take over (`apply`), or surgically restore (`restore`) client configs. Flags: `--target claude-code\|antigravity\|claude-desktop\|cursor\|vscode\|codex\|goose\|agent-plugin\|all`, `--project <PATH>` (repeatable), `--port 9090`, `--ipc-port 9091`. |
| `glint export <ID>` | Export a turn (or session ID for `otlp`). Flags: `--format markdown\|eval\|otlp`, `--redact` (default `true`), `--include-prompts` (for `otlp`, default `false` per OTel privacy guidance), `-o/--output <PATH>`. |
| `glint stats` | Print JSON summary of today's USD cost, session/turn/MCP counts, and SQLite+Zstd dedup ratio. Flag: `--cleanup` runs 30d/2GB retention cleanup. |
| `glint-hook` | Standalone sub-20ms fail-open lifecycle hook binary (`--client claude-code\|antigravity`, `--event SessionStart\|PreInvocation\|PostInvocation\|PreToolUse\|PostToolUse\|Stop`, `--port 9091`; reads hook JSON from stdin). |

---

## Reverse Proxy & Protocol Routes (`127.0.0.1:9090`)

| Route Pattern | Protocol / Behavior |
| :--- | :--- |
| `/proxy/anthropic/...` | Certificate-free Anthropic Messages API (`https://api.anthropic.com` default) |
| `/proxy/openai/...` | Certificate-free OpenAI Chat Completions & Responses API (`https://api.openai.com` default) |
| `/proxy/open-responses/...` | Open Responses v2 HTTP & WebSocket (`/v1/responses`, `/v1/responses/compact`) |
| `/proxy/gemini/...` | Certificate-free Google Gemini API (`https://generativelanguage.googleapis.com` default) |
| `/proxy/ollama/...` | Local Ollama API (`http://127.0.0.1:11434` default) |
| `/proxy/upstream/{http\|https}/{host[:port]}/{path...}` | Universal SDK-safe cert-free upstream proxy (DeepSeek, OpenRouter, vLLM, SGLang, corporate gateways) |
| `/proxy/agent/<name>/...` | Prefix wrapper around any route above that stamps `client_name = <name>` |
| `/mcp-proxy?target=<encoded_url>` | MCP 2026-07-28 Stateless & Streamable HTTP reverse proxy (tracks `Mcp-Session-Id`, `Last-Event-ID`, OWASP ASI01/ASI04 lint) |
| `/a2a-proxy?target=<encoded_url>` | A2A v1.0 horizontal multi-agent proxy (Agent Card, `SendMessage`, `SubscribeToTask`, `TaskState`) |
| `/proxy/ag-ui?target=<encoded_url>` | AG-UI 1.0 & A2UI frontend SSE event stream inspector |
| `/otlp/v1/traces` (and `:4318/v1/traces`) | OTLP/HTTP JSON trace ingestion (`gen_ai.*`, `mcp.*`, OpenInference `llm.*`) |
| `/_glint/health` · `/_glint/ca.pem` | Local engine health check & downloadable Root CA certificate |

---

## Practical Case Studies

See **[`docs/guide.md`](docs/guide.md)** (English) or **[`docs/guide.zh-CN.md`](docs/guide.zh-CN.md)** (中文) for full step-by-step walkthroughs:

1. **Diagnosing a Coding Agent Context Bloat Spike** — Take over Claude Code / Cursor, spot a 42 KB HTML `tool_result` triggering `[SPIKE]`, and verify token savings.
2. **Debugging a Self-Built Python / Node.js Agent (DeepSeek, vLLM, OpenRouter)** — Zero-certificate `base_url` routing + `X-Glint-Agent` + OTel OTLP spans (`examples/python_self_built_agent.py`, `examples/node_self_built_agent.mjs`).
3. **Inspecting Stdio & Streamable HTTP MCP 2026-07-28 / Zed ACP Servers** — Live paired JSON-RPC latency & payload size inspection (`examples/mock_mcp_server.mjs`).
4. **CLI Multi-Model Replay & Mock Tool Result Benchmark** — Replay any captured `turn_id` across Claude / GPT / local Ollama while substituting a bloated tool output with `--mock-tool`.
5. **CI/CD Workspace Context & Skills Budget Gate** — Run `glint audit . --json` in GitHub Actions to fail PRs exceeding Codex's 32 KiB `AGENTS.md` cap or introducing Silent Shadowing.
6. **Sanitized Bug Reports, Eval Snapshots & OTLP Export** — Export redacted Markdown, `glint.eval.v1` JSON fixtures, or standard OTel OTLP traces.
7. **Embedding `glint-core` in Your Own Rust Tool** — Run `cargo run -p glint-proxy --example embedded_inspector -- --self-test` to see `GlintStorage` + `TreeIndex` + `ProxyEngine` + live `StreamPatch` events in action.

---

## Embedding `glint-core` as Rust Crates

```toml
[dependencies]
glint-protocol = { git = "https://github.com/mahui/glint-core.git", tag = "v0.1.0" }
glint-storage  = { git = "https://github.com/mahui/glint-core.git", tag = "v0.1.0" }
glint-tree     = { git = "https://github.com/mahui/glint-core.git", tag = "v0.1.0" }
glint-proxy    = { git = "https://github.com/mahui/glint-core.git", tag = "v0.1.0" }
```

See [`crates/glint-proxy/examples/embedded_inspector.rs`](crates/glint-proxy/examples/embedded_inspector.rs) for a complete, runnable example that starts an embedded proxy + OTLP receiver, subscribes to `StreamPatch`, runs OWASP Agentic security linting, and exports Markdown & OTLP JSON.

---

## Desktop GUI

Looking for the native macOS / Windows / Linux desktop app with interactive Context Bloat Curve, visual Multi-Model Diff & MergeView, and Security Radar? **Glint Desktop** is built on top of `glint-core` as a separate commercial desktop distribution.

---

## License

Dual-licensed under either of:

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
- MIT License ([LICENSE-MIT](LICENSE-MIT))

at your option.
