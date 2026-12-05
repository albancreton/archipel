# SwiftUI component kit

`ArchipelUI`: parts to build a session's view from, one view per kind of item and the controls around them. Optional. The kit draws no layout of its own: an app arranges the parts as it likes, and rewrites the ones it wants different.

```swift
let actions = ChatActions(session: session)          // every action, on a ArchipelSession
SessionTimeline(conversation: session.conversation, state: state, actions: actions)
ActivityView(state: state)
SettingControl(setting: model, change: actions.setOption)   // one setting, where the app wants it
ComposerField(model: composer)                       // with SuggestionMenu, AttachmentChips, .composerDrops
```

A whole chat assembled from them, `ChatView` / `LiveChatView` (title bar, timeline, activity, settings bar, composer), is an example in `ui/swift/Example` (target `ArchipelChatExample`): copy it as a start. The catalogue, the demo and the tests use it.

**Composer parts.** `ComposerModel` holds the draft, the attachments and mentions, the `/` and `@` suggestions, and sends (`submit()`; a refused message goes back into it). `ComposerField` is its text field (Return sends or takes a suggestion; arrows, Tab and Escape work the menu), `SuggestionMenu` and `AttachmentChips` draw the rest, `.composerDrops(model)` adds the file dialog (`model.picking`) and drops. `Composer` is the kit's own arrangement of them, with Attach, Send and Stop buttons.

**Small parts** for views of your own: `Badge(text:tone:)`, `Card`, `CodeBlock`, `FoldLine`, `FoldBody`, `.archipelButton(primary:)`, `.archipelField()`, `describe(error)`.

**Without the views.** Everything here that is not a view is in `ArchipelChatCore`, which `ArchipelUI` re-exports and which has no SwiftUI in it: `ComposerModel`, `Command`, `Mention`, `Attachment`, `Setting`, `ChatActions`, `UsageSummary`, `BackgroundWork`, `AgentProblem`, the timeline's rows (`state.timelineRows()`, `state.runs(toolCall:_:)`, `state.turnAnswers()` for the answer that ends each turn and how long the turn took) and the parsers the views draw from (`markdownBlocks`, `parsePatch`, `foldContext`, `ansiPieces`). An app that draws every row itself depends on it alone.

`SettingsBar(settings: Setting.all(from: state.values["configOptions"]), change: …)` draws the agent's settings (model, effort, permission mode, switches) from what the agent reports, a `SettingControl` each; a change the agent refuses is shown under the bar. `Setting.category` (`model`, `thought_level`, `mode`, or the agent's own) tells an app which is which, to place one apart. Before a session exists, read them with `client.sessionOptions` and pass the choices to `client.newSession(cwd:agentId:configOptions:)`; this needs an agent with `session.options` (Claude has it, Pi does not).

```swift
SessionList(
    sessions: client.sessions, selection: $selected, agents: agents,   // agents: try await client.agents()
    rename: { id, title in _ = try await client.setTitle(id, to: title) },
    delete: { try await client.deleteSession($0) })
```

`SessionList` groups sessions under their folder's name. A row says `needs you`, `running`, `open elsewhere`, and `from <agent>` for a session started outside the app. Rename and delete are in the row's context menu, only where the agent can do them; delete asks first, because the agent removes the session from its own history too. `SessionRow` and `SessionSummary.byFolder` are public for a list of your own.

- **The agent's text is drawn as Markdown** (`MarkdownText`, on Foundation's own parser, no dependency): headings, lists, tables, quotes, code blocks. Links go only to `http`, `https` and `mailto`. An open code fence in text that is still arriving is code. There is no code highlighting. `.agentText { AnyView(Text($0)) }` on any view above swaps the renderer.
- **Long sessions:** the timeline is a `LazyVStack`, so inside the chat's scroll view only the rows on screen are built.
- **Composer**: typing `/` lists the agent's commands; with `mentions:` (a function of yours that finds files) typing `@` lists them; with `accepts: Accepts(agent:)` it offers "Attach" and takes dropped files. Arrows, Tab, Return and Escape work in the lists. A mention is found only at the end of the text, since a SwiftUI field does not say where the caret is. `ChatActions.prompt` receives content blocks; `ArchipelSession.prompt` takes them.
- **Diffs** (`DiffView`) are drawn per file with line numbers, counts, and long unchanged parts folded. **Terminal output** (`AnsiText`, used by `TerminalView`) shows the colours a command prints. Neither highlights syntax.
- **Status:** `AgentStatus(agents:)` says which agents cannot be used and why; `ConnectionStatus(connected: client.connected)` says when the connection is lost; `UsageView` (in the status bar) shows the context and the cost when the agent gives one; `ActivityView` (above the composer) keeps background work and the agent's todo list in view. `client.onAttention` is called once when a session starts to wait for an answer or its turn ends; showing a notification is yours.
- **Themes:** every view reads `ArchipelTheme` from the environment: its colours, fonts, shapes, and whether it draws its own buttons and fields. `.archipelTheme(_:)` on any view above sets it; the default, `.standard`, is the system's own look. A theme is a value, so an app can change one colour of it. The Slate theme is `ArchipelSlate` (`ui/themes/slate/swift`): `.archipelTheme(.slate())`.
- Each view takes an item and, where the user can act, a closure.
- When another process of the harness has the session open (its own terminal UI, say), the daemon refuses messages for it. The chat says so above the composer; with `onFork` it offers "Fork and continue here". A refused message goes back into the field.
- `views: TimelineViews().item("x.acme.checkpoint") { CheckpointView(item: $0.item) }` draws an extension's kind. The same replaces a row of the kit's (`.item("agentMessage") { … }`, `.approval { … }`, `.question { … }`, `.group { … }`); the view gets the item, its stamp and whether it runs. **This is how an app changes how a row looks.** The theme holds what every view shares; it does not grow a setting for one app's look.
- `Demo/` is a small macOS app on both packages: `swift run ArchipelChatDemo`, or `swift run ArchipelChatDemo --theme slate`.

**Catalogue.** `swift run ArchipelCatalog` (from the repository's root) draws every view in each of its states, light and dark, with the same data and sections as the React catalogue, and writes `ui/swift/Catalog/out/catalog.html`. The views are drawn in a window that is never shown, so text fields, menus and switches look as they do on screen. `--theme slate` writes `catalog-slate.html`; `--live` opens the same specimens in a window, where they can be clicked and typed into, with the theme and the scheme in its toolbar. The views take a starting state for this, also useful to an app: `ThoughtView(item:open:)`, `CompactionView(item:open:)`, `FallbackView(kind:item:open:)`, `ActivityView(state:open:)`, and `Composer(…, text:)`. States that SwiftUI draws as system alerts (renaming a session, confirming a delete) are not in it.

`swift test` draws recorded sessions off screen and writes the pictures to `.build/archipel-ui-renders`.

It also uses the views as a person would (`Tests/ArchipelUITests/ClickTests.swift`): buttons are found by their label and pressed, and text is typed into fields. The helper `Screen.swift` does this inside the test process through accessibility, in a window that is never shown, so it needs no permission. It cannot drive menus (pickers, a row's menu), alerts, the file dialog or drags.
