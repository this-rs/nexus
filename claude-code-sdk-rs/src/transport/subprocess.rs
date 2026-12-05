//! Subprocess-based transport implementation
//!
//! This module implements the Transport trait using a subprocess to run the Claude CLI.

use super::{InputMessage, Transport, TransportState};
use crate::{
    errors::{Result, SdkError},
    types::{ClaudeCodeOptions, ControlRequest, ControlResponse, Message, PermissionMode},
};
use async_trait::async_trait;
use futures::stream::{Stream, StreamExt};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{broadcast, mpsc};
use tracing::{debug, error, info, warn};

/// Default buffer size for channels
const CHANNEL_BUFFER_SIZE: usize = 100;

/// Refusal returned by every write path once `end_input` has closed stdin.
///
/// `end_input` drops the stdin sender but leaves the state `Connected`, so a
/// later write passes the state check and lands here. The message used to be
/// "Stdin channel not available", which told the caller what was missing but
/// not why — and the only way to get there is `end_input`.
const INPUT_CLOSED: &str =
    "Input closed: end_input() was called, no further message can be sent on this session";

/// Minimum required CLI version.
///
/// This is a *compatibility floor*, not a hard requirement: the CLI version a
/// session actually needs depends on the model it targets. Recent models are
/// gated server-side and the API rejects older CLIs with an opaque HTTP 400
/// ("Claude Code X does not support this model"). That rejection can surface at
/// any point in a session -- including mid-compaction, where it leaves the
/// session wedged on "prompt is too long" with no way to recover.
///
/// Keeping this at the newest known-good version means we emit a clear warning
/// at connect time instead of failing opaquely later.
const MIN_CLI_VERSION: (u32, u32, u32) = (2, 1, 280);

/// Simple semantic version struct
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct SemVer {
    /// Major version number.
    pub major: u32,
    /// Minor version number.
    pub minor: u32,
    /// Patch version number.
    pub patch: u32,
}

impl std::fmt::Display for SemVer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

impl SemVer {
    /// Create a new `SemVer` from major, minor, patch components.
    pub fn new(major: u32, minor: u32, patch: u32) -> Self {
        Self {
            major,
            minor,
            patch,
        }
    }

    /// Parse semantic version from string (e.g., "2.0.0", "v2.0.0", or the
    /// CLI's `--version` output "2.1.280 (Claude Code)").
    pub fn parse(version: &str) -> Option<Self> {
        // `claude --version` prints "2.1.280 (Claude Code)": keep only the
        // first token. Without this the patch component was "280 (Claude
        // Code)", failed to parse and silently became 0 — every up-to-date
        // CLI was reported as 2.1.0, "below the recommended version".
        let version = version.split_whitespace().next().unwrap_or("");
        let version = version.trim_start_matches('v');

        // Handle versions like "@anthropic-ai/claude-code/2.0.0"
        let version = if let Some(v) = version.split('/').next_back() {
            v
        } else {
            version
        };

        let parts: Vec<&str> = version.split('.').collect();
        if parts.len() < 2 {
            return None;
        }

        // Numeric prefix of the patch ("280-beta.1" → 280).
        let patch = parts
            .get(2)
            .map(|p| {
                p.chars()
                    .take_while(char::is_ascii_digit)
                    .collect::<String>()
            })
            .and_then(|p| p.parse().ok())
            .unwrap_or(0);
        Some(Self {
            major: parts[0].parse().ok()?,
            minor: parts.get(1)?.parse().ok()?,
            patch,
        })
    }
}

/// Get the installed Claude CLI version by running `<cli_path> --version`.
///
/// Returns `None` if the CLI is not found, the command fails, or the version
/// string cannot be parsed. Never panics. Timeout: 5 seconds.
///
/// # Example
///
/// ```rust,no_run
/// # use nexus_claude::transport::subprocess::{get_cli_version, find_claude_cli};
/// # async fn example() {
/// if let Ok(cli_path) = find_claude_cli() {
///     if let Some(version) = get_cli_version(&cli_path).await {
///         println!("Claude CLI version: {}", version);
///     }
/// }
/// # }
/// ```
pub async fn get_cli_version(cli_path: &std::path::Path) -> Option<SemVer> {
    get_cli_version_with_policy(cli_path, &super::spawn::EnvPolicy::InheritAll).await
}

/// The oldest CLI version this SDK is known to work with ([`MIN_CLI_VERSION`]),
/// for a caller that reports a health check rather than a warning.
pub(crate) fn min_cli_version() -> SemVer {
    SemVer::new(MIN_CLI_VERSION.0, MIN_CLI_VERSION.1, MIN_CLI_VERSION.2)
}

/// [`get_cli_version`] with the environment policy of the session about to start:
/// the version probe runs the same executable, so it gets the same isolation.
pub(crate) async fn get_cli_version_with_policy(
    cli_path: &std::path::Path,
    policy: &super::spawn::EnvPolicy,
) -> Option<SemVer> {
    read_cli_version(super::spawn::isolated_command(cli_path, policy)).await
}

/// A local INSTANCE health probe, not a promise about every future session cwd.
/// Reuse the session resolver and preflight with only the explicitly captured
/// PATH/cwd. No session environment, MCP credentials, download or login is used.
pub(crate) async fn get_cli_version_in(
    cli_path: Option<&Path>,
    policy: &super::spawn::EnvPolicy,
    context: &super::spawn::LaunchContext,
) -> Result<Option<SemVer>> {
    let local = LocalCliContext::for_health(context)?;
    let options = ClaudeCodeOptions {
        cli_path: cli_path.map(Path::to_path_buf),
        ..Default::default()
    };
    let path = match (cli_path, resolve_cli_path_in(&options, Some(&local))) {
        (Some(path), Err(SdkError::ConfigError(_))) => {
            return Err(SdkError::CliNotFound {
                searched_paths: path.display().to_string(),
            });
        },
        (_, result) => result?,
    };
    if !path.is_file() {
        return Err(SdkError::CliNotFound {
            searched_paths: path.display().to_string(),
        });
    }
    Ok(read_cli_version(local.command(&path, policy)).await)
}

/// A session preflight gets ONLY its frozen PATH/cwd, not `options.env`: that map
/// can contain MCP credentials. In particular an `env node` shim must find the same
/// interpreter during `--version` and the real launch.
async fn read_cli_version(mut command: Command) -> Option<SemVer> {
    let output = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        command
            .arg("--version")
            .stderr(std::process::Stdio::null())
            .output(),
    )
    .await
    .ok()?
    .ok()?;

    let version_str = String::from_utf8_lossy(&output.stdout);
    SemVer::parse(version_str.trim())
}

fn settings_value_for(options: &ClaudeCodeOptions) -> Option<String> {
    let has_settings = options.settings.is_some();
    let has_sandbox = options.sandbox.is_some();

    if !has_settings && !has_sandbox {
        return None;
    }

    // If only settings path and no sandbox, pass through as-is
    if has_settings && !has_sandbox {
        return options.settings.clone();
    }

    // If we have sandbox settings, merge into a JSON object (Python parity)
    let mut settings_obj = serde_json::Map::new();

    if let Some(ref settings) = options.settings {
        let settings_str = settings.trim();

        let load_as_json_string = |s: &str| -> Option<serde_json::Map<String, serde_json::Value>> {
            match serde_json::from_str::<serde_json::Value>(s) {
                Ok(serde_json::Value::Object(map)) => Some(map),
                Ok(_) => {
                    warn!("Settings JSON must be an object; ignoring provided JSON settings");
                    None
                },
                Err(_) => None,
            }
        };

        let load_from_file = |path: &Path| -> Option<serde_json::Map<String, serde_json::Value>> {
            let content = std::fs::read_to_string(path).ok()?;
            match serde_json::from_str::<serde_json::Value>(&content) {
                Ok(serde_json::Value::Object(map)) => Some(map),
                Ok(_) => {
                    warn!("Settings file JSON must be an object: {}", path.display());
                    None
                },
                Err(e) => {
                    warn!("Failed to parse settings file {}: {}", path.display(), e);
                    None
                },
            }
        };

        if settings_str.starts_with('{') && settings_str.ends_with('}') {
            if let Some(map) = load_as_json_string(settings_str) {
                settings_obj = map;
            } else {
                warn!(
                    "Failed to parse settings as JSON, treating as file path: {}",
                    settings_str
                );
                let settings_path = Path::new(settings_str);
                if settings_path.exists() {
                    if let Some(map) = load_from_file(settings_path) {
                        settings_obj = map;
                    }
                } else {
                    warn!("Settings file not found: {}", settings_path.display());
                }
            }
        } else {
            let settings_path = Path::new(settings_str);
            if settings_path.exists() {
                if let Some(map) = load_from_file(settings_path) {
                    settings_obj = map;
                }
            } else {
                warn!("Settings file not found: {}", settings_path.display());
            }
        }
    }

    if let Some(ref sandbox) = options.sandbox {
        match serde_json::to_value(sandbox) {
            Ok(value) => {
                settings_obj.insert("sandbox".to_string(), value);
            },
            Err(e) => {
                warn!("Failed to serialize sandbox settings: {}", e);
            },
        }
    }

    Some(serde_json::Value::Object(settings_obj).to_string())
}

/// Which entry point is building the command line.
#[derive(Debug, Clone, Copy)]
pub(crate) enum CommandMode<'a> {
    /// Long-lived stream-json session over stdin/stdout.
    Stream,
    /// One-shot `--print` query; the prompt is the last argument.
    Print {
        /// The prompt, passed after `--`.
        prompt: &'a str,
    },
}

/// The `--mcp-config` payload: every MCP server with its environment.
fn mcp_config_json(options: &ClaudeCodeOptions) -> String {
    serde_json::json!({ "mcpServers": options.mcp_servers }).to_string()
}

/// Write the MCP configuration to an owner-only file when the options ask for it.
///
/// A failure is an error, never a fallback to the command line: the caller asked
/// for the secrets to stay off `argv`. The returned file must outlive the child.
pub(crate) fn mcp_secret_file(
    options: &ClaudeCodeOptions,
) -> Result<Option<super::spawn::SecretFile>> {
    if !options.mcp_config_via_file || options.mcp_servers.is_empty() {
        return Ok(None);
    }
    super::spawn::SecretFile::create("mcp-config.json", mcp_config_json(options).as_bytes())
        .map(Some)
        .map_err(SdkError::ProcessError)
}

/// The system prompt and the appended prompt the options ask for, as the CLI
/// receives them. `Some("")` is the empty `--system-prompt` Python passes when
/// nothing is configured; `None` means no flag at all.
///
/// `system_prompt_v2` replaces the deprecated pair outright, and a preset only
/// contributes its `append` (no selector flag reaches the CLI).
fn prompt_texts(options: &ClaudeCodeOptions) -> (Option<&str>, Option<&str>) {
    match &options.system_prompt_v2 {
        Some(crate::types::SystemPrompt::String(s)) => (Some(s.as_str()), None),
        Some(crate::types::SystemPrompt::Preset { append, .. }) => (None, append.as_deref()),
        #[allow(deprecated)]
        None => (
            Some(options.system_prompt.as_deref().unwrap_or("")),
            options.append_system_prompt.as_deref(),
        ),
    }
}

/// The owner-only files holding the prompts of a local launch. Both must outlive
/// the child; dropping this deletes them.
#[derive(Default)]
pub(crate) struct PromptFiles {
    system: Option<super::spawn::SecretFile>,
    append: Option<super::spawn::SecretFile>,
}

impl PromptFiles {
    pub(crate) fn system_path(&self) -> Option<&Path> {
        self.system.as_ref().map(|f| f.path())
    }

    pub(crate) fn append_path(&self) -> Option<&Path> {
        self.append.as_ref().map(|f| f.path())
    }
}

/// Write every non-empty prompt to an owner-only file, passed with
/// `--system-prompt-file` / `--append-system-prompt-file` instead of its text.
///
/// Why off `argv`: an orchestrator's system prompt is tens of kilobytes of prose
/// that quotes commands (`cargo test`, `npm run`, ...). On the command line it
/// makes the CLI process MATCH any `pkill -f '<command>'` run by another session
/// on the machine. Measured on 04/11/2026: a `pkill -f 'cargo test'` from an
/// unrelated session killed a live Claude Code session (exit 137) because its
/// 76 KB prompt contained those words. The text is also readable by every local
/// user through `ps`, like the MCP secrets [`mcp_secret_file`] keeps off it.
///
/// A remote launch keeps the text: the file would exist on this machine, not on
/// the one that runs the CLI. A write failure is an error, never a silent return
/// to `argv`.
pub(crate) fn prompt_files(options: &ClaudeCodeOptions) -> Result<PromptFiles> {
    if options.remote.is_some() {
        return Ok(PromptFiles::default());
    }
    let write = |name: &str, text: Option<&str>| -> Result<Option<super::spawn::SecretFile>> {
        match text {
            Some(text) if !text.is_empty() => {
                super::spawn::SecretFile::create(name, text.as_bytes())
                    .map(Some)
                    .map_err(SdkError::ProcessError)
            },
            _ => Ok(None),
        }
    };
    let (system, append) = prompt_texts(options);
    Ok(PromptFiles {
        system: write("system-prompt.txt", system)?,
        append: write("append-system-prompt.txt", append)?,
    })
}

/// The one place a `claude` command line is built: arguments, working directory
/// and environment, through the single launcher of `spawn.rs`. Stdio, process
/// group and the SDK markers stay with the caller because they differ per entry
/// point.
/// Prepares what a remote launch needs to outlive the child (`None` for a local one).
///
/// Fails before anything is spawned: a bad host, a key that is not pinned, an
/// identity readable by others, or an MCP configuration (refused, never forwarded).
pub(crate) fn remote_launch(
    options: &ClaudeCodeOptions,
) -> Result<Option<super::remote::RemoteLaunch>> {
    options
        .remote
        .as_ref()
        .map(|r| super::remote::RemoteLaunch::prepare(r, !options.mcp_servers.is_empty()))
        .transpose()
}

/// The command line of the CLI: local, or the `ssh` command that runs it on the
/// remote machine when `options.remote` is set.
///
/// `remote` comes from [`remote_launch`]. A remote option without it would run
/// the CLI HERE, on a machine the user did not choose, so it stops instead.
pub(crate) fn build_cli_command(
    cli_path: &Path,
    options: &ClaudeCodeOptions,
    mode: CommandMode<'_>,
    mcp_config_file: Option<&Path>,
    prompt_files: &PromptFiles,
    remote: Option<&super::remote::RemoteLaunch>,
) -> Command {
    let context = LocalCliContext::for_options(options);
    build_cli_command_in(
        cli_path,
        options,
        mode,
        mcp_config_file,
        prompt_files,
        remote,
        context.as_ref(),
    )
}

fn build_cli_command_in(
    cli_path: &Path,
    options: &ClaudeCodeOptions,
    mode: CommandMode<'_>,
    mcp_config_file: Option<&Path>,
    prompt_files: &PromptFiles,
    remote: Option<&super::remote::RemoteLaunch>,
    context: Option<&LocalCliContext>,
) -> Command {
    let local = local_cli_command(
        cli_path,
        options,
        mode,
        mcp_config_file,
        prompt_files,
        context,
    );
    match (&options.remote, remote) {
        (None, _) => local,
        (Some(host), Some(launch)) => super::remote::wrap_ssh(local.as_std(), host, launch),
        (Some(_), None) => panic!(
            "remote options without a prepared launch: refusing to run the CLI locally instead"
        ),
    }
}

fn local_cli_command(
    cli_path: &Path,
    options: &ClaudeCodeOptions,
    mode: CommandMode<'_>,
    mcp_config_file: Option<&Path>,
    prompt_files: &PromptFiles,
    launch_context: Option<&LocalCliContext>,
) -> Command {
    // The single launcher: with an allowlist policy the child starts from an
    // EMPTY environment. This must stay the first thing done to the command —
    // `env_clear` also drops every variable set before it. A bare `cli_path` (`claude`)
    // is resolved against the `PATH` `options.env` sets (the operator's `process_path`),
    // not the server's inherited one, so the CLI that runs is the one the session's
    // environment selects — resolved BEFORE the loop below applies `options.env`.
    let mut context = super::spawn::LaunchContext::from_env(options.env.iter());
    if let Some(cwd) = &options.cwd {
        context = context.with_cwd(cwd.clone());
    }
    let mut cmd = match launch_context {
        Some(launch) => launch.command(cli_path, &options.env_policy),
        None => super::spawn::isolated_command_in(cli_path, &options.env_policy, &context),
    };

    // Always use output-format stream-json and verbose (like Python SDK)
    cmd.arg("--output-format").arg("stream-json");
    cmd.arg("--verbose");

    // For streaming/interactive mode, also add input-format stream-json
    if matches!(mode, CommandMode::Stream) {
        cmd.arg("--input-format").arg("stream-json");
    }

    // Include partial messages if requested
    if options.include_partial_messages {
        cmd.arg("--include-partial-messages");
    }

    // Add debug-to-stderr flag if debug_stderr is set
    if options.debug_stderr.is_some() {
        cmd.arg("--debug-to-stderr");
    }

    // Handle max_output_tokens (priority: option > env var)
    // Maximum safe value is 32000, values above this may cause issues
    if let Some(max_tokens) = options.max_output_tokens {
        // Option takes priority - validate and cap at 32000
        let capped = max_tokens.clamp(1, 32000);
        cmd.env("CLAUDE_CODE_MAX_OUTPUT_TOKENS", capped.to_string());
        debug!("Setting max_output_tokens from option: {}", capped);
    } else {
        // Fall back to environment variable handling
        if let Ok(current_value) = std::env::var("CLAUDE_CODE_MAX_OUTPUT_TOKENS") {
            if let Ok(tokens) = current_value.parse::<u32>() {
                if tokens > 32000 {
                    warn!(
                        "CLAUDE_CODE_MAX_OUTPUT_TOKENS={} exceeds maximum safe value of 32000, overriding to 32000",
                        tokens
                    );
                    cmd.env("CLAUDE_CODE_MAX_OUTPUT_TOKENS", "32000");
                }
                // If it's <= 32000, leave it as is
            } else {
                // Invalid value, set to safe default
                warn!(
                    "Invalid CLAUDE_CODE_MAX_OUTPUT_TOKENS value: {}, setting to 8192",
                    current_value
                );
                cmd.env("CLAUDE_CODE_MAX_OUTPUT_TOKENS", "8192");
            }
        }
    }

    // System prompts (match Python SDK behavior)
    //
    // Python always passes `--system-prompt ""` when `system_prompt` is None.
    // A non-empty prompt goes by file when `prompt_files` holds one: see
    // [`prompt_files`] for why the text must stay off `argv`.
    let (system, append) = prompt_texts(options);
    match (system, prompt_files.system_path()) {
        (Some(_), Some(path)) => {
            cmd.arg("--system-prompt-file").arg(path);
        },
        (Some(text), None) => {
            cmd.arg("--system-prompt").arg(text);
        },
        (None, _) => {},
    }
    match (append, prompt_files.append_path()) {
        (Some(_), Some(path)) => {
            cmd.arg("--append-system-prompt-file").arg(path);
        },
        (Some(text), None) => {
            cmd.arg("--append-system-prompt").arg(text);
        },
        (None, _) => {},
    }

    // Tool configuration
    if !options.allowed_tools.is_empty() {
        cmd.arg("--allowedTools")
            .arg(options.allowed_tools.join(","));
    }
    if !options.disallowed_tools.is_empty() {
        cmd.arg("--disallowedTools")
            .arg(options.disallowed_tools.join(","));
    }

    // Permission mode. A native string (one of the CLI's modes the enum
    // cannot name: `auto`, `dontAsk`, `manual`) is written verbatim and
    // replaces the enum; without one the enum is rendered as always.
    if let Some(native) = &options.permission_mode_native {
        cmd.arg("--permission-mode").arg(native);
    } else {
        match options.permission_mode {
            PermissionMode::Default => {
                cmd.arg("--permission-mode").arg("default");
            },
            PermissionMode::AcceptEdits => {
                cmd.arg("--permission-mode").arg("acceptEdits");
            },
            PermissionMode::Plan => {
                cmd.arg("--permission-mode").arg("plan");
            },
            PermissionMode::BypassPermissions => {
                cmd.arg("--permission-mode").arg("bypassPermissions");
            },
        }
    }

    // Model
    if let Some(ref model) = options.model {
        cmd.arg("--model").arg(model);
    }

    // Permission prompt tool
    if let Some(ref tool_name) = options.permission_prompt_tool_name {
        cmd.arg("--permission-prompt-tool").arg(tool_name);
    }

    // Max turns
    if let Some(max_turns) = options.max_turns {
        cmd.arg("--max-turns").arg(max_turns.to_string());
    }

    // Max thinking tokens (extended thinking budget)
    // Only pass if non-zero to match Python SDK behavior
    if options.max_thinking_tokens > 0 {
        cmd.arg("--max-thinking-tokens")
            .arg(options.max_thinking_tokens.to_string());
    }

    // Working directory
    if let Some(ref cwd) = options.cwd
        && launch_context.is_none()
    {
        cmd.current_dir(cwd);
    }

    // Add environment variables
    for (key, value) in &options.env {
        cmd.env(key, value);
    }

    // MCP servers - use --mcp-config with JSON format like Python SDK
    if !options.mcp_servers.is_empty() {
        match mcp_config_file {
            // Owner-only file written by the caller: the credentials of the
            // MCP servers never reach the command line.
            Some(path) => {
                cmd.arg("--mcp-config").arg(path);
            },
            None => {
                cmd.arg("--mcp-config").arg(mcp_config_json(options));
            },
        }
    }

    // Continue/resume
    if options.continue_conversation {
        cmd.arg("--continue");
    }
    if let Some(ref resume_id) = options.resume {
        cmd.arg("--resume").arg(resume_id);
    }

    // Settings value (merge sandbox into settings if provided)
    if let Some(settings_value) = settings_value_for(options) {
        cmd.arg("--settings").arg(settings_value);
    }

    // Additional directories
    for dir in &options.add_dirs {
        cmd.arg("--add-dir").arg(dir);
    }

    // Fork session if requested
    if options.fork_session {
        cmd.arg("--fork-session");
    }

    // ========== Phase 3 CLI args (Python SDK v0.1.12+ sync) ==========

    // Tools configuration (base set of tools)
    if let Some(ref tools) = options.tools {
        match tools {
            crate::types::ToolsConfig::List(list) => {
                if list.is_empty() {
                    cmd.arg("--tools").arg("");
                } else {
                    cmd.arg("--tools").arg(list.join(","));
                }
            },
            crate::types::ToolsConfig::Preset(_preset) => {
                // Preset object - 'claude_code' preset maps to 'default'
                cmd.arg("--tools").arg("default");
            },
        }
    }

    // SDK betas
    if !options.betas.is_empty() {
        let betas: Vec<String> = options.betas.iter().map(|b| b.to_string()).collect();
        cmd.arg("--betas").arg(betas.join(","));
    }

    // Max budget USD
    if let Some(budget) = options.max_budget_usd {
        cmd.arg("--max-budget-usd").arg(budget.to_string());
    }

    // Fallback model
    if let Some(ref fallback) = options.fallback_model {
        cmd.arg("--fallback-model").arg(fallback);
    }

    // File checkpointing
    if options.enable_file_checkpointing {
        cmd.env("CLAUDE_CODE_ENABLE_SDK_FILE_CHECKPOINTING", "true");
    }

    // Output format for structured outputs (json_schema only)
    if let Some(ref format) = options.output_format
        && format.get("type").and_then(|v| v.as_str()) == Some("json_schema")
        && let Some(schema) = format.get("schema")
        && let Ok(schema_json) = serde_json::to_string(schema)
    {
        cmd.arg("--json-schema").arg(schema_json);
    }

    // Plugin directories
    for plugin in &options.plugins {
        match plugin {
            crate::types::SdkPluginConfig::Local { path } => {
                cmd.arg("--plugin-dir").arg(path);
            },
        }
    }

    // Programmatic agents
    if let Some(ref agents) = options.agents
        && !agents.is_empty()
        && let Ok(json_str) = serde_json::to_string(agents)
    {
        cmd.arg("--agents").arg(json_str);
    }

    // Setting sources (comma-separated). Always pass a value for SDK parity with Python.
    let sources_value = options
        .setting_sources
        .as_ref()
        .map(|sources| {
            sources
                .iter()
                .map(|s| match s {
                    crate::types::SettingSource::User => "user",
                    crate::types::SettingSource::Project => "project",
                    crate::types::SettingSource::Local => "local",
                })
                .collect::<Vec<_>>()
                .join(",")
        })
        .unwrap_or_default();
    //
    // Print mode used to send no `--setting-sources` at all, which lets the CLI
    // load its default sources; forcing an empty value there would silently
    // switch every user/project setting off. It is sent in print mode only when
    // the caller chose sources.
    if matches!(mode, CommandMode::Stream) || options.setting_sources.is_some() {
        cmd.arg("--setting-sources").arg(sources_value);
    }

    // Extra arguments
    for (key, value) in &options.extra_args {
        let flag = if key.starts_with("--") || key.starts_with("-") {
            key.clone()
        } else {
            format!("--{key}")
        };
        cmd.arg(&flag);
        if let Some(val) = value {
            cmd.arg(val);
        }
    }

    // The prompt closes the line in print mode: `--print -- <prompt>`.
    if let CommandMode::Print { prompt } = mode {
        cmd.arg("--print").arg("--").arg(prompt);
    }

    cmd
}

/// Wrap a broadcast subscription in the stream the `Transport` trait hands out.
///
/// A subscriber that stops polling falls behind the channel's ring buffer; the
/// overwritten messages are gone, which the stream reports once as `Lagged`.
/// That is logged and skipped so the stream stays usable: ending it there would
/// turn a slow consumer into a lost session. The stream *does* end once every
/// sender is dropped, which is how a consumer learns the CLI is gone.
fn message_stream(
    rx: broadcast::Receiver<Message>,
) -> Pin<Box<dyn Stream<Item = Result<Message>> + Send + 'static>> {
    Box::pin(
        tokio_stream::wrappers::BroadcastStream::new(rx).filter_map(|result| async move {
            match result {
                Ok(msg) => Some(Ok(msg)),
                Err(tokio_stream::wrappers::errors::BroadcastStreamRecvError::Lagged(n)) => {
                    warn!("Receiver lagged by {} messages", n);
                    None
                },
            }
        }),
    )
}

/// Only the non-secret launch coordinates, captured once for both the version
/// preflight and the process. Do not retain or copy the rest of `options.env` here.
struct LocalCliContext {
    lookup: super::spawn::LaunchContext,
    cwd: PathBuf,
    explicit_path_env: bool,
}

impl LocalCliContext {
    fn for_health(context: &super::spawn::LaunchContext) -> Result<Self> {
        // An explicitly configured instance probe needs an explicit scope. Do
        // not adopt a later process cwd when the supplied context has none.
        let cwd = context.cwd().map(Path::to_path_buf).ok_or_else(|| {
            SdkError::ConfigError("Claude instance health_context requires an explicit cwd".into())
        })?;
        if !cwd.is_absolute() {
            return Err(SdkError::ConfigError(
                "health_context_cwd_not_absolute".into(),
            ));
        }
        if !cwd.is_dir() {
            return Err(SdkError::ConfigError(
                "health_context_cwd_not_directory".into(),
            ));
        }
        // This is a preflight check, not a TOCTOU guarantee: filesystem changes
        // after it remain possible. Do not canonicalize or adopt another cwd.
        Ok(Self {
            lookup: context.clone().with_cwd(&cwd),
            cwd,
            // Even a captured NO-PATH is explicit: never inherit a later host PATH.
            explicit_path_env: true,
        })
    }

    fn for_options(options: &ClaudeCodeOptions) -> Option<Self> {
        if options.remote.is_some() {
            return None;
        }
        let cwd = options.cwd.clone().unwrap_or_else(|| PathBuf::from("."));
        let cwd = std::path::absolute(&cwd).unwrap_or(cwd);
        Some(Self {
            lookup: super::spawn::LaunchContext::from_env(options.env.iter()).with_cwd(&cwd),
            cwd,
            explicit_path_env: options.env.keys().any(|name| {
                if cfg!(windows) {
                    name.eq_ignore_ascii_case("PATH")
                } else {
                    name == "PATH"
                }
            }),
        })
    }

    fn command(&self, cli_path: &Path, policy: &super::spawn::EnvPolicy) -> Command {
        let mut command = super::spawn::isolated_command_in(cli_path, policy, &self.lookup);
        // An explicit session PATH replaces the launcher's augmented allowlist PATH,
        // just as the real launch's options.env loop does. InheritAll also needs the
        // captured PATH installed: otherwise an env-based shim could use a later host PATH.
        if self.explicit_path_env || !policy.is_isolated() {
            match self.lookup.path() {
                Some(path) => {
                    command.env("PATH", path);
                },
                None => {
                    command.env_remove("PATH");
                },
            }
        }
        command.current_dir(&self.cwd);
        command
    }

    fn find_name(&self, name: &Path) -> Option<PathBuf> {
        // `which_in` only rebases the PROGRAM against cwd, not relative PATH
        // entries. Search absolute candidates in PATH order, retaining which's
        // executable/PATHEXT checks. Do not join the absolute directories back
        // into a PATH: a valid Unix cwd may itself contain the ':' separator.
        let path = self.lookup.path()?;
        for directory in std::env::split_paths(path) {
            let directory = if directory.is_absolute() {
                directory
            } else {
                self.cwd.join(directory)
            };
            let candidate = directory.join(name);
            if let Ok(found) = which::which_in(candidate, None::<&std::ffi::OsStr>, &self.cwd) {
                return Some(found);
            }
        }
        None
    }

    fn explicit_cli(&self, path: &Path) -> Result<PathBuf> {
        if path.is_absolute() {
            return Ok(path.to_owned());
        }
        if path.file_name() != Some(path.as_os_str()) {
            return Ok(std::path::absolute(self.cwd.join(path))?);
        }
        self.find_name(path).ok_or_else(|| {
            SdkError::ConfigError(format!(
                "Configured Claude CLI {:?} was not found on the launch PATH; refusing another CLI",
                path
            ))
        })
    }
}

/// Subprocess-based transport for Claude CLI
pub struct SubprocessTransport {
    /// Configuration options
    options: ClaudeCodeOptions,
    /// CLI binary path
    cli_path: PathBuf,
    /// Frozen local PATH/cwd; remote launches keep their existing remote semantics.
    launch_context: Option<LocalCliContext>,
    /// `with_cli_path` cannot return Result; refuse at connect before ANY preflight.
    cli_resolution_error: Option<String>,
    /// Child process
    child: Option<Child>,
    /// Sender for stdin
    stdin_tx: Option<mpsc::Sender<String>>,
    /// Long-lived handle on the message broadcast, used to hand out new
    /// subscriptions.
    ///
    /// This is deliberately a *receiver* and not the `Sender`. A broadcast
    /// channel only reports "closed" to its receivers once every sender is
    /// gone; keeping a `Sender` here would mean the channel could never close,
    /// and a consumer looping on `receive_messages()` would block for ever
    /// after the CLI died. The senders therefore live only inside the stdout
    /// and stderr reader tasks, which end when the child's pipes reach EOF.
    message_broadcast_rx: Option<broadcast::Receiver<Message>>,
    /// Cleared by the stdout reader when the CLI's stdout reaches EOF, i.e. when
    /// the child is gone. `is_connected()` consults it so a dead CLI is not
    /// reported as a live session for ever.
    stdout_alive: Option<Arc<AtomicBool>>,
    /// Receiver for control responses
    control_rx: Option<mpsc::Receiver<ControlResponse>>,
    /// Receiver for SDK control requests
    sdk_control_rx: Option<mpsc::Receiver<serde_json::Value>>,
    /// Transport state
    state: TransportState,
    /// Request counter for control requests
    request_counter: u64,
    /// Whether to close stdin after initial prompt
    #[allow(dead_code)]
    close_stdin_after_prompt: bool,
    /// Owner-only file holding the MCP configuration when
    /// `ClaudeCodeOptions::mcp_config_via_file` is set. Lives as long as the child;
    /// dropped (and deleted) on disconnect.
    mcp_config_file: Option<super::spawn::SecretFile>,
    /// Owner-only files holding the prompts (see [`prompt_files`]). Live as long as
    /// the child; dropped (and deleted) on disconnect.
    prompt_files: PromptFiles,
    /// What a remote launch needs to outlive the child (the pinned `known_hosts` file).
    remote_launch: Option<super::remote::RemoteLaunch>,
}

/// The Claude CLI to run for `options`, at the SOURCE of `cli_path` (HOST-TOOLCHAIN).
///
/// The historical constructors resolved a `cli_path: None` through `find_claude_cli`, which
/// searches the SERVER's `PATH` — so a `claude` the operator pointed at through the session
/// environment (`options.env["PATH"]`, the one the child carries) was ignored: the preflight
/// and the launch could disagree about the binary. This resolves against that environment
/// first, then falls back to nexus's own search (PATH, SDK cache, install locations), so a
/// downloaded CLI is still found. A configured local name has NO fallback: it is
/// frozen against the launch PATH/cwd before either preflight or open. Remote
/// commands are still interpreted only on the remote machine.
pub(crate) fn resolve_cli_path(options: &ClaudeCodeOptions) -> Result<PathBuf> {
    let context = LocalCliContext::for_options(options);
    resolve_cli_path_in(options, context.as_ref())
}

fn resolve_cli_path_in(
    options: &ClaudeCodeOptions,
    context: Option<&LocalCliContext>,
) -> Result<PathBuf> {
    if let Some(remote) = options.remote.as_ref() {
        // Nothing local to find: the program runs on the remote machine.
        return Ok(PathBuf::from(&remote.cli));
    }
    if let Some(ref explicit_path) = options.cli_path {
        debug!("Using explicit CLI path: {:?}", explicit_path);
        return context
            .expect("local options have a launch context")
            .explicit_cli(explicit_path);
    }
    // The operator's PATH — the one the child carries — before the machine's own.
    let context = context.expect("local options have a launch context");
    if context.lookup.path().is_some() {
        #[cfg(unix)]
        let names: &[&str] = &["claude", "claude-code"];
        #[cfg(windows)]
        let names: &[&str] = &[
            "claude",
            "claude.exe",
            "claude.cmd",
            "claude-code",
            "claude-code.exe",
        ];
        // A relative PATH entry is resolved against the LAUNCH cwd (the child runs there), not
        // the server's process cwd which `which_in` would otherwise use.
        for &name in names {
            if let Some(found) = context.find_name(Path::new(name)) {
                debug!(
                    "Found Claude CLI on the operator PATH at: {}",
                    found.display()
                );
                return Ok(found);
            }
        }
    }
    find_claude_cli()
}

impl SubprocessTransport {
    /// Create a new subprocess transport
    pub fn new(options: ClaudeCodeOptions) -> Result<Self> {
        let launch_context = LocalCliContext::for_options(&options);
        let cli_path = resolve_cli_path_in(&options, launch_context.as_ref())?;
        Ok(Self {
            options,
            cli_path,
            launch_context,
            cli_resolution_error: None,
            child: None,
            stdin_tx: None,
            message_broadcast_rx: None,
            stdout_alive: None,
            control_rx: None,
            sdk_control_rx: None,
            state: TransportState::Disconnected,
            request_counter: 0,
            close_stdin_after_prompt: false,
            mcp_config_file: None,
            remote_launch: None,
            prompt_files: PromptFiles::default(),
        })
    }

    /// Create a new subprocess transport with async initialization
    ///
    /// This version supports auto-downloading the CLI if `auto_download_cli` is enabled
    /// in the options and the CLI is not found.
    pub async fn new_async(options: ClaudeCodeOptions) -> Result<Self> {
        let launch_context = LocalCliContext::for_options(&options);
        let cli_path = match resolve_cli_path_in(&options, launch_context.as_ref()) {
            Ok(path) => path,
            Err(_) if options.auto_download_cli && options.cli_path.is_none() => {
                info!("Claude CLI not found, attempting automatic download...");
                crate::cli_download::download_cli(None, None).await?
            },
            Err(e) => return Err(e),
        };

        Ok(Self {
            options,
            cli_path,
            launch_context,
            cli_resolution_error: None,
            child: None,
            stdin_tx: None,
            message_broadcast_rx: None,
            stdout_alive: None,
            control_rx: None,
            sdk_control_rx: None,
            state: TransportState::Disconnected,
            request_counter: 0,
            close_stdin_after_prompt: false,
            mcp_config_file: None,
            remote_launch: None,
            prompt_files: PromptFiles::default(),
        })
    }

    /// The CLI path the constructor resolved (HOST-TOOLCHAIN). Test-only: lets a test drive
    /// the REAL constructor and observe which binary it chose, instead of reproducing the
    /// resolution with a helper.
    #[cfg(test)]
    pub(crate) fn cli_path_for_test(&self) -> &Path {
        &self.cli_path
    }

    /// Subscribe to messages without borrowing self (for lock-free consumption)
    pub fn subscribe_messages(
        &self,
    ) -> Option<Pin<Box<dyn Stream<Item = Result<Message>> + Send + 'static>>> {
        self.message_broadcast_rx
            .as_ref()
            .map(|rx| message_stream(rx.resubscribe()))
    }

    /// Receive SDK control requests
    #[allow(dead_code)]
    pub async fn receive_sdk_control_request(&mut self) -> Option<serde_json::Value> {
        if let Some(ref mut rx) = self.sdk_control_rx {
            rx.recv().await
        } else {
            None
        }
    }

    /// Take the SDK control receiver (can only be called once)
    pub fn take_sdk_control_receiver(&mut self) -> Option<mpsc::Receiver<serde_json::Value>> {
        self.sdk_control_rx.take()
    }

    /// Create with a specific CLI path. A missing configured local name is
    /// refused by `connect`, before probing or launching any other CLI.
    pub fn with_cli_path(mut options: ClaudeCodeOptions, cli_path: impl Into<PathBuf>) -> Self {
        let requested = cli_path.into();
        let launch_context = LocalCliContext::for_options(&options);
        let (cli_path, cli_resolution_error) = match launch_context.as_ref() {
            Some(context) => {
                options.cli_path = Some(requested.clone());
                match context.explicit_cli(&requested) {
                    Ok(path) => (path, None),
                    Err(SdkError::ConfigError(message)) => (requested, Some(message)),
                    Err(error) => (requested, Some(error.to_string())),
                }
            },
            None => (requested, None), // remote: preserve the caller's remote command verbatim
        };
        Self {
            options,
            cli_path,
            launch_context,
            cli_resolution_error,
            child: None,
            stdin_tx: None,
            message_broadcast_rx: None,
            stdout_alive: None,
            control_rx: None,
            sdk_control_rx: None,
            state: TransportState::Disconnected,
            request_counter: 0,
            close_stdin_after_prompt: false,
            mcp_config_file: None,
            remote_launch: None,
            prompt_files: PromptFiles::default(),
        }
    }

    /// Set whether to close stdin after sending the initial prompt
    #[allow(dead_code)]
    pub fn set_close_stdin_after_prompt(&mut self, close: bool) {
        self.close_stdin_after_prompt = close;
    }

    /// Create transport for simple print mode (one-shot query)
    ///
    /// `options.cli_path` is honoured exactly as [`SubprocessTransport::new`]
    /// honours it; it used to call [`find_claude_cli`] unconditionally, so an
    /// explicit path (a test double, a non-standard install) was silently
    /// ignored and the call failed on a host with no CLI in the usual places.
    ///
    /// `_prompt` is accepted and dropped: print mode still writes the prompt
    /// through `send_message` like every other mode.
    #[allow(dead_code)]
    pub fn for_print_mode(options: ClaudeCodeOptions, _prompt: String) -> Result<Self> {
        let launch_context = LocalCliContext::for_options(&options);
        let cli_path = resolve_cli_path_in(&options, launch_context.as_ref())?;
        Ok(Self {
            options,
            cli_path,
            launch_context,
            cli_resolution_error: None,
            child: None,
            stdin_tx: None,
            message_broadcast_rx: None,
            stdout_alive: None,
            control_rx: None,
            sdk_control_rx: None,
            state: TransportState::Disconnected,
            request_counter: 0,
            close_stdin_after_prompt: true,
            mcp_config_file: None,
            remote_launch: None,
            prompt_files: PromptFiles::default(),
        })
    }

    /// Build the command with all necessary arguments
    fn build_command(&self) -> Command {
        let mut cmd = build_cli_command_in(
            &self.cli_path,
            &self.options,
            CommandMode::Stream,
            self.mcp_config_file.as_ref().map(|f| f.path()),
            &self.prompt_files,
            self.remote_launch.as_ref(),
            self.launch_context.as_ref(),
        );

        // Set up process pipes
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        // Create a new process group so we can kill the entire tree
        // (CLI + its child processes like bash, find, sleep, etc.)
        // Using setpgid(0, 0) makes the child the leader of a new group.
        //
        // The return value is NOT ignored: `disconnect` and `Drop` both signal
        // `-pid` assuming that group exists. If it could not be created, `-pid`
        // would address the group the SDK itself runs in — the orchestrator's
        // own process tree — so refuse the launch instead of risking that.
        #[cfg(unix)]
        // SAFETY: setpgid and Error::last_os_error are async-signal-safe
        // (POSIX.1-2017); no allocation happens between fork and exec.
        unsafe {
            cmd.pre_exec(|| match libc::setpgid(0, 0) {
                0 => Ok(()),
                _ => Err(std::io::Error::last_os_error()),
            });
        }

        // Set environment variables to indicate SDK usage and version
        cmd.env("CLAUDE_CODE_ENTRYPOINT", "sdk-rust");
        cmd.env("CLAUDE_AGENT_SDK_VERSION", env!("CARGO_PKG_VERSION"));

        // Debug log the command being executed. Through the same redaction as
        // the spawn log: printing `get_args()` raw put the whole `--mcp-config`
        // JSON — every MCP server's `env`, i.e. the database password and the
        // session token — into the log as soon as debug logging was on.
        debug!(
            "Executing Claude CLI command: {}",
            describe_command_redacted(cmd.as_std())
        );

        cmd
    }

    /// Check CLI version and warn if below minimum required version
    async fn check_cli_version(&self) -> Result<()> {
        if self.options.remote.is_some() {
            // `--version` would run the local binary; the remote version is the
            // provider's preflight to ask, over the same pinned channel.
            return Ok(());
        }
        let context = self.launch_context.as_ref().expect("local launch context");
        if let Some(semver) =
            read_cli_version(context.command(&self.cli_path, &self.options.env_policy)).await
        {
            let min_version = SemVer::new(MIN_CLI_VERSION.0, MIN_CLI_VERSION.1, MIN_CLI_VERSION.2);

            if semver < min_version {
                warn!(
                    "⚠️  Claude CLI version {} is below the recommended version {}.{}.{}",
                    semver, MIN_CLI_VERSION.0, MIN_CLI_VERSION.1, MIN_CLI_VERSION.2
                );
                warn!(
                    "   Recent models are gated on CLI version: requests may fail with \
                     HTTP 400 \"does not support this model\", including during \
                     automatic compaction. Upgrade with `claude update` (native install) \
                     or `npm install -g @anthropic-ai/claude-code@latest`."
                );
            } else {
                info!("Claude CLI version: {}", semver);
            }
        } else {
            debug!("Could not determine CLI version for {:?}", self.cli_path);
        }

        Ok(())
    }

    /// Spawn the process and set up communication channels
    async fn spawn_process(&mut self) -> Result<()> {
        self.state = TransportState::Connecting;

        // Remote first: it refuses an MCP configuration before any secret file is written.
        self.remote_launch = remote_launch(&self.options)?;
        self.mcp_config_file = mcp_secret_file(&self.options)?;
        self.prompt_files = prompt_files(&self.options)?;

        let mut cmd = self.build_command();
        // Never `{:?}` the Command itself: its Debug prints every env value and
        // the full --mcp-config JSON, which carries the MCP server's credentials.
        // Logged that way on every spawn, the orchestrator's (world-readable) log
        // held database passwords and session tokens in clear.
        info!(
            "Starting Claude CLI with command: {}",
            describe_command_redacted(cmd.as_std())
        );

        if let Some(user) = self.options.user.as_deref() {
            apply_process_user(&mut cmd, user)?;
        }

        let mut child = cmd.spawn().map_err(|e| {
            error!("Failed to spawn Claude CLI: {}", e);
            SdkError::ProcessError(e)
        })?;

        // Get stdio handles
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| SdkError::ConnectionError("Failed to get stdin".into()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| SdkError::ConnectionError("Failed to get stdout".into()))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| SdkError::ConnectionError("Failed to get stderr".into()))?;

        // Determine buffer size from options or use default
        let buffer_size = self
            .options
            .cli_channel_buffer_size
            .unwrap_or(CHANNEL_BUFFER_SIZE);

        // Create channels
        let (stdin_tx, mut stdin_rx) = mpsc::channel::<String>(buffer_size);
        // Use broadcast channel for messages to support multiple receivers.
        // Only the two reader tasks below hold a `Sender`: when the child's
        // pipes reach EOF they end, both senders drop, and every subscriber's
        // stream *ends* instead of waiting for a message that cannot come.
        let (message_broadcast_tx, message_broadcast_rx) =
            broadcast::channel::<Message>(buffer_size);
        let (control_tx, control_rx) = mpsc::channel::<ControlResponse>(buffer_size);
        // Flipped by the stdout reader when stdout reaches EOF, so
        // `is_connected()` can stop claiming a session the CLI has left.
        let stdout_alive = Arc::new(AtomicBool::new(true));

        // Spawn stdin handler
        tokio::spawn(async move {
            let mut stdin = stdin;
            debug!("Stdin handler started");
            while let Some(line) = stdin_rx.recv().await {
                debug!("Received line from channel: {}", line);
                if let Err(e) = stdin.write_all(line.as_bytes()).await {
                    error!("Failed to write to stdin: {}", e);
                    break;
                }
                if let Err(e) = stdin.write_all(b"\n").await {
                    error!("Failed to write newline: {}", e);
                    break;
                }
                if let Err(e) = stdin.flush().await {
                    error!("Failed to flush stdin: {}", e);
                    break;
                }
                debug!("Successfully sent to Claude process: {}", line);
            }
            debug!("Stdin handler ended");
        });

        // Create channel for SDK control requests
        let (sdk_control_tx, sdk_control_rx) = mpsc::channel::<serde_json::Value>(buffer_size);

        // Spawn stdout handler
        let message_broadcast_tx_clone = message_broadcast_tx.clone();
        let control_tx_clone = control_tx.clone();
        let sdk_control_tx_clone = sdk_control_tx.clone();
        let stdout_alive_flag = Arc::clone(&stdout_alive);
        tokio::spawn(async move {
            debug!("Stdout handler started");
            let reader = BufReader::new(stdout);
            let mut lines = reader.lines();

            while let Ok(Some(line)) = lines.next_line().await {
                if line.trim().is_empty() {
                    continue;
                }

                debug!("Claude output: {}", line);

                // Try to parse as JSON
                match serde_json::from_str::<serde_json::Value>(&line) {
                    Ok(json) => {
                        // Check message type
                        if let Some(msg_type) = json.get("type").and_then(|v| v.as_str()) {
                            // Handle control responses - these are responses to OUR control requests
                            if msg_type == "control_response" {
                                debug!("Received control response: {:?}", json);

                                // Send to sdk_control channel for control protocol mode
                                let _ = sdk_control_tx_clone.send(json.clone()).await;

                                // Also parse and send to legacy control_tx for non-control-protocol mode
                                // (needed for interrupt functionality when query_handler is None)
                                // CLI returns: {"type":"control_response","response":{"subtype":"success","request_id":"..."}}
                                // or: {"type":"control_response","response":{"subtype":"error","request_id":"...","error":"..."}}
                                if let Some(response_obj) = json.get("response")
                                    && let Some(request_id) = response_obj
                                        .get("request_id")
                                        .or_else(|| response_obj.get("requestId"))
                                        .and_then(|v| v.as_str())
                                {
                                    // Determine success from subtype
                                    let subtype =
                                        response_obj.get("subtype").and_then(|v| v.as_str());
                                    let success = subtype == Some("success");

                                    let control_resp = ControlResponse::InterruptAck {
                                        request_id: request_id.to_string(),
                                        success,
                                    };
                                    let _ = control_tx_clone.send(control_resp).await;
                                }
                                continue;
                            }

                            // Handle control requests FROM CLI (standard format)
                            if msg_type == "control_request" {
                                debug!("Received control request from CLI: {:?}", json);
                                // Send the FULL message including requestId and request
                                let _ = sdk_control_tx_clone.send(json.clone()).await;
                                continue;
                            }

                            // Handle control messages (new format)
                            if msg_type == "control"
                                && let Some(control) = json.get("control")
                            {
                                debug!("Received control message: {:?}", control);
                                let _ = sdk_control_tx_clone.send(control.clone()).await;
                                continue;
                            }

                            // Handle SDK control requests FROM CLI (legacy format)
                            if msg_type == "sdk_control_request" {
                                // Send the FULL message including requestId
                                debug!("Received SDK control request (legacy): {:?}", json);
                                let _ = sdk_control_tx_clone.send(json.clone()).await;
                                continue;
                            }

                            // Check for system messages with SDK control subtypes
                            if msg_type == "system"
                                && let Some(subtype) = json.get("subtype").and_then(|v| v.as_str())
                                && subtype.starts_with("sdk_control:")
                            {
                                // This is an SDK control message
                                debug!("Received SDK control message: {}", subtype);
                                let _ = sdk_control_tx_clone.send(json.clone()).await;
                                // Still parse as regular message for now
                            }
                        }

                        // Try to parse as a regular message
                        match crate::message_parser::parse_message(json) {
                            Ok(Some(message)) => {
                                // Use broadcast send which doesn't fail if no receivers
                                let _ = message_broadcast_tx_clone.send(message);
                            },
                            Ok(None) => {
                                // Ignore non-message JSON
                            },
                            Err(e) => {
                                warn!("Failed to parse message: {}", e);
                            },
                        }
                    },
                    Err(e) => {
                        warn!("Failed to parse JSON: {} - Line: {}", e, line);
                    },
                }
            }
            // stdout is at EOF: the CLI will never speak again. Say so, then let
            // `message_broadcast_tx_clone` drop — that is what ends every
            // subscriber's stream.
            stdout_alive_flag.store(false, Ordering::SeqCst);
            info!("Stdout reader ended");
        });

        // Spawn stderr handler - capture error messages for better diagnostics
        let message_broadcast_tx_for_error = message_broadcast_tx.clone();
        let debug_stderr = self.options.debug_stderr.clone();
        let stderr_callback = self.options.stderr_callback.clone();
        tokio::spawn(async move {
            let reader = BufReader::new(stderr);
            let mut lines = reader.lines();
            let mut error_buffer = Vec::new();

            while let Ok(Some(line)) = lines.next_line().await {
                if !line.trim().is_empty() {
                    // If debug_stderr is set, write to it
                    if let Some(ref debug_output) = debug_stderr {
                        let mut output = debug_output.lock().await;
                        let _ = writeln!(output, "{line}");
                        let _ = output.flush();
                    }

                    if let Some(ref callback) = stderr_callback {
                        callback.as_ref()(line.as_str());
                    }

                    // Filter out non-actionable noise: hook callback errors and
                    // AbortError from minified CLI JS.  These are expected during
                    // session interrupts (the CLI aborts in-flight hooks) and would
                    // otherwise spam ERROR logs + pollute the error_buffer which
                    // triggers a System::error broadcast to consumers.
                    if line.contains("Error in hook callback")
                        || (line.contains("AbortError") && line.len() < 200)
                        || line.starts_with("      at ")
                    {
                        debug!("Claude CLI stderr (filtered — hook abort noise): {}", line);
                        continue;
                    }

                    // Skip minified JS source lines (long lines from bundled CLI code
                    // that leak into stderr during hook crashes).  These carry zero
                    // diagnostic value and can be thousands of characters long.
                    if line.len() > 500
                        && (line.contains("Symbol.for(\"react.memo_cache_sentinel\")")
                            || line.contains("/$bunfs/root/src/entrypoints/cli.js"))
                    {
                        debug!(
                            "Claude CLI stderr (filtered — minified JS, {} bytes)",
                            line.len()
                        );
                        continue;
                    }

                    error!("Claude CLI stderr: {}", line);
                    error_buffer.push(line.clone());

                    // Check for common error patterns
                    if line.contains("command not found") || line.contains("No such file") {
                        error!("Claude CLI binary not found or not executable");
                    } else if line.contains("ENOENT") || line.contains("spawn") {
                        error!("Failed to spawn Claude CLI process - binary may not be installed");
                    } else if line.contains("authentication")
                        || line.contains("API key")
                        || line.contains("Unauthorized")
                    {
                        error!(
                            "Claude CLI authentication error - please run 'claude-code api login'"
                        );
                    } else if line.contains("model")
                        && (line.contains("not available") || line.contains("not found"))
                    {
                        error!("Model not available for your account: {}", line);
                    } else if line.contains("Error:") || line.contains("error:") {
                        error!("Claude CLI error detected: {}", line);
                    }
                }
            }

            // If we collected any actionable errors (after filtering), log and broadcast them.
            if !error_buffer.is_empty() {
                let error_msg = error_buffer.join("\n");
                error!("Claude CLI stderr output collected:\n{}", error_msg);

                // Try to send an error message through the broadcast channel
                let _ = message_broadcast_tx_for_error.send(Message::System {
                    subtype: "error".to_string(),
                    data: serde_json::json!({
                        "source": "stderr",
                        "error": "Claude CLI error output",
                        "details": error_msg
                    }),
                });
            }
        });

        // Both reader tasks now own a `Sender` clone; this one must go, or the
        // channel could never close and `receive_messages()` would never end.
        drop(message_broadcast_tx);

        // Store handles
        self.child = Some(child);
        self.stdin_tx = Some(stdin_tx);
        self.message_broadcast_rx = Some(message_broadcast_rx);
        self.stdout_alive = Some(stdout_alive);
        self.control_rx = Some(control_rx);
        self.sdk_control_rx = Some(sdk_control_rx);
        self.state = TransportState::Connected;

        Ok(())
    }
}

#[async_trait]
impl Transport for SubprocessTransport {
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }

    async fn connect(&mut self) -> Result<()> {
        if self.state == TransportState::Connected {
            return Ok(());
        }
        if let Some(error) = &self.cli_resolution_error {
            return Err(SdkError::ConfigError(error.clone()));
        }

        // Check CLI version before connecting
        if let Err(e) = self.check_cli_version().await {
            warn!("CLI version check failed: {}", e);
        }

        self.spawn_process().await?;
        info!("Connected to Claude CLI");
        Ok(())
    }

    async fn send_message(&mut self, message: InputMessage) -> Result<()> {
        if self.state != TransportState::Connected {
            return Err(SdkError::InvalidState {
                message: "Not connected".into(),
            });
        }

        let json = serde_json::to_string(&message)?;
        debug!("Serialized message: {}", json);

        if let Some(ref tx) = self.stdin_tx {
            debug!("Sending message to stdin channel");
            tx.send(json).await?;
            debug!("Message sent to channel");
            Ok(())
        } else {
            Err(SdkError::InvalidState {
                message: INPUT_CLOSED.into(),
            })
        }
    }

    fn receive_messages(
        &mut self,
    ) -> Pin<Box<dyn Stream<Item = Result<Message>> + Send + 'static>> {
        if let Some(ref rx) = self.message_broadcast_rx {
            message_stream(rx.resubscribe())
        } else {
            // Not connected: nothing will ever be broadcast, so hand back a
            // stream that is already finished rather than one that hangs.
            Box::pin(futures::stream::empty())
        }
    }

    fn subscribe_messages(
        &self,
    ) -> Option<Pin<Box<dyn Stream<Item = Result<Message>> + Send + 'static>>> {
        // Delegate to the inherent method on SubprocessTransport, which
        // returns a `'static` stream subscribed to the long-lived broadcast.
        // Fully-qualified path needed to disambiguate from the trait method.
        SubprocessTransport::subscribe_messages(self)
    }

    async fn send_control_request(&mut self, request: ControlRequest) -> Result<()> {
        if self.state != TransportState::Connected {
            return Err(SdkError::InvalidState {
                message: "Not connected".into(),
            });
        }

        self.request_counter += 1;
        let control_msg = match request {
            ControlRequest::Interrupt { request_id } => {
                // The shape the CLI reads: `request_id` top-level, the discriminator as
                // `subtype` (a `type` inside `request` is ignored, the turn runs on).
                serde_json::json!({
                    "type": "control_request",
                    "request_id": request_id,
                    "request": {
                        "subtype": "interrupt"
                    }
                })
            },
        };

        let json = serde_json::to_string(&control_msg)?;

        if let Some(ref tx) = self.stdin_tx {
            tx.send(json).await?;
            Ok(())
        } else {
            Err(SdkError::InvalidState {
                message: INPUT_CLOSED.into(),
            })
        }
    }

    async fn receive_control_response(&mut self) -> Result<Option<ControlResponse>> {
        if let Some(ref mut rx) = self.control_rx {
            Ok(rx.recv().await)
        } else {
            Ok(None)
        }
    }

    async fn send_sdk_control_request(&mut self, request: serde_json::Value) -> Result<()> {
        // Gated on the same state as `send_message`: without this check, calling
        // it before `connect` reported the internal "stdin channel" problem
        // instead of plainly refusing a transport that is not connected.
        if self.state != TransportState::Connected {
            return Err(SdkError::InvalidState {
                message: "Not connected".into(),
            });
        }

        // The request is already properly formatted as {"type": "control_request", ...}
        // Just send it directly without wrapping
        let json = serde_json::to_string(&request)?;

        if let Some(ref tx) = self.stdin_tx {
            tx.send(json).await?;
            Ok(())
        } else {
            Err(SdkError::InvalidState {
                message: INPUT_CLOSED.into(),
            })
        }
    }

    async fn send_sdk_control_response(&mut self, response: serde_json::Value) -> Result<()> {
        // Same state guard as `send_sdk_control_request`.
        if self.state != TransportState::Connected {
            return Err(SdkError::InvalidState {
                message: "Not connected".into(),
            });
        }

        // Wrap the response in control_response format expected by CLI
        // The response should have: {"type": "control_response", "response": {...}}
        let control_response = serde_json::json!({
            "type": "control_response",
            "response": response
        });

        let json = serde_json::to_string(&control_response)?;

        if let Some(ref tx) = self.stdin_tx {
            tx.send(json).await?;
            Ok(())
        } else {
            Err(SdkError::InvalidState {
                message: INPUT_CLOSED.into(),
            })
        }
    }

    fn child_pid(&self) -> Option<u32> {
        self.child.as_ref().and_then(|c| c.id())
    }

    fn exit_code(&mut self) -> Option<i32> {
        let status = self.child.as_mut()?.try_wait().ok()??;
        Some(exit_code_of(status))
    }

    /// Whether this transport still has a live CLI behind it.
    ///
    /// Not just the declared state: `connect()` only verifies that `spawn()`
    /// worked, so a CLI that dies immediately (a bad `--settings`, a missing
    /// entitlement, an outright crash) used to leave the transport reporting
    /// `true` for ever, with an empty message stream. The stdout reader clears
    /// `stdout_alive` on EOF, which is this answer's second half — and what
    /// stops `ConnectionPool` from handing a dead child to the next caller.
    fn is_connected(&self) -> bool {
        self.state == TransportState::Connected
            && self
                .stdout_alive
                .as_ref()
                .is_none_or(|alive| alive.load(Ordering::SeqCst))
    }

    async fn disconnect(&mut self) -> Result<()> {
        if self.state != TransportState::Connected {
            return Ok(());
        }

        self.state = TransportState::Disconnecting;

        // The CLI read its MCP configuration at start-up: delete the secret file now
        // rather than at the end of the shutdown escalation below.
        self.mcp_config_file.take();
        // Same for the prompt files: the text was read when the CLI started.
        self.prompt_files = PromptFiles::default();

        // Close stdin channel — signals EOF to the CLI process
        self.stdin_tx.take();

        // Graceful shutdown escalation: SIGINT → SIGTERM → SIGKILL
        // Mirrors the pattern used by Claude Code for MCP servers.
        // Total max wait: 200ms + 500ms = 700ms before SIGKILL.
        //
        // Signals are sent to the PROCESS GROUP (negative PID) so that
        // child processes (bash, find, sleep, etc.) are also terminated.
        if let Some(ref mut child) = self.child {
            #[cfg(unix)]
            if let Some(pid) = child.id() {
                let pgid = -(pid as i32);

                // Stage 1: SIGINT — give the CLI a chance to handle Ctrl-C gracefully
                unsafe {
                    libc::kill(pgid, libc::SIGINT);
                }
                debug!(
                    "Sent SIGINT to CLI process group (pid={}, pgid={})",
                    pid, pgid
                );

                // Wait 200ms for graceful shutdown
                match tokio::time::timeout(std::time::Duration::from_millis(200), child.wait())
                    .await
                {
                    Ok(Ok(status)) => {
                        info!(
                            "CLI process terminated gracefully via SIGINT (pid={}, status={})",
                            pid, status
                        );
                        self.child.take();
                        self.state = TransportState::Disconnected;
                        return Ok(());
                    },
                    Ok(Err(e)) => {
                        warn!("Error waiting for CLI process after SIGINT: {}", e);
                        // Fall through to SIGTERM
                    },
                    Err(_) => {
                        debug!(
                            "CLI process did not exit within 200ms after SIGINT, escalating to SIGTERM"
                        );
                        // Fall through to SIGTERM
                    },
                }

                // Stage 2: SIGTERM — stronger signal, still allows cleanup
                unsafe {
                    libc::kill(pgid, libc::SIGTERM);
                }
                debug!(
                    "Sent SIGTERM to CLI process group (pid={}, pgid={})",
                    pid, pgid
                );

                match tokio::time::timeout(std::time::Duration::from_millis(500), child.wait())
                    .await
                {
                    Ok(Ok(status)) => {
                        info!(
                            "CLI process terminated via SIGTERM (pid={}, status={})",
                            pid, status
                        );
                        self.child.take();
                        self.state = TransportState::Disconnected;
                        return Ok(());
                    },
                    Ok(Err(e)) => {
                        warn!("Error waiting for CLI process after SIGTERM: {}", e);
                        // Fall through to SIGKILL
                    },
                    Err(_) => {
                        warn!(
                            "CLI process did not exit within 500ms after SIGTERM, escalating to SIGKILL (pid={})",
                            pid
                        );
                        // Fall through to SIGKILL
                    },
                }
            }

            // Stage 3: SIGKILL — last resort
            if let Some(mut child) = self.child.take() {
                #[cfg(unix)]
                if let Some(pid) = child.id() {
                    let pgid = -(pid as i32);
                    warn!(
                        "Sending SIGKILL to CLI process group (pid={}, pgid={})",
                        pid, pgid
                    );
                    unsafe {
                        libc::kill(pgid, libc::SIGKILL);
                    }
                }
                // Fallback / non-unix: kill the child directly
                match child.kill().await {
                    Ok(()) => info!("CLI process terminated via SIGKILL"),
                    Err(e) => warn!("Failed to kill CLI process: {}", e),
                }
            }
        }

        self.state = TransportState::Disconnected;
        Ok(())
    }

    fn take_sdk_control_receiver(
        &mut self,
    ) -> Option<tokio::sync::mpsc::Receiver<serde_json::Value>> {
        self.sdk_control_rx.take()
    }

    fn clone_stdin_sender(&self) -> Option<tokio::sync::mpsc::Sender<String>> {
        self.stdin_tx.clone()
    }

    /// Signal end of input by closing the child's stdin.
    ///
    /// The session stays readable: the CLI goes on printing until it exits, and
    /// `receive_messages` keeps delivering. Known limitation: the state stays
    /// `Connected`, so `is_connected()` still reports a two-way session.
    /// Expressing "open for reading, closed for writing" needs a
    /// `TransportState` variant; until then, every write path refuses with
    /// the internal `INPUT_CLOSED` message, which at least names the cause.
    async fn end_input(&mut self) -> Result<()> {
        // Close stdin channel to signal end of input
        self.stdin_tx.take();
        Ok(())
    }
}

impl Drop for SubprocessTransport {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            // Kill the entire process group to avoid orphan child processes
            #[cfg(unix)]
            if let Some(pid) = child.id() {
                unsafe {
                    libc::kill(-(pid as i32), libc::SIGKILL);
                }
            }
            // Fallback: kill the child directly
            let _ = child.start_kill();
        }
    }
}

/// An `ExitStatus` as one number: the code, or 128 + N for a process killed by
/// signal N (Unix; the shell's convention).
pub(crate) fn exit_code_of(status: std::process::ExitStatus) -> i32 {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            return 128 + signal;
        }
    }
    status.code().unwrap_or(-1)
}

/// Find the Claude CLI binary
///
/// Search order:
/// 1. System PATH (`claude`, `claude-code`)
/// 2. SDK cache directory (auto-downloaded CLI)
/// 3. Common installation locations
pub fn find_claude_cli() -> Result<PathBuf> {
    // First check if it's in PATH - try both 'claude' and 'claude-code'
    #[cfg(unix)]
    let cmd_names: &[&str] = &["claude", "claude-code"];
    #[cfg(windows)]
    let cmd_names: &[&str] = &["claude", "claude.exe", "claude-code", "claude-code.exe"];

    for cmd_name in cmd_names {
        if let Ok(path) = which::which(cmd_name) {
            debug!("Found Claude CLI in PATH at: {}", path.display());
            return Ok(path);
        }
    }

    // Check SDK cache directory (for auto-downloaded CLI)
    if let Some(cached_path) = crate::cli_download::get_cached_cli_path()
        && cached_path.exists()
        && cached_path.is_file()
    {
        debug!("Found cached Claude CLI at: {}", cached_path.display());
        return Ok(cached_path);
    }

    // Check common installation locations
    let home = dirs::home_dir().ok_or_else(|| SdkError::CliNotFound {
        searched_paths: "Unable to determine home directory".into(),
    })?;

    #[cfg(unix)]
    let locations = vec![
        // npm global installations
        home.join(".npm-global/bin/claude"),
        home.join(".npm-global/bin/claude-code"),
        PathBuf::from("/usr/local/bin/claude"),
        PathBuf::from("/usr/local/bin/claude-code"),
        // Local installations
        home.join(".local/bin/claude"),
        home.join(".local/bin/claude-code"),
        home.join("node_modules/.bin/claude"),
        home.join("node_modules/.bin/claude-code"),
        // Yarn installations
        home.join(".yarn/bin/claude"),
        home.join(".yarn/bin/claude-code"),
        // macOS specific npm location
        PathBuf::from("/opt/homebrew/bin/claude"),
        PathBuf::from("/opt/homebrew/bin/claude-code"),
        // Claude local directory
        home.join(".claude/local/claude"),
    ];

    #[cfg(windows)]
    let locations = {
        let mut locs = vec![
            // npm global (via %APPDATA%\npm\)
            home.join("AppData")
                .join("Roaming")
                .join("npm")
                .join("claude.cmd"),
            home.join("AppData")
                .join("Roaming")
                .join("npm")
                .join("claude"),
            // Anthropic official installer
            home.join("AppData")
                .join("Local")
                .join("Programs")
                .join("claude")
                .join("claude.exe"),
            // User-local compat
            home.join(".local").join("bin").join("claude.exe"),
            home.join(".local").join("bin").join("claude"),
            // Yarn
            home.join(".yarn").join("bin").join("claude.cmd"),
            // Claude local directory
            home.join(".claude").join("local").join("claude.exe"),
        ];
        // Also add via dirs:: for robustness (in case AppData is relocated)
        if let Some(config_dir) = dirs::config_dir() {
            locs.push(config_dir.join("npm").join("claude.cmd"));
        }
        if let Some(local_dir) = dirs::data_local_dir() {
            locs.push(local_dir.join("Programs").join("claude").join("claude.exe"));
        }
        locs
    };

    let mut searched = Vec::new();
    for path in &locations {
        searched.push(path.display().to_string());
        if path.exists() && path.is_file() {
            debug!("Found Claude CLI at: {}", path.display());
            return Ok(path.clone());
        }
    }

    // Log detailed error information
    warn!("Claude CLI not found in any standard location");
    warn!("Searched paths: {:?}", searched);

    // Check if Node.js is installed
    if which::which("node").is_err() && which::which("npm").is_err() {
        error!("Node.js/npm not found - Claude CLI requires Node.js");
        return Err(SdkError::CliNotFound {
            searched_paths: format!(
                "Node.js is not installed. Install from https://nodejs.org/\n\n\
                Alternatively, enable auto_download_cli to automatically download the CLI:\n\
                ```rust\n\
                let options = ClaudeCodeOptions::builder()\n\
                    .auto_download_cli(true)\n\
                    .build();\n\
                ```\n\n\
                Searched in:\n{}",
                searched.join("\n")
            ),
        });
    }

    Err(SdkError::CliNotFound {
        searched_paths: format!(
            "Claude CLI not found.\n\n\
            Option 1 - Auto-download (recommended):\n\
            ```rust\n\
            let options = ClaudeCodeOptions::builder()\n\
                .auto_download_cli(true)\n\
                .build();\n\
            ```\n\n\
            Option 2 - Manual installation:\n\
            npm install -g @anthropic-ai/claude-code\n\n\
            Searched in:\n{}",
            searched.join("\n")
        ),
    })
}

/// Arguments whose VALUE (the next argument) must never reach a log.
///
/// `--mcp-config` is a JSON document holding each MCP server's `env` and
/// headers — in practice the orchestrator's database password, search key and
/// session token.
/// Flags whose following argument carries a secret and must never be logged.
/// Exported so the gateway crate redacts the same set, instead of keeping its
/// own list that would drift.
pub const SECRET_BEARING_ARGS: [&str; 1] = ["--mcp-config"];

/// A loggable description of the command about to be spawned.
///
/// Keeps what a person debugging a launch needs — the program, the working
/// directory, every argument, and the NAMES of the environment variables set —
/// and replaces what can hold credentials: the value after a secret-bearing
/// argument, and every environment value.
pub fn describe_command_redacted(cmd: &std::process::Command) -> String {
    let mut args: Vec<String> = Vec::new();
    let mut redact_next = false;
    for arg in cmd.get_args() {
        let arg = arg.to_string_lossy();
        if redact_next {
            args.push(format!("<redacted {} bytes>", arg.len()));
            redact_next = false;
            continue;
        }
        redact_next = SECRET_BEARING_ARGS.contains(&arg.as_ref());
        args.push(arg.into_owned());
    }

    let mut env_keys: Vec<String> = cmd
        .get_envs()
        .map(|(k, _)| k.to_string_lossy().into_owned())
        .collect();
    env_keys.sort();

    format!(
        "program={} cwd={} args={:?} env_keys={:?}",
        cmd.get_program().to_string_lossy(),
        cmd.get_current_dir()
            .map(|d| d.display().to_string())
            .unwrap_or_else(|| "<inherited>".to_string()),
        args,
        env_keys,
    )
}

pub(crate) fn apply_process_user(cmd: &mut Command, user: &str) -> Result<()> {
    let user = user.trim();
    if user.is_empty() {
        return Err(SdkError::ConfigError(
            "options.user must be a non-empty username or uid".into(),
        ));
    }

    apply_process_user_inner(cmd, user)
}

#[cfg(unix)]
fn apply_process_user_inner(cmd: &mut Command, user: &str) -> Result<()> {
    use std::ffi::CString;
    use std::mem::MaybeUninit;
    use std::os::unix::process::CommandExt;
    use std::ptr;

    fn passwd_buf_len() -> usize {
        let buf_len = unsafe { libc::sysconf(libc::_SC_GETPW_R_SIZE_MAX) };
        if buf_len <= 0 {
            16 * 1024
        } else {
            buf_len as usize
        }
    }

    fn lookup_by_name(name: &str) -> Result<(u32, u32)> {
        let name = CString::new(name)
            .map_err(|_| SdkError::ConfigError("options.user must not contain NUL bytes".into()))?;

        let mut pwd = MaybeUninit::<libc::passwd>::zeroed();
        let mut result: *mut libc::passwd = ptr::null_mut();
        let mut buf = vec![0u8; passwd_buf_len()];

        let rc = unsafe {
            libc::getpwnam_r(
                name.as_ptr(),
                pwd.as_mut_ptr(),
                buf.as_mut_ptr() as *mut libc::c_char,
                buf.len(),
                &mut result,
            )
        };
        if rc != 0 {
            return Err(SdkError::ConfigError(format!(
                "Failed to resolve options.user={}: getpwnam_r returned {}",
                name.to_string_lossy(),
                rc
            )));
        }
        if result.is_null() {
            return Err(SdkError::ConfigError(format!(
                "User not found: {}",
                name.to_string_lossy()
            )));
        }

        let pwd = unsafe { pwd.assume_init() };
        #[allow(clippy::unnecessary_cast)]
        Ok((pwd.pw_uid as u32, pwd.pw_gid as u32))
    }

    fn lookup_by_uid(uid: u32) -> Result<(u32, u32)> {
        let mut pwd = MaybeUninit::<libc::passwd>::zeroed();
        let mut result: *mut libc::passwd = ptr::null_mut();
        let mut buf = vec![0u8; passwd_buf_len()];

        let rc = unsafe {
            libc::getpwuid_r(
                uid as libc::uid_t,
                pwd.as_mut_ptr(),
                buf.as_mut_ptr() as *mut libc::c_char,
                buf.len(),
                &mut result,
            )
        };
        if rc != 0 {
            return Err(SdkError::ConfigError(format!(
                "Failed to resolve options.user={}: getpwuid_r returned {}",
                uid, rc
            )));
        }
        if result.is_null() {
            return Err(SdkError::ConfigError(format!(
                "User not found for uid: {}",
                uid
            )));
        }

        let pwd = unsafe { pwd.assume_init() };
        #[allow(clippy::unnecessary_cast)]
        Ok((pwd.pw_uid as u32, pwd.pw_gid as u32))
    }

    let (uid, gid) = match user.parse::<u32>() {
        Ok(uid) => lookup_by_uid(uid)?,
        Err(_) => lookup_by_name(user)?,
    };

    cmd.as_std_mut().uid(uid).gid(gid);
    Ok(())
}

#[cfg(not(unix))]
fn apply_process_user_inner(_cmd: &mut Command, _user: &str) -> Result<()> {
    Err(SdkError::NotSupported {
        feature: "options.user is only supported on Unix platforms".into(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An explicit `cli_path` wins over the session PATH (no host dependency, no subprocess).
    #[cfg(unix)]
    #[test]
    fn an_explicit_cli_path_wins_over_the_session_path() {
        let session = tempfile::tempdir().unwrap();
        let explicit = session.path().join("pinned-claude");
        std::fs::write(&explicit, b"#!/bin/sh\n").unwrap();
        let mut options = ClaudeCodeOptions {
            cli_path: Some(explicit.clone()),
            ..Default::default()
        };
        options.env.insert(
            "PATH".to_string(),
            session.path().to_string_lossy().into_owned(),
        );
        assert_eq!(resolve_cli_path(&options).unwrap(), explicit);
    }

    /// The CHILD half of the A/B case, run in an isolated subprocess so the runner's global
    /// PATH is never mutated. It runs only when the parent set `NEXUS_PATH_AB_B`; the PATH of
    /// THIS process is the host `A` the parent pinned. It drives the REAL constructor
    /// (`SubprocessTransport::new`) and observes the chosen binary, then executes it.
    ///
    /// (a) with no PATH in the options the host `A` is genuinely selectable; (b) with
    /// `options.env` naming `B` the session `B` wins over the host `A`. Both helpers are RUN,
    /// so this is a real launch, not a `Command` inspection.
    #[cfg(unix)]
    #[test]
    fn path_ab_isolated_child() {
        let Ok(b_dir) = std::env::var("NEXUS_PATH_AB_B") else {
            return; // not the child: the whole suite runs this test without the sentinel
        };
        println!("PATH-AB-CHILD-RAN");
        // (a) No PATH in the options: the REAL constructor picks the host PATH (A).
        let host_transport = SubprocessTransport::new(ClaudeCodeOptions::default())
            .expect("the host PATH has a claude");
        let host = host_transport.cli_path_for_test().to_path_buf();
        let out = std::process::Command::new(&host).output().unwrap();
        assert!(
            String::from_utf8_lossy(&out.stdout).contains("A-marker-551"),
            "the real constructor must reach the host A: {host:?}"
        );
        // (b) The real constructor picks the session PATH B over the host A.
        let mut options = ClaudeCodeOptions::default();
        options.env.insert("PATH".to_string(), b_dir.clone());
        let transport = SubprocessTransport::new(options).expect("the session PATH has a claude");
        let chosen = transport.cli_path_for_test().to_path_buf();
        assert!(
            chosen.starts_with(&b_dir),
            "the session PATH B is chosen over the host A: {chosen:?}"
        );
        let out = std::process::Command::new(&chosen).output().unwrap();
        assert!(
            String::from_utf8_lossy(&out.stdout).contains("B-marker-552"),
            "the chosen helper must be B: {chosen:?}"
        );
    }

    /// The PARENT half: pins the host `PATH` to `A` for a freshly spawned test binary and
    /// passes `B` in the environment, so the session `B` must win over a host `A` that is
    /// genuinely selectable. Runs the child via a substring filter and asserts its `println`
    /// sentinel, so a filter that matched nothing (0 tests, exit 0) cannot pass silently.
    #[cfg(unix)]
    #[test]
    fn the_session_path_wins_over_a_host_homonym_in_an_isolated_subprocess() {
        use std::os::unix::fs::PermissionsExt;
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        let a_cli = a.path().join("claude");
        let b_cli = b.path().join("claude");
        std::fs::write(&a_cli, b"#!/bin/sh\necho A-marker-551\n").unwrap();
        std::fs::write(&b_cli, b"#!/bin/sh\necho B-marker-552\n").unwrap();
        for p in [&a_cli, &b_cli] {
            std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        // Host PATH = A first, then the runner's own (so every tool the child needs is there).
        let mut host: Vec<_> =
            std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()).collect();
        host.insert(0, a.path().to_path_buf());
        let exe = std::env::current_exe().expect("the test binary");
        let out = std::process::Command::new(&exe)
            .args([
                "path_ab_isolated_child",
                "--test-threads",
                "1",
                "--nocapture",
            ])
            .env("PATH", std::env::join_paths(&host).unwrap())
            .env("NEXUS_PATH_AB_B", b.path().to_string_lossy().into_owned())
            .output()
            .expect("spawn the isolated child");
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success() && stdout.contains("PATH-AB-CHILD-RAN"),
            "the isolated child must have run and passed; stdout={stdout:?} stderr={:?}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// A process killed by a signal reads 128 + N, the shell convention the
    /// error text decodes (« killed by signal 15 (SIGTERM) »).
    #[cfg(unix)]
    #[tokio::test]
    async fn a_process_killed_by_sigterm_reads_143_and_an_exit_reads_its_code() {
        let mut child = tokio::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let pid = child.id().unwrap() as i32;
        // SAFETY: a plain signal to the child this test just spawned.
        assert_eq!(unsafe { libc::kill(pid, libc::SIGTERM) }, 0);
        let status = child.wait().await.unwrap();
        assert_eq!(exit_code_of(status), 143);
        assert_eq!(
            crate::agent::describe_exit_code(Some(exit_code_of(status))),
            "killed by signal 15 (SIGTERM)"
        );

        let status = tokio::process::Command::new("sh")
            .args(["-c", "exit 7"])
            .status()
            .await
            .unwrap();
        assert_eq!(exit_code_of(status), 7);
    }

    #[test]
    fn test_find_claude_cli_error_message() {
        // Test error message format without relying on CLI not being found
        let error = SdkError::CliNotFound {
            searched_paths: "test paths".to_string(),
        };
        let error_msg = error.to_string();
        assert!(error_msg.contains("npm install -g @anthropic-ai/claude-code"));
        assert!(error_msg.contains("test paths"));
    }

    #[tokio::test]
    async fn test_transport_lifecycle() {
        let options = ClaudeCodeOptions::default();
        let transport = SubprocessTransport::new(options).unwrap_or_else(|_| {
            // Use a dummy path for testing
            SubprocessTransport::with_cli_path(ClaudeCodeOptions::default(), "/usr/bin/true")
        });

        assert!(!transport.is_connected());
        assert_eq!(transport.state, TransportState::Disconnected);
    }

    /// The minimum CLI version is declared twice: as a tuple here (used by the
    /// runtime check) and as a string in `cli_download` (public API surface).
    /// They describe the same thing, so they must not drift apart.
    #[test]
    fn test_min_cli_version_matches_cli_download() {
        let declared = crate::cli_download::MIN_CLI_VERSION;
        let parsed = SemVer::parse(declared)
            .unwrap_or_else(|| panic!("cli_download::MIN_CLI_VERSION ({declared}) is not semver"));

        assert_eq!(
            (parsed.major, parsed.minor, parsed.patch),
            MIN_CLI_VERSION,
            "MIN_CLI_VERSION drifted: cli_download says {declared}, transport says {}.{}.{}",
            MIN_CLI_VERSION.0,
            MIN_CLI_VERSION.1,
            MIN_CLI_VERSION.2
        );
    }

    #[test]
    fn test_semver_parse_cli_version_output() {
        // Regression: the real `claude --version` output. Parsed as 2.1.0,
        // it triggered a false "below the recommended version" warning.
        let v = SemVer::parse("2.1.280 (Claude Code)").unwrap();
        assert_eq!((v.major, v.minor, v.patch), (2, 1, 280));
        let v = SemVer::parse("2.1.280-beta.1").unwrap();
        assert_eq!((v.major, v.minor, v.patch), (2, 1, 280));
        assert!(SemVer::parse("").is_none());
    }

    #[test]
    fn test_semver_parse() {
        // Test basic version parsing
        let v = SemVer::parse("2.0.0").unwrap();
        assert_eq!(v.major, 2);
        assert_eq!(v.minor, 0);
        assert_eq!(v.patch, 0);

        // Test with 'v' prefix
        let v = SemVer::parse("v2.1.3").unwrap();
        assert_eq!(v.major, 2);
        assert_eq!(v.minor, 1);
        assert_eq!(v.patch, 3);

        // Test npm-style version
        let v = SemVer::parse("@anthropic-ai/claude-code/2.5.1").unwrap();
        assert_eq!(v.major, 2);
        assert_eq!(v.minor, 5);
        assert_eq!(v.patch, 1);

        // Test version without patch
        let v = SemVer::parse("2.1").unwrap();
        assert_eq!(v.major, 2);
        assert_eq!(v.minor, 1);
        assert_eq!(v.patch, 0);
    }

    #[test]
    fn test_semver_compare() {
        let v1 = SemVer::new(2, 0, 0);
        let v2 = SemVer::new(2, 0, 1);
        let v3 = SemVer::new(2, 1, 0);
        let v4 = SemVer::new(3, 0, 0);

        assert!(v1 < v2);
        assert!(v2 < v3);
        assert!(v3 < v4);
        assert!(v1 < v4);

        let min_version = SemVer::new(2, 0, 0);
        assert!(SemVer::new(1, 9, 9) < min_version);
        assert!(SemVer::new(2, 0, 0) >= min_version);
        assert!(SemVer::new(2, 1, 0) >= min_version);
    }

    #[test]
    fn test_semver_display() {
        assert_eq!(SemVer::new(2, 5, 1).to_string(), "2.5.1");
        assert_eq!(SemVer::new(0, 0, 0).to_string(), "0.0.0");
        assert_eq!(SemVer::new(10, 20, 30).to_string(), "10.20.30");
    }

    #[test]
    fn test_semver_clone() {
        let v1 = SemVer::new(2, 5, 1);
        let v2 = v1.clone();
        assert_eq!(v1, v2);
    }

    #[tokio::test]
    async fn test_get_cli_version_with_real_cli() {
        // Try to find the real CLI — skip gracefully if not installed
        if let Ok(cli_path) = find_claude_cli()
            && let Some(version) = get_cli_version(&cli_path).await
        {
            assert!(
                version.major >= 2,
                "Claude CLI should be at least version 2.x, got {}",
                version
            );
        }
        // None is acceptable if the CLI exists but --version fails
        // If CLI not found, test passes silently (no assertion)
        // If CLI not found, test passes silently (no assertion)
    }

    #[tokio::test]
    async fn test_get_cli_version_nonexistent_binary() {
        let result = get_cli_version(std::path::Path::new("/nonexistent/binary/claude")).await;
        assert!(result.is_none(), "Nonexistent binary should return None");
    }

    // ---------------------------------------------------------------
    // Spawn log must never carry credentials (regression: the Debug of
    // Command printed every env value and the full --mcp-config JSON).
    // ---------------------------------------------------------------

    fn command_with_secrets() -> std::process::Command {
        let mut cmd = std::process::Command::new("/usr/local/bin/claude");
        cmd.arg("--output-format")
            .arg("stream-json")
            .arg("--mcp-config")
            .arg(r#"{"mcpServers":{"po":{"env":{"NEO4J_PASSWORD":"hunter2-db","PO_AUTH_TOKEN":"eyJ.secret.jwt"}}}}"#)
            .arg("--model")
            .arg("claude-opus-5-5")
            .env("ANTHROPIC_API_KEY", "sk-ant-leak-me")
            .env("PATH", "/usr/bin")
            .current_dir("/tmp");
        cmd
    }

    #[test]
    fn spawn_description_contains_no_secret_value() {
        let described = describe_command_redacted(&command_with_secrets());
        for secret in ["hunter2-db", "eyJ.secret.jwt", "sk-ant-leak-me"] {
            assert!(
                !described.contains(secret),
                "secret {secret:?} leaked into the spawn log: {described}"
            );
        }
    }

    #[test]
    fn spawn_description_keeps_what_debugging_needs() {
        // Redaction must not make a failed launch undiagnosable.
        let described = describe_command_redacted(&command_with_secrets());
        assert!(described.contains("/usr/local/bin/claude"));
        assert!(described.contains("cwd=/tmp"));
        assert!(described.contains("--mcp-config"));
        assert!(
            described.contains("<redacted"),
            "the mcp-config value is replaced, not dropped"
        );
        assert!(
            described.contains("claude-opus-5-5"),
            "non-secret args stay visible"
        );
        assert!(
            described.contains("ANTHROPIC_API_KEY"),
            "env NAMES stay visible"
        );
        assert!(described.contains("PATH"));
    }

    #[test]
    fn only_the_value_after_a_secret_bearing_arg_is_redacted() {
        let mut cmd = std::process::Command::new("claude");
        cmd.arg("--mcp-config").arg("{}").arg("--verbose");
        let described = describe_command_redacted(&cmd);
        assert!(
            described.contains("--verbose"),
            "the argument after the value is kept"
        );
        assert!(described.contains("<redacted 2 bytes>"));
    }

    // =====================================================================
    // `build_command` — the command line the SDK hands the CLI
    //
    // `build_command` only *describes* a launch, so these tests never spawn a
    // process: they read back the argv and the environment the `Command` was
    // configured with. `tests/transport_subprocess_runtime.rs` covers what
    // happens once it really runs.
    // =====================================================================

    fn described(options: ClaudeCodeOptions) -> SubprocessTransport {
        SubprocessTransport::with_cli_path(options, PathBuf::from("/nonexistent/claude"))
    }

    fn args_for(options: ClaudeCodeOptions) -> Vec<String> {
        described(options)
            .build_command()
            .as_std()
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect()
    }

    fn envs_for(options: ClaudeCodeOptions) -> std::collections::HashMap<String, String> {
        described(options)
            .build_command()
            .as_std()
            .get_envs()
            .filter_map(|(key, value)| {
                value.map(|value| {
                    (
                        key.to_string_lossy().into_owned(),
                        value.to_string_lossy().into_owned(),
                    )
                })
            })
            .collect()
    }

    fn value_after<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
        let index = args.iter().position(|arg| arg == flag)?;
        args.get(index + 1).map(String::as_str)
    }

    fn occurrences(args: &[String], flag: &str) -> usize {
        args.iter().filter(|arg| arg.as_str() == flag).count()
    }

    /// Protocol flags the SDK must always pass, plus the two Python-parity
    /// oddities: an empty `--system-prompt` when none is configured, and
    /// `--setting-sources` with an empty value when no source is selected.
    #[test]
    fn build_command_always_sets_the_streaming_protocol() {
        let args = args_for(ClaudeCodeOptions::default());

        assert_eq!(value_after(&args, "--output-format"), Some("stream-json"));
        assert_eq!(value_after(&args, "--input-format"), Some("stream-json"));
        assert!(args.iter().any(|a| a == "--verbose"));
        assert_eq!(value_after(&args, "--system-prompt"), Some(""));
        assert_eq!(value_after(&args, "--setting-sources"), Some(""));
        assert_eq!(value_after(&args, "--permission-mode"), Some("default"));

        // Nothing optional is invented out of thin air.
        for absent in [
            "--include-partial-messages",
            "--debug-to-stderr",
            "--model",
            "--allowedTools",
            "--disallowedTools",
            "--max-turns",
            "--max-thinking-tokens",
            "--mcp-config",
            "--continue",
            "--resume",
            "--settings",
            "--fork-session",
            "--tools",
            "--betas",
            "--max-budget-usd",
            "--fallback-model",
            "--json-schema",
            "--agents",
            "--permission-prompt-tool",
            "--add-dir",
            "--plugin-dir",
            "--append-system-prompt",
        ] {
            assert!(
                !args.iter().any(|a| a == absent),
                "default options must not pass {absent}, got {args:?}"
            );
        }

        let envs = envs_for(ClaudeCodeOptions::default());
        assert_eq!(
            envs.get("CLAUDE_CODE_ENTRYPOINT").map(String::as_str),
            Some("sdk-rust")
        );
        assert_eq!(
            envs.get("CLAUDE_AGENT_SDK_VERSION").map(String::as_str),
            Some(env!("CARGO_PKG_VERSION"))
        );
        assert!(!envs.contains_key("CLAUDE_CODE_ENABLE_SDK_FILE_CHECKPOINTING"));
    }

    #[test]
    fn build_command_renders_every_permission_mode() {
        for (mode, expected) in [
            (PermissionMode::Default, "default"),
            (PermissionMode::AcceptEdits, "acceptEdits"),
            (PermissionMode::Plan, "plan"),
            (PermissionMode::BypassPermissions, "bypassPermissions"),
        ] {
            let args = args_for(ClaudeCodeOptions::builder().permission_mode(mode).build());
            assert_eq!(
                value_after(&args, "--permission-mode"),
                Some(expected),
                "{mode:?} must reach the CLI as {expected:?}"
            );
        }
    }

    /// A native mode string is written verbatim to `--permission-mode` and
    /// replaces the enum; `None` leaves the enum rendering untouched.
    #[test]
    fn build_command_writes_a_native_permission_mode_verbatim() {
        for native in ["auto", "dontAsk", "manual"] {
            let args = args_for(
                ClaudeCodeOptions::builder()
                    .permission_mode(PermissionMode::AcceptEdits)
                    .permission_mode_native(native)
                    .build(),
            );
            assert_eq!(value_after(&args, "--permission-mode"), Some(native));
            assert_eq!(
                occurrences(&args, "--permission-mode"),
                1,
                "the native string replaces the enum, it is not added to it"
            );
        }
        let witness = args_for(
            ClaudeCodeOptions::builder()
                .permission_mode(PermissionMode::AcceptEdits)
                .build(),
        );
        assert_eq!(
            value_after(&witness, "--permission-mode"),
            Some("acceptEdits"),
            "without a native string the enum is rendered as before"
        );
    }

    /// `system_prompt_v2` replaces the deprecated pair outright: when it is set
    /// the old fields are not consulted at all, and a `Preset` with nothing to
    /// append passes **no** system-prompt flag — not even the empty one the
    /// fallback would send.
    #[test]
    fn build_command_system_prompt_v2_supersedes_the_deprecated_fields() {
        let mut options = ClaudeCodeOptions::builder()
            .system_prompt("ignored")
            .append_system_prompt("also ignored")
            .build();
        options.system_prompt_v2 = Some(crate::types::SystemPrompt::String("from v2".into()));
        let args = args_for(options.clone());
        assert_eq!(value_after(&args, "--system-prompt"), Some("from v2"));
        assert_eq!(occurrences(&args, "--system-prompt"), 1);
        assert_eq!(occurrences(&args, "--append-system-prompt"), 0);

        options.system_prompt_v2 = Some(crate::types::SystemPrompt::Preset {
            preset_type: "preset".into(),
            preset: "claude_code".into(),
            append: Some("extra rules".into()),
        });
        let args = args_for(options.clone());
        assert_eq!(
            value_after(&args, "--append-system-prompt"),
            Some("extra rules")
        );
        assert_eq!(
            occurrences(&args, "--system-prompt"),
            0,
            "a preset is never passed as a selector flag, got {args:?}"
        );
        assert!(
            !args.iter().any(|a| a == "claude_code"),
            "the preset name is deliberately dropped, got {args:?}"
        );

        options.system_prompt_v2 = Some(crate::types::SystemPrompt::Preset {
            preset_type: "preset".into(),
            preset: "claude_code".into(),
            append: None,
        });
        let args = args_for(options);
        assert_eq!(occurrences(&args, "--system-prompt"), 0);
        assert_eq!(occurrences(&args, "--append-system-prompt"), 0);
    }

    #[test]
    fn build_command_falls_back_to_the_deprecated_prompt_fields() {
        let args = args_for(
            ClaudeCodeOptions::builder()
                .system_prompt("be terse")
                .append_system_prompt("and polite")
                .build(),
        );
        assert_eq!(value_after(&args, "--system-prompt"), Some("be terse"));
        assert_eq!(
            value_after(&args, "--append-system-prompt"),
            Some("and polite")
        );
    }

    /// A local launch passes every non-empty prompt by owner-only file, with the
    /// text in the file and not on the command line; the files go when dropped.
    #[test]
    fn prompt_files_keep_the_text_off_argv_and_vanish_with_the_session() {
        let options = ClaudeCodeOptions::builder()
            .system_prompt("Lance cargo test.")
            .append_system_prompt("Puis npm run lint.")
            .build();
        let files = prompt_files(&options).expect("prompt files");
        let system = files.system_path().expect("system file").to_path_buf();
        let append = files.append_path().expect("append file").to_path_buf();
        assert_eq!(
            std::fs::read_to_string(&system).unwrap(),
            "Lance cargo test."
        );
        assert_eq!(
            std::fs::read_to_string(&append).unwrap(),
            "Puis npm run lint."
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&system).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "the prompt file is owner-only");
        }

        let cmd = build_cli_command(
            Path::new("/opt/claude"),
            &options,
            CommandMode::Stream,
            None,
            &files,
            None,
        );
        let args: Vec<String> = cmd
            .as_std()
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(value_after(&args, "--system-prompt-file"), system.to_str());
        assert_eq!(
            value_after(&args, "--append-system-prompt-file"),
            append.to_str()
        );
        assert!(
            !args
                .iter()
                .any(|a| a.contains("cargo test") || a.contains("npm run")),
            "prompt text on argv: {args:?}"
        );
        assert_eq!(occurrences(&args, "--system-prompt"), 0);
        assert_eq!(occurrences(&args, "--append-system-prompt"), 0);

        drop(files);
        assert!(
            !system.exists() && !append.exists(),
            "dropped files are deleted"
        );
    }

    /// No file for an empty prompt (Python's `--system-prompt ""` stays), and none
    /// for a remote launch: the file would sit on this machine, not the remote one.
    #[test]
    fn prompt_files_skip_the_empty_prompt_and_remote_launches() {
        let files = prompt_files(&ClaudeCodeOptions::default()).unwrap();
        assert!(files.system_path().is_none() && files.append_path().is_none());
        let args = args_for(ClaudeCodeOptions::default());
        assert_eq!(value_after(&args, "--system-prompt"), Some(""));

        let remote = ClaudeCodeOptions {
            system_prompt_v2: Some(crate::types::SystemPrompt::String("be terse".into())),
            remote: Some(super::super::remote::RemoteHost::new(
                "build-1.example.net",
                "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIOMqqnkVzrm0SdG6UOoqKLsabgH5C9okWi0dh2l9GKJl",
            )),
            ..Default::default()
        };
        let files = prompt_files(&remote).unwrap();
        assert!(files.system_path().is_none());
    }

    #[test]
    fn build_command_tool_lists_are_joined_with_commas() {
        let args = args_for(
            ClaudeCodeOptions::builder()
                .allowed_tools(vec!["Bash(git:*)".into(), "Read".into()])
                .disallowed_tools(vec!["WebFetch".into()])
                .build(),
        );
        assert_eq!(
            value_after(&args, "--allowedTools"),
            Some("Bash(git:*),Read")
        );
        assert_eq!(value_after(&args, "--disallowedTools"), Some("WebFetch"));
    }

    /// The three `ToolsConfig` shapes, including the empty list — which has to
    /// pass an explicit empty value, since dropping the flag would mean "keep
    /// the defaults" rather than "no tools at all".
    #[test]
    fn build_command_renders_the_three_tools_configurations() {
        let args = args_for(
            ClaudeCodeOptions::builder()
                .tools(crate::types::ToolsConfig::list(vec![
                    "Read".into(),
                    "Edit".into(),
                ]))
                .build(),
        );
        assert_eq!(value_after(&args, "--tools"), Some("Read,Edit"));

        let args = args_for(
            ClaudeCodeOptions::builder()
                .tools(crate::types::ToolsConfig::none())
                .build(),
        );
        assert_eq!(
            value_after(&args, "--tools"),
            Some(""),
            "an empty list must be passed explicitly, got {args:?}"
        );

        let args = args_for(
            ClaudeCodeOptions::builder()
                .tools(crate::types::ToolsConfig::claude_code_preset())
                .build(),
        );
        assert_eq!(
            value_after(&args, "--tools"),
            Some("default"),
            "every preset collapses to `default`, got {args:?}"
        );
    }

    #[test]
    fn build_command_passes_the_optional_scalars_through() {
        let args = args_for(
            ClaudeCodeOptions::builder()
                .model("fake-opus")
                .fallback_model("fake-haiku")
                .permission_prompt_tool_name("mcp__po__ask")
                .max_turns(7)
                .max_thinking_tokens(1234)
                .max_budget_usd(2.5)
                .resume("sess-abc")
                .continue_conversation(true)
                .fork_session(true)
                .include_partial_messages(true)
                .add_dir(PathBuf::from("/tmp/one"))
                .add_dir(PathBuf::from("/tmp/two"))
                .add_plugin(crate::types::SdkPluginConfig::Local {
                    path: "/tmp/plug".into(),
                })
                .betas(vec![crate::types::SdkBeta::Context1M])
                .build(),
        );

        assert_eq!(value_after(&args, "--model"), Some("fake-opus"));
        assert_eq!(value_after(&args, "--fallback-model"), Some("fake-haiku"));
        assert_eq!(
            value_after(&args, "--permission-prompt-tool"),
            Some("mcp__po__ask")
        );
        assert_eq!(value_after(&args, "--max-turns"), Some("7"));
        assert_eq!(value_after(&args, "--max-thinking-tokens"), Some("1234"));
        assert_eq!(value_after(&args, "--max-budget-usd"), Some("2.5"));
        assert_eq!(value_after(&args, "--resume"), Some("sess-abc"));
        assert_eq!(value_after(&args, "--betas"), Some("context-1m-2025-08-07"));
        assert_eq!(value_after(&args, "--plugin-dir"), Some("/tmp/plug"));
        assert!(args.iter().any(|a| a == "--continue"));
        assert!(args.iter().any(|a| a == "--fork-session"));
        assert!(args.iter().any(|a| a == "--include-partial-messages"));
        assert_eq!(
            occurrences(&args, "--add-dir"),
            2,
            "every additional directory gets its own flag, got {args:?}"
        );
    }

    /// Zero is the documented "no extended-thinking budget" value and must not
    /// be forwarded: `--max-thinking-tokens 0` is not the same thing to the CLI.
    #[test]
    fn build_command_omits_a_zero_thinking_budget() {
        let args = args_for(ClaudeCodeOptions::builder().max_thinking_tokens(0).build());
        assert_eq!(occurrences(&args, "--max-thinking-tokens"), 0);
    }

    #[test]
    fn build_command_mcp_servers_become_a_single_json_flag() {
        let mut servers = std::collections::HashMap::new();
        servers.insert(
            "po".to_string(),
            crate::types::McpServerConfig::Http {
                url: "http://localhost:7777/mcp".into(),
                headers: None,
            },
        );
        let args = args_for(ClaudeCodeOptions::builder().mcp_servers(servers).build());
        let config = value_after(&args, "--mcp-config").expect("one --mcp-config flag");
        let parsed: serde_json::Value = serde_json::from_str(config).expect("valid JSON");
        assert_eq!(
            parsed["mcpServers"]["po"]["url"],
            "http://localhost:7777/mcp"
        );
        assert_eq!(occurrences(&args, "--mcp-config"), 1);
    }

    /// `--json-schema` is only emitted for a structured-output format that is
    /// both `json_schema` *and* carries a schema. Anything else is dropped
    /// silently — which this pins, because a typo in `type` then means no
    /// structured output and no complaint.
    #[test]
    fn build_command_only_forwards_a_json_schema_output_format() {
        let args = args_for(
            ClaudeCodeOptions::builder()
                .output_format(serde_json::json!({
                    "type": "json_schema",
                    "schema": {"type": "object"},
                }))
                .build(),
        );
        assert_eq!(
            value_after(&args, "--json-schema"),
            Some(r#"{"type":"object"}"#)
        );

        for ignored in [
            serde_json::json!({"type": "text"}),
            serde_json::json!({"type": "json_schema"}),
            serde_json::json!({"schema": {"type": "object"}}),
            serde_json::json!("json_schema"),
        ] {
            let args = args_for(
                ClaudeCodeOptions::builder()
                    .output_format(ignored.clone())
                    .build(),
            );
            assert_eq!(
                occurrences(&args, "--json-schema"),
                0,
                "{ignored} must be ignored, got {args:?}"
            );
        }
    }

    #[test]
    fn build_command_skips_an_empty_agent_map() {
        let args = args_for(
            ClaudeCodeOptions::builder()
                .agents(std::collections::HashMap::new())
                .build(),
        );
        assert_eq!(occurrences(&args, "--agents"), 0);

        let mut agents = std::collections::HashMap::new();
        agents.insert(
            "reviewer".to_string(),
            crate::types::AgentDefinition {
                description: "reviews".into(),
                prompt: "review this".into(),
                tools: Some(vec!["Read".into()]),
                model: None,
            },
        );
        let args = args_for(ClaudeCodeOptions::builder().agents(agents).build());
        let json = value_after(&args, "--agents").expect("--agents");
        let parsed: serde_json::Value = serde_json::from_str(json).expect("valid JSON");
        assert_eq!(parsed["reviewer"]["description"], "reviews");
    }

    #[test]
    fn build_command_setting_sources_always_carry_a_value() {
        use crate::types::SettingSource;

        let args = args_for(
            ClaudeCodeOptions::builder()
                .setting_sources(vec![
                    SettingSource::User,
                    SettingSource::Project,
                    SettingSource::Local,
                ])
                .build(),
        );
        assert_eq!(
            value_after(&args, "--setting-sources"),
            Some("user,project,local")
        );

        let args = args_for(ClaudeCodeOptions::builder().setting_sources(vec![]).build());
        assert_eq!(
            value_after(&args, "--setting-sources"),
            Some(""),
            "an explicitly empty selection is still passed, got {args:?}"
        );
    }

    /// `extra_args` is the escape hatch for flags the SDK does not model. A key
    /// already carrying a dash is passed verbatim; anything else is prefixed.
    #[test]
    fn build_command_extra_args_are_prefixed_only_when_needed() {
        for (key, expected) in [
            ("session-note", "--session-note"),
            ("--already-long", "--already-long"),
            ("-s", "-s"),
        ] {
            let args = args_for(
                ClaudeCodeOptions::builder()
                    .add_extra_arg(key, Some("value".into()))
                    .build(),
            );
            assert_eq!(
                value_after(&args, expected),
                Some("value"),
                "{key:?} must become {expected:?}, got {args:?}"
            );
        }

        // A valueless key adds the flag and nothing after it.
        let args = args_for(
            ClaudeCodeOptions::builder()
                .add_extra_arg("dangerously-skip-permissions", None)
                .build(),
        );
        assert_eq!(
            args.last().map(String::as_str),
            Some("--dangerously-skip-permissions"),
            "a bare flag is the last argument, with no value after it: {args:?}"
        );
    }

    #[test]
    fn build_command_cwd_is_applied_to_the_process_not_the_command_line() {
        let dir = tempfile::tempdir().expect("temp dir");
        let transport = described(ClaudeCodeOptions::builder().cwd(dir.path()).build());
        let cmd = transport.build_command();
        assert_eq!(cmd.as_std().get_current_dir(), Some(dir.path()));

        let cwd_text = dir.path().display().to_string();
        let args: Vec<String> = cmd
            .as_std()
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(
            !args.contains(&cwd_text),
            "cwd must not also leak onto the command line: {args:?}"
        );
    }

    #[test]
    fn build_command_env_entries_and_checkpointing_reach_the_child() {
        let envs = envs_for(
            ClaudeCodeOptions::builder()
                .env("PO_PROJECT", "nexus")
                .enable_file_checkpointing(true)
                .build(),
        );
        assert_eq!(envs.get("PO_PROJECT").map(String::as_str), Some("nexus"));
        assert_eq!(
            envs.get("CLAUDE_CODE_ENABLE_SDK_FILE_CHECKPOINTING")
                .map(String::as_str),
            Some("true")
        );
    }

    #[test]
    fn build_command_debug_stderr_switches_the_cli_flag_on() {
        let options = ClaudeCodeOptions {
            debug_stderr: Some(std::sync::Arc::new(tokio::sync::Mutex::new(
                Vec::<u8>::new(),
            ))),
            ..ClaudeCodeOptions::default()
        };
        let args = args_for(options);
        assert!(args.iter().any(|a| a == "--debug-to-stderr"));
    }

    /// `max_output_tokens` travels through the environment, not the command
    /// line, and is clamped into the range the CLI accepts — including upwards:
    /// `Some(0)` is not a way to ask for no output at all.
    #[test]
    fn build_command_clamps_max_output_tokens_into_the_safe_range() {
        for (asked, expected) in [(999_999u32, "32000"), (0, "1"), (5_000, "5000")] {
            let options = ClaudeCodeOptions::builder()
                .max_output_tokens(asked)
                .build();
            let args = args_for(options.clone());
            assert_eq!(
                occurrences(&args, "--max-output-tokens"),
                0,
                "the limit is an environment variable, not a flag"
            );
            assert_eq!(
                envs_for(options)
                    .get("CLAUDE_CODE_MAX_OUTPUT_TOKENS")
                    .map(String::as_str),
                Some(expected),
                "{asked} must be clamped to {expected}"
            );
        }
    }

    /// Restores an environment variable to the value it had, whatever the test
    /// did to it — including when the test panics.
    struct EnvVarGuard {
        name: &'static str,
        previous: Option<String>,
    }

    impl EnvVarGuard {
        fn new(name: &'static str) -> Self {
            Self {
                name,
                previous: std::env::var(name).ok(),
            }
        }

        fn set(&self, value: &str) {
            // SAFETY: the only test that holds this guard is `#[serial]`, and
            // the variable it touches is read by `build_command` alone.
            unsafe { std::env::set_var(self.name, value) };
        }

        fn unset(&self) {
            // SAFETY: as in `set`.
            unsafe { std::env::remove_var(self.name) };
        }
    }

    impl Drop for EnvVarGuard {
        fn drop(&mut self) {
            match self.previous.take() {
                // SAFETY: as in `set`.
                Some(value) => unsafe { std::env::set_var(self.name, value) },
                None => unsafe { std::env::remove_var(self.name) },
            }
        }
    }

    /// Without `max_output_tokens`, an ambient `CLAUDE_CODE_MAX_OUTPUT_TOKENS`
    /// is policed rather than trusted: too large is capped, unparseable falls
    /// back to a safe default, and a sane value is left alone — the command then
    /// overrides nothing and the child simply inherits it.
    #[test]
    #[serial_test::serial]
    fn build_command_polices_an_ambient_output_token_limit() {
        let guard = EnvVarGuard::new("CLAUDE_CODE_MAX_OUTPUT_TOKENS");

        guard.set("99999");
        assert_eq!(
            envs_for(ClaudeCodeOptions::default())
                .get("CLAUDE_CODE_MAX_OUTPUT_TOKENS")
                .map(String::as_str),
            Some("32000"),
            "an oversized ambient limit is capped"
        );

        guard.set("not-a-number");
        assert_eq!(
            envs_for(ClaudeCodeOptions::default())
                .get("CLAUDE_CODE_MAX_OUTPUT_TOKENS")
                .map(String::as_str),
            Some("8192"),
            "an unparseable ambient limit falls back to a safe default"
        );

        guard.set("16000");
        assert!(
            !envs_for(ClaudeCodeOptions::default()).contains_key("CLAUDE_CODE_MAX_OUTPUT_TOKENS"),
            "a sane ambient limit is left alone: the command overrides nothing"
        );

        guard.unset();
        assert!(
            !envs_for(ClaudeCodeOptions::default()).contains_key("CLAUDE_CODE_MAX_OUTPUT_TOKENS")
        );
    }

    // The redaction of `build_command`'s own `debug!` line is asserted in
    // `tests/transport_subprocess_runtime.rs`
    // (`no_log_line_of_a_spawn_carries_an_mcp_credential`), not here: capturing a
    // log line needs a *global* subscriber. A thread-local one
    // (`tracing::subscriber::with_default`) cannot do it reliably, because any
    // other test thread that reaches the same callsite first registers it against
    // the absent global subscriber and caches its interest as "never" for the
    // whole process — making such a test pass or fail on execution order.

    // =====================================================================
    // `build_settings_value` — merging `--settings` with the sandbox config
    // =====================================================================

    fn settings_value(options: ClaudeCodeOptions) -> Option<String> {
        settings_value_for(&options)
    }

    fn sandbox_enabled() -> crate::types::SandboxSettings {
        crate::types::SandboxSettings {
            enabled: Some(true),
            auto_allow_bash_if_sandboxed: None,
            excluded_commands: None,
            allow_unsandboxed_commands: None,
            network: None,
            ignore_violations: None,
            enable_weaker_nested_sandbox: None,
        }
    }

    /// No settings and no sandbox means no `--settings` flag at all; a settings
    /// value with no sandbox is passed through untouched, whatever it is — the
    /// CLI, not the SDK, decides whether that path exists.
    #[test]
    fn build_settings_value_passes_a_lone_settings_value_through() {
        assert_eq!(settings_value(ClaudeCodeOptions::default()), None);

        assert_eq!(
            settings_value(
                ClaudeCodeOptions::builder()
                    .settings("/etc/claude/settings.json")
                    .build()
            )
            .as_deref(),
            Some("/etc/claude/settings.json")
        );
        assert_eq!(
            settings_value(ClaudeCodeOptions::builder().settings(r#"{"a":1}"#).build()).as_deref(),
            Some(r#"{"a":1}"#),
            "with no sandbox there is nothing to merge, so nothing is reparsed"
        );
    }

    #[test]
    fn build_settings_value_merges_the_sandbox_into_inline_json() {
        let merged = settings_value(
            ClaudeCodeOptions::builder()
                .settings(r#"{"model":"fake","sandbox":{"enabled":false}}"#)
                .sandbox(sandbox_enabled())
                .build(),
        )
        .expect("a sandbox always produces a settings document");
        let parsed: serde_json::Value = serde_json::from_str(&merged).expect("valid JSON");
        assert_eq!(parsed["model"], "fake");
        assert_eq!(
            parsed["sandbox"]["enabled"],
            serde_json::json!(true),
            "options.sandbox wins over a `sandbox` key already in the settings: {merged}"
        );
    }

    #[test]
    fn build_settings_value_merges_the_sandbox_into_a_settings_file() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("settings.json");
        std::fs::write(&path, r#"{"model":"from-file"}"#).expect("write settings");

        let merged = settings_value(
            ClaudeCodeOptions::builder()
                .settings(path.display().to_string())
                .sandbox(sandbox_enabled())
                .build(),
        )
        .expect("settings value");
        let parsed: serde_json::Value = serde_json::from_str(&merged).expect("valid JSON");
        assert_eq!(parsed["model"], "from-file");
        assert_eq!(parsed["sandbox"]["enabled"], serde_json::json!(true));
    }

    /// Whatever `build_settings_value` produced is what `--settings` carries;
    /// when it produced nothing, the flag is absent altogether.
    #[test]
    fn build_command_passes_the_settings_document_it_built() {
        let args = args_for(
            ClaudeCodeOptions::builder()
                .settings("/etc/claude/settings.json")
                .build(),
        );
        assert_eq!(
            value_after(&args, "--settings"),
            Some("/etc/claude/settings.json")
        );

        let args = args_for(
            ClaudeCodeOptions::builder()
                .sandbox(sandbox_enabled())
                .build(),
        );
        let document = value_after(&args, "--settings").expect("a sandbox produces a document");
        let parsed: serde_json::Value = serde_json::from_str(document).expect("valid JSON");
        assert_eq!(parsed["sandbox"]["enabled"], serde_json::json!(true));
    }

    /// Text that *looks* like JSON but does not parse is retried as a file path,
    /// and a relative path really can look like that — so the retry is not dead
    /// code. It takes the current directory to show, hence `#[serial]`.
    #[test]
    #[serial_test::serial]
    fn build_settings_value_retries_json_looking_text_as_a_file_path() {
        /// Restores the working directory even if the test panics.
        struct CwdGuard(PathBuf);

        impl Drop for CwdGuard {
            fn drop(&mut self) {
                let _ = std::env::set_current_dir(&self.0);
            }
        }

        let dir = tempfile::tempdir().expect("temp dir");
        std::fs::write(dir.path().join("{settings}"), r#"{"model":"from-braces"}"#)
            .expect("write a file whose name looks like JSON");

        let _guard = CwdGuard(std::env::current_dir().expect("cwd"));
        std::env::set_current_dir(dir.path()).expect("enter the temp dir");

        let merged = settings_value(
            ClaudeCodeOptions::builder()
                .settings("{settings}")
                .sandbox(sandbox_enabled())
                .build(),
        )
        .expect("settings value");

        let parsed: serde_json::Value = serde_json::from_str(&merged).expect("valid JSON");
        assert_eq!(
            parsed["model"], "from-braces",
            "the file won after the JSON parse failed: {merged}"
        );
        assert_eq!(parsed["sandbox"]["enabled"], serde_json::json!(true));
    }

    /// A sandbox with no settings at all still produces a document, so the CLI
    /// gets the sandbox configuration and nothing else.
    #[test]
    fn build_settings_value_from_the_sandbox_alone() {
        let merged = settings_value(
            ClaudeCodeOptions::builder()
                .sandbox(sandbox_enabled())
                .build(),
        )
        .expect("settings value");
        let parsed: serde_json::Value = serde_json::from_str(&merged).expect("valid JSON");
        assert_eq!(parsed.as_object().map(|o| o.len()), Some(1));
        assert_eq!(parsed["sandbox"]["enabled"], serde_json::json!(true));
    }

    /// Every way the settings side can fail ends the same way: a warning in the
    /// log, and a document carrying only the sandbox. None of them is an error
    /// the caller can see — which is the finding, not the design.
    #[test]
    fn build_settings_value_swallows_every_settings_failure() {
        let dir = tempfile::tempdir().expect("temp dir");

        let not_an_object = dir.path().join("list.json");
        std::fs::write(&not_an_object, "[1,2,3]").expect("write");
        let broken = dir.path().join("broken.json");
        std::fs::write(&broken, "{not json").expect("write");
        let missing = dir.path().join("nope.json");

        for (label, settings) in [
            (
                "a file holding a JSON array",
                not_an_object.display().to_string(),
            ),
            ("a file holding invalid JSON", broken.display().to_string()),
            ("a path that does not exist", missing.display().to_string()),
            (
                "JSON-looking text that does not parse",
                "{not json}".to_string(),
            ),
        ] {
            let merged = settings_value(
                ClaudeCodeOptions::builder()
                    .settings(settings)
                    .sandbox(sandbox_enabled())
                    .build(),
            )
            .expect("the sandbox still produces a document");
            let parsed: serde_json::Value = serde_json::from_str(&merged).expect("valid JSON");
            assert_eq!(
                parsed.as_object().map(|o| o.len()),
                Some(1),
                "{label} must be dropped, leaving only the sandbox: {merged}"
            );
            assert_eq!(parsed["sandbox"]["enabled"], serde_json::json!(true));
        }
    }

    // =====================================================================
    // Construction
    // =====================================================================

    /// An explicit `cli_path` short-circuits the search entirely: no PATH
    /// lookup, no filesystem probing, nothing that depends on the host.
    #[tokio::test]
    async fn an_explicit_cli_path_is_used_without_searching() {
        let dir = tempfile::tempdir().expect("isolated CLI fixture");
        let path = dir.path().join("nonexistent-double-claude");
        assert!(
            path.is_absolute(),
            "the configured CLI path is native and absolute"
        );
        assert!(
            !path.exists(),
            "construction must not require the CLI to exist"
        );
        let options = ClaudeCodeOptions::builder().cli_path(&path).build();

        let transport = SubprocessTransport::new(options.clone()).expect("no search needed");
        assert_eq!(transport.cli_path, path);
        assert_eq!(transport.state, TransportState::Disconnected);
        assert!(transport.child.is_none());
        assert!(!transport.close_stdin_after_prompt);

        let transport = SubprocessTransport::new_async(options)
            .await
            .expect("no search needed, and no download attempted");
        assert_eq!(transport.cli_path, path);
        assert_eq!(transport.state, TransportState::Disconnected);
    }

    /// Regression: `for_print_mode` called `find_claude_cli()` unconditionally,
    /// so `options.cli_path` was ignored — no way to point a one-shot query at a
    /// test double, and a hard failure on any host without a CLI in one of the
    /// usual places.
    #[test]
    fn for_print_mode_honours_an_explicit_cli_path() {
        let dir = tempfile::tempdir().expect("isolated CLI fixture");
        let path = dir.path().join("nonexistent-double-claude");
        assert!(
            path.is_absolute(),
            "the configured CLI path is native and absolute"
        );
        assert!(
            !path.exists(),
            "construction must not require the CLI to exist"
        );
        let options = ClaudeCodeOptions::builder().cli_path(&path).build();
        let transport =
            SubprocessTransport::for_print_mode(options, "the prompt".into()).expect("no search");
        assert_eq!(
            transport.cli_path, path,
            "for_print_mode must honour options.cli_path like new() does"
        );
        assert!(
            transport.close_stdin_after_prompt,
            "print mode is the one constructor that sets this flag"
        );
    }

    #[test]
    fn set_close_stdin_after_prompt_toggles_the_flag() {
        let mut transport = described(ClaudeCodeOptions::default());
        assert!(!transport.close_stdin_after_prompt);
        transport.set_close_stdin_after_prompt(true);
        assert!(transport.close_stdin_after_prompt);
        transport.set_close_stdin_after_prompt(false);
        assert!(!transport.close_stdin_after_prompt);
    }

    // =====================================================================
    // `SemVer::parse` — the edges the version probe has to survive
    // =====================================================================

    /// Anything that is not two parseable numeric components is `None`, never a
    /// silent `0.0.0`: that would look like a catastrophically old CLI and emit
    /// a misleading upgrade warning.
    #[test]
    fn semver_parse_refuses_what_it_cannot_read() {
        for rejected in [
            "", "2", "v2", "nightly", "x.y.z", "2.x", "latest.1", "-1.2.3",
        ] {
            assert!(
                SemVer::parse(rejected).is_none(),
                "{rejected:?} must not parse"
            );
        }
        // A trailing component is tolerated; nothing missing is invented.
        assert_eq!(SemVer::parse("2.1").unwrap(), SemVer::new(2, 1, 0));
        assert_eq!(SemVer::parse("2.1.3.4").unwrap(), SemVer::new(2, 1, 3));
        assert_eq!(
            SemVer::parse("@anthropic-ai/claude-code/2.1.280").unwrap(),
            SemVer::new(2, 1, 280)
        );
        assert_eq!(
            SemVer::parse("  v2.1.280 (Claude Code)  ").unwrap(),
            SemVer::new(2, 1, 280),
            "leading whitespace and the trailing product name are both tolerated"
        );
    }

    // =====================================================================
    // `apply_process_user` — resolving `options.user` before the spawn
    // =====================================================================

    #[test]
    fn apply_process_user_refuses_a_blank_name() {
        let mut cmd = Command::new("/nonexistent/claude");
        for blank in ["", "   ", "\t\n"] {
            match apply_process_user(&mut cmd, blank) {
                Err(SdkError::ConfigError(message)) => {
                    assert!(message.contains("non-empty"), "{blank:?} gave {message:?}")
                },
                other => panic!("{blank:?} must be a ConfigError, got {other:?}"),
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn apply_process_user_refuses_a_nul_bearing_name() {
        let mut cmd = Command::new("/nonexistent/claude");
        match apply_process_user(&mut cmd, "ro\0ot") {
            Err(SdkError::ConfigError(message)) => {
                assert!(message.contains("NUL"), "got {message:?}")
            },
            other => panic!("a NUL byte must be a ConfigError, got {other:?}"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn apply_process_user_resolves_a_name_and_a_uid() {
        let mut cmd = Command::new("/nonexistent/claude");
        // `root`/uid 0 is the one account every Unix has. Nothing is spawned, so
        // no privilege is needed: only the lookup runs.
        apply_process_user(&mut cmd, "root").expect("root must resolve by name");
        apply_process_user(&mut cmd, "0").expect("uid 0 must resolve numerically");
    }

    /// A uid no account on this host owns.
    ///
    /// Not a hard-coded large number: macOS maps `4294967294` (uid -2) to
    /// `nobody`, so "obviously too big" is not the same thing as "unused".
    #[cfg(unix)]
    fn an_unused_uid() -> u32 {
        (900_000u32..900_100)
            .chain(31_415_926..31_416_026)
            // SAFETY: getpwuid only reads the passwd database; the pointer is
            // tested for null and never dereferenced.
            .find(|uid| unsafe { libc::getpwuid(*uid as libc::uid_t) }.is_null())
            .expect("some uid in those two ranges is unused")
    }

    #[cfg(unix)]
    #[test]
    fn apply_process_user_reports_an_unknown_name_and_an_unknown_uid() {
        let mut cmd = Command::new("/nonexistent/claude");

        match apply_process_user(&mut cmd, "no-such-user-on-this-host") {
            Err(SdkError::ConfigError(message)) => assert!(
                message.contains("no-such-user-on-this-host"),
                "the refusal must name what it looked for, got {message:?}"
            ),
            other => panic!("expected ConfigError, got {other:?}"),
        }

        let unused = an_unused_uid();
        match apply_process_user(&mut cmd, &unused.to_string()) {
            Err(SdkError::ConfigError(message)) => assert!(
                message.contains(&unused.to_string()),
                "the refusal must name the uid, got {message:?}"
            ),
            other => panic!("expected ConfigError for uid {unused}, got {other:?}"),
        }
    }

    #[cfg(not(unix))]
    #[test]
    fn apply_process_user_is_unsupported_off_unix() {
        let mut cmd = Command::new("/nonexistent/claude");
        match apply_process_user(&mut cmd, "someone") {
            Err(SdkError::NotSupported { feature }) => assert!(feature.contains("Unix")),
            other => panic!("expected NotSupported, got {other:?}"),
        }
    }

    // =====================================================================
    // `describe_command_redacted` — edges the tests above do not cover
    // =====================================================================

    /// A secret-bearing flag passed as the very last argument has no value to
    /// redact; the function must not look past the end of the list.
    #[test]
    fn a_trailing_secret_bearing_flag_is_not_a_panic() {
        let mut cmd = std::process::Command::new("claude");
        cmd.arg("--mcp-config");
        let described = describe_command_redacted(&cmd);
        assert!(described.contains("--mcp-config"));
        assert!(!described.contains("<redacted"));
        assert!(
            described.contains("cwd=<inherited>"),
            "an unset working directory is reported as inherited, got {described}"
        );
    }

    /// Several MCP configurations on one command line: each value is redacted,
    /// and the byte count reported is that value's own length.
    #[test]
    fn each_secret_bearing_value_is_redacted_in_turn() {
        let mut cmd = std::process::Command::new("claude");
        cmd.arg("--mcp-config")
            .arg(r#"{"a":1}"#)
            .arg("--mcp-config")
            .arg(r#"{"token":"abc"}"#)
            .arg("--verbose");
        let described = describe_command_redacted(&cmd);
        assert!(
            !described.contains("abc") && !described.contains(r#"{"a":1}"#),
            "no MCP document may survive: {described}"
        );
        assert_eq!(described.matches("<redacted").count(), 2);
        assert!(described.contains("<redacted 7 bytes>"));
        assert!(described.contains("<redacted 15 bytes>"));
        assert!(
            described.contains("--verbose"),
            "the argument after a redacted value is kept: {described}"
        );
    }
}
