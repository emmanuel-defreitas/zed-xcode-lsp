//! Opt-in SourceKit-LSP middleware. Only lens requests wait for the index.
//! Internal operations reuse the originating client's id, sequentially, so
//! cancellation and responses from unrelated servers remain unambiguous.
use crate::framing::{read_message, write_message};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{self, BufReader, Write};
use std::process::{Command, Stdio};
use std::thread;

const KEY: &str = "zed-xcode-lsp/reference";
const MAX_QUERIES: usize = 2;
type Message = Value;

struct List {
    id: Value,
    doc: Value,
    original: Value,
    generation: u64,
}

enum Stage {
    Initialize,
    Native(Value, u64),
    Sync(List),
    Symbols(List),
    References(Value, u64),
}

#[derive(Default)]
struct Session {
    pending: HashMap<String, Stage>,
    swift: HashSet<String>,
    generation: u64,
    ready: Option<u64>,
    syncing: bool,
    waiting: Vec<List>,
    resolves: VecDeque<(Value, Value)>,
    active: usize,
    cached: HashMap<String, Value>,
}

fn request(id: &Value, method: &str, params: Value) -> Message {
    json!({"jsonrpc":"2.0","id":id,"method":method,"params":params})
}

fn result(id: &Value, value: Value) -> Message {
    json!({"jsonrpc":"2.0","id":id,"result":value})
}

fn stale(id: &Value) -> Message {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":-32801,"message":"Swift source changed"}})
}

fn send(out: &mut impl Write, message: &Message) -> io::Result<()> {
    write_message(out, &serde_json::to_vec(message)?)
}

fn collect(symbols: &[Value], doc: &Value, generation: u64, lenses: &mut Vec<Value>) {
    for symbol in symbols {
        // Class, method, enum, interface/protocol, function and struct.
        if matches!(symbol["kind"].as_u64(), Some(5 | 6 | 10 | 11 | 12 | 23)) {
            if let Some(range) = symbol.get("selectionRange") {
                lenses.push(json!({"range":range,"data":{(KEY):{"uri":doc["uri"],"generation":generation}}}));
            }
        }
        if let Some(children) = symbol["children"].as_array() {
            collect(children, doc, generation, lenses);
        }
    }
}

fn cache_key(lens: &Value) -> String {
    json!([lens["data"][KEY]["uri"], lens["range"]]).to_string()
}

impl Session {
    fn invalidate(&mut self) {
        self.generation += 1;
        self.cached.clear();
    }

    fn await_index(&mut self, list: List, upstream: &mut impl Write) -> io::Result<()> {
        if self.ready == Some(list.generation) {
            return self.symbols(list, upstream);
        }
        if self.syncing {
            self.waiting.push(list);
            return Ok(());
        }
        self.syncing = true;
        let q = request(&list.id, "workspace/synchronize", json!({"index":true}));
        self.pending.insert(list.id.to_string(), Stage::Sync(list));
        send(upstream, &q)
    }

    fn pump(&mut self, upstream: &mut impl Write, editor: &mut impl Write) -> io::Result<()> {
        while self.active < MAX_QUERIES {
            let Some((id, lens)) = self.resolves.pop_front() else {
                break;
            };
            let data = &lens["data"][KEY];
            if data["generation"].as_u64() != Some(self.generation) {
                send(editor, &stale(&id))?;
                continue;
            }
            if let Some(cached) = self.cached.get(&cache_key(&lens)) {
                send(editor, &result(&id, cached.clone()))?;
                continue;
            }
            let params = json!({"textDocument":{"uri":data["uri"]},"position":lens["range"]["start"],
                "context":{"includeDeclaration":false}});
            self.pending
                .insert(id.to_string(), Stage::References(lens, self.generation));
            self.active += 1;
            send(upstream, &request(&id, "textDocument/references", params))?;
        }
        Ok(())
    }

    fn client(
        &mut self,
        msg: Value,
        upstream: &mut impl Write,
        editor: &mut impl Write,
    ) -> io::Result<()> {
        let p = &msg["params"];
        let id = &msg["id"];
        let doc = &p["textDocument"];
        match msg["method"].as_str() {
            Some("initialize") => {
                self.pending.insert(id.to_string(), Stage::Initialize);
            }
            Some("textDocument/didOpen") if doc["languageId"] == "swift" => {
                if let Some(uri) = doc["uri"].as_str() {
                    self.swift.insert(uri.into());
                }
            }
            Some("textDocument/didClose") => {
                if let Some(uri) = doc["uri"].as_str() {
                    self.swift.remove(uri);
                }
                self.invalidate();
            }
            Some(
                "textDocument/didChange"
                | "textDocument/didSave"
                | "workspace/didChangeWorkspaceFolders",
            ) => self.invalidate(),
            Some("workspace/didChangeWatchedFiles")
                if p["changes"].as_array().is_some_and(|changes| {
                    changes.iter().any(|change| {
                        change["uri"].as_str().is_some_and(|uri| {
                            !uri.contains("/.build/")
                                && (uri.ends_with(".swift")
                                    || uri.ends_with("/project.pbxproj")
                                    || uri.ends_with("/Package.resolved"))
                        })
                    })
                }) =>
            {
                self.invalidate()
            }
            Some("textDocument/codeLens")
                if doc["uri"]
                    .as_str()
                    .is_some_and(|uri| self.swift.contains(uri)) =>
            {
                self.pending
                    .insert(id.to_string(), Stage::Native(doc.clone(), self.generation));
            }
            Some("codeLens/resolve") if p["data"].get(KEY).is_some() => {
                self.resolves.push_back((id.clone(), p.clone()));
                return self.pump(upstream, editor);
            }
            Some("$/cancelRequest") => {
                let cancelled = &p["id"];
                if let Some(i) = self.resolves.iter().position(|(id, _)| id == cancelled) {
                    self.resolves.remove(i);
                } else if let Some(i) = self.waiting.iter().position(|list| &list.id == cancelled) {
                    self.waiting.remove(i);
                } else {
                    return send(upstream, &msg);
                }
                return send(
                    editor,
                    &json!({"jsonrpc":"2.0","id":cancelled,"error":{"code":-32800,"message":"Cancelled"}}),
                );
            }
            _ => (),
        }
        send(upstream, &msg)
    }

    fn symbols(&mut self, list: List, upstream: &mut impl Write) -> io::Result<()> {
        let q = request(
            &list.id,
            "textDocument/documentSymbol",
            json!({"textDocument":list.doc}),
        );
        self.pending
            .insert(list.id.to_string(), Stage::Symbols(list));
        send(upstream, &q)
    }

    fn server(
        &mut self,
        mut msg: Value,
        upstream: &mut impl Write,
        editor: &mut impl Write,
    ) -> io::Result<()> {
        // Server-to-client requests have their own, independent id namespace.
        if msg.get("method").is_some() {
            return send(editor, &msg);
        }
        let id = msg["id"].clone();
        match self.pending.remove(&id.to_string()) {
            Some(Stage::Initialize) if msg.get("result").is_some() => {
                msg["result"]["capabilities"]["codeLensProvider"] = json!({"resolveProvider":true});
            }
            Some(Stage::Native(doc, generation))
                if msg.get("result").is_some() && generation == self.generation =>
            {
                let list = List {
                    id: id.clone(),
                    doc,
                    original: msg,
                    generation,
                };
                return self.await_index(list, upstream);
            }
            Some(Stage::Sync(first)) => {
                self.syncing = false;
                if msg.get("result").is_some() && first.generation == self.generation {
                    self.ready = Some(self.generation);
                }
                let synced_generation = first.generation;
                let waiting = std::mem::take(&mut self.waiting);
                for list in std::iter::once(first).chain(waiting) {
                    if self.ready == Some(list.generation) && list.generation == self.generation {
                        self.symbols(list, upstream)?;
                    } else if list.generation == self.generation
                        && list.generation != synced_generation
                    {
                        self.await_index(list, upstream)?;
                    } else {
                        send(editor, &list.original)?;
                    }
                }
                return Ok(());
            }
            Some(Stage::Symbols(list)) => {
                let mut native = list.original;
                if list.generation == self.generation {
                    if let Some(symbols) = msg["result"].as_array() {
                        let mut lenses = native["result"].as_array().cloned().unwrap_or_default();
                        collect(symbols, &list.doc, list.generation, &mut lenses);
                        native["result"] = Value::Array(lenses);
                    }
                }
                return send(editor, &native);
            }
            Some(Stage::References(mut lens, generation)) => {
                self.active -= 1;
                if generation != self.generation {
                    msg = stale(&id);
                } else if let Some(locations) = msg["result"].as_array() {
                    let mut distinct = HashSet::new();
                    let locations: Vec<_> = locations
                        .iter()
                        .filter(|loc| distinct.insert(loc.to_string()))
                        .collect();
                    let n = locations.len();
                    lens["command"] = json!({"title":format!("{n} reference{}",if n==1 {""} else {"s"}),
                        "command":"editor.action.showReferences","arguments":[lens["data"][KEY]["uri"],lens["range"]["start"],locations]});
                    // Bound both the entry count and the potentially large locations arrays.
                    if self.cached.len() < 256 && n <= 64 {
                        self.cached.insert(cache_key(&lens), lens.clone());
                    }
                    msg = result(&id, lens);
                }
                send(editor, &msg)?;
                return self.pump(upstream, editor);
            }
            _ => (),
        }
        send(editor, &msg)
    }
}

pub fn serve(args: &[String]) -> io::Result<i32> {
    let spawn = |cmd: &mut Command| {
        cmd.args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
    };
    let mut child = spawn(&mut Command::new("sourcekit-lsp")).or_else(|err| {
        if err.kind() == io::ErrorKind::NotFound {
            spawn(Command::new("/usr/bin/xcrun").arg("sourcekit-lsp"))
        } else {
            Err(err)
        }
    })?;
    let (tx, rx) = std::sync::mpsc::sync_channel(64);
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let server = tx.clone();
    thread::spawn(move || {
        while let Some(frame) = read_message(&mut stdout) {
            if server.send((false, Some(frame))).is_err() {
                return;
            }
        }
        let _ = server.send((false, None));
    });
    thread::spawn(move || {
        let mut stdin = io::stdin().lock();
        while let Some(frame) = read_message(&mut stdin) {
            if tx.send((true, Some(frame))).is_err() {
                return;
            }
        }
        let _ = tx.send((true, None));
    });
    let mut upstream = child.stdin.take().unwrap();
    let mut editor = io::stdout().lock();
    let mut session = Session::default();
    let outcome = (|| {
        while let Ok((client, Some(frame))) = rx.recv() {
            let msg = serde_json::from_slice(&frame)?;
            if client {
                session.client(msg, &mut upstream, &mut editor)?;
            } else {
                session.server(msg, &mut upstream, &mut editor)?;
            }
        }
        Ok::<_, io::Error>(())
    })();
    drop(upstream);
    if outcome.is_err() {
        let _ = child.kill();
    }
    let status = child.wait()?;
    outcome?;
    Ok(status.code().unwrap_or(1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn indexing_build_products_preserve_pending_lenses_but_source_changes_invalidate() {
        let mut session = Session::default();
        for (uri, generation) in [
            ("file:///demo/.build/index-build/build.db", 0),
            ("file:///demo/.build/DerivedSources/generated.swift", 0),
            ("file:///demo/Sources/Second.swift", 1),
        ] {
            let message = json!({"jsonrpc":"2.0","method":"workspace/didChangeWatchedFiles",
                "params":{"changes":[{"uri":uri,"type":2}]}});
            let mut upstream = Vec::new();
            session
                .client(message.clone(), &mut upstream, &mut Vec::new())
                .unwrap();
            assert_eq!(session.generation, generation);
            let body = read_message(&mut upstream.as_slice()).unwrap();
            assert_eq!(serde_json::from_slice::<Value>(&body).unwrap(), message);
        }
    }
}
