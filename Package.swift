// swift-tools-version: 6.0
// The Swift packages of this repository: the client SDK, the chat models and the SwiftUI component kit.
// Sources live in clients/swift and ui/swift; this file is at the root because that is where
// Swift Package Manager looks for it.

import PackageDescription

let package = Package(
    name: "Archipel",
    platforms: [.macOS(.v14), .iOS(.v17)],
    products: [
        .library(name: "ArchipelClient", targets: ["ArchipelClient"]),
        .library(name: "ArchipelChatCore", targets: ["ArchipelChatCore"]),
        .library(name: "ArchipelUI", targets: ["ArchipelUI"]),
        .library(name: "ArchipelSlate", targets: ["ArchipelSlate"]),
    ],
    targets: [
        .target(
            name: "ArchipelClient",
            path: "clients/swift/Sources/ArchipelClient",
            resources: [.copy("Resources/state-rules.json")]
        ),
        // What a chat needs besides its looks, with no view in it: the composer's model, the agent's
        // settings, the timeline's rows, the Markdown, diff and terminal-colour parsers. An app that
        // draws everything itself builds on this alone.
        .target(name: "ArchipelChatCore", dependencies: ["ArchipelClient"], path: "ui/swift/Sources/ArchipelChatCore"),
        // The kit's views, on ArchipelChatCore, which it re-exports.
        .target(name: "ArchipelUI", dependencies: ["ArchipelClient", "ArchipelChatCore"], path: "ui/swift/Sources/ArchipelUI"),
        // A whole chat assembled from the kit (ChatView, LiveChatView): an example to copy, not a product.
        .target(name: "ArchipelChatExample", dependencies: ["ArchipelClient", "ArchipelUI"], path: "ui/swift/Example"),
        // A theme for the kit: ui/themes/slate. `.archipelTheme(.slate())` on a view of the kit.
        .target(name: "ArchipelSlate", dependencies: ["ArchipelUI"], path: "ui/themes/slate/swift/Sources/ArchipelSlate"),
        // Every view in each of its states: a page of pictures, or a live window (ui/swift/Catalog).
        .executableTarget(name: "ArchipelCatalog", dependencies: ["ArchipelClient", "ArchipelUI", "ArchipelChatExample", "ArchipelSlate"], path: "ui/swift/Catalog", exclude: ["out"]),
        .executableTarget(name: "ArchipelChatDemo", dependencies: ["ArchipelClient", "ArchipelUI", "ArchipelChatExample", "ArchipelSlate"], path: "ui/swift/Demo"),
        // An example to copy, kept compiling and tested: start the daemon from a macOS app.
        .target(name: "DaemonExample", dependencies: ["ArchipelClient"], path: "examples/swift", exclude: ["Tests"]),
        .testTarget(name: "ExamplesTests", dependencies: ["DaemonExample", "ArchipelClient"], path: "examples/swift/Tests"),
        .testTarget(name: "ArchipelClientTests", dependencies: ["ArchipelClient"], path: "clients/swift/Tests/ArchipelClientTests"),
        .testTarget(name: "ArchipelUITests", dependencies: ["ArchipelUI", "ArchipelChatExample"], path: "ui/swift/Tests/ArchipelUITests"),
        .testTarget(name: "ArchipelSlateTests", dependencies: ["ArchipelSlate", "ArchipelUI", "ArchipelChatExample"], path: "ui/themes/slate/swift/Tests/ArchipelSlateTests"),
    ],
    swiftLanguageModes: [.v5]
)
