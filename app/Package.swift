// swift-tools-version: 6.0
// SPDX-License-Identifier: GPL-3.0-or-later
// Build with scripts/build-app.sh, which builds the Rust static library first.
import PackageDescription

let package = Package(
    name: "Xenora",
    platforms: [.macOS(.v14)],
    targets: [
        .systemLibrary(name: "CXenora", path: "Sources/CXenora"),
        .executableTarget(
            name: "Xenora",
            dependencies: ["CXenora"],
            resources: [.process("Resources")],
            linkerSettings: [
                // Native libraries the Rust static library references: zlib for
                // DirectStorage inflate and Accelerate for the vDSP/vImage kernels.
                .linkedLibrary("z"),
                .linkedFramework("Accelerate"),
            ]
        ),
        .testTarget(name: "XenoraTests", dependencies: ["Xenora"]),
    ]
)
