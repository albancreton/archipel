import ArchipelClient
import SwiftUI

/// What the user can do. Leave one out and its control does nothing.
public struct ChatActions {
    /// Answer an approval with one of its options: request id, option id.
    public var approve: (String, String) -> Void = { _, _ in }
    /// Answer a question: request id, and the form's content or nil to skip it.
    public var answer: (String, JSON?) -> Void = { _, _ in }
    /// Send a message, as content blocks: its text, and what the user attached or mentioned.
    /// If it throws, the composer gives everything back.
    public var prompt: (([JSON]) async throws -> Void)?
    public var cancel: () -> Void = {}
    /// Change a setting of the agent, such as the model. With it the chat draws the settings bar.
    public var setOption: ((String, Setting.Value) async throws -> Void)?
    /// Continue on a copy of the session, when another process has this one open. The app
    /// shows the copy once this returns; if it throws, the notice says why.
    public var fork: (() async throws -> Void)?
    public init() {}
}

/// Says that another process has the session open, so messages from here are refused, and
/// offers to continue on a copy. Without `fork` it only says so.
public struct OpenElsewhereNotice: View {
    let holder: OpenElsewhere
    var fork: (() async throws -> Void)?
    @State private var forking = false
    @State private var problem: String?
    @Environment(\.archipelTheme) private var theme

    public init(holder: OpenElsewhere, fork: (() async throws -> Void)? = nil) {
        self.holder = holder
        self.fork = fork
    }

    public var body: some View {
        let who = [holder.pid > 0 ? "pid \(holder.pid)" : nil, holder.status].compactMap { $0 }.joined(separator: ", ")
        HStack(alignment: .center, spacing: 12) {
            VStack(alignment: .leading, spacing: 2) {
                Text("This session is open in another window of the agent\(who.isEmpty ? "" : " (\(who))").").fontWeight(.semibold)
                Text("Messages from here are refused so the two do not overwrite each other. Close it there and send again\(fork == nil ? "." : ", or continue here on a copy.")")
                    .foregroundStyle(theme.colors.secondary)
                if let problem { Text("Could not fork: \(problem)").foregroundStyle(theme.colors.bad) }
            }
            .font(theme.fonts.secondary)
            .fixedSize(horizontal: false, vertical: true)
            Spacer(minLength: 0)
            if let fork {
                Button(forking ? "Forking…" : "Fork and continue here") {
                    forking = true
                    problem = nil
                    Task {
                        do { try await fork() } catch { problem = String(describing: error) }
                        forking = false
                    }
                }
                .archipelButton(primary: true)
                .disabled(forking)
            }
        }
        .padding(theme.cardPadding)
        .background(RoundedRectangle(cornerRadius: theme.cardRadius).fill(theme.colors.attention.opacity(0.1)))
        .overlay(RoundedRectangle(cornerRadius: theme.cardRadius).stroke(theme.colors.attention.opacity(0.7)))
    }
}

/// Views for kinds of item that this package does not know, by target, e.g. `x.acme.checkpoint`.
public typealias ItemViews = [String: (JSON) -> AnyView]

/// The items of one session, in order. A subagent's session is drawn inside its item.
public struct SessionTimeline: View {
    let conversation: Conversation
    let state: SessionState
    var actions = ChatActions()
    var custom: ItemViews = [:]
    /// Which tool calls the user opened or closed, by id. Kept here and not in the call's view:
    /// a call changes rows when it ends (it moves into a group), and must stay as the user left it.
    @State private var chosen: [String: Bool] = [:]
    @Environment(\.archipelTheme) private var theme

    public init(conversation: Conversation, state: SessionState, actions: ChatActions = ChatActions(), custom: ItemViews = [:]) {
        self.conversation = conversation
        self.state = state
        self.actions = actions
        self.custom = custom
    }

    /// One row of the timeline: an item, or finished tool calls that followed one another
    /// together with what came between them.
    enum Row: Hashable, Identifiable {
        case item(ItemRef)
        case group([ItemRef])
        /// A group is known by its first row, so one the user opened stays open while it grows.
        var id: String {
            switch self {
            case .item(let ref): return "\(ref.target):\(ref.id)"
            case .group(let refs): return "group:\(refs[0].target):\(refs[0].id)"
            }
        }
    }

    /// The terminals that a tool call shows: they are not drawn a second time.
    private var inline: Set<String> {
        Set((state.collections["toolCall"] ?? [:]).values.flatMap { tool in
            (tool["content"]?.array ?? []).compactMap { $0["terminalId"]?.string }
        })
    }

    /// Whether a tool call runs. A call still marked as going is only running while the turn
    /// is, or in the background after it.
    func running(_ id: String, _ item: JSON) -> Bool {
        guard toolRunning(item) else { return false }
        guard let turn = state.values["state"] else { return true }
        return turn["state"]?.string != "idle" || (turn["background"]?.array ?? []).contains { $0["toolCallId"]?.string == id }
    }

    /// The timeline's rows. Finished tool calls that follow one another are one group. A thought
    /// between two of them goes in with them, and so does an answered approval that follows
    /// one of them; anything else ends the group, and so does a call that still runs, which
    /// stays in view on its own.
    var rows: [Row] {
        let inline = inline
        var rows: [Row] = []
        var group: [ItemRef] = []
        var calls = 0
        var after: [ItemRef] = [] // what followed the group's last call, until another call takes it in
        func close() {
            if calls > 0 { rows.append(.group(group)) } else { rows += group.map(Row.item) }
            rows += after.map(Row.item)
            (group, calls, after) = ([], 0, [])
        }
        for ref in state.timeline {
            let request = ref.target == SessionState.requestTarget ? state.requests[ref.id] : nil
            let item = request == nil && ref.target != SessionState.requestTarget ? state.item(ref) : nil
            // What draws nothing (a cursor, a terminal its tool call shows) does not end a group.
            if request == nil && item == nil { continue }
            if item != nil, custom[ref.target] == nil, ref.target == "cursor" || (ref.target == "terminal" && inline.contains(ref.id)) { continue }
            let answered = request?.method == "session/request_permission" && request?.outcome != nil
            if ref.target == "toolCall", let item, !running(ref.id, item) {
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

    public var body: some View {
        let inline = inline
        // Lazy: inside a scroll view only the rows on screen are built, so a long session
        // opens as quickly as a short one.
        let rows = rows
        LazyVStack(alignment: .leading, spacing: theme.rowSpacing) {
            ForEach(rows) { row in
                switch row {
                case .item(let ref):
                    // A turn starts at the user's message: four times the rows' spacing above
                    // and below it, except above the first row.
                    let apart = ref.target == "userMessage" ? 3 * theme.rowSpacing : 0
                    self.row(ref, inline: inline)
                        .padding(.top, row.id == rows.first?.id ? 0 : apart).padding(.bottom, apart)
                case .group(let refs):
                    ToolGroupView(calls: refs.filter { $0.target == "toolCall" }.compactMap { state.item($0) }) {
                        ForEach(refs, id: \.self) { self.row($0, inline: inline) }
                    }
                }
            }
        }
    }

    @ViewBuilder
    private func row(_ ref: ItemRef, inline: Set<String>) -> some View {
        if ref.target == SessionState.requestTarget {
            if let request = state.requests[ref.id] {
                if request.method == "session/request_permission" {
                    ApprovalView(request: request) { actions.approve(ref.id, $0) }
                } else {
                    QuestionView(request: request) { actions.answer(ref.id, $0) }
                }
            }
        } else if let item = state.item(ref) {
            if let view = custom[ref.target] {
                view(item)
            } else {
                switch ref.target {
                case "userMessage": UserMessageView(item: item)
                case "agentMessage": AssistantMessageView(item: item)
                case "agentThought": ThoughtView(item: item)
                case "toolCall": ToolCallView(item: item, running: running(ref.id, item), choice: Binding(get: { chosen[ref.id] }, set: { chosen[ref.id] = $0 })) { state.collections["terminal"]?[$0] }
                case "terminal": if !inline.contains(ref.id) { TerminalView(item: item) }
                case "plan": PlanView(item: item)
                case "sessionMessage": SessionMessageView(item: item)
                case "compaction": CompactionView(item: item)
                case "subagent":
                    SubagentView(item: item) {
                        if let child = conversation.sessions[ref.id] {
                            // AnyView: the view contains itself, which Swift cannot express as one type.
                            AnyView(SessionTimeline(conversation: conversation, state: child, actions: actions, custom: custom))
                        }
                    }
                // A cursor marks a place in the history; it is not content.
                case "cursor": EmptyView()
                default: FallbackView(kind: ref.target, item: item)
                }
            }
        }
    }
}

extension ChatActions {
    /// Every action, on a session of the client SDK: answers, prompts, cancel and settings go to
    /// it. `fork`, when given, receives the copy made when another process has the session open.
    @MainActor
    public init(session: ArchipelSession, fork: ((ArchipelSession) -> Void)? = nil) {
        self.init()
        approve = { session.approve($0, option: $1) }
        answer = { id, content in
            session.answer(id, result: content.map { ["action": "accept", "content": $0] } ?? ["action": "decline"])
        }
        prompt = { try await session.prompt($0) }
        cancel = { session.cancel() }
        setOption = { id, value in
            switch value {
            case .choice(let choice): try await session.setConfigOption(id, value: choice)
            case .on(let on): try await session.setConfigOption(id, on: on)
            }
        }
        if let fork { self.fork = { fork(try await session.fork()) } }
    }
}
