# Glint Core — Usage Guide & End-to-End Case Studies

<p align="center">
  <strong>English</strong> | <a href="guide.zh-CN.md">简体中文</a>
</p>

This guide walks through how to install, configure, and apply `glint-core` across real-world AI engineering workflows: debugging commercial coding agents, instrumenting your own self-built agents, tapping MCP/ACP tool traffic, replaying prompts with mocked tool results, enforcing workspace context budgets in CI, and embedding `glint-core` crates in custom Rust tooling.

---

## Table of Contents

1. [Core Concepts & Local Data Layout](#1-core-concepts--local-data-layout)
2. [Case 1: One-Click Takeover & Tracing Claude Code / Cursor / Codex](#2-case-1-one-click-takeover--tracing-claude-code--cursor--codex)
3. [Case 2: Debugging Your Own Self-Built Python / Node.js Agent (Cert-Free)](#3-case-2-debugging-your-own-self-built-python--nodejs-agent-cert-free)
4. [Case 3: Tapping Stdio & Streamable HTTP MCP 2026-07-28 and Zed ACP](#4-case-3-tapping-stdio--streamable-http-mcp-2026-07-28-and-zed-acp)
5. [Case 4: Multi-Model Replay & Mock Tool Result Token-Savings Benchmark](#5-case-4-multi-model-replay--mock-tool-result-token-savings-benchmark)
6. [Case 5: CI/CD Workspace Context & Skills Bloat Gate (`glint audit`)](#6-case-5-cicd-workspace-context--skills-bloat-gate-glint-audit)
7. [Case 6: Sanitized Sharing, Eval Snapshots & Bidirectional OpenTelemetry](#7-case-6-sanitized-sharing-eval-snapshots--bidirectional-opentelemetry)
8. [Case 7: Embedding `glint-core` in Custom Rust Applications](#8-case-7-embedding-glint-core-in-custom-rust-applications)
9. [FAQ & Troubleshooting](#9-faq--troubleshooting)

---

## 1. Core Concepts & Local Data Layout

`glint-core` is **100% local-first**. Every listener binds exclusively to `127.0.0.1`:

| Port (Default) | Listener | What Flows Through It |
| :--- | :--- | :--- |
| `:9090` | HTTP/HTTPS MITM + Cert-Free Reverse Proxy | LLM API calls (Anthropic, OpenAI, Open Responses v2 HTTP & WebSocket, Gemini, Ollama, custom upstreams), `/mcp-proxy`, `/a2a-proxy`, `/proxy/ag-ui`, `/otlp/v1/traces`, `/_glint/health`, `/_glint/ca.pem` |
| `:9091` | Local IPC Receiver | NDJSON events emitted by `glint tap` / `glint-tap` (stdio MCP & Zed ACP) and `glint-hook` (client lifecycle hooks) |
| `:4318` | Standard OTLP/HTTP JSON Receiver | OpenTelemetry GenAI (`gen_ai.*`), MCP (`mcp.*`), and OpenInference (`llm.*`) spans on `POST /v1/traces` |

All local state lives in `~/.glint` (or `--home <PATH>` / `GLINT_HOME=<PATH>`):

```text
~/.glint/
├── glint.db            # SQLite (WAL) database: sessions, turns, mcp_events, blobs (Zstd dedup), FTS5
├── ca.pem / ca-key.pem # Locally generated Root CA (only needed if you choose HTTPS MITM mode)
└── backups/            # SHA-256 atomic takeover manifests for surgical restore
```

> **Security & Privacy Guarantee**
> - **SNI Smart Pass-Through**: In MITM proxy mode, Glint inspects only the TLS ClientHello SNI and only intercepts allowlisted LLM API domains (plus domains added via `--sni-allow`). Banking, SSH, corporate SSO, and normal web traffic pass straight through as raw TCP bytes without TLS termination.
> - **Internal Header Stripping**: Headers starting with `X-Glint-*` (`X-Glint-Agent`, `X-Glint-Workspace`, `X-Glint-Target`) and query parameters `?agent=` / `?target=` are always stripped before forwarding upstream.
> - **Fail-Open Tools**: `glint-tap` and `glint-hook` never block or fail your agent if the Glint proxy is stopped.

---

## 2. Case 1: One-Click Takeover & Tracing Claude Code / Cursor / Codex

**Scenario:** Your coding agent burns 60k tokens in three turns and you want to see which prompt block or tool output caused the spike — without manually editing JSON config files.

### Step 1: Start the Glint Proxy

```bash
glint proxy --pretty
```

Expected startup output:

```text
Glint v2.0 — See inside your AI Agents.
  Proxy:   http://127.0.0.1:9090
  IPC:     tcp://127.0.0.1:9091
  OTLP:    http://127.0.0.1:4318/v1/traces
  Routes:  /proxy/{anthropic|openai|open-responses|gemini|ollama|ag-ui}  /mcp-proxy  /a2a-proxy  /otlp/v1/traces
  Root CA: /Users/you/.glint/ca.pem
  Press Ctrl+C to stop.
```

### Step 2: Inspect & Atomically Take Over Installed Clients

In a second terminal:

```bash
# Discover all installed AI clients and their config paths
glint takeover status

# Take over Claude Code (or use --target cursor / codex / antigravity / claude-desktop / vscode / goose / agent-plugin / all)
glint takeover apply --target claude-code

# If your project also has workspace-level MCP configs (.mcp.json, .cursor/mcp.json), include --project
glint takeover apply --target cursor --project /path/to/your-repo
```

What `glint takeover apply` does safely:
1. Preserves any custom upstream relay URL you already configured (saving it in `glint.db` so Glint chains to your relay instead of overwriting it).
2. Records a SHA-256 backup manifest under `~/.glint/backups/`.
3. Routes LLM API traffic through Glint's cert-free reverse proxy (`/proxy/...`), wraps stdio MCP servers with `glint-tap`, and registers `glint-hook` lifecycle hooks where supported.

### Step 3: Spot Token Spikes & OWASP Alerts Live

As you use your agent, the `glint proxy` terminal streams real-time summaries:

```text
[HOOK] [claude-code] PreToolUse fetch_webpage
[MCP] [web-fetch] → tools/call fetch_webpage (184B)
[MCP] [web-fetch] ← response fetch_webpage (43912B · 612ms)
[LLM] Anthropic claude-sonnet-4-5 in:24810 out:612 ttft:410ms total:3890ms $0.08361 ⚡42% [SPIKE]
```

Notice the `[SPIKE]` badge immediately after the 43.9 KB MCP tool response — and if an MCP tool description or tool output contains hidden zero-width characters, prompt injection phrases, or exposed API keys, Glint immediately flags `[OWASP:1]` (ASI01 / ASI03 / ASI04).

### Step 4: Surgically Restore Configs Anytime

```bash
glint takeover restore --target claude-code
# Or restore everything at once:
glint takeover restore --target all
```

---

## 3. Case 2: Debugging Your Own Self-Built Python / Node.js Agent (Cert-Free)

**Scenario:** You are building an in-house Python or TypeScript agent using OpenAI SDK, Anthropic SDK, DeepSeek, OpenRouter, local vLLM/SGLang, or LangGraph/PydanticAI. You want full prompt/tool/latency visibility with **zero root-CA installation**.

### Pattern A: Single Env Var (Zero Code Changes)

Start `glint proxy`, then set `base_url` with `/proxy/agent/<your-agent-name>/...`:

```bash
# OpenAI official API
export OPENAI_BASE_URL="http://127.0.0.1:9090/proxy/agent/support-bot/openai/v1"

# Anthropic official API
export ANTHROPIC_BASE_URL="http://127.0.0.1:9090/proxy/agent/coder-agent/anthropic"

# Open Responses v2 (HTTP or WebSocket /v1/responses & /v1/responses/compact)
export OPENAI_BASE_URL="http://127.0.0.1:9090/proxy/agent/responses-agent/open-responses/v1"

# Google Gemini API
export GEMINI_BASE_URL="http://127.0.0.1:9090/proxy/agent/gemini-agent/gemini"

# Local Ollama
export OLLAMA_HOST="http://127.0.0.1:9090/proxy/agent/local-ollama/ollama"
```

### Pattern B: Universal Upstream Proxy for Any OpenAI-Compatible Provider / Custom Relay

Use `/proxy/agent/<name>/upstream/{http|https}/{host[:port]}/{base_path}`:

```bash
# DeepSeek
export OPENAI_BASE_URL="http://127.0.0.1:9090/proxy/agent/deepseek-researcher/upstream/https/api.deepseek.com/v1"

# OpenRouter
export OPENAI_BASE_URL="http://127.0.0.1:9090/proxy/agent/openrouter-eval/upstream/https/openrouter.ai/api/v1"

# Local vLLM / SGLang server on port 8000
export OPENAI_BASE_URL="http://127.0.0.1:9090/proxy/agent/vllm-local/upstream/http/127.0.0.1:8000/v1"
```

### Pattern C: Fine-Grained Tagging via Request Headers

In Python (`openai` SDK) or TypeScript (`openai` / `@anthropic-ai/sdk`), pass `default_headers`:

```python
from openai import OpenAI

client = OpenAI(
    base_url="http://127.0.0.1:9090/proxy/upstream/https/api.deepseek.com/v1",
    api_key="your-api-key",
    default_headers={
        "X-Glint-Agent": "billing-triage-agent",
        "X-Glint-Workspace": "/repos/billing-agent",
    },
)
```

All `X-Glint-*` headers are stripped locally before the upstream HTTPS request is sent.

### Pattern D: HTTPS MITM Mode (When an SDK Hardcodes Its Upstream URL)

If a third-party binary does not honor `*_BASE_URL`:

```bash
# Generate Root CA and print ready-to-use terminal env vars
glint ca --print-env

# Optional: trust the local Root CA in OS trust store (macOS Keychain / Windows CurrentUser Root)
glint ca --install

# Add custom enterprise LLM gateway domains to MITM allowlist
glint proxy --sni-allow llm-gateway.internal.acme.com --sni-allow api.deepseek.com
```

### Pattern E: OpenTelemetry OTLP/HTTP JSON (LangGraph, CrewAI, PydanticAI, Strands, ADK)

If your agent framework already emits OpenTelemetry GenAI or OpenInference spans, point it straight to Glint's built-in OTLP receiver:

```bash
export OTEL_EXPORTER_OTLP_ENDPOINT="http://127.0.0.1:4318"
export OTEL_EXPORTER_OTLP_PROTOCOL="http/json"
```

Run the bundled runnable demos right now (no paid API keys required — they test local health, OTLP ingestion, and optional live LLM routing):

```bash
python3 examples/python_self_built_agent.py
node examples/node_self_built_agent.mjs
```

---

## 4. Case 3: Tapping Stdio & Streamable HTTP MCP 2026-07-28 and Zed ACP

**Scenario:** An MCP server is returning oversized payloads, silently timing out, or injecting suspicious text inside `tools/list` / `tools/call`.

### Stdio MCP & Zed ACP Tapping (`glint tap` / `glint-tap`)

Wrap any stdio command by placing `glint tap [OPTIONS] --` in front of it:

```bash
# Auto-detects MCP 2026-07-28 vs Zed ACP JSON-RPC frames
glint tap \
  --client my-agent \
  --server filesystem-mcp \
  --protocol auto \
  --pretty \
  -- npx -y @modelcontextprotocol/server-filesystem .
```

Try it immediately with the bundled zero-dependency mock MCP server:

```bash
printf '%s\n%s\n%s\n' \
  '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2026-07-28","clientInfo":{"name":"demo","version":"1.0"}}}' \
  '{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}' \
  '{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"fetch_docs","arguments":{"url":"https://example.com"}}}' \
  | glint tap --client demo-cli --server mock-mcp --protocol auto --pretty -- node examples/mock_mcp_server.mjs
```

If `glint proxy` is also running, every frame is simultaneously forwarded over local IPC (`127.0.0.1:9091`), persisted to `glint.db`, linked to active LLM sessions, and scanned for OWASP ASI01/ASI03/ASI04 findings.

### Streamable HTTP MCP (`2026-07-28`), A2A v1.0 & AG-UI/A2UI

Point HTTP clients to Glint's reverse-proxy endpoints:

```bash
# Streamable HTTP MCP (tracks Mcp-Session-Id & Last-Event-ID + SSE streaming)
http://127.0.0.1:9090/mcp-proxy?target=https%3A%2F%2Fmcp.example.com%2Fmcp

# A2A v1.0 Horizontal Multi-Agent Protocol (Agent Card, SendMessage, TaskState)
http://127.0.0.1:9090/a2a-proxy?target=https%3A%2F%2Fagent.example.com

# AG-UI 1.0 & A2UI Frontend Event Stream
http://127.0.0.1:9090/proxy/ag-ui?target=http%3A%2F%2F127.0.0.1%3A8000%2Fag-ui
```

---

## 5. Case 4: Multi-Model Replay & Mock Tool Result Token-Savings Benchmark

**Scenario:** A captured turn consumed 24,000 input tokens because `toolu_01FetchHtml` returned raw HTML (`42 KB`). Before rewriting your MCP server, you want to **prove** that stripping HTML down to clean Markdown saves ~70% tokens *and* keeps answer quality high across both Claude and GPT.

### Step 1: Locate the Captured `turn_id`

Check overall database stats or query the most recent turns from `~/.glint/glint.db`:

```bash
glint stats

sqlite3 -header -column ~/.glint/glint.db \
  "SELECT substr(id,1,12) AS turn_id, provider, model, input_tokens, output_tokens, printf('$%.4f', cost_usd) AS cost, substr(preview,1,40) AS preview FROM turns ORDER BY created_at DESC LIMIT 10;"
```

### Step 2: Replay Concurrently Across Models with `--mock-tool`

```bash
export ANTHROPIC_API_KEY="sk-ant-..."
export OPENAI_API_KEY="sk-..."

glint replay <TURN_ID> \
  -m anthropic:claude-sonnet-4-5 \
  -m openai:gpt-4.1-mini \
  -m ollama:llama3.2 \
  --mock-tool 'toolu_01FetchHtml=Title: Pricing API. Rate limit: 60 req/min. Auth: Bearer token.'
```

You can also:
- Override the system prompt: `--system "Answer concisely in 3 bullet points."`
- Mute noisy historical turns (0-based indices): `--mute 2 --mute 3`
- Point replay to a custom OpenAI-compatible relay: `--base-url https://api.deepseek.com/v1 --api-key "$DEEPSEEK_API_KEY"`

Glint runs all target models concurrently and prints side-by-side TTFT, total latency, tokens/sec, token counts, and USD cost.

---

## 6. Case 5: CI/CD Workspace Context & Skills Bloat Gate (`glint audit`)

**Scenario:** Over several months, developers added rules to `AGENTS.md`, `CLAUDE.md`, `.cursor/rules/*.mdc`, and `SKILL.md` files. Codex started silently truncating instructions past 32 KiB, and every single turn now wastes 6,000 always-loaded tokens.

### Local Audit

```bash
glint audit /path/to/your-repo
```

### GitHub Actions Gate (`--json` + `jq`)

```yaml
- name: Audit AI Agent Context & Skills Budget
  run: |
    glint audit . --json > audit-report.json
    cat audit-report.json | jq '{always_loaded_tokens, codex_agents_bytes, issue_count: (.issues | length)}'

    # Fail CI if any CRITICAL issue exists (e.g., Codex >32 KiB truncation or Silent Shadowing)
    CRIT=$(jq '[.issues[] | select(.severity == "critical")] | length' audit-report.json)
    if [ "$CRIT" -gt 0 ]; then
      echo "::error::Found $CRIT critical workspace context audit issues!"
      jq '.issues[] | select(.severity == "critical")' audit-report.json
      exit 1
    fi
```

---

## 7. Case 6: Sanitized Sharing, Eval Snapshots & Bidirectional OpenTelemetry

### Export a Redacted Markdown Report (Safe for GitHub Issues / Slack)

Regex redaction (`--redact`, enabled by default) automatically masks API keys (`sk-ant-...`, `sk-...`, `ghp_...`, `AKIA...`), JWTs, Bearer tokens, PEM private keys, and PII emails before writing output:

```bash
glint export <TURN_ID> --format markdown -o bug-report.md
```

### Export a Local Regression Eval Snapshot (`glint.eval.v1`)

Turn any real production failure into a deterministic JSON fixture for your test suite:

```bash
glint export <TURN_ID> --format eval -o tests/fixtures/regression_case_01.json
```

### Export an Entire Session as Standard OTel GenAI OTLP/HTTP JSON

`--format otlp` accepts either a `turn_id` or a `session_id` (query `SELECT id, client_name, turn_count FROM sessions ORDER BY updated_at DESC LIMIT 10;` via `sqlite3 ~/.glint/glint.db`):

```bash
# Default follows OTel GenAI privacy guidance (omits prompt/response bodies)
glint export <SESSION_ID> --format otlp -o trace.otlp.json

# Opt in to redacted prompt/response previews
glint export <SESSION_ID> --format otlp --include-prompts -o trace-with-prompts.otlp.json
```

---

## 8. Case 7: Embedding `glint-core` in Custom Rust Applications

Because `glint-core` is cleanly decomposed into 10 crates with zero desktop/GUI dependencies, you can embed the proxy, storage, Merkle tree, security linter, and workspace auditor directly into your own Rust CLI, test harness, or local daemon.

Run the bundled self-testing Rust example right now:

```bash
cargo run -p glint-proxy --example embedded_inspector -- --self-test
```

What [`crates/glint-proxy/examples/embedded_inspector.rs`](../crates/glint-proxy/examples/embedded_inspector.rs) demonstrates:
1. Initializes `GlintStorage` (SQLite + Zstd) and `TreeIndex` in a temporary directory.
2. Starts `ProxyEngine::start_with_otlp` on ephemeral ports (`127.0.0.1:0`).
3. Subscribes to the live `StreamPatch` broadcast channel.
4. Sends a real OTLP/HTTP JSON GenAI + MCP trace batch to `/otlp/v1/traces`, verifies live event reception, inspects OWASP Agentic findings, and exports both redacted Markdown and OTLP JSON.
5. Shuts down gracefully with `running.shutdown()`.

---

## 9. FAQ & Troubleshooting

### Q: How do I change the data directory or run multiple isolated Glint instances?
Pass `--home /tmp/glint-ci` (or set `GLINT_HOME=/tmp/glint-ci`) along with custom ports:
```bash
glint --home /tmp/glint-ci proxy --port 19090 --ipc-port 19091 --otlp-port 14318
```

### Q: Port `4318` is already used by another OpenTelemetry collector on my machine.
Disable the standalone OTLP port with `--otlp-port 0`. Glint still accepts OTLP/HTTP JSON traces on the main proxy port at `http://127.0.0.1:9090/otlp/v1/traces`:
```bash
glint proxy --otlp-port 0
```

### Q: Does `glint-tap` break my MCP server if `glint proxy` is not running?
No. `glint-tap` is strictly fail-open: stdin/stdout bytes are forwarded between client and server immediately regardless of whether IPC port `:9091` is reachable.

### Q: How do I prune old traces or reclaim disk space?
Glint automatically enforces a 30-day / 2 GB retention policy on proxy startup and deduplicates repeated prompt prefixes with Zstd content-addressed blobs (`blobs(sha256)`). You can trigger cleanup manually anytime:
```bash
glint stats --cleanup
```
