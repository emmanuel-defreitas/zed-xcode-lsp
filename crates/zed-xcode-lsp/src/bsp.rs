//! `zed-xcode-lsp bsp -- SERVER [ARGS]`: stands between sourcekit-lsp and the build
//! server and reports each `buildTarget/prepare` as a task.
//!
//! sweetpad prepares a target by building it, which takes minutes the first time and
//! says nothing meanwhile. sourcekit-lsp shows a build server's task as work done
//! progress when the task's data carries a title, and Zed shows that in
//! the status bar next to the language server. Every other message passes through
//! as it arrived.

use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const PREPARE: &str = "buildTarget/prepare";
const TARGETS: &str = "workspace/buildTargets";
const TITLE: &str = "Preparing Xcode targets";

/// How often a running prepare reports the time it has taken.
const TICK: Duration = Duration::from_secs(5);

/// A prepare the build server has not answered yet.
struct Running {
    task: String,
    what: String,
    /// Whether no prepare had finished when this one started.
    first: bool,
    since: Instant,
}

#[derive(Default)]
struct State {
    /// Display names by target URI, from the last `workspace/buildTargets` reply.
    names: HashMap<String, String>,
    /// The id of a `workspace/buildTargets` request waiting for its reply.
    listing: Option<String>,
    /// Prepares in flight, by request id.
    running: HashMap<String, Running>,
    /// Whether a prepare has finished since this build server started.
    prepared: bool,
    next_task: u32,
}

/// Reads one `Content-Length` framed message, or `None` at the end of the stream.
fn read_message(input: &mut impl BufRead) -> Option<Vec<u8>> {
    let mut length = None;
    loop {
        let mut line = String::new();
        if input.read_line(&mut line).ok()? == 0 {
            return None;
        }
        let line = line.trim();
        if line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            if name.eq_ignore_ascii_case("content-length") {
                length = value.trim().parse::<usize>().ok();
            }
        }
    }
    let mut body = vec![0; length?];
    input.read_exact(&mut body).ok()?;
    Some(body)
}

fn write_message(output: &mut impl Write, body: &[u8]) -> std::io::Result<()> {
    write!(output, "Content-Length: {}\r\n\r\n", body.len())?;
    output.write_all(body)?;
    output.flush()
}

/// A request id as a map key. Ids are numbers or strings, and both are kept apart.
fn id_key(message: &Value) -> Option<String> {
    message.get("id").filter(|id| !id.is_null()).map(Value::to_string)
}

/// "TodoApp", "TodoApp and TodoAppTests" or "TodoApp and 3 more", for a prepare's targets.
fn describe(uris: &[&str], names: &HashMap<String, String>) -> String {
    let name = |uri: &str| {
        names.get(uri).cloned().unwrap_or_else(|| {
            let tail = uri.trim_end_matches('/').rsplit(['/', ':']).next().unwrap_or(uri);
            tail.split(['?', '#']).next().unwrap_or(tail).to_string()
        })
    };
    match uris {
        [] => "targets".to_string(),
        [one] => name(one),
        [one, two] => format!("{} and {}", name(one), name(two)),
        [one, rest @ ..] => format!("{} and {} more", name(one), rest.len()),
    }
}

/// "45s" or "2m 05s".
fn elapsed(time: Duration) -> String {
    let seconds = time.as_secs();
    if seconds < 60 {
        format!("{seconds}s")
    } else {
        format!("{}m {:02}s", seconds / 60, seconds % 60)
    }
}

/// What the editor shows after the title while a prepare runs.
fn status(what: &str, first: bool, time: Duration) -> String {
    if first {
        format!("{what}: first build, can take several minutes ({})", elapsed(time))
    } else {
        format!("{what} ({})", elapsed(time))
    }
}

/// What makes sourcekit-lsp show a task as work done progress. It reads `title`;
/// its documentation names `workDoneProgressTitle`, so both are sent.
fn task_data() -> Value {
    json!({ "title": TITLE, "workDoneProgressTitle": TITLE })
}

fn task_start(task: &str, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "method": "build/taskStart",
        "params": { "taskId": { "id": task }, "message": message, "data": task_data() },
    })
}

fn task_progress(task: &str, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "method": "build/taskProgress", "params": { "taskId": { "id": task }, "message": message } })
}

/// `status` is the protocol's `StatusCode`: 1 for ok, 2 for an error.
fn task_finish(task: &str, ok: bool) -> Value {
    json!({
        "jsonrpc": "2.0",
        "method": "build/taskFinish",
        "params": { "taskId": { "id": task }, "status": if ok { 1 } else { 2 } },
    })
}

impl State {
    /// Takes note of a message from sourcekit-lsp. Returns what to tell sourcekit-lsp.
    fn client_sent(&mut self, message: &Value) -> Vec<Value> {
        let Some(key) = id_key(message) else { return Vec::new() };
        match message.get("method").and_then(Value::as_str) {
            Some(TARGETS) => {
                self.listing = Some(key);
                Vec::new()
            }
            Some(PREPARE) => {
                let uris: Vec<&str> = message
                    .pointer("/params/targets")
                    .and_then(Value::as_array)
                    .map(|targets| targets.iter().filter_map(|target| target.get("uri")?.as_str()).collect())
                    .unwrap_or_default();
                let what = describe(&uris, &self.names);
                self.next_task += 1;
                let task = format!("zed-xcode-lsp-prepare-{}", self.next_task);
                let first = !self.prepared;
                // sourcekit-lsp shows a task's message only from its progress on.
                let begun = status(&what, first, Duration::ZERO);
                let told = vec![task_start(&task, &begun), task_progress(&task, &begun)];
                self.running.insert(key, Running { task, what, first, since: Instant::now() });
                told
            }
            _ => Vec::new(),
        }
    }

    /// Takes note of a message from the build server. Returns what to tell
    /// sourcekit-lsp after the message itself.
    fn server_sent(&mut self, message: &Value) -> Option<Value> {
        if message.get("method").is_some() {
            return None;
        }
        let key = id_key(message)?;
        if self.listing.as_deref() == Some(key.as_str()) {
            self.listing = None;
            if let Some(targets) = message.pointer("/result/targets").and_then(Value::as_array) {
                self.names = targets
                    .iter()
                    .filter_map(|target| {
                        let uri = target.pointer("/id/uri")?.as_str()?;
                        Some((uri.to_string(), target.get("displayName")?.as_str()?.to_string()))
                    })
                    .collect();
            }
            return None;
        }
        let done = self.running.remove(&key)?;
        self.prepared = true;
        Some(task_finish(&done.task, message.get("error").is_none()))
    }

    /// The progress of every prepare still running.
    fn ticks(&self) -> Vec<Value> {
        self.running
            .values()
            .map(|run| task_progress(&run.task, &status(&run.what, run.first, run.since.elapsed())))
            .collect()
    }
}

/// Runs the build server in `args` (after an optional `--`) and relays between it
/// and sourcekit-lsp on stdio. Returns the build server's exit code.
pub fn serve(args: &[String]) -> i32 {
    let args = match args.first().map(String::as_str) {
        Some("--") => &args[1..],
        _ => args,
    };
    let Some((program, rest)) = args.split_first() else {
        eprintln!("zed-xcode-lsp: usage: zed-xcode-lsp bsp -- SERVER [ARGS]");
        return 2;
    };
    let mut child = match Command::new(program).args(rest).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn() {
        Ok(child) => child,
        Err(err) => {
            eprintln!("zed-xcode-lsp: could not start the build server `{program}`: {err}");
            return 5;
        }
    };
    let mut to_server = child.stdin.take().expect("piped stdin");
    let mut from_server = BufReader::new(child.stdout.take().expect("piped stdout"));
    // One lock for the state and the way out, so a task's start, progress and finish
    // reach sourcekit-lsp in that order.
    let shared = Arc::new(Mutex::new((State::default(), std::io::stdout())));

    let client_side = Arc::clone(&shared);
    thread::spawn(move || {
        let mut from_client = BufReader::new(std::io::stdin());
        while let Some(body) = read_message(&mut from_client) {
            if let Ok(message) = serde_json::from_slice::<Value>(&body) {
                let mut guard = client_side.lock().unwrap();
                let (state, out) = &mut *guard;
                for told in state.client_sent(&message) {
                    let _ = write_message(out, told.to_string().as_bytes());
                }
            }
            if write_message(&mut to_server, &body).is_err() {
                break;
            }
        }
        // sourcekit-lsp went away: closing the build server's input ends it.
    });

    let ticking = Arc::clone(&shared);
    thread::spawn(move || loop {
        thread::sleep(TICK);
        let mut guard = ticking.lock().unwrap();
        let (state, out) = &mut *guard;
        for tick in state.ticks() {
            let _ = write_message(out, tick.to_string().as_bytes());
        }
    });

    while let Some(body) = read_message(&mut from_server) {
        let message = serde_json::from_slice::<Value>(&body).ok();
        let mut guard = shared.lock().unwrap();
        let (state, out) = &mut *guard;
        if write_message(out, &body).is_err() {
            break;
        }
        if let Some(finish) = message.and_then(|message| state.server_sent(&message)) {
            let _ = write_message(out, finish.to_string().as_bytes());
        }
    }
    {
        // The build server stopped with prepares unanswered: end their progress.
        let mut guard = shared.lock().unwrap();
        let (state, out) = &mut *guard;
        for (_, run) in state.running.drain() {
            let _ = write_message(out, task_finish(&run.task, false).to_string().as_bytes());
        }
    }
    child.wait().ok().and_then(|status| status.code()).unwrap_or(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prepare(id: u32, uris: &[&str]) -> Value {
        let targets: Vec<Value> = uris.iter().map(|uri| json!({ "uri": uri })).collect();
        json!({ "jsonrpc": "2.0", "id": id, "method": PREPARE, "params": { "targets": targets } })
    }

    #[test]
    fn frames_round_trip() {
        let mut wire = Vec::new();
        write_message(&mut wire, b"{\"a\":1}").unwrap();
        write_message(&mut wire, b"{}").unwrap();
        let mut input = BufReader::new(wire.as_slice());
        assert_eq!(read_message(&mut input).unwrap(), b"{\"a\":1}");
        assert_eq!(read_message(&mut input).unwrap(), b"{}");
        assert!(read_message(&mut input).is_none());
    }

    #[test]
    fn a_prepare_is_a_task_from_request_to_reply() {
        let mut state = State::default();
        assert!(state.client_sent(&json!({ "jsonrpc": "2.0", "id": 1, "method": TARGETS, "params": {} })).is_empty());
        let listed = json!({ "jsonrpc": "2.0", "id": 1, "result": { "targets": [
            { "id": { "uri": "sweetpad://target/TodoApp" }, "displayName": "Todo" },
        ] } });
        assert!(state.server_sent(&listed).is_none());

        let told = state.client_sent(&prepare(2, &["sweetpad://target/TodoApp"]));
        let (start, progress) = (&told[0], &told[1]);
        assert_eq!(start["method"], "build/taskStart");
        assert_eq!(start["params"]["data"]["title"], TITLE);
        assert_eq!(progress["method"], "build/taskProgress");
        assert_eq!(progress["params"]["taskId"], start["params"]["taskId"]);
        assert_eq!(progress["params"]["message"], "Todo: first build, can take several minutes (0s)");
        assert_eq!(state.ticks().len(), 1);

        let finish = state.server_sent(&json!({ "jsonrpc": "2.0", "id": 2, "result": {} })).unwrap();
        assert_eq!(finish["method"], "build/taskFinish");
        assert_eq!(finish["params"]["taskId"], start["params"]["taskId"]);
        assert_eq!(finish["params"]["status"], 1);
        assert!(state.ticks().is_empty());

        // Later prepares no longer warn about the first build, and a failed one says so.
        let again = state.client_sent(&prepare(3, &["sweetpad://target/TodoApp"]));
        assert_eq!(again[1]["params"]["message"], "Todo (0s)");
        let failed = state.server_sent(&json!({ "jsonrpc": "2.0", "id": 3, "error": { "code": 1, "message": "x" } }));
        assert_eq!(failed.unwrap()["params"]["status"], 2);
    }

    #[test]
    fn other_messages_start_nothing() {
        let mut state = State::default();
        let options = json!({ "jsonrpc": "2.0", "id": 7, "method": "textDocument/sourceKitOptions", "params": {} });
        assert!(state.client_sent(&options).is_empty());
        assert!(state.server_sent(&json!({ "jsonrpc": "2.0", "id": 7, "result": {} })).is_none());
        // A notification has no id, and a server's own request is not a reply.
        assert!(state.client_sent(&json!({ "jsonrpc": "2.0", "method": PREPARE, "params": {} })).is_empty());
        assert!(state.server_sent(&json!({ "jsonrpc": "2.0", "id": 7, "method": "window/x", "params": {} })).is_none());
    }

    #[test]
    fn targets_are_named() {
        let names = HashMap::new();
        assert_eq!(describe(&[], &names), "targets");
        assert_eq!(describe(&["sweetpad://target/App"], &names), "App");
        assert_eq!(describe(&["sweetpad://target/App", "sweetpad://target/Kit"], &names), "App and Kit");
        assert_eq!(describe(&["x://t/App", "x://t/B", "x://t/C"], &names), "App and 2 more");
        assert_eq!(elapsed(Duration::from_secs(45)), "45s");
        assert_eq!(elapsed(Duration::from_secs(125)), "2m 05s");
    }
}
