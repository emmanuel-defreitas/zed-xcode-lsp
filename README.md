# zed-xcode-lsp

Swift and Xcode projects in Zed: completion from sourcekit-lsp, and builds, tests, hot
reload, swiftlint and debugging through the `sweetpad` CLI. It is a single extension. It
includes the Swift language and sourcekit-lsp start-up from Zed's Swift extension
(Apache-2.0, see `licenses/`), so it replaces that extension and the two must not be
installed together.

| Feature | Provided by |
|---|---|
| Syntax, outline, gutter test buttons | the Swift language in `languages/swift` |
| Completion, hover, go-to-definition | sourcekit-lsp, started through `zed-xcode-lsp sourcekit` |
| Whole-project build errors and warnings | `zed-xcode-lsp`, from `sweetpad build` |
| Lint, with quick fixes | `zed-xcode-lsp`, from `swiftlint` on open and save |
| Build / Run / Run Test code lenses | `zed-xcode-lsp` |
| Test and hot-reload tasks | `languages/swift/tasks.json`, calling `zed-xcode-lsp test` and `zed-xcode-lsp run --hot` |
| Hot-reload setup for SwiftUI views | `zed-xcode-lsp run --hot`, hints, and a code action |
| Debugging | `zed-xcode-lsp` adapter (`sweetpad dap`) for schemes, `Swift` adapter (`lldb-dap`) for packages |

## Requirements

- Zed, without the Swift extension (uninstall it first)
- Xcode, for sourcekit-lsp
- `sweetpad` on `PATH` (`brew install sweetpad-dev/tap/sweetpad`)
- `swiftlint` on `PATH`, if you want lint diagnostics
- Rust via rustup, to build the extension (and the language server, if you build it yourself)

## Install

In Zed run `zed: install dev extension` and pick this directory. It is listed as
`zed-xcode-lsp`. The extension finds
`zed-xcode-lsp` in this order: `lsp.zed-xcode-lsp.binary.path` from settings, `zed-xcode-lsp` on `PATH`,
then the latest release from this repository, which it downloads on first use.

To use a build of your own instead:

```sh
cargo install --path crates/zed-xcode-lsp     # puts zed-xcode-lsp on PATH
```

## Settings

```json
{
  "code_lens": "on",
  "lsp": {
    "zed-xcode-lsp": {
      "initialization_options": { "buildOnSave": false, "suggestInjection": true }
    }
  }
}
```

- `code_lens` is off by default in Zed; without it the Build / Run / Test lenses are hidden.
  The same commands are available from the code actions menu, in the files they apply to.
- `buildOnSave` rebuilds on every save. It is off by default because Xcode builds are slow.
- `suggestInjection` flags SwiftUI views that sweetpad's hot reload cannot redraw. When
  unset it follows the project: on if `sweetpad.toml` has `[run] hot = true`, off otherwise.
- `lsp.zed-xcode-lsp.binary.path` points at a specific `zed-xcode-lsp` binary.

## Using it

- Open a folder containing an `.xcodeproj` or `.xcworkspace`. sourcekit-lsp is started
  through `zed-xcode-lsp sourcekit`, which first has sweetpad write `buildServer.json` in the
  project root if the project has no build server configuration, and adds it to
  `.gitignore`. Completion therefore works on the first start, with nothing to accept. The
  file is in the root and not in `.bsp/` because sourcekit-lsp asks you to trust the
  workspace before it reads `.bsp/`. An existing `.bsp/` configuration is left in charge.
- Before it can index, sourcekit-lsp has sweetpad build the targets, which takes minutes
  the first time. The status bar shows it as "Preparing Xcode targets" with the target and
  the time so far. For that, the `buildServer.json` starts sweetpad's build server through
  `zed-xcode-lsp bsp`, and one written by an earlier version is updated on the next start.
- Code actions (`cmd-.`) in a Swift file, offered only where they apply:
  - Build, Select Scheme, Select Destination: the file is compiled by a target.
  - Run: the file is compiled by a target that is not a test target.
  - Test: the file is in a target and declares a test suite or test function.

  Membership comes from `sweetpad pbxproj membership list` (explicit files and
  synchronized folders) and is re-read after each build. A Swift file that no target
  compiles gets none of these. The scheme is remembered by sweetpad; the destination lasts
  for the session.
- On a swiftlint diagnostic, code actions offer "Disable swiftlint rule … for this line" and
  "Fix all auto-fixable swiftlint issues in this file". The fix is applied to the open
  buffer as one undoable edit; it covers only the rules swiftlint can correct itself.
- The gutter test buttons list "Xcode: test …" next to `swift test`. The Xcode entries run
  `zed-xcode-lsp test`, which works out the test target and calls `sweetpad test`.
- The task "Xcode: run with hot reload" (`task: spawn` in a Swift file) runs
  `zed-xcode-lsp run --hot`. When no SwiftUI view in the app has `@ObserveInjection` or
  `.enableInjection()`, it first explains in the terminal what hot reload needs, lists the
  views, and asks whether to set it up: it then adds the Inject package to the app target
  and the annotations to every view, and starts `sweetpad run --hot`. Once any view has the
  annotations it starts the app straight away.
- "Make this file hot-reloadable" (code action in any file with a SwiftUI view that lacks
  it) adds `import Inject`, `@ObserveInjection var inject` to each view and
  `.enableInjection()` to each body. When the file's target does not link the
  [Inject](https://github.com/krzysztofzablocki/Inject) package, the action is titled "Add
  the Inject package and …" and first adds the package to that target. For a project that
  Tuist generates, the package is declared in `Tuist/Package.swift` and in the target's
  `dependencies:` in `Project.swift`, followed by `tuist install` and `tuist generate`. For
  other projects it is `sweetpad dependency add`. If that fails (for example on an XcodeGen
  project, where the package belongs in `project.yml`) the file is left unchanged.
- Build diagnostics are those of the last build. They are replaced when the next build ends.
- To debug, add to `.zed/debug.json`:

  ```json
  [{ "label": "Debug app", "adapter": "zed-xcode-lsp", "request": "launch", "cwd": "$ZED_WORKTREE_ROOT" }]
  ```

  sweetpad builds the remembered scheme and launches its app under lldb.

## Limits

- Code lenses and hot-reload edits are read from a tree-sitter parse of the file. A test's target is taken from a directory
  named like a target, or from the only target ending in `Tests`; with neither, test lenses
  are not shown.
- Gutter tests run on sweetpad's remembered destination, not the one picked with Select
  Destination, because they run as a separate process.
- The bundled tasks appear in every Swift file, including Swift packages that have no
  Xcode project, where the Xcode entries fail with "sweetpad found no project here".
- The Tuist path edits a target written as `.target(name: "…", product: …)` in a
  `Project.swift`. Targets built by helper functions have to be edited by hand.
- When Xcode's build location is Shared or Custom, `zed-xcode-lsp` passes
  `-IDEBuildLocationStyle=Unique` to its builds, runs and tests, because sweetpad (0.1.36)
  looks for the app in the per-project folder and the launch fails otherwise. `sweetpad`
  typed by hand needs `-- -IDEBuildLocationStyle=Unique` in that case.
- The hot-reload action appends `.enableInjection()` to a single-expression body or to the
  expression of a single `return`, and wraps a body with branches or several views in
  `Group { … }`. It leaves the modifier to you, with a hint saying why, when the body uses
  `guard`, returns from several places, or mixes branches into one line.
- A view is recognised by a literal `View` conformance, on the type or on an extension in
  the same file. Conformance through a typealias or a protocol refining `View` is not seen.
- `sweetpad dependency add` (0.1.36) does not link the product into a target that has no
  Frameworks build phase; the build then fails with undefined `Inject` symbols.
- UIKit and AppKit code needs no changes for hot reload.
- A code lens cannot start Zed's debugger, so there is no "Debug" lens.
- Scheme and destination pickers show at most 8 entries.
- `sweetpad dap` debugs app targets; a command-line tool target fails with
  "could not find a launchable .app".

## Development

```sh
cd crates/zed-xcode-lsp && cargo test          # parser tests
cargo build --target wasm32-wasip2         # the extension, from the repository root
scripts/release.sh                         # build, tag and publish zed-xcode-lsp at its Cargo.toml version
```

The extension downloads the release asset named `*macos-universal.tar.gz` without signing
in, so releases have to be readable anonymously: that requires a public repository.
