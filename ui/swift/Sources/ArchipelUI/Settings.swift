import ArchipelChatCore
import ArchipelClient
import SwiftUI

/// One setting of the agent: a menu for a choice, a toggle for a switch.
///
/// `change` is called when the user changes it. While it runs the control shows the new value
/// and is disabled; if it throws, `failed` gets why (in words for the user) and the old value
/// shows again. Without `change` the setting is shown and cannot be changed.
public struct SettingControl: View {
    let setting: Setting
    var change: ((String, Setting.Value) async throws -> Void)?
    var failed: (String) -> Void
    /// What the user chose and the agent has not confirmed yet.
    @State private var asked: Setting.Value?

    public init(
        setting: Setting, change: ((String, Setting.Value) async throws -> Void)? = nil, failed: @escaping (String) -> Void = { _ in }
    ) {
        self.setting = setting
        self.change = change
        self.failed = failed
    }

    public var body: some View {
        Group {
            switch asked ?? setting.current {
            case .on(let on):
                Toggle(setting.name, isOn: Binding(get: { on }, set: { set(.on($0)) }))
                    .fixedSize()
            case .choice(let value):
                Picker(setting.name, selection: Binding(get: { value }, set: { set(.choice($0)) })) {
                    ForEach(Array(setting.groups.enumerated()), id: \.offset) { _, group in
                        if let name = group.name {
                            Section(name) { ForEach(group.choices) { Text($0.name).tag($0.value) } }
                        } else {
                            ForEach(group.choices) { Text($0.name).tag($0.value) }
                        }
                    }
                }
                .pickerStyle(.menu)
                .fixedSize()
            }
        }
        .disabled(change == nil || asked != nil)
        .help(setting.description ?? "")
    }

    private func set(_ value: Setting.Value) {
        guard let change, value != setting.current else { return }
        asked = value
        Task {
            do { try await change(setting.id, value) } catch { failed("\(setting.name): \(describe(error))") }
            asked = nil
        }
    }
}

/// The agent's settings side by side (a `SettingControl` each), on more lines when they do not
/// fit, and why the last change was refused.
public struct SettingsBar: View {
    let settings: [Setting]
    var change: ((String, Setting.Value) async throws -> Void)?
    @State private var problem: String?
    @Environment(\.archipelTheme) private var theme

    public init(settings: [Setting], change: ((String, Setting.Value) async throws -> Void)? = nil) {
        self.settings = settings
        self.change = change
    }

    public var body: some View {
        if !settings.isEmpty {
            VStack(alignment: .leading, spacing: 4) {
                Flow(spacing: 14, lineSpacing: 8) {
                    ForEach(settings) { setting in
                        SettingControl(setting: setting, change: change.map { change in
                            { id, value in
                                problem = nil
                                try await change(id, value)
                            }
                        }, failed: { problem = $0 })
                    }
                }
                if let problem { Text("Not changed: \(problem)").font(theme.fonts.secondary).foregroundStyle(theme.colors.bad) }
            }
            .controlSize(theme.settingsControlSize)
            .frame(maxWidth: .infinity, alignment: .leading)
        }
    }
}

/// Lays its views out in a row, and starts a new row when the next one does not fit.
struct Flow: Layout {
    var spacing: CGFloat
    var lineSpacing: CGFloat

    func sizeThatFits(proposal: ProposedViewSize, subviews: Subviews, cache: inout ()) -> CGSize {
        let rows = arrange(subviews, width: proposal.width ?? .infinity)
        return CGSize(width: rows.map(\.width).max() ?? 0, height: rows.map(\.height).reduce(0, +) + lineSpacing * CGFloat(max(rows.count - 1, 0)))
    }

    func placeSubviews(in bounds: CGRect, proposal: ProposedViewSize, subviews: Subviews, cache: inout ()) {
        var y = bounds.minY
        for row in arrange(subviews, width: bounds.width) {
            var x = bounds.minX
            for index in row.items {
                let size = subviews[index].sizeThatFits(.unspecified)
                subviews[index].place(at: CGPoint(x: x, y: y + (row.height - size.height) / 2), proposal: ProposedViewSize(size))
                x += size.width + spacing
            }
            y += row.height + lineSpacing
        }
    }

    private func arrange(_ subviews: Subviews, width: CGFloat) -> [(items: [Int], width: CGFloat, height: CGFloat)] {
        var rows: [(items: [Int], width: CGFloat, height: CGFloat)] = []
        for (index, subview) in subviews.enumerated() {
            let size = subview.sizeThatFits(.unspecified)
            if let last = rows.last, last.width + spacing + size.width <= width {
                rows[rows.count - 1] = (last.items + [index], last.width + spacing + size.width, max(last.height, size.height))
            } else {
                rows.append(([index], size.width, size.height))
            }
        }
        return rows
    }
}
