import ArchipelChatCore
import SwiftUI

/// The agent's Markdown, drawn block by block.
public struct MarkdownText: View {
    let text: String
    @Environment(\.archipelTheme) private var theme
    @Environment(\.textColumn) private var column

    public init(_ text: String) { self.text = text }

    public var body: some View {
        let blocks = markdownBlocks(text)
        VStack(alignment: .leading, spacing: theme.blockSpacing) {
            ForEach(Array(blocks.enumerated()), id: \.offset) { index, block in
                // Prose keeps to the column it is given; code and tables take the whole width.
                view(block).frame(maxWidth: wide(block) ? .infinity : column ?? .infinity, alignment: .leading)
                    .padding(.top, apart(blocks, index, from: -1)).padding(.bottom, apart(blocks, index, from: 1))
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .textSelection(.enabled)
    }

    /// The room a table, a rule or a list keeps from the block before it (`from: -1`) or after it (`1`), over the
    /// blocks' spacing. A list is its items together, and two such neighbours keep it once: the later one's.
    private func apart(_ blocks: [MarkdownBlock], _ index: Int, from side: Int) -> CGFloat {
        guard theme.blockPadding > 0, blocks.indices.contains(index + side), stands(blocks[index]) else { return 0 }
        let other = blocks[index + side]
        if item(blocks[index]), item(other) { return 0 }
        if side > 0, stands(other) { return 0 }
        return theme.blockPadding
    }

    private func item(_ block: MarkdownBlock) -> Bool {
        if case .listItem = block { return true }
        return false
    }

    private func stands(_ block: MarkdownBlock) -> Bool {
        switch block {
        case .table, .rule, .listItem: return true
        default: return false
        }
    }

    private func wide(_ block: MarkdownBlock) -> Bool {
        switch block {
        case .code, .table: return true
        default: return false
        }
    }

    @ViewBuilder
    private func view(_ block: MarkdownBlock) -> some View {
        switch block {
        case .paragraph(let text):
            Text(text)
        case .heading(let level, let text):
            // Chat text is not a document: its headings stay close to the text's size.
            Text(text).font(level <= 1 ? theme.fonts.headingLarge : theme.fonts.heading).fontWeight(.semibold).padding(.top, 2)
        case .code(let code, _):
            // Long lines wrap, as in the kit's other code blocks.
            CodeBlock(text: code)
        case .listItem(let text, let marker, let depth):
            HStack(alignment: .firstTextBaseline, spacing: 6) {
                Text(marker).foregroundStyle(theme.colors.secondary).monospacedDigit()
                Text(text)
            }
            .padding(.leading, CGFloat(depth - 1) * 16)
        case .quote(let text):
            Text(text).foregroundStyle(theme.colors.secondary).padding(.leading, 12)
                .overlay(alignment: .leading) { Rectangle().fill(theme.colors.edge).frame(width: 3) }
        case .table(let rows):
            Grid(alignment: .leading, horizontalSpacing: 14, verticalSpacing: 4) {
                ForEach(Array(rows.enumerated()), id: \.offset) { index, row in
                    GridRow {
                        ForEach(Array(row.enumerated()), id: \.offset) { _, cell in
                            Text(cell).fontWeight(index == 0 ? .semibold : .regular)
                        }
                    }
                    if index == 0 { Divider() }
                }
            }
        case .rule:
            Divider()
        }
    }
}

private struct TextColumnKey: EnvironmentKey {
    static let defaultValue: CGFloat? = nil
}

extension EnvironmentValues {
    /// How wide the prose of the agent's text gets, when it is held to a column: an answer's
    /// is, a thought's is not. An app's own renderer of the agent's text may read it.
    public var textColumn: CGFloat? {
        get { self[TextColumnKey.self] }
        set { self[TextColumnKey.self] = newValue }
    }
}

private struct AgentTextKey: EnvironmentKey {
    static let defaultValue: @MainActor (String) -> AnyView = { AnyView(MarkdownText($0)) }
}

extension EnvironmentValues {
    /// How the agent's text is drawn. The default is `MarkdownText`.
    public var agentText: @MainActor (String) -> AnyView {
        get { self[AgentTextKey.self] }
        set { self[AgentTextKey.self] = newValue }
    }
}

extension View {
    /// Draws the agent's text with another view: one with code highlighting, say, or
    /// `{ AnyView(Text($0)) }` for the text as written.
    public func agentText(_ render: @escaping @MainActor (String) -> AnyView) -> some View {
        environment(\.agentText, render)
    }
}
