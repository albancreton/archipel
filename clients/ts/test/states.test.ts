// The reducer must give exactly the state the Rust core gives, for every recorded session.

import assert from "node:assert/strict";
import { readdirSync, readFileSync } from "node:fs";
import path from "node:path";
import test from "node:test";
import { Conversation, Mirror, SessionState, type Direction, type Json, type RuleSet } from "../src/index.ts";

const testdata = path.join(import.meta.dirname, "../../../dev/testdata");

function frames(file: string): { dir: Direction; m: Json }[] {
  return readFileSync(file, "utf8")
    .split("\n")
    .filter((line) => line.trim())
    .map((line) => JSON.parse(line))
    .filter((frame) => frame.m !== undefined);
}

const plain = (value: unknown): unknown => JSON.parse(JSON.stringify(value));

for (const set of readdirSync(path.join(testdata, "transcripts"))) {
  for (const file of readdirSync(path.join(testdata, "transcripts", set))) {
    const name = `${set}/${path.basename(file, ".ndjson")}`;
    test(`recorded session ${name} gives the reference state`, () => {
      const conversation = new Conversation();
      for (const frame of frames(path.join(testdata, "transcripts", set, file))) {
        conversation.applyMessage(frame.dir, frame.m);
      }
      const expected = JSON.parse(readFileSync(path.join(testdata, "states", `${name}.json`), "utf8"));
      assert.deepStrictEqual(plain(conversation), expected);
    });
  }
}

// What an app sees through the daemon: live, and as a replay. Both must end in the same state.
for (const set of readdirSync(path.join(testdata, "daemon"))) {
  const names = new Set(readdirSync(path.join(testdata, "daemon", set)).map((file) => file.split(".")[0]!));
  for (const name of names) {
    const base = path.join(testdata, "daemon", set, name);
    const expected = JSON.parse(readFileSync(`${base}.state.json`, "utf8"));
    for (const kind of ["live", "replay"]) {
      test(`through the daemon, ${set}/${name} ${kind} gives the reference state`, () => {
        const mirror = new Mirror();
        for (const frame of frames(`${base}.${kind}.ndjson`)) {
          if (frame.dir === "out") {
            mirror.sent(frame.m);
          } else {
            // An attach that announces a replay starts from nothing.
            if ((frame.m as { result?: { catchUp?: string } }).result?.catchUp === "replay") mirror.reset();
            mirror.received(frame.m);
          }
        }
        assert.deepStrictEqual(plain(mirror.conversation), expected);
        assert.ok(mirror.seq > 0);
      });
    }
  }
}

// What no recording can hold: messages that cannot be applied, and how long applying takes.

const chunk = (content: Json): Json => ({ sessionUpdate: "agent_message_chunk", messageId: "m1", content });

test("a chunk whose content is null is refused and leaves no null block", () => {
  const state = new SessionState();
  state.applyUpdate(chunk({ type: "text", text: "a" }));
  const before = plain(state);
  assert.throws(() => state.applyUpdate(chunk(null)), /no value at `content`/);
  assert.deepStrictEqual(plain(state), before);
});

test("an update that cannot be applied whole changes nothing", () => {
  const rules: RuleSet = {
    source: "test",
    updates: {
      both: {
        session: [
          { action: "replace", target: "first", value: "first" },
          { action: "upsert", target: "second", id: "secondId" },
        ],
      },
    },
    requests: {},
    responses: {},
    notifications: {},
  };
  const state = new SessionState();
  assert.throws(() => state.applyUpdate({ sessionUpdate: "both", first: 1 }, rules), /no id at `secondId`/);
  assert.deepStrictEqual(plain(state), plain(new SessionState()));
  state.applyUpdate({ sessionUpdate: "both", first: 1, secondId: "x" }, rules);
  assert.equal(state.values.get("first"), 1);
  assert.equal(state.timeline.length, 1);
});

test("a request about a command reaches the mirror, live and in a replay", () => {
  const params = (seq: number): Json => ({
    sessionId: "s",
    title: "make",
    subject: { type: "command", command: "make", cwd: "/work" },
    options: [{ optionId: "y", kind: "allow_once", name: "Yes" }],
    _meta: { archipel: { seq } },
  });
  const live = new Mirror();
  live.received({ jsonrpc: "2.0", id: "r1", method: "session/request_permission", params: params(1) });
  assert.equal(live.conversation.session("s").pendingRequests().length, 1);

  const replayed = new Mirror();
  replayed.received({
    jsonrpc: "2.0",
    method: "_archipel/request/resolved",
    params: {
      sessionId: "s",
      requestId: "r1",
      method: "session/request_permission",
      params: params(1),
      outcome: { outcome: { outcome: "cancelled" } },
      _meta: { archipel: { seq: 2 } },
    },
  });
  const session = replayed.conversation.session("s");
  assert.equal(session.requests.size, 1);
  assert.equal(session.pendingRequests().length, 0);
  assert.equal(replayed.seq, 2);
});

test("long terminal output costs what it weighs", () => {
  // 8 MiB in 4 KiB chunks. Decoding and encoding the whole output again for every chunk
  // takes minutes; adding each chunk at the end takes a moment.
  const data = Buffer.alloc(4096, "x").toString("base64");
  const state = new SessionState();
  const started = performance.now();
  for (let at = 0; at < 2048; at++) {
    state.applyUpdate({ sessionUpdate: "terminal_output_chunk", terminalId: "t", data });
  }
  const terminal = state.collections.get("terminal")!.get("t") as { output: { data: string } };
  assert.equal(Buffer.from(terminal.output.data, "base64").length, 2048 * 4096);
  assert.ok(performance.now() - started < 20_000);
});

// Stamps: when each item was said and with which model. The recordings above hold one model
// and remove nothing.

test("an item is stamped with its times and the model of its first message, and loses the stamp with itself", () => {
  const logged = (seq: number, at: number, update: Json, until?: number): Json => ({
    jsonrpc: "2.0",
    method: "session/update",
    params: { sessionId: "s", update, _meta: { archipel: { seq, at, ...(until === undefined ? {} : { until }) } } },
  });
  const settings = (model: string): Json => ({
    sessionUpdate: "config_option_update",
    configOptions: [
      { configId: "mode", category: "mode", currentValue: "default" },
      { configId: "model", category: "model", currentValue: model },
    ],
  });
  const said = (id: string, text: string): Json => ({ sessionUpdate: "agent_message_chunk", messageId: id, content: { type: "text", text } });
  const note = (action: string): Json => ({
    sessionUpdate: "x.demo.note",
    noteId: "n1",
    text: "hi",
    _meta: { archipel: { state: { action, id: "noteId" } } },
  });

  const live = new Mirror();
  for (const message of [
    logged(1, 100, settings("haiku")),
    logged(2, 200, said("m1", "Hel")),
    logged(3, 300, said("m1", "lo")),
    // The model changes while the first message is still shown.
    logged(4, 400, settings("opus")),
    logged(5, 500, said("m2", "Bye")),
  ]) {
    live.received(message);
  }
  const state = live.conversation.session("s");
  assert.deepStrictEqual(state.stampOf({ target: "agentMessage", id: "m1" }), { at: 200, until: 300, model: "haiku" });
  assert.deepStrictEqual(state.stampOf({ target: "agentMessage", id: "m2" }), { at: 500, until: 500, model: "opus" });
  // Settings are a value, not an item: nothing is stamped for them.
  assert.equal(state.stamps.size, 1);

  // A replay: the chunks of a message in one update, which says both ends.
  const replayed = new Mirror();
  for (const message of [
    logged(1, 100, settings("haiku")),
    logged(3, 200, said("m1", "Hello"), 300),
    logged(4, 400, settings("opus")),
    logged(5, 500, said("m2", "Bye")),
  ]) {
    replayed.received(message);
  }
  assert.deepStrictEqual(plain(replayed.conversation), plain(live.conversation));
  // The stamps survive being written and read back.
  assert.deepStrictEqual(plain(Conversation.fromJSON(live.conversation.toJSON())), plain(live.conversation));

  // A message without a time stamps nothing, and a removed item loses its stamp.
  const mirror = new Mirror();
  mirror.received({ jsonrpc: "2.0", method: "session/update", params: { sessionId: "s", update: said("m1", "a"), _meta: { archipel: { seq: 1 } } } });
  assert.equal(mirror.conversation.session("s").stamps.size, 0);
  mirror.received(logged(2, 200, note("upsert")));
  assert.equal(mirror.conversation.session("s").stampOf({ target: "x.demo.note", id: "n1" })?.at, 200);
  mirror.received(logged(3, 300, note("remove")));
  assert.equal(mirror.conversation.session("s").stamps.size, 0);
});
