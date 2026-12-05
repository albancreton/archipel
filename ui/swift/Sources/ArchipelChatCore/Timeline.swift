import ArchipelClient
import Foundation

/// One row of a session's timeline: an item, or finished tool calls that followed one another
/// together with what came between them.
public enum TimelineRow: Hashable, Identifiable, Sendable {
    case item(ItemRef)
    case group([ItemRef])

    /// A group is known by its first row, so one the user opened stays open while it grows.
    public var id: String {
        switch self {
        case .item(let ref): return "\(ref.target):\(ref.id)"
        case .group(let refs): return "group:\(refs[0].target):\(refs[0].id)"
        }
    }
}

/// The answer that ends a finished turn.
public struct TurnAnswer: Equatable, Sendable {
    /// How long the turn took, in seconds: from the user's message to the answer's last part.
    /// Nil when the daemon gave no time for one of them (a daemon older than 0.5).
    public var took: TimeInterval?
}

extension SessionState {
    /// Whether a turn is going: the agent works, or waits for an answer.
    public var turnRunning: Bool {
        (values["state"]?["state"]?.string).map { $0 != "idle" } ?? false
    }

    /// The terminals that a tool call shows: they are not drawn a second time.
    public var inlineTerminals: Set<String> {
        Set((collections["toolCall"] ?? [:]).values.flatMap { tool in
            (tool["content"]?.array ?? []).compactMap { $0["terminalId"]?.string }
        })
    }

    /// Whether a tool call runs. A call still marked as going is only running while the turn
    /// is, or in the background after it.
    public func runs(toolCall id: String, _ item: JSON) -> Bool {
        guard toolRunning(item) else { return false }
        guard let turn = values["state"] else { return true }
        return turn["state"]?.string != "idle" || (turn["background"]?.array ?? []).contains { $0["toolCallId"]?.string == id }
    }

    /// The timeline's rows. Finished tool calls that follow one another are one group. A thought
    /// between two of them goes in with them, and so does an answered approval that follows
    /// one of them; anything else ends the group, and so does a call that still runs, which
    /// stays in view on its own.
    ///
    /// What draws nothing (a cursor, a terminal its tool call shows) has no row, unless its kind
    /// is in `drawn`: the kinds the app draws itself. An app that wants other rows makes its own
    /// from `timeline`.
    public func timelineRows(drawn: Set<String> = []) -> [TimelineRow] {
        let inline = inlineTerminals
        var rows: [TimelineRow] = []
        var group: [ItemRef] = []
        var calls = 0
        var after: [ItemRef] = [] // what followed the group's last call, until another call takes it in
        func close() {
            if calls > 0 { rows.append(.group(group)) } else { rows += group.map(TimelineRow.item) }
            rows += after.map(TimelineRow.item)
            (group, calls, after) = ([], 0, [])
        }
        for ref in timeline {
            let request = ref.target == SessionState.requestTarget ? requests[ref.id] : nil
            let item = request == nil && ref.target != SessionState.requestTarget ? self.item(ref) : nil
            // What draws nothing does not end a group.
            if request == nil && item == nil { continue }
            if item != nil, !drawn.contains(ref.target), ref.target == "cursor" || (ref.target == "terminal" && inline.contains(ref.id)) { continue }
            let answered = request?.method == "session/request_permission" && request?.outcome != nil
            if ref.target == "toolCall", let item, !runs(toolCall: ref.id, item) {
                group += after + [ref]
                calls += 1
                after = []
            } else if !group.isEmpty, answered, after.isEmpty {
                // An approval that has its answer belongs to the call it follows.
                group.append(ref)
            } else if !group.isEmpty, ref.target == "agentThought" || answered {
                after.append(ref)
            } else {
                close()
                rows.append(.item(ref))
            }
        }
        close()
        return rows
    }

    /// The message that ends each finished turn, by its id: the agent's last one before the
    /// user's next message (or before the end, once the turn is over), when no tool call came
    /// after it. An app draws what it says of a whole turn (its duration, a copy button) under these.
    public func turnAnswers() -> [String: TurnAnswer] {
        var ends: [String: TurnAnswer] = [:]
        var last: String?
        var asked: Int?
        func end() {
            guard let last else { return }
            let until = stamps["agentMessage"]?[last]?.until
            ends[last] = TurnAnswer(took: until.flatMap { until in asked.map { Double(max(0, until - $0)) / 1000 } })
        }
        for ref in timeline {
            switch ref.target {
            case "agentMessage": last = ref.id
            case "toolCall": last = nil
            case "userMessage":
                end()
                last = nil
                asked = stamp(of: ref)?.at
            default: break
            }
        }
        if !turnRunning { end() }
        return ends
    }
}
