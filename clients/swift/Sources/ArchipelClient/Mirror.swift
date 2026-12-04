import Foundation

// What a client of the daemon holds for one session, and how the daemon's messages change it.
// A port of `crates/archipel-core/src/mirror.rs`.

public enum Archipel {
    public static let requestResolved = "_archipel/request/resolved"
    public static let sessionsUpdated = "_archipel/sessions/updated"
    public static let sessionsRemoved = "_archipel/sessions/removed"
    public static let sessionError = "_archipel/session/error"
    public static let sessionAttach = "_archipel/session/attach"
    public static let sessionDetach = "_archipel/session/detach"
    public static let sessionsList = "_archipel/sessions/list"
    public static let agentsList = "_archipel/agents/list"
    public static let agentsInstall = "_archipel/agents/install"

    /// The log position the daemon put on a message, if any.
    public static func seq(of message: JSON) -> Int? {
        message.at("params._meta.archipel.seq")?.number.map(Int.init)
    }

    /// The session whose log a message belongs to: for a subagent's messages, its parent's.
    public static func root(of message: JSON) -> String? {
        (message.at("params._meta.archipel.rootSessionId") ?? message.at("params.sessionId"))?.string
    }
}

/// A client's copy of one session, including its subagents' child sessions.
public struct Mirror: Equatable, Sendable {
    public var conversation = Conversation()
    /// The newest sequence number received. Sent as `afterSeq` when attaching again.
    ///
    /// It also counts a message that `received` could not apply. Such a message changes
    /// nothing, and it would fail the same way if the daemon sent it again, so the mirror goes
    /// on from after it instead of asking for it at every reconnect.
    public var seq = 0

    public init() {}

    /// Forgets everything, before a full replay.
    public mutating func reset() {
        self = Mirror()
    }

    /// Notes a request this client sent, so the response can be applied when it arrives.
    public mutating func sent(_ message: JSON, rules: RuleSet = .pinned) throws {
        // An answer to the agent is not applied here: the daemon confirms it with
        // `_archipel/request/resolved`, because another client may have answered first.
        if message["method"] == nil { return }
        try conversation.applyMessage(.out, message, rules: rules)
    }

    /// Applies a message from the daemon.
    public mutating func received(_ message: JSON, rules: RuleSet = .pinned) throws {
        if let seq = Archipel.seq(of: message) { self.seq = max(self.seq, seq) }
        let params = message["params"] ?? .null
        // The marker that ends a replay says nothing about the session itself.
        if params.at("update.sessionUpdate")?.string == "replay_complete" { return }
        let sessionId = params["sessionId"]?.string
        let method = message["method"]?.string
        let times = Times(of: message)

        if method == Archipel.requestResolved, let sessionId {
            guard let id = params["requestId"]?.idString else { return }
            let outcome = params["outcome"] ?? .null
            try conversation.update(sessionId) { session in
                if session.requests[id] == nil, let requestMethod = params["method"]?.string, let request = params["params"] {
                    // The request and its answer in one message: what the request changed was
                    // changed when it was asked, as for an app that was there.
                    let asked = times.map { Times(at: $0.at, until: $0.at) }
                    try session.applyRequest(id: id, method: requestMethod, params: request, rules: rules, times: asked)
                }
                session.resolveRequest(id: id, outcome: outcome, times: times.map { Times(at: $0.until, until: $0.until) })
            }
        } else if let method, let id = message["id"]?.idString, let sessionId {
            try conversation.update(sessionId) { session in
                // Sent again after a reconnect so it can be answered on this connection.
                if session.requests[id] != nil { return }
                try session.applyRequest(id: id, method: method, params: Self.withoutPosition(params), rules: rules, times: times)
            }
        } else {
            try conversation.applyMessage(.in, message, rules: rules)
        }
    }

    /// The request as the agent sent it, without the daemon's position mark.
    private static func withoutPosition(_ params: JSON) -> JSON {
        guard var fields = params.object, var meta = fields["_meta"]?.object else { return params }
        meta.removeValue(forKey: "archipel")
        if meta.isEmpty {
            fields.removeValue(forKey: "_meta")
        } else {
            fields["_meta"] = .object(meta)
        }
        return .object(fields)
    }
}
