//! Codex behind the agent contract: [`CodexProvider`] drives `codex app-server`
//! (JSON-RPC 2.0 without the `jsonrpc` header, JSONL on stdio), **stable surface
//! only** — `capabilities.experimentalApi` is never sent.
//!
//! Compiled with the cargo feature `provider-codex`.
//!
//! | File | Role |
//! |---|---|
//! | `mod.rs` | [`CodexProvider`], [`CodexConfig`], capabilities, `health`, `open` / `resume`, MCP configuration |
//! | `wire.rs` | the JSON-RPC types and the `validate_kind` check the versioned schema is tested with |
//! | `transport.rs` | the process (single launcher), id correlation, killing the tree |
//! | `map.rs` | pure projection of notifications and server requests onto `AgentEvent`s |
//! | `session.rs` | [`CodexSession`]: pump, routing, permissions, turn lifecycle |
//!
//! # What is **not** established
//!
//! The adapter was written from the README of `codex-rs/app-server` at tag
//! `rust-v0.130.0` and from `docs/…/review-5`, and is exercised against `fake_codex`,
//! a fake executable replaying JSONL transcripts (`tests/transcripts/codex/<version>/`).
//! A **real** `app-server` has since been run by `tests/codex_real.rs` — codex-cli
//! 0.160.0 (05/10/2026) and **0.162.1** (18/10/2026, CODEX-163): the handshake
//! (`initialize`), `thread/start` and the `health()` probe pass, and the request
//! schemas of 0.162.1 (`tests/transcripts/codex/0.162.1/`) only ADD optional fields
//! to those of 0.160.0.
//!
//! **Launch.** `codex app-server` with no subcommand is still the stdio server on
//! 0.162.1 (`--listen <URL>`, default `stdio://`; the subcommands `daemon`, `proxy`,
//! `generate-ts`, `generate-json-schema` are optional). The shared local daemon
//! (`codex app-server daemon …`, a 0.163.0 package listening on
//! `~/.codex/app-server-control/app-server-control.sock`) and `codex app-server proxy
//! --sock <path>` are **not** used: a session gets its own process in the instance's
//! `CODEX_HOME`. NOT VERIFIED: the daemon's wire protocol — through `proxy`, an
//! `initialize` line gets no answer at all (stdout empty, exit 0, with or without a
//! `jsonrpc` header), so nothing here relies on it.
//!
//! What remains unestablished is marked **NOT VERIFIED** where it occurs (source
//! comments, schema, fixtures) and listed here:
//!
//! - ~~the exact spelling of `approvalPolicy` and `sandbox` accepted by `thread/start`~~:
//!   **VERIFIED on codex-cli 0.160.0** by `tests/codex_real.rs` (the real server answered
//!   the question the fakes could not): `approvalPolicy` `on-request` / `never`, and
//!   `sandbox` in **kebab-case** (`workspace-write`, `read-only`); `turn/start`'s
//!   `sandboxPolicy` stays a camelCase tagged object;
//! - the fields of `thread/tokenUsage/updated` (`total`, `last`, `modelContextWindow`);
//! - `thread/start.baseInstructions` / `developerInstructions` (system prompt);
//! - the `_meta` of an MCP approval elicitation (`tool_name`/`tool_title`,
//!   `tool_params`, `persist`) and how a persistent approval is answered
//!   (`_meta.persist` in the response);
//! - that `-c key=value` placed before the `app-server` subcommand is honoured;
//! - that the server accepts `CODEX_API_KEY` from its environment;
//! - that the events of a sub-agent thread reach this client (`collabToolCall`);
//! - a real turn, tool call or approval: they need a login, which a human does (A27).
//!
//! **VERIFIED on codex-cli 0.162.1** (27/10/2026): the login lives in
//! `<CODEX_HOME>/auth.json` (`codex login status` says so), and `initialize` is
//! answered without one.
//!
//! # Login: the machine's, shared
//!
//! By default `codex_home` is the machine's own Codex home ([`shared_codex_home`]:
//! `$CODEX_HOME`, else `~/.codex`), so a `codex login` done in a terminal is the
//! login of every instance. A per-instance home would hold its own copy of a
//! rotating OAuth refresh token, and two copies invalidate each other. The
//! instance's dedicated `HOME` (A33) stays under [`default_codex_home`] in that
//! case: nothing of nexus is written inside the user's `~/.codex`. An operator may
//! still set `codex_home` to a directory of their own (`codex_home` extension).
//!
//! `health()` = `codex --version` ≥ [`MIN_APP_SERVER_VERSION`], a login
//! (`auth.json` present, else `codex login status` exits 0), then a throwaway
//! `app-server` that must answer `initialize` (killed right after; no thread, no
//! model call, no credential handed to it).
//!
//! # Capabilities (per model, contract §5)
//!
//! | Field | Value |
//! |---|---|
//! | `interactive_permissions` | yes; scopes `once`, `session`, `always` (a request offers the ones the server advertises: command/file approvals `once` + `session`, MCP elicitations `persist`) |
//! | `sandbox` | `workspace` (`workspace-write` on `thread/start`, `{"type":"workspaceWrite"}` on `turn/start`; `plan_only` is `read-only` / `readOnly`; full access is never sent) |
//! | `secret_isolation` | yes: allowlisted environment, MCP credentials by variable *name* (`env_vars`, `bearer_token_env_var`, `env_http_headers`), never on argv |
//! | `per_session_mcp` | yes: one process per session, servers given by `-c mcp_servers.<name>.…` |
//! | `hooks` | `none`: the app-server carries no per-call callback — `item/started` is a notification emitted when the item starts and answered by nothing, and the only pre-execution gate is an approval request (a permission for the tools that ask, allow/deny only, no input replacement, no injection). `SessionSpec::hooks` is ignored and `provider_notice { hooks_not_supported }` names, point by point, the residual limit of each (`HOOK_POINT_LIMITS`, `docs/hooks-parity.md`) first on `out_of_band()` |
//! | `subagents` | `separate_thread`: the README documents `collabToolCall` and events keyed by `threadId`; the adapter gives `parent` = the child thread id. Delivery of the child's events is NOT VERIFIED |
//! | `compaction_signal` | yes (`contextCompaction` item), trigger `auto` |
//! | `thinking` | yes (`reasoning` items and deltas); a model that emits none just emits no `thinking` |
//! | `images` | model/list `inputModalities` declaration, with `images_source=catalog`; absent/failed catalogue stays unknown, never a negative model verdict |
//! | `tools` | yes (Codex's own tools and the session's MCP servers) |
//! | `context_window` | the configured one (`configured`); never a default. The server's `modelContextWindow` is not read into the frozen snapshot |
//! | `set_model_live`, `resume` | yes: the model is a sticky `turn/start` override; the token is `{"thread_id"}` |
//! | `native_question` | no: the stable surface has no user-input request (`item/tool/requestUserInput` is experimental); no `question` is emitted and the backend synthesises it (§5) |
//! | `tool_cancel`, `background_tasks` | no: `interrupt` is the only cut |
//! | `cost` | from the configuration: `unknown` (default), `free`, `priced`; never `reported` (tokens only, A40) |
//!
//! # MCP servers of a session
//!
//! `SessionSpec::mcp_servers` reach the session's own process as `-c
//! mcp_servers.<name>.<key>=<TOML>` arguments, **not** as a `config.toml`: the
//! `CODEX_HOME` of an instance is shared and persistent (login, history), sessions
//! run concurrently, and an ephemeral file there would race and could outlive a
//! crash. Nothing secret is on argv: a stdio server's `env` values are put in the
//! process environment and named in `env_vars`; an `Authorization: Bearer …` header
//! goes to a variable named by `bearer_token_env_var`, any other header to one named
//! in `env_http_headers`. A server `args` entry or URL that looks like a credential
//! is refused (`invalid_request`), a legacy SSE server is `Unsupported { mcp_sse }`.
//!
//! # Limits and policy
//!
//! The session-local `extensions["codex"]` object accepts two booleans. Missing
//! or `false` leaves the launch unchanged; malformed values are `invalid_request`
//! before a process or credential lookup:
//! - `disable_native_subagents`: Codex >= 0.174.0 only, else typed
//!   `Unsupported { disable_native_subagents }`. Adds `agents.enabled=false`
//!   (V1) and `features.multi_agent_v2.disable_native_tools=true` (V2/V3), never
//!   the ineffective old feature booleans. MCP is kept so the host can supply
//!   its own delegation tool. The host chooses when takeover is appropriate.
//! - `read_only`: a filesystem ceiling at open, resume and every turn, independent
//!   of the approval mode. It never rewrites Trust into PlanOnly or approval
//!   `never`; the host's read-only MCP profile must still restrict remote mutations.
//!
//! `limits.turn_timeout_ms` is honoured (`done { error: timeout }`). The other
//! limits (`max_turns`, `max_tokens`, `max_cost_usd`, `max_tool_iterations`) have no
//! counterpart in Codex and are refused (`Unsupported { limits }`). The `allow` and
//! `deny` patterns of the policy apply to *approval requests* only: a command Codex
//! runs inside its sandbox without asking never reaches them (a
//! `provider_notice { policy_patterns_partial }` says so when patterns are given).
//!
//! # Deviations from the written contract
//!
//! Listed in `docs/agent-contract.md` §5 (Codex paragraph).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};

use crate::agent::{
    AgentEvent, AgentProvider, AgentSession, Capabilities, ContextWindow, ContextWindowSource,
    CostBasis, CredentialRef, CredentialResolver, EnvCredentialResolver, HookPoint, HookPointLimit,
    HookPoints, ImageSupportSource, McpServerSpec, McpServerStatus, ModelInfo, PermissionScope,
    ProviderError, ProviderHealth, ProviderKind, ReasoningEffort, ResumeToken, SandboxLevel,
    SessionSpec, SubagentSupport, SystemPromptMode, hooks_not_supported_data, redact,
};
use crate::model::PriceTable;
use crate::transport::spawn::EnvPolicy;

pub mod map;
pub mod session;
pub mod transport;
pub mod wire;

pub use session::{CodexSession, policy_axes};

/// The points of `SessionHooks` the app-server cannot serve, and why
/// (`docs/hooks-parity.md`).
///
/// **Not served**: the tool/compaction loop. The only per-call event is
/// `item/started`, a notification emitted when the item starts and answered by
/// nothing: observing it is not controlling the call. The closest thing to a
/// pre-execution gate is the approval request
/// (`item/commandExecution/requestApproval`, `item/fileChange/requestApproval`,
/// `item/permissions/requestApproval`, MCP elicitations): a **permission** for the
/// commands, file changes and MCP calls that ask — a subset of the tools, allow/deny
/// only, decided by the session's policy, never the host's hook table. `contextCompaction`
/// is an announcement with no instruction channel, and `before_stop` is not carried by
/// this adapter: the end of a turn is known once it completed, and keeping it going
/// would mean opening another turn (see `docs/hooks-parity.md` §4).
///
/// **Served** (the boundaries the adapter composes itself, `Capabilities::hook_points`):
/// `session_start` once at open, `user_prompt_submit` before `turn/start`, and
/// `notification` when a call waits for a person.
pub const HOOK_POINT_LIMITS: [(HookPoint, HookPointLimit); 5] = [
    (HookPoint::BeforeTool, HookPointLimit::AnnouncementOnly),
    (HookPoint::AfterTool, HookPointLimit::NoMidTurnInjection),
    (
        HookPoint::BeforeCompaction,
        HookPointLimit::NoInstructionChannel,
    ),
    (HookPoint::BeforeStop, HookPointLimit::NotCarried),
    (HookPoint::BeforeSubagentStop, HookPointLimit::NotCarried),
];

use transport::{Launch, Process};
use wire::{
    InitializeParams, InitializeResult, ThreadResult, ThreadResumeParams, ThreadStartParams,
};

/// Oldest `codex` this adapter drives. **0.130.0** is the tag whose
/// `app-server` README (stable surface, no "experimental" label on the server
/// itself) the wire types and the versioned schema were written from; anything
/// older is untested and unverified, and `codex 0.38.0` — the version found
/// installed — has no `app-server` at all. Raise it when a real session shows a
/// later floor.
pub const MIN_APP_SERVER_VERSION: &str = "0.130.0";

/// Oldest Codex qualified for host takeover of its native sub-agent tools.
/// The general app-server floor stays unchanged for sessions that request no takeover.
pub const MIN_NATIVE_SUBAGENT_CONTROL_VERSION: &str = "0.174.0";

/// Session-local controls: never written to the user's Codex configuration.
#[derive(Clone, Copy, Default)]
struct SessionControls {
    disable_native_subagents: bool,
    read_only: bool,
}

impl SessionControls {
    /// The only keys of `extensions["codex"]`; anything else is refused.
    const KNOWN_KEYS: [&'static str; 2] = ["disable_native_subagents", "read_only"];

    fn from_spec(spec: &SessionSpec) -> Result<Self, ProviderError> {
        let Some(extension) = spec.extension("codex") else {
            return Ok(Self::default());
        };
        let object = extension.as_object().ok_or_else(|| {
            ProviderError::invalid("SessionSpec codex extension must be an object")
        })?;
        // A key this adapter does not read is a typo on the host's side (`readonly`,
        // `readOnly`): refused, never silently a session with the control OFF.
        if let Some(unknown) = object
            .keys()
            .find(|key| !Self::KNOWN_KEYS.contains(&key.as_str()))
        {
            return Err(ProviderError::invalid(format!(
                "SessionSpec codex.{unknown} is not a session control (known: {})",
                Self::KNOWN_KEYS.join(", ")
            )));
        }
        let boolean = |key: &str| match object.get(key) {
            None => Ok(false),
            Some(value) => value.as_bool().ok_or_else(|| {
                ProviderError::invalid(format!("SessionSpec codex.{key} must be a boolean"))
            }),
        };
        Ok(Self {
            disable_native_subagents: boolean("disable_native_subagents")?,
            read_only: boolean("read_only")?,
        })
    }
}

/// Environment variable naming the Codex home of a process.
pub const CODEX_HOME_ENV: &str = "CODEX_HOME";

/// Environment variable carrying an API key to `codex` (resolved per `open`).
pub const CODEX_API_KEY_ENV: &str = "CODEX_API_KEY";

/// Timeout of the handshake requests (`initialize`, `thread/start`).
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);

/// Timeout of `codex --version`.
const VERSION_TIMEOUT: Duration = Duration::from_secs(10);

/// Timeout of the `initialize` that `health()` sends to a throwaway `app-server`
/// (CODEX-163). Measured on codex-cli 0.162.1: the answer comes in well under a
/// second; the margin is for a cold start on a loaded machine.
const PROBE_TIMEOUT: Duration = Duration::from_secs(15);

/// Budget of the whole model listing (`codex --version`, spawn, `initialize`,
/// `model/list`). The caller of `catalog()` (the Auto routing) gives up after 2 s;
/// a listing that runs past that loses the configured names with it, so the budget
/// stays under it and the fallback to the configured names answers first.
const LISTING_BUDGET: Duration = Duration::from_millis(1500);

/// Configuration of one Codex instance.
#[derive(Clone)]
pub struct CodexConfig {
    /// Identifier of the instance (registry key).
    pub instance_id: String,
    /// The `codex` program: a name looked up on `PATH`, or a path.
    pub program: PathBuf,
    /// `CODEX_HOME` of the instance: login, history and rollouts live there, so it
    /// is persistent, never per session. By default the machine's own
    /// ([`shared_codex_home`]); a directory of nexus's own is created `0700`.
    pub codex_home: PathBuf,
    /// Model of a session that names none (`None`: Codex's own configured one).
    pub default_model: Option<String>,
    /// Context window of every model, when the operator knows it.
    pub context_window: Option<u64>,
    /// Where `done.cost` comes from: `Unknown` (default), `Free` or `Priced`.
    /// Anything else (notably `Reported`) is read as `Unknown`: Codex reports tokens only.
    pub cost_basis: CostBasis,
    /// Prices by model, for `Priced`.
    pub prices: PriceTable,
    /// Host variables the process inherits on top of the base allowlist.
    pub env_inherit: Vec<String>,
    /// Variables set explicitly on every process of the instance, `--version`
    /// included. Not for secrets.
    pub env_set: BTreeMap<String, String>,
    /// Where the API key lives, when the instance uses one (`CODEX_API_KEY`).
    pub credential: CredentialRef,
    /// Models `catalog()` lists besides the default one (Codex's own `model/list`
    /// needs a process and a login).
    pub models: Vec<String>,
}

impl std::fmt::Debug for CodexConfig {
    /// The instance's explicit environment may hold an API key an operator put there:
    /// only the NAMES and the length of each value are printed, never a value.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CodexConfig")
            .field("instance_id", &self.instance_id)
            .field("program", &self.program)
            .field("codex_home", &self.codex_home)
            .field("default_model", &self.default_model)
            .field("context_window", &self.context_window)
            .field("cost_basis", &self.cost_basis)
            .field("prices", &self.prices)
            .field("env_inherit", &self.env_inherit)
            .field("env_set", &crate::agent::spec::redacted_map(&self.env_set))
            .field("credential", &self.credential)
            .field("models", &self.models)
            .finish()
    }
}

impl CodexConfig {
    /// A configuration with the defaults: `codex` on `PATH`, the machine's Codex
    /// home (else one under the user's data directory named after the instance),
    /// cost unknown.
    pub fn new(instance_id: impl Into<String>) -> Self {
        let instance_id = instance_id.into();
        Self {
            codex_home: shared_codex_home().unwrap_or_else(|| default_codex_home(&instance_id)),
            instance_id,
            program: PathBuf::from("codex"),
            default_model: None,
            context_window: None,
            cost_basis: CostBasis::Unknown,
            prices: PriceTable::new(),
            env_inherit: Vec::new(),
            env_set: BTreeMap::new(),
            credential: CredentialRef::None,
            models: Vec::new(),
        }
    }

    fn effective_cost_basis(&self, model: Option<&str>) -> CostBasis {
        match self.cost_basis {
            CostBasis::Free => CostBasis::Free,
            CostBasis::Priced => {
                if model.is_some_and(|model| self.prices.get(model).is_some()) {
                    CostBasis::Priced
                } else {
                    CostBasis::Unknown
                }
            },
            _ => CostBasis::Unknown,
        }
    }
}

/// `<user data dir>/nexus/codex/<instance>`, or under the temp dir without a data dir.
pub fn default_codex_home(instance_id: &str) -> PathBuf {
    dirs::data_local_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("nexus")
        .join("codex")
        .join(instance_id)
}

/// The machine's own Codex home: `$CODEX_HOME` when set, else `~/.codex`. One login
/// for the machine, so a Codex already connected there is connected for every
/// instance (a per-instance home would hold its own copy of a rotating OAuth token).
pub fn shared_codex_home() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os(CODEX_HOME_ENV).filter(|p| !p.is_empty()) {
        return Some(PathBuf::from(path));
    }
    dirs::home_dir().map(|home| home.join(".codex"))
}

/// A numeric `major.minor.patch`, pre-release suffix ignored.
fn parse_version(text: &str) -> Option<(u64, u64, u64)> {
    text.split_whitespace().find_map(|word| {
        let core = word.trim_start_matches('v').split(['-', '+']).next()?;
        let mut parts = core.split('.');
        let major = parts.next()?.parse().ok()?;
        let minor = parts.next()?.parse().ok()?;
        let patch = parts.next()?.parse().ok()?;
        parts.next().is_none().then_some((major, minor, patch))
    })
}

/// `serde_json::to_value` of a wire type (plain structs of strings, options and unit
/// enums: it always serialises).
fn to_value<T: serde::Serialize>(value: &T) -> Value {
    serde_json::to_value(value).unwrap_or(Value::Null)
}

fn quote_for_shell(path: &Path) -> String {
    let text = path.display().to_string();
    if text
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '_' | '-' | '.' | ':'))
    {
        text
    } else {
        format!("'{}'", text.replace('\'', "'\\''"))
    }
}

/// Capability facts are an inventory; picker visibility is a separate concern.
#[derive(Default)]
struct ModelCatalog {
    models: Vec<ModelInfo>,
    visible_ids: BTreeSet<String>,
}

/// The Codex provider: one instance of `codex app-server`, one process per session.
pub struct CodexProvider {
    config: Arc<CodexConfig>,
    resolver: Arc<dyn CredentialResolver>,
    /// Latest model catalogue declarations; empty/failed refresh clears stale evidence.
    models: Mutex<Vec<ModelInfo>>,
}

impl std::fmt::Debug for CodexProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CodexProvider")
            .field("instance_id", &self.config.instance_id)
            .finish_non_exhaustive()
    }
}

impl CodexProvider {
    /// A provider that reads `env:` credentials from the process environment.
    pub fn new(config: CodexConfig) -> Self {
        Self::with_resolver(config, Arc::new(EnvCredentialResolver))
    }

    /// A provider that asks `resolver` for its credential, per `open`.
    pub fn with_resolver(config: CodexConfig, resolver: Arc<dyn CredentialResolver>) -> Self {
        Self {
            config: Arc::new(config),
            resolver,
            models: Mutex::new(Vec::new()),
        }
    }

    /// The configuration of the instance.
    pub fn config(&self) -> &CodexConfig {
        &self.config
    }

    /// What a human runs to log in: plain `codex login` when the instance shares the
    /// machine's home, else the same with `CODEX_HOME` pointed at the instance's.
    fn login_command(&self) -> String {
        if self.shares_machine_home() {
            return "codex login".to_owned();
        }
        format!(
            "{}={} codex login",
            CODEX_HOME_ENV,
            quote_for_shell(&self.config.codex_home)
        )
    }

    /// The dedicated `HOME` of the instance (decision A33): Codex keeps its state in
    /// `CODEX_HOME`, and nothing else of the host user's dotfiles or credentials is
    /// reachable through `HOME`.
    fn instance_home(&self) -> std::path::PathBuf {
        if self.shares_machine_home() {
            // Never a directory inside the user's own `~/.codex`.
            return default_codex_home(&self.config.instance_id).join("home");
        }
        self.config.codex_home.join("home")
    }

    /// Whether `codex_home` is the machine's own Codex home (shared login).
    fn shares_machine_home(&self) -> bool {
        shared_codex_home().is_some_and(|shared| shared == self.config.codex_home)
    }

    fn base_policy(&self, extra: &[String]) -> EnvPolicy {
        EnvPolicy::allowlist()
            .with_inherited(self.config.env_inherit.iter().cloned())
            .with_inherited(extra.iter().cloned())
            .with_home(self.instance_home())
    }

    /// The instance's explicit variables: its own, then `CODEX_HOME` (which nothing
    /// may override).
    fn instance_env(&self) -> Vec<(String, String)> {
        let mut env: Vec<(String, String)> = self
            .config
            .env_set
            .iter()
            .filter(|(name, _)| {
                name.as_str() != CODEX_HOME_ENV && name.as_str() != CODEX_API_KEY_ENV
            })
            .map(|(name, value)| (name.clone(), value.clone()))
            .collect();
        env.push((
            CODEX_HOME_ENV.to_owned(),
            self.config.codex_home.display().to_string(),
        ));
        env
    }

    /// Creates the instance's `CODEX_HOME` `0700` (and tightens an existing one).
    fn ensure_home(&self) -> Result<(), ProviderError> {
        let home = &self.config.codex_home;
        // The user's own home keeps its mode: only create it when missing.
        let made = if self.shares_machine_home() {
            std::fs::create_dir_all(home)
        } else {
            create_private_dir(home)
        };
        made.map_err(|error| {
            ProviderError::protocol(format!(
                "CODEX_HOME could not be created: {:?}",
                error.kind()
            ))
        })?;
        create_private_dir(&self.instance_home()).map_err(|error| {
            ProviderError::protocol(format!(
                "the instance HOME could not be created: {:?}",
                error.kind()
            ))
        })
    }

    /// Runs `codex --version` with the SAME environment the app-server is launched with (the
    /// caller builds it): a `codex` named by the session's PATH, not only the instance's, so
    /// the version check and the session cannot pick two binaries (review of eb325).
    async fn run_version(
        &self,
        program: std::path::PathBuf,
        env: Vec<(String, String)>,
        cwd: std::path::PathBuf,
    ) -> Result<String, ProviderError> {
        let launch = Launch {
            program,
            args: vec!["--version".to_owned()],
            env_policy: self.base_policy(&[]),
            env,
            // The SAME cwd the app-server runs in, so a relative PATH entry resolves the version
            // against the launch cwd too (review of 3db8122f).
            cwd,
        };
        let mut command = transport::command(&launch);
        command
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true);
        let output = match tokio::time::timeout(VERSION_TIMEOUT, command.output()).await {
            Ok(Ok(output)) => output,
            Ok(Err(error)) => return Err(transport::spawn_error(&error, &self.config.program)),
            Err(_) => {
                return Err(ProviderError::Timeout {
                    after_ms: u64::try_from(VERSION_TIMEOUT.as_millis()).unwrap_or(u64::MAX),
                });
            },
        };
        if !output.status.success() {
            return Err(ProviderError::ProcessExited {
                code: output.status.code(),
            });
        }
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
    }

    /// The installed version, refused when it is older than
    /// [`MIN_APP_SERVER_VERSION`] (`Unsupported { app_server }`, what `health()`
    /// answers too): `open` and `resume` must not start an `app-server` the wire
    /// types were never written for. Costs one `codex --version` per call, run with the
    /// caller's FINAL environment AND cwd (instance + session, same as the app-server) so it
    /// versions the same binary from the same place.
    async fn checked_version(
        &self,
        program: &std::path::Path,
        env: &[(String, String)],
        cwd: &std::path::Path,
    ) -> Result<String, ProviderError> {
        let output = self
            .run_version(program.to_path_buf(), env.to_vec(), cwd.to_path_buf())
            .await?;
        let found = parse_version(&output)
            .ok_or_else(|| ProviderError::protocol("`codex --version` printed no version"))?;
        let minimum = parse_version(MIN_APP_SERVER_VERSION).unwrap_or((0, 0, 0));
        if found < minimum {
            return Err(ProviderError::unsupported("app_server"));
        }
        Ok(format!("{}.{}.{}", found.0, found.1, found.2))
    }

    /// Whether somebody is logged in: a configured credential that resolves, an
    /// `auth.json` in `CODEX_HOME` (verified on 0.162.1 as the login's location), or
    /// `codex login status` saying so.
    async fn logged_in(&self) -> Result<bool, ProviderError> {
        match self
            .resolver
            .resolve(&self.config.instance_id, &self.config.credential)
            .await
        {
            Ok(Some(_)) => return Ok(true),
            Ok(None) => {},
            Err(ProviderError::CredentialsLocked) => return Err(ProviderError::CredentialsLocked),
            Err(_) => {},
        }
        if self.config.codex_home.join("auth.json").is_file() {
            return Ok(true);
        }
        // No file: ask Codex itself (`codex login status`, exit 0 = logged in).
        Ok(self.login_status().await)
    }

    /// `codex login status` against the instance's `CODEX_HOME`; any failure reads
    /// as "not logged in".
    async fn login_status(&self) -> bool {
        let launch = Launch {
            program: self.config.program.clone(),
            args: vec!["login".to_owned(), "status".to_owned()],
            env_policy: self.base_policy(&[]),
            env: self.instance_env(),
            cwd: std::env::current_dir().unwrap_or_else(|_| std::env::temp_dir()),
        };
        let mut command = transport::command(&launch);
        command
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true);
        matches!(
            tokio::time::timeout(VERSION_TIMEOUT, command.status()).await,
            Ok(Ok(status)) if status.success()
        )
    }

    /// Starts `codex app-server` (stdio, the default `--listen stdio://`) the way
    /// `open` does, sends `initialize` and reads the answer, then kills the process.
    /// No `initialized`, no thread, no model call, no credential in its environment:
    /// it only proves that the binary still speaks the protocol the adapter speaks
    /// (CODEX-163 — before this, `health()` only read `codex --version` and the login,
    /// so a binary that version-checked but would not answer the handshake showed as
    /// healthy while every `open` failed).
    ///
    /// The real `app-server` refuses a `CODEX_HOME` that does not exist (measured on
    /// 0.162.1: `Error: CODEX_HOME points to "…", but that path does not exist`), so
    /// the instance home is created first, as `open` would.
    async fn probe_app_server(&self) -> Result<(), ProviderError> {
        self.ensure_home()?;
        let launch = Launch {
            program: self.config.program.clone(),
            args: vec!["app-server".to_owned()],
            env_policy: self.base_policy(&[]),
            env: self.instance_env(),
            cwd: self.config.codex_home.clone(),
        };
        let (process, _inbound) = Process::spawn(&launch)?;
        let answer = process
            .request(
                "initialize",
                to_value(&InitializeParams::for_adapter()),
                PROBE_TIMEOUT,
            )
            .await;
        process.shutdown().await;
        serde_json::from_value::<InitializeResult>(answer?)
            .map(|_| ())
            .map_err(|_| ProviderError::protocol("malformed `initialize` result"))
    }

    /// Asks a short-lived `codex app-server` for every page, including hidden facts.
    /// Picker visibility is applied only by `catalog()`. No thread, no model call. The whole
    /// listing runs under [`LISTING_BUDGET`]; past it, it fails and `catalog()` keeps
    /// the configured names.
    async fn live_models(&self) -> Result<ModelCatalog, ProviderError> {
        tokio::time::timeout(LISTING_BUDGET, self.list_models())
            .await
            .map_err(|_| ProviderError::Timeout {
                after_ms: u64::try_from(LISTING_BUDGET.as_millis()).unwrap_or(u64::MAX),
            })?
    }

    async fn list_models(&self) -> Result<ModelCatalog, ProviderError> {
        // Before any process: a codex too old for `app-server` would start its TUI. The listing
        // has no session, so it versions the instance's own environment (as it launches); its
        // cwd is the server's (the home dir is created only just after).
        let cwd = std::env::current_dir().unwrap_or_else(|_| std::env::temp_dir());
        self.checked_version(&self.config.program, &self.instance_env(), &cwd)
            .await?;
        self.ensure_home()?;
        let launch = Launch {
            program: self.config.program.clone(),
            args: vec!["app-server".to_owned()],
            env_policy: self.base_policy(&[]),
            env: self.instance_env(),
            cwd: self.config.codex_home.clone(),
        };
        let (process, _inbound) = Process::spawn(&launch)?;
        let mut guard = ListingGuard::new(Arc::clone(&process));
        let listed = async {
            let init = process
                .request(
                    "initialize",
                    to_value(&InitializeParams::for_adapter()),
                    PROBE_TIMEOUT,
                )
                .await?;
            serde_json::from_value::<InitializeResult>(init)
                .map_err(|_| ProviderError::protocol("malformed `initialize` result"))?;
            process.notify("initialized", json!({})).await?;
            read_model_catalog(&process).await
        }
        .await;
        process.shutdown().await;
        guard.disarm();
        listed
    }

    async fn build(
        &self,
        mut spec: SessionSpec,
        resume: Option<String>,
    ) -> Result<Arc<dyn AgentSession>, ProviderError> {
        // Refusals that need nothing from the disk, the network or a process.
        spec.validate()?;
        let controls = SessionControls::from_spec(&spec)?;
        if spec.max_turns.is_some()
            || spec.limits.max_tokens.is_some()
            || spec.limits.max_cost_usd.is_some()
            || spec.limits.max_tool_iterations.is_some()
        {
            return Err(ProviderError::unsupported("limits"));
        }
        let mcp = mcp_launch(&spec.mcp_servers)?;
        for name in spec.env.set.keys() {
            if name == CODEX_HOME_ENV || name == CODEX_API_KEY_ENV {
                return Err(ProviderError::invalid(
                    "SessionSpec::env must not set CODEX_HOME or CODEX_API_KEY",
                ));
            }
        }
        // The roots must be EFFECTIVE before a process or a sandbox description exists
        // (MESURED 04/12/2026, audit 401bf564): this installation's own project root is a
        // symlink (`backend` → the real tree), Codex was handed the alias, and a sandbox
        // policy that names an alias does not describe the paths a tool writes —
        // `thread/start` carries `cwd`, `turn/start` carries `writableRoots`, and the
        // filesystem answers with the resolved path. The person's authorized directory then
        // looked unwritable, and nothing said why.
        //
        // A working directory that cannot be resolved REFUSES the opening by name, whatever a
        // lexical reading would have guessed (a dangling alias must not become a grant the day
        // its target appears). An extra directory that cannot be kept is dropped and announced
        // through the `roots_resolved` notice: never silently granted, never silently ignored.
        let roots = crate::agent::roots::resolve(&spec.cwd, &spec.extra_dirs)
            .map_err(|problem| ProviderError::invalid(problem.to_string()))?;
        spec.cwd = roots.cwd.clone();
        spec.extra_dirs = roots.extra_dirs.clone();
        // The version check runs with a CLOSED, minimal context so it sees the SAME PATH/cwd as
        // the app-server — instance vars plus the session's own — but NEVER the MCP env (which
        // carries generated credentials) and NEVER the API secret (added below). `codex
        // --version` must not receive a token (review of 365dfad5).
        let (version_env, mut env) =
            split_launch_env(&self.instance_env(), &spec.env.set, &mcp.env);
        // FREEZE the harness binary once from instance+session env/cwd, BEFORE the version check,
        // so `--version` and the `app-server` run the SAME program. MCP PATH is server-scoped
        // below: it must choose neither the harness nor its env-based interpreter.
        let program = resolve_program(
            &self.config.program,
            &self.base_policy(&[]),
            &version_env,
            &spec.cwd,
        );
        let version = self
            .checked_version(&program, &version_env, &spec.cwd)
            .await?;
        if controls.disable_native_subagents
            && parse_version(&version) < parse_version(MIN_NATIVE_SUBAGENT_CONTROL_VERSION)
        {
            return Err(ProviderError::unsupported("disable_native_subagents"));
        }
        let model = spec
            .model
            .clone()
            .or_else(|| self.config.default_model.clone());
        let secret = self
            .resolver
            .resolve(&self.config.instance_id, &self.config.credential)
            .await?;
        self.ensure_home()?;
        if let Some(secret) = &secret {
            env.push((CODEX_API_KEY_ENV.to_owned(), secret.expose().to_owned()));
        }
        let mut args = Vec::new();
        if controls.disable_native_subagents {
            // Both branches were measured on 0.174.0: agents.enabled holds V1,
            // disable_native_tools holds V2/V3 even when model metadata enables
            // that runtime independently of the old feature booleans. MCP is untouched.
            for override_ in [
                "agents.enabled=false",
                "features.multi_agent_v2.disable_native_tools=true",
            ] {
                args.push("-c".to_owned());
                args.push(override_.to_owned());
            }
        }
        for override_ in &mcp.overrides {
            args.push("-c".to_owned());
            args.push(override_.clone());
        }
        args.push("app-server".to_owned());
        let launch = Launch {
            // The SAME frozen program the version check ran, not `config.program` re-resolved
            // under the credential-bearing app env.
            program,
            args,
            env_policy: self.base_policy(&spec.env.inherit),
            env,
            cwd: spec.cwd.clone(),
        };
        let (process, inbound) = Process::spawn(&launch)?;
        let resuming = resume.is_some();
        match self
            .handshake(
                &process,
                &spec,
                model.clone(),
                resume,
                mcp.thread_config,
                controls.read_only,
            )
            .await
        {
            Ok(thread) => {
                let (approval, sandbox) =
                    session::policy_axes_with_read_only(spec.policy.mode, controls.read_only);
                let effective_model = thread.model.clone().or_else(|| model.clone());
                // The frozen snapshot comes first: the hook notice below reads which
                // points this provider serves, so it cannot be built before it. The
                // catalogue refinement of `images` happens after the read, below.
                let mut capabilities = self.capabilities(effective_model.as_deref());
                capabilities.images = false;
                capabilities.images_source = ImageSupportSource::Unknown;
                let mut initial_events = Vec::new();
                // Said once, at the opening: an alias was resolved, or an extra directory the
                // host asked for is not part of this session (see `agent::roots`).
                if let Some(data) = roots.notice_data() {
                    initial_events.push(AgentEvent::ProviderNotice {
                        kind: "roots_resolved".to_owned(),
                        data,
                    });
                }
                if spec.hooks.is_some() {
                    initial_events.push(AgentEvent::ProviderNotice {
                        kind: "hooks_not_supported".to_owned(),
                        data: hooks_not_supported_data("codex", &capabilities, &HOOK_POINT_LIMITS),
                    });
                }
                // The hooks object is kept only if this provider serves one of its
                // points here: a table nobody calls would be dead weight.
                let hooks = spec.hooks.clone().filter(|_| {
                    crate::agent::HookPoint::ALL
                        .iter()
                        .any(|point| capabilities.serves_hook(*point))
                });
                // Claude Code's `SessionStart` (contract v7), once, before the first
                // turn: what it adds for the model waits for the first `turn/start`.
                let mut session_context = None;
                if let Some(hooks) = &hooks {
                    let source = if resuming { "resume" } else { "startup" };
                    let info = crate::agent::SessionStartInfo::new(source);
                    match tokio::time::timeout(session::HOOK_TIMEOUT, hooks.session_start(&info))
                        .await
                    {
                        Ok(reply) => {
                            if let Some(message) = reply.system_text() {
                                initial_events.push(AgentEvent::ProviderNotice {
                                    kind: "hook_system_message".to_owned(),
                                    data: json!({
                                        "provider": "codex",
                                        "hook": "session_start",
                                        "message": message,
                                    }),
                                });
                            }
                            session_context = reply.context_text().map(str::to_owned);
                        },
                        Err(_) => initial_events.push(AgentEvent::ProviderNotice {
                            kind: "hook_timeout".to_owned(),
                            data: json!({ "provider": "codex", "hook": "session_start" }),
                        }),
                    }
                }
                if !spec.policy.allow.is_empty() || !spec.policy.deny.is_empty() {
                    initial_events.push(AgentEvent::ProviderNotice {
                        kind: "policy_patterns_partial".to_owned(),
                        data: json!({ "applies_to": "approval requests" }),
                    });
                }
                initial_events.push(AgentEvent::SessionStarted {
                    provider_session_id: Some(thread.thread.id.clone()),
                    model: effective_model.clone(),
                    policy_mode: Some(spec.policy.mode),
                    native_mode: Some(format!(
                        "{}/{}",
                        serde_json::to_value(approval)
                            .ok()
                            .and_then(|v| v.as_str().map(str::to_owned))
                            .unwrap_or_default(),
                        serde_json::to_value(sandbox)
                            .ok()
                            .and_then(|v| v.as_str().map(str::to_owned))
                            .unwrap_or_default()
                    )),
                    tools: Vec::new(),
                    mcp_servers: spec
                        .mcp_servers
                        .keys()
                        .map(|name| McpServerStatus {
                            name: name.clone(),
                            status: "configured".to_owned(),
                        })
                        .collect(),
                    cwd: Some(spec.cwd.display().to_string()),
                });
                // Learn declarations on THIS connection before freezing the snapshot.
                // No model turn is sent; old/unresponsive servers leave images unknown.
                // The bounded request cannot keep an otherwise usable session opening forever.
                let models = read_model_catalog(&process)
                    .await
                    .unwrap_or_default()
                    .models;
                *self.models.lock().unwrap_or_else(PoisonError::into_inner) = models.clone();
                if let Some(images) = models
                    .iter()
                    .find(|info| Some(&info.id) == effective_model.as_ref())
                    .and_then(|info| info.supports_images)
                {
                    capabilities.images = images;
                    capabilities.images_source = ImageSupportSource::Catalog;
                }
                capabilities.reasoning_effort = models
                    .iter()
                    .find(|info| Some(&info.id) == effective_model.as_ref())
                    .and_then(|info| info.supported_efforts.as_ref())
                    .is_none_or(|efforts| !efforts.is_empty());
                let efforts = session::Efforts::new(
                    thread.reasoning_effort,
                    effective_model.clone(),
                    models.clone(),
                );
                let image_models = models
                    .into_iter()
                    .filter_map(|info| info.supports_images.map(|images| (info.id, images)))
                    .collect();
                let core = session::Core::start(
                    session::CoreParts {
                        capabilities,
                        image_models,
                        efforts,
                        process,
                        settings: Arc::clone(&self.config),
                        thread_id: thread.thread.id,
                        cwd: spec.cwd.display().to_string(),
                        extra_dirs: spec
                            .extra_dirs
                            .iter()
                            .map(|dir| dir.display().to_string())
                            .collect(),
                        limits: spec.limits,
                        ceiling: spec.policy_ceiling.clone(),
                        read_only: controls.read_only,
                        policy: spec.policy.clone(),
                        model: effective_model,
                        deltas: spec.deltas,
                        login_hint: Some(self.login_command()),
                        hooks,
                        session_context,
                        initial_events,
                    },
                    inbound,
                );
                Ok(Arc::new(CodexSession::new(core)))
            },
            Err(error) => {
                process.shutdown().await;
                Err(error)
            },
        }
    }

    async fn handshake(
        &self,
        process: &Arc<Process>,
        spec: &SessionSpec,
        model: Option<String>,
        resume: Option<String>,
        config: serde_json::Map<String, serde_json::Value>,
        read_only: bool,
    ) -> Result<ThreadResult, ProviderError> {
        let initialize = process
            .request(
                "initialize",
                to_value(&InitializeParams::for_adapter()),
                HANDSHAKE_TIMEOUT,
            )
            .await?;
        serde_json::from_value::<InitializeResult>(initialize)
            .map_err(|_| ProviderError::protocol("malformed `initialize` result"))?;
        process.notify("initialized", json!({})).await?;
        let (approval, sandbox) = session::policy_axes_with_read_only(spec.policy.mode, read_only);
        let cwd = spec.cwd.display().to_string();
        let config = (!config.is_empty()).then_some(config);
        let (method, params) = match resume {
            Some(thread_id) => (
                "thread/resume",
                to_value(&ThreadResumeParams {
                    thread_id,
                    cwd: Some(cwd),
                    model,
                    approval_policy: Some(approval),
                    sandbox: Some(sandbox),
                    config,
                    // The history is never read here, and a long one does not fit in a
                    // line (`wire::ThreadResumeParams::exclude_turns`).
                    exclude_turns: Some(true),
                }),
            ),
            None => {
                let (base, developer) = match &spec.system_prompt {
                    Some(prompt) if prompt.mode == SystemPromptMode::Append => {
                        (None, Some(prompt.text.clone()))
                    },
                    Some(prompt) => (Some(prompt.text.clone()), None),
                    None => (None, None),
                };
                (
                    "thread/start",
                    to_value(&ThreadStartParams {
                        cwd,
                        model,
                        approval_policy: approval,
                        sandbox,
                        config,
                        base_instructions: base,
                        developer_instructions: developer,
                    }),
                )
            },
        };
        let result = process.request(method, params, HANDSHAKE_TIMEOUT).await?;
        serde_json::from_value::<ThreadResult>(result)
            .map_err(|_| ProviderError::protocol(format!("malformed `{method}` result")))
    }
}

/// Kills the `app-server` of a model listing (and its descendants) when the listing is
/// dropped before its nominal end: the caller's timeout, or the budget. A `Process`
/// is not dropped by its owner alone (its reader task holds it), so the kill cannot
/// wait for `Child`'s own kill-on-drop. Disarmed once `shutdown` has run.
struct ListingGuard(Option<Arc<Process>>);

impl ListingGuard {
    fn new(process: Arc<Process>) -> Self {
        Self(Some(process))
    }

    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for ListingGuard {
    fn drop(&mut self) {
        let Some(process) = self.0.take() else {
            return;
        };
        // `shutdown` reads the process table asynchronously: it runs as a task of the
        // runtime that was driving the listing. With no runtime here (the listing was
        // dropped outside one), the same tree is killed synchronously: the reader task
        // may hold the `Process` for good, so `Child`'s kill-on-drop cannot be relied on.
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => {
                handle.spawn(async move { process.shutdown().await });
            },
            Err(_) => process.kill_tree_now(),
        }
    }
}

#[cfg(unix)]
fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    // A directory that already existed keeps its mode through `create`: tighten it.
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
}

#[cfg(not(unix))]
fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)
}

#[async_trait]
impl AgentProvider for CodexProvider {
    fn id(&self) -> &str {
        &self.config.instance_id
    }

    fn kind(&self) -> ProviderKind {
        ProviderKind::Codex
    }

    async fn health(&self) -> ProviderHealth {
        let cwd = std::env::current_dir().unwrap_or_else(|_| std::env::temp_dir());
        let output = match self
            .run_version(self.config.program.clone(), self.instance_env(), cwd)
            .await
        {
            Ok(output) => output,
            Err(error) => return ProviderHealth::unavailable(error),
        };
        let Some(found) = parse_version(&output) else {
            return ProviderHealth::unavailable(ProviderError::protocol(
                "`codex --version` printed no version",
            ));
        };
        let version = format!("{}.{}.{}", found.0, found.1, found.2);
        let minimum = parse_version(MIN_APP_SERVER_VERSION).unwrap_or((0, 0, 0));
        if found < minimum {
            let mut health = ProviderHealth::unavailable(ProviderError::unsupported("app_server"));
            health.version = Some(version.clone());
            health.detail = Some(format!(
                "codex {version} has no stable `app-server`: {MIN_APP_SERVER_VERSION} or later is needed; update codex"
            ));
            return health;
        }
        match self.logged_in().await {
            Ok(true) => match self.probe_app_server().await {
                Ok(()) => ProviderHealth::ok(Some(version)),
                Err(error) => {
                    let detail = format!(
                        "codex {version} did not answer the app-server handshake (`initialize`): {error}"
                    );
                    let mut health = ProviderHealth::unavailable(error);
                    health.version = Some(version);
                    health.detail = Some(detail);
                    health
                },
            },
            Ok(false) => {
                let mut health = ProviderHealth::unavailable(ProviderError::AuthRequired {
                    login_hint: Some(self.login_command()),
                });
                health.version = Some(version);
                health.detail =
                    Some("codex is not logged in; a human runs the login command".to_owned());
                health
            },
            Err(error) => {
                let mut health = ProviderHealth::unavailable(error);
                health.version = Some(version);
                health
            },
        }
    }

    async fn catalog(&self) -> Result<Vec<ModelInfo>, ProviderError> {
        // `model/list` (needs a process and a login, returns no context window) is the
        // MEASURED catalogue: when it answers a non-empty list it is the truth, and a
        // configured model absent from it is dropped (the server refuses it with a 400
        // `model_not_found`). A listing that fails or is empty (no binary, no login)
        // leaves the configured names alone: the catalogue never errors because of it.
        let live = self.live_models().await.unwrap_or_default();
        let live_ids: Vec<String> = live
            .models
            .iter()
            .filter(|info| live.visible_ids.contains(&info.id))
            .map(|info| info.id.clone())
            .collect();
        let ids = merge_catalog(
            self.config.default_model.as_deref(),
            &self.config.models,
            &live_ids,
        );
        *self.models.lock().unwrap_or_else(PoisonError::into_inner) = live.models.clone();
        Ok(ids
            .into_iter()
            .filter(|id| {
                !live.models.iter().any(|info| &info.id == id) || live.visible_ids.contains(id)
            })
            .map(|id| {
                let mut info = live
                    .models
                    .iter()
                    .find(|info| info.id == id)
                    .cloned()
                    .unwrap_or_else(|| ModelInfo::new(id.clone()));
                info.is_default = self.config.default_model.as_ref() == Some(&id);
                info.pricing = self.config.prices.get(&id).copied();
                info.context_window = self.config.context_window.map(|value| ContextWindow {
                    value,
                    source: ContextWindowSource::Configured,
                });
                info.supports_tools = Some(true);
                info.supports_thinking = Some(true);
                info
            })
            .collect())
    }

    fn capabilities(&self, model: Option<&str>) -> Capabilities {
        let model = model.or(self.config.default_model.as_deref());
        let mut capabilities = Capabilities::none();
        capabilities.interactive_permissions = true;
        capabilities.permission_scopes = vec![
            PermissionScope::Once,
            PermissionScope::Session,
            PermissionScope::Always,
        ];
        capabilities.sandbox = SandboxLevel::Workspace;
        capabilities.secret_isolation = true;
        capabilities.per_session_mcp = true;
        capabilities.subagents = SubagentSupport::SeparateThread;
        capabilities.compaction_signal = true;
        capabilities.thinking = true;
        capabilities.tools = true;
        if let Some(images) = model.and_then(|model| {
            self.models
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .iter()
                .find(|info| info.id == model)
                .and_then(|info| info.supports_images)
        }) {
            capabilities.images = images;
            capabilities.images_source = ImageSupportSource::Catalog;
        }
        capabilities.set_model_live = true;
        // The tool/compaction loop stays `hooks: none` (`item/started` is an
        // announcement nothing answers), but the adapter composes `thread/start`,
        // `turn/start` and the permission asks itself: the lifecycle points served
        // there are declared, one by one (contract v11, `HookPoint`).
        capabilities.hook_points = Some(HookPoints {
            session_start: true,
            user_prompt_submit: true,
            before_stop: false,
            before_subagent_stop: false,
            notification: true,
        });
        // `turn/start.effort` (contract v13): `set_reasoning_effort` moves it between two
        // turns, unless `model/list` said the model has none. `before_turn` is still never
        // asked: a `TurnDirective` does not reach this provider.
        capabilities.reasoning_effort = model.is_none_or(|model| {
            self.models
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .iter()
                .find(|info| info.id == model)
                .and_then(|info| info.supported_efforts.as_ref())
                .is_none_or(|efforts| !efforts.is_empty())
        });
        capabilities.resume = true;
        capabilities.context_window = self.config.context_window.map(|value| ContextWindow {
            value,
            source: ContextWindowSource::Configured,
        });
        capabilities.cost = self.config.effective_cost_basis(model);
        capabilities
    }

    async fn open(&self, spec: SessionSpec) -> Result<Arc<dyn AgentSession>, ProviderError> {
        self.build(spec, None).await
    }

    async fn resume(
        &self,
        spec: SessionSpec,
        token: ResumeToken,
    ) -> Result<Arc<dyn AgentSession>, ProviderError> {
        let data = token.expect_kind(ProviderKind::Codex)?;
        let thread_id = data
            .get("thread_id")
            .and_then(Value::as_str)
            .filter(|id| {
                !id.is_empty()
                    && id.len() <= 128
                    && id
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | ':' | '.'))
            })
            .ok_or_else(|| ProviderError::invalid("the resume token carries no thread id"))?
            .to_owned();
        self.build(spec, Some(thread_id)).await
    }
}

// ---------------------------------------------------------------------------
// MCP servers → `-c` overrides
// ---------------------------------------------------------------------------

/// What the MCP servers of a session add to the launch.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct McpLaunch {
    /// `key=value` arguments of `-c`, no secret in any of them.
    pub overrides: Vec<String>,
    /// Variables to set in the process environment (the secrets), by name.
    pub env: BTreeMap<String, String>,
    /// Server-scoped PATH overrides, sent through the thread RPC, never argv.
    ///
    /// Keys must be dotted leaves: a partial nested `mcp_servers` table replaces
    /// the CLI transport config rather than merging it (measured on 0.162.1).
    pub thread_config: serde_json::Map<String, serde_json::Value>,
}

fn toml_string(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => out.push_str(&format!("\\u{:04X}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn toml_array(items: &[String]) -> String {
    let inner: Vec<String> = items.iter().map(|item| toml_string(item)).collect();
    format!("[{}]", inner.join(","))
}

/// Puts a generated credential variable in `launch.env`, for `server` only.
///
/// Variable names are derived from server names by folding every character that
/// is not alphanumeric to `_` and upper-casing (`a-b`, `a_b` and `A_B` all give
/// `A_B`): two servers landing on one variable would be sent each other's secret,
/// so the second one is refused (`invalid_request`, nothing echoed), as is a
/// variable that a stdio server already sets itself.
fn claim_generated_variable(
    launch: &mut McpLaunch,
    owners: &mut BTreeMap<String, String>,
    variable: String,
    server: &str,
    value: &str,
) -> Result<(), ProviderError> {
    let taken = match owners.get(&variable) {
        Some(owner) => owner != server,
        None => launch.env.contains_key(&variable),
    };
    if taken {
        return Err(ProviderError::invalid(
            "two MCP servers map to the same credential variable name: rename one",
        ));
    }
    owners.insert(variable.clone(), server.to_owned());
    launch.env.insert(variable, value.to_owned());
    Ok(())
}

fn env_name(parts: &[&str]) -> String {
    parts
        .join("_")
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_uppercase()
            } else {
                '_'
            }
        })
        .collect()
}

type LaunchEnvironment = Vec<(String, String)>;

/// Splits the launch environment of a session (HOST-TOOLCHAIN secret boundary, review of
/// 365dfad5): the VERSION preflight gets a CLOSED minimal context — instance vars plus the
/// session's own — so it sees the SAME PATH/cwd as the app-server but NEVER the MCP env's
/// generated credentials. The APP-SERVER gets that PLUS the MCP credential env (and, later,
/// the API secret). MCP PATH is server-scoped by `mcp_launch`, not added here: an env-based
/// harness interpreter must not change after its preflight. A token must never reach
/// `codex --version`.
fn split_launch_env(
    instance: &[(String, String)],
    session: &std::collections::BTreeMap<String, String>,
    mcp_env: &std::collections::BTreeMap<String, String>,
) -> (LaunchEnvironment, LaunchEnvironment) {
    let mut version = instance.to_vec();
    version.extend(session.iter().map(|(n, v)| (n.clone(), v.clone())));
    let mut app = version.clone();
    app.extend(mcp_env.iter().map(|(n, v)| (n.clone(), v.clone())));
    (version, app)
}

/// Resolves the codex binary ONCE from `env` + `cwd`, so `--version` and the `app-server` run the
/// SAME program — the MCP env (which may set `PATH`) must not choose a different harness binary
/// (review of 094da84e). An explicit `config.program` (with a separator) is used as-is.
fn resolve_program(
    config_program: &std::path::Path,
    policy: &EnvPolicy,
    env: &[(String, String)],
    cwd: &std::path::Path,
) -> std::path::PathBuf {
    let context = crate::transport::spawn::LaunchContext::from_env(env.iter().map(|(n, v)| (n, v)))
        .with_cwd(cwd.to_path_buf());
    context.resolve_program(config_program.as_os_str(), policy)
}

/// Builds the `-c` overrides and the secret environment of the MCP servers.
///
/// Refuses (`invalid_request`, nothing echoed): a server name that is not
/// `[A-Za-z0-9_-]`, an `args` entry or a URL that looks like a credential, a URL
/// with user-info, a header name that is not a token, two stdio servers giving the
/// same credential variable different values. PATH is scoped independently to each
/// stdio server through the thread config, not the harness environment. A legacy
/// SSE server is `Unsupported { mcp_sse }`.
pub fn mcp_launch(servers: &BTreeMap<String, McpServerSpec>) -> Result<McpLaunch, ProviderError> {
    let bad = |detail: &str| Err(ProviderError::invalid(detail));
    let mut launch = McpLaunch::default();
    // Generated variable -> the server it belongs to.
    let mut owners: BTreeMap<String, String> = BTreeMap::new();
    for (name, server) in servers {
        if name.is_empty()
            || !name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
        {
            return bad("an MCP server name is made of [A-Za-z0-9_-]");
        }
        let key = |field: &str| format!("mcp_servers.{name}.{field}");
        match server {
            McpServerSpec::Stdio { command, args, env } => {
                if command.is_empty() {
                    return bad("an MCP server needs a command");
                }
                if args.iter().any(|arg| redact(arg) != *arg) {
                    return bad(
                        "an MCP server argument looks like a credential (or is too long): pass secrets in the environment",
                    );
                }
                launch
                    .overrides
                    .push(format!("{}={}", key("command"), toml_string(command)));
                if !args.is_empty() {
                    launch
                        .overrides
                        .push(format!("{}={}", key("args"), toml_array(args)));
                }
                if !env.is_empty() {
                    for name in env.keys() {
                        if name.is_empty()
                            || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
                        {
                            return bad("an MCP environment variable name is made of [A-Za-z0-9_]");
                        }
                    }
                    for (variable, value) in env {
                        if crate::transport::spawn::is_path_var(variable) {
                            launch
                                .thread_config
                                .insert(key("env.PATH"), serde_json::Value::String(value.clone()));
                            continue;
                        }
                        if owners.contains_key(variable) {
                            return bad(
                                "an MCP environment variable collides with a generated one",
                            );
                        }
                        match launch.env.get(variable) {
                            Some(existing) if existing != value => {
                                return bad("two MCP servers give one variable different values");
                            },
                            _ => {
                                launch.env.insert(variable.clone(), value.clone());
                            },
                        }
                    }
                    let names: Vec<String> = env
                        .keys()
                        .filter(|name| !crate::transport::spawn::is_path_var(name))
                        .cloned()
                        .collect();
                    if !names.is_empty() {
                        launch.overrides.push(format!(
                            "{}={}",
                            key("env_vars"),
                            toml_array(&names)
                        ));
                    }
                }
            },
            McpServerSpec::Http { url, headers } => {
                if redact(url) != *url || url.contains('@') {
                    return bad("an MCP URL must carry no credential: use a header");
                }
                launch
                    .overrides
                    .push(format!("{}={}", key("url"), toml_string(url)));
                for (index, (header, value)) in headers.iter().enumerate() {
                    if header.is_empty()
                        || !header
                            .chars()
                            .all(|c| c.is_ascii_alphanumeric() || c == '-')
                    {
                        return bad("an MCP header name is made of [A-Za-z0-9-]");
                    }
                    let bearer = header
                        .eq_ignore_ascii_case("authorization")
                        .then(|| {
                            value
                                .strip_prefix("Bearer ")
                                .or_else(|| value.strip_prefix("bearer "))
                        })
                        .flatten();
                    if let Some(token) = bearer {
                        let variable = env_name(&["NEXUS_MCP", name, "BEARER"]);
                        launch.overrides.push(format!(
                            "{}={}",
                            key("bearer_token_env_var"),
                            toml_string(&variable)
                        ));
                        claim_generated_variable(&mut launch, &mut owners, variable, name, token)?;
                    } else {
                        let variable = env_name(&["NEXUS_MCP", name, "HEADER", &index.to_string()]);
                        launch.overrides.push(format!(
                            "{}={}",
                            key(&format!("env_http_headers.{header}")),
                            toml_string(&variable)
                        ));
                        claim_generated_variable(&mut launch, &mut owners, variable, name, value)?;
                    }
                }
            },
            McpServerSpec::Sse { .. } => return Err(ProviderError::unsupported("mcp_sse")),
            #[allow(unreachable_patterns)]
            _ => return Err(ProviderError::unsupported("mcp_transport")),
        }
    }
    Ok(launch)
}

/// The model ids `catalog()` lists: Codex's own `model/list` when it is trustworthy, else
/// the configuration.
///
/// "Trustworthy" means the listing overlaps what we declared: measured on 0.162.1 with a
/// ChatGPT account, `model/list` names the 8 models that account may use, and a model the
/// configuration declared but the list does not name (`gpt-6.2-astra`, refused with a 400
/// `model_not_found` at `turn/start`) is NOT served — offering it made every session fail.
///
/// A listing that shares NOTHING with the configuration is a different catalogue, not a
/// verdict on ours: an instance that runs on an API key sees the key's models, and dropping
/// what the operator configured would silently empty the menu. That case keeps the union.
fn merge_catalog(default_model: Option<&str>, models: &[String], live: &[String]) -> Vec<String> {
    let configured = default_model
        .map(str::to_owned)
        .into_iter()
        .chain(models.iter().cloned());
    let overlaps = live
        .iter()
        .any(|id| configured.clone().any(|declared| declared == *id));
    let mut ids: Vec<String> = if live.is_empty() || !overlaps {
        if !live.is_empty() && !overlaps {
            tracing::warn!(
                live = live.len(),
                declared = models.len(),
                "Codex's `model/list` shares no model with the configuration: treated as another catalogue, configuration kept"
            );
        }
        configured.chain(live.iter().cloned()).collect()
    } else {
        if let Some(default) = default_model.filter(|d| !live.iter().any(|m| m == d)) {
            tracing::warn!(
                model = default,
                "the default model is not in Codex's `model/list`: the server refuses it"
            );
        }
        for declared in models.iter().filter(|m| !live.contains(m)) {
            tracing::warn!(model = %declared, "a configured model is not in Codex's `model/list`: not offered");
        }
        live.to_vec()
    };
    ids.sort();
    ids.dedup();
    ids
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::HookSupport;

    /// HOOKS-PARITE: the notice names, per point, what the adapter does **not**
    /// serve — and lists the lifecycle points it does serve (the boundaries it
    /// composes itself). Dropping a point, or dressing the `item/started`
    /// announcement up as a tool hook, must fail here and in the conformance suite
    /// (`hors_tour`).
    #[test]
    fn the_hooks_notice_names_every_point_and_claims_none_honoured() {
        let provider = CodexProvider::new(CodexConfig::new("codex-test"));
        let caps: Capabilities = AgentProvider::capabilities(&provider, Some("gpt-fake"));
        assert_eq!(caps.hooks, HookSupport::None);
        let data = hooks_not_supported_data("codex", &caps, &HOOK_POINT_LIMITS);
        assert_eq!(data["provider"], "codex");
        let honoured: Vec<&str> = data["honored"]
            .as_array()
            .expect("honored")
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert_eq!(
            honoured,
            vec!["session_start", "user_prompt_submit", "notification"]
        );
        let points = data["points"].as_object().expect("points");
        assert_eq!(points.len(), 5);
        for point in HookPoint::ALL {
            assert_eq!(
                points.contains_key(point.as_str()),
                !honoured.contains(&point.as_str()),
                "{point:?}"
            );
        }
        assert_eq!(points["before_tool"], "announcement_only");
        assert_eq!(points["after_tool"], "no_mid_turn_injection");
        assert_eq!(points["before_compaction"], "no_instruction_channel");
        assert_eq!(points["before_stop"], "not_carried");
        assert_eq!(points["before_subagent_stop"], "not_carried");
    }

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|n| (*n).to_owned()).collect()
    }

    /// The VERSION is read from the environment the caller passes (instance + session) AND from
    /// its cwd: a `codex` named by a relative `bin` resolves against the cwd. An old helper is
    /// rejected as UNSUPPORTED (not `cli_not_found` — a genuine preflight, not an ENOENT), a
    /// supported one passes; the SAME PATH gives two verdicts under two cwds (review of 365dfad5).
    #[cfg(unix)]
    #[tokio::test]
    async fn checked_version_versions_the_passed_env_and_cwd_not_the_instance() {
        use std::os::unix::fs::PermissionsExt;
        let a = tempfile::tempdir().unwrap(); // old codex at A/codex (0.1.0)
        let b = tempfile::tempdir().unwrap(); // supported codex at B/bin/codex (0.200.0)
        std::fs::create_dir_all(b.path().join("bin")).unwrap();
        for (f, version) in [
            (a.path().join("codex"), "0.1.0"),
            (b.path().join("bin/codex"), "0.200.0"),
        ] {
            std::fs::write(&f, format!("#!/bin/sh\necho {version}\n")).unwrap();
            std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let mut config = CodexConfig::new("inst");
        config.program = "codex".into(); // bare -> resolved from the PASSED env PATH
        let provider = CodexProvider::new(config);
        let cwd = std::env::temp_dir();
        // Simple absolute PATH: old is rejected as UNSUPPORTED (not a spawn ENOENT).
        let old_env = vec![("PATH".to_string(), a.path().to_string_lossy().into_owned())];
        let err = provider
            .checked_version(&provider.config.program, &old_env, &cwd)
            .await
            .unwrap_err();
        assert_eq!(
            err.kind(),
            "unsupported",
            "an old codex is unsupported, not a missing CLI: {err:?}"
        );
        // A relative `bin` + cwd B: B/bin/codex (supported) wins.
        let rel_env = vec![(
            "PATH".to_string(),
            format!("bin:{}", a.path().to_string_lossy().into_owned()),
        )];
        assert!(
            provider
                .checked_version(&provider.config.program, &rel_env, b.path())
                .await
                .is_ok(),
            "cwd B resolves the relative bin -> B/bin/codex (supported)"
        );
        // The SAME PATH + cwd A: A/bin is absent, the absolute A/codex (old) is unsupported.
        let err = provider
            .checked_version(&provider.config.program, &rel_env, a.path())
            .await
            .unwrap_err();
        assert_eq!(
            err.kind(),
            "unsupported",
            "cwd A resolves the absolute A/codex (old): {err:?}"
        );
    }

    /// The VERSION preflight must NOT carry the MCP env's generated credentials, while the
    /// app-server must: a synthetic canary key (invented value, never a real secret) proves the
    /// split (review of 365dfad5).
    #[test]
    fn split_launch_env_keeps_mcp_credentials_out_of_the_version_env() {
        let instance = vec![("CODEX_HOME".to_string(), "/tmp/codex-home".to_string())];
        let mut session = std::collections::BTreeMap::new();
        session.insert("PATH".to_string(), "/session/bin".to_string());
        let mut mcp = std::collections::BTreeMap::new();
        mcp.insert("NEXUS_MCP_CANARY".to_string(), "invented-token".to_string());
        let (version, app) = split_launch_env(&instance, &session, &mcp);
        let has = |env: &[(String, String)]| env.iter().any(|(n, _)| n == "NEXUS_MCP_CANARY");
        assert!(
            !has(&version),
            "the version env must not carry the MCP credential"
        );
        assert!(has(&app), "the app-server env carries it");
        assert!(
            version
                .iter()
                .any(|(n, v)| n == "PATH" && v == "/session/bin"),
            "the session PATH is in the version env (same PATH as the app-server)"
        );
    }

    /// The PREFLIGHT CHILD PROCESS observes the closed minimal context: a shim `codex --version`
    /// dumps the NAMES of its environment variables, and a synthetic canary (invented, never a
    /// real secret) is ABSENT from the version env and PRESENT in the app env — observed in the
    /// child, not read from a private field (review of 9280d17c).
    #[cfg(unix)]
    #[tokio::test]
    async fn the_version_child_process_does_not_see_mcp_credentials() {
        use std::os::unix::fs::PermissionsExt;
        let shim = tempfile::tempdir().unwrap();
        let dumps = tempfile::tempdir().unwrap();
        let codex = shim.path().join("codex");
        std::fs::write(
            &codex,
            "#!/bin/sh\nenv | sed 's/=.*//' > \"$NEXUS_DUMP\" 2>/dev/null\necho 0.200.0\n",
        )
        .unwrap();
        std::fs::set_permissions(&codex, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut config = CodexConfig::new("inst");
        config.program = codex; // absolute shim -> run_version executes it directly
        let provider = CodexProvider::new(config);
        let instance = vec![("CODEX_HOME".to_string(), "/tmp/codex-home".to_string())];
        let mut session = std::collections::BTreeMap::new();
        session.insert("PATH".to_string(), "/usr/bin:/bin".to_string());
        let mut mcp = std::collections::BTreeMap::new();
        mcp.insert("NEXUS_MCP_CANARY".to_string(), "invented-token".to_string());
        let (version, app) = split_launch_env(&instance, &session, &mcp);
        let cwd = std::env::temp_dir();
        // Version env: the canary name must NOT reach `codex --version`.
        let version_dump = dumps.path().join("version");
        let mut version_env = version;
        version_env.push((
            "NEXUS_DUMP".to_string(),
            version_dump.to_string_lossy().into_owned(),
        ));
        let _ = provider
            .run_version(provider.config.program.clone(), version_env, cwd.clone())
            .await
            .unwrap();
        let version_names = std::fs::read_to_string(&version_dump).unwrap();
        assert!(
            !version_names.contains("NEXUS_MCP_CANARY"),
            "the version child must not see the MCP credential: {version_names:?}"
        );
        // App env: the canary name IS there (the app-server needs it).
        let app_dump = dumps.path().join("app");
        let mut app_env = app;
        app_env.push((
            "NEXUS_DUMP".to_string(),
            app_dump.to_string_lossy().into_owned(),
        ));
        let _ = provider
            .run_version(provider.config.program.clone(), app_env, cwd)
            .await
            .unwrap();
        let app_names = std::fs::read_to_string(&app_dump).unwrap();
        assert!(
            app_names.contains("NEXUS_MCP_CANARY"),
            "the app-server env carries the MCP credential: {app_names:?}"
        );
    }

    /// Measured: the server lists 8 models, the configuration declared `gpt-6.2-astra`
    /// (default) which it refuses; the live list is the truth.
    #[test]
    fn a_live_list_excludes_a_declared_model_the_server_does_not_know() {
        let live = names(&["gpt-6.1-terra", "gpt-6-astra"]);
        let declared = names(&["gpt-6.2-astra", "gpt-6-astra"]);
        let ids = merge_catalog(Some("gpt-6.2-astra"), &declared, &live);
        assert_eq!(ids, names(&["gpt-6-astra", "gpt-6.1-terra"]));
    }

    /// A live list that shares nothing with the configuration is another catalogue (an API
    /// key sees its key's models, not the account's), not a verdict on ours: dropping the
    /// configured models would empty the menu. The measured 0.162.1 list, on the other hand,
    /// does overlap — that is when it may exclude a declared model.
    #[test]
    fn a_live_list_that_shares_nothing_is_not_taken_as_a_verdict() {
        let live = names(&["api-key-model-1"]);
        let declared = names(&["gpt-6-astra"]);
        let ids = merge_catalog(Some("gpt-6-astra"), &declared, &live);
        assert_eq!(ids, names(&["api-key-model-1", "gpt-6-astra"]));
    }

    #[test]
    fn without_a_live_list_the_configuration_stays() {
        let declared = names(&["gpt-6-astra"]);
        let ids = merge_catalog(Some("gpt-6.2-astra"), &declared, &[]);
        assert_eq!(ids, names(&["gpt-6-astra", "gpt-6.2-astra"]));
    }

    #[test]
    fn the_debug_of_a_config_never_prints_an_environment_value() {
        let mut config = CodexConfig::new("codex-debug");
        config.env_set.insert(
            "SOME_API_KEY".to_owned(),
            "sk-live-0123456789abcdef".to_owned(),
        );
        let shown = format!("{config:?}");
        assert!(!shown.contains("sk-live-0123456789abcdef"), "{shown}");
        assert!(shown.contains("SOME_API_KEY"), "the name stays: {shown}");
    }

    /// Decision A33: Codex runs with a HOME of its own inside the instance's state.
    #[test]
    fn codex_runs_with_a_dedicated_home_inside_codex_home() {
        let mut config = CodexConfig::new("codex-home");
        config.codex_home = std::path::PathBuf::from("/srv/nexus/codex-state");
        let provider = CodexProvider::new(config);
        let policy = provider.base_policy(&[]);
        let command = crate::transport::spawn::isolated_command("codex", &policy);
        let home = command
            .as_std()
            .get_envs()
            .find(|(name, _)| *name == "HOME")
            .and_then(|(_, value)| value);
        assert_eq!(
            home,
            Some(std::ffi::OsStr::new("/srv/nexus/codex-state/home"))
        );
    }

    /// Sharing the machine's `~/.codex` never puts nexus's `HOME` inside it.
    #[test]
    fn a_shared_codex_home_keeps_the_instance_home_out_of_the_users_dotfiles() {
        let Some(shared) = shared_codex_home() else {
            return;
        };
        let mut config = CodexConfig::new("shared-home");
        config.codex_home = shared.clone();
        let provider = CodexProvider::new(config);
        assert!(provider.shares_machine_home());
        let home = provider.instance_home();
        assert!(!home.starts_with(&shared), "{home:?} is inside {shared:?}");
        assert_eq!(home, default_codex_home("shared-home").join("home"));
        assert_eq!(provider.login_command(), "codex login");

        let mut own = CodexConfig::new("own-home");
        own.codex_home = std::path::PathBuf::from("/srv/nexus/codex-state");
        let provider = CodexProvider::new(own);
        assert!(!provider.shares_machine_home());
        assert_eq!(
            provider.instance_home(),
            std::path::PathBuf::from("/srv/nexus/codex-state/home")
        );
        assert!(provider.login_command().starts_with("CODEX_HOME="));
    }

    #[test]
    fn versions_are_read_from_the_cli_banner() {
        assert_eq!(parse_version("codex-cli 0.38.0"), Some((0, 38, 0)));
        assert_eq!(
            parse_version("codex-cli 0.130.0-alpha.3"),
            Some((0, 130, 0))
        );
        assert_eq!(parse_version("0.160.0"), Some((0, 160, 0)));
        assert_eq!(parse_version("codex"), None);
        assert_eq!(parse_version("1.2"), None);
        assert!(parse_version("codex-cli 0.38.0") < parse_version(MIN_APP_SERVER_VERSION));
    }

    #[test]
    fn mcp_paths_are_scoped_per_server_not_added_to_the_harness_or_argv() {
        let path_name = if cfg!(windows) { "Path" } else { "PATH" };
        let servers = [
            ("one", "/server-one/bin"),
            ("two", "/server-two/bin"),
            ("empty", ""),
        ]
        .into_iter()
        .map(|(name, path)| {
            (
                name.to_owned(),
                McpServerSpec::Stdio {
                    command: "server-helper".to_owned(),
                    args: vec!["--stdio".to_owned()],
                    env: BTreeMap::from([
                        (path_name.to_owned(), path.to_owned()),
                        ("MCP_CANARY".to_owned(), "invented-token".to_owned()),
                    ]),
                },
            )
        })
        .collect();
        let launch = mcp_launch(&servers).unwrap();
        assert_eq!(
            launch.thread_config,
            serde_json::Map::from_iter([
                ("mcp_servers.one.env.PATH".into(), json!("/server-one/bin")),
                ("mcp_servers.two.env.PATH".into(), json!("/server-two/bin")),
                ("mcp_servers.empty.env.PATH".into(), json!("")),
            ]),
        );
        assert!(
            !launch
                .env
                .keys()
                .any(|name| crate::transport::spawn::is_path_var(name))
        );
        assert_eq!(launch.env["MCP_CANARY"], "invented-token");
        let argv = launch.overrides.join("\n");
        assert!(!argv.contains("/server-one/bin"));
        assert!(!argv.contains("/server-two/bin"));
        assert!(!argv.contains("invented-token"));
        for server in ["one", "two", "empty"] {
            assert!(argv.contains(&format!("mcp_servers.{server}.env_vars=[\"MCP_CANARY\"]")));
            assert!(argv.contains(&format!("mcp_servers.{server}.command=\"server-helper\"")));
        }
    }

    #[test]
    fn mcp_path_matching_uses_the_host_platform_case_rules() {
        let servers = BTreeMap::from([(
            "one".to_owned(),
            McpServerSpec::Stdio {
                command: "server-helper".to_owned(),
                args: Vec::new(),
                env: ["PATH", "Path", "pAtH", "path"]
                    .into_iter()
                    .map(|name| (name.to_owned(), "same-value".to_owned()))
                    .collect(),
            },
        )]);
        let launch = mcp_launch(&servers).unwrap();
        assert_eq!(launch.thread_config.len(), 1);
        assert_eq!(
            launch.thread_config["mcp_servers.one.env.PATH"],
            "same-value"
        );
        assert!(!launch.env.contains_key("PATH"));
        if cfg!(windows) {
            assert!(launch.env.is_empty());
            assert!(!launch.overrides.iter().any(|arg| arg.contains("env_vars")));
        } else {
            assert_eq!(launch.env.len(), 3);
            for name in ["Path", "pAtH", "path"] {
                assert_eq!(launch.env[name], "same-value");
            }
        }
    }

    #[test]
    fn mcp_secrets_stay_off_the_command_line() {
        let mut servers = BTreeMap::new();
        servers.insert(
            "po".to_owned(),
            McpServerSpec::Stdio {
                command: "/bin/po-mcp".to_owned(),
                args: vec!["--stdio".to_owned()],
                env: BTreeMap::from([("NEO4J_PASSWORD".to_owned(), "db-pass-value".to_owned())]),
            },
        );
        servers.insert(
            "remote".to_owned(),
            McpServerSpec::Http {
                url: "https://mcp.example/api".to_owned(),
                headers: BTreeMap::from([
                    (
                        "Authorization".to_owned(),
                        "Bearer tok-bearer-value".to_owned(),
                    ),
                    ("X-Tenant".to_owned(), "tenant-secret-value".to_owned()),
                ]),
            },
        );
        let launch = mcp_launch(&servers).unwrap();
        let argv = launch.overrides.join("\n");
        for secret in ["db-pass-value", "tok-bearer-value", "tenant-secret-value"] {
            assert!(!argv.contains(secret), "{secret} on argv");
            assert!(
                launch.env.values().any(|v| v == secret),
                "{secret} not in the env"
            );
        }
        assert!(argv.contains(r#"mcp_servers.po.env_vars=["NEO4J_PASSWORD"]"#));
        assert!(
            argv.contains(r#"mcp_servers.remote.bearer_token_env_var="NEXUS_MCP_REMOTE_BEARER""#)
        );
        assert!(argv.contains("mcp_servers.remote.env_http_headers.X-Tenant="));
    }

    fn bearer_server(token: &str) -> McpServerSpec {
        McpServerSpec::Http {
            url: "https://mcp.example/api".to_owned(),
            headers: BTreeMap::from([("Authorization".to_owned(), format!("Bearer {token}"))]),
        }
    }

    #[test]
    fn two_servers_whose_names_fold_to_one_variable_are_refused_not_merged() {
        // `a-b` and `a_b` (and `A_B`) would all be NEXUS_MCP_A_B_BEARER: one
        // server would be sent the other one's token.
        for (first, second) in [("a-b", "a_b"), ("a_b", "A_B"), ("x-y", "X-Y")] {
            let servers = BTreeMap::from([
                (first.to_owned(), bearer_server("token-one-value")),
                (second.to_owned(), bearer_server("token-two-value")),
            ]);
            let error = mcp_launch(&servers).unwrap_err();
            assert_eq!(error.kind(), "invalid_request", "{first} / {second}");
            assert!(!error.to_string().contains("token-"), "{error}");
        }
        // Distinct names keep distinct variables, each with its own token.
        let servers = BTreeMap::from([
            ("a-b".to_owned(), bearer_server("token-one-value")),
            ("a-c".to_owned(), bearer_server("token-two-value")),
        ]);
        let launch = mcp_launch(&servers).unwrap();
        assert_eq!(launch.env["NEXUS_MCP_A_B_BEARER"], "token-one-value");
        assert_eq!(launch.env["NEXUS_MCP_A_C_BEARER"], "token-two-value");
        // A stdio server cannot squat a generated variable either.
        let squat = BTreeMap::from([
            ("remote".to_owned(), bearer_server("token-one-value")),
            (
                "stdio".to_owned(),
                McpServerSpec::Stdio {
                    command: "x".to_owned(),
                    args: Vec::new(),
                    env: BTreeMap::from([(
                        "NEXUS_MCP_REMOTE_BEARER".to_owned(),
                        "other-value".to_owned(),
                    )]),
                },
            ),
        ]);
        assert_eq!(mcp_launch(&squat).unwrap_err().kind(), "invalid_request");
    }

    #[test]
    fn mcp_refusals_do_not_echo_what_was_refused() {
        let stdio = |args: Vec<&str>| {
            BTreeMap::from([(
                "s".to_owned(),
                McpServerSpec::Stdio {
                    command: "x".to_owned(),
                    args: args.into_iter().map(str::to_owned).collect(),
                    env: BTreeMap::new(),
                },
            )])
        };
        let error = mcp_launch(&stdio(vec!["--token=sk-leak-leak-leak-leak"])).unwrap_err();
        assert_eq!(error.kind(), "invalid_request");
        assert!(!error.to_string().contains("leak"));
        let url = BTreeMap::from([(
            "s".to_owned(),
            McpServerSpec::Http {
                url: "https://user:pw-leak-value@h/mcp".to_owned(),
                headers: BTreeMap::new(),
            },
        )]);
        assert_eq!(mcp_launch(&url).unwrap_err().kind(), "invalid_request");
        let sse = BTreeMap::from([(
            "s".to_owned(),
            McpServerSpec::Sse {
                url: "https://h/sse".to_owned(),
                headers: BTreeMap::new(),
            },
        )]);
        assert_eq!(
            mcp_launch(&sse).unwrap_err(),
            ProviderError::unsupported("mcp_sse")
        );
        let named = BTreeMap::from([("a.b".to_owned(), McpServerSpec::stdio("x"))]);
        assert_eq!(mcp_launch(&named).unwrap_err().kind(), "invalid_request");
    }

    #[test]
    fn toml_strings_escape_what_breaks_a_value() {
        assert_eq!(toml_string(r#"a"b\c"#), r#""a\"b\\c""#);
        assert_eq!(toml_string("l1\nl2"), r#""l1\nl2""#);
    }
}

/// The model ids of a `model/list` result: `data` (or `models`), each entry's `model`
/// or `id`. Hidden entries are left out. Anything else yields nothing.
#[cfg(test)]
fn parse_model_list(result: &Value) -> Vec<String> {
    let catalog = parse_model_metadata(result);
    catalog
        .models
        .into_iter()
        .filter(|info| catalog.visible_ids.contains(&info.id))
        .map(|info| info.id)
        .collect()
}

/// Read every page under ONE global budget. Hidden entries are facts about named
/// models, never a reason to disable their images or expose them in the picker.
async fn read_model_catalog(process: &Process) -> Result<ModelCatalog, ProviderError> {
    tokio::time::timeout(LISTING_BUDGET, async {
        let mut catalog = ModelCatalog::default();
        let mut cursor = None::<String>;
        let mut seen = BTreeSet::new();
        loop {
            let mut params = json!({"includeHidden": true});
            if let Some(cursor) = &cursor {
                params["cursor"] = json!(cursor);
            }
            let result = process
                .request("model/list", params, LISTING_BUDGET)
                .await?;
            let page = parse_model_metadata(&result);
            catalog.models.extend(page.models);
            catalog.visible_ids.extend(page.visible_ids);
            let next = result
                .get("nextCursor")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty());
            let Some(next) = next else {
                break;
            };
            if !seen.insert(next.to_owned()) || seen.len() >= 64 {
                return Err(ProviderError::protocol(
                    "model/list pagination did not terminate",
                ));
            }
            cursor = Some(next.to_owned());
        }
        Ok(catalog)
    })
    .await
    .map_err(|_| ProviderError::Timeout {
        after_ms: u64::try_from(LISTING_BUDGET.as_millis()).unwrap_or(u64::MAX),
    })?
}

/// Missing modalities are unknown, not a negative declaration or a vision test.
fn parse_model_metadata(result: &Value) -> ModelCatalog {
    let mut catalog = ModelCatalog::default();
    for entry in result
        .get("data")
        .or_else(|| result.get("models"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let Some(id) = entry
            .get("model")
            .or_else(|| entry.get("id"))
            .and_then(Value::as_str)
            .filter(|id| !id.trim().is_empty())
        else {
            continue;
        };
        let mut info = ModelInfo::new(id);
        info.display_name = entry
            .get("displayName")
            .and_then(Value::as_str)
            .map(str::to_owned);
        info.input_modalities = entry
            .get("inputModalities")
            .and_then(Value::as_array)
            .and_then(|items| {
                items
                    .iter()
                    .map(|item| item.as_str().map(str::to_owned))
                    .collect::<Option<Vec<_>>>()
            });
        info.supports_images = info
            .input_modalities
            .as_ref()
            .map(|items| items.iter().any(|item| item == "image"));
        // Absent: unknown. Listed and empty, or without any level of the contract: none.
        info.supported_efforts = entry
            .get("supportedReasoningEfforts")
            .and_then(Value::as_array)
            .map(|options| {
                let mut efforts: Vec<ReasoningEffort> = options
                    .iter()
                    .filter_map(|option| option.get("reasoningEffort")?.as_str())
                    .filter_map(ReasoningEffort::parse)
                    .collect();
                efforts.sort_unstable();
                efforts.dedup();
                efforts
            });
        info.default_effort = entry
            .get("defaultReasoningEffort")
            .and_then(Value::as_str)
            .and_then(ReasoningEffort::parse);
        if entry.get("hidden").and_then(Value::as_bool) != Some(true) {
            catalog.visible_ids.insert(info.id.clone());
        }
        catalog.models.push(info);
    }
    catalog
}

#[cfg(test)]
mod model_list_tests {
    use super::*;

    #[test]
    fn reads_the_efforts_and_keeps_unknown_apart_from_none() {
        use ReasoningEffort::{High, Low, Medium, Xhigh};
        let listed = parse_model_metadata(&json!({"data": [
            {"model": "a", "defaultReasoningEffort": "medium", "supportedReasoningEfforts": [
                {"reasoningEffort": "xhigh", "description": ""},
                {"reasoningEffort": "minimal", "description": ""},
                {"reasoningEffort": "low", "description": ""},
                {"reasoningEffort": "high", "description": ""}]},
            {"model": "none", "supportedReasoningEfforts": [], "defaultReasoningEffort": "none"},
            {"model": "unknown"},
        ]}))
        .models;
        assert_eq!(listed[0].supported_efforts, Some(vec![Low, High, Xhigh]));
        assert_eq!(listed[0].default_effort, Some(Medium));
        assert_eq!(listed[1].supported_efforts, Some(vec![]));
        assert_eq!(listed[1].default_effort, None);
        assert_eq!(listed[2].supported_efforts, None);
    }

    #[test]
    fn reads_model_then_id_and_skips_hidden() {
        let v = json!({"data":[{"model":"a"},{"id":"b"},{"model":"c","hidden":true},{"x":1}]});
        assert_eq!(parse_model_list(&v), vec!["a", "b"]);
        assert!(parse_model_list(&json!({"nope":1})).is_empty());
    }
}
