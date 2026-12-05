import ArchipelClient
import Foundation

extension SessionSummary {
    /// The sessions by working folder, in the order the folders first appear.
    public static func byFolder(_ sessions: [SessionSummary]) -> [(cwd: String, sessions: [SessionSummary])] {
        var order: [String] = []
        var folders: [String: [SessionSummary]] = [:]
        for session in sessions {
            if folders[session.cwd] == nil { order.append(session.cwd) }
            folders[session.cwd, default: []].append(session)
        }
        return order.map { ($0, folders[$0] ?? []) }
    }

    /// How long ago the session changed, in a few characters: `now`, `5m`, `3h`, `2d`, then the date.
    public func ago(now: Date = Date()) -> String {
        guard let updatedAt, let then = Self.time(updatedAt) else { return "" }
        let minutes = Int(now.timeIntervalSince(then) / 60)
        switch minutes {
        case ..<1: return "now"
        case ..<60: return "\(minutes)m"
        case ..<(60 * 24): return "\(minutes / 60)h"
        case ..<(60 * 24 * 30): return "\(minutes / (60 * 24))d"
        default: return String(updatedAt.prefix(10))
        }
    }

    private static func time(_ text: String) -> Date? {
        let plain = ISO8601DateFormatter()
        let fractional = ISO8601DateFormatter()
        fractional.formatOptions.insert(.withFractionalSeconds)
        return plain.date(from: text) ?? fractional.date(from: text)
    }

    /// What a row says about the session's turn: only what is worth a look.
    public var attention: (text: String, tone: Tone)? {
        switch state {
        case "requires_action": ("needs you", .attention)
        case "running": ("running", .running)
        default: nil
        }
    }
}
