// Client state, built by applying ACP v2 messages according to the schema's state rules.
//
// This is a port of `crates/archipel-core/src/state.rs`. Both must give the same state for the
// same messages; `dev/testdata/states` holds what that state is for every recorded session.

import { base64Decode, base64Encode, get, idString, isObject, set, type Json, type JsonObject } from "./json.ts";
import { RULES, type RuleSet, type Rules, type StateRule } from "./rules.ts";

/** Fields whose streamed text is base64, as `target.field`. Joining them needs a decode first. */
const BASE64_FIELDS = new Set(["terminal.output.data"]);
/** Target name used for approvals and questions in the timeline. */
export const REQUEST_TARGET = "request";
/**
 * The start of every kind that an extension or an addon may add. Only such a kind can carry
 * its own state rule: otherwise an update could name an ACP target, such as `toolCall` or
 * `request`, and change entries that are not its own.
 */
const OWN_KIND_PREFIX = "x.";

/** What one rule asks for in one message: the entry and the data, read from the message. */
interface Step {
  rule: StateRule;
  id: string | undefined;
  value: Json;
}

/** Points at one entry of a collection. */
export interface ItemRef {
  target: string;
  id: string;
}

/** A request from the agent that waits for the user: an approval or a question. */
export interface Request {
  method: string;
  params: Json;
  /** The answer, once given. */
  outcome: Json | null;
}

/** When an item was said and with which model, as the daemon's log has it. */
export interface Stamp {
  /** When the daemon logged the item's first message, in milliseconds since the Unix epoch. */
  at: number;
  /** When it logged the last message that changed the item. For a request, when it was answered. */
  until: number;
  /**
   * The session's model setting when the item first appeared: the current value of the config
   * option whose category is `model`. Absent when the session had none then.
   */
  model?: string;
}

/** When the daemon logged a message, and the last of those it stands for. */
export interface Times {
  at: number;
  until: number;
}

/** An entry a message changed, or removed. */
interface Touched {
  ref: ItemRef;
  removed?: boolean;
}

/** Everything a client holds for one session. */
export class SessionState {
  /** Entries by target, then by id. */
  collections = new Map<string, Map<string, Json>>();
  /** Single values by target: `state`, `usage`, `configOptions`, ... */
  values = new Map<string, Json>();
  /** Entries in the order they first appeared. */
  timeline: ItemRef[] = [];
  /** Approvals and questions, by request id. */
  requests = new Map<string, Request>();
  /** Messages without state, in order: notices and the like. */
  events: Json[] = [];
  /** Messages whose kind the rules do not know and that carry no rule of their own. */
  unknown: Json[] = [];
  /**
   * When each entry and each request was said, by target, then by id. Only what came through
   * a daemon that says the time has one.
   */
  stamps = new Map<string, Map<string, Stamp>>();

  /**
   * Applies the body of one `session/update` notification. When it throws, the state is as
   * it was: an update is applied whole or not at all. `times` is when the daemon logged it.
   */
  applyUpdate(update: Json, rules: RuleSet = RULES, times?: Times): void {
    const kind = isObject(update) ? update["sessionUpdate"] : undefined;
    if (typeof kind !== "string") throw new Error("update has no `sessionUpdate` field");
    const known = rules.updates[kind];
    if (!known) {
      // Not an ACP kind. An extension's update can carry its own rule.
      const own = ownRule(kind, update);
      if (own) this.applyRules(kind, { session: [own] }, update, times);
      else this.unknown.push(update);
      return;
    }
    if (!known.session?.length) {
      this.events.push(update);
      return;
    }
    this.applyRules(kind, known, update, times);
  }

  /**
   * Records a request from the agent and applies its state rules. It never throws.
   *
   * The rules of a request say what it is about: a permission request records the tool call
   * it asks for. A request about something else (a command, nothing, a kind this code does
   * not know) has no id where the rule looks. The rule then does not apply, and the request
   * is recorded all the same: the user must still see it and answer it.
   */
  applyRequest(requestId: string, method: string, params: Json, rules: RuleSet = RULES, times?: Times): void {
    const steps: Step[] = [];
    for (const rule of rules.requests[method]?.session ?? []) {
      try {
        const step = plan(method, rule, params);
        if (step) steps.push(step);
      } catch {
        // The rule does not apply to this request.
      }
    }
    const touched = steps.map((step) => this.commit(step));
    const isNew = !this.requests.has(requestId);
    this.requests.set(requestId, { method, params, outcome: null });
    if (isNew) this.timeline.push({ target: REQUEST_TARGET, id: requestId });
    touched.push({ ref: { target: REQUEST_TARGET, id: requestId } });
    this.stamp(touched, times);
  }

  /** Records the answer to a request. Returns false when the request is not known. */
  resolveRequest(requestId: string, outcome: Json, times?: Times): boolean {
    const request = this.requests.get(requestId);
    if (!request) return false;
    request.outcome = outcome;
    this.stamp([{ ref: { target: REQUEST_TARGET, id: requestId } }], times);
    return true;
  }

  /** When the entry or the request a timeline reference points at was said, if known. */
  stampOf(ref: ItemRef): Stamp | undefined {
    return this.stamps.get(ref.target)?.get(ref.id);
  }

  /** The session's model setting: the current value of the config option whose category is `model`. */
  model(): string | undefined {
    const options = this.values.get("configOptions");
    if (!Array.isArray(options)) return undefined;
    const option = options.find((option) => isObject(option) && option["category"] === "model");
    const value = isObject(option) ? option["currentValue"] : undefined;
    return typeof value === "string" ? value : undefined;
  }

  /**
   * Notes when the daemon logged the message that touched these entries. One that has no
   * stamp gets one, with the session's model as it is now; one that has keeps its start and
   * its model, and ends at the later of the two ends. A removed entry loses its stamp.
   */
  private stamp(touched: (Touched | undefined)[], times: Times | undefined): void {
    if (!times) return;
    for (const change of touched) {
      if (!change) continue;
      const { target, id } = change.ref;
      let stamps = this.stamps.get(target);
      if (change.removed) {
        stamps?.delete(id);
        if (stamps?.size === 0) this.stamps.delete(target);
        continue;
      }
      if (!stamps) {
        stamps = new Map();
        this.stamps.set(target, stamps);
      }
      const stamp = stamps.get(id);
      if (stamp) {
        stamp.until = Math.max(stamp.until, times.until);
      } else {
        const model = this.model();
        stamps.set(id, { at: times.at, until: times.until, ...(model === undefined ? {} : { model }) });
      }
    }
  }

  /** Applies the state rules of a response, such as the config options in `session/new`. */
  applyResponse(method: string, result: Json, rules: RuleSet = RULES): void {
    const known = rules.responses[method];
    if (known) this.applyRules(method, known, result);
  }

  /** The entry a timeline reference points at. */
  item(ref: ItemRef): Json | undefined {
    return this.collections.get(ref.target)?.get(ref.id);
  }

  /** The requests that have no answer yet, oldest first. */
  pendingRequests(): [string, Request][] {
    return [...this.requests].filter(([, request]) => request.outcome === null);
  }

  /** Applies every rule of a message, or none of them when one cannot be applied. */
  private applyRules(kind: string, rules: Rules, body: Json, times?: Times): void {
    const steps: Step[] = [];
    for (const rule of rules.session ?? []) {
      const step = plan(kind, rule, body);
      if (step) steps.push(step);
    }
    this.stamp(
      steps.map((step) => this.commit(step)),
      times,
    );
  }

  /** Makes the change a rule was found to ask for, and says which entry it touched. This cannot fail. */
  private commit({ rule, id, value }: Step): Touched | undefined {
    if (rule.action === "remove") {
      if (id !== undefined) {
        this.collections.get(rule.target)?.delete(id);
        this.timeline = this.timeline.filter((ref) => !(ref.target === rule.target && ref.id === id));
        return { ref: { target: rule.target, id }, removed: true };
      }
      this.values.delete(rule.target);
      return undefined;
    }
    if (id !== undefined) {
      let entries = this.collections.get(rule.target);
      if (!entries) {
        entries = new Map();
        this.collections.set(rule.target, entries);
      }
      if (!entries.has(id)) {
        const idKey = rule.id!.split(".").pop()!;
        entries.set(id, { [idKey]: id });
        this.timeline.push({ target: rule.target, id });
      }
      entries.set(id, changeEntry(entries.get(id)!, rule, value));
      return { ref: { target: rule.target, id } };
    }
    this.values.set(rule.target, changeEntry(this.values.get(rule.target) ?? null, rule, value));
    return undefined;
  }

  /** Rebuilds a state from its JSON form, for example to draw a stored session. */
  static fromJSON(json: Json): SessionState {
    const state = new SessionState();
    if (!isObject(json)) return state;
    for (const [target, entries] of Object.entries(isObject(json["collections"]) ? json["collections"] : {})) {
      state.collections.set(target, new Map(Object.entries(isObject(entries) ? entries : {})));
    }
    state.values = new Map(Object.entries(isObject(json["values"]) ? json["values"] : {}));
    state.timeline = (Array.isArray(json["timeline"]) ? json["timeline"] : []) as unknown as ItemRef[];
    state.requests = new Map(Object.entries(isObject(json["requests"]) ? json["requests"] : {})) as unknown as Map<string, Request>;
    state.events = Array.isArray(json["events"]) ? json["events"] : [];
    state.unknown = Array.isArray(json["unknown"]) ? json["unknown"] : [];
    for (const [target, stamps] of Object.entries(isObject(json["stamps"]) ? json["stamps"] : {})) {
      state.stamps.set(target, new Map(Object.entries(isObject(stamps) ? stamps : {})) as unknown as Map<string, Stamp>);
    }
    return state;
  }

  /** The state as plain JSON, in the shape of `dev/testdata/states`. */
  toJSON(): Json {
    const collections: JsonObject = {};
    for (const [target, entries] of this.collections) collections[target] = Object.fromEntries(entries);
    const stamps: JsonObject = {};
    for (const [target, entries] of this.stamps) stamps[target] = Object.fromEntries(entries) as unknown as Json;
    return {
      collections,
      values: Object.fromEntries(this.values),
      timeline: this.timeline as unknown as Json,
      requests: Object.fromEntries(this.requests) as unknown as Json,
      events: this.events,
      unknown: this.unknown,
      // Absent without a daemon that says the time, as in `dev/testdata/states`.
      ...(this.stamps.size > 0 ? { stamps } : {}),
    };
  }
}

/**
 * Reads from a message what a rule needs, without changing anything. It throws when the
 * message lacks an id or a value the rule needs; `undefined` means the rule leaves the state
 * alone for this message.
 */
function plan(kind: string, rule: StateRule, body: Json): Step | undefined {
  let id: string | undefined;
  if (rule.id !== undefined) {
    id = idString(get(body, rule.id));
    if (id === undefined) throw new Error(`\`${kind}\` has no id at \`${rule.id}\``);
  }
  if (rule.value === undefined) return { rule, id, value: withoutKind(body) };
  const found = get(body, rule.value);
  if (found === undefined || found === null) {
    // Optional data that is absent or null leaves the state alone. A chunk is not optional:
    // without it there is nothing to append.
    if (rule.action !== "append") return undefined;
    throw new Error(`\`${kind}\` has no value at \`${rule.value}\``);
  }
  return { rule, id, value: found };
}

/** The state rule an update carries for itself under `_meta.archipel.state`, if any. */
function ownRule(kind: string, update: Json): StateRule | undefined {
  if (!kind.startsWith(OWN_KIND_PREFIX)) return undefined;
  const rule = get(update, "_meta.archipel.state");
  if (!isObject(rule)) return undefined;
  const action = rule["action"];
  if (action !== "append" && action !== "upsert" && action !== "replace" && action !== "remove") {
    return undefined;
  }
  const own: StateRule = { action, target: kind };
  for (const key of ["id", "field", "value"] as const) {
    const path = rule[key];
    if (typeof path === "string") own[key] = path;
    // A path that is not text makes the rule unreadable, and the update unknown.
    else if (path !== undefined && path !== null) return undefined;
  }
  return own;
}

/** The message body without its kind tag. */
function withoutKind(body: Json): Json {
  if (!isObject(body)) return body;
  const { sessionUpdate: _kind, ...rest } = body;
  return rest;
}

function changeEntry(entry: Json, rule: StateRule, value: Json): Json {
  if (rule.field === undefined) return rule.action === "upsert" ? merge(entry, value) : value;
  if (rule.action === "remove") return value;
  const object: JsonObject = isObject(entry) ? entry : {};
  if (rule.action === "append") {
    const isBase64 = BASE64_FIELDS.has(`${rule.target}.${rule.field}`);
    set(object, rule.field, append(get(object, rule.field) ?? null, value, isBase64));
  } else if (rule.action === "upsert") {
    set(object, rule.field, merge(get(object, rule.field) ?? null, value));
  } else {
    set(object, rule.field, value);
  }
  return object;
}

/** Merges the fields of `incoming` into `entry`. A null field clears that field. */
function merge(entry: Json, incoming: Json): Json {
  if (!isObject(entry) || !isObject(incoming)) return incoming;
  for (const [key, value] of Object.entries(incoming)) {
    if (value === null) delete entry[key];
    else entry[key] = value;
  }
  return entry;
}

/**
 * Appends streamed data to a field.
 *
 * - Text is concatenated. Base64 text is joined as the bytes it stands for, so that the
 *   result is valid base64.
 * - A content block is added to a list; two neighbouring text blocks become one.
 */
function append(slot: Json, value: Json, isBase64: boolean): Json {
  if (typeof value === "string") {
    if (slot === null) return isBase64 ? joinBase64("", value) : value;
    if (typeof slot === "string") return isBase64 ? joinBase64(slot, value) : slot + value;
  }
  if (slot === null) return [value];
  if (Array.isArray(slot)) {
    const last = slot[slot.length - 1];
    if (isObject(last) && last["type"] === "text" && typeof last["text"] === "string" && isObject(value)
      && value["type"] === "text" && typeof value["text"] === "string") {
      last["text"] = last["text"] + value["text"];
    } else {
      slot.push(value);
    }
    return slot;
  }
  return [slot, value];
}

/**
 * Adds base64 text to base64 text, so that the result stands for the bytes of both.
 *
 * Only the last group of four characters of `existing` is read again: it alone can hold
 * padding. So the cost of a chunk does not grow with the output that came before it.
 *
 * Text that is not base64 is taken as the output itself, in UTF-8. The field then stays valid
 * base64 whatever an adapter sends, and one bad chunk does not hide the rest.
 */
function joinBase64(existing: string, text: string): string {
  const added = base64Decode(text) ?? new TextEncoder().encode(text);
  let head = existing;
  let tail: Uint8Array | undefined = new Uint8Array(0);
  if (existing.length % 4 !== 0) {
    tail = undefined;
  } else if (existing.endsWith("=")) {
    tail = base64Decode(existing.slice(-4));
    head = existing.slice(0, -4);
  }
  if (tail === undefined) {
    // What is there does not end as base64 does: it is plain output too.
    head = "";
    tail = new TextEncoder().encode(existing);
  }
  const bytes = new Uint8Array(tail.length + added.length);
  bytes.set(tail);
  bytes.set(added, tail.length);
  return head + base64Encode(bytes);
}

/**
 * When the daemon logged a message, if it says: the time of the message, and the time of the
 * last one it stands for, which is the same for a message that stands for itself.
 */
export function timesOf(message: Json): Times | undefined {
  const at = get(message, "params._meta.archipel.at");
  if (typeof at !== "number") return undefined;
  const until = get(message, "params._meta.archipel.until");
  return { at, until: typeof until === "number" ? Math.max(until, at) : at };
}

/** Which way a message travelled, seen from the client: `in` is from the agent. */
export type Direction = "in" | "out";

/** One client's view of a conversation: the user's session and its subagents' child sessions. */
export class Conversation {
  /** Sessions by id, in the order they first appeared. The first is the one the user talks to. */
  sessions = new Map<string, SessionState>();
  /**
   * Requests this side sent and has no answer to yet. Only those whose answer changes state
   * are kept, so that the prompts of a long session do not pile up here.
   */
  private outgoing = new Map<string, { method: string; sessionId: string | undefined }>();
  /** Requests from the agent, to find their session when the answer goes out. */
  private incoming = new Map<string, string>();

  /** The state of one session, created empty if it is new. */
  session(sessionId: string): SessionState {
    let state = this.sessions.get(sessionId);
    if (!state) {
      state = new SessionState();
      this.sessions.set(sessionId, state);
    }
    return state;
  }

  /** The first session seen, which is the one the user talks to. */
  root(): [string, SessionState] | undefined {
    return this.sessions.entries().next().value;
  }

  /** Applies one JSON-RPC message. */
  applyMessage(direction: Direction, message: Json, rules: RuleSet = RULES): void {
    if (!isObject(message)) return;
    const method = typeof message["method"] === "string" ? message["method"] : undefined;
    const id = idString(message["id"]);
    const params = message["params"] ?? null;
    const sessionId = isObject(params) && typeof params["sessionId"] === "string" ? params["sessionId"] : undefined;

    if (direction === "in" && method === "session/update" && id === undefined) {
      const update = isObject(params) ? params["update"] : undefined;
      if (sessionId !== undefined && update !== undefined) this.session(sessionId).applyUpdate(update, rules, timesOf(message));
    } else if (direction === "in" && method !== undefined && id !== undefined) {
      if (sessionId === undefined) return;
      this.incoming.set(id, sessionId);
      this.session(sessionId).applyRequest(id, method, params, rules);
    } else if (direction === "out" && method !== undefined && id !== undefined) {
      if (rules.responses[method]) this.outgoing.set(id, { method, sessionId });
    } else if (direction === "out" && method === undefined && id !== undefined) {
      const session = this.incoming.get(id);
      if (session === undefined) return;
      this.incoming.delete(id);
      this.session(session).resolveRequest(id, message["result"] ?? message["error"] ?? null);
    } else if (direction === "in" && method === undefined && id !== undefined) {
      const sent = this.outgoing.get(id);
      if (!sent) return;
      this.outgoing.delete(id);
      const result = message["result"];
      if (result === undefined) return;
      const session = sent.sessionId ?? (isObject(result) && typeof result["sessionId"] === "string" ? result["sessionId"] : undefined);
      if (session !== undefined) this.session(session).applyResponse(sent.method, result, rules);
    }
  }

  /** Rebuilds a conversation from its JSON form. */
  static fromJSON(json: Json): Conversation {
    const conversation = new Conversation();
    const sessions = isObject(json) && isObject(json["sessions"]) ? json["sessions"] : {};
    for (const [id, state] of Object.entries(sessions)) conversation.sessions.set(id, SessionState.fromJSON(state));
    return conversation;
  }

  toJSON(): Json {
    const sessions: JsonObject = {};
    for (const [id, state] of this.sessions) sessions[id] = state.toJSON();
    return { sessions };
  }
}
