// swift-tools-version: 5.9
import PackageDescription

let package = Package(
  name: "Hisyocode",
  platforms: [.macOS(.v14)],
  products: [
    .executable(name: "Hisyocode", targets: ["Hisyocode"]),
  ],
  targets: [
    .executableTarget(
      name: "Hisyocode",
      path: "Sources"
    ),
  ]
)
