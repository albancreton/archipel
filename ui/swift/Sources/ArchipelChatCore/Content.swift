import ArchipelClient
import Foundation

/// The text of a content field: a list of blocks, one block, or a string.
public func contentText(_ content: JSON?) -> String {
    switch content {
    case .string(let text): return text
    case .array(let blocks): return blocks.map { contentText($0) }.joined()
    case .object:
        switch content?["type"]?.string {
        case "text": return content?["text"]?.string ?? ""
        case "content": return contentText(content?["content"])
        case let other: return "[\(other ?? "content")]"
        }
    default: return ""
    }
}

/// Whether a tool call is still going, by its own status.
public func toolRunning(_ item: JSON) -> Bool {
    ["", "pending", "in_progress"].contains(item["status"]?.string ?? "")
}

/// Whether a tool call failed or was cancelled.
public func toolFailed(_ item: JSON) -> Bool {
    ["failed", "cancelled"].contains(item["status"]?.string ?? "")
}

/// What a badge says about a status.
public enum Tone {
    case ok, bad, running, attention

    /// The tone a word of status has: done, failed, waiting for the user, or anything else running.
    public init(status: String) {
        switch status {
        case "completed", "idle", "exit 0": self = .ok
        case "failed", "cancelled": self = .bad
        case "requires_action", "needs you": self = .attention
        default: self = status.hasPrefix("exit") ? .bad : .running
        }
    }
}
