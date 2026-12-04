import ProjectDescription

let project = Project(
    name: "TodoApp",
    targets: [
        .target(
            name: "TodoApp",
            destinations: .macOS,
            product: .app,
            bundleId: "dev.example.TodoApp",
            deploymentTargets: .macOS("14.0"),
            infoPlist: .default,
            buildableFolders: ["TodoApp/Sources"],
            dependencies: [.external(name: "Inject")]
        ),
        .target(
            name: "TodoAppTests",
            destinations: .macOS,
            product: .unitTests,
            bundleId: "dev.example.TodoAppTests",
            deploymentTargets: .macOS("14.0"),
            infoPlist: .default,
            buildableFolders: ["TodoAppTests"],
            dependencies: [.target(name: "TodoApp")]
        ),
    ]
)
