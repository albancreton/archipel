import ArchipelChatCore
import ArchipelClient
import SwiftUI

/// A diff: per file, how much changed and the changed lines with their numbers. Long unchanged
/// parts are folded. A patch this cannot read is shown as it is.
public struct DiffView: View {
    let block: JSON
    @Environment(\.archipelTheme) private var theme
    public init(block: JSON) { self.block = block }

    public var body: some View {
        let patch = block.at("patch.text")?.string ?? ""
        let files = parsePatch(patch)
        let changes = block["changes"]?.array ?? []
        VStack(alignment: .leading, spacing: 6) {
            if files.isEmpty {
                ForEach(Array(changes.enumerated()), id: \.offset) { _, change in
                    Text("\(change["operation"]?.string ?? "") \(change["path"]?.string ?? "")").font(theme.fonts.meta).foregroundStyle(theme.colors.secondary)
                }
                if !patch.isEmpty { CodeBlock(text: patch) }
            }
            ForEach(Array(files.enumerated()), id: \.offset) { _, file in
                let operation = changes.first { $0["path"]?.string == file.path }?["operation"]?.string
                VStack(alignment: .leading, spacing: 0) {
                    HStack(spacing: 6) {
                        Text([operation, file.path].compactMap { $0 }.joined(separator: " "))
                        Text("+\(file.added)").foregroundStyle(theme.colors.ok)
                        Text("−\(file.removed)").foregroundStyle(theme.colors.bad)
                    }
                    .font(theme.fonts.code).foregroundStyle(theme.colors.secondary).padding(.horizontal, 8).padding(.vertical, 4)
                    Rectangle().fill(theme.colors.line).frame(height: 1)
                    DiffRows(rows: foldContext(file.rows))
                }
                .background(theme.colors.sunken, in: RoundedRectangle(cornerRadius: theme.controlRadius))
                .clipShape(RoundedRectangle(cornerRadius: theme.controlRadius))
                .overlay(RoundedRectangle(cornerRadius: theme.controlRadius).stroke(theme.colors.line))
            }
        }
    }
}

/// The rows of one file. A fold opens in place.
struct DiffRows: View {
    let rows: [DiffRow]
    @State private var opened: Set<Int> = []
    @Environment(\.archipelTheme) private var theme

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            ForEach(Array(rows.enumerated()), id: \.offset) { index, row in
                if case .fold(let inner) = row {
                    if opened.contains(index) {
                        DiffRows(rows: inner)
                    } else {
                        Button("Show \(inner.count) unchanged lines") { opened.insert(index) }
                            .buttonStyle(.plain).foregroundStyle(theme.colors.accent).underline().padding(.horizontal, 8)
                    }
                } else {
                    line(row)
                }
            }
        }
        .font(theme.fonts.code)
        .frame(maxWidth: .infinity, alignment: .leading)
    }

    @ViewBuilder
    private func line(_ row: DiffRow) -> some View {
        switch row {
        case .hunk(let text):
            Text(text).foregroundStyle(theme.colors.secondary).padding(.horizontal, 8).padding(.vertical, 2)
                .frame(maxWidth: .infinity, alignment: .leading).background(theme.colors.line.opacity(0.4))
        case .add(let text, let new):
            numbered(nil, new, "+", text).background(theme.colors.ok.opacity(0.16))
        case .remove(let text, let old):
            numbered(old, nil, "-", text).background(theme.colors.bad.opacity(0.16))
        case .context(let text, let old, let new):
            numbered(old, new, " ", text)
        case .fold:
            EmptyView()
        }
    }

    private func numbered(_ old: Int?, _ new: Int?, _ sign: String, _ text: String) -> some View {
        HStack(alignment: .top, spacing: 6) {
            Text(old.map(String.init) ?? "").frame(width: 34, alignment: .trailing).foregroundStyle(theme.colors.secondary)
            Text(new.map(String.init) ?? "").frame(width: 34, alignment: .trailing).foregroundStyle(theme.colors.secondary)
            Text(sign)
            Text(text)
            Spacer(minLength: 0)
        }
    }
}
