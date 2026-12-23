// swift-tools-version: 6.2
import PackageDescription

// The Blood engine is built by `make blood-dylib` into ../core-blood/build/libsquish_core.dylib.
let coreLibDir = Context.packageDirectory + "/../core-blood/build"

let package = Package(
    name: "Squish",
    platforms: [.macOS(.v26)],
    dependencies: [
        .package(url: "https://github.com/sparkle-project/Sparkle", .upToNextMinor(from: "2.9.6")),
    ],
    targets: [
        .systemLibrary(name: "CSquishCore", path: "Sources/CSquishCore"),
        .executableTarget(
            name: "Squish",
            dependencies: ["CSquishCore", .product(name: "Sparkle", package: "Sparkle")],
            path: "Sources/Squish",
            swiftSettings: [
                .defaultIsolation(MainActor.self),
                .enableUpcomingFeature("NonisolatedNonsendingByDefault"),
            ],
            linkerSettings: [
                .unsafeFlags(["-L", coreLibDir, "-Xlinker", "-rpath", "-Xlinker", "@executable_path/../Frameworks", "-Xlinker", "-rpath", "-Xlinker", coreLibDir]),
                .linkedLibrary("squish_core"),
                // The engine decodes HEIC/AVIF and encodes AVIF with ImageIO's C API.
                .linkedFramework("ImageIO"),
                .linkedFramework("CoreGraphics"),
            ]
        ),
        .testTarget(
            name: "SquishTests",
            dependencies: ["Squish"],
            path: "Tests/SquishTests",
            swiftSettings: [
                .defaultIsolation(MainActor.self),
                .enableUpcomingFeature("NonisolatedNonsendingByDefault"),
            ]
        ),
    ]
)
