import ArchipelChatCore
import ArchipelClient
import SwiftUI
import UniformTypeIdentifiers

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
