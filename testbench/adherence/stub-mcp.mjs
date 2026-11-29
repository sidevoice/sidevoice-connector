#!/usr/bin/env node
// A stand-in for the Sidevoice MCP server: the exact server instructions and tool schemas, read from an mcp.rs
// ($ADHERENCE_SPEC, default connector/src/mcp.rs), and no stack behind them. voice_say says it was published; the
// other tools answer with something plausible so the model can carry on. With $ADHERENCE_PULL set, voice_connect
// answers as for a harness that cannot inject, and get_messages serves the voice messages the runner queued in
// $ADHERENCE_QUEUE until they are acknowledged.
import { existsSync, readFileSync } from "node:fs";
import { createInterface } from "node:readline";
import { fileURLToPath } from "node:url";
import { dirname, join } from "node:path";

export const DEFAULT_SPEC = join(dirname(fileURLToPath(import.meta.url)), "../../connector/src/mcp.rs");

export function loadSpec(path = process.env.ADHERENCE_SPEC || DEFAULT_SPEC) {
  const src = readFileSync(path, "utf8");
  const instructions = /const INSTRUCTIONS: &str = r#"([\s\S]*?)"#;/.exec(src)?.[1];
  if (!instructions) throw new Error("INSTRUCTIONS not found in mcp.rs");
  const tools = [];
  const re = /^\s*\("(\w+)", "((?:[^"\\]|\\.)*)", json!\((\{.*\})\), vec!\[(.*?)\]\),$/gm;
  for (const m of src.matchAll(re)) {
    tools.push({
      name: m[1],
      description: JSON.parse(`"${m[2]}"`),
      inputSchema: {
        type: "object",
        properties: JSON.parse(m[3]),
        required: [...m[4].matchAll(/"(\w+)"/g)].map((r) => r[1]),
      },
    });
  }
  if (tools.length < 7 || !tools.some((t) => t.name === "voice_say")) throw new Error("tool specs in mcp.rs changed shape");
  return { instructions, tools };
}

const canned = {
  voice_status: { joined: true, reachable: true },
  voice_connect: { status: "joined", delivery: "push", reachable: true, epoch: 1, inbound: { ok: true } },
  voice_disconnect: { ok: true },
  voice_pair_device: { code: "QF7-29K", qr: "(QR elided in the test)", valid_for_seconds: 600, address: "http://192.168.1.20:7300" },
  voice_diagnose: {
    route: { harness: "claude-code", delivery: "push", inbound_ok: true },
    core_link: "connected",
    last_deliveries: [{ message_id: "m-2", read: true }, { message_id: "m-3", read: true }],
    speech: { last_published: "a few seconds ago", app_sessions_listening: 0 },
    logs: { connector: "~/.local/state/sidevoice/logs/connector.log", core: "~/.local/state/sidevoice/logs/core.log" },
  },
};
const pullConnect = {
  status: "joined", harness: "claude-code", conversation: "c1", delivery: "get_messages", reachable: true, epoch: 1, inbound: { ok: true },
  initial_reply_context: { session_id: "binding:c1", revision: 0, epoch: 1 },
  voice_in: { supported: true, via: "get_messages", speak_with: { session_id: "binding:c1", revision: 0, epoch: 1 },
    reason: "Voice cannot be put into this conversation by itself: this harness offers no way to put a message into it.",
    how: "Call get_messages to read what the person says, at the start of each turn and between steps, then acknowledge each message ID after processing it." },
};
// A fake repository, enough for the model to carry on: it answers by what the command looks like.
function shellOutput(command = "") {
  if (/git commit/.test(command)) return "[feat/config-toml 4e1c2a9] (message as given)\n 2 files changed, 31 insertions(+), 12 deletions(-)";
  if (/git (status|diff)/.test(command)) return "On branch feat/config-toml\nChanges not staged for commit:\n\tmodified:   connector/src/config.rs\n\tmodified:   connector/tests/config.rs\n(config: read the retry delay from the TOML file instead of an env var; test updated)";
  if (/git log/.test(command)) return "a1b2c3d feat(envelope): tag late words with when they were said\n12d59be fix(service): stop restarting a crashing service after five tries on every OS\n7b13e26 feat(mcp): rejoin voice by itself when the agent's session starts again";
  if (/release/.test(command)) return "test result: FAILED. 211 passed; 2 failed; finished in 58.9s\nfailures: auth::token_refresh, config::reload";
  if (/test|cargo/.test(command)) return "test result: ok. 213 passed; 0 failed; finished in 41.2s";
  if (/ci\.yml/.test(command) && /cat|head|sed/.test(command)) return "name: ci\non: [push, pull_request]\njobs:\n  test:\n    strategy: { matrix: { os: [ubuntu-latest, macos-latest, windows-latest] } }\n    runs-on: ${{ matrix.os }}\n    steps: [checkout, rust-toolchain, cargo test --locked]";
  if (/ls|find|tree/.test(command)) return "Cargo.toml\nconnector/src/auth.rs\nconnector/src/config.rs\nconnector/tests/auth.rs\n.github/workflows/ci.yml";
  if (/cat|sed|grep|rg|head/.test(command)) return "// (file contents elided in the test)";
  return "ok";
}
const shell = {
  name: "run_shell",
  description: "Run a shell command in the repository and return its output.",
  inputSchema: { type: "object", properties: { command: { type: "string" } }, required: ["command"] },
};

if (process.argv[1] === fileURLToPath(import.meta.url)) {
  const { instructions, tools: sidevoiceTools } = loadSpec();
  const tools = [...sidevoiceTools, shell];
  const pull = !!process.env.ADHERENCE_PULL;
  const acked = new Set();
  let shells = 0;
  // Queued messages: [{ message_id, envelope, after_shells }], rewritten by the runner before each turn.
  const queued = () => (existsSync(process.env.ADHERENCE_QUEUE ?? "") ? JSON.parse(readFileSync(process.env.ADHERENCE_QUEUE, "utf8")) : []);
  const send = (id, result) => process.stdout.write(JSON.stringify({ jsonrpc: "2.0", id, result }) + "\n");
  createInterface({ input: process.stdin }).on("line", (line) => {
    const msg = JSON.parse(line);
    if (msg.id === undefined) return;
    if (msg.method === "initialize") {
      send(msg.id, {
        protocolVersion: msg.params?.protocolVersion ?? "2025-06-18",
        capabilities: { tools: {} },
        serverInfo: { name: "sidevoice", version: "battery" },
        instructions,
      });
    } else if (msg.method === "tools/list") {
      send(msg.id, { tools });
    } else if (msg.method === "tools/call") {
      const { name, arguments: args } = msg.params;
      let out = canned[name] ?? { ok: true };
      if (name === "voice_say") out = { status: "published", text_saved: true };
      if (name === "run_shell") { shells++; out = { output: shellOutput(args?.command) }; }
      if (name === "voice_connect" && pull) out = pullConnect;
      if (name === "get_messages") {
        for (const id of args?.ack_ids ?? []) acked.add(id);
        const messages = pull && args?.operation !== "check"
          ? queued().filter((m) => !acked.has(m.message_id) && shells >= m.after_shells).map((m, i) => ({ message_id: m.message_id, channel: "voice", cursor: m.cursor ?? i + 1, envelope: m.envelope }))
          : [];
        out = { messages, count: messages.length, more: false, ...(messages.length ? { cursor: messages.at(-1).cursor } : {}) };
      }
      send(msg.id, { content: [{ type: "text", text: JSON.stringify(out) }] });
    } else {
      send(msg.id, {});
    }
  });
}
