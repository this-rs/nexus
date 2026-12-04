//! Any agent that speaks the **Agent Client Protocol** (ACP) behind the agent
//! contract: [`AcpProvider`] is a generic ACP *client* (JSON-RPC 2.0, one JSON object
//! per line on the agent's stdio). The agent is whatever the instance's `command`
//! launches: `opencode acp`, a Gemini CLI configured for ACP, a test fake.
//!
//! Compiled with the cargo feature `provider-acp`. Decision A38 (replaces an opencode
//! HTTP adapter), A40-like cost (never `reported`).
//!
//! | File | Role |
//! |---|---|
//! | `mod.rs` | [`AcpProvider`], [`AcpConfig`], capabilities, `health`, `open` / `resume`, MCP servers of `session/new` |
//! | `wire.rs` | the JSON-RPC types and the `validate_kind` check the versioned schema is tested with |
//! | `transport.rs` | the process (single launcher), id correlation, killing the tree |
//! | `map.rs` | pure projection of `session/update` and requests onto `AgentEvent`s |
//! | `session.rs` | [`AcpSession`]: pump, routing, permissions, turn lifecycle |
//!
//! # What is **not** established
//!
//! No real agent (opencode, Gemini CLI) was ever run. Everything comes from the public
//! specification (`https://agentclientprotocol.com/protocol/`, protocol version 1, read
//! 2026-10-05) and from the provider review, and is exercised against `fake_acp`, a fake
//! executable replaying JSONL transcripts (`tests/transcripts/acp/<version>/`). Marked
//! **NOT VERIFIED** where they occur and listed in `schema/PROVENANCE.md`:
//!
//! - `usage_update` and the `usage` of a prompt result (unstable in the specification);
//! - `session/set_model` (unstable: not used);
//! - the mode ids an agent publishes (`ask`, `plan`, `acceptEdits`… are conventions);
//! - that `-32000` is what an agent answers `session/new` with when it needs
//!   `authenticate`;
//! - that `opencode acp` / a Gemini CLI start with the arguments an instance gives;
//! - that an agent honours the `env` / `headers` arrays of an MCP server as written;
//! - opencode's `server_tool` spelling of MCP tool titles (the `canonical` rule);
//! - the reconnection of a `session/load` against a real agent (history replay is
//!   drained and dropped, `provider_notice { history_replayed }`).
//!
//! # Capabilities (per what the agent really offers, contract §5)
//!
//! | Field | Value |
//! |---|---|
//! | `resume` | `agentCapabilities.loadSession` as learned by `health()` / the last `open`; `false` until learned |
//! | `images` | the connection's `promptCapabilities.image`, source `reported`; image content is sent as MIME type plus base64 (not a vision measurement) |
//! | `thinking` | `AcpConfig::thinking` (ACP has no flag for it), or a thought chunk already seen by this provider |
//! | `tools` | yes (the agent's own) |
//! | `per_session_mcp` | `AcpConfig::per_session_mcp` (default yes) unless the agent refused them once: `mcpServers` of `session/new` / `session/load`; an HTTP / SSE server needs `mcpCapabilities.http` / `.sse` (else `Unsupported { mcp_http / mcp_sse }`). A refusal (`openclaw acp`) is retried once without the servers, announced by `provider_notice { mcp_servers_refused }`, and learned. A session's own `per_session_mcp` is what ITS handshake did (servers kept or dropped), never flipped by a concurrent refusal |
//! | `interactive_permissions` | yes; scopes `once`, `always`; a request offers those it has an `allow_once` / `allow_always` option for |
//! | `hooks`, `subagents`, `compaction_signal`, `background_tasks`, `tool_cancel`, `native_question` | none: ACP carries none of them. For `hooks`, the residual limit of each point is named (`HOOK_POINT_LIMITS`, `docs/hooks-parity.md`): `tool_call` announces a call before it runs but answers nothing, and `session/request_permission` is a permission, not a hook |
//! | `sandbox` | `none`: information for the user, not a gate: `trust` opens, and is applied live when the agent publishes a matching mode |
//! | `secret_isolation` | yes: allowlisted environment, no secret on argv (an argument that looks like one is refused), MCP credentials only in the `session/new` JSON on the pipe |
//! | `context_window` | `AcpConfig::context_window` (`configured`), else `None`: never implicit |
//! | `set_model_live` | no (`session/set_model` is unstable): `Unsupported { set_model_live }`; `SessionSpec::model` is a label of `done.model` and of the price, announced by `provider_notice { model_not_applied }` |
//! | `cost` | from the configuration: `unknown` (default), `free`, `priced`; never `reported` (tokens only, when the agent gives them) |
//!
//! `set_policy_mode` is `session/set_mode` when the agent published modes and one
//! matches (`policy.native_mode` exactly, else the conventional ids of
//! [`map::neutral_of_mode`]), otherwise `Unsupported { set_policy_mode }`. The neutral
//! policy also applies locally to every permission request.
//!
//! # System prompt
//!
//! ACP has no system role: a `SessionSpec::system_prompt` is delivered as a leading
//! `text` content block of the FIRST `session/prompt` (`provider_notice
//! { system_prompt_as_prompt_prefix }` announces it), and lives in the agent's
//! conversation history from there on. `SystemPromptMode::Append` and `::Replace`
//! both deliver the text (no base prompt exists to append to). A resumed session
//! never carries it: `session/load` replays the first turn, which already holds
//! the prompt — resending it would duplicate the instructions mid-conversation
//! (`provider_notice { system_prompt_already_in_history }`).
//!
//! # Refused at opening
//!
//! `limits.max_*` and `max_turns` (`Unsupported { limits }`; `turn_timeout_ms` is
//! honoured), `extra_dirs` (`Unsupported { extra_dirs }`), `trust`
//! (`Unsupported { sandbox }`), a command whose argument looks like a credential
//! (`invalid_request`).
//!
//! # Authentication
//!
//! `authMethods` is read, never used: PO never runs `authenticate` nor a login. A
//! `session/new` refused with `-32000` is `AuthRequired { login_hint }`, the hint being
//! [`AcpConfig::login_hint`] or a sentence naming the published methods. `health()`
//! probes `session/new` only when `authMethods` is not empty (it creates, then drops,
//! one empty session of the agent).
//!
//! # Deviations from the written contract
//!
//! Listed in `docs/agent-contract.md` §5 (ACP paragraph).

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};

use crate::agent::{
    AgentEvent, AgentProvider, AgentSession, Capabilities, ContextWindow, ContextWindowSource,
    CostBasis, HookPoint, HookPointLimit, HookPoints, ImageSupportSource, McpServerSpec,
    McpServerStatus, ModelInfo, PermissionScope, ProviderError, ProviderHealth, ProviderKind,
    ResumeToken, SessionSpec, SystemPromptMode, hooks_not_supported_data, redact,
};
use crate::model::PriceTable;
use crate::transport::spawn::EnvPolicy;

pub mod map;
pub mod session;
pub mod transport;
pub mod wire;

pub use session::AcpSession;

/// The points of `SessionHooks` ACP cannot serve, and why
/// (`docs/hooks-parity.md`).
///
/// **Not served**: the tool/compaction loop. `session/update: tool_call` announces a
/// call (status `pending`, before it runs) and `tool_call_update` closes it, and
/// neither is answered: they can be observed, never blocked, never replaced, and
/// nothing can be injected before them. The one pre-execution gate is
/// `session/request_permission` — a **permission** the agent asks for the tools that
/// ask (allow/reject options only, decided by the session's policy), never the host's
/// hook table. ACP carries no compaction and no stop hook.
///
/// **Served** (the boundaries this adapter composes itself, `Capabilities::hook_points`):
/// `session_start` once at open, `user_prompt_submit` before `session/prompt`, and
/// `notification` when a call waits for a person.
pub const HOOK_POINT_LIMITS: [(HookPoint, HookPointLimit); 5] = [
    (HookPoint::BeforeTool, HookPointLimit::AnnouncementOnly),
    (HookPoint::AfterTool, HookPointLimit::NoMidTurnInjection),
    (HookPoint::BeforeCompaction, HookPointLimit::NotCarried),
    (HookPoint::BeforeStop, HookPointLimit::NotCarried),
    (HookPoint::BeforeSubagentStop, HookPointLimit::NotCarried),
];

use session::Shared;
use transport::{Inbound, Launch, Process};
use wire::{
    HttpMcpServer, InitializeParams, InitializeResult, LoadSessionParams, LoadSessionResult,
    McpServer, ModeState, NameValue, NewSessionParams, NewSessionResult, SetModeParams,
    StdioMcpServer,
};

/// Protocol version this adapter speaks (and the directory of the schema).
pub const SUPPORTED_PROTOCOL_VERSION: u32 = wire::PROTOCOL_VERSION;

/// Timeout of the handshake requests (`initialize`, `session/new`, `session/load`).
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);

/// Configuration of one ACP instance.
#[derive(Clone)]
pub struct AcpConfig {
    /// Identifier of the instance (registry key).
    pub instance_id: String,
    /// Program and arguments that start the agent (`["opencode", "acp"]`). No secret:
    /// an argument that looks like one is refused.
    pub command: Vec<String>,
    /// Host variables the process inherits on top of the base allowlist (names).
    pub env_inherit: Vec<String>,
    /// Variables set explicitly on every process of the instance. Not for secrets.
    pub env: BTreeMap<String, String>,
    /// Where `done.cost` comes from: `Unknown` (default), `Free` or `Priced`; anything
    /// else is read as `Unknown`.
    pub cost_basis: CostBasis,
    /// Prices by model, for `Priced`.
    pub prices: PriceTable,
    /// Model label of a session that names none.
    pub default_model: Option<String>,
    /// Models `catalog()` lists besides the default one.
    pub models: Vec<String>,
    /// The agent emits reasoning (`agent_thought_chunk`).
    pub thinking: bool,
    /// Context window of the agent's model, when the operator knows it.
    pub context_window: Option<u64>,
    /// What a human runs to log in to the agent (never run by PO).
    pub login_hint: Option<String>,
    /// The dedicated `HOME` of the instance (decision A33): the agent keeps its own
    /// configuration and login there, and cannot read the host user's. Created
    /// `0700` when the agent starts. A human logs in with
    /// `HOME=<this dir> <agent> login`.
    pub home: std::path::PathBuf,
    /// The agent takes MCP servers in `session/new` / `session/load` (default `true`).
    /// `false` for an agent known to refuse them (`openclaw acp`): `per_session_mcp`
    /// is then `false` and a session given a server is refused before anything starts
    /// (`Unsupported { per_session_mcp }`). An agent that refuses them although this
    /// says `true` is learned at its first refusal (see [`AcpProvider`]).
    pub per_session_mcp: bool,
}

impl std::fmt::Debug for AcpConfig {
    /// `env` is documented "not for secrets", but an operator can still put one
    /// there: only the NAMES and the length of each value are printed.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AcpConfig")
            .field("instance_id", &self.instance_id)
            .field("command", &self.command)
            .field("env_inherit", &self.env_inherit)
            .field("env", &crate::agent::spec::redacted_map(&self.env))
            .field("cost_basis", &self.cost_basis)
            .field("prices", &self.prices)
            .field("default_model", &self.default_model)
            .field("models", &self.models)
            .field("thinking", &self.thinking)
            .field("context_window", &self.context_window)
            .field("login_hint", &self.login_hint)
            .field("home", &self.home)
            .field("per_session_mcp", &self.per_session_mcp)
            .finish()
    }
}

/// `<user data dir>/nexus/acp/<instance>/home`, or under the temp dir without a data dir.
pub fn default_acp_home(instance_id: &str) -> std::path::PathBuf {
    dirs::data_local_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("nexus")
        .join("acp")
        .join(instance_id)
        .join("home")
}

impl AcpConfig {
    /// A configuration with the defaults: cost unknown, nothing inherited.
    pub fn new(instance_id: impl Into<String>, command: Vec<String>) -> Self {
        let instance_id = instance_id.into();
        Self {
            home: default_acp_home(&instance_id),
            instance_id,
            command,
            env_inherit: Vec::new(),
            env: BTreeMap::new(),
            cost_basis: CostBasis::Unknown,
            prices: PriceTable::new(),
            default_model: None,
            models: Vec::new(),
            thinking: false,
            context_window: None,
            login_hint: None,
            per_session_mcp: true,
        }
    }

    /// Refuses a configuration that cannot launch an agent safely: no program, an
    /// argument that looks like a secret (nothing of it is echoed), a bad variable name.
    pub fn validate(&self) -> Result<(), ProviderError> {
        if self
            .command
            .first()
            .is_none_or(|program| program.trim().is_empty())
        {
            return Err(ProviderError::invalid(
                "an ACP instance needs a command that starts with a program",
            ));
        }
        if self.command.iter().any(|part| redact(part) != *part) {
            return Err(ProviderError::invalid(
                "a command argument looks like a credential (or is too long): secrets never go on argv",
            ));
        }
        let bad_name = |name: &String| {
            name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        };
        if self.env_inherit.iter().any(bad_name) || self.env.keys().any(bad_name) {
            return Err(ProviderError::invalid(
                "an environment variable name is made of [A-Za-z0-9_]",
            ));
        }
        Ok(())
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

/// What `initialize` taught about the agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Learned {
    images: bool,
    load_session: bool,
    mcp_http: bool,
    mcp_sse: bool,
}

/// What a handshake gives a session.
struct Handshake {
    session_id: String,
    modes: Option<ModeState>,
    replayed: u64,
    /// The agent refused the session's MCP servers and the session was opened
    /// without them.
    mcp_dropped: bool,
}

/// The ACP provider: one instance of an ACP agent, one process per session.
///
/// An agent that answers `session/new` (or `session/load`) with a refusal of its
/// `mcpServers` ([`map::refuses_mcp_servers`]) is asked ONCE more without them: the
/// session opens without its servers, says so (`provider_notice { mcp_servers_refused }`,
/// the servers `refused` in `session_started`, `per_session_mcp: false` in its
/// capabilities: those of THIS session, a concurrent session that kept its servers still
/// says `true`), and THIS provider value keeps it learned: from then on
/// `per_session_mcp` is `false` and a session given a server is
/// `Unsupported { per_session_mcp }`. Learned in memory only: a new `AcpProvider` (a
/// restarted host, a rebuilt instance) starts from the configuration again; a host that
/// must remember it persists it itself (the session's capabilities say it).
pub struct AcpProvider {
    config: Arc<AcpConfig>,
    learned: Mutex<Option<Learned>>,
    /// The agent refused per-session MCP servers once. Shared by the sessions (one agent
    /// process each) of this provider value, in memory: not persisted.
    mcp_refused: AtomicBool,
    shared: Arc<Shared>,
}

impl std::fmt::Debug for AcpProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AcpProvider")
            .field("instance_id", &self.config.instance_id)
            .finish_non_exhaustive()
    }
}

impl AcpProvider {
    /// A provider for `config`. Nothing is started, nothing is validated yet:
    /// `health`, `open` and `resume` refuse an invalid configuration.
    pub fn new(config: AcpConfig) -> Self {
        Self {
            config: Arc::new(config),
            learned: Mutex::new(None),
            mcp_refused: AtomicBool::new(false),
            shared: Arc::new(Shared::default()),
        }
    }

    /// The configuration of the instance.
    pub fn config(&self) -> &AcpConfig {
        &self.config
    }

    /// The sessions of this instance carry MCP servers: configured so, and never
    /// refused by the agent.
    fn carries_mcp(&self) -> bool {
        self.config.per_session_mcp && !self.mcp_refused.load(Ordering::SeqCst)
    }

    fn learned(&self) -> Option<Learned> {
        *self.learned.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn learn(&self, init: &InitializeResult) {
        *self.learned.lock().unwrap_or_else(PoisonError::into_inner) = Some(Learned {
            images: init.agent_capabilities.prompt_capabilities.image,
            load_session: init.agent_capabilities.load_session,
            mcp_http: init.agent_capabilities.mcp_capabilities.http,
            mcp_sse: init.agent_capabilities.mcp_capabilities.sse,
        });
    }

    fn env_policy(&self, extra: &[String]) -> EnvPolicy {
        EnvPolicy::allowlist()
            .with_inherited(self.config.env_inherit.iter().cloned())
            .with_inherited(extra.iter().cloned())
            .with_home(&self.config.home)
    }

    fn launch(&self, spec: Option<&SessionSpec>, cwd: std::path::PathBuf) -> Launch {
        let mut env: Vec<(String, String)> = self
            .config
            .env
            .iter()
            .map(|(name, value)| (name.clone(), value.clone()))
            .collect();
        let mut extra = Vec::new();
        if let Some(spec) = spec {
            env.extend(spec.env.set.iter().map(|(n, v)| (n.clone(), v.clone())));
            extra.clone_from(&spec.env.inherit);
        }
        Launch {
            program: std::path::PathBuf::from(&self.config.command[0]),
            args: self.config.command[1..].to_vec(),
            env_policy: self.env_policy(&extra),
            env,
            cwd,
        }
    }

    fn login_hint(&self, init: Option<&InitializeResult>) -> Option<String> {
        if let Some(hint) = &self.config.login_hint {
            return Some(redact(hint));
        }
        let methods: Vec<&str> = init?
            .auth_methods
            .iter()
            .map(|method| method.id.as_str())
            .collect();
        (!methods.is_empty()).then(|| {
            redact(&format!(
                "log in to the agent with its own command (authentication methods: {})",
                methods.join(", ")
            ))
        })
    }

    /// Starts the agent and runs `initialize`.
    async fn connect(
        &self,
        launch: &Launch,
    ) -> Result<
        (
            Arc<Process>,
            tokio::sync::mpsc::UnboundedReceiver<Inbound>,
            InitializeResult,
        ),
        ProviderError,
    > {
        // The agent runs with a HOME of its own; it must exist before the process does.
        crate::transport::spawn::ensure_private_dir(&self.config.home).map_err(|error| {
            ProviderError::protocol(format!(
                "the instance HOME could not be created: {:?}",
                error.kind()
            ))
        })?;
        let (process, inbound) = Process::spawn(launch)?;
        let init = async {
            let value = process
                .request(
                    "initialize",
                    to_value(&InitializeParams::for_adapter()),
                    HANDSHAKE_TIMEOUT,
                )
                .await?;
            let init = serde_json::from_value::<InitializeResult>(value)
                .map_err(|_| ProviderError::protocol("malformed `initialize` result"))?;
            if init.protocol_version != SUPPORTED_PROTOCOL_VERSION {
                return Err(ProviderError::protocol(format!(
                    "the agent speaks ACP version {}, this client speaks {SUPPORTED_PROTOCOL_VERSION}",
                    init.protocol_version
                )));
            }
            Ok(init)
        }
        .await;
        match init {
            Ok(init) => {
                self.learn(&init);
                Ok((process, inbound, init))
            },
            Err(error) => {
                process.shutdown().await;
                Err(error)
            },
        }
    }

    async fn build(
        &self,
        spec: SessionSpec,
        resume: Option<String>,
    ) -> Result<Arc<dyn AgentSession>, ProviderError> {
        // Refusals that need nothing from the disk, the network or a process.
        self.config.validate()?;
        spec.validate()?;
        if spec.max_turns.is_some()
            || spec.limits.max_tokens.is_some()
            || spec.limits.max_cost_usd.is_some()
            || spec.limits.max_tool_iterations.is_some()
        {
            return Err(ProviderError::unsupported("limits"));
        }
        if !spec.extra_dirs.is_empty() {
            return Err(ProviderError::unsupported("extra_dirs"));
        }
        if !spec.mcp_servers.is_empty() && !self.carries_mcp() {
            return Err(ProviderError::unsupported("per_session_mcp"));
        }
        if resume.is_some() && self.learned().is_some_and(|learned| !learned.load_session) {
            return Err(ProviderError::unsupported("resume"));
        }
        let mcp = mcp_servers_wire(&spec.mcp_servers)?;
        if spec.env.set.keys().any(|name| {
            name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        }) {
            return Err(ProviderError::invalid(
                "an environment variable name is made of [A-Za-z0-9_]",
            ));
        }
        if !spec.cwd.is_dir() {
            return Err(ProviderError::invalid("cwd is not a directory"));
        }
        let launch = self.launch(Some(&spec), spec.cwd.clone());
        let (process, mut inbound, init) = self.connect(&launch).await?;
        match self
            .handshake(&process, &mut inbound, &init, &spec, &mcp, resume.clone())
            .await
        {
            Ok(handshake) => {
                let model = spec
                    .model
                    .clone()
                    .or_else(|| self.config.default_model.clone());
                // The frozen snapshot comes first: the hook notice below reads which
                // points this provider serves, so it cannot be built before it.
                let mut capabilities = self.capabilities(model.as_deref());
                // Freeze THIS connection's negotiation, not a concurrent open's reply.
                capabilities.images = init.agent_capabilities.prompt_capabilities.image;
                capabilities.images_source = ImageSupportSource::Reported;
                // Per session, not per instance: a concurrent opening refused by the agent
                // teaches the provider (`mcp_refused`) while this one already has its
                // servers. What THIS handshake did decides: servers given and kept → yes,
                // dropped → no; no server given → what the instance knows.
                capabilities.per_session_mcp = session_carries_mcp(
                    !spec.mcp_servers.is_empty(),
                    handshake.mcp_dropped,
                    capabilities.per_session_mcp,
                );
                let mut initial_events = Vec::new();
                // The session's `SystemPromptSpec` is delivered as a leading
                // text block of the FIRST `session/prompt` (ACP has no system
                // role). A resumed session already has that first turn in its
                // history (`session/load` replays it): resending would duplicate
                // the instructions, so the text is dropped with a notice.
                let pending_system_prompt = match (resume.as_deref(), &spec.system_prompt) {
                    (Some(_), Some(system_prompt)) => {
                        initial_events.push(AgentEvent::ProviderNotice {
                            kind: "system_prompt_already_in_history".to_owned(),
                            data: json!({
                                "detail": "ACP has no system role: the first turn of the resumed session carries the prompt, resending would duplicate it",
                                "mode": system_prompt_mode_label(system_prompt.mode),
                            }),
                        });
                        None
                    },
                    (None, Some(system_prompt)) => {
                        initial_events.push(AgentEvent::ProviderNotice {
                            kind: "system_prompt_as_prompt_prefix".to_owned(),
                            data: json!({
                                "detail": "ACP has no system role: the text is prepended as a leading content block of the first `session/prompt`",
                                "mode": system_prompt_mode_label(system_prompt.mode),
                            }),
                        });
                        Some(system_prompt.text.clone())
                    },
                    (_, None) => None,
                };
                if spec.hooks.is_some() {
                    initial_events.push(AgentEvent::ProviderNotice {
                        kind: "hooks_not_supported".to_owned(),
                        data: hooks_not_supported_data("acp", &capabilities, &HOOK_POINT_LIMITS),
                    });
                }
                // The hooks object is kept only if this provider serves one of its
                // points here: a table nobody calls would be dead weight.
                let hooks = spec.hooks.clone().filter(|_| {
                    HookPoint::ALL
                        .iter()
                        .any(|point| capabilities.serves_hook(*point))
                });
                // Claude Code's `SessionStart` (contract v7), once, before the first
                // turn: what it adds for the model opens the first `session/prompt`,
                // beside the system prompt's leading block.
                let mut pending_session_context = None;
                if let Some(hooks) = &hooks {
                    let source = if resume.is_some() {
                        "resume"
                    } else {
                        "startup"
                    };
                    let info = crate::agent::SessionStartInfo::new(source);
                    match tokio::time::timeout(session::HOOK_TIMEOUT, hooks.session_start(&info))
                        .await
                    {
                        Ok(reply) => {
                            if let Some(message) = reply.system_text() {
                                initial_events.push(AgentEvent::ProviderNotice {
                                    kind: "hook_system_message".to_owned(),
                                    data: json!({
                                        "provider": "acp",
                                        "hook": "session_start",
                                        "message": message,
                                    }),
                                });
                            }
                            pending_session_context = reply.context_text().map(str::to_owned);
                        },
                        Err(_) => initial_events.push(AgentEvent::ProviderNotice {
                            kind: "hook_timeout".to_owned(),
                            data: json!({ "provider": "acp", "hook": "session_start" }),
                        }),
                    }
                }
                if !spec.policy.allow.is_empty() || !spec.policy.deny.is_empty() {
                    initial_events.push(AgentEvent::ProviderNotice {
                        kind: "policy_patterns_partial".to_owned(),
                        data: json!({ "applies_to": "permission requests" }),
                    });
                }
                if spec.model.is_some() {
                    initial_events.push(AgentEvent::ProviderNotice {
                        kind: "model_not_applied".to_owned(),
                        data: json!({ "detail": "ACP gives no stable way to choose the model: the name is a label" }),
                    });
                }
                if handshake.mcp_dropped {
                    initial_events.push(AgentEvent::ProviderNotice {
                        kind: "mcp_servers_refused".to_owned(),
                        data: json!({
                            "servers": spec.mcp_servers.keys().collect::<Vec<_>>(),
                            "detail": "the agent refuses per-session MCP servers: the session was opened without them",
                        }),
                    });
                }
                if handshake.replayed > 0 {
                    initial_events.push(AgentEvent::ProviderNotice {
                        kind: "history_replayed".to_owned(),
                        data: json!({ "updates": handshake.replayed }),
                    });
                }
                initial_events.push(AgentEvent::SessionStarted {
                    provider_session_id: Some(handshake.session_id.clone()),
                    model: model.clone(),
                    policy_mode: Some(spec.policy.mode),
                    native_mode: handshake
                        .modes
                        .as_ref()
                        .map(|modes| modes.current_mode_id.clone()),
                    tools: Vec::new(),
                    mcp_servers: spec
                        .mcp_servers
                        .keys()
                        .map(|name| McpServerStatus {
                            name: name.clone(),
                            status: if handshake.mcp_dropped {
                                "refused"
                            } else {
                                "configured"
                            }
                            .to_owned(),
                        })
                        .collect(),
                    cwd: Some(spec.cwd.display().to_string()),
                });
                let core = session::Core::start(
                    session::CoreParts {
                        capabilities,
                        process,
                        settings: Arc::clone(&self.config),
                        session_id: handshake.session_id,
                        limits: spec.limits,
                        ceiling: spec.policy_ceiling.clone(),
                        policy: spec.policy.clone(),
                        model,
                        deltas: spec.deltas,
                        login_hint: self.login_hint(Some(&init)),
                        mcp_servers: if handshake.mcp_dropped {
                            Vec::new()
                        } else {
                            spec.mcp_servers.keys().cloned().collect()
                        },
                        modes: handshake.modes,
                        shared: Arc::clone(&self.shared),
                        hooks,
                        pending_session_context,
                        initial_events,
                        pending_system_prompt,
                    },
                    inbound,
                );
                Ok(Arc::new(AcpSession::new(core)))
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
        inbound: &mut tokio::sync::mpsc::UnboundedReceiver<Inbound>,
        init: &InitializeResult,
        spec: &SessionSpec,
        mcp: &[McpServer],
        resume: Option<String>,
    ) -> Result<Handshake, ProviderError> {
        let capabilities = &init.agent_capabilities;
        if resume.is_some() && !capabilities.load_session {
            return Err(ProviderError::unsupported("resume"));
        }
        for server in mcp {
            if let McpServer::Http(http) = server {
                let (allowed, name) = if http.r#type == "sse" {
                    (capabilities.mcp_capabilities.sse, "mcp_sse")
                } else {
                    (capabilities.mcp_capabilities.http, "mcp_http")
                };
                if !allowed {
                    return Err(ProviderError::unsupported(name));
                }
            }
        }
        let hint = self.login_hint(Some(init));
        let cwd = spec.cwd.display().to_string();
        let refine = |error: ProviderError| map::with_login_hint(error, hint.as_deref());
        let (session_id, modes, replayed, mcp_dropped) = match resume {
            Some(session_id) => {
                let (value, dropped) = self
                    .open_request(process, "session/load", mcp, |mcp_servers| {
                        to_value(&LoadSessionParams {
                            session_id: session_id.clone(),
                            cwd: cwd.clone(),
                            mcp_servers,
                        })
                    })
                    .await
                    .map_err(refine)?;
                let loaded = if value.is_null() {
                    LoadSessionResult::default()
                } else {
                    serde_json::from_value::<LoadSessionResult>(value)
                        .map_err(|_| ProviderError::protocol("malformed `session/load` result"))?
                };
                // The agent replays the history as `session/update`s before it
                // answers: they are not events of this session.
                let mut replayed = 0u64;
                while let Ok(message) = inbound.try_recv() {
                    if matches!(&message, Inbound::Notification { method, .. } if method == "session/update")
                    {
                        replayed += 1;
                    }
                }
                (session_id, loaded.modes, replayed, dropped)
            },
            None => {
                let (value, dropped) = self
                    .open_request(process, "session/new", mcp, |mcp_servers| {
                        to_value(&NewSessionParams {
                            cwd: cwd.clone(),
                            mcp_servers,
                        })
                    })
                    .await
                    .map_err(refine)?;
                let created = serde_json::from_value::<NewSessionResult>(value)
                    .map_err(|_| ProviderError::protocol("malformed `session/new` result"))?;
                (created.session_id, created.modes, 0, dropped)
            },
        };
        if let Some(native) = spec.policy.native_mode.as_deref()
            && let Some(state) = &modes
            && state.available_modes.iter().any(|mode| mode.id == native)
            && state.current_mode_id != native
        {
            process
                .request(
                    "session/set_mode",
                    to_value(&SetModeParams {
                        session_id: session_id.clone(),
                        mode_id: native.to_owned(),
                    }),
                    HANDSHAKE_TIMEOUT,
                )
                .await?;
        }
        Ok(Handshake {
            session_id,
            modes,
            replayed,
            mcp_dropped,
        })
    }

    /// `session/new` or `session/load` with the session's MCP servers. An agent that
    /// refuses them ([`map::refuses_mcp_servers`]) is asked once more without them;
    /// the refusal is learned. `true` beside the result: the servers were dropped.
    async fn open_request(
        &self,
        process: &Arc<Process>,
        method: &str,
        mcp: &[McpServer],
        params: impl Fn(Vec<McpServer>) -> Value,
    ) -> Result<(Value, bool), ProviderError> {
        match process
            .request_raw(method, params(mcp.to_vec()), HANDSHAKE_TIMEOUT)
            .await?
        {
            Ok(value) => Ok((value, false)),
            Err(error) if !mcp.is_empty() && map::refuses_mcp_servers(&error) => {
                self.mcp_refused.store(true, Ordering::SeqCst);
                let value = process
                    .request(method, params(Vec::new()), HANDSHAKE_TIMEOUT)
                    .await?;
                Ok((value, true))
            },
            Err(error) => Err(map::classify_rpc_error(&error)),
        }
    }
}

/// `per_session_mcp` of ONE session: what its handshake did, not the instance's state at
/// the time the session is built. A session given servers carries them unless the agent
/// refused them in this very handshake (`dropped`); a session given none says what the
/// instance knows (`instance`: configured and not learned refused). No `configured` term
/// for a session given servers: one is refused before anything starts when the instance
/// does not carry them (`Unsupported { per_session_mcp }` in `build`).
fn session_carries_mcp(given: bool, dropped: bool, instance: bool) -> bool {
    if given { !dropped } else { instance }
}

/// Human-readable value of a `SystemPromptMode` for a `provider_notice`'s `data`.
/// Append and Replace both deliver the text (ACP has no base prompt): the label is
/// kept so a reader knows what the SPEC asked for.
fn system_prompt_mode_label(mode: SystemPromptMode) -> &'static str {
    match mode {
        SystemPromptMode::Replace => "replace",
        SystemPromptMode::Append => "append",
    }
}

/// `serde_json::to_value` of a wire type (plain structs of strings, options and
/// booleans: it always serialises).
fn to_value<T: serde::Serialize>(value: &T) -> Value {
    serde_json::to_value(value).unwrap_or(Value::Null)
}

/// The `mcpServers` of `session/new` for the servers of a session. The secrets of
/// `env` and `headers` are the spec's and travel in this JSON only (a pipe), never on
/// argv, never in a log or an error.
///
/// Refuses (`invalid_request`, nothing echoed): an empty server name or command, a URL
/// with user-info or a credential-shaped query, an empty header or variable name.
pub fn mcp_servers_wire(
    servers: &BTreeMap<String, McpServerSpec>,
) -> Result<Vec<McpServer>, ProviderError> {
    let bad = |detail: &str| Err(ProviderError::invalid(detail));
    let pairs = |map: &BTreeMap<String, String>| -> Vec<NameValue> {
        map.iter()
            .map(|(name, value)| NameValue {
                name: name.clone(),
                value: value.clone(),
            })
            .collect()
    };
    let mut wired = Vec::with_capacity(servers.len());
    for (name, server) in servers {
        if name.is_empty() {
            return bad("an MCP server needs a name");
        }
        match server {
            McpServerSpec::Stdio { command, args, env } => {
                if command.is_empty() {
                    return bad("an MCP server needs a command");
                }
                if env.keys().any(String::is_empty) {
                    return bad("an MCP environment variable needs a name");
                }
                wired.push(McpServer::Stdio(StdioMcpServer {
                    name: name.clone(),
                    command: command.clone(),
                    args: args.clone(),
                    env: pairs(env),
                }));
            },
            McpServerSpec::Http { url, headers } | McpServerSpec::Sse { url, headers } => {
                if redact(url) != *url || url.contains('@') {
                    return bad("an MCP URL must carry no credential: use a header");
                }
                if headers.keys().any(String::is_empty) {
                    return bad("an MCP header needs a name");
                }
                wired.push(McpServer::Http(HttpMcpServer {
                    r#type: if matches!(server, McpServerSpec::Sse { .. }) {
                        "sse"
                    } else {
                        "http"
                    }
                    .to_owned(),
                    name: name.clone(),
                    url: url.clone(),
                    headers: pairs(headers),
                }));
            },
            #[allow(unreachable_patterns)]
            _ => return Err(ProviderError::unsupported("mcp_transport")),
        }
    }
    Ok(wired)
}

#[async_trait]
impl AgentProvider for AcpProvider {
    fn id(&self) -> &str {
        &self.config.instance_id
    }

    fn kind(&self) -> ProviderKind {
        ProviderKind::Acp
    }

    async fn health(&self) -> ProviderHealth {
        if let Err(error) = self.config.validate() {
            return ProviderHealth::unavailable(error);
        }
        let cwd = std::env::temp_dir();
        let (process, _inbound, init) = match self.connect(&self.launch(None, cwd.clone())).await {
            Ok(connected) => connected,
            Err(error) => return ProviderHealth::unavailable(error),
        };
        let version = init
            .agent_info
            .as_ref()
            .and_then(|info| info.version.clone());
        let mut health = ProviderHealth::ok(version.clone());
        if !init.auth_methods.is_empty() {
            // The agent advertises authentication: a session is the proof it is not
            // needed (or is). The probe session is dropped with the process.
            let probe = process
                .request(
                    "session/new",
                    to_value(&NewSessionParams {
                        cwd: cwd.display().to_string(),
                        mcp_servers: Vec::new(),
                    }),
                    HANDSHAKE_TIMEOUT,
                )
                .await;
            match probe {
                Ok(_) => {
                    health.detail = Some(
                        "the agent advertises authentication methods but opened a session without one"
                            .to_owned(),
                    );
                },
                Err(error) => {
                    let error =
                        map::with_login_hint(error, self.login_hint(Some(&init)).as_deref());
                    health = ProviderHealth::unavailable(error);
                    health.version = version;
                    health.detail = Some(
                        "the agent needs authentication; a human runs the login command".to_owned(),
                    );
                },
            }
        }
        process.shutdown().await;
        health
    }

    async fn catalog(&self) -> Result<Vec<ModelInfo>, ProviderError> {
        // ACP publishes no model list in its stable surface: the models the
        // configuration names.
        let mut ids: Vec<&String> = self
            .config
            .default_model
            .iter()
            .chain(self.config.models.iter())
            .collect();
        ids.sort();
        ids.dedup();
        Ok(ids
            .into_iter()
            .map(|id| {
                let mut info = ModelInfo::new(id.clone());
                info.is_default = self.config.default_model.as_ref() == Some(id);
                info.pricing = self.config.prices.get(id).copied();
                info.context_window = self.config.context_window.map(|value| ContextWindow {
                    value,
                    source: ContextWindowSource::Configured,
                });
                info.supports_tools = Some(true);
                info.supports_images = self.learned().map(|learned| learned.images);
                info.input_modalities = info.supports_images.map(|images| {
                    if images {
                        vec!["text".into(), "image".into()]
                    } else {
                        vec!["text".into()]
                    }
                });
                info.supports_thinking = Some(self.config.thinking);
                info
            })
            .collect())
    }

    fn capabilities(&self, model: Option<&str>) -> Capabilities {
        let model = model.or(self.config.default_model.as_deref());
        let mut capabilities = Capabilities::none();
        // The tool/compaction loop stays `hooks: none` (`tool_call` is an announcement
        // nothing answers), but this adapter composes `session/prompt`, so the
        // lifecycle points served there are declared, one by one (contract v11).
        capabilities.hook_points = Some(HookPoints {
            session_start: true,
            user_prompt_submit: true,
            before_stop: false,
            before_subagent_stop: false,
            notification: true,
        });
        capabilities.interactive_permissions = true;
        capabilities.permission_scopes = vec![
            PermissionScope::Once,
            PermissionScope::Session,
            PermissionScope::Always,
        ];
        capabilities.secret_isolation = true;
        capabilities.per_session_mcp = self.carries_mcp();
        capabilities.thinking =
            self.config.thinking || self.shared.thinking_seen.load(Ordering::SeqCst);
        capabilities.tools = true;
        if let Some(learned) = self.learned() {
            capabilities.images = learned.images;
            capabilities.images_source = ImageSupportSource::Reported;
        }
        // Hooks are `none`: `before_turn` is never asked, and the Agent Client Protocol
        // has no per-turn effort field in `session/prompt` (contract v10).
        capabilities.reasoning_effort = false;
        capabilities.resume = self.learned().is_some_and(|learned| learned.load_session);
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
        let data = token.expect_kind(ProviderKind::Acp)?;
        let session_id = data
            .get("session_id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty() && id.len() <= 256 && !id.chars().any(char::is_control))
            .ok_or_else(|| ProviderError::invalid("the resume token carries no session id"))?
            .to_owned();
        self.build(spec, Some(session_id)).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::HookSupport;

    /// HOOKS-PARITE: the notice names, per point, what the adapter does **not**
    /// serve — and lists the lifecycle points it does serve (the boundaries it
    /// composes itself). Dropping a point, or dressing the `tool_call`
    /// announcement up as a tool hook, must fail here and in the conformance suite
    /// (`hors_tour`).
    #[test]
    fn the_hooks_notice_names_every_point_and_claims_none_honoured() {
        let provider = AcpProvider::new(config(&["agent"]));
        let caps: Capabilities = AgentProvider::capabilities(&provider, None);
        assert_eq!(caps.hooks, HookSupport::None);
        let data = hooks_not_supported_data("acp", &caps, &HOOK_POINT_LIMITS);
        assert_eq!(data["provider"], "acp");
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
        assert_eq!(points["before_compaction"], "not_carried");
        assert_eq!(points["before_stop"], "not_carried");
        assert_eq!(points["before_subagent_stop"], "not_carried");
    }

    /// Review of #87: a session given servers that its own handshake kept carries them,
    /// whatever the instance learned meanwhile (a concurrent refusal); one dropped does
    /// not; one given none says what the instance knows.
    #[test]
    fn a_session_carries_mcp_from_its_own_handshake() {
        assert!(
            session_carries_mcp(true, false, false),
            "kept, instance learned a refusal"
        );
        assert!(session_carries_mcp(true, false, true));
        assert!(!session_carries_mcp(true, true, false));
        assert!(!session_carries_mcp(true, true, true));
        assert!(session_carries_mcp(false, false, true));
        assert!(!session_carries_mcp(false, false, false));
    }

    /// `env` is documented "not for secrets", but an operator can still put one there:
    /// a log line that prints the configuration must not repeat it.
    #[test]
    fn the_debug_of_a_config_never_prints_an_environment_value() {
        let mut config = config(&["agent"]);
        config.env.insert(
            "AGENT_API_KEY".to_owned(),
            "sk-live-0123456789abcdef".to_owned(),
        );
        let shown = format!("{config:?}");
        assert!(!shown.contains("sk-live-0123456789abcdef"), "{shown}");
        assert!(shown.contains("AGENT_API_KEY"), "the name stays: {shown}");
    }

    /// Decision A33: the agent runs with a HOME of its own, never the host user's.
    #[test]
    fn the_agent_runs_with_a_dedicated_home() {
        let mut config = config(&["agent"]);
        config.home = std::path::PathBuf::from("/srv/nexus/acp-home");
        let provider = AcpProvider::new(config);
        let policy = provider.env_policy(&[]);
        let command = crate::transport::spawn::isolated_command("agent", &policy);
        let home = command
            .as_std()
            .get_envs()
            .find(|(name, _)| *name == "HOME")
            .and_then(|(_, value)| value);
        assert_eq!(home, Some(std::ffi::OsStr::new("/srv/nexus/acp-home")));
    }

    fn config(command: &[&str]) -> AcpConfig {
        AcpConfig::new(
            "acp-test",
            command.iter().map(|part| (*part).to_owned()).collect(),
        )
    }

    #[test]
    fn a_command_needs_a_program_and_no_secret_on_argv() {
        assert!(config(&["opencode", "acp"]).validate().is_ok());
        assert_eq!(
            config(&[]).validate().unwrap_err().kind(),
            "invalid_request"
        );
        assert_eq!(
            config(&[" "]).validate().unwrap_err().kind(),
            "invalid_request"
        );
        let error = config(&["agent", "--api-key=sk-leak-leak-leak-leak"])
            .validate()
            .unwrap_err();
        assert_eq!(error.kind(), "invalid_request");
        assert!(!error.to_string().contains("leak"));
        let error = config(&["agent", "--token", "Bearer abcdefghijklmnop"])
            .validate()
            .unwrap_err();
        assert!(!error.to_string().contains("abcdefghijklmnop"));
    }

    #[test]
    fn mcp_servers_keep_their_secrets_in_the_wire_json_only() {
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
                headers: BTreeMap::from([(
                    "Authorization".to_owned(),
                    "Bearer tok-value".to_owned(),
                )]),
            },
        );
        let wired = mcp_servers_wire(&servers).unwrap();
        let json = serde_json::to_value(&wired).unwrap();
        assert_eq!(
            json[0]["env"],
            json!([{"name":"NEO4J_PASSWORD","value":"db-pass-value"}])
        );
        assert_eq!(json[1]["type"], "http");
        assert_eq!(
            json[1]["headers"],
            json!([{"name":"Authorization","value":"Bearer tok-value"}])
        );
        // Neither the debug of the servers nor an error carries a value.
        let debug = format!("{wired:?}");
        assert!(!debug.contains("db-pass-value") && !debug.contains("tok-value"));
        let leaky = BTreeMap::from([(
            "s".to_owned(),
            McpServerSpec::Http {
                url: "https://user:pw-leak-value@h/mcp".to_owned(),
                headers: BTreeMap::new(),
            },
        )]);
        let error = mcp_servers_wire(&leaky).unwrap_err();
        assert_eq!(error.kind(), "invalid_request");
        assert!(!error.to_string().contains("leak"));
    }

    #[test]
    fn capabilities_say_only_what_is_known() {
        let provider = AcpProvider::new(config(&["agent"]));
        let capabilities = provider.capabilities(None);
        assert!(!capabilities.resume && !capabilities.thinking && !capabilities.images);
        assert!(capabilities.interactive_permissions && capabilities.per_session_mcp);
        assert_eq!(capabilities.context_window, None);
        assert_eq!(capabilities.cost, CostBasis::Unknown);
        assert!(!capabilities.tool_cancel && !capabilities.background_tasks);
    }
}
