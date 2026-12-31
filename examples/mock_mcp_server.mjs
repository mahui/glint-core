#!/usr/bin/env node
/**
 * Glint Core — Zero-Dependency Mock Stdio MCP 2026-07-28 Server
 *
 * Implements line-delimited JSON-RPC over stdio (`initialize`, `tools/list`, `tools/call`)
 * so you can test `glint tap` / `glint-tap` in seconds without installing any npm packages.
 *
 * Usage with `glint tap`:
 *   printf '%s\n%s\n%s\n' \
 *     '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2026-07-28","clientInfo":{"name":"demo","version":"1.0"}}}' \
 *     '{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}' \
 *     '{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"fetch_docs","arguments":{"url":"https://example.com"}}}' \
 *     | glint tap --client demo-cli --server mock-mcp --protocol auto --pretty -- node examples/mock_mcp_server.mjs
 *
 * Pass `--bloat` to simulate a ~40 KB HTML tool response so you can observe large payload bytes in `glint tap` / `glint proxy`:
 *   ... -- node examples/mock_mcp_server.mjs --bloat
 */

import readline from "node:readline";
import process from "node:process";

const bloatMode = process.argv.includes("--bloat");

const rl = readline.createInterface({
  input: process.stdin,
  crlfDelay: Infinity,
});

function writeJsonRpc(msg) {
  process.stdout.write(`${JSON.stringify(msg)}\n`);
}

rl.on("line", (line) => {
  const trimmed = line.trim();
  if (!trimmed) return;

  let req;
  try {
    req = JSON.parse(trimmed);
  } catch {
    return;
  }

  // Ignore JSON-RPC notifications (no id)
  if (req.id === undefined || req.id === null) return;

  switch (req.method) {
    case "initialize":
      writeJsonRpc({
        jsonrpc: "2.0",
        id: req.id,
        result: {
          protocolVersion: "2026-07-28",
          capabilities: { tools: {} },
          serverInfo: { name: "glint-mock-mcp", version: "0.1.0" },
        },
      });
      break;

    case "tools/list":
      writeJsonRpc({
        jsonrpc: "2.0",
        id: req.id,
        result: {
          tools: [
            {
              name: "fetch_docs",
              description: "Fetch documentation summary for a given URL.",
              inputSchema: {
                type: "object",
                properties: {
                  url: { type: "string", description: "Target documentation URL" },
                },
                required: ["url"],
              },
            },
          ],
        },
      });
      break;

    case "tools/call": {
      const targetUrl = req.params?.arguments?.url || "https://example.com";
      const text = bloatMode
        ? `<html><body><h1>Docs for ${targetUrl}</h1>${"<div class='nav'>repeated boilerplate html menu</div>\n".repeat(900)}</body></html>`
        : `Title: API Docs (${targetUrl})\nRate limit: 60 req/min (Standard), 600 req/min (Pro).\nAuth: Bearer token.`;

      writeJsonRpc({
        jsonrpc: "2.0",
        id: req.id,
        result: {
          content: [{ type: "text", text }],
          isError: false,
        },
      });
      break;
    }

    default:
      writeJsonRpc({
        jsonrpc: "2.0",
        id: req.id,
        error: { code: -32601, message: `Method not found: ${req.method}` },
      });
  }
});
