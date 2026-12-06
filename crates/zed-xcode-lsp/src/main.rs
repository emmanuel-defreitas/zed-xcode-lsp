//! zed-xcode-lsp: a companion language server for Xcode projects.
//!
//! sourcekit-lsp does completion and live errors. This server adds what it does not:
//! whole-project build issues from sweetpad, swiftlint diagnostics, and code lenses
//! that build, run and test through sweetpad.

mod bsp;
mod framing;
mod references;
mod parse;
mod setup;
mod syntax;

use crossbeam_channel::{select, unbounded, Sender};
use lsp_server::{Connection, Message, Notification, Request, RequestId, Response};
use parse::{BuildEvent, Diag};
use syntax::LensKind;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use url::Url;

const CMD_BUILD: &str = "xcode.build";
const CMD_RUN: &str = "xcode.run";
const CMD_TEST: &str = "xcode.test";
const CMD_SELECT_SCHEME: &str = "xcode.selectScheme";
const CMD_SELECT_DESTINATION: &str = "xcode.selectDestination";
const CMD_FIX_LINT: &str = "xcode.fixLint";
const CMD_MAKE_INJECTABLE: &str = "xcode.makeInjectable";

const COMMANDS: &[&str] = &[
    CMD_BUILD, CMD_RUN, CMD_TEST, CMD_SELECT_SCHEME, CMD_SELECT_DESTINATION, CMD_FIX_LINT, CMD_MAKE_INJECTABLE,
];

/// Diagnostic code of the hot-reload hints.
const HOT_RELOAD_CODE: &str = "hot-reload";

/// How many choices to offer in a prompt; Zed renders each as a button.
const MAX_CHOICES: usize = 8;

/// Results that worker threads hand back to the main loop.
enum Work {
    Lint { uri: Url, diags: Vec<Diag> },
    /// `job` is false for diagnostics read back from an earlier build, which never
    /// held the build slot. `announce` is false for builds the user did not ask for.
    BuildFinished { label: &'static str, diags: Vec<Diag>, ok: bool, message: Option<String>, job: bool, announce: bool },
    TestFinished(Option<Value>),
    Targets(Vec<String>),
    /// What each target compiles; `None` when sweetpad could not say.
    Membership(Option<Vec<parse::Membership>>),
    /// The targets the Inject package is linked into.
    InjectLinks(Vec<String>),
    InjectAdded { uri: Url, target: String, error: Option<String> },
}

/// What a `window/showMessageRequest` we sent was asking.
enum Prompt {
    /// Which target to link Inject into, for the file being made hot-reloadable.
    InjectTarget(Url),
    Scheme,
    Destination(Vec<(String, String)>),
}

struct Server {
    conn: Connection,
    root: PathBuf,
    canonical_root: PathBuf,
    docs: HashMap<Url, String>,
    build_diags: HashMap<Url, Vec<Value>>,
    lint_diags: HashMap<Url, Vec<Value>>,
    targets: Vec<String>,
    /// Which files each target compiles; `None` until sweetpad has reported it.
    membership: Option<Vec<parse::Membership>>,
    /// Targets that link the Inject package; `None` until sweetpad has reported them.
    inject_links: Option<Vec<String>>,
    /// A `--on` reference chosen through "Select Destination"; sweetpad's own
    /// remembered destination applies when this is `None`.
    destination: Option<String>,
    build_on_save: bool,
    /// Whether to flag SwiftUI views that hot reload cannot redraw.
    suggest_injection: bool,
    busy: Arc<AtomicBool>,
    work: Sender<Work>,
    prompts: HashMap<RequestId, Prompt>,
    next_request: i32,
}

fn main() {
    if std::env::args().nth(1).as_deref() == Some("--version") {
        println!("zed-xcode-lsp {}", env!("CARGO_PKG_VERSION"));
        return;
    }
    let args: Vec<String> = std::env::args().skip(1).collect();
    // Subcommands for the editor's tasks and for starting sourcekit-lsp.
    match args.first().map(String::as_str) {
        Some("test") => std::process::exit(run_gutter_test(&args[1..])),
        Some("run") => std::process::exit(setup::run(&args[1..])),
        Some("setup") => std::process::exit(setup::setup_project(&args[1..])),
        Some("sourcekit") => std::process::exit(setup::sourcekit(&args[1..])),
        Some("bsp") => std::process::exit(bsp::serve(&args[1..])),
        _ => {}
    }
    let (conn, io_threads) = Connection::stdio();
    let capabilities = json!({
        "textDocumentSync": { "openClose": true, "change": 1, "save": true },
        "codeLensProvider": { "resolveProvider": false },
        "codeActionProvider": true,
        "executeCommandProvider": { "commands": COMMANDS },
    });
    let params = match conn.initialize(capabilities) {
        Ok(params) => params,
        Err(err) => {
            eprintln!("zed-xcode-lsp: initialize failed: {err}");
            return;
        }
    };
    let root = workspace_root(&params).unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
    let suggest_injection = params
        .pointer("/initializationOptions/suggestInjection")
        .and_then(Value::as_bool)
        .unwrap_or_else(|| hot_reload_enabled(&root));
    let (work, work_rx) = unbounded();
    let mut server = Server {
        canonical_root: root.canonicalize().unwrap_or_else(|_| root.clone()),
        root,
        conn,
        docs: HashMap::new(),
        build_diags: HashMap::new(),
        lint_diags: HashMap::new(),
        targets: Vec::new(),
        membership: None,
        inject_links: None,
        destination: None,
        build_on_save: params
            .pointer("/initializationOptions/buildOnSave")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        suggest_injection,
        busy: Arc::new(AtomicBool::new(false)),
        work,
        prompts: HashMap::new(),
        next_request: 0,
    };
    server.load_project();

    loop {
        select! {
            recv(server.conn.receiver) -> message => {
                let Ok(message) = message else { break };
                match message {
                    Message::Request(request) => {
                        if server.conn.handle_shutdown(&request).unwrap_or(true) {
                            break;
                        }
                        server.on_request(request);
                    }
                    Message::Notification(notification) => server.on_notification(notification),
                    Message::Response(response) => server.on_response(response),
                }
            }
            recv(work_rx) -> work => {
                if let Ok(work) = work {
                    server.on_work(work);
                }
            }
        }
    }
    drop(server);
    let _ = io_threads.join();
}

fn workspace_root(params: &Value) -> Option<PathBuf> {
    let uri = params
        .pointer("/workspaceFolders/0/uri")
        .or_else(|| params.get("rootUri"))
        .and_then(Value::as_str)?;
    Url::parse(uri).ok()?.to_file_path().ok()
}

/// Runs sweetpad to completion and returns its JSON envelope, if it printed one.
pub(crate) fn sweetpad_json(root: &Path, args: &[&str]) -> Option<Value> {
    sweetpad_json_with_tail(root, args, &[])
}

/// `sweetpad_json` for a command that builds: `tail` is the `--` and the
/// xcodebuild arguments after it, which have to come last.
fn sweetpad_json_with_tail(root: &Path, args: &[&str], tail: &[String]) -> Option<Value> {
    let output = Command::new("sweetpad")
        .args(args)
        .args(["-o", "json", "--non-interactive"])
        .args(tail)
        .current_dir(root)
        .stdin(Stdio::null())
        .output()
        .ok()?;
    serde_json::from_slice(&output.stdout).ok()
}

/// `zed-xcode-lsp test --file F [--class C] [--func N] [--swift-testing]`: what the
/// gutter tasks run. It adds the test target, which the gutter cannot know, and
/// hands over to `sweetpad test` in the task's terminal.
fn run_gutter_test(args: &[String]) -> i32 {
    let value = |flag: &str| args.iter().position(|arg| arg == flag).and_then(|at| args.get(at + 1)).map(String::as_str);
    let Some(file) = value("--file") else {
        eprintln!("usage: zed-xcode-lsp test --file <path> [--class <name>] [--func <name>] [--swift-testing]");
        return 2;
    };
    let root = std::env::current_dir().unwrap_or_default();
    let targets = match setup::targets(&root) {
        Ok(targets) => targets,
        Err(err) => {
            eprintln!("zed-xcode-lsp: {err}");
            return 4;
        }
    };
    let Some(target) = parse::test_target(&targets, Path::new(file)) else {
        eprintln!("zed-xcode-lsp: cannot tell which test target {file} belongs to (targets: {}).", targets.join(", "));
        eprintln!("Put the file under a directory named like its target.");
        return 4;
    };
    let swift_testing = args.iter().any(|arg| arg == "--swift-testing");
    let identifier = parse::gutter_identifier(target, value("--class"), value("--func"), swift_testing);
    eprintln!("sweetpad test --only-testing {identifier}");
    let args = setup::with_xcodebuild_tail(&["test".to_string(), "--only-testing".to_string(), identifier]);
    match Command::new("sweetpad").args(&args).status() {
        Ok(status) => status.code().unwrap_or(1),
        Err(err) => {
            eprintln!("zed-xcode-lsp: could not start sweetpad: {err}");
            5
        }
    }
}

/// True when the project's sweetpad.toml sets `[run] hot = true`.
fn hot_reload_enabled(root: &Path) -> bool {
    let Ok(config) = std::fs::read_to_string(root.join("sweetpad.toml")) else { return false };
    let mut in_run = false;
    for line in config.lines().map(|line| line.split('#').next().unwrap_or("").trim()) {
        if line.starts_with('[') {
            in_run = line == "[run]";
        } else if in_run && line.split_once('=').is_some_and(|(key, value)| key.trim() == "hot" && value.trim() == "true") {
            return true;
        }
    }
    false
}

/// A document's hot-reload plan as LSP text edits.
fn injection_edits(text: &str) -> Vec<Value> {
    syntax::plan_injection(text)
        .edits
        .iter()
        .map(|edit| json!({
            "range": {
                "start": { "line": edit.start.0, "character": edit.start.1 },
                "end": { "line": edit.end.0, "character": edit.end.1 },
            },
            "newText": edit.text,
        }))
        .collect()
}

pub(crate) fn project_targets(info: &Value) -> Vec<String> {
    info.pointer("/data/targets")
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(Value::as_str).map(str::to_string).collect())
        .unwrap_or_default()
}

/// Asks sweetpad which files each target compiles.
/// `info` is the `sweetpad project info` envelope, which names the container.
pub(crate) fn load_membership(root: &Path, info: &Value) -> Option<Vec<parse::Membership>> {
    let container = info.pointer("/data/path").and_then(Value::as_str).map(PathBuf::from)?;
    let container_dir = container.parent().unwrap_or(root).to_path_buf();
    // sweetpad lists one project at a time, so a workspace is asked about each member.
    let projects = match std::fs::read_to_string(container.join("contents.xcworkspacedata")) {
        Ok(contents) => parse::workspace_projects(&contents, &container_dir),
        Err(_) => vec![container],
    };
    let mut members = Vec::new();
    let mut listed_any = false;
    for project in projects {
        let listed = sweetpad_json(root, &["pbxproj", "membership", "list", "--project", &project.to_string_lossy()]);
        let Some(listed) = listed.filter(|envelope| envelope["ok"] == true) else { continue };
        listed_any = true;
        // Editors send canonical paths, so `/tmp` must already read `/private/tmp` here.
        let project_dir = project.parent().unwrap_or(root);
        let project_dir = project_dir.canonicalize().unwrap_or_else(|_| project_dir.to_path_buf());
        members.extend(parse::parse_membership(&listed, &project_dir));
    }
    listed_any.then_some(members)
}

pub(crate) fn envelope_ok(envelope: &Option<Value>) -> bool {
    envelope.as_ref().and_then(|e| e.get("ok")).and_then(Value::as_bool) == Some(true)
}

pub(crate) fn envelope_error(envelope: &Option<Value>, fallback: &str) -> String {
    envelope
        .as_ref()
        .and_then(|e| e.pointer("/error/message"))
        .and_then(Value::as_str)
        .unwrap_or(fallback)
        .to_string()
}

impl Server {
    // ---- outgoing messages -------------------------------------------------

    fn send(&self, message: Message) {
        let _ = self.conn.sender.send(message);
    }

    fn notify(&self, method: &str, params: Value) {
        self.send(Message::Notification(Notification { method: method.to_string(), params }));
    }

    fn request(&mut self, method: &str, params: Value) -> RequestId {
        self.next_request += 1;
        let id = RequestId::from(self.next_request);
        self.send(Message::Request(Request { id: id.clone(), method: method.to_string(), params }));
        id
    }

    fn show(&self, error: bool, text: &str) {
        self.notify("window/showMessage", json!({ "type": if error { 1 } else { 3 }, "message": text }));
    }

    fn prompt(&mut self, text: &str, choices: &[String], prompt: Prompt) {
        let actions: Vec<Value> = choices.iter().map(|title| json!({ "title": title })).collect();
        let id = self.request(
            "window/showMessageRequest",
            json!({ "type": 3, "message": text, "actions": actions }),
        );
        self.prompts.insert(id, prompt);
    }

    fn progress(&mut self, begin: bool, title: &str) {
        let value = if begin {
            // The token is created once; a repeated create is harmless.
            self.request("window/workDoneProgress/create", json!({ "token": "zed-xcode-lsp" }));
            json!({ "kind": "begin", "title": title })
        } else {
            json!({ "kind": "end" })
        };
        self.notify("$/progress", json!({ "token": "zed-xcode-lsp", "value": value }));
    }

    // ---- diagnostics -------------------------------------------------------

    /// Maps a path the tools reported onto the root the editor opened, so that a
    /// symlinked root (`/tmp` vs `/private/tmp`) still matches the open buffers.
    fn uri_for(&self, path: &Path) -> Option<Url> {
        let absolute = if path.is_absolute() { path.to_path_buf() } else { self.root.join(path) };
        let canonical = absolute.canonicalize().unwrap_or(absolute);
        let mapped = match canonical.strip_prefix(&self.canonical_root) {
            Ok(relative) => self.root.join(relative),
            Err(_) => canonical,
        };
        Url::from_file_path(mapped).ok()
    }

    fn group(&self, diags: Vec<Diag>, source: &str) -> HashMap<Url, Vec<Value>> {
        let mut seen = HashSet::new();
        let mut grouped: HashMap<Url, Vec<Value>> = HashMap::new();
        for diag in diags {
            let Some(uri) = self.uri_for(&diag.path) else { continue };
            if !seen.insert((uri.clone(), diag.line, diag.col, diag.message.clone())) {
                continue;
            }
            let (line, col) = (diag.line.saturating_sub(1), diag.col.saturating_sub(1));
            grouped.entry(uri).or_default().push(json!({
                "range": {
                    "start": { "line": line, "character": col },
                    "end": { "line": line, "character": col },
                },
                "severity": if diag.is_error { 1 } else { 2 },
                "source": source,
                "code": diag.rule,
                "message": diag.message,
            }));
        }
        grouped
    }

    fn publish(&self, uri: &Url) {
        let mut all = self.build_diags.get(uri).cloned().unwrap_or_default();
        all.extend(self.lint_diags.get(uri).cloned().unwrap_or_default());
        if let Some(text) = self.docs.get(uri).filter(|_| self.suggest_injection) {
            for view in syntax::plan_injection(text).views {
                let advice = view.manual.unwrap_or_else(|| "use the \"Make this file hot-reloadable\" code action".to_string());
                all.push(json!({
                    "range": {
                        "start": { "line": view.line, "character": 0 },
                        "end": { "line": view.line, "character": 0 },
                    },
                    "severity": 4,
                    "source": "zed-xcode-lsp",
                    "code": HOT_RELOAD_CODE,
                    "message": format!("{} will not redraw on hot reload: {advice}.", view.name),
                }));
            }
        }
        self.notify("textDocument/publishDiagnostics", json!({ "uri": uri.as_str(), "diagnostics": all }));
    }

    fn replace_build_diags(&mut self, diags: Vec<Diag>) {
        let fresh = self.group(diags, "xcodebuild");
        let stale: Vec<Url> = self.build_diags.keys().filter(|uri| !fresh.contains_key(uri)).cloned().collect();
        self.build_diags = fresh;
        for uri in stale.iter().chain(self.build_diags.keys()) {
            self.publish(uri);
        }
    }

    // ---- workers -----------------------------------------------------------

    fn spawn(&self, job: impl FnOnce(&Path, &Sender<Work>) + Send + 'static) {
        let (root, work) = (self.root.clone(), self.work.clone());
        thread::spawn(move || job(&root, &work));
    }

    /// Reads what sweetpad already knows: targets, what each one compiles, and the
    /// last build's diagnostics.
    fn load_project(&self) {
        self.spawn(|root, work| {
            let info = sweetpad_json(root, &["project", "info"]);
            if !envelope_ok(&info) {
                return; // Not an Xcode project (or no sweetpad): stay quiet, lint still works.
            }
            let info = info.unwrap_or_default();
            let targets = project_targets(&info);
            let _ = work.send(Work::Targets(targets));
            let _ = work.send(Work::Membership(load_membership(root, &info)));

            if let Some(links) = setup::inject_links(root) {
                let _ = work.send(Work::InjectLinks(links));
            }

            if let Some(recorded) = sweetpad_json(root, &["build", "diagnostics"]).filter(|e| e.get("data").is_some()) {
                let _ = work.send(Work::BuildFinished {
                    label: "Build",
                    diags: parse::parse_recorded_diagnostics(&recorded),
                    ok: true,
                    message: None,
                    job: false,
                    announce: false,
                });
            }
        });
    }

    fn load_project_membership(&self) {
        self.spawn(|root, work| {
            let info = sweetpad_json(root, &["project", "info"]).unwrap_or_default();
            let _ = work.send(Work::Membership(load_membership(root, &info)));
        });
    }

    /// The targets that compile `path`. Until sweetpad has reported membership
    /// this is a guess from the file's directory names.
    fn owners(&self, path: &Path) -> Vec<String> {
        let found: Vec<&str> = match &self.membership {
            Some(members) => {
                let canonical = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
                parse::member_targets(members, &canonical)
            }
            None => parse::owning_target(&self.targets, path).into_iter().collect(),
        };
        found.into_iter().map(str::to_string).collect()
    }

    fn lint(&self, uri: Url) {
        let Ok(path) = uri.to_file_path() else { return };
        if path.extension().and_then(|ext| ext.to_str()) != Some("swift") {
            return;
        }
        self.spawn(move |root, work| {
            // A missing swiftlint is not an error: the project may simply not use it.
            let Ok(output) = Command::new("swiftlint")
                .args(["lint", "--reporter", "json", "--quiet"])
                .arg(&path)
                .current_dir(root)
                .stdin(Stdio::null())
                .output()
            else {
                return;
            };
            let diags = parse::parse_swiftlint(&String::from_utf8_lossy(&output.stdout));
            let _ = work.send(Work::Lint { uri, diags });
        });
    }

    fn destination_args(&self) -> Vec<String> {
        match &self.destination {
            Some(reference) => vec!["--on".to_string(), reference.clone()],
            None => Vec::new(),
        }
    }

    /// Claims the single build slot; sweetpad builds of one project must not overlap.
    fn begin_job(&mut self, title: &str) -> bool {
        if self.busy.swap(true, Ordering::SeqCst) {
            self.show(false, "Xcode: a build or test is already running.");
            return false;
        }
        self.progress(true, title);
        true
    }

    /// `build`, or `run --no-logs` so the command returns once the app is launched.
    fn build(&mut self, label: &'static str, verb: &[&str], announce: bool) {
        if !self.begin_job(&format!("Xcode: {label}")) {
            return;
        }
        let mut args: Vec<String> = verb.iter().map(|arg| arg.to_string()).collect();
        args.extend(["-o", "ndjson", "--non-interactive"].map(str::to_string));
        args.extend(self.destination_args());
        self.spawn(move |root, work| {
            let args = setup::with_xcodebuild_tail(&args);
            let (mut diags, mut ok, mut message) = (Vec::new(), false, None);
            match Command::new("sweetpad")
                .args(&args)
                .current_dir(root)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
            {
                Ok(mut child) => {
                    if let Some(stdout) = child.stdout.take() {
                        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                            match parse::parse_build_line(&line) {
                                BuildEvent::Diagnostic(diag) => diags.push(diag),
                                BuildEvent::Result { ok: result_ok, message: result_message, diagnostics } => {
                                    ok = result_ok;
                                    message = result_message;
                                    diags.extend(diagnostics);
                                }
                                BuildEvent::Task(_) | BuildEvent::Other => {}
                            }
                        }
                    }
                    let _ = child.wait();
                }
                Err(err) => message = Some(format!("could not start sweetpad: {err}")),
            }
            let _ = work.send(Work::BuildFinished { label, diags, ok, message, job: true, announce });
        });
    }

    fn test(&mut self, only: Option<String>) {
        if !self.begin_job("Xcode: Test") {
            return;
        }
        let mut args = vec!["test".to_string()];
        if let Some(only) = only {
            args.extend(["--only-testing".to_string(), only]);
        }
        args.extend(self.destination_args());
        self.spawn(move |root, work| {
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            let _ = work.send(Work::TestFinished(sweetpad_json_with_tail(root, &args, &setup::xcodebuild_tail())));
        });
    }

    /// Applies swiftlint's corrections to the open buffer as an edit, so unsaved
    /// changes are kept and the fix can be undone.
    fn fix_lint(&mut self, uri: Option<Url>) {
        let Some((uri, text)) = uri.and_then(|uri| self.docs.get(&uri).cloned().map(|text| (uri, text))) else {
            return self.show(true, "Xcode: open the file before fixing its swiftlint issues.");
        };
        let fixed = Command::new("swiftlint")
            .args(["lint", "--fix", "--use-stdin"])
            .current_dir(&self.root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .and_then(|mut child| {
                let mut stdin = child.stdin.take().expect("stdin is piped");
                let input = text.clone();
                // Written from a thread: swiftlint may fill its stdout pipe before reading everything.
                let writer = thread::spawn(move || stdin.write_all(input.as_bytes()));
                let output = child.wait_with_output()?;
                let _ = writer.join();
                Ok(output)
            });
        let output = match fixed {
            Ok(output) if output.status.success() => String::from_utf8_lossy(&output.stdout).into_owned(),
            Ok(_) => return self.show(true, "Xcode: swiftlint could not fix this file."),
            Err(err) => return self.show(true, &format!("Xcode: could not start swiftlint: {err}")),
        };
        // swiftlint prints the corrected text followed by one extra newline.
        let fixed = output.strip_suffix('\n').unwrap_or(&output);
        if fixed == text {
            return self.show(false, "Xcode: swiftlint has no automatic fixes for this file.");
        }
        let (line, character) = parse::end_position(&text);
        self.request(
            "workspace/applyEdit",
            json!({
                "label": "Fix swiftlint issues",
                "edit": { "changes": { uri.as_str(): [{
                    "range": { "start": { "line": 0, "character": 0 }, "end": { "line": line, "character": character } },
                    "newText": fixed,
                }] } },
            }),
        );
    }

    /// Links the Inject package into the file's target, then applies the file's
    /// hot-reload edits. `chosen` is the target picked from a prompt, if any.
    fn make_injectable(&mut self, uri: Url, chosen: Option<String>) {
        let owning = uri.to_file_path().ok().and_then(|path| self.owners(&path).into_iter().find(|target| !parse::is_test_target(target)));
        let Some(target) = chosen.or(owning) else {
            let apps: Vec<String> = self.targets.iter().filter(|t| !t.ends_with("Tests")).take(MAX_CHOICES).cloned().collect();
            if apps.is_empty() {
                return self.show(true, "Xcode: sweetpad reported no target to link Inject into.");
            }
            return self.prompt("Xcode: target to link the Inject package into", &apps, Prompt::InjectTarget(uri));
        };
        if !self.begin_job("Xcode: adding the Inject package") {
            return;
        }
        self.spawn(move |root, work| {
            let error = setup::add_inject(root, &target, true).err();
            let _ = work.send(Work::InjectAdded { uri, target, error });
        });
    }

    /// Build and project actions where they apply to the file, plus fixes for the swiftlint
    /// diagnostics the editor sent with the request.
    fn code_actions(&self, params: &Value) -> Value {
        let mut actions = Vec::new();
        let uri = params.pointer("/textDocument/uri").and_then(Value::as_str).unwrap_or("");
        let text = Url::parse(uri).ok().and_then(|uri| self.docs.get(&uri));
        let lint: Vec<&Value> = params
            .pointer("/context/diagnostics")
            .and_then(Value::as_array)
            .map(|diags| diags.iter().filter(|d| d["source"] == "swiftlint").collect())
            .unwrap_or_default();

        let mut seen = HashSet::new();
        for diagnostic in &lint {
            let (Some(rule), Some(line)) = (diagnostic["code"].as_str(), diagnostic.pointer("/range/start/line").and_then(Value::as_u64)) else {
                continue;
            };
            if !seen.insert((rule, line)) {
                continue;
            }
            let indent: String = text
                .and_then(|text| text.lines().nth(line as usize))
                .map(|source| source.chars().take_while(|c| c.is_whitespace()).collect())
                .unwrap_or_default();
            actions.push(json!({
                "title": format!("Disable swiftlint rule '{rule}' for this line"),
                "kind": "quickfix",
                "diagnostics": [diagnostic],
                "edit": { "changes": { uri: [{
                    "range": { "start": { "line": line, "character": 0 }, "end": { "line": line, "character": 0 } },
                    "newText": format!("{indent}// swiftlint:disable:next {rule}\n"),
                }] } },
            }));
        }
        if !lint.is_empty() {
            actions.push(json!({
                "title": "Fix all auto-fixable swiftlint issues in this file",
                "kind": "quickfix",
                "command": { "title": "Fix swiftlint issues", "command": CMD_FIX_LINT, "arguments": [uri] },
            }));
        }
        // Offered whether or not the hints are on: the edit is the same.
        let edits = text.map(|text| injection_edits(text)).unwrap_or_default();
        if !edits.is_empty() {
            let hints: Vec<&Value> = params
                .pointer("/context/diagnostics")
                .and_then(Value::as_array)
                .map(|diags| diags.iter().filter(|d| d["code"] == HOT_RELOAD_CODE).collect())
                .unwrap_or_default();
            // The edit needs `import Inject` to compile, so when the file's target
            // does not link the package the action adds it first.
            let path = Url::parse(uri).ok().and_then(|uri| uri.to_file_path().ok());
            let needs_package = match &self.inject_links {
                None => false,
                Some(links) => match path.as_deref().and_then(|path| parse::owning_target(&self.targets, path)) {
                    Some(target) => !links.iter().any(|linked| linked == target),
                    None => links.is_empty(),
                },
            };
            actions.push(if needs_package {
                json!({
                    "title": "Add the Inject package and make this file hot-reloadable",
                    "kind": "quickfix",
                    "diagnostics": hints,
                    "command": { "title": "Make hot-reloadable", "command": CMD_MAKE_INJECTABLE, "arguments": [uri] },
                })
            } else {
                json!({
                    "title": "Make this file hot-reloadable (add Inject to its SwiftUI views)",
                    "kind": "quickfix",
                    "diagnostics": hints,
                    "edit": { "changes": { uri: edits } },
                })
            });
        }
        // The project actions are offered only where they apply to this file.
        let owners = Url::parse(uri).ok().and_then(|uri| uri.to_file_path().ok()).map(|path| self.owners(&path)).unwrap_or_default();
        let in_target = !owners.is_empty();
        let in_app = owners.iter().any(|target| !parse::is_test_target(target));
        let has_tests = text.is_some_and(|text| syntax::scan_lenses(text).iter().any(|lens| lens.kind != LensKind::Main));
        for (title, command, applies) in [
            ("Xcode: Build", CMD_BUILD, in_target),
            ("Xcode: Run", CMD_RUN, in_app),
            ("Xcode: Test", CMD_TEST, in_target && has_tests),
            ("Xcode: Select Scheme", CMD_SELECT_SCHEME, in_target),
            ("Xcode: Select Destination", CMD_SELECT_DESTINATION, in_target),
        ] {
            if applies {
                actions.push(json!({ "title": title, "command": command }));
            }
        }
        Value::Array(actions)
    }

    fn select_scheme(&mut self) {
        let listed = sweetpad_json(&self.root, &["scheme", "list"]);
        let schemes: Vec<String> = listed
            .as_ref()
            .and_then(|e| e.pointer("/data/schemes"))
            .and_then(Value::as_array)
            .map(|items| items.iter().filter_map(|s| s.get("name")?.as_str().map(str::to_string)).collect())
            .unwrap_or_default();
        if schemes.is_empty() {
            return self.show(true, &format!("Xcode: {}", envelope_error(&listed, "no schemes found")));
        }
        let shown = &schemes[..schemes.len().min(MAX_CHOICES)];
        self.prompt("Xcode: scheme to build, run and test", shown, Prompt::Scheme);
    }

    fn select_destination(&mut self) {
        let listed = sweetpad_json(&self.root, &["devices"]);
        // (label shown, `--on` reference). sweetpad lists the most-used first.
        let choices: Vec<(String, String)> = listed
            .as_ref()
            .and_then(|e| e.pointer("/data/destinations"))
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| {
                        let name = item.get("name")?.as_str()?;
                        let kind = item.get("kind").and_then(Value::as_str).unwrap_or("");
                        let reference = match item.get("udid").and_then(Value::as_str) {
                            Some(udid) => udid.to_string(),
                            None if kind == "macOS" => "mac".to_string(),
                            None => return None,
                        };
                        Some((format!("{name} ({kind})"), reference))
                    })
                    .take(MAX_CHOICES)
                    .collect()
            })
            .unwrap_or_default();
        if choices.is_empty() {
            return self.show(true, &format!("Xcode: {}", envelope_error(&listed, "no destinations found")));
        }
        let labels: Vec<String> = choices.iter().map(|(label, _)| label.clone()).collect();
        self.prompt("Xcode: destination to build, run and test on", &labels, Prompt::Destination(choices));
    }

    // ---- incoming messages -------------------------------------------------

    fn on_request(&mut self, request: Request) {
        let result = match request.method.as_str() {
            "textDocument/codeLens" => self.code_lenses(&request.params),
            "textDocument/codeAction" => self.code_actions(&request.params),
            "workspace/executeCommand" => {
                let command = request.params.get("command").and_then(Value::as_str).unwrap_or("");
                let argument = request.params.pointer("/arguments/0").and_then(Value::as_str).map(str::to_string);
                match command {
                    CMD_BUILD => self.build("Build", &["build"], true),
                    CMD_RUN => self.build("Run", &["run", "--no-logs"], true),
                    CMD_TEST => self.test(argument),
                    CMD_SELECT_SCHEME => self.select_scheme(),
                    CMD_SELECT_DESTINATION => self.select_destination(),
                    CMD_FIX_LINT => self.fix_lint(argument.and_then(|uri| Url::parse(&uri).ok())),
                    CMD_MAKE_INJECTABLE => {
                        if let Some(uri) = argument.and_then(|uri| Url::parse(&uri).ok()) {
                            self.make_injectable(uri, None);
                        }
                    }
                    _ => {}
                }
                Value::Null
            }
            _ => {
                return self.send(Message::Response(Response::new_err(
                    request.id,
                    -32601, // MethodNotFound
                    format!("unsupported method {}", request.method),
                )));
            }
        };
        self.send(Message::Response(Response::new_ok(request.id, result)));
    }

    fn on_notification(&mut self, notification: Notification) {
        let params = &notification.params;
        let uri = params
            .pointer("/textDocument/uri")
            .and_then(Value::as_str)
            .and_then(|uri| Url::parse(uri).ok());
        let Some(uri) = uri else { return };
        match notification.method.as_str() {
            "textDocument/didOpen" => {
                let text = params.pointer("/textDocument/text").and_then(Value::as_str).unwrap_or("");
                self.docs.insert(uri.clone(), text.to_string());
                self.publish(&uri);
                self.lint(uri);
            }
            "textDocument/didChange" => {
                // Full sync: the last change carries the whole document.
                if let Some(text) = params.pointer("/contentChanges").and_then(Value::as_array).and_then(|c| c.last()).and_then(|c| c.get("text")).and_then(Value::as_str) {
                    self.docs.insert(uri.clone(), text.to_string());
                    self.publish(&uri); // The hot-reload hints follow the text.
                }
            }
            "textDocument/didSave" => {
                self.lint(uri);
                if self.build_on_save && !self.busy.load(Ordering::SeqCst) {
                    self.build("Build", &["build"], false);
                }
            }
            "textDocument/didClose" => {
                self.docs.remove(&uri);
                self.publish(&uri);
            }
            _ => {}
        }
    }

    fn on_response(&mut self, response: Response) {
        let Some(prompt) = self.prompts.remove(&response.id) else { return };
        let Ok(result) = response.response_result else { return };
        let Some(title) = result.get("title").and_then(Value::as_str) else {
            return; // Dismissed.
        };
        match prompt {
            Prompt::InjectTarget(uri) => self.make_injectable(uri, Some(title.to_string())),
            Prompt::Scheme => {
                let set = sweetpad_json(&self.root, &["context", "set", "scheme", title]);
                if envelope_ok(&set) {
                    self.show(false, &format!("Xcode: scheme set to {title}."));
                } else {
                    self.show(true, &format!("Xcode: {}", envelope_error(&set, "could not set the scheme")));
                }
            }
            Prompt::Destination(choices) => {
                if let Some((label, reference)) = choices.into_iter().find(|(label, _)| label == title) {
                    self.destination = Some(reference);
                    self.show(false, &format!("Xcode: destination set to {label} for this session."));
                }
            }
        }
    }

    fn on_work(&mut self, work: Work) {
        match work {
            Work::Lint { uri, diags } => {
                let mut grouped = self.group(diags, "swiftlint");
                match grouped.remove(&uri) {
                    Some(diags) => self.lint_diags.insert(uri.clone(), diags),
                    None => self.lint_diags.remove(&uri),
                };
                self.publish(&uri);
            }
            Work::BuildFinished { label, diags, ok, message, job, announce } => {
                self.replace_build_diags(diags);
                if job {
                    self.busy.store(false, Ordering::SeqCst);
                    self.progress(false, "");
                    // Files may have joined or left a target since the project was read.
                    self.load_project_membership();
                }
                if !announce {
                    return;
                }
                // Counted after grouping, which drops the duplicates xcodebuild repeats.
                let errors = self.build_diags.values().flatten().filter(|d| d["severity"] == 1).count();
                match (ok, errors) {
                    (true, _) => self.show(false, &format!("Xcode: {label} succeeded.")),
                    (false, 0) => self.show(true, &format!("Xcode: {label} failed: {}", message.unwrap_or_else(|| "no result from sweetpad".into()))),
                    (false, n) => self.show(true, &format!("Xcode: {label} failed with {n} error(s).")),
                }
            }
            Work::TestFinished(envelope) => {
                self.busy.store(false, Ordering::SeqCst);
                self.progress(false, "");
                let count = |key: &str| envelope.as_ref().and_then(|e| e.pointer(&format!("/data/{key}"))).and_then(Value::as_u64);
                match (count("passedTests"), count("failedTests")) {
                    (Some(passed), Some(0)) => self.show(false, &format!("Xcode: {passed} test(s) passed.")),
                    (Some(passed), Some(failed)) => {
                        let first = envelope
                            .as_ref()
                            .and_then(|e| e.pointer("/data/failures/0"))
                            .map(|f| format!("{}: {}", f["identifier"].as_str().unwrap_or("?"), f["message"].as_str().unwrap_or("")))
                            .unwrap_or_default();
                        self.show(true, &format!("Xcode: {failed} test(s) failed, {passed} passed. {first}"));
                    }
                    _ => self.show(true, &format!("Xcode: Test failed: {}", envelope_error(&envelope, "no result from sweetpad"))),
                }
            }
            Work::Targets(targets) => self.targets = targets,
            Work::Membership(membership) => self.membership = membership,
            Work::InjectLinks(links) => self.inject_links = Some(links),
            Work::InjectAdded { uri, target, error } => {
                self.busy.store(false, Ordering::SeqCst);
                self.progress(false, "");
                if let Some(error) = error {
                    // Nothing was linked, so the file is left alone rather than broken.
                    return self.show(true, &format!("Xcode: could not add Inject to {target}: {error}"));
                }
                self.inject_links.get_or_insert_with(Vec::new).push(target.clone());
                let edits = self.docs.get(&uri).map(|text| injection_edits(text)).unwrap_or_default();
                if !edits.is_empty() {
                    self.request(
                        "workspace/applyEdit",
                        json!({ "label": "Make hot-reloadable", "edit": { "changes": { uri.as_str(): edits } } }),
                    );
                }
                self.show(false, &format!("Xcode: added the Inject package to {target}."));
            }
        }
    }

    // ---- code lenses -------------------------------------------------------

    fn code_lenses(&self, params: &Value) -> Value {
        let Some(uri) = params.pointer("/textDocument/uri").and_then(Value::as_str).and_then(|u| Url::parse(u).ok()) else {
            return json!([]);
        };
        let Some(text) = self.docs.get(&uri) else { return json!([]) };
        let target = uri.to_file_path().ok().and_then(|path| parse::test_target(&self.targets, &path).map(str::to_string));

        let mut lenses = Vec::new();
        for lens in syntax::scan_lenses(text) {
            let range = json!({
                "start": { "line": lens.line, "character": 0 },
                "end": { "line": lens.line, "character": 0 },
            });
            let mut add = |title: &str, command: &str, arguments: Value| {
                lenses.push(json!({
                    "range": range,
                    "command": { "title": title, "command": command, "arguments": arguments },
                }));
            };
            match &lens.kind {
                LensKind::Main => {
                    add("Build", CMD_BUILD, json!([]));
                    add("Run", CMD_RUN, json!([]));
                }
                kind => {
                    // Without a target the identifier would be ambiguous; offer no lens.
                    let (Some(target), Some(identifier)) = (&target, syntax::test_identifier(kind)) else { continue };
                    let title = if matches!(kind, LensKind::TestType { .. }) { "Run Tests" } else { "Run Test" };
                    add(title, CMD_TEST, json!([format!("{target}/{identifier}")]));
                }
            }
        }
        Value::Array(lenses)
    }
}
