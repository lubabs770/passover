// swift-tools-version:5.9
import PackageDescription

let package = Package(
    name: "passoverd",
    platforms: [.macOS(.v14)],
    targets: [
        .executableTarget(
            name: "passoverd",
            linkerSettings: [
                .linkedFramework("ScreenCaptureKit"),
                .linkedFramework("VideoToolbox"),
                .linkedFramework("ApplicationServices"),
            ]
        )
    ]
)
