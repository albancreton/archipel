import Foundation
import XCTest
@testable import ArchipelClient

/// The reducer must give exactly the state the Rust core gives, for every recorded session.
final class StateTests: XCTestCase {
    static let testdata = URL(fileURLWithPath: #filePath)
        .deletingLastPathComponent().deletingLastPathComponent().deletingLastPathComponent()
        .deletingLastPathComponent().deletingLastPathComponent().appendingPathComponent("dev/testdata")

    func frames(_ url: URL) throws -> [(Direction, JSON)] {
        try String(contentsOf: url, encoding: .utf8).split(separator: "\n").compactMap { line in
            let frame = try JSON(parsing: String(line))
            guard let message = frame["m"], let dir = frame["dir"]?.string.flatMap(Direction.init(rawValue:)) else { return nil }
            return (dir, message)
        }
    }

    func files(_ folder: String, suffix: String) throws -> [(name: String, url: URL)] {
        let root = Self.testdata.appendingPathComponent(folder)
        var found: [(String, URL)] = []
        for set in try FileManager.default.contentsOfDirectory(atPath: root.path).sorted() {
            let directory = root.appendingPathComponent(set)
            for file in try FileManager.default.contentsOfDirectory(atPath: directory.path).sorted() where file.hasSuffix(suffix) {
                found.append(("\(set)/\(file.dropLast(suffix.count))", directory.appendingPathComponent(file)))
            }
        }
        return found
    }

    func testEveryRecordedSessionGivesTheReferenceState() throws {
        let recordings = try files("transcripts", suffix: ".ndjson")
        XCTAssertGreaterThanOrEqual(recordings.count, 29)
        for (name, url) in recordings {
            var conversation = Conversation()
            for (direction, message) in try frames(url) {
                try conversation.applyMessage(direction, message)
            }
            let expected = try JSON(parsing: String(contentsOf: Self.testdata.appendingPathComponent("states/\(name).json"), encoding: .utf8))
            XCTAssertNil(difference(conversation.json, expected), name)
        }
    }

    /// What an app sees through the daemon: live, and as a replay. Both must end in the same state.
    func testDaemonRecordingsGiveTheReferenceState() throws {
        let states = try files("daemon", suffix: ".state.json")
        XCTAssertGreaterThanOrEqual(states.count, 7)
        for (name, url) in states {
            let expected = try JSON(parsing: String(contentsOf: url, encoding: .utf8))
            for kind in ["live", "replay"] {
                var mirror = Mirror()
                for (direction, message) in try frames(Self.testdata.appendingPathComponent("daemon/\(name).\(kind).ndjson")) {
                    if direction == .out {
                        try mirror.sent(message)
                    } else {
                        // An attach that announces a replay starts from nothing.
                        if message.at("result.catchUp")?.string == "replay" { mirror.reset() }
                        try mirror.received(message)
                    }
                }
                XCTAssertNil(difference(mirror.conversation.json, expected), "\(name) \(kind)")
                XCTAssertGreaterThan(mirror.seq, 0)
            }
        }
    }

    // Stamps: when each item was said and with which model. The recordings above hold one
    // model and remove nothing.
    func testAnItemIsStampedWithItsTimesAndTheModelOfItsFirstMessage() throws {
        func logged(_ seq: Int, _ at: Int, _ update: JSON, until: Int? = nil) -> JSON {
            var meta: [String: JSON] = ["seq": .number(Double(seq)), "at": .number(Double(at))]
            if let until { meta["until"] = .number(Double(until)) }
            return ["jsonrpc": "2.0", "method": "session/update",
                    "params": ["sessionId": "s", "update": update, "_meta": ["archipel": .object(meta)]]]
        }
        func settings(_ model: String) -> JSON {
            ["sessionUpdate": "config_option_update", "configOptions": [
                ["configId": "mode", "category": "mode", "currentValue": "default"],
                ["configId": "model", "category": "model", "currentValue": .string(model)],
            ]]
        }
        func said(_ id: String, _ text: String) -> JSON {
            ["sessionUpdate": "agent_message_chunk", "messageId": .string(id), "content": ["type": "text", "text": .string(text)]]
        }
        func note(_ action: String) -> JSON {
            ["sessionUpdate": "x.demo.note", "noteId": "n1", "text": "hi",
             "_meta": ["archipel": ["state": ["action": .string(action), "id": "noteId"]]]]
        }

        var live = Mirror()
        for message in [
            logged(1, 100, settings("haiku")),
            logged(2, 200, said("m1", "Hel")),
            logged(3, 300, said("m1", "lo")),
            // The model changes while the first message is still shown.
            logged(4, 400, settings("opus")),
            logged(5, 500, said("m2", "Bye")),
        ] {
            try live.received(message)
        }
        let state = try XCTUnwrap(live.conversation.sessions["s"])
        XCTAssertEqual(state.stamp(of: ItemRef(target: "agentMessage", id: "m1")), Stamp(at: 200, until: 300, model: "haiku"))
        XCTAssertEqual(state.stamp(of: ItemRef(target: "agentMessage", id: "m2")), Stamp(at: 500, until: 500, model: "opus"))
        XCTAssertEqual(state.stamp(of: ItemRef(target: "agentMessage", id: "m1"))?.duration, 0.1)
        // Settings are a value, not an item: nothing is stamped for them.
        XCTAssertEqual(state.stamps.count, 1)

        // A replay: the chunks of a message in one update, which says both ends.
        var replayed = Mirror()
        for message in [
            logged(1, 100, settings("haiku")),
            logged(3, 200, said("m1", "Hello"), until: 300),
            logged(4, 400, settings("opus")),
            logged(5, 500, said("m2", "Bye")),
        ] {
            try replayed.received(message)
        }
        XCTAssertNil(difference(replayed.conversation.json, live.conversation.json))
        // The stamps survive being written and read back.
        XCTAssertEqual(Conversation(json: live.conversation.json, order: ["s"]), live.conversation)

        // A message without a time stamps nothing, and a removed item loses its stamp.
        var mirror = Mirror()
        try mirror.received(["jsonrpc": "2.0", "method": "session/update",
                             "params": ["sessionId": "s", "update": said("m1", "a"), "_meta": ["archipel": ["seq": 1]]]])
        XCTAssertEqual(mirror.conversation.sessions["s"]?.stamps.isEmpty, true)
        try mirror.received(logged(2, 200, note("upsert")))
        XCTAssertEqual(mirror.conversation.sessions["s"]?.stamp(of: ItemRef(target: "x.demo.note", id: "n1"))?.at, 200)
        try mirror.received(logged(3, 300, note("remove")))
        XCTAssertEqual(mirror.conversation.sessions["s"]?.stamps.isEmpty, true)
    }

    func testAStateSurvivesBeingWrittenAndReadBack() throws {
        let url = Self.testdata.appendingPathComponent("states/claude-v2/subagent.json")
        let json = try JSON(parsing: String(contentsOf: url, encoding: .utf8))
        let conversation = Conversation(json: json, order: Array((json["sessions"]?.object ?? [:]).keys))
        XCTAssertEqual(conversation.json, json)
        XCTAssertEqual(try JSON(parsing: json.text), json)
    }

    // What no recording can hold: messages that cannot be applied.

    func testAChunkWhoseContentIsNullIsRefusedAndLeavesNoNullBlock() throws {
        var state = SessionState()
        try state.applyUpdate(["sessionUpdate": "agent_message_chunk", "messageId": "m1", "content": ["type": "text", "text": "a"]])
        let before = state
        XCTAssertThrowsError(try state.applyUpdate(["sessionUpdate": "agent_message_chunk", "messageId": "m1", "content": .null]))
        XCTAssertEqual(state, before)
    }

    func testAnUpdateThatCannotBeAppliedWholeChangesNothing() throws {
        var rules = RuleSet.pinned
        rules.updates["both"] = Rules(session: [
            StateRule(action: .replace, target: "first", id: nil, field: nil, value: "first"),
            StateRule(action: .upsert, target: "second", id: "secondId", field: nil, value: nil),
        ])
        var state = SessionState()
        XCTAssertThrowsError(try state.applyUpdate(["sessionUpdate": "both", "first": 1], rules: rules))
        XCTAssertEqual(state, SessionState())
        try state.applyUpdate(["sessionUpdate": "both", "first": 1, "secondId": "x"], rules: rules)
        XCTAssertEqual(state.values["first"], 1)
        XCTAssertEqual(state.timeline.count, 1)
    }

    func testARequestAboutACommandReachesTheMirrorLiveAndInAReplay() throws {
        func params(_ seq: Int) -> JSON {
            [
                "sessionId": "s", "title": "make",
                "subject": ["type": "command", "command": "make", "cwd": "/work"],
                "options": [["optionId": "y", "kind": "allow_once", "name": "Yes"]],
                "_meta": ["archipel": ["seq": .number(Double(seq))]],
            ]
        }
        var live = Mirror()
        try live.received(["jsonrpc": "2.0", "id": "r1", "method": "session/request_permission", "params": params(1)])
        XCTAssertEqual(live.conversation.root?.pendingRequests.count, 1)

        var replayed = Mirror()
        try replayed.received([
            "jsonrpc": "2.0", "method": .string(Archipel.requestResolved),
            "params": [
                "sessionId": "s", "requestId": "r1", "method": "session/request_permission", "params": params(1),
                "outcome": ["outcome": ["outcome": "cancelled"]], "_meta": ["archipel": ["seq": 2]],
            ],
        ])
        XCTAssertEqual(replayed.conversation.root?.requests.count, 1)
        XCTAssertEqual(replayed.conversation.root?.pendingRequests.count, 0)
        XCTAssertEqual(replayed.seq, 2)
    }
}

/// Where two JSON values first differ, or nil when they are equal. Easier to read than both values.
func difference(_ got: JSON, _ expected: JSON, at path: String = "") -> String? {
    switch (got, expected) {
    case (.object(let left), .object(let right)):
        for key in Set(left.keys).union(right.keys).sorted() {
            guard let a = left[key] else { return "\(path).\(key): missing" }
            guard let b = right[key] else { return "\(path).\(key): unexpected" }
            if let found = difference(a, b, at: "\(path).\(key)") { return found }
        }
        return nil
    case (.array(let left), .array(let right)):
        if left.count != right.count { return "\(path): \(left.count) items, expected \(right.count)" }
        for (index, pair) in zip(left, right).enumerated() {
            if let found = difference(pair.0, pair.1, at: "\(path)[\(index)]") { return found }
        }
        return nil
    default:
        return got == expected ? nil : "\(path): \(got.text.prefix(120)) instead of \(expected.text.prefix(120))"
    }
}
