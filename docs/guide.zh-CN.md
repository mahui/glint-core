# Glint Core — 完整使用指南与实战案例集

<p align="center">
  <a href="guide.md">English</a> | <strong>简体中文</strong>
</p>

本指南面向开发者与 AI 工程团队，系统介绍如何在真实研发场景中使用 `glint-core`：一键接管主流编程 Agent、免证书调试自研 Python / Node.js Agent、透视 MCP / Zed ACP 协议流量、用 Mock Tool Result 验证 Token 降本、在 CI/CD 中拦截上下文膨胀，以及将 `glint-core` 作为 Rust 库嵌入自研工具。

---

## 目录

1. [核心概念与本地数据布局](#1-核心概念与本地数据布局)
2. [案例 1：一键接管并排查 Claude Code / Cursor / Codex 的上下文膨胀](#2-案例-1一键接管并排查-claude-code--cursor--codex-的上下文膨胀)
3. [案例 2：零证书调试自研 Python / Node.js Agent（DeepSeek / vLLM / OpenRouter）](#3-案例-2零证书调试自研-python--nodejs-agentdeepseek--vllm--openrouter)
4. [案例 3：抓包调试 Stdio 与 Streamable HTTP MCP 2026-07-28 及 Zed ACP](#4-案例-3抓包调试-stdio-与-streamable-http-mcp-2026-07-28-及-zed-acp)
5. [案例 4：CLI 多模型并发重放与 Mock Tool Result 降本验证](#5-案例-4cli-多模型并发重放与-mock-tool-result-降本验证)
6. [案例 5：在 CI/CD 中构建上下文与 Skills 膨胀门禁（`glint audit`）](#6-案例-5在-cicd-中构建上下文与-skills-膨胀门禁glint-audit)
7. [案例 6：脱敏报告分享、回归评测集与双向 OpenTelemetry OTLP](#7-案例-6脱敏报告分享回归评测集与双向-opentelemetry-otlp)
8. [案例 7：在自研 Rust 应用中嵌入 `glint-core` 引擎](#8-案例-7在自研-rust-应用中嵌入-glint-core-引擎)
9. [常见问题与排障（FAQ）](#9-常见问题与排障faq)

---

## 1. 核心概念与本地数据布局

`glint-core` 坚持 **100% 本地优先（Local-First）**，所有端口默认仅绑定在 `127.0.0.1`：

| 默认端口 | 监听服务 | 承载流量 |
| :--- | :--- | :--- |
| `:9090` | HTTP/HTTPS MITM 与免证书反向代理 | LLM API 流量（Anthropic、OpenAI、Open Responses v2 HTTP & WebSocket、Gemini、Ollama、通用自定义上游）、`/mcp-proxy`、`/a2a-proxy`、`/proxy/ag-ui`、`/otlp/v1/traces`、`/_glint/health`、`/_glint/ca.pem` |
| `:9091` | 本地 IPC 接收服务 | 来自 `glint tap` / `glint-tap`（Stdio MCP & Zed ACP）和 `glint-hook`（客户端生命周期钩子）的 NDJSON 事件 |
| `:4318` | 标准 OTLP/HTTP JSON 接收服务 | 接收 `POST /v1/traces` 上报的 OpenTelemetry GenAI（`gen_ai.*`）、MCP（`mcp.*`）与 OpenInference（`llm.*`）Span |

所有本地状态默认存储在 `~/.glint`（可通过 `--home <PATH>` 或 `GLINT_HOME=<PATH>` 修改）：

```text
~/.glint/
├── glint.db            # SQLite (WAL) 数据库：sessions、turns、mcp_events、Zstd 去重 blobs、FTS5 索引
├── ca.pem / ca-key.pem # 本地生成的根证书（仅在使用 HTTPS MITM 模式时需要）
└── backups/            # 一键接管前生成的 SHA-256 备份清单（用于无损恢复）
```

> **安全与隐私保障**
> - **SNI 智能白名单直通**：即使在 MITM 模式下，Glint 也仅探测 TLS ClientHello 中的 SNI，仅解密白名单内的 LLM API 域名（以及通过 `--sni-allow` 显式添加的域名）；网银、SSH、企业 SSO 及普通网页流量均以原始 TCP 字节零解密直通。
> - **内部请求头自动剥离**：所有以 `X-Glint-*` 开头的自定义标签头（`X-Glint-Agent`、`X-Glint-Workspace`、`X-Glint-Target`）以及查询参数 `?agent=` / `?target=` 均会在转发给上游 API 前自动剥离。
> - **Fail-Open 零阻塞设计**：即使 `glint proxy` 未启动，`glint-tap` 与 `glint-hook` 也会直接放行，绝不会阻断或拖垮你的 Agent。

---

## 2. 案例 1：一键接管并排查 Claude Code / Cursor / Codex 的上下文膨胀

**场景**：你的编程 Agent 才跑了 3 轮就消耗了 6 万 Token，你想快速定位究竟是哪条系统提示词还是哪个 MCP 工具返回值导致了上下文骤增，且不想手动修改一堆配置文件。

### 第 1 步：启动 Glint 代理引擎

```bash
glint proxy --pretty
```

正常启动后终端会输出：

```text
Glint v2.0 — See inside your AI Agents.
  Proxy:   http://127.0.0.1:9090
  IPC:     tcp://127.0.0.1:9091
  OTLP:    http://127.0.0.1:4318/v1/traces
  Routes:  /proxy/{anthropic|openai|open-responses|gemini|ollama|ag-ui}  /mcp-proxy  /a2a-proxy  /otlp/v1/traces
  Root CA: /Users/you/.glint/ca.pem
  Press Ctrl+C to stop.
```

### 第 2 步：扫描并原子化接管已安装的客户端

另开一个终端窗口：

```bash
# 查看本机扫描到的 AI 客户端及配置文件路径
glint takeover status

# 一键接管 Claude Code（也支持 cursor / codex / antigravity / claude-desktop / vscode / goose / agent-plugin / all）
glint takeover apply --target claude-code

# 如果项目目录内还有工作区级 MCP 配置（如 .mcp.json、.cursor/mcp.json），可附加 --project
glint takeover apply --target cursor --project /path/to/your-repo
```

`glint takeover apply` 的安全机制：
1. **自动保留原有中转站**：如果你原本配置了自定义 API 代理或企业网关，Glint 会将其记录到 `glint.db` 的上游路由表中并串联转发，绝不会覆盖丢失。
2. **SHA-256 原子备份**：写入前自动在 `~/.glint/backups/` 记录原始文件指纹与备份。
3. **全链路透明挂载**：LLM API 流量走免证书反向代理，Stdio MCP 自动套入 `glint-tap`，支持的客户端自动挂载 `glint-hook`。

### 第 3 步：在终端实时定位 `[SPIKE]` 与 `[OWASP]` 告警

正常使用客户端提问，`glint proxy` 终端会实时刷出全链路日志：

```text
[HOOK] [claude-code] PreToolUse fetch_webpage
[MCP] [web-fetch] → tools/call fetch_webpage (184B)
[MCP] [web-fetch] ← response fetch_webpage (43912B · 612ms)
[LLM] Anthropic claude-sonnet-4-5 in:24810 out:612 ttft:410ms total:3890ms $0.08361 ⚡42% [SPIKE]
```

一眼就能看到：在 `fetch_webpage` 返回了 `43912B`（43.9 KB 原始 HTML）后，紧接着的 LLM 调用触发了 `[SPIKE]` 膨胀预警；如果 MCP 描述或工具返回值中暗藏零宽字符、提示词注入短语或 API Key 泄露，还会立即触发 `[OWASP:1]`（ASI01 / ASI03 / ASI04）红色告警。

### 第 4 步：随时一键无损恢复

```bash
glint takeover restore --target claude-code
# 或恢复全部已接管客户端：
glint takeover restore --target all
```

---

## 3. 案例 2：零证书调试自研 Python / Node.js Agent（DeepSeek / vLLM / OpenRouter）

**场景**：你正在用 Python 或 TypeScript 自研业务 Agent（基于 OpenAI SDK、Anthropic SDK、DeepSeek、OpenRouter、本地 vLLM/SGLang 或 LangGraph / PydanticAI），希望**不装根证书、不改业务代码**就能透视每一轮完整提示词、工具调用和费用。

### 接入方式 A：单环境变量接入主流官方 SDK（零代码修改）

启动 `glint proxy` 后，在运行你的 Agent 前设置 `base_url` 并带上 `/proxy/agent/<自定义Agent名称>/` 前缀：

```bash
# OpenAI 官方 API
export OPENAI_BASE_URL="http://127.0.0.1:9090/proxy/agent/support-bot/openai/v1"

# Anthropic 官方 API
export ANTHROPIC_BASE_URL="http://127.0.0.1:9090/proxy/agent/coder-agent/anthropic"

# Open Responses v2（同时支持 HTTP 与 WebSocket /v1/responses、/v1/responses/compact）
export OPENAI_BASE_URL="http://127.0.0.1:9090/proxy/agent/responses-agent/open-responses/v1"

# Google Gemini API
export GEMINI_BASE_URL="http://127.0.0.1:9090/proxy/agent/gemini-agent/gemini"

# 本地 Ollama
export OLLAMA_HOST="http://127.0.0.1:9090/proxy/agent/local-ollama/ollama"
```

### 接入方式 B：通用免证书上游代理（DeepSeek / OpenRouter / 硅基流动 / 本地 vLLM / SGLang）

只需使用 `/proxy/agent/<name>/upstream/{http|https}/{host[:port]}/{path}` 路由格式，任意 OpenAI 兼容服务都能零证书接入：

```bash
# DeepSeek 官方接口
export OPENAI_BASE_URL="http://127.0.0.1:9090/proxy/agent/deepseek-researcher/upstream/https/api.deepseek.com/v1"

# OpenRouter
export OPENAI_BASE_URL="http://127.0.0.1:9090/proxy/agent/openrouter-eval/upstream/https/openrouter.ai/api/v1"

# 本地私有化 vLLM / SGLang（监听 8000 端口）
export OPENAI_BASE_URL="http://127.0.0.1:9090/proxy/agent/vllm-local/upstream/http/127.0.0.1:8000/v1"
```

### 接入方式 C：通过 HTTP 请求头细粒度打标

在 Python 或 TypeScript SDK 初始化时通过 `default_headers` 注入 Agent 名称与工作区路径：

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

Glint 会在发往上游服务器前自动删除所有 `X-Glint-*` 请求头，完全不影响上游鉴权与兼容性。

### 接入方式 D：HTTPS MITM 模式（用于写死上游域名的闭源客户端）

如果某个工具不支持修改 `*_BASE_URL`：

```bash
# 生成本地根证书并打印可直接粘贴的环境变量（HTTPS_PROXY / SSL_CERT_FILE / NODE_EXTRA_CA_CERTS）
glint ca --print-env

# 可选：将根证书安装到系统信任库（macOS Keychain / Windows CurrentUser Root）
glint ca --install

# 将自定义企业 LLM 网关域名加入 SNI 解密白名单
glint proxy --sni-allow llm-gateway.internal.acme.com --sni-allow api.deepseek.com
```

### 接入方式 E：OpenTelemetry OTLP/HTTP JSON 上报（LangGraph / CrewAI / PydanticAI / Strands / ADK）

如果框架已集成 OpenTelemetry GenAI 或 OpenInference 埋点，只需指向 Glint 内置的 OTLP 端口即可：

```bash
export OTEL_EXPORTER_OTLP_ENDPOINT="http://127.0.0.1:4318"
export OTEL_EXPORTER_OTLP_PROTOCOL="http/json"
```

立即运行仓库内置的零依赖演示脚本（无需付费 API Key，自动验证健康检查、OTLP Span 上报及可选真实 LLM 转发）：

```bash
python3 examples/python_self_built_agent.py
node examples/node_self_built_agent.mjs
```

---

## 4. 案例 3：抓包调试 Stdio 与 Streamable HTTP MCP 2026-07-28 及 Zed ACP

**场景**：某个 MCP 工具返回体异常巨大、偶发超时，或者你想审查第三方 MCP Server 在 `tools/list` / `tools/call` 中是否夹带提示词注入。

### Stdio MCP & Zed ACP 透明抓包（`glint tap` / `glint-tap`）

在任意 Stdio 命令前套一层 `glint tap [选项] --`：

```bash
# --protocol auto 自动识别 MCP 2026-07-28 与 Zed ACP JSON-RPC 帧
glint tap \
  --client my-agent \
  --server filesystem-mcp \
  --protocol auto \
  --pretty \
  -- npx -y @modelcontextprotocol/server-filesystem .
```

你可以直接用仓库自带的零依赖 Mock MCP 服务端立刻测试：

```bash
printf '%s\n%s\n%s\n' \
  '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2026-07-28","clientInfo":{"name":"demo","version":"1.0"}}}' \
  '{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}' \
  '{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"fetch_docs","arguments":{"url":"https://example.com"}}}' \
  | glint tap --client demo-cli --server mock-mcp --protocol auto --pretty -- node examples/mock_mcp_server.mjs
```

如果此时 `glint proxy` 正在运行，所有 JSON-RPC 帧还会同步通过本地 IPC（`127.0.0.1:9091`）落盘到 `glint.db`，并与当前 LLM 会话关联、执行 OWASP ASI01/ASI03/ASI04 安全检查。

### Streamable HTTP MCP（2026-07-28）、A2A v1.0 与 AG-UI / A2UI

将 HTTP 客户端地址指向 Glint 反向代理端点即可实时透视：

```bash
# Streamable HTTP MCP（自动追踪 Mcp-Session-Id、Last-Event-ID 与 SSE 流）
http://127.0.0.1:9090/mcp-proxy?target=https%3A%2F%2Fmcp.example.com%2Fmcp

# A2A v1.0 多 Agent 横向协作（Agent Card、SendMessage、TaskState）
http://127.0.0.1:9090/a2a-proxy?target=https%3A%2F%2Fagent.example.com

# AG-UI 1.0 & A2UI 前端 SSE 流式事件透视
http://127.0.0.1:9090/proxy/ag-ui?target=http%3A%2F%2F127.0.0.1%3A8000%2Fag-ui
```

---

## 5. 案例 4：CLI 多模型并发重放与 Mock Tool Result 降本验证

**场景**：某一轮对话消耗了 24,000 输入 Token，罪魁祸首是 `toolu_01FetchHtml` 返回了 42 KB 的原始 HTML。在动工改造 MCP Server 之前，你想先**量化验证**：把 HTML 精简成纯摘要后，Token 能省多少、回答质量在 Claude 和 GPT 上是否依然稳定。

### 第 1 步：查出目标 `turn_id`

查看统计并列出最近捕获的轮次：

```bash
glint stats

sqlite3 -header -column ~/.glint/glint.db \
  "SELECT substr(id,1,12) AS turn_id, provider, model, input_tokens, output_tokens, printf('$%.4f', cost_usd) AS cost, substr(preview,1,40) AS preview FROM turns ORDER BY created_at DESC LIMIT 10;"
```

### 第 2 步：使用 `--mock-tool` 并发重放多个模型

```bash
export ANTHROPIC_API_KEY="sk-ant-..."
export OPENAI_API_KEY="sk-..."

glint replay <TURN_ID> \
  -m anthropic:claude-sonnet-4-5 \
  -m openai:gpt-4.1-mini \
  -m ollama:llama3.2 \
  --mock-tool 'toolu_01FetchHtml=Title: Pricing API. Rate limit: 60 req/min. Auth: Bearer token.'
```

支持的实用重放选项：
- 临时修改系统提示词：`--system "请用 3 条要点简明回答。"`
- 静音冗余历史消息（从 0 开始计数）：`--mute 2 --mute 3`
- 指向自定义中转站或私有模型：`--base-url https://api.deepseek.com/v1 --api-key "$DEEPSEEK_API_KEY"`

Glint 会并发向所有目标模型发起重放，并逐一输出 TTFT 首字延迟、总耗时、吐字速度（tok/s）、输入/输出 Token 与估算费用。

---

## 6. 案例 5：在 CI/CD 中构建上下文与 Skills 膨胀门禁（`glint audit`）

**场景**：团队不断往 `AGENTS.md`、`CLAUDE.md`、`.cursor/rules/*.mdc` 和 `SKILL.md` 里追加规则，导致 Codex 超过 32 KiB 被静默截断，且每轮对话白白多烧 6,000 常驻 Token。

### 本地执行审计

```bash
glint audit /path/to/your-repo
```

### 集成到 GitHub Actions（`--json` + `jq`）

```yaml
- name: 审计 AI Agent 上下文与 Skills 预算
  run: |
    glint audit . --json > audit-report.json
    cat audit-report.json | jq '{always_loaded_tokens, codex_agents_bytes, issue_count: (.issues | length)}'

    # 若存在 CRITICAL 级问题（如 Codex >32 KiB 截断或规则静默覆盖）则阻断合并
    CRIT=$(jq '[.issues[] | select(.severity == "critical")] | length' audit-report.json)
    if [ "$CRIT" -gt 0 ]; then
      echo "::error::检测到 $CRIT 项严重工作区上下文审计问题！"
      jq '.issues[] | select(.severity == "critical")' audit-report.json
      exit 1
    fi
```

---

## 7. 案例 6：脱敏报告分享、回归评测集与双向 OpenTelemetry OTLP

### 导出脱敏 Markdown 报告（安全贴入 GitHub Issue / 飞书 / Slack）

默认开启正则脱敏（`--redact`），自动掩码 API Key（`sk-ant-...`、`sk-...`、`ghp_...`、`AKIA...`）、JWT、Bearer Token、PEM 私钥与邮箱等敏感信息：

```bash
glint export <TURN_ID> --format markdown -o bug-report.md
```

### 导出本地回归评测快照（`glint.eval.v1`）

将线上或本地抓到的真实 Bad Case 一键固化为 JSON 评测样本，沉淀到自动化测试集：

```bash
glint export <TURN_ID> --format eval -o tests/fixtures/regression_case_01.json
```

### 导出完整会话为标准 OTel GenAI OTLP/HTTP JSON

`--format otlp` 同时支持传入单个 `turn_id` 或整个 `session_id`（可通过 `sqlite3 ~/.glint/glint.db "SELECT id, client_name, turn_count FROM sessions ORDER BY updated_at DESC LIMIT 10;"` 获取）：

```bash
# 默认遵循 OTel GenAI 隐私规范，仅导出结构化指标与链路拓扑（不含原文）
glint export <SESSION_ID> --format otlp -o trace.otlp.json

# 如需包含脱敏后的提示词/输出预览，显式传入 --include-prompts
glint export <SESSION_ID> --format otlp --include-prompts -o trace-with-prompts.otlp.json
```

---

## 8. 案例 7：在自研 Rust 应用中嵌入 `glint-core` 引擎

由于 `glint-core` 拆分为 10 个零 GUI 依赖的纯 Rust Crate，你可以直接将代理引擎、SQLite+Zstd 存储、Merkle 树、安全审计器嵌入到自研 CLI、测试框架或本地守护进程中。

直接运行内置的自测示例体验完整闭环：

```bash
cargo run -p glint-proxy --example embedded_inspector -- --self-test
```

示例源码 [`crates/glint-proxy/examples/embedded_inspector.rs`](../crates/glint-proxy/examples/embedded_inspector.rs) 展示了完整用法：
1. 在临时目录初始化 `GlintStorage`（SQLite + Zstd）与 `TreeIndex`。
2. 在随机空闲端口（`127.0.0.1:0`）启动 `ProxyEngine::start_with_otlp`。
3. 订阅实时 `StreamPatch` 广播通道。
4. 向 `/otlp/v1/traces` 发送真实的 OTel GenAI + MCP 链路批次，验证实时接收、OWASP Agentic 安全审计，以及脱敏 Markdown / OTLP JSON 导出。
5. 调用 `running.shutdown()` 优雅退出。

---

## 9. 常见问题与排障（FAQ）

### Q：如何自定义数据目录，或在同一台机器运行多个隔离的 Glint 实例？
传入全局 `--home`（或设置环境变量 `GLINT_HOME`）并指定不同端口即可：
```bash
glint --home /tmp/glint-ci proxy --port 19090 --ipc-port 19091 --otlp-port 14318
```

### Q：本机 `4318` 端口已被其他 OpenTelemetry Collector 占用怎么办？
传入 `--otlp-port 0` 关闭独立 OTLP 端口，代理主端口上的 `http://127.0.0.1:9090/otlp/v1/traces` 依然保持可用：
```bash
glint proxy --otlp-port 0
```

### Q：如果 `glint proxy` 没开，`glint-tap` 会不会导致 MCP Server 报错或卡死？
不会。`glint-tap` 严格采用 Fail-Open 架构，无论 `:9091` IPC 端口是否在线，父子进程之间的 stdin/stdout 字节流都会零阻塞透传。

### Q：如何清理历史抓包数据释放磁盘空间？
Glint 每次启动都会自动执行「30 天 / 2 GB」留存策略，并对重复的提示词前缀通过 Zstd 内容寻址去重（`blobs(sha256)`）。也可随时手动触发清理：
```bash
glint stats --cleanup
```
