import Foundation

/// One row of a diff.
public indirect enum DiffRow: Equatable {
    case add(String, new: Int)
    case remove(String, old: Int)
    case context(String, old: Int, new: Int)
    case hunk(String)
    /// Unchanged lines that are not shown until the user asks.
    case fold([DiffRow])

    public var isContext: Bool { if case .context = self { true } else { false } }
    public var isHunk: Bool { if case .hunk = self { true } else { false } }
}

public struct DiffFile: Equatable {
    public var path: String
    public var added = 0
    public var removed = 0
    public var rows: [DiffRow] = []
}

/// Reads a unified patch (what `git diff` prints). Text that is no patch gives no files.
public func parsePatch(_ patch: String) -> [DiffFile] {
    func name(_ line: Substring) -> String {
        var name = String(line.dropFirst(4))
        if let tab = name.firstIndex(of: "\t") { name = String(name[..<tab]) }
        if name.hasPrefix("a/") || name.hasPrefix("b/") { name.removeFirst(2) }
        return name
    }
    var files: [DiffFile] = []
    var oldLine = 0, newLine = 0, inHunk = false, hasFile = false
    var lines = patch.split(separator: "\n", omittingEmptySubsequences: false)
    if lines.last == "" { lines.removeLast() }
    var at = 0
    while at < lines.count {
        let line = lines[at]
        at += 1
        if line.hasPrefix("diff --git ") { hasFile = false; inHunk = false; continue }
        if line.hasPrefix("--- "), at < lines.count, lines[at].hasPrefix("+++ ") {
            let to = name(lines[at])
            files.append(DiffFile(path: to == "/dev/null" || to == "dev/null" ? name(line) : to))
            hasFile = true
            inHunk = false
            at += 1
            continue
        }
        if let hunk = line.firstMatch(of: hunkHeader) {
            if !hasFile { files.append(DiffFile(path: "")); hasFile = true }
            oldLine = hunk.output[1].substring.flatMap { Int($0) } ?? 0
            newLine = hunk.output[2].substring.flatMap { Int($0) } ?? 0
            inHunk = true
            files[files.count - 1].rows.append(.hunk(String(line)))
            continue
        }
        guard hasFile, inHunk else { continue } // index lines, modes, and text before the first hunk
        let text = String(line.dropFirst())
        let file = files.count - 1
        if line.hasPrefix("+") {
            files[file].rows.append(.add(text, new: newLine)); newLine += 1; files[file].added += 1
        } else if line.hasPrefix("-") {
            files[file].rows.append(.remove(text, old: oldLine)); oldLine += 1; files[file].removed += 1
        } else if line.hasPrefix("\\") {
            continue // "\ No newline at end of file"
        } else {
            files[file].rows.append(.context(text, old: oldLine, new: newLine)); oldLine += 1; newLine += 1
        }
    }
    return files
}

private nonisolated(unsafe) let hunkHeader = try! Regex(#"^@@ -(\d+)(?:,\d+)? \+(\d+)(?:,\d+)? @@"#)

/// Folds runs of unchanged lines, keeping `keep` of them next to each change. A run is folded
/// only when that hides more than three lines; fewer are not worth a click.
public func foldContext(_ rows: [DiffRow], keep: Int = 3) -> [DiffRow] {
    var folded: [DiffRow] = []
    var at = 0
    while at < rows.count {
        guard rows[at].isContext else { folded.append(rows[at]); at += 1; continue }
        var end = at
        while end < rows.count, rows[end].isContext { end += 1 }
        let run = Array(rows[at..<end])
        // No change before the run (the start, or a hunk header) or after it: keep that side short.
        let before = (folded.last.map { !$0.isHunk } ?? false) ? keep : 0
        let after = end < rows.count ? keep : 0
        if run.count - before - after > 3 {
            folded += run.prefix(before)
            folded.append(.fold(Array(run[before..<(run.count - after)])))
            folded += run.suffix(after)
        } else {
            folded += run
        }
        at = end
    }
    return folded
}
