import assert from "node:assert/strict";
import { readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";

const [root, traceFile, mode = "suppressed", url = "http://127.0.0.1:7999/mcp"] =
  process.argv.slice(2);
assert.ok(root && traceFile);
if (root === "--create-fixture") {
  // Fill the first lexical candidate page so the callee is reached only through the graph.
  const distractors = Array.from({ length: 240 }, (_, index) =>
    `def lexical_distractor_${index}():\n    return 'zg_bench_anchor'\n`);
  writeFileSync(join(traceFile, "probe.py"), [
    "def zg_bench_anchor():\n    return downstream_evidence()\n",
    "def downstream_evidence():\n    return 42\n",
    ...distractors,
  ].join("\n"));
  process.exit(0);
}
assert.ok(mode === "suppressed" || mode === "visible");

let sessionId;
let protocolVersion;
async function exchange(method, params, id) {
  const headers = {
    accept: "application/json, text/event-stream",
    "content-type": "application/json",
  };
  if (sessionId) headers["mcp-session-id"] = sessionId;
  if (protocolVersion) headers["mcp-protocol-version"] = protocolVersion;
  const response = await fetch(url, {
    method: "POST",
    headers,
    signal: AbortSignal.timeout(30_000),
    body: JSON.stringify({ jsonrpc: "2.0", id, method, params }),
  });
  assert.ok(response.ok, `MCP ${method} returned HTTP ${response.status}`);
  sessionId ||= response.headers.get("mcp-session-id");
  if (id === undefined) return;
  const type = response.headers.get("content-type") ?? "";
  const body = await response.text();
  const message = type.includes("text/event-stream")
    ? body.split(/\r?\n\r?\n/).map((event) => event.split(/\r?\n/)
      .filter((line) => line.startsWith("data:"))
      .map((line) => line.slice(5).trimStart()).join("\n"))
      .filter(Boolean).map((data) => JSON.parse(data)).find((event) => event.id === id)
    : JSON.parse(body);
  assert.ok(message && !message.error && message.id === id, `MCP ${method} failed`);
  return message.result;
}

const handshake = await exchange("initialize", {
  protocolVersion: "2025-03-26",
  capabilities: {},
  clientInfo: { name: "swe-qa-graph-probe", version: "1" },
}, 1);
protocolVersion = handshake.protocolVersion;
await exchange("notifications/initialized", {});

const visible = mode === "visible";
const requests = [
  { arguments: { limit: 1 }, active: true, eligible: false },
  { arguments: { limit: 10 }, active: true, eligible: true },
  { arguments: { limit: 10, graphSearch: { mode: "off" } }, active: false, eligible: false },
];
for (const [index, probe] of requests.entries()) {
  const result = await exchange("tools/call", {
    name: "zvec_grep_search",
    arguments: { root, fts: "zg_bench_anchor", autoUpdate: false, preview: "full", ...probe.arguments },
  }, index + 2);
  assert.ok(!result.isError, `graph probe search ${index + 1} failed`);
  const text = result.content.filter((part) => part.type === "text")
    .map((part) => part.text).join("\n");
  assert.match(text, /def zg_bench_anchor\(/);
  if (!visible || !probe.active) assert.doesNotMatch(text, /^related:\s*$/m);
  if (visible && index === 0) assert.match(text, /^related:\s*$/m);
}

const observations = readFileSync(traceFile, "utf8").split("\n").filter(Boolean)
  .map((line) => JSON.parse(line));
assert.equal(observations.length, requests.length, "candidate must emit the graph benchmark observations");
for (const [index, row] of observations.entries()) {
  const probe = requests[index];
  assert.equal(row.version, 1);
  assert.equal(row.graph_active, probe.active);
  assert.equal(row.policy, probe.active ? "pattern_two_track" : null);
  if (probe.active) assert.ok(row.expanded_candidates > 0, "probe did not reach its graph neighbor");
  assert.equal(row.anchor_tail_eligible, probe.eligible);
  assert.equal(row.appendix_present, false);
  if (!visible || !probe.active) assert.equal(row.related_count, 0);
  if (visible && index === 0) assert.ok(row.related_count > 0);
}
console.log(JSON.stringify(observations));
