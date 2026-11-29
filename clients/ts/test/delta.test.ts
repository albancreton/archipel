// Coming back with a part of a session: wherever the client left, it ends where the log ends
// and holds what a client that never left holds.
// The daemon here is a stand-in that says what the real one says after a position; the real
// one is tested in Rust (`crates/archipel-server/tests/delta.rs`), on the same log:
// a chunk (1), an approval request (2), another chunk (3), the answer (4).

import assert from "node:assert/strict";
import test from "node:test";
import { ArchipelClient, type Json, type JsonObject, type Transport } from "../src/index.ts";

const HEAD = 4;
const at = (seq: number): JsonObject => ({ _meta: { archipel: { seq } } });
const chunk = (seq: number, text: string): JsonObject => ({
  method: "session/update",
  params: { sessionId: "s1", update: { sessionUpdate: "agent_message_chunk", messageId: "m1", content: { type: "text", text } }, ...at(seq) },
});
const question: JsonObject = {
  sessionId: "s1",
  toolCall: { toolCallId: "t1", title: "rm -rf build", kind: "execute", status: "pending" },
  options: [{ optionId: "allow", name: "Allow", kind: "allow_once" }],
};
const answer: JsonObject = {
  sessionId: "s1", requestId: "s1#2", method: "session/request_permission",
  outcome: { outcome: { outcome: "selected", optionId: "allow" } }, resolvedBy: "first app",
};
const resolved = (seq: number, withQuestion: boolean): JsonObject => ({
  method: "_archipel/request/resolved",
  params: { ...answer, ...(withQuestion ? { params: question } : {}), ...at(seq) },
});

/** What an attached app is sent as the log grows. */
const live: JsonObject[] = [
  chunk(1, "Hel"),
  { id: "s1#2", method: "session/request_permission", params: { ...question, ...at(2) } },
  chunk(3, "lo"),
  resolved(4, false),
];

/** What the daemon sends an app that has the entries up to `after`: the request carries its
 *  answer, so it is not one to answer, and the answer still comes at its own number. */
function rest(after: number): JsonObject[] {
  return [chunk(1, "Hel"), resolved(2, true), chunk(3, "lo"), resolved(4, false)].slice(after);
}

/** A daemon whose log has `had` entries when the app first attaches, and all four afterwards. */
function daemonAt(had: number) {
  let current: Transport | null = null;
  const attaches: JsonObject[] = [];
  const open = async (): Promise<Transport> => {
    const transport: Transport = {
      onMessage: null,
      onClose: null,
      close: () => {},
      send(message) {
        const { id, method, params } = message as { id?: number; method: string; params: JsonObject };
        if (id === undefined) return;
        const say = (frame: JsonObject) => queueMicrotask(() => transport.onMessage?.({ jsonrpc: "2.0", ...frame }));
        if (method !== "_archipel/session/attach") return say({ id, result: {} });
        attaches.push(params);
        const after = params["afterSeq"];
        if (typeof after === "number") {
          say({ id, result: { catchUp: "delta", headSeq: HEAD } });
          for (const frame of rest(after)) say(frame);
        } else {
          say({ id, result: { catchUp: "replay", headSeq: had } });
          for (const frame of live.slice(0, had)) say(frame);
          const update: Json = { sessionUpdate: "replay_complete" };
          say({ method: "session/update", params: { sessionId: "s1", update, ...at(had) } });
        }
      },
    };
    current = transport;
    return transport;
  };
  return { open, attaches, drop: () => current?.onClose?.() };
}

test("a client that comes back ends where the log ends, wherever it left", { timeout: 10_000 }, async () => {
  const whole = daemonAt(HEAD);
  const never = await ArchipelClient.connect({ open: whole.open, name: "test", retryMs: 0 });
  const reference = (await never.session("s1")).toJSON();
  never.close();

  for (let had = 1; had <= HEAD; had += 1) {
    const daemon = daemonAt(had);
    const app = await ArchipelClient.connect({ open: daemon.open, name: "test", retryMs: 1 });
    const session = await app.session("s1");
    assert.equal(session.seq, had);
    assert.equal(session.pendingRequests().length, had === 2 || had === 3 ? 1 : 0, `with ${had} entries`);

    // The client is back once every session has caught up: it waits for the head it was told.
    const back = new Promise<void>((resolve) => {
      const off = app.onConnectionChange((connected) => {
        if (connected) { off(); resolve(); }
      });
    });
    daemon.drop();
    await back;
    assert.deepEqual(daemon.attaches[1], { sessionId: "s1", afterSeq: had });
    assert.equal(session.seq, HEAD, `from ${had}`);
    assert.equal(session.pendingRequests().length, 0, `from ${had}`);
    assert.deepEqual(session.toJSON(), reference, `from ${had}`);
    app.close();
  }
});
