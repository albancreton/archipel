import Foundation

/// One block of Markdown text, ready to draw.
public enum MarkdownBlock: Equatable {
    case paragraph(AttributedString)
    case heading(Int, AttributedString)
    case code(String, language: String?)
    /// `marker` is `•` or `3.`; `depth` counts the lists the item is inside, from 1.
    case listItem(AttributedString, marker: String, depth: Int)
    case quote(AttributedString)
    case table([[AttributedString]])
    case rule
}

/// Splits Markdown into blocks with Apple's own parser (Foundation), so no dependency.
///
/// Text that is still arriving is fine: a code fence that is not closed yet is code up to where
/// the text ends. Markup the agent writes between angle brackets stays text, and a link is
/// kept only when it goes to the web or to a mail address.
public func markdownBlocks(_ text: String) -> [MarkdownBlock] {
    let options = AttributedString.MarkdownParsingOptions(
        allowsExtendedAttributes: false, interpretedSyntax: .full, failurePolicy: .returnPartiallyParsedIfPossible)
    guard var parsed = try? AttributedString(markdown: text, options: options) else {
        return text.isEmpty ? [] : [.paragraph(AttributedString(text))]
    }
    for run in parsed.runs {
        if let link = run.link, !["http", "https", "mailto"].contains(link.scheme?.lowercased() ?? "") {
            parsed[run.range].link = nil
        }
    }

    var blocks: [MarkdownBlock] = []
    /// The table being collected, by the identity the parser gives it.
    var table: (id: Int, columns: Int, rows: [[AttributedString]])?
    /// The list item last appended, to tell its second paragraph from a new item.
    var lastItem: Int?
    func endTable() {
        // Rows are placed by the parser's own numbering; a number it skipped leaves no row. An empty cell has no
        // text for the parser to give, so each row is filled to the table's width: the cells after it keep their columns.
        if let done = table {
            let rows = done.rows.filter { !$0.isEmpty }
            let width = max(done.columns, rows.map(\.count).max() ?? 0)
            blocks.append(.table(rows.map { $0 + Array(repeating: AttributedString(), count: width - $0.count) }))
        }
        table = nil
    }
    // Runs of one block share its intent; a block ends where the intent changes.
    var start = parsed.startIndex
    while start < parsed.endIndex {
        let intent = parsed.runs[start].presentationIntent
        var end = parsed.runs[start].range.upperBound
        while end < parsed.endIndex, parsed.runs[end].presentationIntent == intent { end = parsed.runs[end].range.upperBound }
        let piece = AttributedString(parsed[start..<end])
        start = end

        let kinds = intent?.components ?? []
        var level: Int?, language: String??, ordinal: Int?, item: Int?, ordered = false, quoted = false, depth = 0
        var cell: (table: Int, row: Int)?
        var column: Int?, columns = 0
        var rule = false
        // From the innermost outwards. The first list met is the item's own.
        for component in kinds {
            switch component.kind {
            case .header(let found): level = found
            case .codeBlock(let hint): language = .some(hint)
            case .listItem(let found): if ordinal == nil { ordinal = found; item = component.identity }
            case .orderedList: if depth == 0 { ordered = true }; depth += 1
            case .unorderedList: depth += 1
            case .blockQuote: quoted = true
            case .thematicBreak: rule = true
            case .tableHeaderRow: cell = (cell?.table ?? 0, 0)
            case .tableRow(let row): cell = (cell?.table ?? 0, row + 1)
            case .tableCell(let found): column = found
            case .table(let found): cell = (component.identity, cell?.row ?? 0); columns = found.count
            default: break
            }
        }

        if let cell {
            if table?.id != cell.table { endTable(); table = (cell.table, columns, []) }
            while (table?.rows.count ?? 0) <= cell.row { table?.rows.append([]) }
            // The cells before it that were empty: the parser gave nothing for them.
            while (table?.rows[cell.row].count ?? 0) < column ?? 0 { table?.rows[cell.row].append(AttributedString()) }
            table?.rows[cell.row].append(piece)
            continue
        }
        endTable()
        if rule {
            blocks.append(.rule)
        } else if let language {
            var code = String(piece.characters)
            if code.hasSuffix("\n") { code.removeLast() }
            blocks.append(.code(code, language: language))
        } else if let level {
            blocks.append(.heading(level, piece))
        } else if let ordinal {
            let marker = ordered ? "\(ordinal)." : "•"
            // A second paragraph of one item continues it, without a second marker.
            if item == lastItem, case .listItem(let before, _, let same)? = blocks.last, same == depth {
                blocks[blocks.count - 1] = .listItem(before + AttributedString("\n") + piece, marker: marker, depth: depth)
            } else {
                blocks.append(.listItem(piece, marker: marker, depth: max(depth, 1)))
            }
            lastItem = item
        } else if quoted {
            blocks.append(.quote(piece))
        } else {
            blocks.append(.paragraph(piece))
        }
    }
    endTable()
    return blocks
}
