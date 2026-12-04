//! Zed extension for Swift and Xcode projects.
//!
//! It defines the Swift language (languages/swift) and is otherwise a launcher:
//! sourcekit-lsp for completion, `zed-xcode-lsp` (crates/zed-xcode-lsp) for everything
//! Xcode, `sweetpad dap` to debug an Xcode scheme and `lldb-dap` to debug a
//! Swift package.

mod sourcekit;

use serde_json::{json, Value};
use sourcekit::SourceKitLsp;
use zed_extension_api::{
    self as zed,
    lsp::{Completion, Symbol},
    settings::LspSettings, CodeLabel, DownloadedFileType, GithubReleaseOptions, LanguageServerInstallationStatus, DebugAdapterBinary, DebugConfig, DebugRequest,
    DebugScenario, DebugTaskDefinition, LanguageServerId, Result,
    StartDebuggingRequestArguments, StartDebuggingRequestArgumentsRequest, TaskTemplate, Worktree,
};

const SERVER: &str = "zed-xcode-lsp";
const ADAPTER: &str = "zed-xcode-lsp";
/// lldb-dap, for Swift packages and plain executables.
const SWIFT_ADAPTER: &str = "Swift";

/// Where releases of `zed-xcode-lsp` are published.
const REPOSITORY: &str = "emmanuel-defreitas/zed-xcode-lsp";
/// The release asset for macOS: a gzipped tar holding the `zed-xcode-lsp` binary.
const ASSET_SUFFIX: &str = "macos-universal.tar.gz";
/// The downloaded binary, inside the extension's work directory. The bundled
/// tasks (languages/swift/tasks.json) look for it at this path too.
const DOWNLOAD_DIR: &str = "zed-xcode-lsp";
const DOWNLOADED: &str = "zed-xcode-lsp/zed-xcode-lsp";
const DOWNLOADED_VERSION: &str = "zed-xcode-lsp/.version";

struct XcodeExtension {
    sourcekit: SourceKitLsp,
}

/// Downloads the latest released `zed-xcode-lsp` unless it is already here, and
/// returns its path. A copy from an earlier run is used when GitHub cannot be
/// reached.
fn downloaded_xcode_lsp(language_server_id: &LanguageServerId) -> Result<String> {
    let have = std::fs::metadata(DOWNLOADED).is_ok_and(|file| file.is_file());
    zed::set_language_server_installation_status(language_server_id, &LanguageServerInstallationStatus::CheckingForUpdate);
    let options = GithubReleaseOptions { require_assets: true, pre_release: false };
    let release = match zed::latest_github_release(REPOSITORY, options) {
        Ok(release) => release,
        Err(_) if have => return Ok(DOWNLOADED.to_string()),
        Err(err) => {
            return Err(format!(
                "{SERVER} is not on PATH and could not be downloaded from github.com/{REPOSITORY}: {err}. \
                 Build it with `cargo install --path crates/zed-xcode-lsp`, or set lsp.{SERVER}.binary.path in settings."
            ))
        }
    };
    if have && std::fs::read_to_string(DOWNLOADED_VERSION).is_ok_and(|version| version.trim() == release.version) {
        return Ok(DOWNLOADED.to_string());
    }
    let asset = release
        .assets
        .iter()
        .find(|asset| asset.name.ends_with(ASSET_SUFFIX))
        .ok_or_else(|| format!("release {} of {REPOSITORY} has no *{ASSET_SUFFIX} asset", release.version))?;
    zed::set_language_server_installation_status(language_server_id, &LanguageServerInstallationStatus::Downloading);
    let _ = std::fs::remove_dir_all(DOWNLOAD_DIR);
    zed::download_file(&asset.download_url, DOWNLOAD_DIR, DownloadedFileType::GzipTar)
        .map_err(|err| format!("could not download {}: {err}", asset.name))?;
    zed::make_file_executable(DOWNLOADED)?;
    std::fs::write(DOWNLOADED_VERSION, &release.version).map_err(|err| err.to_string())?;
    Ok(DOWNLOADED.to_string())
}

/// The `zed-xcode-lsp` binary: the configured one, else the one on PATH, else the
/// released one, downloaded on first use.
fn xcode_lsp_path(language_server_id: &LanguageServerId, worktree: &Worktree) -> Result<String> {
    let configured = LspSettings::for_worktree(SERVER, worktree)
        .ok()
        .and_then(|settings| settings.binary)
        .and_then(|binary| binary.path);
    match configured.or_else(|| worktree.which(SERVER)) {
        Some(path) => Ok(path),
        None => downloaded_xcode_lsp(language_server_id),
    }
}

/// lldb-dap from swiftly, the Xcode toolchain, or PATH.
fn lldb_dap(user_path: Option<String>, worktree: &Worktree) -> Option<(String, Vec<String>)> {
    user_path
        .map(|path| (path, Vec::new()))
        .or_else(|| Some((worktree.which("swiftly")?, vec!["run".into(), "lldb-dap".into()])))
        .or_else(|| Some((worktree.which("xcrun")?, vec!["lldb-dap".into()])))
        .or_else(|| Some((worktree.which("lldb-dap")?, Vec::new())))
}

fn request_kind(config: &Value) -> StartDebuggingRequestArgumentsRequest {
    match config.get("request").and_then(Value::as_str) {
        Some("attach") => StartDebuggingRequestArgumentsRequest::Attach,
        _ => StartDebuggingRequestArgumentsRequest::Launch,
    }
}

impl zed::Extension for XcodeExtension {
    fn new() -> Self {
        Self { sourcekit: SourceKitLsp::new() }
    }

    fn language_server_command(
        &mut self,
        language_server_id: &LanguageServerId,
        worktree: &Worktree,
    ) -> Result<zed::Command> {
        if language_server_id.as_ref() == SourceKitLsp::SERVER_ID {
            let xcode_lsp = xcode_lsp_path(language_server_id, worktree).ok();
            return self.sourcekit.language_server_command(language_server_id, worktree, xcode_lsp);
        }
        let binary = LspSettings::for_worktree(SERVER, worktree)
            .ok()
            .and_then(|settings| settings.binary);
        let command = xcode_lsp_path(language_server_id, worktree)?;
        Ok(zed::Command {
            command,
            args: binary.and_then(|binary| binary.arguments).unwrap_or_default(),
            // The server shells out to sweetpad and swiftlint, so it needs the user's PATH.
            env: worktree.shell_env(),
        })
    }

    fn language_server_initialization_options(
        &mut self,
        language_server_id: &LanguageServerId,
        worktree: &Worktree,
    ) -> Result<Option<Value>> {
        Ok(LspSettings::for_worktree(language_server_id.as_ref(), worktree)
            .ok()
            .and_then(|settings| settings.initialization_options))
    }

    fn label_for_completion(&self, language_server_id: &LanguageServerId, completion: Completion) -> Option<CodeLabel> {
        (language_server_id.as_ref() == SourceKitLsp::SERVER_ID).then(|| self.sourcekit.label_for_completion(completion))?
    }

    fn label_for_symbol(&self, language_server_id: &LanguageServerId, symbol: Symbol) -> Option<CodeLabel> {
        (language_server_id.as_ref() == SourceKitLsp::SERVER_ID).then(|| self.sourcekit.label_for_symbol(symbol))?
    }

    fn get_dap_binary(
        &mut self,
        adapter_name: String,
        config: DebugTaskDefinition,
        user_provided_debug_adapter_path: Option<String>,
        worktree: &Worktree,
    ) -> Result<DebugAdapterBinary, String> {
        let parsed: Value = serde_json::from_str(&config.config)
            .map_err(|err| format!("invalid debug configuration: {err}"))?;
        if adapter_name == SWIFT_ADAPTER {
            let (command, arguments) = lldb_dap(user_provided_debug_adapter_path, worktree).ok_or("could not find lldb-dap")?;
            let envs = parsed["env"]
                .as_object()
                .map(|env| env.iter().filter_map(|(key, value)| Some((key.clone(), value.as_str()?.to_string()))).collect())
                .unwrap_or_default();
            return Ok(DebugAdapterBinary {
                command: Some(command),
                arguments,
                envs,
                cwd: Some(parsed["cwd"].as_str().map(str::to_string).unwrap_or_else(|| worktree.root_path())),
                connection: None,
                request_args: StartDebuggingRequestArguments {
                    request: request_kind(&parsed),
                    configuration: config.config,
                },
            });
        }
        if adapter_name != ADAPTER {
            return Err(format!("unknown debug adapter {adapter_name}"));
        }
        let command = user_provided_debug_adapter_path
            .or_else(|| worktree.which("sweetpad"))
            .ok_or("sweetpad was not found on PATH (brew install sweetpad-dev/tap/sweetpad)")?;
        Ok(DebugAdapterBinary {
            command: Some(command),
            arguments: vec!["dap".to_string()],
            envs: worktree.shell_env(),
            cwd: Some(worktree.root_path()),
            connection: None,
            request_args: StartDebuggingRequestArguments {
                request: request_kind(&parsed),
                configuration: config.config,
            },
        })
    }

    fn dap_request_kind(
        &mut self,
        _adapter_name: String,
        config: Value,
    ) -> Result<StartDebuggingRequestArgumentsRequest, String> {
        Ok(request_kind(&config))
    }

    fn dap_config_to_scenario(&mut self, config: DebugConfig) -> Result<DebugScenario, String> {
        let mut scenario = json!({ "stopOnEntry": config.stop_on_entry.unwrap_or(false) });
        match config.request {
            DebugRequest::Launch(launch) => {
                scenario["request"] = json!("launch");
                scenario["cwd"] = json!(launch.cwd.unwrap_or_else(|| "$ZED_WORKTREE_ROOT".into()));
                // An empty program means "the scheme's product": sweetpad builds and launches it.
                if !launch.program.is_empty() {
                    scenario["program"] = json!(launch.program);
                    scenario["args"] = json!(launch.args);
                    let env: serde_json::Map<String, Value> =
                        launch.envs.into_iter().map(|(key, value)| (key, json!(value))).collect();
                    scenario["env"] = Value::Object(env);
                }
            }
            DebugRequest::Attach(attach) => {
                scenario["request"] = json!("attach");
                if let Some(pid) = attach.process_id {
                    scenario["pid"] = json!(pid);
                }
            }
        }
        Ok(DebugScenario {
            label: config.label,
            adapter: config.adapter,
            build: None,
            config: scenario.to_string(),
            tcp_connection: None,
        })
    }

    /// Lets a `sweetpad run` task be started under the debugger.
    fn dap_locator_create_scenario(
        &mut self,
        _locator_name: String,
        build_task: TaskTemplate,
        resolved_label: String,
        debug_adapter_name: String,
    ) -> Option<DebugScenario> {
        let is_run = build_task.command == "sweetpad"
            && build_task.args.first().map(String::as_str) == Some("run");
        if debug_adapter_name != ADAPTER || !is_run {
            return None;
        }
        let cwd = build_task.cwd.unwrap_or_else(|| "$ZED_WORKTREE_ROOT".into());
        Some(DebugScenario {
            label: resolved_label,
            adapter: debug_adapter_name,
            build: None,
            config: json!({ "request": "launch", "cwd": cwd }).to_string(),
            tcp_connection: None,
        })
    }
}

zed::register_extension!(XcodeExtension);
