import XCTest
@testable import ArchipelClient

/// A daemon stand-in that records the calls. The real daemon's side is tested in Rust.
final class Recorder: Transport, @unchecked Sendable {
    var stopDuringReplay = false
    private let lock = NSLock()
    private var calls: [JSON] = []
    private let (stream, feed) = AsyncStream<JSON>.makeStream()

    var sent: [JSON] { lock.withLock { calls } }

    func send(_ message: JSON) async throws {
        guard let id = message["id"], let method = message["method"]?.string else { return }
        lock.withLock { calls.append(["method": .string(method), "params": message["params"] ?? .null]) }
        func say(_ frame: [String: JSON]) { feed.yield(.object(frame.merging(["jsonrpc": "2.0"]) { first, _ in first })) }
        switch method {
        case "_archipel/session/attach":
            say(["id": id, "result": ["catchUp": "replay", "headSeq": 0]])
            if stopDuringReplay { return }
            say(["method": "session/update", "params": ["sessionId": message.at("params.sessionId") ?? .null, "update": ["sessionUpdate": "replay_complete"]]])
        case "session/options":
            say(["id": id, "result": ["configOptions": [["id": "model"]]]])
        case "session/set_title":
            say(["id": id, "result": ["title": "tidy"]])
        case "_archipel/sessions/list":
            say(["id": id, "result": ["sessions": [["sessionId": "s1", "agentId": "claude", "cwd": "/work", "live": false, "logged": true, "headSeq": 0]]]])
        case "_archipel/agents/list":
            say(["id": id, "result": ["agents": [["agentId": "claude", "capabilities": ["session": ["title": [:]]]]]]])
        default:
            say(["id": id, "result": [:]])
        }
    }

    func receive() async throws -> JSON {
        for await message in stream { return message }
        throw ConnectionClosed()
    }

    func close() { feed.finish() }
}

@MainActor
final class SessionsTests: XCTestCase {
    func testSettingsWithoutASessionRenameAndDelete() async throws {
        let daemon = Recorder()
        let app = ArchipelClient(name: "test") { daemon }
        app.retryAfter = 0
        try await app.connect()

        let fresh = try await app.sessionOptions(cwd: "/work", agentId: "pi")
        XCTAssertEqual(fresh["configOptions"]?.array?.count, 1)
        XCTAssertEqual(daemon.sent.last, ["method": "session/options", "params": ["cwd": "/work", "_meta": ["archipel": ["agentId": "pi"]]]])
        _ = try await app.sessionOptions(cwd: "/work", sessionId: "s1")
        XCTAssertEqual(daemon.sent.last?["params"], ["cwd": "/work", "sessionId": "s1"])

        let stored = try await app.setTitle("s1", to: "  tidy  ")
        XCTAssertEqual(stored, "tidy", "the title the harness stored")

        let agents = try await app.agents()
        XCTAssertNotNil(agents.first?.at("capabilities.session.title"))

        // A deleted session leaves the list and is no longer followed.
        try await app.refreshSessions()
        _ = try await app.session("s1")
        XCTAssertEqual(app.sessions.map(\.id), ["s1"])
        try await app.deleteSession("s1")
        XCTAssertEqual(daemon.sent.last, ["method": "session/delete", "params": ["sessionId": "s1"]])
        XCTAssertTrue(app.sessions.isEmpty)
        let attaches = { daemon.sent.filter { $0["method"]?.string == "_archipel/session/attach" }.count }
        XCTAssertEqual(attaches(), 1)
        _ = try await app.session("s1")
        XCTAssertEqual(attaches(), 2)
        app.close()
    }
}

/// What a stand-in daemon knows, shared by the connections an app opens to it one after another.
final class Known: @unchecked Sendable {
    private let lock = NSLock()
    private var sessions: Set<String>
    private var current: Line?

    init(_ sessions: Set<String>) { self.sessions = sessions }

    func has(_ id: String) -> Bool { lock.withLock { sessions.contains(id) } }
    func forget(_ id: String) { lock.withLock { _ = sessions.remove(id) } }
    func open() -> Line {
        let line = Line(self)
        lock.withLock { current = line }
        return line
    }
    /// Says something on the current connection.
    func say(_ frame: JSON) { lock.withLock { current }?.push(frame) }
    /// Drops the current connection.
    func drop() { lock.withLock { current }?.close() }
}

/// One connection to a `Known` daemon.
final class Line: Transport, @unchecked Sendable {
    private let known: Known
    private let (stream, feed) = AsyncStream<JSON>.makeStream()

    init(_ known: Known) { self.known = known }

    func push(_ frame: JSON) { feed.yield(frame) }

    func send(_ message: JSON) async throws {
        guard let id = message["id"], let method = message["method"]?.string else { return }
        let sessionId = message.at("params.sessionId") ?? .null
        guard method == "_archipel/session/attach" else { return push(["jsonrpc": "2.0", "id": id, "result": [:]]) }
        guard known.has(sessionId.string ?? "") else {
            return push(["jsonrpc": "2.0", "id": id, "error": ["code": -32602, "message": "unknown session; list the sessions first"]])
        }
        push(["jsonrpc": "2.0", "id": id, "result": ["catchUp": "replay", "headSeq": 0]])
        push(["jsonrpc": "2.0", "method": "session/update", "params": ["sessionId": sessionId, "update": ["sessionUpdate": "replay_complete"]]])
    }

    func receive() async throws -> JSON {
        for await message in stream { return message }
        throw ConnectionClosed()
    }

    func close() { feed.finish() }
}

@MainActor
final class RemovedTests: XCTestCase {
    func testASessionAnotherAppDeletedIsMarkedStopsWaitingAndIsNoLongerFollowed() async throws {
        let daemon = Known(["s1", "s2"])
        let app = ArchipelClient(name: "test") { daemon.open() }
        app.retryAfter = 0
        try await app.connect()
        let session = try await app.session("s1")
        let other = try await app.session("s2")

        daemon.say(["jsonrpc": "2.0", "method": "_archipel/sessions/removed", "params": ["sessionId": "s1"]])
        await session.until { session.turnState == "running" }  // nothing will change any more, so the wait ends
        XCTAssertTrue(session.removed)
        XCTAssertFalse(other.removed)
        app.close()
    }

    func testAnErrorOutsideAnyRequestIsKeptOnItsSessionUntilTheNextChangeArrives() async throws {
        let daemon = Known(["s1", "s2"])
        let app = ArchipelClient(name: "test") { daemon.open() }
        try await app.connect()
        let session = try await app.session("s1")
        let other = try await app.session("s2")

        daemon.say(["jsonrpc": "2.0", "method": "_archipel/session/error",
                    "params": ["sessionId": "s1", "code": -32005, "message": "the disk is full"]])
        await session.until { session.error != nil }
        XCTAssertEqual(session.error?.storage, true)
        XCTAssertEqual(session.error?.message, "the disk is full")
        XCTAssertNil(other.error)
        // The log is written again: the first update that arrives clears it.
        daemon.say(["jsonrpc": "2.0", "method": "session/update", "params": [
            "sessionId": "s1", "update": ["sessionUpdate": "state_update", "state": "running"],
            "_meta": ["archipel": ["seq": 1]]]])
        await session.until { session.turnState == "running" }
        XCTAssertNil(session.error)
        app.close()
    }

    func testTheAppIsToldOnceWhenASessionStartsToNeedTheUser() async throws {
        XCTAssertEqual(Attention.of(before: nil, after: "idle"), nil)
        XCTAssertEqual(Attention.of(before: "running", after: "requires_action"), .needsAnswer)
        XCTAssertEqual(Attention.of(before: "requires_action", after: "requires_action"), nil)
        XCTAssertEqual(Attention.of(before: "requires_action", after: "idle"), .finished)
        XCTAssertEqual(Attention.of(before: nil, after: "requires_action"), .needsAnswer)

        let daemon = Known(["s1"])
        let app = ArchipelClient(name: "test") { daemon.open() }
        var heard: [String] = []
        app.onAttention = { session, why in heard.append("\(session.id) \(why)") }
        try await app.connect()
        let session = try await app.session("s1")
        for state in ["idle", "running", "requires_action", "requires_action", "running", "idle"] {
            daemon.say(["jsonrpc": "2.0", "method": "_archipel/sessions/updated", "params": ["session": [
                "sessionId": "s1", "agentId": "claude", "cwd": "/w", "state": .string(state)]]])
        }
        // Messages are handled in order: once this update has arrived, the ones before have too.
        daemon.say(["jsonrpc": "2.0", "method": "session/update", "params": [
            "sessionId": "s1", "update": ["sessionUpdate": "state_update", "state": "running"], "_meta": ["archipel": ["seq": 1]]]])
        await session.until { session.turnState == "running" }
        XCTAssertEqual(heard, ["s1 needsAnswer", "s1 finished"])
        app.close()
    }

    func testASessionDeletedWhileTheConnectionWasDownDoesNotStopTheClientComingBack() async throws {
        let daemon = Known(["s1", "s2"])
        let app = ArchipelClient(name: "test") { daemon.open() }
        app.retryAfter = 0.01
        try await app.connect()
        let deleted = try await app.session("s1")
        let kept = try await app.session("s2")

        daemon.forget("s1")
        daemon.drop()
        await deleted.until { false }  // ends when the session is marked as deleted
        XCTAssertTrue(deleted.removed)
        XCTAssertFalse(kept.removed)
        // The client is back: a call is answered.
        while !app.connected { await Task.yield() }
        _ = try await app.call("anything")
        app.close()
    }
}

/// A daemon that cannot be reached: every connection ends before it says anything.
final class Unreachable: @unchecked Sendable {
    private let lock = NSLock()
    private var count = 0
    var opened: Int { lock.withLock { count } }

    func open() -> any Transport {
        lock.withLock { count += 1 }
        return Dead()
    }

    final class Dead: Transport, @unchecked Sendable {
        func send(_ message: JSON) async throws {}
        func receive() async throws -> JSON { throw ConnectionClosed() }
        func close() {}
    }
}

/// A daemon that takes what it is sent and never answers.
final class Silent: Transport, @unchecked Sendable {
    private let (stream, feed) = AsyncStream<JSON>.makeStream()
    func send(_ message: JSON) async throws {}
    func receive() async throws -> JSON {
        for await message in stream { return message }
        throw ConnectionClosed()
    }
    func close() { feed.finish() }
}

@MainActor
final class ClosedTests: XCTestCase {
    /// An app that closes a client whose first connection failed, to try again with a new one,
    /// used to get one more connection from the old client, which nothing ever ended.
    func testAClosedClientOpensNoOtherConnection() async throws {
        let daemon = Unreachable()
        let app = ArchipelClient(name: "test") { daemon.open() }
        app.retryAfter = 0.01
        do {
            try await app.connect()
            XCTFail("connected to a daemon that is not there")
        } catch {}
        app.close()
        try await Task.sleep(nanoseconds: 200_000_000)
        XCTAssertEqual(daemon.opened, 1)
        do {
            try await app.connect()
            XCTFail("a closed client connected")
        } catch {}
        XCTAssertEqual(daemon.opened, 1)
    }

    func testACallThatWaitsFailsWhenTheClientCloses() async throws {
        let app = ArchipelClient(name: "test") { Silent() }
        app.retryAfter = 0
        let connecting = Task { try await app.connect() }
        try await Task.sleep(nanoseconds: 50_000_000)
        app.close()
        let ended = expectation(description: "the call ended")
        Task {
            if case .success = await connecting.result { XCTFail("the call was answered") }
            ended.fulfill()
        }
        // Not `connecting.result` here: a call left waiting would hold the test for good.
        await fulfillment(of: [ended], timeout: 2)
    }
}


/// After the first healthy connection, several attempts lose the connection during
/// initialize. The next one waits for an answer, like ssh waiting on a network timeout.
private final class Intermittent: @unchecked Sendable {
    private let lock = NSLock()
    private var count = 0
    var opened: Int { lock.withLock { count } }
    let first = Recorder()
    let recovered = Recorder()
    let stalled = Silent()
    let partial = Recorder()

    init() { partial.stopDuringReplay = true }

    func open() -> any Transport {
        let n = lock.withLock { count += 1; return count }
        switch n {
        case 1: return first
        case 2...5: return Unreachable.Dead()
        case 6: return stalled
        case 7: return partial
        default: return recovered
        }
    }
}

extension ClosedTests {
    func testOnlyOneRetryWaitsForInitializeAfterRepeatedDisconnects() async throws {
        let daemon = Intermittent()
        let app = ArchipelClient(name: "test") { daemon.open() }
        defer { app.close() }
        app.retryAfter = 0.01
        try await app.connect()
        _ = try await app.session("s1")
        daemon.first.close()
        let deadline = Date().addingTimeInterval(2)
        while daemon.opened < 6 && Date() < deadline { try await Task.sleep(for: .milliseconds(5)) }
        try await Task.sleep(for: .milliseconds(100))
        XCTAssertEqual(daemon.opened, 6, "no second retry while initialize is waiting")
        daemon.stalled.close()
        while daemon.partial.sent.count < 2 && Date() < deadline { try await Task.sleep(for: .milliseconds(5)) }
        XCTAssertEqual(daemon.opened, 7)
        daemon.partial.close()
        while daemon.recovered.sent.count < 2 && Date() < deadline { try await Task.sleep(for: .milliseconds(5)) }
        XCTAssertEqual(daemon.opened, 8)
        XCTAssertEqual(daemon.recovered.sent.compactMap { $0["method"]?.string }, ["initialize", "_archipel/session/attach"])
        XCTAssertTrue(app.connected)
    }

    #if os(macOS)
    func testFinishedCommandsReleaseBothPipeEndsEvenIfStillRetained() async throws {
        func descriptors() -> Int { (0..<1024).filter { fcntl($0, F_GETFD) != -1 }.count }
        var retained: [CommandTransport] = []
        let before = descriptors()
        for _ in 0..<20 {
            let transport = try CommandTransport(command: "/usr/bin/true")
            retained.append(transport)
            do {
                _ = try await transport.receive()
                XCTFail("unexpected reply")
            } catch is ConnectionClosed {}
            transport.close()
        }
        // Allow a few descriptors for Foundation's own process monitoring.
        withExtendedLifetime(retained) { XCTAssertLessThan(descriptors(), before + 5) }
    }
    #endif
}
