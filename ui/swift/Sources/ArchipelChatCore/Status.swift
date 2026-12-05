import ArchipelClient
import Foundation

/// What to tell the user about an agent that cannot be used as it is.
public struct AgentProblem: Equatable, Identifiable {
    public enum Tone: Equatable { case wait, act, bad }
    public var id: String
    public var tone: Tone
    public var text: String

    /// From one entry of `client.agents()`. Nil when the agent is ready, or was not started
    /// yet: then nothing is wrong as far as anyone knows. Nil too for a harness the daemon
    /// offered by itself (`source: "discovered"`) that is not installed: that is something to
    /// add, with its `install`, not a fault.
    public init?(agent: JSON) {
        let name = agent["name"]?.string ?? agent["agentId"]?.string ?? "The agent"
        let detail = agent["detail"]?.string.map { " (\($0))" } ?? ""
        switch agent["readiness"]?.string {
        case "starting": (tone, text) = (.wait, "\(name) is starting…")
        case "needs_login":
            if let login = agent["login"]?.string {
                (tone, text) = (.act, "\(name) is not signed in. Sign in on the daemon's machine (\(login)), then try again.")
            } else {
                (tone, text) = (.act, "\(name) is not signed in. Sign in with \(name)'s own program, then try again.")
            }
        case "not_installed":
            if agent["source"]?.string == "discovered" { return nil }
            let install = agent["install"]?.string.map { " To install it there: \($0)." } ?? ""
            (tone, text) = (.bad, "\(name) is not installed on the daemon's machine\(detail).\(install)")
        case "error": (tone, text) = (.bad, "\(name) could not be started\(detail).")
        default: return nil
        }
        id = agent["agentId"]?.string ?? name
    }
}

/// What the session has used, as far as the agent says.
public struct UsageSummary: Equatable {
    public var used: Int?
    public var size: Int?
    public var percent: Int?
    /// Such as `$0.0031`. Nil when the agent gives no cost.
    public var cost: String?
    public var turnTokens: Int?

    public init(state: SessionState) {
        let usage = state.values["usage"]
        used = usage?["used"]?.number.map(Int.init)
        size = usage?["size"]?.number.flatMap { $0 > 0 ? Int($0) : nil }
        if let used, let size { percent = Int((Double(used) / Double(size) * 100).rounded()) }
        if let amount = usage?.at("cost.amount")?.number {
            let currency = usage?.at("cost.currency")?.string ?? ""
            // Small amounts keep more digits: a turn often costs less than a cent.
            let number = String(format: amount < 0.01 ? "%.4f" : "%.2f", amount)
            cost = currency == "USD" ? "$" + number : currency.isEmpty ? number : "\(number) \(currency)"
        }
        turnTokens = state.values["state"]?.at("usage.totalTokens")?.number.map(Int.init)
    }
}

/// One thing that still runs in the background after a turn ended.
public struct BackgroundWork: Equatable, Identifiable {
    /// `command`, `tool` or `subagent`.
    public var kind: String
    public var id: String
    public var label: String

    /// What the session says is running in the background, with each one's command or title.
    public static func all(in state: SessionState) -> [BackgroundWork] {
        func named(_ target: String, _ id: String, _ key: String) -> String {
            state.collections[target]?[id]?[key]?.string.flatMap { $0.isEmpty ? nil : $0 } ?? id
        }
        return (state.values["state"]?["background"]?.array ?? []).compactMap { work in
            if let id = work["terminalId"]?.string { return BackgroundWork(kind: "command", id: id, label: named("terminal", id, "command")) }
            if let id = work["toolCallId"]?.string { return BackgroundWork(kind: "tool", id: id, label: named("toolCall", id, "title")) }
            if let id = work["sessionId"]?.string { return BackgroundWork(kind: "subagent", id: id, label: named("subagent", id, "title")) }
            return nil
        }
    }
}

/// The newest todo list the agent keeps (a plan with entries), or nil.
public func todos(in state: SessionState) -> [(content: String, status: String)]? {
    for ref in state.timeline.reversed() where ref.target == "plan" {
        if let entries = state.item(ref)?["entries"]?.array, !entries.isEmpty {
            return entries.map { ($0["content"]?.string ?? "", $0["status"]?.string ?? "pending") }
        }
    }
    return nil
}
