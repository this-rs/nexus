//! The native harness: an [`AgentProvider`] composed on a [`ModelEndpoint`]
//! (decision A2) that runs the tool loop itself, with **MCP tools only**
//! (decision A35) — no shell, no file edit of its own.
//!
//! Compiled with the cargo feature `provider-native`.
//!
//! | File | Role |
//! |---|---|
//! | `mod.rs` | [`NativeProvider`], [`NativeConfig`], per-model capabilities, `open` / `resume` |
//! | `session.rs` | [`NativeSession`]: shared core, event routing, permissions, cancellation |
//! | `loop.rs` | the tool loop of a turn, budgets, terminal events |
//! | `mcp.rs` | the MCP client (stdio through `isolated_command`, streamable HTTP) |
//! | `tools.rs` | `mcp__<server>__<tool>` names and the exposure rule under a policy |
//! | `transcript.rs` | [`TranscriptStore`] (memory, `0600` files, byte-faithful resume, value-only masking: CTX6), reasoning kept (A39) |
//! | `compaction.rs` | summary of the old history by the same endpoint, recent messages intact; the cheap tier before it: tool results older than the kept rounds become a stub (CTX3) |
//! | `cancel.rs` | the cancellation token |
//! | `resilience.rs` | what a turn does when the endpoint fails for a reason that passes: backoff, rate-limit delay, wait for a locked vault |
//! | `tasks.rs` | the background tasks `nexus-tools` runs for a session, read from its structured results and notifications |
//!
//! # Capabilities (per model, contract §5)
//!
//! | Field | Value |
//! |---|---|
//! | `tools` | the endpoint probe called a tool (`ModelNoTools` otherwise) |
//! | `thinking` | the probe saw a reasoning field |
//! | `context_window` | configured, else the probe's (`probed`), else the catalogue's (`catalog`, once `catalog()` was read); `None` if unknown: no automatic compaction |
//! | `cost` | `free` if configured so, `priced` when the model has a price, else `unknown` |
//! | `interactive_permissions` | yes; scopes `once` and `session` (`always` has nowhere to be kept) |
//! | `resume`, `set_model_live`, `per_session_mcp`, `compaction_signal`, `compaction_manual`, `compaction_model`, `tool_cancel` | yes |
//! | `secret_isolation` | yes: stdio servers get an allowlisted environment, credentials are resolved per request and never stored |
//! | `sandbox` | none: information for the user, not a gate: `trust` opens like on every provider |
//! | `hooks` | `in_protocol`: `before_tool` (after the exposure check, before the policy, so a replaced input is judged too), `after_tool` (only for a call that ran; its text reaches the model, not the `tool_result` event), `before_compaction` (its text joins the summary instructions), `compaction_directive` (contract v8: the model it names writes that summary, on the same endpoint, announced by `provider_notice { compaction_model }`; the session's model does not change), and Claude Code's own events (contract v7): `session_start` once before the first turn (its context opens that turn's user message), `user_prompt_submit` (a block ends the turn before any request, `prompt_blocked`; its context follows the prompt), `before_stop` / `before_subagent_stop` for a sub-agent session (a block keeps the turn going with `Stop hook feedback:\n<reason>` as a user message, overridden at the ninth block in a row, `stop_hook_block_cap`), `notification` (`permission_prompt`, not awaited); a `system_message` becomes `provider_notice { hook_system_message }`. A hook that does not answer within `NativeConfig::hook_timeout` is skipped with `provider_notice { hook_timeout }` |
//! | `images` | **per model**: what the catalogue says of its vision (`ModelInfo::supports_images`: OpenRouter `architecture.modality`, `input_modalities`, `capabilities`…), else the one-pixel probe when the instance sets `vision_probe`, else the instance's `vision` declaration; `false` when nothing said. A model without vision refuses an image turn with `Unsupported { images }`: the limit of the MODEL, never of the harness |
//! | `background_tasks` | the session's `nexus` server serves `Bash` (by default, `default_tools` and a model with tools: what `capabilities(model)` says); tasks tracked from the structured results and notifications of `nexus-tools`, `cancel_tools(task)` through its `TaskStop` (see `session.rs`) |
//! | `native_question` | when `NativeConfig::ask_user_question` is set and the model calls tools: the harness offers its own `AskUserQuestion` (see [`builtin`]), answered by the next turn |
//! | `subagents` | `none`: no event carries `parent`. A host whose hooks say `runs_subagents()` gets an `Agent` tool whose calls it runs (its child session, A18); never offered to a child session ([`builtin`]) |
//!
//! `capabilities()` is synchronous: it reads what was probed. Call
//! [`NativeProvider::refresh_capabilities`] (or `catalog` then `open`) to fill it;
//! until a model is probed `tools` is `false` and nothing is claimed about it.
//! `open` probes a model that has not been.
//!
//! # Limits and budgets
//!
//! `SessionSpec::max_turns` and `limits.max_tool_iterations` bound the model round
//! trips of a turn (`done max_turns`). `limits.max_tokens` is a **session** budget
//! counted from the usage the endpoint reports (estimated at four characters per
//! token when it reports none) and works without a known context window.
//! `limits.max_cost_usd` needs a price: for a model without one `open` answers
//! `Unsupported { cost }` (decision A21: no budget on an invented price). Both end
//! the turn with `done budget_exceeded`, checked before every request.
//!
//! # Deviations from the written contract
//!
//! Listed in `docs/agent-contract.md` §5 (native paragraph).

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;

use crate::agent::{
    AgentEvent, AgentProvider, AgentSession, Capabilities, ContextWindow, ContextWindowSource,
    CostBasis, HookSupport, ImageSupportSource, McpServerSpec, McpServerStatus, ModelInfo,
    PermissionScope, ProviderError, ProviderHealth, ProviderKind, ResumeToken, SandboxLevel,
    SessionLimits, SessionSpec, SystemPromptSpec,
};
use crate::model::{ChatMessage, EndpointProbe, ModelEndpoint, PriceTable};

pub mod browser;
pub mod builtin;
pub mod cancel;
pub mod compaction;
pub mod r#loop;
pub mod mcp;
pub(crate) mod policy_args;
pub mod resilience;
pub mod rules;
pub mod session;
pub(crate) mod tasks;
pub mod tools;
pub mod transcript;

pub use browser::{BROWSER_SERVER, BrowserTools};
pub use cancel::CancelToken;
pub use compaction::CompactionConfig;
pub use mcp::{McpClient, McpConfig, McpError, McpLaunch, McpTool};
pub use resilience::RetryPolicy;
pub use rules::{MemoryRuleStore, PermissionRuleStore};
pub use session::NativeSession;
pub use tools::{
    NEXUS_TOOLS_CATALOG, NEXUS_TOOLS_SERVER, ToolEntry, ToolRegistry, exposed_name,
    nexus_tools_bound,
};
pub use transcript::{
    FileTranscriptStore, MemoryTranscriptStore, TranscriptStore, masked_for_display,
    new_transcript_id,
};

/// How the harness attaches `nexus-tools` to a session that names no `nexus` server (N24).
///
/// The server is the harness's own child, spoken to over a private pipe: `--trust-harness` tells
/// it so (it does not ask for a signed profile, the harness is the only client and enforces the
/// session's policy before any call). It gets the session's working directory and extra
/// directories as its scope and nothing else from the host: the MCP launch applies the empty
/// environment plus the allow-list (decision A33).
#[derive(Debug, Clone)]
pub struct DefaultTools {
    /// The `nexus-tools` executable.
    pub program: PathBuf,
    /// Extra arguments (for example `--search-engine searxng:URL`).
    pub args: Vec<String>,
    /// Environment of the server (for example the variable that holds a search key).
    pub env: BTreeMap<String, String>,
}

impl DefaultTools {
    /// `nexus-tools` at `program`.
    pub fn new(program: impl Into<PathBuf>) -> Self {
        Self {
            program: program.into(),
            args: Vec::new(),
            env: BTreeMap::new(),
        }
    }

    /// Looks for `nexus-tools` next to the running executable, then in the `PATH`.
    pub fn locate() -> Option<Self> {
        let name = format!("nexus-tools{}", std::env::consts::EXE_SUFFIX);
        let beside = std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(|dir| dir.join(&name)))
            .filter(|path| path.is_file());
        let on_path = || {
            let host = std::env::var_os("PATH").unwrap_or_default();
            crate::transport::spawn::search_dirs(&host)
                .into_iter()
                .map(|dir| dir.join(&name))
                .find(|path| path.is_file())
        };
        beside.or_else(on_path).map(Self::new)
    }

    /// The MCP server entry for a session: one process per session, bounded at launch (N27).
    ///
    /// Its scope is the session's directories and its `--tools` the `nexus-tools` tools the
    /// session's policy can expose ([`tools::nexus_tools_bound`], `strict` being the instance's
    /// `strict_tool_exposure`): a tool the harness would never offer is not in the process at
    /// all, so a call that slipped past the harness still finds nothing to run. A `--tools` in
    /// [`DefaultTools::args`] narrows it further (the server intersects them).
    pub fn server_for(&self, spec: &SessionSpec, strict: bool) -> McpServerSpec {
        let bound = tools::nexus_tools_bound(&spec.policy, spec.policy_ceiling.as_ref(), strict);
        let mut args = vec![
            "--trust-harness".to_owned(),
            "--cwd".to_owned(),
            spec.cwd.display().to_string(),
        ];
        for dir in &spec.extra_dirs {
            args.push("--add-dir".to_owned());
            args.push(dir.display().to_string());
        }
        args.push("--tools".to_owned());
        args.push(bound.join(","));
        args.extend(self.args.iter().cloned());
        McpServerSpec::Stdio {
            command: self.program.display().to_string(),
            args,
            env: self.env.clone(),
        }
    }
}

/// Configuration of one native instance.
#[derive(Debug, Clone)]
pub struct NativeConfig {
    /// Identifier of the instance (registry key).
    pub instance_id: String,
    /// Model used when `SessionSpec::model` is unset.
    pub default_model: Option<String>,
    /// Context window to use for every model, when the operator knows it.
    pub context_window: Option<u64>,
    /// Prices, by model. A model absent from it has no cost (never zero).
    pub prices: PriceTable,
    /// `Free` for a local model; anything else lets the price table decide.
    pub cost_basis: CostBasis,
    /// Limits applied when the session's own are unset. **None by default**, as in Claude
    /// Code: no turn wall-clock limit (`turn_timeout_ms`), no session token or USD budget
    /// (`max_tokens`, `max_cost_usd`); a turn may run for hours and a conversation for days. What
    /// bounds a turn is `max_turns`, the user's interrupt and the endpoint's idle deadline (a model stream that goes silent,
    /// `OpenAiEndpointConfig::idle_timeout`). A `turn_timeout_ms` the operator sets is held.
    pub limits: SessionLimits,
    /// Round trips to the model per turn, when `SessionSpec::max_turns` is unset;
    /// [`NativeConfig::DEFAULT_MAX_TURNS`] by default, `None` lifts it.
    pub max_turns: Option<u32>,
    /// Output cap of every request, in tokens.
    pub max_tokens: Option<u32>,
    /// Value of `parallel_tool_calls` sent with tools; `None` sends nothing.
    pub parallel_tool_calls: Option<bool>,
    /// An `allow` list is an exposure list (see [`tools`]). On by default.
    pub strict_tool_exposure: bool,
    /// The tools whose definitions are **deferred** (CTX2): exact names or prefixes ending in
    /// `*` (`mcp__po__*`). Empty by default — nothing changes. When it defers at least one tool
    /// of the session, the model is offered `ToolSearch` instead of their definitions, and a
    /// tool it loads is sent with every later request, appended after the tools already sent
    /// (see [`tools`], "Deferred tools").
    pub deferred_tools: Vec<String>,
    /// Automatic compaction.
    pub compaction: CompactionConfig,
    /// MCP clients.
    pub mcp: McpConfig,
    /// The tools every session has unless it names its own `nexus` server. `None`: none.
    pub default_tools: Option<DefaultTools>,
    /// The optional browser (N23). Configuring it is the operator's authorisation; without the
    /// executable installed there is no `browser_*` tool and a `browser_unavailable` notice.
    pub browser: Option<BrowserTools>,
    /// How long a host hook may take before the harness goes on without it.
    pub hook_timeout: std::time::Duration,
    /// Offer the model `AskUserQuestion` (see [`builtin`]): the host renders the `question`
    /// it emits and sends the user's answer as the next turn. Off by default: a host that
    /// cannot show a question must not let the model wait for an answer.
    pub ask_user_question: bool,
    /// Recovery from an endpoint failure that passes (see [`resilience`]): backoff on a
    /// dropped connection, `503` or rate limit, and a wait for the unlock of a locked vault.
    pub retry: RetryPolicy,
}

impl NativeConfig {
    /// Default bound on the model round trips of a turn (a runaway tool loop).
    pub const DEFAULT_MAX_TURNS: u32 = 50;
    /// A hook that has not answered by then is skipped.
    pub const DEFAULT_HOOK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

    /// A configuration with the defaults: strict exposure, compaction on, no
    /// price, no default model, bounded round trips ([`NativeConfig::DEFAULT_MAX_TURNS`]),
    /// no turn wall-clock limit and no session budget.
    pub fn new(instance_id: impl Into<String>) -> Self {
        Self {
            instance_id: instance_id.into(),
            default_model: None,
            context_window: None,
            prices: PriceTable::new(),
            cost_basis: CostBasis::Unknown,
            limits: SessionLimits::default(),
            max_turns: Some(Self::DEFAULT_MAX_TURNS),
            max_tokens: None,
            parallel_tool_calls: None,
            strict_tool_exposure: true,
            deferred_tools: Vec::new(),
            compaction: CompactionConfig::default(),
            mcp: McpConfig::default(),
            default_tools: None,
            browser: None,
            hook_timeout: Self::DEFAULT_HOOK_TIMEOUT,
            ask_user_question: false,
            retry: RetryPolicy::default(),
        }
    }
}

/// The native harness over a model endpoint.
pub struct NativeProvider {
    config: Arc<NativeConfig>,
    endpoint: Arc<dyn ModelEndpoint>,
    store: Arc<dyn TranscriptStore>,
    rules: Arc<dyn PermissionRuleStore>,
    facts: ModelFacts,
}

/// What the provider knows about each model: the probes, the catalogue and the
/// configuration. Shared with every session so that a model change in a live
/// session (`set_model`, `before_turn`) reads the facts of the model now active.
#[derive(Clone)]
pub(crate) struct ModelFacts {
    config: Arc<NativeConfig>,
    probes: Arc<Mutex<HashMap<String, EndpointProbe>>>,
    catalog: Arc<Mutex<Vec<ModelInfo>>>,
}

impl ModelFacts {
    pub(crate) fn new(config: Arc<NativeConfig>) -> Self {
        Self {
            config,
            probes: Arc::new(Mutex::new(HashMap::new())),
            catalog: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn record_probe(&self, model: &str, probe: EndpointProbe) {
        self.probes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(model.to_owned(), probe);
    }

    fn record_catalog(&self, models: Vec<ModelInfo>) {
        *self.catalog.lock().unwrap_or_else(PoisonError::into_inner) = models;
    }

    pub(crate) fn probed(&self, model: &str) -> Option<EndpointProbe> {
        self.probes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(model)
            .cloned()
    }

    pub(crate) fn context_window(
        &self,
        model: &str,
        probe: Option<&EndpointProbe>,
    ) -> Option<ContextWindow> {
        if let Some(value) = self.config.context_window {
            return Some(ContextWindow {
                value,
                source: ContextWindowSource::Configured,
            });
        }
        // The probe wins over the catalogue: reading the catalogue (`catalog()`)
        // must not change what `capabilities(model)` says once the model is probed.
        let probed = probe
            .and_then(|probe| probe.context_window)
            .map(|value| ContextWindow {
                value,
                source: ContextWindowSource::Probed,
            });
        probed.or_else(|| {
            self.catalog
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .iter()
                .find(|info| info.id == model)
                .and_then(|info| info.context_window)
        })
    }

    pub(crate) fn cost_basis(&self, model: &str) -> CostBasis {
        if self.config.cost_basis == CostBasis::Free {
            CostBasis::Free
        } else if self.config.prices.get(model).is_some() {
            CostBasis::Priced
        } else {
            CostBasis::Unknown
        }
    }

    /// Whether `model` takes images, and the evidence behind it (v11): what the
    /// probe found (catalogue, pixel probe or declaration, in that order), else
    /// what the catalogue read by `catalog()` says of it; `(false, Unknown)`
    /// when nothing said — a conservative `false`, never a negative model
    /// verdict.
    pub(crate) fn images(
        &self,
        model: &str,
        probe: Option<&EndpointProbe>,
    ) -> (bool, ImageSupportSource) {
        if let Some(probe) = probe {
            if let Some(images) = probe.images {
                return (images, probe.images_source);
            }
        }
        if let Some(images) = self
            .catalog
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .find(|info| info.id == model)
            .and_then(|info| info.supports_images)
        {
            return (images, ImageSupportSource::Catalog);
        }
        (false, ImageSupportSource::Unknown)
    }

    /// The window, the cost basis and the vision that govern a turn on `model`:
    /// what was probed or catalogued. A model never seen is probed once, best
    /// effort (the endpoint caches it); a probe that fails leaves the window
    /// unknown, which means no automatic compaction, and the vision unknown,
    /// which means no image: never an error for the caller.
    pub(crate) async fn active(&self, endpoint: &dyn ModelEndpoint, model: &str) -> ActiveFacts {
        let mut probe = self.probed(model);
        if probe.is_none() && self.config.context_window.is_none() {
            match endpoint.probe(model).await {
                Ok(fresh) => {
                    self.record_probe(model, fresh.clone());
                    probe = Some(fresh);
                },
                Err(ProviderError::ModelNoTools { .. }) => {
                    let fresh = no_tools_probe(endpoint, model).await;
                    self.record_probe(model, fresh.clone());
                    probe = Some(fresh);
                },
                Err(_) => {},
            }
        }
        // Not probed (the window is configured, or the probe failed): the vision
        // is still asked on its own, from the catalogue (and the pixel probe when
        // the instance allows it), cached by the endpoint.
        let images = match &probe {
            Some(_) => self.images(model, probe.as_ref()).0,
            None => endpoint
                .probe_images(model)
                .await
                .map(|(images, _)| images)
                .unwrap_or(false),
        };
        ActiveFacts {
            window: self.context_window(model, probe.as_ref()).map(|w| w.value),
            cost: self.cost_basis(model),
            images,
        }
    }
}

/// What governs a turn on the active model (N-R1): its window (compaction), its
/// cost basis (the cost of a turn) and its vision (image input).
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct ActiveFacts {
    pub(crate) window: Option<u64>,
    pub(crate) cost: CostBasis,
    pub(crate) images: bool,
}

/// The record of a model that refused tools. Its vision is asked on its own: a
/// model without tools may still see images.
async fn no_tools_probe(endpoint: &dyn ModelEndpoint, model: &str) -> EndpointProbe {
    let images = endpoint.probe_images(model).await;
    EndpointProbe {
        tools: false,
        parallel_tools: None,
        reasoning_field: None,
        context_window: None,
        images: images.map(|(images, _)| images),
        images_source: images
            .map(|(_, source)| source)
            .unwrap_or(ImageSupportSource::Unknown),
        checked_at_ms: crate::agent::now_ms(),
    }
}

impl std::fmt::Debug for NativeProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NativeProvider")
            .field("instance_id", &self.config.instance_id)
            .finish_non_exhaustive()
    }
}

impl NativeProvider {
    /// A provider on `endpoint`, with transcripts kept in memory.
    pub fn new(config: NativeConfig, endpoint: Arc<dyn ModelEndpoint>) -> Self {
        let config = Arc::new(config);
        Self {
            facts: ModelFacts::new(Arc::clone(&config)),
            config,
            endpoint,
            store: Arc::new(MemoryTranscriptStore::new()),
            rules: Arc::new(MemoryRuleStore::new()),
        }
    }

    /// Keeps transcripts in `store` instead of memory.
    pub fn with_transcript_store(mut self, store: Arc<dyn TranscriptStore>) -> Self {
        self.store = store;
        self
    }

    /// Keeps "always" approvals in `rules` instead of memory.
    pub fn with_rule_store(mut self, rules: Arc<dyn PermissionRuleStore>) -> Self {
        self.rules = rules;
        self
    }

    /// The configuration of the instance.
    pub fn config(&self) -> &NativeConfig {
        &self.config
    }

    /// Probes `model` (a tool call against the endpoint, cached by the endpoint)
    /// and returns the capabilities that result. A model that refuses tools is
    /// recorded as such; any other failure is returned and records nothing.
    pub async fn refresh_capabilities(&self, model: &str) -> Result<Capabilities, ProviderError> {
        let probe = match self.endpoint.probe(model).await {
            Ok(probe) => probe,
            Err(ProviderError::ModelNoTools { .. }) => {
                no_tools_probe(self.endpoint.as_ref(), model).await
            },
            Err(error) => return Err(error),
        };
        self.facts.record_probe(model, probe);
        Ok(self.capabilities(Some(model)))
    }

    fn probed(&self, model: &str) -> Option<EndpointProbe> {
        self.facts.probed(model)
    }

    fn context_window(&self, model: &str, probe: Option<&EndpointProbe>) -> Option<ContextWindow> {
        self.facts.context_window(model, probe)
    }

    fn cost_basis(&self, model: &str) -> CostBasis {
        self.facts.cost_basis(model)
    }

    async fn build(
        &self,
        spec: SessionSpec,
        resumed: Option<(String, Vec<ChatMessage>)>,
    ) -> Result<Arc<dyn AgentSession>, ProviderError> {
        // Refusals that need nothing from the network or the disk.
        spec.validate()?;
        if spec
            .mcp_servers
            .values()
            .any(|server| matches!(server, McpServerSpec::Sse { .. }))
        {
            return Err(ProviderError::unsupported("mcp_sse"));
        }
        let model = spec
            .model
            .clone()
            .or_else(|| self.config.default_model.clone())
            .ok_or_else(|| {
                ProviderError::invalid("no model: set `SessionSpec::model` or a default")
            })?;
        if self.probed(&model).is_none() {
            // A probe that fails for another reason than "no tools" matters only
            // when the session needs tools.
            if let Err(error) = self.refresh_capabilities(&model).await
                && !spec.mcp_servers.is_empty()
            {
                return Err(error);
            }
        }
        let capabilities = self.capabilities(Some(&model));
        if !spec.mcp_servers.is_empty() && !capabilities.tools {
            return Err(ProviderError::ModelNoTools { model });
        }
        // The default tools (N24): attached unless the session brought its own `nexus` server,
        // and only to a model that can call tools: a chat-only model keeps working as chat.
        let mut servers = spec.mcp_servers.clone();
        let mut notices = Vec::new();
        if let Some(browser) = &self.config.browser
            && !servers.contains_key(BROWSER_SERVER)
        {
            if !browser.is_installed() {
                notices.push(AgentEvent::ProviderNotice {
                    kind: "browser_unavailable".to_owned(),
                    data: serde_json::json!({ "reason": "executable_not_found" }),
                });
            } else if capabilities.tools {
                servers.insert(BROWSER_SERVER.to_owned(), browser.server());
            } else {
                notices.push(AgentEvent::ProviderNotice {
                    kind: "browser_unavailable".to_owned(),
                    data: serde_json::json!({ "reason": "model_no_tools" }),
                });
            }
        }
        if let Some(default) = &self.config.default_tools
            && !servers.contains_key(NEXUS_TOOLS_SERVER)
        {
            if capabilities.tools {
                servers.insert(
                    NEXUS_TOOLS_SERVER.to_owned(),
                    default.server_for(&spec, self.config.strict_tool_exposure),
                );
            } else {
                notices.push(AgentEvent::ProviderNotice {
                    kind: "default_tools_skipped".to_owned(),
                    data: serde_json::json!({ "reason": "model_no_tools", "model": model }),
                });
            }
        }
        let mut limits = spec.limits;
        limits.max_cost_usd = limits.max_cost_usd.or(self.config.limits.max_cost_usd);
        limits.max_tokens = limits.max_tokens.or(self.config.limits.max_tokens);
        limits.turn_timeout_ms = limits
            .turn_timeout_ms
            .or(self.config.limits.turn_timeout_ms);
        limits.max_tool_iterations = limits
            .max_tool_iterations
            .or(self.config.limits.max_tool_iterations);
        if limits.max_cost_usd.is_some() && capabilities.cost == CostBasis::Unknown {
            return Err(ProviderError::unsupported("cost"));
        }

        let home = (self.config.mcp.isolated_home
            && servers
                .values()
                .any(|server| matches!(server, McpServerSpec::Stdio { .. })))
        .then(|| mcp::isolated_home(&self.config.instance_id))
        .flatten();
        // Where a tool result too big to send to the model is kept (GROS-1): the ONE policy Bash
        // already follows. It is created for any session that has an MCP server; when the harness
        // attached its own `nexus` server, the directory joins its scope, so `Read` opens the
        // files the preview names.
        let output_dir = (!servers.is_empty())
            .then(|| mcp::session_output_dir(&self.config.instance_id))
            .flatten();
        if let Some(dir) = &output_dir
            && self.config.default_tools.is_some()
            && !spec.mcp_servers.contains_key(NEXUS_TOOLS_SERVER)
            && let Some(McpServerSpec::Stdio { args, .. }) = servers.get_mut(NEXUS_TOOLS_SERVER)
        {
            args.push("--add-dir".to_owned());
            args.push(dir.display().to_string());
        }
        let launch = McpLaunch {
            cwd: spec.cwd.clone(),
            env: spec.env.clone(),
            home,
            output_dir,
        };
        let mut clients: HashMap<String, McpClient> = HashMap::new();
        let mut registry = ToolRegistry::new();
        let mut statuses = Vec::new();
        let connected = async {
            for (name, server) in &servers {
                let client = McpClient::connect(name, server, &launch, &self.config.mcp).await?;
                let listed = client.list_tools().await;
                clients.insert(name.clone(), client);
                for tool in listed? {
                    registry.insert(ToolEntry::mcp(
                        name,
                        &tool.name,
                        tool.description,
                        tool.input_schema,
                        tool.read_only,
                    ))?;
                }
                statuses.push(McpServerStatus {
                    name: name.clone(),
                    status: "connected".to_owned(),
                });
            }
            // The harness's own tools (P18, `builtin.rs`): the question for a host that shows it,
            // the sub-agent for a host that runs one, never for a child session (depth 1, A17).
            if capabilities.native_question {
                registry.insert(builtin::ask_user_question_entry())?;
            }
            let is_child = spec
                .lineage
                .as_ref()
                .is_some_and(|lineage| lineage.depth > 0);
            if capabilities.tools
                && !is_child
                && spec
                    .hooks
                    .as_ref()
                    .is_some_and(|hooks| hooks.runs_subagents())
            {
                registry.insert(builtin::agent_entry(
                    spec.hooks
                        .as_ref()
                        .is_some_and(|hooks| hooks.runs_background_subagents()),
                ))?;
            }
            // Deferred tools (CTX2): when the configuration defers at least one tool the
            // session has, the model gets `ToolSearch` instead of their definitions. With
            // nothing to defer the tool is not offered and nothing changes.
            if capabilities.tools
                && !self.config.deferred_tools.is_empty()
                && registry
                    .entries()
                    .any(|entry| tools::is_deferred(entry, &self.config.deferred_tools))
            {
                registry.insert(builtin::tool_search_entry())?;
            }
            Ok::<(), ProviderError>(())
        }
        .await;
        if let Err(error) = connected {
            for client in clients.values() {
                client.close().await;
            }
            return Err(error);
        }

        // Background tasks are what the session's `nexus` server runs with `Bash`: the session
        // has them exactly when that server serves it (whatever the provider says by default).
        let mut capabilities = capabilities;
        capabilities.background_tasks = registry
            .get(&exposed_name(NEXUS_TOOLS_SERVER, "Bash"))
            .is_some_and(|entry| entry.canonical.as_deref() == Some("Bash"));

        let was_resumed = resumed.is_some();
        let is_subagent = spec
            .lineage
            .as_ref()
            .is_some_and(|lineage| lineage.depth > 0);
        let (transcript_id, messages) = match resumed {
            Some(found) => found,
            None => (new_transcript_id(), Vec::new()),
        };
        let mut initial_events = notices;
        initial_events.push(AgentEvent::SessionStarted {
            provider_session_id: Some(transcript_id.clone()),
            model: Some(model.clone()),
            policy_mode: Some(spec.policy.mode),
            native_mode: spec.policy.native_mode.clone(),
            tools: registry
                .exposed(&spec.policy, self.config.strict_tool_exposure)
                .into_iter()
                // A deferred tool is not offered until a `ToolSearch` call loads it (CTX2).
                .filter(|entry| !tools::is_deferred(entry, &self.config.deferred_tools))
                .map(|entry| entry.name.clone())
                .collect(),
            mcp_servers: statuses,
            cwd: Some(spec.cwd.display().to_string()),
        });
        let host_session_id = host_session_id(&spec);
        let SessionSpec {
            cwd,
            system_prompt,
            policy,
            policy_ceiling,
            max_turns,
            deltas,
            hooks,
            ..
        } = spec;
        let max_turns = max_turns.or(self.config.max_turns);
        let initial_approved = self.rules.load()?;
        let core = session::Core::new(session::CoreParts {
            capabilities,
            facts: self.facts.clone(),
            endpoint: Arc::clone(&self.endpoint),
            settings: Arc::clone(&self.config),
            registry,
            mcp: clients,
            system_prompt: system_prompt.map(|SystemPromptSpec { text, .. }| text),
            deltas,
            max_turns,
            limits,
            ceiling: policy_ceiling,
            cwd,
            hooks,
            transcript_id,
            host_session_id,
            store: Arc::clone(&self.store),
            rules: Arc::clone(&self.rules),
            initial_approved,
            policy,
            model,
            messages,
            initial_events,
            is_subagent,
            resumed: was_resumed,
        });
        // The ends of the tasks (and the lines of a `Monitor`) arrive as notifications.
        if core.capabilities.background_tasks
            && let Some(client) = core.mcp.get(NEXUS_TOOLS_SERVER)
        {
            let weak = Arc::downgrade(&core);
            client.set_notification_sink(Arc::new(move |notification| {
                if let Some(core) = weak.upgrade() {
                    core.server_notification(notification);
                }
            }));
        }
        Ok(Arc::new(NativeSession::new(core)))
    }
}

#[async_trait]
impl AgentProvider for NativeProvider {
    fn id(&self) -> &str {
        &self.config.instance_id
    }

    fn kind(&self) -> ProviderKind {
        ProviderKind::Native
    }

    async fn health(&self) -> ProviderHealth {
        self.endpoint.health().await
    }

    async fn catalog(&self) -> Result<Vec<ModelInfo>, ProviderError> {
        let mut models = self.endpoint.models().await?;
        for info in &mut models {
            info.is_default = self.config.default_model.as_deref() == Some(info.id.as_str());
            info.pricing = self.config.prices.get(&info.id).copied();
        }
        self.facts.record_catalog(models.clone());
        Ok(models)
    }

    fn capabilities(&self, model: Option<&str>) -> Capabilities {
        let mut capabilities = Capabilities::none();
        capabilities.interactive_permissions = true;
        capabilities.permission_scopes = vec![
            PermissionScope::Once,
            PermissionScope::Session,
            PermissionScope::Always,
        ];
        capabilities.sandbox = SandboxLevel::None;
        capabilities.secret_isolation = true;
        capabilities.per_session_mcp = true;
        capabilities.compaction_signal = true;
        capabilities.compaction_manual = true;
        capabilities.compaction_model = true;
        capabilities.set_model_live = true;
        // The effort of a turn (v10) reaches the wire when the endpoint writes it
        // (Anthropic: a thinking budget; OpenAI-compatible: `reasoning_effort`, unless
        // the instance's quirks say the server is not steered by it).
        capabilities.reasoning_effort = self.endpoint.applies_reasoning_effort();
        capabilities.tool_cancel = true;
        capabilities.resume = true;
        capabilities.hooks = HookSupport::InProtocol;
        let Some(model) = model.or(self.config.default_model.as_deref()) else {
            return capabilities;
        };
        let probe = self.probed(model);
        capabilities.tools = probe.as_ref().is_some_and(|probe| probe.tools);
        capabilities.thinking = probe
            .as_ref()
            .is_some_and(|probe| probe.reasoning_field.is_some());
        capabilities.context_window = self.context_window(model, probe.as_ref());
        capabilities.cost = self.cost_basis(model);
        let (images, images_source) = self.facts.images(model, probe.as_ref());
        // The instance's declaration is a config-time fact, read synchronously so
        // a declared vision shows without waiting for any probe. It speaks only
        // when neither the catalogue nor a probe said (Unknown) — the catalogue
        // and the probe both win over the declaration.
        let (images, images_source) = if images_source == ImageSupportSource::Unknown {
            self.endpoint
                .declared_vision()
                .map(|declared| (declared, ImageSupportSource::Configured))
                .unwrap_or((images, images_source))
        } else {
            (images, images_source)
        };
        capabilities.images = images;
        capabilities.images_source = images_source;
        // Sessions get `nexus-tools` (and its `Bash`) by default: each one says whether it has it.
        capabilities.background_tasks = capabilities.tools && self.config.default_tools.is_some();
        // The harness's own question tool (P18), for a model that can call it.
        capabilities.native_question = capabilities.tools && self.config.ask_user_question;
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
        let data = token.expect_kind(ProviderKind::Native)?;
        let id = data
            .get("transcript_id")
            .and_then(serde_json::Value::as_str)
            .filter(|id| transcript::valid_transcript_id(id))
            .ok_or_else(|| ProviderError::invalid("the resume token carries no transcript id"))?
            .to_owned();
        let messages = self
            .store
            .load(&id)?
            .ok_or_else(|| ProviderError::invalid("unknown transcript: nothing to resume"))?;
        self.build(spec, Some((id, messages))).await
    }
}

/// `extensions.native.host_session_id`: the host's id of the session, written in the
/// request log so a model request can be tied to the host's conversation. Bounded and
/// printable only (it goes into a log line).
fn host_session_id(spec: &SessionSpec) -> Option<String> {
    spec.extensions
        .get("native")?
        .get("host_session_id")?
        .as_str()
        .filter(|id| {
            !id.is_empty()
                && id.len() <= 128
                && id
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "-_.:".contains(c))
        })
        .map(str::to_owned)
}

#[cfg(test)]
mod default_tools_tests {
    use super::*;
    use crate::agent::{PolicyMode, ToolPolicy};

    fn args(spec: &SessionSpec, extra: &[&str]) -> Vec<String> {
        let mut tools = DefaultTools::new("nexus-tools");
        tools.args = extra.iter().map(|a| (*a).to_owned()).collect();
        match tools.server_for(spec, true) {
            McpServerSpec::Stdio { args, .. } => args,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn the_server_of_a_session_is_launched_with_the_tools_its_policy_exposes() {
        let mut spec = SessionSpec::new(std::env::temp_dir());
        spec.policy = ToolPolicy::from_patterns(PolicyMode::Ask, &["Read", "Grep"], &[]).unwrap();
        spec.extra_dirs = vec![std::env::temp_dir().join("extra")];
        let args = args(&spec, &["--tools", "Read"]);
        let at = args.iter().position(|a| a == "--tools").unwrap();
        assert_eq!(args[at + 1], "Read,Grep", "{args:?}");
        assert_eq!(args[0], "--trust-harness");
        assert!(args.iter().any(|a| a == "--add-dir"), "{args:?}");
        // The operator's own `--tools` comes after: the server narrows by both.
        assert_eq!(args.last().map(String::as_str), Some("Read"));
        // A policy that exposes none of them launches a server with none.
        spec.policy = ToolPolicy::from_patterns(PolicyMode::Ask, &["mcp__other__x"], &[]).unwrap();
        let args = self::args(&spec, &[]);
        let at = args.iter().position(|a| a == "--tools").unwrap();
        assert_eq!(args[at + 1], "");
    }
}
