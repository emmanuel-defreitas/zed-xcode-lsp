//! What runs outside the language-server loop: starting sourcekit-lsp with a build
//! server ready, adding the Inject package, and the hot-reload run task.

use crate::{envelope_error, envelope_ok, load_membership, parse, project_targets, sweetpad_json, syntax};
use serde_json::Value;
use std::io::{IsTerminal, Write};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// The package sweetpad's hot reload needs for SwiftUI views, and the oldest
/// release line the `@ObserveInjection` / `.enableInjection()` API is taken from.
const INJECT_URL: &str = "https://github.com/krzysztofzablocki/Inject";
const INJECT_FROM: &str = "1.0.0";

const BUILD_SERVER: &str = "buildServer.json";

/// The arguments of Tuist's `.target(…)` that come after `dependencies:`.
const TUIST_AFTER_DEPENDENCIES: &[&str] = &[
    "settings", "coreDataModels", "environmentVariables", "launchArguments", "additionalFiles", "buildRules",
    "mergedBinaryType", "mergeable", "onDemandResourcesTags", "metadata",
];

/// The arguments of SwiftPM's `Package(…)` that come after `dependencies:`.
const PACKAGE_AFTER_DEPENDENCIES: &[&str] =
    &["targets", "swiftLanguageModes", "swiftLanguageVersions", "cLanguageStandard", "cxxLanguageStandard"];

/// The xcodebuild arguments that keep build products where sweetpad looks for them.
/// With Xcode's build location set to Shared or Custom, xcodebuild writes products
/// to a folder sweetpad does not expect and the launch fails, so the per-project
/// location is asked for on each command.
pub fn xcodebuild_tail() -> Vec<String> {
    let style = Command::new("defaults")
        .args(["read", "com.apple.dt.Xcode", "IDEBuildLocationStyle"])
        .stderr(Stdio::null())
        .output()
        .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_string())
        .unwrap_or_default();
    // Unset means the default, which is the per-project location.
    if style.is_empty() || style == "Unique" {
        return Vec::new();
    }
    vec!["--".to_string(), "-IDEBuildLocationStyle=Unique".to_string()]
}

/// `args` followed by `xcodebuild_tail`, joined to a `--` tail already in `args`.
pub fn with_xcodebuild_tail(args: &[String]) -> Vec<String> {
    let mut all = args.to_vec();
    let tail = xcodebuild_tail();
    let skip = usize::from(all.iter().any(|arg| arg == "--"));
    all.extend(tail.into_iter().skip(skip));
    all
}

// ---- sourcekit-lsp ------------------------------------------------------------

/// Appends the patterns the project's `.gitignore` does not already have.
fn ignore_in_git(root: &Path, patterns: &[String]) -> Result<(), String> {
    let path = root.join(".gitignore");
    let mut text = std::fs::read_to_string(&path).unwrap_or_default();
    let missing: Vec<&String> = patterns
        .iter()
        .filter(|pattern| !text.lines().any(|line| line.trim().trim_matches('/') == pattern.trim_matches('/')))
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    for pattern in missing {
        text.push_str(pattern);
        text.push('\n');
    }
    std::fs::write(&path, text).map_err(|err| err.to_string())
}

/// Has sweetpad write `buildServer.json` for an Xcode project that has none, and
/// keeps it out of git. It goes in the project root: sourcekit-lsp reads it there
/// without asking the user to trust the workspace, which it does for `.bsp/`.
/// Returns whether a file was written.
fn ensure_build_server(root: &Path) -> Result<bool, String> {
    let in_bsp = std::fs::read_dir(root.join(".bsp")).is_ok_and(|mut entries| entries.next().is_some());
    if in_bsp {
        return Ok(false);
    }
    if root.join(BUILD_SERVER).exists() {
        // One written before prepares were reported, or by a copy of this program
        // that has since moved.
        report_prepares(&root.join(BUILD_SERVER))?;
        return Ok(false);
    }
    if !envelope_ok(&sweetpad_json(root, &["project", "info"])) {
        return Err("Run setup in an Xcode project root with sweetpad installed.".into());
    }
    let path = root.join(BUILD_SERVER);
    let written = sweetpad_json(root, &["bsp", "init", "--output-file", &path.to_string_lossy()]);
    if !envelope_ok(&written) {
        return Err(envelope_error(&written, "sweetpad bsp init failed"));
    }
    if !path.exists() {
        return Ok(false); // A Swift package: sourcekit-lsp supports it natively.
    }
    report_prepares(&path)?;
    ignore_in_git(root, &[format!("/{BUILD_SERVER}")])?;
    Ok(true)
}

/// The `argv` a sweetpad `buildServer.json` should have so that this program sits
/// in front of the build server (`zed-xcode-lsp bsp -- sweetpad bsp serve …`), or
/// `None` when it already has it or the file is another build server's.
fn reporting_argv(config: &Value, exe: &str) -> Option<Vec<Value>> {
    let argv = config.get("argv")?.as_array()?;
    let text = |at: usize| argv.get(at).and_then(Value::as_str);
    let ours = text(1) == Some("bsp")
        && text(2) == Some("--")
        && text(0).is_some_and(|program| Path::new(program).file_name() == Path::new(exe).file_name());
    if ours {
        return (text(0) != Some(exe)).then(|| {
            let mut moved = argv.clone();
            moved[0] = Value::from(exe);
            moved
        });
    }
    if config.get("name").and_then(Value::as_str) != Some("sweetpad") {
        return None;
    }
    let mut wrapped = vec![Value::from(exe), Value::from("bsp"), Value::from("--")];
    wrapped.extend(argv.iter().cloned());
    Some(wrapped)
}

/// Puts `zed-xcode-lsp bsp` in front of sweetpad's build server in `buildServer.json`,
/// so that the builds it runs to prepare the index show as progress in the editor.
fn report_prepares(path: &Path) -> Result<(), String> {
    let Ok(exe) = std::env::current_exe() else { return Ok(()) };
    let Some(mut config) = std::fs::read_to_string(path).ok().and_then(|text| serde_json::from_str::<Value>(&text).ok())
    else {
        return Ok(());
    };
    let Some(argv) = reporting_argv(&config, &exe.to_string_lossy()) else { return Ok(()) };
    config["argv"] = Value::Array(argv);
    let text = serde_json::to_string_pretty(&config).map_err(|err| err.to_string())?;
    std::fs::write(path, text + "\n").map_err(|err| format!("could not update {}: {err}", path.display()))
}

#[cfg(test)]
mod build_server_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_sweetpad_build_server_is_wrapped_once() {
        let exe = "/opt/bin/zed-xcode-lsp";
        let plain = json!({ "name": "sweetpad", "argv": ["/opt/homebrew/bin/sweetpad", "bsp", "serve", "--workspace", "/p/App.xcworkspace"] });
        let wrapped = reporting_argv(&plain, exe).unwrap();
        let expected = json!([exe, "bsp", "--", "/opt/homebrew/bin/sweetpad", "bsp", "serve", "--workspace", "/p/App.xcworkspace"]);
        assert_eq!(Value::Array(wrapped.clone()), expected);
        let done = json!({ "name": "sweetpad", "argv": wrapped });
        assert!(reporting_argv(&done, exe).is_none());
        // The program was installed somewhere else since: only its path changes.
        let moved = reporting_argv(&done, "/new/zed-xcode-lsp").unwrap();
        assert_eq!(moved[0], "/new/zed-xcode-lsp");
        assert_eq!(moved.len(), 8);
    }

    #[test]
    fn another_build_server_is_left_alone() {
        let other = json!({ "name": "xcode build server", "argv": ["/usr/local/bin/xcode-build-server"] });
        assert!(reporting_argv(&other, "/opt/bin/zed-xcode-lsp").is_none());
        assert!(reporting_argv(&json!({ "name": "sweetpad" }), "/opt/bin/zed-xcode-lsp").is_none());
    }
}

/// Explicit terminal command. Opening a source file must never run project setup.
pub fn setup_project(args: &[String]) -> i32 {
    if !args.is_empty() {
        eprintln!("Usage: zed-xcode-lsp setup (run in the Xcode project root)");
        return 2;
    }
    let result = std::env::current_dir().map_err(|err| err.to_string())
        .and_then(|root| ensure_build_server(&root));
    match result {
        Ok(true) => println!("Created {BUILD_SERVER} and updated .gitignore. Restart the language servers in Zed."),
        Ok(false) => println!("No new build server configuration was needed. Restart the language servers if an existing configuration was updated."),
        Err(err) => {
            eprintln!("Xcode setup failed: {err}");
            return 1;
        }
    }
    0
}

pub fn sourcekit(args: &[String]) -> i32 {
    let split = args.iter().position(|arg| arg == "--").unwrap_or(args.len());
    let (own, passed) = (&args[..split], args.get(split + 1..).unwrap_or(&[]));
    if own.iter().any(|arg| arg == "--reference-lenses") {
        return crate::references::serve(passed).unwrap_or_else(|err| {
            eprintln!("Could not run SourceKit-LSP with reference lenses: {err}");
            5
        });
    }
    // `exec` returns only when the program could not be started.
    let _ = Command::new("sourcekit-lsp").args(passed).exec();
    let err = Command::new("/usr/bin/xcrun").arg("sourcekit-lsp").args(passed).exec();
    eprintln!("zed-xcode-lsp: could not start sourcekit-lsp: {err}");
    5
}

// ---- the Inject package ---------------------------------------------------------

/// Runs a tool to completion. Quiet runs keep the output for the error message;
/// the others let it through to the terminal.
fn run_tool(dir: &Path, program: &str, args: &[&str], quiet: bool) -> Result<(), String> {
    let mut command = Command::new(program);
    command.args(args).current_dir(dir).stdin(Stdio::null());
    let failed = |detail: &str| format!("`{program} {}` failed{detail}", args.join(" "));
    if quiet {
        let output = command.output().map_err(|err| failed(&format!(": {err}")))?;
        if output.status.success() {
            return Ok(());
        }
        let text = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let last = text.lines().last().unwrap_or("").to_string();
        return Err(failed(&format!(": {last}")));
    }
    eprintln!("$ {program} {}", args.join(" "));
    match command.status() {
        Ok(status) if status.success() => Ok(()),
        Ok(_) => Err(failed("")),
        Err(err) => Err(failed(&format!(": {err}"))),
    }
}

/// The `Project.swift` manifests under `root`, nearest first.
fn tuist_manifests(root: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut level = vec![root.to_path_buf()];
    for _ in 0..5 {
        let mut next = Vec::new();
        for dir in level {
            let Ok(entries) = std::fs::read_dir(&dir) else { continue };
            for entry in entries.flatten() {
                let (path, name) = (entry.path(), entry.file_name().to_string_lossy().to_string());
                let skipped = name.contains('.') || matches!(name.as_str(), "Derived" | "Tuist" | "node_modules");
                if path.is_dir() && !skipped {
                    next.push(path);
                } else if name == "Project.swift" {
                    found.push(path);
                }
            }
        }
        level = next;
    }
    found
}

/// `Tuist/Package.swift` with Inject among its dependencies, given what the file
/// holds now, if anything.
fn tuist_package_with_inject(existing: Option<&str>, name: &str) -> Result<String, String> {
    let dependency = format!(".package(url: \"{INJECT_URL}\", from: \"{INJECT_FROM}\")");
    let Some(existing) = existing else {
        return Ok(format!(
            "// swift-tools-version: 6.0\nimport PackageDescription\n\nlet package = Package(\n    name: \"{name}\",\n    dependencies: [\n        {dependency},\n    ]\n)\n"
        ));
    };
    if existing.contains(INJECT_URL) {
        return Ok(existing.to_string());
    }
    syntax::add_to_call_array(existing, |callee, _| callee == "Package", "dependencies", &dependency, PACKAGE_AFTER_DEPENDENCIES)
        .ok_or_else(|| format!("could not find `Package(…)` in the package manifest; add `{dependency}` to its dependencies by hand"))
}

/// Declares Inject in a Tuist project's manifests and regenerates it. Editing
/// the generated `.xcodeproj` would be undone by the next `tuist generate`.
fn tuist_add_inject(root: &Path, target: &str, quiet: bool) -> Result<(), String> {
    let quoted = format!("\"{target}\"");
    let is_target = |callee: &str, arguments: &[(&str, &str)]| {
        (callee.ends_with(".target") || callee == "Target")
            && arguments.contains(&("name", quoted.as_str()))
            && arguments.iter().any(|(name, _)| *name == "product")
    };
    let dependency = ".external(name: \"Inject\")";
    let by_hand = format!("add `{dependency}` to the target's dependencies and the Inject package to Tuist/Package.swift by hand");

    let mut edited = None;
    for manifest in tuist_manifests(root) {
        let Ok(text) = std::fs::read_to_string(&manifest) else { continue };
        let Some(with_inject) = syntax::add_to_call_array(&text, is_target, "dependencies", dependency, TUIST_AFTER_DEPENDENCIES) else {
            continue;
        };
        if with_inject != text {
            std::fs::write(&manifest, with_inject).map_err(|err| format!("write {}: {err}", manifest.display()))?;
        }
        edited = Some(manifest);
        break;
    }
    let manifest = edited.ok_or_else(|| format!("no Project.swift here declares {target} as `.target(name: {quoted}, …)`; {by_hand}"))?;
    let manifest_dir = manifest.parent().unwrap_or(root);
    let tuist_root = manifest_dir
        .ancestors()
        .take_while(|dir| dir.starts_with(root))
        .find(|dir| dir.join("Tuist.swift").exists() || dir.join("Tuist").is_dir())
        .unwrap_or(manifest_dir);

    let root_package = tuist_root.join("Package.swift");
    let package = if root_package.exists() { root_package } else { tuist_root.join("Tuist").join("Package.swift") };
    let existing = std::fs::read_to_string(&package).ok();
    let name = tuist_root.file_name().map(|name| name.to_string_lossy().to_string()).unwrap_or_else(|| target.to_string());
    let with_inject = tuist_package_with_inject(existing.as_deref(), &name)?;
    if existing.as_deref() != Some(with_inject.as_str()) {
        if let Some(dir) = package.parent() {
            std::fs::create_dir_all(dir).map_err(|err| format!("create {}: {err}", dir.display()))?;
        }
        std::fs::write(&package, with_inject).map_err(|err| format!("write {}: {err}", package.display()))?;
    }

    run_tool(tuist_root, "tuist", &["install"], quiet)?;
    run_tool(tuist_root, "tuist", &["generate", "--no-open"], quiet)
}

/// Links the Inject package into `target`: through sweetpad for a hand-kept
/// Xcode project, through the manifests for one that Tuist generates.
pub fn add_inject(root: &Path, target: &str, quiet: bool) -> Result<(), String> {
    let added = sweetpad_json(
        root,
        &["dependency", "add", INJECT_URL, "--from", INJECT_FROM, "--product", "Inject", "--target", target],
    );
    if envelope_ok(&added) {
        return Ok(());
    }
    let error = envelope_error(&added, "sweetpad dependency add failed");
    if error.contains("generated by Tuist") {
        return tuist_add_inject(root, target, quiet);
    }
    Err(error)
}

/// The targets that link the Inject package, when sweetpad can list dependencies.
pub fn inject_links(root: &Path) -> Option<Vec<String>> {
    let dependencies = sweetpad_json(root, &["dependency", "list"]);
    if !envelope_ok(&dependencies) {
        return None;
    }
    Some(
        dependencies
            .as_ref()
            .and_then(|envelope| envelope.pointer("/data/direct"))
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|package| package["identity"] == "inject")
            .filter_map(|package| package["links"].as_array())
            .flatten()
            .filter_map(|link| link["target"].as_str().map(str::to_string))
            .collect(),
    )
}

// ---- the hot-reload run task -----------------------------------------------------

/// A source file with SwiftUI views that hot reload cannot redraw yet.
struct PlainFile {
    path: PathBuf,
    target: String,
    text: String,
    plan: syntax::InjectionPlan,
}

/// The app's files whose SwiftUI views lack the Inject annotations. `None` when
/// some view already has them (the project is set up) or nothing can be told.
fn plain_views(root: &Path) -> Option<Vec<PlainFile>> {
    let info = sweetpad_json(root, &["project", "info"]).filter(|envelope| envelope["ok"] == true)?;
    let members = load_membership(root, &info)?;
    let mut plain = Vec::new();
    for member in members.iter().filter(|member| !parse::is_test_target(&member.target)) {
        for path in member.sources() {
            let Ok(text) = std::fs::read_to_string(&path) else { continue };
            if text.contains("@ObserveInjection") || text.contains(".enableInjection(") {
                return None;
            }
            let plan = syntax::plan_injection(&text);
            if !plan.views.is_empty() {
                plain.push(PlainFile { path, target: member.target.clone(), text, plan });
            }
        }
    }
    Some(plain)
}

fn confirm(question: &str) -> bool {
    if !std::io::stdin().is_terminal() {
        eprintln!("{question} (not asked: this is not an interactive terminal)");
        return false;
    }
    eprint!("{question} [Y/n] ");
    let _ = std::io::stderr().flush();
    let mut answer = String::new();
    if std::io::stdin().read_line(&mut answer).is_err() {
        return false;
    }
    matches!(answer.trim().to_lowercase().as_str(), "" | "y" | "yes")
}

/// Shows what SwiftUI hot reload needs when no view in the app has it, and does
/// the setup if the user agrees.
fn offer_hot_reload_setup(root: &Path) {
    let Some(plain) = plain_views(root).filter(|plain| !plain.is_empty()) else { return };
    let canonical_root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let relative = |path: &Path| path.strip_prefix(&canonical_root).or_else(|_| path.strip_prefix(root)).unwrap_or(path).display().to_string();
    let mut targets: Vec<&str> = plain.iter().map(|file| file.target.as_str()).collect();
    targets.sort();
    targets.dedup();
    let linked = inject_links(root).unwrap_or_default();
    let unlinked: Vec<&str> = targets.iter().copied().filter(|target| !linked.iter().any(|link| link == target)).collect();

    eprintln!("Hot reload is not set up for SwiftUI in this project.");
    eprintln!();
    eprintln!("sweetpad injects each saved file into the running app, but a SwiftUI view is only");
    eprintln!("redrawn when it has `@ObserveInjection var inject` and `.enableInjection()`, which");
    eprintln!("come from the Inject package ({INJECT_URL}).");
    eprintln!("No view has them yet:");
    for file in &plain {
        let names: Vec<&str> = file.plan.views.iter().map(|view| view.name.as_str()).collect();
        eprintln!("  {}  ({})", relative(&file.path), names.join(", "));
    }
    eprintln!();
    eprintln!("Setting it up will:");
    if !unlinked.is_empty() {
        eprintln!("  - add the Inject package to {}", unlinked.join(", "));
    }
    eprintln!("  - add `import Inject`, the property and the modifier to the views above");
    eprintln!();
    if !confirm("Set up hot reload now?") {
        eprintln!("Running without it: SwiftUI views will not redraw on save.");
        eprintln!();
        return;
    }

    for target in unlinked {
        if let Err(err) = add_inject(root, target, false) {
            eprintln!("Could not add Inject to {target}: {err}");
            eprintln!("No file was changed. Running without hot reload for SwiftUI views.");
            eprintln!();
            return;
        }
        eprintln!("Added the Inject package to {target}.");
    }
    for file in &plain {
        match std::fs::write(&file.path, syntax::apply(&file.text, &file.plan.edits)) {
            Ok(()) => eprintln!("Edited {}", relative(&file.path)),
            Err(err) => eprintln!("Could not edit {}: {err}", relative(&file.path)),
        }
        for view in &file.plan.views {
            if let Some(manual) = &view.manual {
                eprintln!("  {}: {manual}", view.name);
            }
        }
    }
    eprintln!();
}

/// `zed-xcode-lsp run [--hot] [ARGS]`: `sweetpad run`, which with `--hot` first makes
/// sure SwiftUI views can be redrawn.
pub fn run(args: &[String]) -> i32 {
    let root = std::env::current_dir().unwrap_or_default();
    if args.iter().any(|arg| arg == "--hot") {
        offer_hot_reload_setup(&root);
    }
    let args = with_xcodebuild_tail(args);
    eprintln!("$ sweetpad run {}", args.join(" "));
    let err = Command::new("sweetpad").arg("run").args(&args).exec();
    eprintln!("zed-xcode-lsp: could not start sweetpad: {err}");
    5
}

/// The targets of the project in `root`.
pub fn targets(root: &Path) -> Result<Vec<String>, String> {
    let info = sweetpad_json(root, &["project", "info"]);
    if !envelope_ok(&info) {
        return Err(envelope_error(&info, "sweetpad found no project here"));
    }
    Ok(project_targets(&info.unwrap_or_default()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gitignore_gains_only_the_missing_patterns() {
        let root = std::env::temp_dir().join(format!("zed-xcode-lsp-ignore-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join(".gitignore"), "build/\n/.bsp").unwrap();
        let patterns = [".bsp/".to_string(), "/buildServer.json".to_string()];
        ignore_in_git(&root, &patterns).unwrap();
        ignore_in_git(&root, &patterns).unwrap();
        let text = std::fs::read_to_string(root.join(".gitignore")).unwrap();
        std::fs::remove_dir_all(&root).unwrap();
        assert_eq!(text, "build/\n/.bsp\n/buildServer.json\n");
    }

    #[test]
    fn tuist_package_manifest() {
        let created = tuist_package_with_inject(None, "App").unwrap();
        assert!(created.contains("name: \"App\"") && created.contains(INJECT_URL), "{created}");
        assert_eq!(tuist_package_with_inject(Some(&created), "App").unwrap(), created, "already declared");

        let existing = "import PackageDescription\n\nlet package = Package(\n    name: \"App\",\n    dependencies: [\n        .package(url: \"https://example.com/other\", from: \"2.0.0\"),\n    ]\n)\n";
        let added = tuist_package_with_inject(Some(existing), "App").unwrap();
        assert!(added.contains(&format!("dependencies: [\n        .package(url: \"{INJECT_URL}\", from: \"{INJECT_FROM}\"),\n        .package(url: \"https://example.com/other\"")), "{added}");

        let bare = tuist_package_with_inject(Some("let package = Package(\n    name: \"App\"\n)\n"), "App").unwrap();
        assert!(bare.contains("    name: \"App\",\n    dependencies: [.package(url:"), "{bare}");
    }
}
