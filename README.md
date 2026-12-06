![Xcode, Swift and Zed logos alongside the title Swift in Zed](docs/images/banner.png)

# Swift and Xcode in Zed

Complete and navigate Swift in Zed. Build, run, test and debug Xcode projects with SweetPad.

## Install in Zed

1. On macOS, install Zed, Xcode and Rust via rustup. Build the helper from your checkout.

   ```sh
   git clone https://github.com/emmanuel-defreitas/zed-xcode-lsp.git
   cd zed-xcode-lsp
   rustup target add wasm32-wasip2
   cargo install --locked --force --path crates/zed-xcode-lsp
   ```

2. Install the tools for the features you use.

   ```sh
   brew install sweetpad-dev/tap/sweetpad  # Xcode builds, runs and tests
   brew install swiftlint                  # Inline lint diagnostics
   ```

3. In Zed, uninstall the standalone **Swift** extension if present. Press **⌘⇧P** → **zed: install dev extension** → select the checkout. Keep that folder on disk.
4. Open the folder containing `Package.swift`, `.xcodeproj` or `.xcworkspace`. Swift packages are ready to index. For Xcode, use helper v0.1.1 or later and run the following command once in the project root, then restart the language servers in Zed. Setup creates `buildServer.json` and adds it to `.gitignore` when needed.

   ```sh
   zed-xcode-lsp setup
   ```

## Inside Zed

### Click a reference count

![Two clickable reference counts above a Swift type and function](docs/images/code-lens.png)

Click **2 references** to open both usages. Enable counts in `.zed/settings.json` and restart the language servers. Reference lenses require helper version 0.1.0 or later.

```json
{
  "code_lens": "on",
  "lsp": {
    "zed-xcode-lsp": {
      "initialization_options": { "referenceLenses": true }
    }
  }
}
```

### Complete a SwiftUI modifier

![Typing .pad on Text opens a menu of padding overloads](docs/images/autocomplete.png)

```swift
Text("Home").padding(.horizontal, 16)
```

### Fix a lint warning

![SwiftLint highlights a trailing semicolon on the return statement](docs/images/swiftlint.png)

Place the cursor on the warning and press **⌘.** for SwiftLint fixes.

### Read highlighted Swift

![A SwiftUI view with highlighted keywords, types, strings and modifiers](docs/images/syntax-highlighting.png)

## Build and debug

In an Xcode target’s Swift file, press **⌘.** for **Build** or **Run**. To launch the selected scheme in Zed’s debugger, add this to `.zed/debug.json`.

```json
[
  {
    "label": "Debug app",
    "adapter": "zed-xcode-lsp",
    "request": "launch",
    "cwd": "$ZED_WORKTREE_ROOT"
  }
]
```

## Contribute

Branch from `dev` and run the CI checks from the repository root.

```sh
git switch -c fix/lint-range origin/dev
cargo test --locked --manifest-path crates/zed-xcode-lsp/Cargo.toml
cargo clippy --locked --manifest-path crates/zed-xcode-lsp/Cargo.toml -- -D warnings
cargo build --locked --target wasm32-wasip2
```

Test the change in Zed, then open a PR against `dev` with a title like `fix: refresh lint warnings`. [PR checks](.github/workflows/pr.yml)

## Credits

- **Editor** · [Zed’s Swift extension](https://github.com/zed-extensions/swift) ([Apache-2.0 notice](licenses/zed-extensions-swift-LICENSE)), [Zed extension API](https://crates.io/crates/zed_extension_api), [SourceKit-LSP](https://github.com/swiftlang/sourcekit-lsp), [Tree-sitter](https://github.com/tree-sitter/tree-sitter), [Swift grammar](https://github.com/alex-pinkus/tree-sitter-swift)
- **Developer tools** · [SweetPad](https://github.com/sweetpad-dev), [SwiftLint](https://github.com/realm/SwiftLint), [Inject](https://github.com/krzysztofzablocki/Inject), [LLDB DAP](https://lldb.llvm.org/use/lldbdap.html)
- **Rust packages** · [lsp-server](https://crates.io/crates/lsp-server), [crossbeam-channel](https://crates.io/crates/crossbeam-channel), [serde_json](https://crates.io/crates/serde_json), [url](https://crates.io/crates/url)
- **Artwork** · Xcode and Swift marks by Apple, Swift artwork via [Devicon](https://github.com/devicons/devicon), Zed icon by [Zed Industries](https://zed.dev).

## License

The extension is licensed under [Apache-2.0](LICENSE).
