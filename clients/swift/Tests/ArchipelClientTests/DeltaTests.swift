import XCTest
@testable import ArchipelClient

// Coming back with a part of a session: wherever the client left, it ends where the log ends
// and holds what a client that never left holds.
// The daemon here is a stand-in that says what the real one says after a position; the real
// one is tested in Rust (`crates/archipel-server/tests/delta.rs`), on the same log:
// a chunk (1), an approval request (2), another chunk (3), the answer (4).

private let head = 4

private func at(_ seq: Int) -> JSON { ["archipel": ["seq": .number(Double(seq))]] }

private func chunk(_ seq: Int, _ text: String) -> JSON {
    ["jsonrpc": "2.0", "method": "session/update", "params": [
        "sessionId": "s1",
        "update": ["sessionUpdate": "agent_message_chunk", "messageId": "m1", "content": ["type": "text", "text": .string(text)]],
        "_meta": at(seq),
    ]]
}

private let question: JSON = [
    "sessionId": "s1",
    "toolCall": ["toolCallId": "t1", "title": "rm -rf build", "kind": "execute", "status": "pending"],
    "options": [["optionId": "allow", "name": "Allow", "kind": "allow_once"]],
]

private func resolved(_ seq: Int, withQuestion: Bool) -> JSON {
    var params: JSON = [
        "sessionId": "s1", "requestId": "s1#2", "method": "session/request_permission",
        "outcome": ["outcome": ["outcome": "selected", "optionId": "allow"]], "resolvedBy": "first app",
        "_meta": at(seq),
    ]
    if withQuestion { params.set("params", to: question) }
    return ["jsonrpc": "2.0", "method": "_archipel/request/resolved", "params": params]
}

/// What an attached app is sent as the log grows.
private func live() -> [JSON] {
    var request = question
    request.set("_meta", to: at(2))
    return [
        chunk(1, "Hel"),
        ["jsonrpc": "2.0", "id": "s1#2", "method": "session/request_permission", "params": request],
        chunk(3, "lo"),
        resolved(4, withQuestion: false),
    ]
}

/// What the daemon sends an app that has the entries up to `after`: the request carries its
/// answer, so it is not one to answer, and the answer still comes at its own number.
private func rest(after: Int) -> [JSON] {
    Array([chunk(1, "Hel"), resolved(2, withQuestion: true), chunk(3, "lo"), resolved(4, withQuestion: false)].dropFirst(after))
}

/// A daemon whose log has `had` entries when the app first attaches, and all four afterwards.
private final class Logged: @unchecked Sendable {
    private let lock = NSLock()
    private var current: LoggedLine?
    private var asked: [JSON] = []
    let had: Int

    init(had: Int) { self.had = had }

    var attaches: [JSON] { lock.withLock { asked } }
    func note(_ params: JSON) { lock.withLock { asked.append(params) } }
    func open() -> LoggedLine {
        let line = LoggedLine(self)
        lock.withLock { current = line }
        return line
    }
    func drop() { lock.withLock { current }?.close() }
}

private final class LoggedLine: Transport, @unchecked Sendable {
    private let daemon: Logged
    private let (stream, feed) = AsyncStream<JSON>.makeStream()

    init(_ daemon: Logged) { self.daemon = daemon }

    func send(_ message: JSON) async throws {
        guard let id = message["id"], let method = message["method"]?.string else { return }
        guard method == "_archipel/session/attach" else {
            feed.yield(["jsonrpc": "2.0", "id": id, "result": [:]])
            return
        }
        let params = message["params"] ?? .null
        daemon.note(params)
        if let after = params["afterSeq"]?.number.map(Int.init) {
            feed.yield(["jsonrpc": "2.0", "id": id, "result": ["catchUp": "delta", "headSeq": .number(Double(head))]])
            for frame in rest(after: after) { feed.yield(frame) }
        } else {
            feed.yield(["jsonrpc": "2.0", "id": id, "result": ["catchUp": "replay", "headSeq": .number(Double(daemon.had))]])
            for frame in live().prefix(daemon.had) { feed.yield(frame) }
            feed.yield(["jsonrpc": "2.0", "method": "session/update", "params": [
                "sessionId": "s1", "update": ["sessionUpdate": "replay_complete"], "_meta": at(daemon.had),
            ]])
        }
    }

    func receive() async throws -> JSON {
        for await message in stream { return message }
        throw ConnectionClosed()
    }

    func close() { feed.finish() }
}

@MainActor
final class DeltaTests: XCTestCase {
    func testAClientThatComesBackEndsWhereTheLogEndsWhereverItLeft() async throws {
        let whole = Logged(had: head)
        let never = ArchipelClient(name: "test") { whole.open() }
        never.retryAfter = 0
        try await never.connect()
        let reference = try await never.session("s1").conversation
        never.close()

        for had in 1...head {
            let daemon = Logged(had: had)
            let app = ArchipelClient(name: "test") { daemon.open() }
            app.retryAfter = 0.01
            try await app.connect()
            let session = try await app.session("s1")
            XCTAssertEqual(session.seq, had)
            XCTAssertEqual(session.pendingRequests.count, had == 2 || had == 3 ? 1 : 0, "with \(had) entries")

            daemon.drop()
            // The client attaches again from where it was, and waits for the head it is told.
            let deadline = Date().addingTimeInterval(10)
            while daemon.attaches.count < 2 || session.seq < head {
                XCTAssertLessThan(Date(), deadline, "from \(had): the client did not catch up")
                if Date() >= deadline { break }
                try await Task.sleep(nanoseconds: 2_000_000)
            }
            XCTAssertEqual(daemon.attaches.last, ["sessionId": "s1", "afterSeq": .number(Double(had))])
            XCTAssertEqual(session.seq, head, "from \(had)")
            XCTAssertTrue(session.pendingRequests.isEmpty, "from \(had)")
            XCTAssertEqual(session.conversation, reference, "from \(had)")
            // The client is back: a call is answered.
            _ = try await app.call("anything")
            app.close()
        }
    }
}
