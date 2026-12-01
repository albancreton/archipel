import ArchipelClient
import SwiftUI
import UniformTypeIdentifiers

/// A slash command the agent offers (`state.values["availableCommands"]`).
public struct Command: Identifiable, Equatable {
    public var name: String
    public var description: String?
    /// What to type after the command, when the agent says.
    public var hint: String?
    public var id: String { name }

    /// The commands for what was typed after `/`: those whose name starts with it first, then
    /// those that contain it.
    public static func matching(_ query: String, in commands: [Command]) -> [Command] {
        let wanted = query.lowercased()
        let starts = commands.filter { $0.name.lowercased().hasPrefix(wanted) }
        return starts + commands.filter { !$0.name.lowercased().hasPrefix(wanted) && $0.name.lowercased().contains(wanted) }
    }

    /// Reads the agent's `availableCommands`.
    public static func all(from availableCommands: JSON?) -> [Command] {
        (availableCommands?.array ?? []).compactMap { entry in
            guard let name = entry["name"]?.string else { return nil }
            return Command(name: name, description: entry["description"]?.string, hint: entry.at("input.hint")?.string)
        }
    }
}

/// Something the user can mention with `@`: a file, usually. The app supplies them.
public struct Mention: Identifiable, Equatable, Sendable {
    /// Where it is, such as `file:///work/app/src/main.ts`. Sent to the agent as a link.
    public var uri: String
    /// What is written into the text after `@`, such as `src/main.ts`. No spaces.
    public var name: String
    /// A second line in the menu.
    public var detail: String?
    public var id: String { uri }

    public init(uri: String, name: String, detail: String? = nil) {
        self.uri = uri
        self.name = name
        self.detail = detail
    }
}

/// A file the user attached.
public struct Attachment: Identifiable, Equatable {
    public let id = UUID()
    public var name: String
    public var mimeType: String
    public var data: Data

    public init(name: String, mimeType: String, data: Data) {
        self.name = name
        self.mimeType = mimeType
        self.data = data
    }

    var isImage: Bool { mimeType.hasPrefix("image/") }
}

/// What the agent takes in a message besides text.
public struct Accepts: Equatable {
    /// Pictures.
    public var image = false
    /// Other files, sent with their content.
    public var files = false

    public init(image: Bool = false, files: Bool = false) {
        self.image = image
        self.files = files
    }

    /// From one entry of `client.agents()`. Nothing until the agent has started.
    public init(agent: JSON?) {
        image = agent?.at("capabilities.session.prompt.image") != nil
        files = agent?.at("capabilities.session.prompt.embeddedContext") != nil
    }
}

/// The command the user is typing: the draft is `/` and a name with nothing after it yet.
public func commandQuery(_ draft: String) -> String? {
    guard draft.hasPrefix("/") else { return nil }
    let name = draft.dropFirst()
    return name.contains(where: { $0.isWhitespace || $0 == "/" }) ? nil : String(name)
}

/// The mention the user is typing at the end of the draft: `@` at the start of a word, and
/// what follows it. (A SwiftUI text field does not say where the caret is, so only the end counts.)
public func mentionQuery(_ draft: String) -> (start: String.Index, query: String)? {
    guard let at = draft.lastIndex(of: "@") else { return nil }
    let query = draft[draft.index(after: at)...]
    if query.contains(where: \.isWhitespace) { return nil }
    if at > draft.startIndex, !draft[draft.index(before: at)].isWhitespace { return nil }
    return (at, String(query))
}

/// What goes to the agent, as content blocks: the text, a `resource_link` for each mention
/// whose `@name` is still in the text, an `image` for each picture and a `resource` with its
/// content for each other file.
public func promptContent(_ text: String, attachments: [Attachment] = [], mentions: [Mention] = []) -> [JSON] {
    var blocks: [JSON] = text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty ? [] : [["type": "text", "text": .string(text)]]
    let words = Set(text.split(whereSeparator: \.isWhitespace).map(String.init))
    var linked = Set<String>()
    for mention in mentions where words.contains("@" + mention.name) && linked.insert(mention.uri).inserted {
        blocks.append(["type": "resource_link", "uri": .string(mention.uri), "name": .string(mention.name)])
    }
    for file in attachments {
        if file.isImage {
            blocks.append(["type": "image", "mimeType": .string(file.mimeType), "data": .string(file.data.base64EncodedString())])
        } else {
            let uri = "file:///" + (file.name.addingPercentEncoding(withAllowedCharacters: .urlPathAllowed.subtracting(.init(charactersIn: "/"))) ?? file.name)
            let textual = file.mimeType.hasPrefix("text/") || ["json", "xml", "javascript", "typescript", "yaml", "toml", "x-sh"].contains { file.mimeType.contains($0) }
            let resource: JSON = if textual, let text = String(data: file.data, encoding: .utf8) {
                ["uri": .string(uri), "mimeType": .string(file.mimeType), "text": .string(text)]
            } else {
                ["uri": .string(uri), "mimeType": .string(file.mimeType), "blob": .string(file.data.base64EncodedString())]
            }
            blocks.append(["type": "resource", "resource": resource])
        }
    }
    return blocks
}

/// What a composer holds and does, apart from how it is drawn: the draft, what is attached and
/// mentioned, the `/` and `@` suggestions, and sending. The kit's parts (`ComposerField`,
/// `SuggestionMenu`, `AttachmentChips`, `.composerDrops(_:)`) share one; an app can build its own
/// composer around them, or read and change the model from its own views (a Send button calls
/// `submit()`).
@MainActor @Observable
public final class ComposerModel {
    /// One row of the suggestion menu: a command after `/`, or a file after `@`.
    public struct Suggestion: Identifiable, Equatable {
        public enum Kind: Equatable {
            case command(Command)
            case mention(Mention)
        }
        public var kind: Kind
        public var label: String
        public var detail: String?
        public var id: String {
            switch kind {
            case .command(let command): "/" + command.name
            case .mention(let mention): "@" + mention.uri
            }
        }
    }

    public var draft: String {
        didSet {
            if draft != oldValue {
                closed = false
                chosen = 0
            }
        }
    }
    public var attached: [Attachment] = []
    public var mentioned: [Mention] = []
    /// Why the last attachment or message did not go, for the user.
    public var problem: String?
    /// The row of the suggestion menu that Return or Tab takes.
    public var chosen = 0
    /// True while the file dialog is open (`.composerDrops(_:)` shows it).
    public var picking = false

    /// Sends the message. If it throws, the model gives everything back.
    public var send: ([JSON]) async throws -> Void
    /// The agent's slash commands.
    public var commands: [Command]
    /// Finds what the user may mention, for what they typed after `@`. Without it `@` is only a character.
    public var mentions: ((String) async -> [Mention])?
    /// What the agent takes besides text.
    public var accepts: Accepts
    /// The largest file that can be attached, in bytes.
    public var maxBytes: Int

    /// Escape closed the menu; typing opens it again.
    private var closed = false
    /// The files found for the `@` being typed.
    private var found: [Mention] = []

    public init(
        send: @escaping ([JSON]) async throws -> Void = { _ in }, commands: [Command] = [],
        mentions: ((String) async -> [Mention])? = nil, accepts: Accepts = Accepts(), maxBytes: Int = 5_000_000, text: String = ""
    ) {
        self.draft = text
        self.send = send
        self.commands = commands
        self.mentions = mentions
        self.accepts = accepts
        self.maxBytes = maxBytes
    }

    /// True when the agent takes pictures or files.
    public var canAttach: Bool { accepts.image || accepts.files }

    /// The suggestion menu for the draft: commands after `/`, files after `@`, at most 8.
    public var suggestions: [Suggestion] {
        if closed { return [] }
        if let query = commandQuery(draft) {
            return Command.matching(query, in: commands).prefix(8).map { command in
                Suggestion(kind: .command(command), label: "/" + command.name,
                           detail: [command.hint, command.description].compactMap { $0 }.joined(separator: " · "))
            }
        }
        if mentions != nil, mentionQuery(draft) != nil {
            return found.prefix(8).map { Suggestion(kind: .mention($0), label: "@" + $0.name, detail: $0.detail) }
        }
        return []
    }

    /// The row Return or Tab takes, kept inside the menu.
    public var chosenIndex: Int { min(chosen, max(suggestions.count - 1, 0)) }

    /// Puts a suggestion in the draft.
    public func pick(_ suggestion: Suggestion) {
        switch suggestion.kind {
        case .command(let command):
            draft = "/\(command.name) "
        case .mention(let mention):
            guard let typing = mentionQuery(draft) else { return }
            mentioned.append(mention)
            draft = draft[..<typing.start] + "@\(mention.name) "
        }
    }

    /// Takes the chosen suggestion, if the menu is open.
    @discardableResult
    public func pickChosen() -> Bool {
        let menu = suggestions
        guard !menu.isEmpty else { return false }
        pick(menu[chosenIndex])
        return true
    }

    /// Moves the chosen row; false when there is no menu.
    @discardableResult
    public func moveChoice(_ by: Int) -> Bool {
        let count = suggestions.count
        guard count > 0 else { return false }
        chosen = (min(chosen, count - 1) + by + count) % count
        return true
    }

    /// Closes the menu until the draft changes; false when there was none.
    @discardableResult
    public func closeMenu() -> Bool {
        guard !suggestions.isEmpty else { return false }
        closed = true
        return true
    }

    /// Looks for the files to mention for the `@` being typed (`ComposerField` runs it as the draft changes).
    public func findMentions() async {
        guard let mentions, let query = mentionQuery(draft)?.query else { return found = [] }
        let list = await mentions(query)
        if !Task.isCancelled { found = list }
    }

    /// Return: takes the chosen suggestion if the menu is open, else sends.
    public func submitOrPick() {
        if !pickChosen() { submit() }
    }

    /// Reads files into attachments, or says in `problem` why one cannot be.
    public func attach(_ urls: [URL]) {
        problem = nil
        for url in urls {
            let scoped = url.startAccessingSecurityScopedResource()
            defer { if scoped { url.stopAccessingSecurityScopedResource() } }
            let type = UTType(filenameExtension: url.pathExtension)
            let mimeType = type?.preferredMIMEType ?? (type?.conforms(to: .text) == true ? "text/plain" : "application/octet-stream")
            let image = mimeType.hasPrefix("image/")
            guard image ? accepts.image : accepts.files else {
                problem = "\(url.lastPathComponent): the agent does not take \(image ? "pictures" : "files")"
                continue
            }
            guard let data = try? Data(contentsOf: url) else {
                problem = "\(url.lastPathComponent): could not be read"
                continue
            }
            guard data.count <= maxBytes else {
                problem = "\(url.lastPathComponent): larger than \(maxBytes / 1_000_000) MB"
                continue
            }
            attached.append(Attachment(name: url.lastPathComponent, mimeType: mimeType, data: data))
        }
    }

    public func detach(_ file: Attachment) {
        attached.removeAll { $0.id == file.id }
    }

    /// Sends the draft, what is attached and what is mentioned, and empties the composer. A
    /// refused message goes back, unless the user has typed since.
    public func submit() {
        let text = draft, files = attached, links = mentioned
        let content = promptContent(text, attachments: files, mentions: links)
        guard !content.isEmpty else { return }
        draft = ""
        attached = []
        mentioned = []
        problem = nil
        let send = send
        Task {
            do {
                try await send(content)
            } catch {
                if draft.isEmpty { draft = text }
                if attached.isEmpty { attached = files }
                if mentioned.isEmpty { mentioned = links }
                // The open-elsewhere notice already says it when the session is open elsewhere.
                if (error as? RPCError)?.openElsewhere != true { problem = "Not sent: \(describe(error))" }
            }
        }
    }
}

/// The text field of a composer: Return sends (or takes the chosen suggestion), arrows, Tab and
/// Escape work the suggestion menu, and the files to mention are looked for as the user types.
public struct ComposerField: View {
    @Bindable var model: ComposerModel
    var placeholder: String
    var lines: ClosedRange<Int>

    public init(model: ComposerModel, placeholder: String = "Message the agent…", lines: ClosedRange<Int> = 1...6) {
        self.model = model
        self.placeholder = placeholder
        self.lines = lines
    }

    public var body: some View {
        TextField(placeholder, text: $model.draft, axis: .vertical)
            .lineLimit(lines)
            .onSubmit { model.submitOrPick() }
            .onKeyPress(.downArrow) { model.moveChoice(1) ? .handled : .ignored }
            .onKeyPress(.upArrow) { model.moveChoice(-1) ? .handled : .ignored }
            .onKeyPress(.tab) { model.pickChosen() ? .handled : .ignored }
            .onKeyPress(.escape) { model.closeMenu() ? .handled : .ignored }
            .task(id: model.mentions == nil ? nil : mentionQuery(model.draft)?.query) { await model.findMentions() }
    }
}

/// The `/` command or `@` file suggestions for the draft; nothing when there are none.
public struct SuggestionMenu: View {
    var model: ComposerModel
    @Environment(\.archipelTheme) private var theme

    public init(model: ComposerModel) { self.model = model }

    public var body: some View {
        let menu = model.suggestions
        let at = model.chosenIndex
        if !menu.isEmpty {
            VStack(alignment: .leading, spacing: 0) {
                ForEach(Array(menu.enumerated()), id: \.element.id) { index, entry in
                    Button { model.pick(entry) } label: {
                        HStack(alignment: .firstTextBaseline, spacing: 10) {
                            Text(entry.label).font(theme.fonts.mono)
                            // On the chosen row the detail takes the text colour, to stay readable on its fill.
                            Text(entry.detail ?? "").font(theme.fonts.meta).foregroundStyle(index == at ? theme.colors.text : theme.colors.secondary).lineLimit(1)
                            Spacer(minLength: 0)
                        }
                        .padding(.horizontal, 8).padding(.vertical, 4)
                        .background(index == at ? theme.colors.accent.opacity(0.22) : .clear, in: RoundedRectangle(cornerRadius: theme.controlRadius))
                        .contentShape(Rectangle())
                    }
                    .buttonStyle(.plain)
                }
            }
            .padding(4)
            .background(RoundedRectangle(cornerRadius: theme.cardRadius).fill(theme.drawsControls ? theme.colors.raised : .clear))
            .overlay(RoundedRectangle(cornerRadius: theme.cardRadius).stroke(theme.drawsControls ? theme.colors.edge : theme.colors.line))
        }
    }
}

/// What is attached, each with a button to take it off; nothing when there is none.
public struct AttachmentChips: View {
    var model: ComposerModel
    @Environment(\.archipelTheme) private var theme

    public init(model: ComposerModel) { self.model = model }

    public var body: some View {
        if !model.attached.isEmpty {
            HStack(spacing: 6) {
                ForEach(model.attached) { file in
                    HStack(spacing: 4) {
                        Image(systemName: file.isImage ? "photo" : "doc")
                        Text(file.name).lineLimit(1)
                        Button { model.detach(file) } label: { Image(systemName: "xmark") }
                            .buttonStyle(.plain).accessibilityLabel("Remove \(file.name)")
                    }
                    .font(theme.fonts.meta)
                    .padding(.horizontal, 8).padding(.vertical, 3)
                    .background(theme.colors.raised, in: RoundedRectangle(cornerRadius: theme.controlRadius))
                }
            }
        }
    }
}

extension View {
    /// The file dialog (open while `model.picking`) and drops of files, both attached to `model`
    /// when the agent takes them.
    public func composerDrops(_ model: ComposerModel) -> some View {
        modifier(ComposerDrops(model: model))
    }
}

private struct ComposerDrops: ViewModifier {
    @Bindable var model: ComposerModel
    func body(content: Content) -> some View {
        content
            .fileImporter(isPresented: $model.picking, allowedContentTypes: model.accepts.files ? [.item] : [.image], allowsMultipleSelection: true) { result in
                if case .success(let urls) = result { model.attach(urls) }
            }
            .dropDestination(for: URL.self) { urls, _ in
                guard model.canAttach else { return false }
                model.attach(urls)
                return true
            }
    }
}

/// Where the user types: text, attachments, the agent's commands after `/`, and files after `@`.
/// The kit's own arrangement of the parts above, with Attach, Send and Stop buttons.
public struct Composer: View {
    let running: Bool
    var cancel: () -> Void
    @State private var model: ComposerModel
    // Kept to hand to the model when the chat gives new ones.
    let commands: [Command]
    let accepts: Accepts
    @Environment(\.archipelTheme) private var theme

    public init(
        running: Bool, send: @escaping ([JSON]) async throws -> Void, cancel: @escaping () -> Void = {}, commands: [Command] = [],
        mentions: ((String) async -> [Mention])? = nil, accepts: Accepts = Accepts(), maxBytes: Int = 5_000_000,
        text: String = ""
    ) {
        // `text`: what the field holds at first, such as a draft the app kept.
        _model = State(initialValue: ComposerModel(send: send, commands: commands, mentions: mentions, accepts: accepts, maxBytes: maxBytes, text: text))
        self.running = running
        self.cancel = cancel
        self.commands = commands
        self.accepts = accepts
    }

    public var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            SuggestionMenu(model: model)
            AttachmentChips(model: model)
            if let problem = model.problem { Text(problem).font(theme.fonts.secondary).foregroundStyle(theme.colors.bad) }
            HStack(alignment: .bottom) {
                ComposerField(model: model, placeholder: running ? "Add to the running turn…" : "Message the agent…")
                    .archipelField()
                if model.canAttach {
                    Button("Attach") { model.picking = true }.archipelButton()
                }
                Button("Send") { model.submit() }.archipelButton(primary: true)
                if running { Button("Stop", action: cancel).archipelButton() }
            }
        }
        .composerDrops(model)
        .onChange(of: commands) { model.commands = commands }
        .onChange(of: accepts) { model.accepts = accepts }
    }
}
