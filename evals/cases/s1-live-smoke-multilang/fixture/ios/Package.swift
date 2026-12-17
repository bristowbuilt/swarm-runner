// swift-tools-version: 5.9
// contract-version: 0.1.0
import PackageDescription

let package = Package(
    name: "SmokeKit",
    platforms: [
        .macOS(.v13),
        .iOS(.v16),
    ],
    products: [
        .library(name: "SmokeKit", targets: ["SmokeKit"]),
    ],
    targets: [
        .target(name: "SmokeKit"),
        .testTarget(name: "SmokeKitTests", dependencies: ["SmokeKit"]),
    ]
)
