# Glint Core — Runnable Examples

<p align="center">
  <strong>English</strong> | <a href="README.zh-CN.md">简体中文</a>
</p>

All examples below are self-contained and require **zero paid API keys** to run their built-in local checks (and optionally demonstrate live LLM provider routing when `OPENAI_API_KEY` or `DEEPSEEK_API_KEY` is provided).

## Examples Index

| File | What It Demonstrates | Quick Run |
| :--- | :--- | :--- |
| [`python_self_built_agent.py`](python_self_built_agent.py) | Zero-dependency Python self-built agent: health check, OTel GenAI + MCP OTLP trace push (`:4318/v1/traces`), cert-free `/proxy/agent/<name>/upstream/...` + `X-Glint-Agent` / `X-Glint-Workspace` headers, plus copy-paste `openai` & `anthropic` SDK recipes | `python3 examples/python_self_built_agent.py` |
| [`node_self_built_agent.mjs`](node_self_built_agent.mjs) | Zero-dependency Node.js 20+ self-built agent: `fetch` + `X-Glint-Agent` / `/proxy/agent/...`, OTLP trace ingestion, plus copy-paste snippets for OpenAI/Anthropic TS SDKs, `/mcp-proxy`, and `/proxy/ag-ui` | `node examples/node_self_built_agent.mjs` |
| [`mock_mcp_server.mjs`](mock_mcp_server.mjs) | Zero-dependency stdio MCP `2026-07-28` server (`initialize`, `tools/list`, `tools/call`) with optional `--bloat` flag to simulate a 40 KB HTML tool response for testing `glint tap` | `glint tap --protocol auto --pretty -- node examples/mock_mcp_server.mjs` |
| [`../crates/glint-proxy/examples/embedded_inspector.rs`](../crates/glint-proxy/examples/embedded_inspector.rs) | Compilable Rust example embedding `GlintStorage`, `TreeIndex`, `ProxyEngine::start_with_otlp`, live `StreamPatch` subscription, OWASP security linting, and Markdown / OTLP export | `cargo run -p glint-proxy --example embedded_inspector -- --self-test` |

## 30-Second End-to-End Walkthrough

### Terminal 1 — Start Glint Proxy

```bash
cargo run -p glint-cli -- proxy --pretty
```

### Terminal 2 — Run the Self-Built Agent & MCP Tap Demos

```bash
# 1. Push self-built Python agent OTel GenAI + MCP traces (and optionally call a real LLM via cert-free proxy)
python3 examples/python_self_built_agent.py

# 2. Push self-built Node.js agent traces
node examples/node_self_built_agent.mjs

# 3. Tap the bundled stdio MCP server live with colored latency & payload-byte logs
printf '%s\n%s\n%s\n' \
  '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2026-07-28","clientInfo":{"name":"demo","version":"1.0"}}}' \
  '{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}' \
  '{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"fetch_docs","arguments":{"url":"https://example.com"}}}' \
  | cargo run -q -p glint-cli -- tap --client demo-cli --server mock-mcp --protocol auto --pretty -- node examples/mock_mcp_server.mjs --bloat

# 4. Inspect local SQLite + Zstd storage statistics
cargo run -q -p glint-cli -- stats
```

### Standalone Rust Embedded Engine Self-Test (No External Server Needed)

```bash
cargo run -p glint-proxy --example embedded_inspector -- --self-test
```
