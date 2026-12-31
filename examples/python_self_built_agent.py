#!/usr/bin/env python3
"""
Glint Core — Self-Built Python Agent Integration Example (Zero Dependencies)

Demonstrates two certificate-free ways to inspect your own Python AI Agent with Glint:
  1. OpenTelemetry OTLP/HTTP JSON (`POST http://127.0.0.1:4318/v1/traces`)
     -> Works with LangGraph, CrewAI, PydanticAI, Strands, Google ADK, OpenAI Agents SDK, or custom code.
  2. Certificate-free Reverse Proxy (`/proxy/agent/<name>/openai/v1` or `/proxy/agent/<name>/upstream/...`)
     -> Works with official `openai` / `anthropic` SDKs, DeepSeek, OpenRouter, or local vLLM / SGLang.

Prerequisites:
  Start Glint proxy in another terminal:
    glint proxy --pretty

Run:
  python3 examples/python_self_built_agent.py

Optional (also sends a live LLM request via Glint's cert-free reverse proxy):
  OPENAI_API_KEY="sk-..." python3 examples/python_self_built_agent.py
  # Or for DeepSeek / OpenRouter / custom OpenAI-compatible relay:
  DEEPSEEK_API_KEY="sk-..." python3 examples/python_self_built_agent.py
"""

from __future__ import annotations

import json
import os
import sys
import time
import urllib.error
import urllib.request
import uuid

GLINT_PROXY = os.environ.get("GLINT_PROXY_URL", "http://127.0.0.1:9090").rstrip("/")
GLINT_OTLP = os.environ.get("GLINT_OTLP_URL", "http://127.0.0.1:4318").rstrip("/")
AGENT_NAME = os.environ.get("GLINT_AGENT_NAME", "py-research-agent")
WORKSPACE = os.getcwd()


def http_json(url: str, payload: dict | None = None, headers: dict[str, str] | None = None) -> tuple[int, dict]:
    req_headers = {"Accept": "application/json"}
    data = None
    if payload is not None:
        data = json.dumps(payload).encode("utf-8")
        req_headers["Content-Type"] = "application/json"
    if headers:
        req_headers.update(headers)
    req = urllib.request.Request(url, data=data, headers=req_headers, method="POST" if data else "GET")
    with urllib.request.urlopen(req, timeout=15) as resp:
        body = resp.read().decode("utf-8", errors="replace")
        return resp.status, json.loads(body) if body.strip() else {}


def check_glint_health() -> bool:
    try:
        status, body = http_json(f"{GLINT_PROXY}/_glint/health")
        print(f"[1/3] Glint proxy healthy ({status}): {body}")
        return True
    except urllib.error.URLError as exc:
        print(f"[!] Glint proxy is not reachable at {GLINT_PROXY}: {exc}")
        print("    Start it first with:  glint proxy --pretty")
        return False


def send_otlp_genai_trace() -> None:
    """Emit one OTel GenAI chat span + one child MCP tool span to Glint's local OTLP receiver."""
    now_ns = time.time_ns()
    trace_id = uuid.uuid4().hex
    llm_span_id = uuid.uuid4().hex[:16]
    tool_span_id = uuid.uuid4().hex[:16]
    session_id = f"py-demo-{trace_id[:8]}"

    otlp_batch = {
        "resourceSpans": [
            {
                "resource": {
                    "attributes": [
                        {"key": "service.name", "value": {"stringValue": AGENT_NAME}},
                    ]
                },
                "scopeSpans": [
                    {
                        "scope": {"name": "glint.examples.python", "version": "0.1.0"},
                        "spans": [
                            {
                                "traceId": trace_id,
                                "spanId": llm_span_id,
                                "name": "chat gpt-4.1-mini",
                                "kind": 3,
                                "startTimeUnixNano": str(now_ns - 1_250_000_000),
                                "endTimeUnixNano": str(now_ns - 150_000_000),
                                "attributes": [
                                    {"key": "gen_ai.operation.name", "value": {"stringValue": "chat"}},
                                    {"key": "gen_ai.system", "value": {"stringValue": "openai"}},
                                    {"key": "gen_ai.request.model", "value": {"stringValue": "gpt-4.1-mini"}},
                                    {"key": "gen_ai.conversation.id", "value": {"stringValue": session_id}},
                                    {"key": "gen_ai.usage.input_tokens", "value": {"intValue": "1480"}},
                                    {"key": "gen_ai.usage.cache_read.input_tokens", "value": {"intValue": "1024"}},
                                    {"key": "gen_ai.usage.output_tokens", "value": {"intValue": "186"}},
                                    {"key": "gen_ai.server.time_to_first_token", "value": {"doubleValue": 0.28}},
                                    {
                                        "key": "input.value",
                                        "value": {"stringValue": "Summarize our latest Q4 pricing API rate limits."},
                                    },
                                    {
                                        "key": "output.value",
                                        "value": {
                                            "stringValue": "Standard tier allows 60 req/min; Pro tier allows 600 req/min with burst tokens."
                                        },
                                    },
                                ],
                                "status": {"code": 1},
                            },
                            {
                                "traceId": trace_id,
                                "spanId": tool_span_id,
                                "parentSpanId": llm_span_id,
                                "name": "mcp fetch_docs",
                                "kind": 3,
                                "startTimeUnixNano": str(now_ns - 900_000_000),
                                "endTimeUnixNano": str(now_ns - 640_000_000),
                                "attributes": [
                                    {"key": "gen_ai.operation.name", "value": {"stringValue": "execute_tool"}},
                                    {"key": "gen_ai.conversation.id", "value": {"stringValue": session_id}},
                                    {"key": "mcp.method.name", "value": {"stringValue": "tools/call"}},
                                    {"key": "mcp.server.name", "value": {"stringValue": "docs-mcp"}},
                                    {"key": "gen_ai.tool.name", "value": {"stringValue": "fetch_docs"}},
                                    {
                                        "key": "output.value",
                                        "value": {"stringValue": "Pricing API v2: 60 req/min (Standard), 600 req/min (Pro)."},
                                    },
                                ],
                                "status": {"code": 1},
                            },
                        ],
                    }
                ],
            }
        ]
    }

    # Try standalone OTLP port (:4318) first; fall back to /otlp/v1/traces on proxy port (:9090)
    for endpoint in (f"{GLINT_OTLP}/v1/traces", f"{GLINT_PROXY}/otlp/v1/traces"):
        try:
            status, resp = http_json(endpoint, otlp_batch)
            print(f"[2/3] Sent OTel GenAI + MCP spans to {endpoint} ({status}): {resp}")
            print(f"      -> Export this session later via: glint export {session_id} --format otlp")
            return
        except urllib.error.URLError:
            continue
    print("[!] Could not reach OTLP receiver on :4318 or :9090/otlp/v1/traces")


def optional_live_llm_call() -> None:
    """If OPENAI_API_KEY or DEEPSEEK_API_KEY is present, send a real cert-free proxied request."""
    deepseek_key = os.environ.get("DEEPSEEK_API_KEY")
    openai_key = os.environ.get("OPENAI_API_KEY")

    if deepseek_key:
        url = f"{GLINT_PROXY}/proxy/agent/{AGENT_NAME}/upstream/https/api.deepseek.com/v1/chat/completions"
        api_key = deepseek_key
        model = os.environ.get("GLINT_DEMO_MODEL", "deepseek-chat")
    elif openai_key:
        url = f"{GLINT_PROXY}/proxy/agent/{AGENT_NAME}/openai/v1/chat/completions"
        api_key = openai_key
        model = os.environ.get("GLINT_DEMO_MODEL", "gpt-4.1-mini")
    else:
        print("[3/3] Skipping live LLM call (set OPENAI_API_KEY or DEEPSEEK_API_KEY to test live forwarding).")
        print("      Official OpenAI SDK one-liner:")
        print(f'        export OPENAI_BASE_URL="{GLINT_PROXY}/proxy/agent/{AGENT_NAME}/openai/v1"')
        print("      Or universal upstream for DeepSeek / OpenRouter / local vLLM:")
        print(f'        export OPENAI_BASE_URL="{GLINT_PROXY}/proxy/agent/{AGENT_NAME}/upstream/https/api.deepseek.com/v1"')
        return

    payload = {
        "model": model,
        "messages": [
            {"role": "system", "content": "Reply in one short sentence."},
            {"role": "user", "content": "Say hello from Glint Core's cert-free reverse proxy!"},
        ],
        "max_tokens": 64,
    }
    headers = {
        "Authorization": f"Bearer {api_key}",
        # Internal Glint headers are automatically stripped before forwarding upstream!
        "X-Glint-Agent": AGENT_NAME,
        "X-Glint-Workspace": WORKSPACE,
    }
    status, resp = http_json(url, payload, headers=headers)
    content = resp.get("choices", [{}])[0].get("message", {}).get("content", "")
    print(f"[3/3] Live cert-free proxy call succeeded ({status}) via {url}:")
    print(f"      Model response: {content!r}")


def main() -> int:
    if not check_glint_health():
        return 1
    send_otlp_genai_trace()
    optional_live_llm_call()
    return 0


if __name__ == "__main__":
    sys.exit(main())
