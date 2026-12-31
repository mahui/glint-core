# Glint Core — 可运行示例集

<p align="center">
  <a href="README.md">English</a> | <strong>简体中文</strong>
</p>

以下所有示例均自带零依赖本地验证流程，**无需付费 API Key 即可直接运行**（若配置了 `OPENAI_API_KEY` 或 `DEEPSEEK_API_KEY`，还会额外演示真实的免证书反向代理 LLM 调用）。

## 示例清单

| 文件 | 演示内容 | 快速运行 |
| :--- | :--- | :--- |
| [`python_self_built_agent.py`](python_self_built_agent.py) | 零依赖 Python 自研 Agent：引擎健康检查、OTel GenAI + MCP 链路 Span 上报（`:4318/v1/traces`）、免证书 `/proxy/agent/<name>/upstream/...` + `X-Glint-Agent` / `X-Glint-Workspace` 请求头，以及可直接复制的 `openai` / `anthropic` SDK 接入模板 | `python3 examples/python_self_built_agent.py` |
| [`node_self_built_agent.mjs`](node_self_built_agent.mjs) | 零依赖 Node.js 20+ 自研 Agent：`fetch` + `X-Glint-Agent` / `/proxy/agent/...`、OTLP 链路推送，以及 OpenAI/Anthropic TS SDK、`/mcp-proxy`、`/proxy/ag-ui` 接入模板 | `node examples/node_self_built_agent.mjs` |
| [`mock_mcp_server.mjs`](mock_mcp_server.mjs) | 零依赖 Stdio MCP `2026-07-28` 演示服务端（实现 `initialize`、`tools/list`、`tools/call`），支持 `--bloat` 参数模拟 40 KB HTML 工具返回体膨胀 | `glint tap --protocol auto --pretty -- node examples/mock_mcp_server.mjs` |
| [`../crates/glint-proxy/examples/embedded_inspector.rs`](../crates/glint-proxy/examples/embedded_inspector.rs) | 可编译运行的 Rust 嵌入式示例：集成 `GlintStorage`、`TreeIndex`、`ProxyEngine::start_with_otlp`、实时 `StreamPatch` 订阅、OWASP 安全审计以及 Markdown / OTLP JSON 导出 | `cargo run -p glint-proxy --example embedded_inspector -- --self-test` |

## 30 秒端到端体验

### 终端 1 —— 启动 Glint 代理引擎

```bash
cargo run -p glint-cli -- proxy --pretty
```

### 终端 2 —— 运行自研 Agent 与 MCP Tap 示例

```bash
# 1. 运行 Python 自研 Agent 示例（推送 OTel GenAI + MCP 链路，若设置了 API Key 还会发起真实免证书代理调用）
python3 examples/python_self_built_agent.py

# 2. 运行 Node.js 自研 Agent 示例
node examples/node_self_built_agent.mjs

# 3. 实时抓取内置 Stdio MCP 服务端流量（附加 --bloat 模拟 40 KB 膨胀响应）
printf '%s\n%s\n%s\n' \
  '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2026-07-28","clientInfo":{"name":"demo","version":"1.0"}}}' \
  '{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}' \
  '{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"fetch_docs","arguments":{"url":"https://example.com"}}}' \
  | cargo run -q -p glint-cli -- tap --client demo-cli --server mock-mcp --protocol auto --pretty -- node examples/mock_mcp_server.mjs --bloat

# 4. 查看 SQLite + Zstd 本地去重存储统计
cargo run -q -p glint-cli -- stats
```

### 独立运行 Rust 嵌入式引擎自测（无需提前启动代理）

```bash
cargo run -p glint-proxy --example embedded_inspector -- --self-test
```
