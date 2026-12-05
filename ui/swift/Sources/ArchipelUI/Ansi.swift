import ArchipelChatCore
import SwiftUI

extension AnsiColor {
    /// The colour, with the terminal's 16 taken from `palette` (the theme's; the standard one
    /// uses the system's colours, so they follow light and dark by themselves).
    public func color(_ palette: [Color] = ArchipelTheme.standard.colors.ansi) -> Color {
        switch self {
        case .rgb(let red, let green, let blue):
            return Color(red: Double(red) / 255, green: Double(green) / 255, blue: Double(blue) / 255)
        case .palette(let index):
            return palette.indices.contains(index) ? palette[index] : .primary
        }
    }
}

/// Terminal output with its colours.
public struct AnsiText: View {
    let output: String
    @Environment(\.archipelTheme) private var theme
    public init(_ output: String) { self.output = output }

    public var body: some View {
        Text(attributed(palette: theme.colors.ansi))
    }

    var attributed: AttributedString { attributed(palette: ArchipelTheme.standard.colors.ansi) }

    func attributed(palette: [Color]) -> AttributedString {
        var result = AttributedString()
        for piece in ansiPieces(output) {
            var part = AttributedString(piece.text)
            let style = piece.style
            let (fg, bg): (Color?, Color?) = style.inverse
                ? (style.bg?.color(palette) ?? Color(white: 1), style.fg?.color(palette) ?? .primary)
                : (style.fg?.color(palette), style.bg?.color(palette))
            if let fg { part.foregroundColor = style.dim ? fg.opacity(0.65) : fg } else if style.dim { part.foregroundColor = .secondary }
            if let bg { part.backgroundColor = bg }
            var intent: InlinePresentationIntent = []
            if style.bold { intent.insert(.stronglyEmphasized) }
            if style.italic { intent.insert(.emphasized) }
            if !intent.isEmpty { part.inlinePresentationIntent = intent }
            if style.underline { part.underlineStyle = .single }
            result += part
        }
        return result
    }
}
