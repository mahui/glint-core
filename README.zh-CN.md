# Glint Core

<p align="center">
  <a href="README.md">English</a> | <strong>简体中文</strong>
</p>

> **开源、本地优先（Local-First）的 Rust AI Agent 调试引擎与命令行工具链 —— 透视 LLM 提示词上下文、MCP 2026-07-28、Zed ACP、A2A v1.0、AG-UI/A2UI 与 OpenTelemetry GenAI 流量。**
> 采用 **MIT OR Apache-2.0** 双开源协议。零遥测，零云端上传，所有数据仅保留在本机。

`glint-core` 是 **Glint** 背后完全解耦的开源核心引擎与 CLI 工具集。从本地流量拦截、协议解析、AI 客户端原子化配置接管、SQLite + Zstd 去重存储，到 OWASP Agentic Top 10 安全审计与多模型并发重放，所有核心逻辑均在本仓库完全透明开源。

- 📖 **[完整使用指南与实战案例集（中文）](docs/guide.zh-CN.md)**
- 📖 **[Complete Usage Guide & End-to-End Case Studies (EN)](docs/guide.md)**
- 🧪 **[可直接运行的示例集（`examples/`）](examples/README.zh-CN.md)** —— 包含 Python / Node.js 自研 Agent、Stdio MCP 演示服务端与 Rust 嵌入式引擎示例

---

## 核心架构（10 个独立开源 Crate）

| Crate | 核心职责 |
| :--- | :--- |
| [`crates/glint-protocol`](crates/glint-protocol) | `UnifiedTurn` 统一中间表示、Open Responses v2、MCP 2026-07-28、Zed ACP、A2A v1.0、AG-UI/A2UI、双向 OTel GenAI OTLP、OWASP Agentic Top 10 (ASI01–ASI08) 安全规则、企业级认证/402 支付头解码、敏感信息正则脱敏与定价模型 |
| [`crates/glint-adapters`](crates/glint-adapters) | 面向 Anthropic、OpenAI（Chat + Responses v2）、Gemini、Ollama 的零拷贝 SSE / NDJSON / WebSocket 适配器 + `tiktoken` 计数 |
| [`crates/glint-tree`](crates/glint-tree) | 基于 Merkle SHA-256 提示词前缀的对话树构建引擎，支持并行 `tool_result` 与上下文压缩（Compaction）分支识别 |
| [`crates/glint-storage`](crates/glint-storage) | 本地 SQLite (WAL) + Zstd 内容寻址去重存储（`blobs(sha256)`）+ FTS5 全文检索 + 30 天 / 2 GB 自动留存清理 |
| [`crates/glint-proxy`](crates/glint-proxy) | 基于 `hyper` + `tokio-rustls` 的本地 MITM 与免证书反向代理（`:9090`）、自研 Agent 通用上游代理、IPC 接收器（`:9091`）及 OTLP/HTTP 接收器（`:4318`） |
| [`crates/glint-replay`](crates/glint-replay) | 并发多模型 Prompt Replay 引擎，支持 Mock Tool Results 替换测试、历史轮次静音与 `CancellationToken` 止损取消 |
| [`crates/glint-platform`](crates/glint-platform) | 覆盖 8 款主流 AI 客户端的 SHA-256 原子化一键接管与两阶段无损恢复 + 工作区上下文与 Skills 膨胀审计器（`AGENTS.md` / `CLAUDE.md` / `SKILL.md` / Agent Plugins 1.0） |
| [`crates/glint-tap`](crates/glint-tap) | 零依赖双协议 Stdio JSON-RPC 透明探针（`MCP 2026-07-28` + `Zed ACP`），Fail-Open 零阻塞透传 |
| [`crates/glint-hook`](crates/glint-hook) | 耗时 <20ms 的 Fail-Open 生命周期钩子二进制（`SessionStart`、`PreToolUse`、`PostToolUse`、`Stop` 等） |
| [`crates/glint-cli`](crates/glint-cli) | 一体化命令行工具 `glint`（`proxy`、`tap`、`audit`、`replay`、`ca`、`takeover`、`export`、`stats`） |

---

## 安装方式

### 从源码编译（需要 Rust 1.80+）

```bash
git clone https://github.com/mahui/glint-core.git
cd glint-core

# 编译 Release 版本（生成 glint、glint-tap、glint-hook 三个二进制）
cargo build --release -p glint-cli -p glint-tap -p glint-hook

# 或直接安装到 ~/.cargo/bin
cargo install --path crates/glint-cli
cargo install --path crates/glint-tap
cargo install --path crates/glint-hook
```

验证安装：

```bash
glint --help
```

默认情况下，所有本地数据（SQLite 数据库、Zstd Blob、本地根证书、接管备份清单）均保存在 `~/.glint` 目录，可通过全局参数 `--home <PATH>` 或环境变量 `GLINT_HOME=<PATH>` 自定义路径。

---

## 60 秒快速上手

### 1. 启动本地捕获引擎

```bash
glint proxy
```

默认仅监听本机回环地址（`127.0.0.1`），启动三个端口：
- **代理端口**：`http://127.0.0.1:9090`（MITM HTTPS、免证书反向代理、WebSocket、MCP/A2A/AG-UI、`/_glint/health`、`/_glint/ca.pem`、`/otlp/v1/traces`）
- **IPC 端口**：`tcp://127.0.0.1:9091`（接收来自 `glint tap` / `glint-tap` 与 `glint-hook` 的事件）
- **OTLP/HTTP JSON 端口**：`http://127.0.0.1:4318/v1/traces`（接收 OpenTelemetry `gen_ai.*`、`mcp.*` 及 OpenInference `llm.*` 链路 Span）

### 2. 零改动调试你自研的 AI Agent（免装证书）

无需修改业务代码、无需安装本地根证书，只需通过环境变量将 SDK 的 `base_url` 指向 Glint 反向代理即可：

```bash
# 官方 OpenAI / Anthropic / Gemini / Ollama SDK（自动标注 Agent 名称）
export OPENAI_BASE_URL="http://127.0.0.1:9090/proxy/agent/my-agent/openai/v1"
export ANTHROPIC_BASE_URL="http://127.0.0.1:9090/proxy/agent/my-agent/anthropic"

# 任意 OpenAI 兼容服务或私有化部署（DeepSeek / OpenRouter / 硅基流动 / 本地 vLLM / SGLang）
export OPENAI_BASE_URL="http://127.0.0.1:9090/proxy/agent/my-agent/upstream/https/api.deepseek.com/v1"
export OPENAI_BASE_URL="http://127.0.0.1:9090/proxy/agent/local-vllm/upstream/http/127.0.0.1:8000/v1"

# OpenTelemetry GenAI 链路追踪（LangGraph / CrewAI / PydanticAI / Strands / Google ADK / OpenAI Agents SDK）
export OTEL_EXPORTER_OTLP_ENDPOINT="http://127.0.0.1:4318"
export OTEL_EXPORTER_OTLP_PROTOCOL="http/json"
```

也可以通过 HTTP 请求头动态打标（Glint 会在转发给上游前自动剥离所有 `X-Glint-*` 内部头，绝不泄露给第三方接口）：
- `X-Glint-Agent: my-research-agent` —— 为会话指定自定义 Agent 名称
- `X-Glint-Workspace: /path/to/repo` —— 关联项目工作区路径
- `X-Glint-Target: https://openrouter.ai/api/v1` —— 动态覆写上游目标地址

### 3. 一键接管主流 AI 编程客户端

```bash
# 扫描本机已安装的 8 类 AI 客户端（Claude Code / Antigravity / Claude Desktop / Cursor / VS Code / Codex / Goose / Agent Plugins 1.0）
glint takeover status

# 原子化接管指定客户端（修改前自动记录 SHA-256 备份清单）
glint takeover apply --target claude-code

# 两阶段无损恢复原始配置
glint takeover restore --target claude-code
```

### 4. 实时透视 Stdio MCP 2026-07-28 或 Zed ACP 通信

```bash
glint tap --protocol auto --pretty -- npx -y @modelcontextprotocol/server-filesystem .
```

也可直接运行仓库自带的零依赖 Mock MCP 服务端，5 秒体验彩色 JSON-RPC 配对延迟输出：

```bash
glint tap --protocol auto --pretty -- node examples/mock_mcp_server.mjs
```

### 5. 工作区上下文与 Skills 膨胀审计（本地或 CI）

```bash
glint audit .
glint audit . --json
```

自动扫描项目中的 `AGENTS.md`、`CLAUDE.md`、`.cursorrules`、`.cursor/rules/*.mdc`、`SKILL.md` 及 `.claude-plugin/plugin.json`，精准识别常驻 Token 预算、Codex 32 KiB 静默截断、L2 技能正文 >5,000 Token 膨胀及规则静默覆盖（Silent Shadowing）问题。

---

## 完整 CLI 命令速查表

所有子命令均支持全局参数 `--home <PATH>`（或环境变量 `GLINT_HOME`，默认 `~/.glint`）。

| 子命令 | 功能与核心参数 |
| :--- | :--- |
| `glint proxy` | 启动本地代理（`--port 9090`）、IPC（`--ipc-port 9091`）与 OTLP 接收器（`--otlp-port 4318`，设为 `0` 可关闭独立端口）。可选：`--sni-allow <DOMAIN>`（可重复）、`--system-proxy`（支持崩溃自动恢复）、`--pretty`（默认 `true`）。 |
| `glint tap` | 包裹任意 Stdio MCP / Zed ACP 子进程实现零阻塞抓包。参数：`--client <NAME>`、`--server <NAME>`、`--port 9091`、`--protocol auto\|mcp\|acp`、`--pretty`、`-- <CMD> [ARGS...]`。也可单独使用 `glint-tap`。 |
| `glint audit [WORKSPACE]` | 审计工作区上下文文件与 Skills 膨胀（默认 `.`）。参数：`--json` 输出机器可读 JSON（适合 CI 门禁）。 |
| `glint replay <TURN_ID>` | 并发跨模型重放指定历史轮次。参数：`-m/--model <provider:model>`（可重复，如 `anthropic:claude-sonnet-4-5`、`openai:gpt-4.1`、`ollama:llama3.2`）、`--system <TEXT>`、`--mock-tool <tool_call_id=replacement>`（可重复）、`--mute <INDEX>`（从 0 开始，可重复）、`--base-url <URL>`、`--api-key <KEY>`。 |
| `glint ca` | 管理本地根证书（`~/.glint/ca.pem`）。参数：`--port 9090`、`--install`（写入系统信任库）、`--print-env`（打印可直接复制的 `HTTPS_PROXY`、`SSL_CERT_FILE`、`NODE_EXTRA_CA_CERTS`、`OTEL_EXPORTER_OTLP_*` 环境变量片段）。 |
| `glint takeover [ACTION]` | 扫描（`status`）、原子化接管（`apply`）或无损恢复（`restore`）客户端配置。参数：`--target claude-code\|antigravity\|claude-desktop\|cursor\|vscode\|codex\|goose\|agent-plugin\|all`、`--project <PATH>`（可重复）、`--port 9090`、`--ipc-port 9091`。 |
| `glint export <ID>` | 导出历史轮次（`otlp` 格式支持传入 Turn ID 或 Session ID）。参数：`--format markdown\|eval\|otlp`、`--redact`（默认 `true` 开启脱敏）、`--include-prompts`（用于 `otlp`，遵循 OTel 隐私规范默认 `false`）、`-o/--output <PATH>`。 |
| `glint stats` | 输出今日费用（USD）、会话/轮次/MCP 统计与 SQLite+Zstd 去重存储统计 JSON。参数：`--cleanup` 执行 30 天 / 2 GB 过期数据清理。 |
| `glint-hook` | 独立生命周期 Hook 二进制（耗时 <20ms，Fail-Open）：`--client claude-code\|antigravity`、`--event SessionStart\|PreInvocation\|PostInvocation\|PreToolUse\|PostToolUse\|Stop`、`--port 9091`（从 stdin 读取 JSON）。 |

---

## 反向代理与开放协议路由表（`127.0.0.1:9090`）

| 路由路径 | 协议与转发说明 |
| :--- | :--- |
| `/proxy/anthropic/...` | 免证书 Anthropic Messages API 代理（默认上游 `https://api.anthropic.com`） |
| `/proxy/openai/...` | 免证书 OpenAI Chat Completions / Responses API 代理（默认上游 `https://api.openai.com`） |
| `/proxy/open-responses/...` | Open Responses v2 HTTP 与 WebSocket 透明帧透视（`/v1/responses`、`/v1/responses/compact`） |
| `/proxy/gemini/...` | 免证书 Google Gemini API 代理（默认上游 `https://generativelanguage.googleapis.com`） |
| `/proxy/ollama/...` | 本地 Ollama API 代理（默认上游 `http://127.0.0.1:11434`） |
| `/proxy/upstream/{http\|https}/{host[:port]}/{path...}` | 通用免证书上游代理（无缝适配 DeepSeek、OpenRouter、vLLM、SGLang 及企业内网网关） |
| `/proxy/agent/<name>/...` | 任意路由前缀包装，单环境变量即可为会话打标 `client_name = <name>` |
| `/mcp-proxy?target=<encoded_url>` | MCP 2026-07-28 Stateless & Streamable HTTP 反向代理（追踪 `Mcp-Session-Id`、`Last-Event-ID` 与 OWASP ASI01/ASI04 投毒检测） |
| `/a2a-proxy?target=<encoded_url>` | A2A v1.0 多 Agent 横向协作代理（Agent Card、`SendMessage`、`SubscribeToTask`、`TaskState`） |
| `/proxy/ag-ui?target=<encoded_url>` | AG-UI 1.0 与 A2UI 前端 SSE 流式事件透视 |
| `/otlp/v1/traces`（及 `:4318/v1/traces`） | OTLP/HTTP JSON 链路接收端点（兼容 `gen_ai.*`、`mcp.*`、OpenInference `llm.*`） |
| `/_glint/health` · `/_glint/ca.pem` | 本地引擎健康检查与根证书下载端点 |

---

## 典型实战案例

完整端到端排查步骤请参阅 **[`docs/guide.zh-CN.md`](docs/guide.zh-CN.md)**（中文）或 **[`docs/guide.md`](docs/guide.md)**（英文）：

1. **排查编程 Agent 的上下文膨胀峰值**：一键接管 Claude Code / Cursor，捕获 `[SPIKE]` 告警并定位 42 KB HTML `tool_result` 罪魁祸首。
2. **调试自研 Python / Node.js Agent（DeepSeek / vLLM / OpenRouter）**：零证书 `base_url` 转发 + `X-Glint-Agent` 标签 + OTel OTLP Span 上报（见 [`examples/python_self_built_agent.py`](examples/python_self_built_agent.py) 与 [`examples/node_self_built_agent.mjs`](examples/node_self_built_agent.mjs)）。
3. **抓包调试 Stdio / Streamable HTTP MCP 2026-07-28 与 Zed ACP 服务端**：配对请求/响应耗时、体量统计与工具投毒预警（见 [`examples/mock_mcp_server.mjs`](examples/mock_mcp_server.mjs)）。
4. **CLI 多模型并发重放与 Mock Tool Result 降本验证**：使用 `glint replay <turn_id> -m ... --mock-tool ...` 对比不同模型质量、TTFT 与 Token 降幅。
5. **在 CI/CD 中拦截上下文与 Skills 膨胀**：使用 `glint audit . --json` 在 Pull Request 阶段自动拦截超 32 KiB 的 `AGENTS.md` 或规则静默覆盖。
6. **脱敏分享、回归评测集与 OTLP 导出**：一键导出脱敏 Markdown、本地 `glint.eval.v1` 评测基线及标准 OTel OTLP Trace。
7. **在自研 Rust 工具中嵌入 `glint-core`**：运行 `cargo run -p glint-proxy --example embedded_inspector -- --self-test` 体验 `GlintStorage` + `TreeIndex` + `ProxyEngine` 嵌入式开发。

---

## 作为 Rust 库嵌入使用

```toml
[dependencies]
glint-protocol = { git = "https://github.com/mahui/glint-core.git", tag = "v0.1.0" }
glint-storage  = { git = "https://github.com/mahui/glint-core.git", tag = "v0.1.0" }
glint-tree     = { git = "https://github.com/mahui/glint-core.git", tag = "v0.1.0" }
glint-proxy    = { git = "https://github.com/mahui/glint-core.git", tag = "v0.1.0" }
```

完整可编译运行示例见 [`crates/glint-proxy/examples/embedded_inspector.rs`](crates/glint-proxy/examples/embedded_inspector.rs)，展示如何启动内嵌代理与 OTLP 接收器、实时订阅 `StreamPatch` 事件、运行 OWASP 安全检测并导出 Markdown / OTLP JSON。

---

## 桌面端 GUI

如果您需要原生 macOS / Windows / Linux 图形化界面（包含交互式 Context Bloat Curve 膨胀曲线、可视化多模型并排 Diff / MergeView 与 OWASP 安全雷达），**Glint Desktop** 是基于 `glint-core` 构建的独立商业桌面发行版。

---

## 开源协议

本仓库采用双开源协议，您可任选其一使用：

- Apache License, Version 2.0（[LICENSE-APACHE](LICENSE-APACHE)）
- MIT License（[LICENSE-MIT](LICENSE-MIT)）
