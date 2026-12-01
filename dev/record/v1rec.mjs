// Records ACP v1 sessions of an adapter into dev/testdata/adapters/<agent>-v1, as the adapter said
// them. The tests of the v1 translation play them back (crates/archipel-agents/tests/v1.rs).
//
//   node v1rec.mjs <scenario|all>                 Antigravity: `agy acp`, signed in already
//   AGENT=opencode node v1rec.mjs <scenario|all>  OpenCode: `opencode acp`, signed in to OpenCode Go already
//   AGENT=name COMMAND="program arg" MODEL=id HARNESS="name 1.2" WORK=/a/folder node v1rec.mjs simple
//
// One live turn or two per scenario, on MODEL. Scrub before committing (see the README).
import { spawn } from "node:child_process";
import fs from "node:fs";
import path from "node:path";
const here = import.meta.dirname;
// WORK names another folder to work in, such as one outside any repository.
const cwd = process.env.WORK ?? path.join(here, "work");
const agent = process.env.AGENT ?? "antigravity";
// What differs between the adapters: how each is started, its model, which of its settings stand
// for the modes the scenarios name, and the setting for how hard it thinks.
const AGENTS = {
  antigravity: { command: "agy acp", model: "gemini-3.8-flash", modes: { default: "default", auto: "auto", plan: "plan" }, effort: "thought_level" },
  opencode: { command: `${process.env.HOME}/.opencode/bin/opencode acp`, model: "opencode-go/deepseek-v4.1-flash", modes: { default: "build", auto: "build", plan: "plan" }, effort: "effort",
    // What the daemon offers it with the opencode.* addons: a subagent's own updates.
    meta: { "opencode/child-session-updates": true },
    // Build runs everything unless its permissions say ask: `default` is Build with a config that asks.
    env: { default: { OPENCODE_CONFIG_CONTENT: JSON.stringify({ permission: { bash: "ask", edit: "ask", webfetch: "ask" } }) } } },
};
const preset = AGENTS[agent] ?? { command: agent, modes: {}, effort: "thought_level" };
const [program, ...args] = (process.env.COMMAND ?? preset.command).split(" ");
const model = process.env.MODEL ?? preset.model;
const outDir = path.join(here, `../testdata/adapters/${agent}-v1`);
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const clip = (v, n = 100) => { const s = typeof v === "string" ? v : JSON.stringify(v) ?? ""; return (s.length > n ? s.slice(0, n) + "…" : s).replace(/\n/g, "⏎"); };
const redact = (s) => s.replace(/[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[a-z]{2,}/g, "user@example.com");
const NODE_SLEEP = (label, ms) => `node -e "setTimeout(() => console.log('${label}'), ${ms})"`;
// The same tasks as v2rec.mjs where the harness can do them. `mode` is one of the adapter's.
const SCENARIOS = {
  simple: { prompts: ["Respond with the following text: fixture simple ok"] },
  thinking: { effort: "high", prompts: ["Think carefully step by step about whether 391 is prime, then answer in one short sentence."] },
  approval_command: { mode: "default", prompts: ["Run this exact shell command: printf 'approval fixture' > probe-write.txt  Then reply with exactly: done."] },
  approval_denied: { mode: "default", deny: true, prompts: ["Run this exact shell command: printf 'denied fixture' > probe-denied.txt  Then reply with exactly one word saying whether it ran: yes or no."] },
  files: { mode: "default", prompts: ["Read package.json, then search this directory for the word strict, then edit package.json to change the version to 1.0.1. Then reply with exactly: done."] },
  // Antigravity ends the turn with its question, so the answer is a second prompt. OpenCode asks
  // with a form, which is answered.
  question: { mode: "default", prompts: ["Ask me one multiple-choice question with your question tool: which colour I prefer, with options Red and Blue. Then reply with exactly the option I chose.", "Red"], opencode: { prompts: ["Ask me one multiple-choice question with your question tool: which colour I prefer, with options Red and Blue. Then reply with exactly the option I chose."] } },
  // OpenCode's subagents work on after the turn that started them, and the agent answers once
  // they are done, without a prompt.
  subagent: { mode: "auto", lingerMs: 25000, prompts: ["Spawn one subagent whose only task is to read package.json and reply with its name field. Wait for its result, then reply with exactly what it said."] },
  plan: { mode: "plan", prompts: ["Plan how to add a NOTES.md with a one-line description to this directory. Keep the plan to three bullet points and present it for approval. Keep a list of your steps with your steps tool (update_steps) while you work."], opencode: { prompts: ["Plan how to add a NOTES.md with a one-line description to this directory. Keep the plan to three bullet points and present it for approval. Keep a list of your steps with your todo tool (todowrite) while you work."] } },
  web_search: { mode: "auto", prompts: ["Search the web for the current stable Node.js LTS version, then answer in one short sentence."] },
  interrupt: { mode: "auto", cancelAfterToolMs: 2500, prompts: [`Run this exact local command and wait for it: ${NODE_SLEEP("late", 30000)}  Do not answer until it completes.`] },
  command_output: { mode: "auto", prompts: ["Run this exact shell command in the foreground: for i in 1 2 3 4; do echo stream line $i; sleep 1; done  Then reply with exactly: done."] },
  multi_turn: { prompts: ["Remember the codeword PAPAYA. Reply with exactly: first turn complete", "Respond with exactly: second turn complete"] },
  // A second process loads the session that `multi_turn` made.
  reload: { load: "multi_turn", prompts: ["What was the codeword? One word."] },
  failing_command: { mode: "auto", prompts: ["Run this exact shell command: ls /definitely-not-a-real-path-xyz  Then reply with one short sentence saying what happened."] },
};
async function record(name) {
  const SC = { ...SCENARIOS[name], ...SCENARIOS[name][agent] }; const T0 = Date.now(); const ts = () => `+${String(Date.now() - T0).padStart(6)}ms`;
  fs.mkdirSync(cwd, { recursive: true }); fs.mkdirSync(outDir, { recursive: true });
  fs.writeFileSync(path.join(cwd, "package.json"), '{"name":"acp-probe","version":"1.0.0"}\n');
  fs.writeFileSync(path.join(cwd, "tsconfig.json"), '{"compilerOptions":{"strict":true}}\n');
  const child = spawn(program, args, { cwd, env: { ...process.env, ...(preset.env?.[SC.mode] ?? {}) }, stdio: ["pipe", "pipe", "ignore"] });
  const lines = []; let nextId = 1; const pending = new Map(); const kinds = {}; let sawTool = null; const reqs = {};
  const rec = (dir, m) => lines.push(redact(JSON.stringify({ dir, t: Date.now() - T0, m })));
  const send = (m) => { rec("out", m); child.stdin.write(JSON.stringify(m) + "\n"); };
  const request = (method, params) => new Promise((resolve, reject) => { const id = nextId++; pending.set(id, { resolve, reject, method }); send({ jsonrpc: "2.0", id, method, params }); });
  const handle = (m) => {
    rec("in", m);
    if (m.id !== undefined && m.method === undefined) { const p = pending.get(m.id); pending.delete(m.id); if (p) m.error ? p.reject(new Error(`${p.method}: ${JSON.stringify(m.error)}`)) : p.resolve(m.result); return; }
    if (m.method === "session/update") { const u = m.params.update; kinds[u.sessionUpdate] = (kinds[u.sessionUpdate] ?? 0) + 1; if (/^tool_call/.test(u.sessionUpdate) && sawTool) { const f = sawTool; sawTool = null; f(); } return; }
    reqs[m.method] = (reqs[m.method] ?? 0) + 1;
    if (m.id === undefined) return;
    if (m.method === "elicitation/create") { const props = m.params.requestedSchema?.properties ?? {}; const content = {}; for (const [k, s] of Object.entries(props)) { const opt = s.enum?.[0] ?? s.oneOf?.[0]?.const ?? s.items?.enum?.[0] ?? s.items?.anyOf?.[0]?.const; if (opt !== undefined) content[k] = s.type === "array" ? [opt] : opt; } console.log(`  ${ts()} elicitation "${clip(m.params.message, 50)}" -> ${clip(content)}`); return setTimeout(() => send({ jsonrpc: "2.0", id: m.id, result: { action: "accept", content } }), 800); }
    if (m.method === "session/request_permission") { const o = m.params.options; const pick = o.find((x) => x.kind === (SC.deny ? "reject_once" : "allow_once")) ?? o[SC.deny ? o.length - 1 : 0]; console.log(`  ${ts()} permission "${clip(m.params.toolCall?.title, 50)}" [${o.map((x) => `${x.optionId}:${x.kind}`).join(" ")}] -> ${pick.optionId}`); return setTimeout(() => send({ jsonrpc: "2.0", id: m.id, result: { outcome: { outcome: "selected", optionId: pick.optionId } } }), 800); }
    console.log(`  ${ts()} unhandled request ${m.method} ${clip(m.params, 300)}`); send({ jsonrpc: "2.0", id: m.id, error: { code: -32601, message: "not supported by recorder" } });
  };
  let buf = ""; child.stdout.on("data", (d) => { buf += d; let i; while ((i = buf.indexOf("\n")) >= 0) { const l = buf.slice(0, i); buf = buf.slice(i + 1); if (l.trim()) handle(JSON.parse(l)); } });
  try {
    const init = await request("initialize", { protocolVersion: 1, clientInfo: { name: "archipel-recorder", version: "0.0.1" }, clientCapabilities: { fs: { readTextFile: false, writeTextFile: false }, terminal: false, elicitation: { form: {} }, ...(preset.meta ? { _meta: preset.meta } : {}) } });
    let sessionId;
    if (SC.load) {
      sessionId = JSON.parse(fs.readFileSync(path.join(outDir, `${SC.load}.ndjson`), "utf8").split("\n").find((l) => l.includes('"sessionId"') && l.includes('"result"'))).m.result.sessionId;
      await request("session/load", { sessionId, cwd, mcpServers: [] });
      await sleep(1500); // the replay may trail the answer
    } else {
      sessionId = (await request("session/new", { cwd, mcpServers: [] })).sessionId;
      await request("session/set_config_option", { sessionId, configId: "model", value: model });
      for (const [configId, value] of Object.entries({ ...(SC.effort ? { [preset.effort]: SC.effort } : {}), ...(SC.mode ? { mode: preset.modes[SC.mode] ?? SC.mode } : {}) })) await request("session/set_config_option", { sessionId, configId, value });
    }
    const stops = [];
    for (const text of SC.prompts) {
      if (SC.cancelAfterToolMs) sawTool = () => setTimeout(() => { console.log(`  ${ts()} session/cancel`); send({ jsonrpc: "2.0", method: "session/cancel", params: { sessionId } }); }, SC.cancelAfterToolMs);
      const done = await request("session/prompt", { sessionId, prompt: [{ type: "text", text }] });
      stops.push(done.stopReason);
      await sleep(1500); // what trails the end of a turn, such as usage
    }
    if (SC.lingerMs) await sleep(SC.lingerMs);
    const header = { transcript: 1, scenario: name, agent, harness: process.env.HARNESS ?? `${agent} ${init.agentInfo?.version}`, adapter: `${init.agentInfo?.name}@${init.agentInfo?.version}`, protocol: init.protocolVersion, model, prompts: SC.prompts, recordedAt: new Date().toISOString().slice(0, 10) };
    fs.writeFileSync(path.join(outDir, `${name}.ndjson`), [JSON.stringify(header), ...lines].join("\n") + "\n");
    console.log(`ok  ${name.padEnd(18)} ${String(lines.length).padStart(4)} frames  ${stops.join(",")}  ${clip(Object.entries(kinds).map(([k, v]) => `${k}:${v}`).join(" "), 330)} ${clip(Object.entries(reqs).map(([k, v]) => `REQ ${k}:${v}`).join(" "), 80)}`);
  } catch (e) { console.log(`FAILED ${name}: ${clip(e.message, 400)}`); }
  child.kill(); await sleep(300);
}
const which = process.argv[2] ?? "all";
for (const name of which === "all" ? Object.keys(SCENARIOS) : which.split(",")) await record(name);
process.exit(0);
