import ArchipelClient
import Foundation

/// A setting of the agent (model, effort, permission mode, a switch) as the kit draws it.
/// Nothing here knows a model's or a mode's name: it is all read from what the agent reports.
public struct Setting: Identifiable, Equatable {
    /// One value a setting can take.
    public struct Choice: Identifiable, Equatable {
        public var value: String
        public var name: String
        public var description: String?
        public var id: String { value }

        public init(value: String, name: String, description: String? = nil) {
            self.value = value
            self.name = name
            self.description = description
        }
    }

    /// Values under a heading, when the agent groups them. `name` is nil for values without one.
    public struct Group: Equatable {
        public var name: String?
        public var choices: [Choice]

        public init(name: String? = nil, choices: [Choice]) {
            self.name = name
            self.choices = choices
        }
    }

    public enum Value: Equatable {
        case choice(String)
        case on(Bool)
    }

    public var id: String
    public var name: String
    public var description: String?
    /// What the setting is about, such as `model`, `thought_level` or `mode`, when the agent says.
    public var category: String?
    public var current: Value
    /// For a choice: its values.
    public var groups: [Group] = []

    public init(id: String, name: String, description: String? = nil, category: String? = nil, current: Value, groups: [Group] = []) {
        self.id = id
        self.name = name
        self.description = description
        self.category = category
        self.current = current
        self.groups = groups
    }

    /// Reads the agent's `configOptions`: a session's (`state.values["configOptions"]`) or those
    /// of `client.sessionOptions` before a session exists. A setting of a kind this kit does
    /// not know is left out.
    public static func all(from configOptions: JSON?) -> [Setting] {
        (configOptions?.array ?? []).compactMap { option in
            guard let id = option["configId"]?.string else { return nil }
            var setting = Setting(
                id: id, name: option["name"]?.string ?? id, description: option["description"]?.string,
                category: option["category"]?.string, current: .on(false))
            switch (option["type"]?.string, option["currentValue"]) {
            case ("boolean", .bool(let on)?):
                setting.current = .on(on)
            case ("select", .string(let value)?):
                setting.current = .choice(value)
                var flat: [Choice] = []
                for entry in option["options"]?.array ?? [] {
                    if let inner = entry["options"]?.array {
                        setting.groups.append(Group(name: entry["name"]?.string, choices: inner.compactMap(choice)))
                    } else if let found = choice(entry) {
                        flat.append(found)
                    }
                }
                if !flat.isEmpty { setting.groups.insert(Group(name: nil, choices: flat), at: 0) }
            default:
                return nil
            }
            return setting
        }
    }

    private static func choice(_ option: JSON) -> Choice? {
        guard let value = option["value"]?.string else { return nil }
        return Choice(value: value, name: option["name"]?.string ?? value, description: option["description"]?.string)
    }
}

/// An error in words for the user: the daemon's message without its code.
public func describe(_ error: Error) -> String {
    (error as? RPCError)?.message ?? String(describing: error)
}
