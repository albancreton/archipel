import ArchipelChatCore
import ArchipelClient
import SwiftUI

/// A line that says something is not as it should be, with an optional button.
struct Notice: View {
    let text: String
    var tone: AgentProblem.Tone = .wait
    var action: (title: String, run: () -> Void)?
    @Environment(\.archipelTheme) private var theme

    var body: some View {
        let color: Color = tone == .bad ? theme.colors.bad : tone == .act ? theme.colors.attention : theme.colors.secondary
        HStack(spacing: 12) {
            Text(text).font(theme.fonts.secondary).foregroundStyle(tone == .wait ? theme.colors.secondary : theme.colors.text)
                .fixedSize(horizontal: false, vertical: true)
            Spacer(minLength: 0)
            if let action { Button(action.title, action: action.run).archipelButton() }
        }
        .padding(.horizontal, 12).padding(.vertical, 8)
        .background(RoundedRectangle(cornerRadius: theme.cardRadius).fill(color.opacity(0.1)))
        .overlay(RoundedRectangle(cornerRadius: theme.cardRadius).stroke(color.opacity(0.6)))
    }
}

/// Says which agents cannot be used and why: not signed in, not installed, failed to start, or
/// still starting. Draws nothing when all is well. `agents` is `client.agents()`; ask again
/// after a session was created or listed, since an agent is only known once it was started.
public struct AgentStatus: View {
    let agents: [JSON]
    var retry: (() -> Void)?

    public init(agents: [JSON], retry: (() -> Void)? = nil) {
        self.agents = agents
        self.retry = retry
    }

    public var body: some View {
        VStack(spacing: 6) {
            ForEach(agents.compactMap(AgentProblem.init(agent:))) { problem in
                Notice(text: problem.text, tone: problem.tone, action: problem.tone == .wait ? nil : retry.map { ("Try again", $0) })
            }
        }
    }
}

/// Says that the connection to the daemon is lost and being retried. Draws nothing while
/// connected. `connected` is `client.connected`.
public struct ConnectionStatus: View {
    let connected: Bool
    public init(connected: Bool) { self.connected = connected }

    public var body: some View {
        if !connected { Notice(text: "Connection lost. Reconnecting… What you see may be out of date.") }
    }
}

/// How full the context is, and what the session has cost when the agent says.
public struct UsageView: View {
    let state: SessionState
    @Environment(\.archipelTheme) private var theme
    public init(state: SessionState) { self.state = state }

    public var body: some View {
        let usage = UsageSummary(state: state)
        HStack(spacing: 6) {
            if let percent = usage.percent {
                Capsule().fill(theme.colors.line).frame(width: 48, height: 6)
                    .overlay(alignment: .leading) {
                        Capsule().fill(percent >= 80 ? theme.colors.attention : theme.colors.edge).frame(width: 48 * CGFloat(min(percent, 100)) / 100)
                    }
                    .accessibilityLabel("Context used").accessibilityValue("\(percent) percent")
                Text("\(percent)% of context")
            }
            if let cost = usage.cost { Text(cost) }
        }
        .font(theme.fonts.meta).foregroundStyle(theme.colors.secondary)
        .help([
            usage.used.flatMap { used in usage.size.map { "\(used) of \($0) tokens of context" } },
            usage.turnTokens.map { "\($0) tokens in the last turn" },
        ].compactMap { $0 }.joined(separator: " · "))
    }
}

/// What goes on beside the conversation, kept in view above the composer: the agent's todo
/// list with its progress, and what still runs in the background. Draws nothing without either.
public struct ActivityView: View {
    let state: SessionState
    @State private var open = false
    @Environment(\.archipelTheme) private var theme
    /// `open`: the todo list shown unfolded at first.
    public init(state: SessionState, open: Bool = false) {
        self.state = state
        _open = State(initialValue: open)
    }

    public var body: some View {
        let list = todos(in: state)
        let background = BackgroundWork.all(in: state)
        if list != nil || !background.isEmpty {
            VStack(alignment: .leading, spacing: 6) {
                if let list {
                    let now = list.first { $0.status == "in_progress" }?.content
                    DisclosureGroup(isExpanded: $open) {
                        VStack(alignment: .leading, spacing: 2) {
                            ForEach(Array(list.enumerated()), id: \.offset) { _, todo in
                                HStack(alignment: .firstTextBaseline, spacing: 8) {
                                    PlanMark(status: todo.status)
                                    Text(todo.content).strikethrough(todo.status == "completed")
                                        .fontWeight(todo.status == "in_progress" ? .semibold : .regular)
                                        .foregroundStyle(todo.status == "completed" ? theme.colors.secondary : theme.colors.text)
                                }
                            }
                        }
                        .frame(maxWidth: .infinity, alignment: .leading)
                    } label: {
                        Text("Tasks: \(list.filter { $0.status == "completed" }.count) of \(list.count) done\(now.map { " · \($0)" } ?? "")").lineLimit(1)
                    }
                }
                if !background.isEmpty {
                    HStack(spacing: 6) {
                        Text("Running in the background").foregroundStyle(theme.colors.secondary)
                        ForEach(background) { work in
                            Text(work.label).font(theme.fonts.code).lineLimit(1)
                                .padding(.horizontal, 8).padding(.vertical, 2)
                                .background(theme.colors.sunken, in: RoundedRectangle(cornerRadius: theme.controlRadius))
                                .overlay(RoundedRectangle(cornerRadius: theme.controlRadius).stroke(theme.colors.line))
                                .help(work.kind)
                        }
                        Spacer(minLength: 0)
                    }
                }
            }
            .font(theme.fonts.secondary)
            .padding(.horizontal, 12).padding(.vertical, 8)
            .background(RoundedRectangle(cornerRadius: theme.cardRadius).fill(theme.colors.card))
            .overlay(RoundedRectangle(cornerRadius: theme.cardRadius).stroke(theme.colors.line))
        }
    }
}
