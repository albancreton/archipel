import ArchipelChatCore
import ArchipelClient
import SwiftUI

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

/// What a row's view is given about its item.
public struct TimelineItem {
    public let ref: ItemRef
    public let item: JSON
    /// When it was said and with which model; nil from a daemon older than 0.5.
    public let stamp: Stamp?
    /// For a tool call: whether it runs.
    public let running: Bool
    /// The session it is in.
    public let state: SessionState
}

/// The rows an app draws itself, in place of the kit's or for kinds the kit does not know.
/// This is how an app changes how a row looks: with a view of its own, not with a setting here.
///
///     SessionTimeline(conversation: conversation, state: state, views: TimelineViews()
///         .item("x.acme.checkpoint") { CheckpointView(item: $0.item) }
///         .item("agentMessage") { MyAnswer(item: $0.item, stamp: $0.stamp) })
public struct TimelineViews {
    /// By kind of item (`userMessage`, `toolCall`, `x.acme.checkpoint`…).
    public var items: [String: (TimelineItem) -> AnyView] = [:]
    /// An approval: the request, its id, and what to call with the option the user chose.
    public var approval: ((Request, String, @escaping (String) -> Void) -> AnyView)?
    /// A question: the request, its id, and what to call with the form's content, or nil to skip it.
    public var question: ((Request, String, @escaping (JSON?) -> Void) -> AnyView)?
    /// Finished tool calls that followed one another: the calls, and their rows already drawn.
    public var group: (([JSON], AnyView) -> AnyView)?

    public init() {}

    /// The same, with `view` for items of one kind.
    public func item<Row: View>(_ kind: String, @ViewBuilder _ view: @escaping (TimelineItem) -> Row) -> TimelineViews {
        var views = self
        views.items[kind] = { AnyView(view($0)) }
        return views
    }

    public func approval<Row: View>(@ViewBuilder _ view: @escaping (Request, String, @escaping (String) -> Void) -> Row) -> TimelineViews {
        var views = self
        views.approval = { AnyView(view($0, $1, $2)) }
        return views
    }

    public func question<Row: View>(@ViewBuilder _ view: @escaping (Request, String, @escaping (JSON?) -> Void) -> Row) -> TimelineViews {
        var views = self
        views.question = { AnyView(view($0, $1, $2)) }
        return views
    }

    public func group<Row: View>(@ViewBuilder _ view: @escaping ([JSON], AnyView) -> Row) -> TimelineViews {
        var views = self
        views.group = { AnyView(view($0, $1)) }
        return views
    }
}

/// The items of one session, in order. A subagent's session is drawn inside its item.
public struct SessionTimeline: View {
    let conversation: Conversation
    let state: SessionState
    var actions = ChatActions()
    var views = TimelineViews()
    /// Which tool calls the user opened or closed, by id. Kept here and not in the call's view:
    /// a call changes rows when it ends (it moves into a group), and must stay as the user left it.
    @State private var chosen: [String: Bool] = [:]
    @Environment(\.archipelTheme) private var theme

    public init(conversation: Conversation, state: SessionState, actions: ChatActions = ChatActions(), views: TimelineViews = TimelineViews()) {
        self.conversation = conversation
        self.state = state
        self.actions = actions
        self.views = views
    }

    public var body: some View {
        let inline = state.inlineTerminals
        // Lazy: inside a scroll view only the rows on screen are built, so a long session
        // opens as quickly as a short one.
        let rows = state.timelineRows(drawn: Set(views.items.keys))
        // The rows of the end are not lazy. A lazy stack only guesses the height of the rows it has not built,
        // and a scroll view that opens at its bottom (a chat) stands on that guess: when the guess moves it can
        // be left showing a place where no row was built, empty until the user scrolls. With the end built for
        // good, the bottom of the timeline is where its last rows really are.
        let end = Self.end(of: rows)
        VStack(alignment: .leading, spacing: theme.rowSpacing) {
            if end > 0 {
                LazyVStack(alignment: .leading, spacing: theme.rowSpacing) {
                    ForEach(rows[..<end]) { row in self.view(row, first: rows.first?.id, inline: inline) }
                }
            }
            ForEach(rows[end...]) { row in self.view(row, first: rows.first?.id, inline: inline) }
        }
    }

    /// Where the rows that are always built start: at the user's message before the last one, and no fewer than
    /// twelve rows nor more than sixty.
    static func end(of rows: [TimelineRow]) -> Int {
        var asked = 0
        var start = max(0, rows.count - 12)
        for index in rows.indices.reversed() {
            if case .item(let ref) = rows[index], ref.target == "userMessage" {
                asked += 1
                if asked == 2 { start = min(start, index); break }
            }
        }
        if asked < 2 { start = 0 }
        return max(start, rows.count - 60, 0)
    }

    @ViewBuilder
    private func view(_ row: TimelineRow, first: String?, inline: Set<String>) -> some View {
        switch row {
        case .item(let ref):
            // A turn starts at the user's message: four times the rows' spacing above
            // and below it, except above the first row.
            let apart = ref.target == "userMessage" ? 3 * theme.rowSpacing : 0
            self.row(ref, inline: inline)
                .padding(.top, row.id == first ? 0 : apart).padding(.bottom, apart)
        case .group(let refs):
            let calls = refs.filter { $0.target == "toolCall" }.compactMap { state.item($0) }
            if let group = views.group {
                group(calls, AnyView(ForEach(refs, id: \.self) { self.row($0, inline: inline) }))
            } else {
                ToolGroupView(calls: calls) {
                    ForEach(refs, id: \.self) { self.row($0, inline: inline) }
                }
            }
        }
    }

    @ViewBuilder
    private func row(_ ref: ItemRef, inline: Set<String>) -> some View {
        if ref.target == SessionState.requestTarget {
            if let request = state.requests[ref.id] {
                if request.method == "session/request_permission" {
                    if let approval = views.approval {
                        approval(request, ref.id) { actions.approve(ref.id, $0) }
                    } else {
                        ApprovalView(request: request) { actions.approve(ref.id, $0) }
                    }
                } else if let question = views.question {
                    question(request, ref.id) { actions.answer(ref.id, $0) }
                } else {
                    QuestionView(request: request) { actions.answer(ref.id, $0) }
                }
            }
        } else if let item = state.item(ref) {
            if let view = views.items[ref.target] {
                view(TimelineItem(ref: ref, item: item, stamp: state.stamp(of: ref), running: state.runs(toolCall: ref.id, item), state: state))
            } else {
                switch ref.target {
                case "userMessage": UserMessageView(item: item)
                case "agentMessage": AssistantMessageView(item: item)
                case "agentThought": ThoughtView(item: item)
                case "toolCall": ToolCallView(item: item, running: state.runs(toolCall: ref.id, item), choice: Binding(get: { chosen[ref.id] }, set: { chosen[ref.id] = $0 })) { state.collections["terminal"]?[$0] }
                case "terminal": if !inline.contains(ref.id) { TerminalView(item: item) }
                case "plan": PlanView(item: item)
                case "sessionMessage": SessionMessageView(item: item)
                case "compaction": CompactionView(item: item)
                case "subagent":
                    SubagentView(item: item) {
                        if let child = conversation.sessions[ref.id] {
                            // AnyView: the view contains itself, which Swift cannot express as one type.
                            AnyView(SessionTimeline(conversation: conversation, state: child, actions: actions, views: views))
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
