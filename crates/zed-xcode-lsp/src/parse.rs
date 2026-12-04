//! Parsers for sweetpad and swiftlint output, and the source scan behind code lenses.

use serde_json::Value;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq)]
pub struct Diag {
    pub path: PathBuf,
    /// 1-based, as the tools report it.
    pub line: u32,
    /// 1-based; 1 when the tool gave no column.
    pub col: u32,
    pub message: String,
    pub is_error: bool,
    /// The swiftlint rule, for diagnostics that came from swiftlint.
    pub rule: Option<String>,
}

#[derive(Debug, PartialEq)]
pub enum BuildEvent {
    Diagnostic(Diag),
    Task(String),
    Result {
        ok: bool,
        message: Option<String>,
        diagnostics: Vec<Diag>,
    },
    Other,
}

/// Splits `path:line:col`, `path:line` or a bare `path`.
pub fn parse_location(location: &str) -> Option<(PathBuf, u32, u32)> {
    if location.is_empty() {
        return None;
    }
    let parts: Vec<&str> = location.rsplitn(3, ':').collect();
    let number = |s: &str| s.parse::<u32>().ok();
    match parts.as_slice() {
        [col, line, path] if number(col).is_some() && number(line).is_some() => {
            Some((PathBuf::from(path), number(line)?, number(col)?))
        }
        [line, rest @ ..] if number(line).is_some() && !rest.is_empty() => {
            let path = location.rsplit_once(':')?.0;
            Some((PathBuf::from(path), number(line)?, 1))
        }
        _ => Some((PathBuf::from(location), 1, 1)),
    }
}

fn diag_from_value(value: &Value) -> Option<Diag> {
    let (path, line, col) = parse_location(value.get("location")?.as_str()?)?;
    Some(Diag {
        path,
        line,
        col,
        message: value.get("message")?.as_str()?.to_string(),
        is_error: value.get("severity").and_then(Value::as_str) != Some("warning"),
        rule: None,
    })
}

fn diags_from_array(value: Option<&Value>) -> Vec<Diag> {
    value
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(diag_from_value).collect())
        .unwrap_or_default()
}

/// One line of `sweetpad build -o ndjson`.
pub fn parse_build_line(line: &str) -> BuildEvent {
    let Ok(value) = serde_json::from_str::<Value>(line.trim()) else {
        return BuildEvent::Other;
    };
    match value.get("event").and_then(Value::as_str) {
        Some("diagnostic") => diag_from_value(&value)
            .map(BuildEvent::Diagnostic)
            .unwrap_or(BuildEvent::Other),
        Some("task") => match value.get("name").and_then(Value::as_str) {
            Some(name) => BuildEvent::Task(name.to_string()),
            None => BuildEvent::Other,
        },
        Some("result") => {
            let error = value.get("error");
            BuildEvent::Result {
                ok: value.get("ok").and_then(Value::as_bool).unwrap_or(false),
                message: error
                    .and_then(|e| e.get("message"))
                    .and_then(Value::as_str)
                    .map(str::to_string),
                diagnostics: diags_from_array(error.and_then(|e| e.get("diagnostics"))),
            }
        }
        _ => BuildEvent::Other,
    }
}

/// The `{schema, ok, data}` envelope of `sweetpad build diagnostics -o json`.
pub fn parse_recorded_diagnostics(envelope: &Value) -> Vec<Diag> {
    diags_from_array(envelope.get("data").and_then(|d| d.get("diagnostics")))
}

/// The array `swiftlint lint --reporter json` prints.
pub fn parse_swiftlint(output: &str) -> Vec<Diag> {
    let Ok(Value::Array(items)) = serde_json::from_str::<Value>(output.trim()) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            let rule = item.get("rule_id").and_then(Value::as_str).unwrap_or("swiftlint");
            Some(Diag {
                path: PathBuf::from(item.get("file")?.as_str()?),
                line: item.get("line").and_then(Value::as_u64).unwrap_or(1) as u32,
                col: item.get("character").and_then(Value::as_u64).unwrap_or(1) as u32,
                message: format!("{} ({rule})", item.get("reason")?.as_str()?),
                is_error: item.get("severity").and_then(Value::as_str) == Some("Error"),
                rule: Some(rule.to_string()),
            })
        })
        .collect()
}

/// The test target a file belongs to: a target named like one of the file's
/// directories, else the only target whose name ends in "Tests".
pub fn test_target<'a>(targets: &'a [String], path: &Path) -> Option<&'a str> {
    let by_directory = path
        .ancestors()
        .skip(1)
        .filter_map(|dir| dir.file_name()?.to_str())
        .find_map(|dir| targets.iter().find(|target| target.as_str() == dir));
    if let Some(target) = by_directory {
        return Some(target);
    }
    let mut test_targets = targets.iter().filter(|target| target.ends_with("Tests"));
    match (test_targets.next(), test_targets.next()) {
        (Some(only), None) => Some(only),
        _ => None,
    }
}

/// The target a source file is built into: a target named like one of the file's
/// directories, else the only target that is not a test target.
pub fn owning_target<'a>(targets: &'a [String], path: &Path) -> Option<&'a str> {
    let by_directory = path
        .ancestors()
        .skip(1)
        .filter_map(|dir| dir.file_name()?.to_str())
        .find_map(|dir| targets.iter().find(|target| target.as_str() == dir));
    if let Some(target) = by_directory {
        return Some(target);
    }
    let mut apps = targets.iter().filter(|target| !target.ends_with("Tests"));
    match (apps.next(), apps.next()) {
        (Some(only), None) => Some(only),
        _ => None,
    }
}

/// What one target compiles, as `sweetpad pbxproj membership list` reports it.
#[derive(Debug, PartialEq)]
pub struct Membership {
    pub target: String,
    /// Source files listed one by one.
    files: Vec<PathBuf>,
    /// Synchronized folders, each with the files inside it the target leaves out.
    folders: Vec<(PathBuf, Vec<PathBuf>)>,
}

impl Membership {
    /// The Swift files the target compiles, found on disk for synchronized folders.
    pub fn sources(&self) -> Vec<PathBuf> {
        let is_swift = |path: &Path| path.extension().is_some_and(|ext| ext == "swift");
        let mut found: Vec<PathBuf> = self.files.iter().filter(|file| is_swift(file)).cloned().collect();
        for (dir, left_out) in &self.folders {
            let mut pending = vec![dir.clone()];
            while let Some(dir) = pending.pop() {
                for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
                    let path = entry.path();
                    if path.is_dir() {
                        pending.push(path);
                    } else if is_swift(&path) && !left_out.contains(&path) {
                        found.push(path);
                    }
                }
            }
        }
        found.sort();
        found
    }
}

/// Reads the membership envelope. Its paths are relative to `project_dir`, the
/// directory holding the `.xcodeproj`.
pub fn parse_membership(envelope: &Value, project_dir: &Path) -> Vec<Membership> {
    let list = |value: &Value| value.as_array().cloned().unwrap_or_default();
    list(&envelope["data"]["targets"])
        .iter()
        .filter_map(|target| {
            let files = list(&target["explicit"])
                .iter()
                .filter(|entry| entry["phase"] == "sources")
                .filter_map(|entry| Some(project_dir.join(entry["path"].as_str()?)))
                .collect();
            let folders = list(&target["folders"])
                .iter()
                .filter_map(|folder| {
                    let dir = project_dir.join(folder["dir"].as_str()?);
                    let left_out = list(&folder["exceptions"]).iter().filter_map(Value::as_str).map(|path| dir.join(path)).collect();
                    Some((dir, left_out))
                })
                .collect();
            Some(Membership { target: target["target"].as_str()?.to_string(), files, folders })
        })
        .collect()
}

/// The projects a workspace lists in its `contents.xcworkspacedata`, leaving out
/// those in hidden folders such as `Tuist/.build`, which hold dependencies.
/// `workspace_dir` is the folder the `.xcworkspace` is in.
pub fn workspace_projects(contents: &str, workspace_dir: &Path) -> Vec<PathBuf> {
    contents
        .split("location")
        .skip(1)
        .filter_map(|rest| rest.split('"').nth(1))
        .filter_map(|location| location.split_once(':'))
        .filter(|(_, path)| path.ends_with(".xcodeproj"))
        .filter(|(_, path)| !Path::new(path).components().any(|part| part.as_os_str().to_string_lossy().starts_with('.')))
        .map(|(kind, path)| if kind == "absolute" { PathBuf::from(path) } else { workspace_dir.join(path) })
        .collect()
}

/// The targets that compile `path`.
pub fn member_targets<'a>(members: &'a [Membership], path: &Path) -> Vec<&'a str> {
    members
        .iter()
        .filter(|member| {
            member.files.iter().any(|file| file == path)
                || member.folders.iter().any(|(dir, left_out)| path.starts_with(dir) && !left_out.iter().any(|out| out == path))
        })
        .map(|member| member.target.as_str())
        .collect()
}

/// Test targets are told apart by name; sweetpad lists targets without their kind.
pub fn is_test_target(target: &str) -> bool {
    target.ends_with("Tests")
}

/// The `--only-testing` identifier for a gutter task, which knows the names but
/// not the target. Swift Testing functions are addressed as `name()`.
pub fn gutter_identifier(target: &str, class: Option<&str>, func: Option<&str>, swift_testing: bool) -> String {
    let mut identifier = target.to_string();
    for part in [class, func].into_iter().flatten().filter(|part| !part.is_empty()) {
        identifier.push('/');
        identifier.push_str(part);
    }
    if swift_testing && func.is_some_and(|func| !func.is_empty()) {
        identifier.push_str("()");
    }
    identifier
}

/// The LSP position just past the end of `text` (UTF-16 columns).
pub fn end_position(text: &str) -> (u32, u32) {
    let last_line = text.rsplit('\n').next().unwrap_or("");
    (text.matches('\n').count() as u32, last_line.encode_utf16().count() as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn location_forms() {
        assert_eq!(parse_location("/a/b.swift:3:14"), Some(("/a/b.swift".into(), 3, 14)));
        assert_eq!(parse_location("/a/b.swift:3"), Some(("/a/b.swift".into(), 3, 1)));
        assert_eq!(parse_location("/a/b.swift"), Some(("/a/b.swift".into(), 1, 1)));
        assert_eq!(parse_location(""), None);
    }

    // Lines captured from `sweetpad build -o ndjson` (0.1.36).
    #[test]
    fn build_stream() {
        let diag = r#"{"event":"diagnostic","location":"/p/App/main.swift:1:14","message":"cannot convert value of type 'String' to specified type 'Int'","severity":"error"}"#;
        let BuildEvent::Diagnostic(d) = parse_build_line(diag) else { panic!() };
        assert_eq!((d.line, d.col, d.is_error), (1, 14, true));

        assert_eq!(
            parse_build_line(r#"{"event":"task","kind":"compile","name":"main.swift"}"#),
            BuildEvent::Task("main.swift".into())
        );

        let result = r#"{"error":{"code":"build_failure","diagnostics":[{"event":"diagnostic","location":"/p/App/main.swift:1:14","message":"m","severity":"warning"}],"message":"building the project: xcodebuild exited with a non-zero status"},"event":"result","ok":false}"#;
        let BuildEvent::Result { ok, message, diagnostics } = parse_build_line(result) else { panic!() };
        assert!(!ok);
        assert!(message.unwrap().starts_with("building the project"));
        assert_eq!(diagnostics.len(), 1);
        assert!(!diagnostics[0].is_error);

        assert_eq!(parse_build_line("Building for debugging..."), BuildEvent::Other);
    }

    #[test]
    fn recorded_diagnostics() {
        let envelope = serde_json::json!({"data": {"diagnostics": [
            {"event": "diagnostic", "location": "/p/a.swift:2:5", "message": "m", "severity": "error"}
        ], "errors": 1}, "ok": true, "schema": 1});
        assert_eq!(parse_recorded_diagnostics(&envelope).len(), 1);
    }

    #[test]
    fn swiftlint() {
        let out = r#"[{"character":5,"file":"/p/main.swift","line":1,"reason":"Variable name 'x' should be between 3 and 40 characters long","rule_id":"identifier_name","severity":"Error","type":"Identifier Name"}]"#;
        let diags = parse_swiftlint(out);
        assert_eq!(diags.len(), 1);
        assert!(diags[0].is_error);
        assert!(diags[0].message.ends_with("(identifier_name)"));
        assert_eq!(diags[0].rule.as_deref(), Some("identifier_name"));
        assert!(parse_swiftlint("").is_empty());
    }

    #[test]
    fn targets_and_identifiers() {
        let targets = vec!["App".to_string(), "AppTests".to_string(), "AppUITests".to_string()];
        assert_eq!(test_target(&targets, Path::new("/p/AppUITests/Flow.swift")), Some("AppUITests"));
        // Two test targets and no matching directory: ambiguous.
        assert_eq!(test_target(&targets, Path::new("/p/Other/Flow.swift")), None);
        assert_eq!(test_target(&targets[..2], Path::new("/p/Other/Flow.swift")), Some("AppTests"));

        assert_eq!(owning_target(&targets, Path::new("/p/Sources/Home.swift")), Some("App"));
        assert_eq!(owning_target(&targets, Path::new("/p/AppTests/Home.swift")), Some("AppTests"));

        assert_eq!(gutter_identifier("T", Some("Suite"), Some("adds"), true), "T/Suite/adds()");
        assert_eq!(gutter_identifier("T", Some("Case"), Some("testIt"), false), "T/Case/testIt");
        assert_eq!(gutter_identifier("T", Some("Case"), None, false), "T/Case");
        assert_eq!(gutter_identifier("T", None, Some("bare"), true), "T/bare()");
    }

    #[test]
    fn end_of_text() {
        assert_eq!(end_position("a\nbc"), (1, 2));
        assert_eq!(end_position("a\n"), (1, 0));
        assert_eq!(end_position(""), (0, 0));
    }

    // Shape captured from `sweetpad pbxproj membership list -o json` (0.1.36).
    #[test]
    fn membership() {
        let envelope = serde_json::json!({ "ok": true, "data": { "targets": [
            { "target": "App", "explicit": [
                { "path": "App/Main.swift", "phase": "sources" },
                { "path": "App/Info.swift", "phase": "resources" },
            ], "folders": [{ "dir": "Synced", "exceptions": ["Out.swift"] }] },
            { "target": "AppTests", "explicit": [{ "path": "AppTests/T.swift", "phase": "sources" }], "folders": [] },
        ] } });
        let members = parse_membership(&envelope, Path::new("/p"));
        let owners = |path: &str| member_targets(&members, Path::new(path));
        assert_eq!(owners("/p/App/Main.swift"), ["App"]);
        assert_eq!(owners("/p/Synced/Sub/In.swift"), ["App"]);
        assert_eq!(owners("/p/AppTests/T.swift"), ["AppTests"]);
        assert!(owners("/p/Synced/Out.swift").is_empty(), "left out of the synchronized folder");
        assert!(owners("/p/App/Info.swift").is_empty(), "a resource is not compiled");
        assert!(owners("/p/Loose/L.swift").is_empty());
        assert!(is_test_target("AppTests") && !is_test_target("App"));
    }

    // Written by `tuist generate` for a project with one external dependency.
    #[test]
    fn workspace_members() {
        let contents = r#"<Workspace version = "1.0">
   <FileRef
      location = "group:TodoApp.xcodeproj">
   </FileRef>
   <Group location = "container:" name = "Dependencies">
      <FileRef location = "group:Tuist/.build/tuist-derived/Projects/Inject/Inject.xcodeproj"></FileRef>
      <FileRef location = "absolute:/elsewhere/Kit.xcodeproj"></FileRef>
   </Group>
</Workspace>"#;
        let projects = workspace_projects(contents, Path::new("/p"));
        assert_eq!(projects, [PathBuf::from("/p/TodoApp.xcodeproj"), PathBuf::from("/elsewhere/Kit.xcodeproj")]);
    }
}
