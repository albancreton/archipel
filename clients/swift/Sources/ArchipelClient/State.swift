import Foundation

// Client state, built by applying ACP v2 messages according to the schema's state rules.
//
// This is a port of `crates/archipel-core/src/state.rs`. Both must give the same state for the
// same messages; `dev/testdata/states` holds what that state is for every recorded session.

/// Points at one entry of a collection.
public struct ItemRef: Hashable, Sendable {
    public var target: String
    public var id: String
    public init(target: String, id: String) {
        self.target = target
        self.id = id
    }
}

/// A request from the agent that waits for the user: an approval or a question.
public struct Request: Equatable, Sendable {
    public var method: String
    public var params: JSON
    /// The answer, once given.
    public var outcome: JSON?
}

/// When an item was said and with which model, as the daemon's log has it.
public struct Stamp: Equatable, Sendable {
    /// When the daemon logged the item's first message, in milliseconds since the Unix epoch.
    public var at: Int
    /// When it logged the last message that changed the item. For a request, when it was answered.
    public var until: Int
    /// The session's model setting when the item first appeared: the current value of the
    /// config option whose category is `model`. Nil when the session had none then.
    public var model: String?

    /// `at` as a date.
    public var date: Date { Date(timeIntervalSince1970: Double(at) / 1000) }
    /// From the first message to the last, in seconds.
    public var duration: TimeInterval { Double(until - at) / 1000 }
}

/// When the daemon logged a message, and the last of those it stands for.
public struct Times: Equatable, Sendable {
    public var at: Int
    public var until: Int

    public init(at: Int, until: Int) {
        self.at = at
        self.until = until
    }

    /// The times the daemon put on a message, if it says: the time of the message, and the
    /// time of the last one it stands for, which is the same for a message that stands for
    /// itself.
    public init?(of message: JSON) {
        guard let at = message.at("params._meta.archipel.at")?.number.map(Int.init) else { return nil }
        let until = message.at("params._meta.archipel.until")?.number.map(Int.init)
        self.init(at: at, until: max(until ?? at, at))
    }
}

public struct ApplyError: Error, CustomStringConvertible {
    public var description: String
}

/// Everything a client holds for one session.
public struct SessionState: Equatable, Sendable {
    /// Target name used for approvals and questions in the timeline.
    public static let requestTarget = "request"
    /// Fields whose streamed text is base64, as `target.field`.
    static let base64Fields: Set<String> = ["terminal.output.data"]
    /// The start of every kind that an extension or an addon may add. Only such a kind can
    /// carry its own state rule: otherwise an update could name an ACP target, such as
    /// `toolCall` or `request`, and change entries that are not its own.
    static let ownKindPrefix = "x."

    /// What one rule asks for in one message: the entry and the data, read from the message.
    private struct Step {
        var rule: StateRule
        var id: String?
        var value: JSON
    }

    /// An entry a message changed, or removed.
    private struct Touched {
        var ref: ItemRef
        var removed = false
    }

    /// Entries by target, then by id.
    public var collections: [String: [String: JSON]] = [:]
    /// Single values by target: `state`, `usage`, `configOptions`, ...
    public var values: [String: JSON] = [:]
    /// Entries in the order they first appeared.
    public var timeline: [ItemRef] = []
    /// Approvals and questions, by request id.
    public var requests: [String: Request] = [:]
    /// Messages without state, in order: notices and the like.
    public var events: [JSON] = []
    /// Messages whose kind the rules do not know and that carry no rule of their own.
    public var unknown: [JSON] = []
    /// When each entry and each request was said, by target, then by id. Only what came
    /// through a daemon that says the time has one.
    public var stamps: [String: [String: Stamp]] = [:]

    public init() {}

    /// Applies the body of one `session/update` notification. When it throws, the state is as
    /// it was: an update is applied whole or not at all. `times` is when the daemon logged it.
    public mutating func applyUpdate(_ update: JSON, rules: RuleSet = .pinned, times: Times? = nil) throws {
        guard let kind = update["sessionUpdate"]?.string else {
            throw ApplyError(description: "update has no `sessionUpdate` field")
        }
        guard let known = rules.updates[kind] else {
            // Not an ACP kind. An extension's update can carry its own rule.
            if let own = Self.ownRule(kind: kind, update: update) {
                try apply(rules: [own], kind: kind, body: update, times: times)
            } else {
                unknown.append(update)
            }
            return
        }
        guard let session = known.session, !session.isEmpty else {
            events.append(update)
            return
        }
        try apply(rules: session, kind: kind, body: update, times: times)
    }

    /// Records a request from the agent and applies its state rules. It never throws; it is
    /// marked as throwing like the other `apply` functions.
    ///
    /// The rules of a request say what it is about: a permission request records the tool
    /// call it asks for. A request about something else (a command, nothing, a kind this code
    /// does not know) has no id where the rule looks. The rule then does not apply, and the
    /// request is recorded all the same: the user must still see it and answer it.
    public mutating func applyRequest(id: String, method: String, params: JSON, rules: RuleSet = .pinned, times: Times? = nil) throws {
        let steps = (rules.requests[method]?.session ?? []).compactMap { rule in
            (try? Self.plan(rule: rule, kind: method, body: params)) ?? nil
        }
        var touched = steps.compactMap { commit($0) }
        let isNew = requests[id] == nil
        requests[id] = Request(method: method, params: params, outcome: nil)
        if isNew { timeline.append(ItemRef(target: Self.requestTarget, id: id)) }
        touched.append(Touched(ref: ItemRef(target: Self.requestTarget, id: id)))
        stamp(touched, times)
    }

    /// Records the answer to a request. Returns false when the request is not known.
    @discardableResult
    public mutating func resolveRequest(id: String, outcome: JSON, times: Times? = nil) -> Bool {
        guard requests[id] != nil else { return false }
        requests[id]?.outcome = outcome
        stamp([Touched(ref: ItemRef(target: Self.requestTarget, id: id))], times)
        return true
    }

    /// When the entry or the request a timeline reference points at was said, if known.
    public func stamp(of ref: ItemRef) -> Stamp? {
        stamps[ref.target]?[ref.id]
    }

    /// The session's model setting: the current value of the config option whose category
    /// is `model`.
    public var model: String? {
        values["configOptions"]?.array?
            .first { $0["category"]?.string == "model" }?["currentValue"]?.string
    }

    /// Notes when the daemon logged the message that touched these entries. One that has no
    /// stamp gets one, with the session's model as it is now; one that has keeps its start
    /// and its model, and ends at the later of the two ends. A removed entry loses its stamp.
    private mutating func stamp(_ touched: [Touched], _ times: Times?) {
        guard let times else { return }
        for change in touched {
            let (target, id) = (change.ref.target, change.ref.id)
            if change.removed {
                stamps[target]?.removeValue(forKey: id)
                if stamps[target]?.isEmpty == true { stamps.removeValue(forKey: target) }
            } else if let stamp = stamps[target]?[id] {
                stamps[target]?[id]?.until = max(stamp.until, times.until)
            } else {
                stamps[target, default: [:]][id] = Stamp(at: times.at, until: times.until, model: model)
            }
        }
    }

    /// Applies the state rules of a response, such as the config options in `session/new`.
    public mutating func applyResponse(method: String, result: JSON, rules: RuleSet = .pinned) throws {
        try apply(rules: rules.responses[method]?.session ?? [], kind: method, body: result)
    }

    /// The entry a timeline reference points at.
    public func item(_ ref: ItemRef) -> JSON? {
        collections[ref.target]?[ref.id]
    }

    /// The requests that have no answer yet, oldest first.
    public var pendingRequests: [(id: String, request: Request)] {
        timeline.compactMap { ref in
            guard ref.target == Self.requestTarget, let request = requests[ref.id], request.outcome == nil else { return nil }
            return (ref.id, request)
        }
    }

    /// Applies every rule of a message, or none of them when one cannot be applied.
    private mutating func apply(rules: [StateRule], kind: String, body: JSON, times: Times? = nil) throws {
        let steps = try rules.compactMap { try Self.plan(rule: $0, kind: kind, body: body) }
        let touched = steps.compactMap { commit($0) }
        stamp(touched, times)
    }

    /// Reads from a message what a rule needs, without changing anything. It throws when the
    /// message lacks an id or a value the rule needs; nil means the rule leaves the state
    /// alone for this message.
    private static func plan(rule: StateRule, kind: String, body: JSON) throws -> Step? {
        var id: String?
        if let path = rule.id {
            guard let found = body.at(path)?.idString else {
                throw ApplyError(description: "`\(kind)` has no id at `\(path)`")
            }
            id = found
        }
        guard let path = rule.value else { return Step(rule: rule, id: id, value: withoutKind(body)) }
        guard let found = body.at(path), found != .null else {
            // Optional data that is absent or null leaves the state alone. A chunk is not
            // optional: without it there is nothing to append.
            if rule.action != .append { return nil }
            throw ApplyError(description: "`\(kind)` has no value at `\(path)`")
        }
        return Step(rule: rule, id: id, value: found)
    }

    /// Makes the change a rule was found to ask for, and says which entry it touched. This
    /// cannot fail.
    private mutating func commit(_ step: Step) -> Touched? {
        let (rule, id, value) = (step.rule, step.id, step.value)
        if rule.action == .remove {
            if let id {
                collections[rule.target]?.removeValue(forKey: id)
                timeline.removeAll { $0.target == rule.target && $0.id == id }
                return Touched(ref: ItemRef(target: rule.target, id: id), removed: true)
            }
            values.removeValue(forKey: rule.target)
            return nil
        }
        if let id {
            var entries = collections[rule.target] ?? [:]
            if entries[id] == nil {
                let idKey = rule.id?.split(separator: ".").last.map(String.init) ?? "id"
                entries[id] = .object([idKey: .string(id)])
                timeline.append(ItemRef(target: rule.target, id: id))
            }
            entries[id] = Self.change(entries[id] ?? .null, rule: rule, value: value)
            collections[rule.target] = entries
            return Touched(ref: ItemRef(target: rule.target, id: id))
        }
        values[rule.target] = Self.change(values[rule.target] ?? .null, rule: rule, value: value)
        return nil
    }

    /// The state rule an update carries for itself under `_meta.archipel.state`, if any.
    private static func ownRule(kind: String, update: JSON) -> StateRule? {
        guard kind.hasPrefix(ownKindPrefix),
              let rule = update.at("_meta.archipel.state"), rule.object != nil,
              let action = rule["action"]?.string.flatMap(Action.init(rawValue:))
        else { return nil }
        // A path that is not text makes the rule unreadable, and the update unknown.
        for key in ["id", "field", "value"] {
            if let path = rule[key], path != .null, path.string == nil { return nil }
        }
        return StateRule(action: action, target: kind, id: rule["id"]?.string, field: rule["field"]?.string, value: rule["value"]?.string)
    }

    /// The message body without its kind tag.
    private static func withoutKind(_ body: JSON) -> JSON {
        guard var fields = body.object else { return body }
        fields.removeValue(forKey: "sessionUpdate")
        return .object(fields)
    }

    private static func change(_ entry: JSON, rule: StateRule, value: JSON) -> JSON {
        guard let field = rule.field else { return rule.action == .upsert ? merge(entry, value) : value }
        if rule.action == .remove { return value }
        var object: JSON = entry.object == nil ? .object([:]) : entry
        if rule.action == .append {
            let isBase64 = base64Fields.contains("\(rule.target).\(field)")
            object.set(field, to: append(object.at(field) ?? .null, value, isBase64: isBase64))
        } else if rule.action == .upsert {
            object.set(field, to: merge(object.at(field) ?? .null, value))
        } else {
            object.set(field, to: value)
        }
        return object
    }

    /// Merges the fields of `incoming` into `entry`. A null field clears that field.
    private static func merge(_ entry: JSON, _ incoming: JSON) -> JSON {
        guard var fields = entry.object, let added = incoming.object else { return incoming }
        for (key, value) in added {
            if value.isNull {
                fields.removeValue(forKey: key)
            } else {
                fields[key] = value
            }
        }
        return .object(fields)
    }

    /// Appends streamed data to a field: text is concatenated (base64 text is joined as the
    /// bytes it stands for), a content block is added to a list, and two neighbouring text
    /// blocks become one.
    private static func append(_ slot: JSON, _ value: JSON, isBase64: Bool) -> JSON {
        if case .string(let text) = value {
            if slot.isNull { return isBase64 ? .string(joinBase64("", text)) : value }
            if case .string(let existing) = slot {
                return .string(isBase64 ? joinBase64(existing, text) : existing + text)
            }
        }
        if slot.isNull { return .array([value]) }
        if case .array(var blocks) = slot {
            if let last = blocks.last, last["type"]?.string == "text", let existing = last["text"]?.string,
               value["type"]?.string == "text", let more = value["text"]?.string
            {
                var joined = last
                joined.set("text", to: .string(existing + more))
                blocks[blocks.count - 1] = joined
            } else {
                blocks.append(value)
            }
            return .array(blocks)
        }
        return .array([slot, value])
    }

    /// Adds base64 text to base64 text, so that the result stands for the bytes of both.
    ///
    /// Only the last group of four characters of `existing` is decoded again: it alone can
    /// hold padding.
    ///
    /// Text that is not base64 is taken as the output itself, in UTF-8. The field then stays
    /// valid base64 whatever an adapter sends, and one bad chunk does not hide the rest.
    private static func joinBase64(_ existing: String, _ text: String) -> String {
        let added = Data(base64Encoded: text) ?? Data(text.utf8)
        var head = existing
        var tail: Data? = Data()
        if existing.utf8.count % 4 != 0 {
            tail = nil
        } else if existing.hasSuffix("=") {
            tail = Data(base64Encoded: String(existing.suffix(4)))
            head.removeLast(4)
        }
        // What is there does not end as base64 does: it is plain output too.
        guard let tail else { return (Data(existing.utf8) + added).base64EncodedString() }
        return head + (tail + added).base64EncodedString()
    }

    /// The state as plain JSON, in the shape of `dev/testdata/states`.
    public var json: JSON {
        var fields: [String: JSON] = [
            "collections": .object(collections.mapValues { .object($0) }),
            "values": .object(values),
            "timeline": .array(timeline.map { ["target": .string($0.target), "id": .string($0.id)] }),
            "requests": .object(requests.mapValues { ["method": .string($0.method), "params": $0.params, "outcome": $0.outcome ?? .null] }),
            "events": .array(events),
            "unknown": .array(unknown),
        ]
        // Absent without a daemon that says the time, as in `dev/testdata/states`.
        if !stamps.isEmpty {
            fields["stamps"] = .object(stamps.mapValues { entries in
                .object(entries.mapValues { stamp in
                    var fields: [String: JSON] = ["at": .number(Double(stamp.at)), "until": .number(Double(stamp.until))]
                    if let model = stamp.model { fields["model"] = .string(model) }
                    return .object(fields)
                })
            })
        }
        return .object(fields)
    }

    /// Rebuilds a state from its JSON form, for example to draw a stored session.
    public init(json: JSON) {
        collections = (json["collections"]?.object ?? [:]).mapValues { $0.object ?? [:] }
        values = json["values"]?.object ?? [:]
        timeline = (json["timeline"]?.array ?? []).compactMap { ref in
            guard let target = ref["target"]?.string, let id = ref["id"]?.string else { return nil }
            return ItemRef(target: target, id: id)
        }
        requests = (json["requests"]?.object ?? [:]).compactMapValues { request in
            guard let method = request["method"]?.string else { return nil }
            let outcome = request["outcome"]
            return Request(method: method, params: request["params"] ?? .null, outcome: outcome == .null ? nil : outcome)
        }
        events = json["events"]?.array ?? []
        unknown = json["unknown"]?.array ?? []
        stamps = (json["stamps"]?.object ?? [:]).mapValues { entries in
            (entries.object ?? [:]).compactMapValues { stamp in
                guard let at = stamp["at"]?.number, let until = stamp["until"]?.number else { return nil }
                return Stamp(at: Int(at), until: Int(until), model: stamp["model"]?.string)
            }
        }
    }
}

/// Which way a message travelled, seen from the client: `in` is from the agent.
public enum Direction: String, Sendable {
    case `in`, out
}

/// One client's view of a conversation: the user's session and its subagents' child sessions.
public struct Conversation: Equatable, Sendable {
    /// Sessions by id.
    public var sessions: [String: SessionState] = [:]
    /// Session ids in the order they first appeared. The first is the one the user talks to.
    public var order: [String] = []
    /// Requests this side sent and has no answer to yet. Only those whose answer changes
    /// state are kept, so that the prompts of a long session do not pile up here.
    private var outgoing: [String: (method: String, sessionId: String?)] = [:]
    /// Requests from the agent, to find their session when the answer goes out.
    private var incoming: [String: String] = [:]

    public init() {}

    public static func == (left: Conversation, right: Conversation) -> Bool {
        left.sessions == right.sessions && left.order == right.order
    }

    /// The id of the first session seen, which is the one the user talks to.
    public var rootId: String? { order.first }
    public var root: SessionState? { rootId.flatMap { sessions[$0] } }

    /// Changes the state of one session, creating it empty if it is new.
    public mutating func update<T>(_ sessionId: String, _ change: (inout SessionState) throws -> T) rethrows -> T {
        if sessions[sessionId] == nil {
            sessions[sessionId] = SessionState()
            order.append(sessionId)
        }
        return try change(&sessions[sessionId]!)
    }

    /// Applies one JSON-RPC message.
    public mutating func applyMessage(_ direction: Direction, _ message: JSON, rules: RuleSet = .pinned) throws {
        let method = message["method"]?.string
        let id = message["id"]?.idString
        let params = message["params"] ?? .null
        let sessionId = params["sessionId"]?.string

        switch (direction, method, id) {
        case (.in, "session/update"?, nil):
            guard let sessionId, let update = params["update"] else { return }
            let times = Times(of: message)
            try self.update(sessionId) { try $0.applyUpdate(update, rules: rules, times: times) }
        case (.in, let method?, let id?):
            guard let sessionId else { return }
            incoming[id] = sessionId
            try self.update(sessionId) { try $0.applyRequest(id: id, method: method, params: params, rules: rules) }
        case (.out, let method?, let id?):
            if rules.responses[method] != nil { outgoing[id] = (method, sessionId) }
        case (.out, nil, let id?):
            guard let session = incoming.removeValue(forKey: id) else { return }
            let outcome = message["result"] ?? message["error"] ?? .null
            self.update(session) { _ = $0.resolveRequest(id: id, outcome: outcome) }
        case (.in, nil, let id?):
            guard let sent = outgoing.removeValue(forKey: id), let result = message["result"] else { return }
            guard let session = sent.sessionId ?? result["sessionId"]?.string else { return }
            try self.update(session) { try $0.applyResponse(method: sent.method, result: result, rules: rules) }
        default:
            return
        }
    }

    /// The conversation as plain JSON, in the shape of `dev/testdata/states`.
    public var json: JSON {
        ["sessions": .object(sessions.mapValues(\.json))]
    }

    /// Rebuilds a conversation from its JSON text. `order` lists the session ids, root first;
    /// JSON objects do not keep an order by themselves.
    public init(json: JSON, order: [String]) {
        sessions = (json["sessions"]?.object ?? [:]).mapValues(SessionState.init(json:))
        self.order = order.filter { sessions[$0] != nil }
    }
}
