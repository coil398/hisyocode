// swift-tools-version: 6.0
import PackageDescription

let package = Package(
    name: "HisyocodeKit",
    platforms: [.iOS(.v17), .macOS(.v14)],
    products: [.library(name: "HisyocodeKit", targets: ["HisyocodeKit"])],
    targets: [
        .target(name: "HisyocodeKit"),
        .testTarget(name: "HisyocodeKitTests", dependencies: ["HisyocodeKit"], resources: [.copy("Fixtures")])
    ]
)
