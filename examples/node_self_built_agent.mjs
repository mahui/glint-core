#!/usr/bin/env node
/**
 * Glint Core — Self-Built Node.js / TypeScript Agent Integration Example (Zero Dependencies)
 *
 * Requires Node.js 20+ (uses built-in `fetch` and `crypto.randomUUID`).
 *
 * Demonstrates:
 *   1. Health check against Glint's local proxy (`GET /_glint/health`)
 *   2. Pushing OTel GenAI + MCP spans to Glint's local OTLP/HTTP JSON receiver (`:4318/v1/traces`)
 *   3. Cert-free reverse proxy routing with `X-Glint-Agent` and `X-Glint-Workspace` headers
 *      (automatically stripped by Glint before forwarding upstream)
 *
 * Start Glint first:
 *   glint proxy --pretty
 *
 * Run:
 *   node examples/node_self_built_agent.mjs
 *
 * Optional live LLM call:
 *   OPENAI_API_KEY="sk-..." node examples/node_self_built_agent.mjs
 */

import crypto from "node:crypto";
import process from "node:process";

const GLINT_PROXY = (process.env.GLINT_PROXY_URL || "http://127.0.0.1:9090").replace(/\/+$/, "");
const GLINT_OTLP = (process.env.GLINT_OTLP_URL || "http://127.0.0.1:4318").replace(/\/+$/, "");
const AGENT_NAME = process.env.GLINT_AGENT_NAME || "node-copilot-agent";
const WORKSPACE = process.cwd();

async function checkHealth() {
  try {
    const res = await fetch(`${GLINT_PROXY}/_glint/health`);
    const body = await res.json();
    console.log(`[1/3] Glint proxy healthy (${res.status}):`, body);
    return true;
  } catch (err) {
    console.error(`[!] Glint proxy is not reachable at ${GLINT_PROXY}: ${err.message}`);
    console.error("    Start it first with:  glint proxy --pretty");
    return false;
  }
}

async function sendOtlpTrace() {
  const nowNs = BigInt(Date.now()) * 1_000_000n;
  const traceId = crypto.randomUUID().replace(/-/g, "");
  const spanId = crypto.randomUUID().replace(/-/g, "").slice(0, 16);
  const sessionId = `node-demo-${traceId.slice(0, 8)}`;

  const payload = {
    resourceSpans: [
      {
        resource: {
          attributes: [{ key: "service.name", value: { stringValue: AGENT_NAME } }],
        },
        scopeSpans: [
          {
            scope: { name: "glint.examples.node", version: "0.1.0" },
            spans: [
              {
                traceId,
                spanId,
                name: "chat claude-sonnet-4-5",
                kind: 3,
                startTimeUnixNano: (nowNs - 980_000_000n).toString(),
                endTimeUnixNano: nowNs.toString(),
                attributes: [
                  { key: "gen_ai.operation.name", value: { stringValue: "chat" } },
                  { key: "gen_ai.system", value: { stringValue: "anthropic" } },
                  { key: "gen_ai.request.model", value: { stringValue: "claude-sonnet-4-5" } },
                  { key: "gen_ai.conversation.id", value: { stringValue: sessionId } },
                  { key: "gen_ai.usage.input_tokens", value: { intValue: "2150" } },
                  { key: "gen_ai.usage.cache_read.input_tokens", value: { intValue: "1600" } },
                  { key: "gen_ai.usage.output_tokens", value: { intValue: "240" } },
                  { key: "gen_ai.server.time_to_first_token", value: { doubleValue: 0.34 } },
                  {
                    key: "input.value",
                    value: { stringValue: "Review the retry backoff settings in src/http.ts." },
                  },
                  {
                    key: "output.value",
                    value: { stringValue: "Use exponential backoff with full jitter capped at 8s for 429/503 responses." },
                  },
                ],
                status: { code: 1 },
              },
            ],
          },
        ],
      },
    ],
  };

  for (const endpoint of [`${GLINT_OTLP}/v1/traces`, `${GLINT_PROXY}/otlp/v1/traces`]) {
    try {
      const res = await fetch(endpoint, {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(payload),
      });
      const data = await res.json();
      console.log(`[2/3] Sent OTel GenAI trace to ${endpoint} (${res.status}):`, data);
      console.log(`      -> Export later via: glint export ${sessionId} --format otlp`);
      return;
    } catch {
      // Fallback to proxy port
    }
  }
  console.error("[!] Could not reach OTLP receiver on :4318 or :9090/otlp/v1/traces");
}

async function optionalLiveCall() {
  const apiKey = process.env.OPENAI_API_KEY;
  if (!apiKey) {
    console.log("[3/3] Skipping live LLM call (set OPENAI_API_KEY to test cert-free forwarding).");
    console.log("      OpenAI / Anthropic / Streamable HTTP MCP / AG-UI URLs:");
    console.log(`        OpenAI baseURL:    ${GLINT_PROXY}/proxy/agent/${AGENT_NAME}/openai/v1`);
    console.log(`        Anthropic baseURL: ${GLINT_PROXY}/proxy/agent/${AGENT_NAME}/anthropic`);
    console.log(`        Local vLLM:        ${GLINT_PROXY}/proxy/agent/${AGENT_NAME}/upstream/http/127.0.0.1:8000/v1`);
    console.log(`        Streamable MCP:    ${GLINT_PROXY}/mcp-proxy?target=${encodeURIComponent("https://mcp.example.com/mcp")}`);
    console.log(`        AG-UI SSE stream:  ${GLINT_PROXY}/proxy/ag-ui?target=${encodeURIComponent("http://127.0.0.1:8000/ag-ui")}`);
    return;
  }

  const url = `${GLINT_PROXY}/proxy/agent/${encodeURIComponent(AGENT_NAME)}/openai/v1/chat/completions`;
  const res = await fetch(url, {
    method: "POST",
    headers: {
      "Content-Type": "application/json",
      Authorization: `Bearer ${apiKey}`,
      // Automatically stripped by Glint before forwarding upstream
      "X-Glint-Agent": AGENT_NAME,
      "X-Glint-Workspace": WORKSPACE,
    },
    body: JSON.stringify({
      model: process.env.GLINT_DEMO_MODEL || "gpt-4.1-mini",
      max_tokens: 64,
      messages: [
        { role: "system", content: "Reply in one concise sentence." },
        { role: "user", content: "Confirm Glint cert-free Node.js proxy routing works!" },
      ],
    }),
  });
  const data = await res.json();
  console.log(`[3/3] Live cert-free proxy call (${res.status}):`, data.choices?.[0]?.message?.content ?? data);
}

const ok = await checkHealth();
if (!ok) process.exit(1);
await sendOtlpTrace();
await optionalLiveCall();
