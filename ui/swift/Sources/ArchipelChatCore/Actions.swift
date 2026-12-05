import ArchipelClient
import Foundation

/// What the user can do. Leave one out and its control does nothing.
public struct ChatActions {
    /// Answer an approval with one of its options: request id, option id.
    public var approve: (String, String) -> Void = { _, _ in }
    /// Answer a question: request id, and the form's content or nil to skip it.
    public var answer: (String, JSON?) -> Void = { _, _ in }
    /// Send a message, as content blocks: its text, and what the user attached or mentioned.
    /// If it throws, the composer gives everything back.
    public var prompt: (([JSON]) async throws -> Void)?
    public var cancel: () -> Void = {}
    /// Change a setting of the agent, such as the model. With it the chat draws the settings bar.
    public var setOption: ((String, Setting.Value) async throws -> Void)?
    /// Continue on a copy of the session, when another process has this one open. The app
    /// shows the copy once this returns; if it throws, the notice says why.
    public var fork: (() async throws -> Void)?
    public init() {}
}

extension ChatActions {
    /// Every action, on a session of the client SDK: answers, prompts, cancel and settings go to
    /// it. `fork`, when given, receives the copy made when another process has the session open.
    @MainActor
    public init(session: ArchipelSession, fork: ((ArchipelSession) -> Void)? = nil) {
        self.init()
        approve = { session.approve($0, option: $1) }
        answer = { id, content in
            session.answer(id, result: content.map { ["action": "accept", "content": $0] } ?? ["action": "decline"])
        }
        prompt = { try await session.prompt($0) }
        cancel = { session.cancel() }
        setOption = { id, value in
            switch value {
            case .choice(let choice): try await session.setConfigOption(id, value: choice)
            case .on(let on): try await session.setConfigOption(id, on: on)
            }
        }
        if let fork { self.fork = { fork(try await session.fork()) } }
    }
}
