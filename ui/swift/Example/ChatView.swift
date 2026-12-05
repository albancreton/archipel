import ArchipelClient
import ArchipelUI
import SwiftUI

// A whole chat assembled from the kit's parts: a title bar, the timeline, the activity, the
// settings bar and the composer. It is an example, not part of the kit: an app copies it, or
// builds its own layout from the same parts. The catalogue, the demo and the tests use it.

/// The session's title, turn state and context use.
public struct StatusBar: View {
    let state: SessionState
    @Environment(\.archipelTheme) private var theme
    public init(state: SessionState) { self.state = state }
    public var body: some View {
        HStack {
            Text(state.values["sessionInfo"]?["title"]?.string ?? "New session").font(theme.fonts.title).lineLimit(1)
            Spacer()
            UsageView(state: state)
            if let turn = state.values["state"]?["state"]?.string { Badge(text: turn) }
        }
    }
}

/// A simple chat: status, the items, and a composer. Assemble your own from the parts if it does not fit.
public struct ChatView: View {
    let conversation: Conversation
    var sessionId: String?
    var actions = ChatActions()
    var views: TimelineViews = TimelineViews()
    /// Set while another process has the session open: the chat says so and offers `actions.fork`.
    var openElsewhere: OpenElsewhere?
    /// Something the daemon reported outside any request, such as a log it cannot write.
    var error: String?
    /// Finds files to mention for what the user typed after `@`. See `Composer`.
    var mentions: ((String) async -> [Mention])?
    /// What the agent takes besides text (`Accepts(agent:)` of its entry in `client.agents()`).
    var accepts = Accepts()
    @Environment(\.archipelTheme) private var theme

    public init(
        conversation: Conversation, sessionId: String? = nil, actions: ChatActions = ChatActions(), views: TimelineViews = TimelineViews(),
        openElsewhere: OpenElsewhere? = nil, error: String? = nil, mentions: ((String) async -> [Mention])? = nil,
        accepts: Accepts = Accepts()
    ) {
        self.conversation = conversation
        self.sessionId = sessionId
        self.actions = actions
        self.views = views
        self.openElsewhere = openElsewhere
        self.error = error
        self.mentions = mentions
        self.accepts = accepts
    }

    public var body: some View {
        if let state = (sessionId ?? conversation.rootId).flatMap({ conversation.sessions[$0] }) {
            let running = (state.values["state"]?["state"]?.string).map { $0 != "idle" } ?? false
            // Every part keeps to the chat's width, in the middle of a wider window.
            let area = ChatArea(width: theme.chatWidth)
            VStack(spacing: 0) {
                StatusBar(state: state).padding(12).modifier(area)
                Rectangle().fill(theme.colors.line).frame(height: 1)
                ScrollView {
                    SessionTimeline(conversation: conversation, state: state, actions: actions, views: views).padding(12).modifier(area)
                }
                .defaultScrollAnchor(.bottom)
                ActivityView(state: state).padding([.horizontal, .bottom], 12).modifier(area)
                if let openElsewhere {
                    OpenElsewhereNotice(holder: openElsewhere, fork: actions.fork).padding([.horizontal, .bottom], 12).modifier(area)
                }
                if let error {
                    Text(error).font(theme.fonts.secondary).foregroundStyle(theme.colors.bad)
                        .frame(maxWidth: .infinity, alignment: .leading).padding([.horizontal, .bottom], 12).modifier(area)
                }
                if let setOption = actions.setOption {
                    SettingsBar(settings: Setting.all(from: state.values["configOptions"]), change: setOption)
                        .padding([.horizontal, .bottom], 12).modifier(area)
                }
                if let prompt = actions.prompt {
                    Rectangle().fill(theme.colors.line).frame(height: 1)
                    Composer(
                        running: running, send: prompt, cancel: actions.cancel,
                        commands: Command.all(from: state.values["availableCommands"]), mentions: mentions, accepts: accepts)
                        .padding(12).modifier(area)
                }
            }
            .background(theme.colors.background ?? .clear)
            .foregroundStyle(theme.colors.text)
        } else {
            Text("No session").foregroundStyle(theme.colors.secondary)
        }
    }
}

/// A chat on a session of the client SDK: it draws again after every change, and its controls
/// act on the session. Give `onFork` to offer the fork when another process has the session
/// open: it receives the copy to show.
public struct LiveChatView: View {
    let session: ArchipelSession
    var views: TimelineViews = TimelineViews()
    var onFork: ((ArchipelSession) -> Void)?
    var mentions: ((String) async -> [Mention])?
    var accepts: Accepts

    public init(
        session: ArchipelSession, views: TimelineViews = TimelineViews(), mentions: ((String) async -> [Mention])? = nil, accepts: Accepts = Accepts(),
        onFork: ((ArchipelSession) -> Void)? = nil
    ) {
        self.session = session
        self.views = views
        self.mentions = mentions
        self.accepts = accepts
        self.onFork = onFork
    }

    public var body: some View {
        let actions = ChatActions(session: session, fork: onFork)
        return ChatView(
            conversation: session.conversation, sessionId: session.id, actions: actions, views: views,
            openElsewhere: session.openElsewhere, error: session.error?.message, mentions: mentions, accepts: accepts)
    }
}

/// Holds a part of the chat to the chat's width, in the middle of what is wider.
private struct ChatArea: ViewModifier {
    let width: CGFloat
    func body(content: Content) -> some View {
        content.frame(maxWidth: width).frame(maxWidth: .infinity)
    }
}
