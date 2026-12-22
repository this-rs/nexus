//! [`ClaudeCodeProvider`] and its session: Claude Code behind
//! [`AgentProvider`] / [`AgentSession`].
//!
//! The session is a façade over [`InteractiveClient`]. What it writes to the CLI
//! is what the orchestrator wrote before the contract existed — the same input
//! message, the same control JSON ([`super::control`]).
//!
//! # One pump per session
//!
//! A single task reads **every** message of the CLI (`subscribe_messages`) and
//! its control channel (`take_sdk_control_receiver`), projects them
//! ([`map_message`], [`permission_event`]) and routes each event to exactly one
//! destination: the stream of the running turn, or the out-of-band buffer when no
//! turn is running (contract §9). A turn stops being "running" when its terminal
//! event is **emitted**. Messages are read before control requests, so a
//! `tool_call` the CLI printed before asking a permission is emitted before the
//! `permission_ask` that names it.
//!
//! Control writes go through a clone of the CLI's stdin sender: the client is
//! never locked while a turn runs, only for the time of `send_message`.
//!
//! # Cancellation and background tasks
//!
//! The CLI's tools are its child processes. `cancel_tools(all)` and
//! `interrupt(turn_and_tools)` send `SIGINT` to the CLI's descendants and never
//! to the CLI ([`super::cancel`]); `interrupt(turn_only)` only writes the
//! interrupt request. A complete `tool_call` of `Bash { run_in_background }` or
//! `Monitor` opens a background task ([`super::tasks`]); its process is claimed a
//! second later from the descendants that appeared since (else the one recent
//! descendant no other task owns, when the CLI forked before the first
//! reading), and every change to the table is followed by a complete `background_tasks` snapshot.

use std::collections::{HashMap, HashSet, VecDeque};
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use futures::{Stream, StreamExt};
use serde_json::{Value, json};
use tokio::sync::{Notify, RwLock, mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio_stream::wrappers::UnboundedReceiverStream;
use tracing::{debug, warn};

use super::cancel;
use super::control::{self, InboundControl, PermissionRequest};
use super::effort::{EffortState, Plan, launch_effort, models_of_initialize};
use super::input;
use super::map_events::{MapState, compaction_trigger, map_message, permission_event};
use super::options::{ClaudeCodeConfig, build_options, ignored_extension_keys};
use super::policy_map::{canonical_name, neutral_to_native, tool_category};
use super::tasks::{TaskTable, task_from_tool_call};
// The rule and the key of a consent about a SUBJECT (N23b): harness-neutral, shared with the
// native engine, which asks the same question through its own in-band channel.
use crate::agent::consent::{ConsentRoute, consent_key, consent_route};
use crate::agent::{
    AgentEvent, AgentProvider, AgentSession, BackgroundTaskStatus, CancelOutcome, CancelScope,
    Capabilities, CompactionInfo, CompactionPhase, CostBasis, EventStream, HealthStatus, HookReply,
    HookVerdict, InterruptOutcome, InterruptScope, ModelInfo, NotificationInfo, PermissionDecision,
    PermissionScope, PolicyMode, ProcessDiagnostic, PromptInfo, ProviderError, ProviderHealth,
    ProviderKind, QuestionAnswer, ReasoningEffort, ResumeToken, SessionHooks, SessionSpec,
    SessionStartInfo, StopInfo, SubagentStopInfo, TaskPhase, ToolCallInfo, ToolResultInfo,
    TurnInput, now_ms,
};
use crate::errors::SdkError;
use crate::interactive::{InteractiveClient, dispatch_hook_from_registry};
use crate::transport::remote::{RemoteProbe, probe_version};
use crate::transport::subprocess::{
    find_claude_cli, get_cli_version_in, get_cli_version_with_policy, min_cli_version,
};
use crate::types::{
    ClaudeCodeOptions, HookCallback, HookContext, HookInput, HookJSONOutput, HookMatcher,
    HookSpecificOutput, Message, PostToolUseHookSpecificOutput, PreToolUseHookSpecificOutput,
    SyncHookJSONOutput, UserPromptSubmitHookSpecificOutput,
};

/// Capacity of the out-of-band buffer (contract §9).
const OUT_OF_BAND_CAPACITY: usize = 1024;

/// Delay between the two readings of the CLI's descendants that attribute a
/// process to a background task (what the orchestrator's `async_pid_claim` did).
const PID_CLAIM_DELAY: Duration = Duration::from_secs(1);

/// How long `cancel_tools(task)` waits for a claim still in flight before it
/// decides the task has no known process.
const PID_CLAIM_WAIT: Duration = Duration::from_millis(2_500);

/// Margin over the time since the tool call was seen within which a descendant
/// already present at the first reading still counts as the task's: `etime`
/// is truncated to the second, and the call reaches the adapter a little after
/// the CLI printed it.
const PID_CLAIM_AGE_SLACK_SECS: u64 = 2;

/// Builds the client of a session from its options. The default spawns the CLI;
/// a test kit substitutes an in-memory transport.
pub type ClientFactory =
    Arc<dyn Fn(ClaudeCodeOptions) -> Result<InteractiveClient, SdkError> + Send + Sync>;

type HookRegistry = Arc<RwLock<HashMap<String, Arc<dyn HookCallback>>>>;
type MessageStream = Pin<Box<dyn Stream<Item = Result<Message, SdkError>> + Send + 'static>>;

/// The Claude Code CLI as an [`AgentProvider`].
#[derive(Clone)]
pub struct ClaudeCodeProvider {
    config: ClaudeCodeConfig,
    factory: Option<ClientFactory>,
    /// What the CLI said of its models, learned from the sessions opened so far.
    cli_models: CliModels,
}

/// The models of the last `initialize` answer, shared by the clones of a provider and its
/// sessions.
type CliModels = Arc<Mutex<Vec<ModelInfo>>>;

impl std::fmt::Debug for ClaudeCodeProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClaudeCodeProvider")
            .field("config", &self.config)
            .field("custom_client", &self.factory.is_some())
            .finish()
    }
}

impl Default for ClaudeCodeProvider {
    fn default() -> Self {
        Self::new(ClaudeCodeConfig::default())
    }
}

impl ClaudeCodeProvider {
    /// A provider that spawns the Claude Code CLI.
    pub fn new(config: ClaudeCodeConfig) -> Self {
        Self {
            config,
            factory: None,
            cli_models: CliModels::default(),
        }
    }

    /// A provider whose sessions run on a client built by `factory` instead of a
    /// spawned CLI: a replay transport in tests, or a transport of the host's own.
    /// The factory receives the options [`build_options`] produced, hooks included.
    pub fn with_client_factory(config: ClaudeCodeConfig, factory: ClientFactory) -> Self {
        Self {
            config,
            factory: Some(factory),
            cli_models: CliModels::default(),
        }
    }

    /// Configuration of the instance.
    pub fn config(&self) -> &ClaudeCodeConfig {
        &self.config
    }

    /// The models the CLI listed when a session opened, with the reasoning efforts each
    /// takes: empty until the first session that registers hooks has been answered
    /// (`initialize` is only sent then). Never spawns anything. [`AgentProvider::catalog`]
    /// keeps answering the configured models, completed with what this list knows.
    pub fn cli_models(&self) -> Vec<ModelInfo> {
        self.cli_models
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// The efforts the CLI said `model` takes; `None` when it said nothing of it. The
    /// `[1m]` of a long-context variant names the same model.
    fn cli_efforts(&self, model: &str) -> Option<Vec<ReasoningEffort>> {
        let plain = model.strip_suffix("[1m]").unwrap_or(model);
        let models = self
            .cli_models
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        [model, plain]
            .into_iter()
            .find_map(|id| models.iter().find(|info| info.id == id))
            .and_then(|info| info.supported_efforts.clone())
    }

    async fn start(
        &self,
        spec: SessionSpec,
        resume: Option<String>,
    ) -> Result<Arc<dyn AgentSession>, ProviderError> {
        spec.validate()?;
        let capabilities = self.capabilities(spec.model.as_deref());
        let mut options = build_options(&self.config, &spec, resume.as_deref())?;
        let core = Arc::new(Core::new(
            capabilities,
            self.config.cost_basis,
            Arc::clone(&self.cli_models),
        ));
        let effort = EffortState::new(launch_effort(&options.extra_args));
        let resumed = resume.is_some();
        if let Some(session_id) = resume {
            core.lock().session_id = Some(session_id);
        }
        if let Some(hooks) = &spec.hooks {
            options.hooks = Some(neutral_hooks(Arc::clone(hooks), &core));
        }
        let ignored = ignored_extension_keys(&spec);
        if !ignored.is_empty() {
            core.emit(AgentEvent::ProviderNotice {
                kind: "extension_ignored".to_owned(),
                data: json!({ "keys": ignored }),
            });
        }

        let mut client = match &self.factory {
            Some(factory) => factory(options)?,
            None => InteractiveClient::new(options)?,
        };
        client.connect().await?;
        // Everything the CLI says from here on is read by the pump.
        let wired = wire(&client, &core).await;
        let (messages, control_rx) = match wired {
            Ok(wired) => wired,
            Err(error) => {
                let _ = client.disconnect().await;
                return Err(error);
            },
        };
        let registry = client.hook_callbacks();
        let exit = client.exit_probe();
        let pid = client.child_pid().await;
        *core.cli_pid.lock().unwrap_or_else(PoisonError::into_inner) = pid;
        let pump = tokio::spawn(pump(
            Arc::clone(&core),
            messages,
            control_rx,
            registry,
            spec.hooks.clone(),
            exit,
        ));
        Ok(Arc::new(ClaudeCodeSession {
            core,
            client: tokio::sync::Mutex::new(client),
            hooks: spec.hooks.clone(),
            model: Mutex::new(
                spec.model
                    .clone()
                    .or_else(|| self.config.default_model.clone()),
            ),
            effort: Mutex::new(effort),
            turns: std::sync::atomic::AtomicU32::new(0),
            start_hook: Mutex::new(StartHook::default()),
            resumed,
            pid,
            machine: self
                .config
                .remote
                .as_ref()
                .map(crate::transport::remote::RemoteHost::machine),
            pump,
        }))
    }
}

/// Subscribes to the CLI's messages, takes its stdin and its control channel,
/// and registers the hooks.
async fn wire(
    client: &InteractiveClient,
    core: &Arc<Core>,
) -> Result<(MessageStream, Option<mpsc::Receiver<Value>>), ProviderError> {
    let messages = client
        .subscribe_messages()
        .await
        .ok_or_else(|| ProviderError::protocol("the transport exposes no message stream"))?;
    let stdin = client
        .clone_stdin_sender()
        .await
        .ok_or_else(|| ProviderError::protocol("the transport exposes no stdin"))?;
    *core.stdin.lock().unwrap_or_else(PoisonError::into_inner) = Some(stdin);
    client.initialize_hooks().await?;
    Ok((messages, client.take_sdk_control_receiver().await))
}

#[async_trait]
impl AgentProvider for ClaudeCodeProvider {
    fn id(&self) -> &str {
        &self.config.id
    }

    fn kind(&self) -> ProviderKind {
        ProviderKind::ClaudeCode
    }

    /// Whether the CLI is there, and its version. Never runs a login (A27).
    ///
    /// `cli_not_found` when the executable is missing; `degraded` with a
    /// `detail` when its version is below the SDK's minimum (recent models are
    /// gated on it); `ok` with the probed version otherwise, or with no version
    /// when the probe says nothing.
    async fn health(&self) -> ProviderHealth {
        if self.factory.is_some() {
            // No executable behind a custom client.
            return ProviderHealth::ok(None);
        }
        let version = if let Some(remote) = &self.config.remote {
            // The machine is asked through the same pinned channel a session uses.
            // Never a fallback to the local CLI: that would run somewhere else than
            // where the user chose.
            match probe_version(remote).await {
                RemoteProbe::Version(version) => version,
                RemoteProbe::CliMissing => {
                    return ProviderHealth::unavailable(ProviderError::CliNotFound {
                        program: format!("{} on {}", remote.cli, remote.machine()),
                    });
                },
                RemoteProbe::Unreachable(why) => {
                    return ProviderHealth::unavailable(ProviderError::unreachable(format!(
                        "{}: {why}",
                        remote.machine()
                    )));
                },
            }
        } else if let Some(context) = &self.config.health_context {
            match get_cli_version_in(
                self.config.cli_path.as_deref(),
                &self.config.env_policy,
                context,
            )
            .await
            {
                Ok(version) => version,
                Err(error) => {
                    // The shared resolver refuses a missing CONFIGURED name;
                    // keep that name in the health error rather than suggesting
                    // that a different/default `claude` was the one requested.
                    let error = match (self.config.cli_path.as_ref(), error) {
                        (Some(path), SdkError::CliNotFound { .. }) => ProviderError::CliNotFound {
                            program: path.display().to_string(),
                        },
                        (_, error) => error.into(),
                    };
                    return ProviderHealth::unavailable(error);
                },
            }
        } else {
            let path = match &self.config.cli_path {
                Some(path) => path.clone(),
                None => match find_claude_cli() {
                    Ok(path) => path,
                    Err(error) => return ProviderHealth::unavailable(error.into()),
                },
            };
            if !path.exists() {
                return ProviderHealth::unavailable(ProviderError::CliNotFound {
                    program: path.display().to_string(),
                });
            }
            get_cli_version_with_policy(&path, &self.config.env_policy).await
        };
        let minimum = min_cli_version();
        match version {
            Some(version) if version < minimum => ProviderHealth {
                status: HealthStatus::Degraded,
                version: Some(version.to_string()),
                detail: Some(format!(
                    "Claude CLI {version} is below the minimum {minimum}: recent models may be \
                     refused; upgrade with `claude update`"
                )),
                error: None,
                login_hint: None,
                checked_at_ms: now_ms(),
            },
            version => ProviderHealth::ok(version.map(|version| version.to_string())),
        }
    }

    async fn catalog(&self) -> Result<Vec<ModelInfo>, ProviderError> {
        let mut models = self.config.models.clone();
        for info in &mut models {
            if info.supported_efforts.is_none() {
                info.supported_efforts = self.cli_efforts(&info.id);
            }
        }
        Ok(models)
    }

    fn capabilities(&self, model: Option<&str>) -> Capabilities {
        let mut capabilities = self.config.capabilities(model);
        let model = model.or(self.config.default_model.as_deref());
        if model
            .and_then(|model| self.cli_efforts(model))
            .is_some_and(|efforts| efforts.is_empty())
        {
            capabilities.reasoning_effort = false;
        }
        capabilities
    }

    async fn open(&self, spec: SessionSpec) -> Result<Arc<dyn AgentSession>, ProviderError> {
        self.start(spec, None).await
    }

    async fn resume(
        &self,
        spec: SessionSpec,
        token: ResumeToken,
    ) -> Result<Arc<dyn AgentSession>, ProviderError> {
        let data = token.expect_kind(ProviderKind::ClaudeCode)?;
        // A CLI session lives in one user's home on one machine: resuming it
        // anywhere else would silently start a different conversation.
        let issued_on = data.get("machine").and_then(Value::as_str);
        let here = self
            .config
            .remote
            .as_ref()
            .map(crate::transport::remote::RemoteHost::machine);
        if issued_on != here.as_deref() {
            return Err(ProviderError::invalid(format!(
                "this session belongs to {}, not to {}",
                issued_on.unwrap_or("the local machine"),
                here.as_deref().unwrap_or("the local machine")
            )));
        }
        let session_id = data
            .get("session_id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .ok_or_else(|| ProviderError::invalid("resume token carries no session_id"))?
            .to_owned();
        self.start(spec, Some(session_id)).await
    }
}

// ---------------------------------------------------------------------------
// Shared state
// ---------------------------------------------------------------------------

/// A permission request waiting for its answer.
struct PendingPermission {
    /// Input of the tool, replayed when the answer carries none.
    input: Value,
    /// The CLI's suggestions for a lasting approval.
    suggestions: Option<Value>,
    /// The tool the CLI asks about: a consent is kept as `tool` (an ordinary approval) or
    /// `tool\u{0}subject` ([`consent_key`]).
    tool: String,
    /// What the ask is about when a HOOK sent it here (`HookVerdict::RequireConsent`, N23b):
    /// the origin, the host. `Some` makes the answer the harness's own — see [`answer_line`].
    subject: Option<String>,
}

/// A consent question the hook raised about one call, waiting for the CLI's own permission
/// request for that very call: the CLI's asking channel has no room for a subject, so the
/// façade carries it from the hook to the answer itself.
struct ConsentAsk {
    tool: String,
    input: Value,
    subject: String,
}

/// Unanswered consent asks kept at once: a hook that asked for a call the CLI never requested
/// leaves its entry behind, and a session must not grow on it.
const CONSENT_ASK_CAPACITY: usize = 8;

struct State {
    closed: bool,
    /// The CLI's message stream ended: the process is gone.
    dead: bool,
    /// How the CLI ended, once `dead` (a code, or 128 + the signal that killed it).
    exit_code: Option<i32>,
    /// Sink of the running turn; `Some` exactly while a turn is running.
    turn: Option<mpsc::UnboundedSender<AgentEvent>>,
    /// The input has not been dispatched. An interrupt at this point is local.
    preparing: Option<Arc<Notify>>,
    out_of_band: VecDeque<AgentEvent>,
    out_of_band_dropped: u64,
    out_of_band_taken: bool,
    map: MapState,
    pending: HashMap<String, PendingPermission>,
    /// What a person allowed for THIS session (N23b): a tool name for an ordinary approval, a
    /// [`consent_key`] (tool + subject) for one about an origin. The façade's own memory, never
    /// the CLI's settings: a `session` answer is a scope of the conversation, and the CLI's
    /// allow rules match looser forms than the subject the person was shown.
    approved: HashSet<String>,
    /// The consent questions raised by the hook and not yet matched to a permission request.
    consent_asks: Vec<ConsentAsk>,
    /// Identifiers of the `tool_call`s emitted so far.
    tool_calls: HashSet<String>,
    session_started: bool,
    session_id: Option<String>,
    /// The background tasks of the session (§4 `background_tasks`).
    tasks: TaskTable,
    /// Tasks whose process is being looked for (a claim in flight).
    claims: HashSet<String>,
    /// Tasks whose `cancel_tools` gave up waiting for a claim still in flight:
    /// the stop is replayed when the claim finds the process.
    stop_requested: HashSet<String>,
}

impl State {
    /// Routes the complete table of background tasks.
    fn route_tasks(&mut self) {
        let tasks = self.tasks.snapshot();
        self.route(AgentEvent::BackgroundTasks { tasks });
    }

    /// Sends the event to its one destination.
    fn route(&mut self, event: AgentEvent) {
        if self.closed {
            return;
        }
        if let AgentEvent::ToolCall { id, .. } = &event {
            self.tool_calls.insert(id.clone());
        }
        let Some(turn) = &self.turn else {
            self.push_out_of_band(event);
            return;
        };
        let terminal = event.is_terminal();
        // A dropped turn stream does not interrupt the turn: what is left of it
        // goes out of band.
        if let Err(mpsc::error::SendError(event)) = turn.send(event) {
            self.push_out_of_band(event);
        }
        if terminal {
            self.turn = None;
        }
    }

    fn push_out_of_band(&mut self, event: AgentEvent) {
        if self.out_of_band.len() >= OUT_OF_BAND_CAPACITY {
            self.out_of_band.pop_front();
            self.out_of_band_dropped += 1;
        }
        self.out_of_band.push_back(event);
    }
}

/// What the session, its pump and its hooks share. Holds no client, so a hook
/// callback (owned by the client's registry) can hold it without a cycle.
struct Core {
    capabilities: Capabilities,
    state: Mutex<State>,
    /// Wakes the out-of-band reader.
    wake: Notify,
    /// Stops the pump.
    shutdown: Notify,
    /// The CLI's stdin; `None` once the session is closed.
    stdin: Mutex<Option<mpsc::Sender<String>>>,
    /// Process identifier of the CLI; `None` behind a transport without a process.
    cli_pid: Mutex<Option<u32>>,
    /// The tasks answering `hook_callback` requests: tracked so `close` cancels
    /// a hook that never answers instead of leaking it.
    hook_tasks: Mutex<tokio::task::JoinSet<()>>,
    /// Our own control requests whose answer somebody waits for, by request identifier.
    awaited: Mutex<HashMap<String, oneshot::Sender<Value>>>,
    /// Where the models of the `initialize` answer go.
    cli_models: CliModels,
}

enum OutOfBandNext {
    Event(Box<AgentEvent>),
    Empty,
    End,
}

impl Core {
    fn new(capabilities: Capabilities, cost_basis: CostBasis, cli_models: CliModels) -> Self {
        Self {
            capabilities,
            state: Mutex::new(State {
                closed: false,
                dead: false,
                exit_code: None,
                turn: None,
                preparing: None,
                out_of_band: VecDeque::new(),
                out_of_band_dropped: 0,
                out_of_band_taken: false,
                map: MapState::with_cost_basis(cost_basis),
                pending: HashMap::new(),
                approved: HashSet::new(),
                consent_asks: Vec::new(),
                tool_calls: HashSet::new(),
                session_started: false,
                session_id: None,
                tasks: TaskTable::new(),
                claims: HashSet::new(),
                stop_requested: HashSet::new(),
            }),
            wake: Notify::new(),
            shutdown: Notify::new(),
            stdin: Mutex::new(None),
            cli_pid: Mutex::new(None),
            hook_tasks: Mutex::new(tokio::task::JoinSet::new()),
            awaited: Mutex::new(HashMap::new()),
            cli_models,
        }
    }

    fn awaited(&self) -> MutexGuard<'_, HashMap<String, oneshot::Sender<Value>>> {
        self.awaited.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Writes our own control requests in order and waits for their answers, with one
    /// deadline for the whole exchange including the initial launch read. One entry per
    /// request: the `response` object, or `None` if late or the CLI is gone.
    async fn ask(
        &self,
        requests: &[(String, String)],
        deadline: tokio::time::Instant,
    ) -> Vec<Option<Value>> {
        let mut receivers = Vec::with_capacity(requests.len());
        for (id, line) in requests {
            let (sender, receiver) = oneshot::channel();
            self.awaited().insert(id.clone(), sender);
            // A write that fails says the CLI is gone: nobody will answer, and the turn's
            // own input is what reports it.
            if self.write(line.clone()).await.is_err() {
                self.awaited().remove(id);
            }
            receivers.push(receiver);
        }
        let mut answers = Vec::with_capacity(requests.len());
        for receiver in receivers {
            answers.push(
                tokio::time::timeout_at(deadline, receiver)
                    .await
                    .ok()
                    .and_then(Result::ok),
            );
        }
        let mut awaited = self.awaited();
        for (id, _) in requests {
            awaited.remove(id);
        }
        answers
    }

    /// The CLI answered one of our own requests.
    fn on_response(&self, message: &Value) {
        if let Some(models) = models_of_initialize(message) {
            *self
                .cli_models
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = models;
        }
        if let Some((id, response)) = control::parse_response(message)
            && let Some(waiting) = self.awaited().remove(id)
        {
            let _ = waiting.send(response.clone());
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn cli_pid(&self) -> Option<u32> {
        *self.cli_pid.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Marks `killed` the tasks whose process is among `pids`, with a snapshot
    /// when something changed.
    fn mark_killed(&self, pids: &[u32]) {
        if pids.is_empty() {
            return;
        }
        let mut state = self.lock();
        if state.tasks.mark_killed(pids) > 0 {
            state.route_tasks();
            drop(state);
            self.wake.notify_waiters();
        }
    }

    /// Looks for the process of a background task started by `task_id`: the
    /// CLI's descendants are read now and again after [`PID_CLAIM_DELAY`]; the
    /// youngest newcomer is the task's. The CLI forks the tool right after it
    /// prints the call, often before the first reading: without a newcomer, the
    /// one recent descendant that no other task owns is the task's
    /// ([`cancel::claim_recent_pid`]). Runs on its own task so the pump never
    /// waits; needs a runtime, without one the pid simply stays unknown.
    fn schedule_pid_claim(self: &Arc<Self>, task_id: String, cli_pid: u32) {
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let seen = std::time::Instant::now();
        self.lock().claims.insert(task_id.clone());
        let core = Arc::clone(self);
        handle.spawn(async move {
            let before = cancel::descendant_pids(cli_pid).await;
            tokio::time::sleep(PID_CLAIM_DELAY).await;
            let after = cancel::descendant_rows(cli_pid).await;
            let max_age = seen.elapsed().as_secs() + PID_CLAIM_AGE_SLACK_SECS;
            core.finish_claim(&task_id, |taken| {
                let free = cancel::outside_of(&after, taken);
                cancel::claim_pid(&before, &free)
                    .or_else(|| cancel::claim_recent_pid(&free, max_age))
            })
            .await;
        });
    }

    /// Ends the claim of `task_id`: `choose` gets the pids of the other tasks
    /// and names the process, recorded on the task. A `cancel_tools` that gave
    /// up waiting meanwhile is replayed now: the subtree is signalled and the
    /// task is `killed`.
    async fn finish_claim(&self, task_id: &str, choose: impl FnOnce(&[u32]) -> Option<u32>) {
        let (claimed, stop) = {
            let mut state = self.lock();
            let taken: Vec<u32> = state
                .tasks
                .snapshot()
                .iter()
                .filter(|task| task.id != task_id)
                .filter_map(|task| task.pid)
                .collect();
            let claimed = choose(&taken);
            state.claims.remove(task_id);
            let stop = state.stop_requested.remove(task_id);
            match claimed {
                Some(pid) if state.tasks.set_pid(task_id, pid) => state.route_tasks(),
                Some(_) => {},
                None => debug!(%task_id, "no descendant of the CLI to attribute to the task"),
            }
            (claimed, stop)
        };
        self.wake.notify_waiters();
        if let (Some(pid), true) = (claimed, stop) {
            let killed = cancel::signal_subtree(pid).await;
            debug!(%task_id, ?killed, "stop replayed once the claim found the process");
            let mut state = self.lock();
            if state
                .tasks
                .set_status(task_id, BackgroundTaskStatus::Killed)
            {
                state.route_tasks();
            }
            drop(state);
            self.wake.notify_waiters();
        }
    }

    /// Waits for a claim in flight on `task_id`, at most [`PID_CLAIM_WAIT`].
    async fn await_pid_claim(&self, task_id: &str) {
        let deadline = tokio::time::Instant::now() + PID_CLAIM_WAIT;
        while self.lock().claims.contains(task_id) && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    fn emit(&self, event: AgentEvent) {
        self.lock().route(event);
        self.wake.notify_waiters();
    }

    /// Whether a person already allowed **this** tool on **this** subject for the session
    /// (N23b). Tool and subject together: a `session` answer for one origin never covers the
    /// next one.
    fn consented(&self, tool: &str, subject: &str) -> bool {
        self.lock().approved.contains(&consent_key(tool, subject))
    }

    /// Notes that the hook asked a person about `subject` for this exact call, so the CLI's
    /// permission request that follows is recognised as the consent answer it is: the CLI's
    /// asking channel carries a tool and its input, never a subject.
    fn note_consent_ask(&self, tool: &str, input: &Value, subject: &str) {
        let mut state = self.lock();
        if state.consent_asks.len() >= CONSENT_ASK_CAPACITY {
            state.consent_asks.remove(0);
        }
        state.consent_asks.push(ConsentAsk {
            tool: tool.to_owned(),
            input: input.clone(),
            subject: subject.to_owned(),
        });
    }

    /// The subject a hook asked about for this very call, taken out: one ask is answered once.
    fn take_consent_ask(state: &mut State, tool: &str, input: &Value) -> Option<String> {
        let index = state
            .consent_asks
            .iter()
            .position(|ask| ask.tool == tool && ask.input == *input)?;
        Some(state.consent_asks.remove(index).subject)
    }

    /// `Closed` after `close()`, `ProcessExited` once the CLI is gone.
    fn check_usable(state: &State) -> Result<(), ProviderError> {
        if state.closed {
            Err(ProviderError::Closed)
        } else if state.dead {
            Err(ProviderError::ProcessExited {
                code: state.exit_code,
            })
        } else {
            Ok(())
        }
    }

    /// Writes one line to the CLI's stdin.
    async fn write(&self, line: String) -> Result<(), ProviderError> {
        let stdin = self
            .stdin
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let Some(stdin) = stdin else {
            return Err(ProviderError::Closed);
        };
        stdin
            .send(line)
            .await
            .map_err(|_| ProviderError::ProcessExited { code: None })
    }

    /// One message of the CLI: projected, post-processed, routed.
    fn on_message(self: &Arc<Self>, message: &Message) {
        let mut state = self.lock();
        let mut events = map_message(message, &mut state.map);
        if !self.capabilities.background_tasks
            && let Message::System { subtype, data } = message
            && matches!(
                subtype.as_str(),
                "task_started"
                    | "task_progress"
                    | "task_updated"
                    | "task_notification"
                    | "background_tasks_changed"
            )
        {
            // Capability absent (§5): no `task_update` nor `background_tasks`.
            // The payload is not lost, it travels as a notice.
            events = vec![AgentEvent::ProviderNotice {
                kind: subtype.clone(),
                data: data.clone(),
            }];
        }
        let tasks = self.capabilities.background_tasks;
        let mut claims: Vec<String> = Vec::new();
        for event in events {
            // What the event does to the table of background tasks (A5); the
            // snapshot that follows the event is routed after it.
            let mut snapshot_after = false;
            let event = match event {
                AgentEvent::ToolCall {
                    ref id,
                    ref name,
                    ref input,
                    input_complete: true,
                    ref parent,
                    ..
                } if tasks => {
                    if let Some(task) =
                        task_from_tool_call(id, name, input, parent.as_deref(), now_ms())
                    {
                        state.tasks.start(task);
                        snapshot_after = true;
                        claims.push(id.clone());
                    }
                    event
                },
                AgentEvent::BackgroundTasks { tasks: reported } if tasks => {
                    // The CLI's own report, merged: the snapshot IS the event.
                    state.tasks.merge(reported);
                    AgentEvent::BackgroundTasks {
                        tasks: state.tasks.snapshot(),
                    }
                },
                AgentEvent::TaskUpdate {
                    phase: TaskPhase::Notification,
                    ref task_id,
                    ref tool_call_id,
                    ref status,
                    ..
                } if tasks => {
                    snapshot_after = state.tasks.apply_notification(
                        task_id.as_deref(),
                        tool_call_id.as_deref(),
                        status.as_deref(),
                    );
                    event
                },
                AgentEvent::SessionStarted {
                    provider_session_id,
                    ..
                } if state.session_started => {
                    // At most one `session_started` per process (§4, invariant 5):
                    // the CLI repeats `init`, the repeats travel as notices.
                    if let Some(id) = provider_session_id.filter(|id| !id.is_empty()) {
                        state.session_id = Some(id);
                    }
                    let Message::System { subtype, data } = message else {
                        continue;
                    };
                    AgentEvent::ProviderNotice {
                        kind: subtype.clone(),
                        data: data.clone(),
                    }
                },
                AgentEvent::SessionStarted {
                    ref provider_session_id,
                    ..
                } => {
                    state.session_started = true;
                    if let Some(id) = provider_session_id.as_ref().filter(|id| !id.is_empty()) {
                        state.session_id = Some(id.clone());
                    }
                    event
                },
                AgentEvent::Done {
                    ref provider_session_id,
                    ..
                } => {
                    if let Some(id) = provider_session_id.as_ref().filter(|id| !id.is_empty()) {
                        state.session_id = Some(id.clone());
                    }
                    event
                },
                other => other,
            };
            state.route(event);
            if snapshot_after {
                state.route_tasks();
            }
        }
        drop(state);
        self.wake.notify_waiters();
        if let Some(cli_pid) = self.cli_pid() {
            for task_id in claims {
                self.schedule_pid_claim(task_id, cli_pid);
            }
        }
    }

    /// The CLI's message stream ended without `close()`: the process is gone.
    fn on_process_exit(&self, code: Option<i32>) {
        let mut state = self.lock();
        if state.closed || state.dead {
            return;
        }
        if code.is_some() {
            tracing::info!(
                exit = %crate::agent::error::describe_exit_code(code),
                "Claude Code CLI ended"
            );
        }
        state.route(AgentEvent::Error {
            error: ProviderError::ProcessExited { code },
        });
        state.exit_code = code;
        state.dead = true;
        state.pending.clear();
        state.consent_asks.clear();
        drop(state);
        self.awaited().clear();
        self.wake.notify_waiters();
    }

    /// A `can_use_tool` request: a question the adapter unblocks itself, or a
    /// permission to ask.
    async fn on_permission_request(&self, mut request: PermissionRequest) {
        let question = request.is_question();
        {
            let mut state = self.lock();
            if !question {
                // §4, invariant 2: a `tool_call_id` names a call already emitted.
                // The CLI prints the call before it asks; if it did not, the link
                // is dropped rather than left dangling.
                if request
                    .tool_use_id
                    .as_ref()
                    .is_some_and(|id| !state.tool_calls.contains(id))
                {
                    request.tool_use_id = None;
                }
                // The tool name the CLI names is the one the hook saw (`pre.tool_name`), so a
                // consent question raised for this very call is found by tool AND input.
                let subject =
                    Core::take_consent_ask(&mut state, &request.tool_name, &request.input);
                state.pending.insert(
                    request.request_id.clone(),
                    PendingPermission {
                        input: request.input.clone(),
                        suggestions: request.permission_suggestions.clone(),
                        tool: request.tool_name.clone(),
                        subject,
                    },
                );
            }
            let event = permission_event(&request, &state.map);
            state.route(event);
        }
        self.wake.notify_waiters();
        if question {
            // §15.6: the question is posed and the turn ends on it; the user's answer
            // comes as the next turn. Not an `allow`: that would let the model go on
            // as if the user had not answered.
            let line = control::permission_deny(
                &request.request_id,
                Some(control::QUESTION_POSED_MESSAGE),
            );
            if let Err(error) = self.write(line).await {
                warn!(%error, "AskUserQuestion could not be closed");
                return;
            }
            // The turn ends on the question, as the native engine ends it (A45). A refusal alone
            // does not end it: the CLI calls the model again with the refusal, and the model goes
            // on for a while. The interrupt ends the turn; the tools of the step are not signalled
            // (`turn_only`), and the CLI's `result` closes the turn as an interruption.
            //
            // That interruption is OURS, and the host must not read it as a stop of the person:
            // `ended_on_question` turns that `result` into a completed turn, as the native
            // engine's is. Reported as `Interrupted`, every host that closes an open question on
            // an interruption killed the card 8 ms after it appeared — measured 2026-11-24 on
            // the orchestrator (session 76faba47, events 39613-39618), where the answer then had
            // to be typed by hand ("Cette question ne peut plus être répondue").
            self.lock().map.set_interrupt_requested(true);
            self.lock().map.set_ended_on_question(true);
            if let Err(error) = self.write(control::interrupt()).await {
                self.lock().map.set_interrupt_requested(false);
                self.lock().map.set_ended_on_question(false);
                warn!(%error, "the turn could not be ended on the question");
            }
        }
    }

    fn next_out_of_band(&self) -> OutOfBandNext {
        let mut state = self.lock();
        if state.out_of_band_dropped > 0 {
            let dropped = std::mem::take(&mut state.out_of_band_dropped);
            return OutOfBandNext::Event(Box::new(AgentEvent::ProviderNotice {
                kind: "lagged".to_owned(),
                data: json!({ "dropped": dropped }),
            }));
        }
        match state.out_of_band.pop_front() {
            Some(event) => OutOfBandNext::Event(Box::new(event)),
            None if state.closed => OutOfBandNext::End,
            None => OutOfBandNext::Empty,
        }
    }
}

// ---------------------------------------------------------------------------
// Pump
// ---------------------------------------------------------------------------

async fn next_control(control: &mut Option<mpsc::Receiver<Value>>) -> Option<Value> {
    match control {
        Some(receiver) => receiver.recv().await,
        None => std::future::pending().await,
    }
}

/// How long the pump waits for the exit code once the CLI's output has ended.
const EXIT_CODE_WAIT: std::time::Duration = std::time::Duration::from_millis(500);

/// The one task of a session that reads the CLI.
async fn pump(
    core: Arc<Core>,
    mut messages: MessageStream,
    mut control_rx: Option<mpsc::Receiver<Value>>,
    registry: HookRegistry,
    hooks: Option<Arc<dyn SessionHooks>>,
    exit: crate::interactive::ExitProbe,
) {
    loop {
        tokio::select! {
            biased;
            () = core.shutdown.notified() => break,
            // Messages first: what the CLI printed before a control request is
            // emitted before what that request becomes.
            next = messages.next() => match next {
                Some(Ok(message)) => core.on_message(&message),
                Some(Err(error)) => core.emit(AgentEvent::Error { error: error.into() }),
                None => {
                    // How it ended (a code, or 128 + the signal that killed it):
                    // « exited unexpectedly » alone made a kill from outside look
                    // like a crash of the session.
                    let code = exit.wait_code(EXIT_CODE_WAIT).await;
                    core.on_process_exit(code);
                    break;
                },
            },
            request = next_control(&mut control_rx) => match request {
                Some(request) => on_control(&core, request, &registry, hooks.as_ref()).await,
                None => control_rx = None,
            },
        }
    }
    debug!("Claude Code session pump ended");
}

async fn on_control(
    core: &Arc<Core>,
    message: Value,
    registry: &HookRegistry,
    hooks: Option<&Arc<dyn SessionHooks>>,
) {
    match control::parse_inbound(&message) {
        InboundControl::CanUseTool(request) => {
            // Claude Code's `Notification` of type `permission_prompt`: the CLI sends none to
            // SDK callbacks for a `can_use_tool` (measured on 2.1.296), the façade tells the
            // host itself, without waiting for it, as the native harness does.
            if let Some(hooks) = hooks
                && !request.is_question()
            {
                let hooks = Arc::clone(hooks);
                let info = NotificationInfo::permission_prompt(&request.tool_name);
                tokio::spawn(async move {
                    let _ = tokio::time::timeout(HOOK_TIMEOUT, hooks.notification(&info)).await;
                });
            }
            core.on_permission_request(request).await
        },
        InboundControl::HookCallback { request_id } => {
            // A hook may take its time (it calls the host): it must not hold
            // back the events of the turn.
            let registry = Arc::clone(registry);
            let mut tasks = core
                .hook_tasks
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            // Reap the finished ones so the set stays as small as the hooks in flight.
            while tasks.try_join_next().is_some() {}
            let core = Arc::clone(core);
            tasks.spawn(async move {
                let Some(result) = dispatch_hook_from_registry(&message, &registry).await else {
                    // The CLI and the registry disagree on what was registered:
                    // worth a warning, not an invented answer.
                    warn!(%request_id, "hook callback for an unknown callback id: not answered");
                    return;
                };
                if let Err(error) = core
                    .write(control::hook_response(&request_id, &result))
                    .await
                {
                    warn!(%request_id, %error, "hook response could not be written");
                }
            });
        },
        // The answer to one of our own requests, or a subtype this adapter does not
        // handle.
        InboundControl::Other => core.on_response(&message),
    }
}

// ---------------------------------------------------------------------------
// Hooks
// ---------------------------------------------------------------------------

/// What a `session` answer about a subject is remembered under, if any (N23b): the consent key of
/// the tool and its subject, or `None` when the answer is not a session approval about a subject
/// (an ordinary tool approval stays the CLI's and the backend's business).
fn session_consent(pending: &PendingPermission, decision: &PermissionDecision) -> Option<String> {
    match (decision, &pending.subject) {
        (
            PermissionDecision::Allow {
                scope: PermissionScope::Session,
                ..
            },
            Some(subject),
        ) => Some(consent_key(&pending.tool, subject)),
        _ => None,
    }
}

/// The line answering the CLI's permission request `pending` with `decision`, and whether the
/// turn must be interrupted. Pure, so the rule is tested without a CLI.
///
/// Two rules, in order:
///
/// * An answer about a SUBJECT (a hook asked a human about an origin, N23b) is the harness's own,
///   never the CLI's. Nothing is promoted into the CLI's settings, which hold rules about a WHOLE
///   tool: allowing `WebSearch` there would open every engine and every later page, where the
///   person answered about one origin. A `session` answer is remembered by `answer_permission`
///   for that tool and that subject; an `always` answer was already written by the orchestrator
///   in the project's consent document — one store, the one the settings route writes. The call
///   runs, once.
/// * Otherwise the CLI's own suggestions carry the scope (`once`/`session`/`always`), and a scope
///   it gave no suggestion for is `Unsupported` rather than silently downgraded to a plain allow.
fn answer_line(
    request_id: &str,
    pending: &PendingPermission,
    decision: &PermissionDecision,
) -> Result<(String, bool), ProviderError> {
    match decision {
        PermissionDecision::Allow {
            scope,
            updated_input,
        } => {
            // No replacement: the original input is replayed (§15.1).
            let input = updated_input.as_ref().unwrap_or(&pending.input);
            if pending.subject.is_some() {
                return Ok((control::permission_allow(request_id, input), false));
            }
            let destination = match scope {
                PermissionScope::Session => Some("session"),
                PermissionScope::Always => Some("localSettings"),
                _ => None,
            };
            let updates = destination.and_then(|destination| {
                control::scoped_permission_updates(pending.suggestions.as_ref(), destination)
            });
            // Session/Always without CLI suggestions: the scope cannot be honoured — the CLI gave
            // no `permission_suggestions` to promote. The caller re-inserts the request so it can
            // be retried with `Once`, and the answer is a typed error, never a silent allow.
            if destination.is_some() && updates.is_none() {
                return Err(ProviderError::unsupported("permission_scope"));
            }
            Ok((
                match updates {
                    Some(updates) => {
                        control::permission_allow_with_updates(request_id, input, &updates)
                    },
                    None => control::permission_allow(request_id, input),
                },
                false,
            ))
        },
        PermissionDecision::Deny { message, interrupt } => Ok((
            control::permission_deny(request_id, message.as_deref()),
            *interrupt,
        )),
        // `PermissionDecision` is `#[non_exhaustive]`.
        #[allow(unreachable_patterns)]
        _ => Err(ProviderError::unsupported("permission_decision")),
    }
}

/// The one callback registered for `PreToolUse`, `PostToolUse` and `PreCompact`:
/// it calls the host's neutral [`SessionHooks`] and translates the verdict.
struct NeutralHook {
    hooks: Arc<dyn SessionHooks>,
    core: Arc<Core>,
}

fn tool_call_info(id: Option<&str>, name: &str, input: &Value) -> ToolCallInfo {
    ToolCallInfo {
        id: id.map(str::to_owned),
        name: name.to_owned(),
        canonical: canonical_name(name),
        category: tool_category(name),
        input: input.clone(),
    }
}

fn sync_output(specific: Option<HookSpecificOutput>) -> HookJSONOutput {
    HookJSONOutput::Sync(SyncHookJSONOutput {
        hook_specific_output: specific,
        ..SyncHookJSONOutput::default()
    })
}

#[async_trait]
impl HookCallback for NeutralHook {
    async fn execute(
        &self,
        input: &HookInput,
        tool_use_id: Option<&str>,
        _context: &HookContext,
    ) -> Result<HookJSONOutput, SdkError> {
        match input {
            HookInput::PreToolUse(pre) => {
                let call = tool_call_info(tool_use_id, &pre.tool_name, &pre.tool_input);
                let decided = |decision: Option<&str>, reason, updated_input, context| {
                    sync_output(Some(HookSpecificOutput::PreToolUse(
                        PreToolUseHookSpecificOutput {
                            permission_decision: decision.map(str::to_owned),
                            permission_decision_reason: reason,
                            updated_input,
                            additional_context: context,
                        },
                    )))
                };
                Ok(match self.hooks.before_tool(&call).await {
                    HookVerdict::Deny { reason } => decided(Some("deny"), Some(reason), None, None),
                    HookVerdict::ReplaceInput(input) => decided(None, None, Some(input), None),
                    HookVerdict::AddContext(context) => decided(None, None, None, Some(context)),
                    // A hook asks a human to consent to a SUBJECT (N23b): the origin a call would
                    // reach. The rule is the native harness's (`consent_route`), applied to this
                    // façade's own asking channel — the CLI's permission flow, which is the only
                    // one Claude Code has.
                    //
                    // `ask` is the CLI's "a human decides": it turns into the CLI's own permission
                    // prompt, which this adapter relays as a `permission_request` and the
                    // orchestrator shows as a consent card. The subject travels in the façade
                    // (`note_consent_ask`), because the CLI's request carries a tool and its
                    // input, never a subject; `answer_line` then keeps the answer where it
                    // belongs.
                    //
                    // Never `Continue` (that would be a silent allow) and never `allow` unless a
                    // person already answered `session` for this very tool and subject.
                    HookVerdict::RequireConsent { subject, reason } => {
                        match consent_route(
                            self.core.consented(&call.name, &subject),
                            self.core.capabilities.interactive_permissions,
                        ) {
                            ConsentRoute::Approved => decided(Some("allow"), None, None, None),
                            ConsentRoute::Ask => {
                                self.core
                                    .note_consent_ask(&call.name, &call.input, &subject);
                                decided(Some("ask"), Some(reason), None, None)
                            },
                            ConsentRoute::Refused => {
                                decided(Some("deny"), Some(reason), None, None)
                            },
                        }
                    },
                    // `Continue`, and any verdict a later contract adds.
                    _ => sync_output(None),
                })
            },
            HookInput::PostToolUse(post) => {
                let result = ToolResultInfo {
                    call: tool_call_info(tool_use_id, &post.tool_name, &post.tool_input),
                    output: post.tool_response.clone(),
                    is_error: post
                        .tool_response
                        .get("is_error")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                };
                Ok(match self.hooks.after_tool(&result).await {
                    Some(context) => sync_output(Some(HookSpecificOutput::PostToolUse(
                        PostToolUseHookSpecificOutput {
                            additional_context: Some(context),
                        },
                    ))),
                    None => sync_output(None),
                })
            },
            HookInput::PreCompact(compact) => {
                self.core.emit(AgentEvent::Compaction {
                    phase: CompactionPhase::Started,
                    trigger: Some(compaction_trigger(Some(&compact.trigger))),
                    pre_tokens: None,
                });
                let info = CompactionInfo {
                    trigger: compact.trigger.clone(),
                    custom_instructions: compact.custom_instructions.clone(),
                };
                // The CLI appends a `PreCompact` callback's `systemMessage` to
                // the compaction's custom instructions. It ignores `reason`, and
                // it rejects `hookSpecificOutput` (no `PreCompact` variant).
                // Measured on Claude Code 2.1.295 (M2c).
                let instructions = self.hooks.before_compaction(&info).await;
                // Contract v8: the CLI writes the summary with the session's model and has no
                // way to name another (measured on 2.1.296,
                // `tests/parity/claude-code-2.1.296/compaction-model-2026-10-18/`). A model
                // the host names is said to be ignored; the compaction goes on, no error.
                let directive = self.hooks.compaction_directive(&info).await;
                if let Some(model) = directive.model_other_than("") {
                    self.core.emit(AgentEvent::ProviderNotice {
                        kind: "compaction_model_ignored".to_owned(),
                        data: json!({
                            "provider": "claude_code",
                            "trigger": compact.trigger,
                            "model": model,
                            "capability": "compaction_model",
                        }),
                    });
                }
                Ok(match instructions {
                    Some(instructions) if !instructions.trim().is_empty() => {
                        HookJSONOutput::Sync(SyncHookJSONOutput {
                            system_message: Some(instructions),
                            ..SyncHookJSONOutput::default()
                        })
                    },
                    _ => sync_output(None),
                })
            },
            // Contract v7: the CLI's own events, answered with the fields it reads (measured on
            // 2.1.296, `tests/parity/claude-code-2.1.296/hooks-2026-10-18/`).
            HookInput::UserPromptSubmit(submit) => {
                let reply = self
                    .hooks
                    .user_prompt_submit(&PromptInfo::new(submit.prompt.clone()))
                    .await;
                self.system_message("user_prompt_submit", &reply);
                if let Some(reason) = reply.block_reason() {
                    // The CLI then ends the turn itself, with no request and a result that
                    // names the reason; the notice is the native harness's.
                    self.core.emit(AgentEvent::ProviderNotice {
                        kind: "prompt_blocked".to_owned(),
                        data: json!({
                            "provider": "claude_code",
                            "hook": "user_prompt_submit",
                            "reason": reason,
                        }),
                    });
                }
                Ok(reply_output(
                    &reply,
                    reply.context_text().map(|context| {
                        HookSpecificOutput::UserPromptSubmit(UserPromptSubmitHookSpecificOutput {
                            additional_context: Some(context.to_owned()),
                        })
                    }),
                ))
            },
            HookInput::Stop(stop) => {
                let info =
                    StopInfo::new(stop.stop_hook_active, stop.last_assistant_message.clone());
                let reply = self.hooks.before_stop(&info).await;
                self.system_message("before_stop", &reply);
                Ok(reply_output(&reply, None))
            },
            HookInput::SubagentStop(stop) => {
                let mut info = SubagentStopInfo::new(
                    stop.stop_hook_active,
                    stop.last_assistant_message.clone(),
                );
                info.agent_id = stop.agent_id.clone();
                info.agent_type = stop.agent_type.clone();
                let reply = self.hooks.before_subagent_stop(&info).await;
                self.system_message("before_subagent_stop", &reply);
                Ok(reply_output(&reply, None))
            },
            HookInput::Notification(notification) => {
                // The façade tells of a permission prompt itself (`on_control`): the CLI does
                // not send one to SDK callbacks (measured), and if a later CLI does, it is not
                // told twice.
                if notification.notification_type != "permission_prompt" {
                    let mut info = NotificationInfo::new(
                        notification.notification_type.clone(),
                        notification.message.clone(),
                    );
                    info.title = notification.title.clone();
                    self.hooks.notification(&info).await;
                }
                Ok(sync_output(None))
            },
            // Not registered by this adapter.
            _ => Ok(sync_output(None)),
        }
    }
}

impl NeutralHook {
    /// Shows a hook's `system_message` to the user, under the same notice as the native
    /// harness (the CLI also prints its own "<Event> says: …" line).
    fn system_message(&self, hook: &str, reply: &HookReply) {
        if let Some(message) = reply.system_text() {
            self.core.emit(AgentEvent::ProviderNotice {
                kind: "hook_system_message".to_owned(),
                data: json!({ "provider": "claude_code", "hook": hook, "message": message }),
            });
        }
    }
}

/// A neutral [`HookReply`] as the CLI reads it: `decision: "block"` + `reason`, `systemMessage`,
/// and the event's own output.
fn reply_output(reply: &HookReply, specific: Option<HookSpecificOutput>) -> HookJSONOutput {
    let reason = reply.block_reason();
    HookJSONOutput::Sync(SyncHookJSONOutput {
        decision: reason.map(|_| "block".to_owned()),
        reason: reason.map(str::to_owned),
        system_message: reply.system_text().map(str::to_owned),
        hook_specific_output: specific,
        ..SyncHookJSONOutput::default()
    })
}

/// The hook map of a session that carries neutral hooks: one matcher without
/// criteria for each event the CLI sends to SDK callbacks (`SessionStart` is not one of
/// them, measured: the façade asks `session_start` itself, `ClaudeCodeSession::session_start`).
fn neutral_hooks(
    hooks: Arc<dyn SessionHooks>,
    core: &Arc<Core>,
) -> HashMap<String, Vec<HookMatcher>> {
    let callback: Arc<dyn HookCallback> = Arc::new(NeutralHook {
        hooks,
        core: Arc::clone(core),
    });
    [
        "PreToolUse",
        "PostToolUse",
        "PreCompact",
        "UserPromptSubmit",
        "Stop",
        "SubagentStop",
        "Notification",
    ]
    .into_iter()
    .map(|event| {
        (
            event.to_owned(),
            vec![HookMatcher {
                matcher: None,
                hooks: vec![Arc::clone(&callback)],
            }],
        )
    })
    .collect()
}

// ---------------------------------------------------------------------------
// Session
// ---------------------------------------------------------------------------

/// A live Claude Code session.
struct ClaudeCodeSession {
    core: Arc<Core>,
    /// Serializes input with a following interrupt and disconnect.
    client: tokio::sync::Mutex<InteractiveClient>,
    /// The host's hooks, for `before_turn` (the tool and compaction hooks go
    /// through the CLI's hook protocol).
    hooks: Option<Arc<dyn SessionHooks>>,
    /// Model the next turn runs on, as far as this side knows: the spec's, then
    /// what `set_model` and the directives asked for.
    model: Mutex<Option<String>>,
    /// The reasoning effort asked, and what the CLI holds (contract v13).
    effort: Mutex<EffortState>,
    /// Turns started so far.
    turns: std::sync::atomic::AtomicU32,
    /// The `session_start` hook: asked before the first turn, its context sent with the
    /// first message that reaches the CLI.
    start_hook: Mutex<StartHook>,
    /// Whether the session was resumed (`session_start` source `resume`).
    resumed: bool,
    /// Process identifier of the CLI. Diagnostic only.
    pid: Option<u32>,
    /// The machine the CLI runs on (`user@host:port`), `None` when local. A session
    /// identifier only means something on the machine that produced it.
    machine: Option<String>,
    pump: JoinHandle<()>,
}

impl Drop for ClaudeCodeSession {
    fn drop(&mut self) {
        // The pump holds the shared state; the transport kills the CLI when the
        // client is dropped with the session.
        self.pump.abort();
    }
}

impl ClaudeCodeSession {
    fn usable(&self) -> Result<(), ProviderError> {
        Core::check_usable(&self.core.lock())
    }

    /// Asks the `session_start` hook once, before the first turn, and returns what it added
    /// that no message has carried to the CLI yet. The CLI does not send `SessionStart` to SDK
    /// callbacks (measured on 2.1.296), so the façade asks it itself, as the native harness
    /// does; its context opens the first message, its `system_message` is a notice.
    async fn session_start(&self) -> Option<String> {
        let hooks = self.hooks.as_ref()?;
        let asked = std::mem::replace(
            &mut self
                .start_hook
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .asked,
            true,
        );
        if !asked {
            let source = if self.resumed { "resume" } else { "startup" };
            let info = SessionStartInfo::new(source);
            match tokio::time::timeout(HOOK_TIMEOUT, hooks.session_start(&info)).await {
                Ok(reply) => {
                    if let Some(message) = reply.system_text() {
                        self.core.emit(AgentEvent::ProviderNotice {
                            kind: "hook_system_message".to_owned(),
                            data: json!({
                                "provider": "claude_code",
                                "hook": "session_start",
                                "message": message,
                            }),
                        });
                    }
                    if let Some(context) = reply.context_text() {
                        self.start_hook
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .context = Some(context.to_owned());
                    }
                },
                Err(_) => self.core.emit(AgentEvent::ProviderNotice {
                    kind: "hook_timeout".to_owned(),
                    data: json!({ "provider": "claude_code", "hook": "session_start" }),
                }),
            }
        }
        self.start_hook
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .context
            .clone()
    }

    /// Asks the host which model the turn runs on (`SessionHooks::before_turn`).
    /// Another model: `set_model` is written to the CLI before the input, and a
    /// `model_changed` opens the turn. Nothing to ask, nothing said, the current
    /// model, or a hook that does not answer in time: nothing happens. Returns
    /// the effort the hook asks of this turn, for [`Self::settle_effort`].
    async fn before_turn(
        &self,
        input_chars: usize,
    ) -> Result<Option<ReasoningEffort>, ProviderError> {
        // Whatever an earlier turn left without a `result` is not this turn's prompt.
        self.core.lock().map.begin_turn();
        let Some(hooks) = &self.hooks else {
            return Ok(None);
        };
        let index = self.turns.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let current = self
            .model
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let mut ctx = crate::agent::TurnContext::new(index, current.clone().unwrap_or_default());
        ctx.input_chars = input_chars;
        // The prompt of the previous turn's last API call (not the turn's summed usage).
        ctx.context_tokens = self.core.lock().map.context_tokens();
        let directive = match tokio::time::timeout(HOOK_TIMEOUT, hooks.before_turn(&ctx)).await {
            Ok(directive) => directive,
            Err(_) => {
                self.core.emit(AgentEvent::ProviderNotice {
                    kind: "hook_timeout".to_owned(),
                    data: json!({ "provider": "claude_code", "hook": "before_turn" }),
                });
                return Ok(None);
            },
        };
        let effort = directive.reasoning_effort;
        let Some(model) = directive.model else {
            return Ok(effort);
        };
        if model.trim().is_empty() || current.as_deref() == Some(model.as_str()) {
            return Ok(effort);
        }
        self.core.write(control::set_model(&model)).await?;
        *self.model.lock().unwrap_or_else(PoisonError::into_inner) = Some(model.clone());
        self.core.emit(AgentEvent::ModelChanged { model });
        Ok(effort)
    }

    /// Puts the CLI on the effort of the turn about to start (contract v13): the
    /// directive's for this turn alone, else the session's, else what the CLI was launched
    /// with. Written before the input and only when it changes, then read back, and said
    /// with `reasoning_effort_applied` or `reasoning_effort_ignored`. Never an error: the
    /// turn runs whatever the CLI answers, after a bounded wait. No effort was ever asked:
    /// nothing is written.
    async fn settle_effort(&self, directive: Option<ReasoningEffort>) {
        let model = self
            .model
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let (plan, wait) = {
            let effort = self.effort();
            (effort.plan(directive, model.as_deref()), effort.wait())
        };
        match plan {
            Plan::Nothing => {},
            Plan::Say(event) => self.core.emit(*event),
            Plan::Write(exchange) => {
                let deadline = tokio::time::Instant::now() + wait;
                let (probe, rest) = exchange
                    .requests
                    .split_at(usize::from(exchange.launch_read.is_some()));
                let mut answers = self.core.ask(probe, deadline).await;
                let refused = self
                    .effort()
                    .begin_write(&exchange, answers.first().and_then(Option::as_ref));
                if let Some(event) = refused {
                    self.core.emit(event);
                    return;
                }
                answers.extend(self.core.ask(rest, deadline).await);
                let event = self.effort().settle(&exchange, model.as_deref(), &answers);
                self.core.emit(event);
            },
        }
    }

    fn effort(&self) -> MutexGuard<'_, EffortState> {
        self.effort.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Until the input is dispatched this future owns the reservation and the only pending
/// control exchange. Dropping it must leave the session usable, even mid-read.
struct PreparingTurn<'a> {
    core: &'a Core,
    armed: bool,
}

impl Drop for PreparingTurn<'_> {
    fn drop(&mut self) {
        if self.armed {
            let mut state = self.core.lock();
            self.core.awaited().clear();
            state.preparing = None;
            state.turn = None;
        }
    }
}

/// The `session_start` hook of a session, on the façade.
#[derive(Default)]
struct StartHook {
    /// Whether it was asked (once per session).
    asked: bool,
    /// What it added for the model, until a message carries it to the CLI.
    context: Option<String>,
}

/// How long a `before_turn` hook may take before the turn goes on without it.
const HOOK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

#[async_trait]
impl AgentSession for ClaudeCodeSession {
    fn capabilities(&self) -> &Capabilities {
        &self.core.capabilities
    }

    fn resume_token(&self) -> Option<ResumeToken> {
        let session_id = self.core.lock().session_id.clone()?;
        Some(match &self.machine {
            None => ResumeToken::claude_code_session(session_id),
            Some(machine) => ResumeToken::new(
                ProviderKind::ClaudeCode,
                1,
                json!({ "session_id": session_id, "machine": machine }),
            ),
        })
    }

    async fn send_turn(&self, input: TurnInput) -> Result<EventStream, ProviderError> {
        let stopped = Arc::new(Notify::new());
        let (receiver, blocks) = {
            let mut state = self.core.lock();
            Core::check_usable(&state)?;
            if state.turn.is_some() || state.preparing.is_some() {
                return Err(ProviderError::TurnInProgress);
            }
            if input.has_images() && !self.core.capabilities.images {
                return Err(ProviderError::unsupported("images"));
            }
            // A turn with an image is checked before it opens: refused, nothing
            // is written and no turn is running.
            let blocks = if input.has_images() {
                Some(input::content_blocks(&input)?)
            } else {
                None
            };
            let (sender, receiver) = mpsc::unbounded_channel();
            state.turn = Some(sender);
            state.preparing = Some(Arc::clone(&stopped));
            state.map.set_interrupt_requested(false);
            // A turn ends without a `result` more often than it looks: a question arriving
            // OUT of turn (the interrupt then ends nothing), a lost `result` (the stream's
            // broadcast drops on `Lagged`), an `error` item that closes the turn, the process
            // gone. The previous turn's flags must not survive into this one — otherwise a
            // real interruption of THIS turn is read through the last turn's question and
            // reported as a completed turn (silently the reverse of the lie this fixes).
            state.map.set_ended_on_question(false);
            (receiver, blocks)
        };
        let mut reservation = PreparingTurn {
            core: &self.core,
            armed: true,
        };
        let text = input.joined_text();
        let session_context = self.session_start().await;
        let effort = self.before_turn(text.len()).await?;
        tokio::select! {
            biased;
            () = stopped.notified() => {},
            () = self.settle_effort(effort) => {},
        }
        // This is the dispatch boundary: interrupt either stops us here, before any
        // input, or takes the client lock after our write. Never send a stopped prompt.
        let mut client = self.client.lock().await;
        {
            let mut state = self.core.lock();
            if state.turn.is_none() {
                return Ok(Box::pin(UnboundedReceiverStream::new(receiver)));
            }
            if state.map.interrupt_requested() {
                let provider_session_id = state.session_id.clone();
                state.route(AgentEvent::Done {
                    stop_reason: crate::agent::StopReason::Interrupted,
                    subtype: Some("interrupted".to_owned()),
                    is_error: false,
                    result_text: None,
                    usage: Default::default(),
                    cost: Default::default(),
                    duration_ms: 0,
                    duration_api_ms: None,
                    num_turns: 0,
                    model: None,
                    provider_session_id,
                    structured_output: None,
                    error: None,
                });
                return Ok(Box::pin(UnboundedReceiverStream::new(receiver)));
            }
            state.preparing = None;
            reservation.armed = false;
        }
        // Text only: the string message, unchanged. With an image: the blocks,
        // in the user's order. The `session_start` hook's context opens the first
        // message the CLI receives.
        let sent = match (blocks, &session_context) {
            (None, None) => client.send_message(text).await,
            (None, Some(context)) => {
                let text = format!("{context}\n\n{text}");
                client.send_message(text).await
            },
            (Some(mut blocks), context) => {
                if let Some(context) = context {
                    blocks.insert(0, crate::transport::UserContentBlock::text(context.clone()));
                }
                client.send_message_blocks(blocks).await
            },
        };
        if let Err(error) = sent {
            // Nothing reached the CLI: no turn is running.
            self.core.lock().turn = None;
            return Err(error.into());
        }
        if session_context.is_some() {
            self.start_hook
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .context = None;
        }
        Ok(Box::pin(UnboundedReceiverStream::new(receiver)))
    }

    async fn answer_permission(
        &self,
        request_id: &str,
        decision: PermissionDecision,
    ) -> Result<(), ProviderError> {
        let core = &self.core;
        let pending = {
            let mut state = core.lock();
            Core::check_usable(&state)?;
            if let PermissionDecision::Allow { scope, .. } = &decision
                && !core.capabilities.permission_scopes.contains(scope)
            {
                return Err(ProviderError::unsupported("permission_scope"));
            }
            let pending = state.pending.remove(request_id).ok_or_else(|| {
                ProviderError::invalid("unknown permission request, or one already answered")
            })?;
            // An answer about a SUBJECT is remembered here, for that tool and that subject only
            // (N23b): the CLI's `can_use_tool` carries no subject, so its own settings could only
            // keep a rule about the whole tool — one page complicit for every other page. The
            // rule of the hook (which asks again next time) reads this map.
            if let Some(key) = session_consent(&pending, &decision) {
                state.approved.insert(key);
            }
            pending
        };
        let (line, interrupt) = match answer_line(request_id, &pending, &decision) {
            Ok(answered) => answered,
            Err(error) => {
                // Not answered: the request can be answered again.
                core.lock().pending.insert(request_id.to_owned(), pending);
                return Err(error);
            },
        };
        if let Err(error) = core.write(line).await {
            // Not answered: the request can be answered again.
            core.lock().pending.insert(request_id.to_owned(), pending);
            return Err(error);
        }
        if interrupt {
            self.interrupt(InterruptScope::TurnAndTools).await?;
        }
        Ok(())
    }

    /// Always `Unsupported { answer_question }`: Claude Code's question is
    /// answered by a regular turn (`question.reply == turn`).
    async fn answer_question(
        &self,
        _question_id: &str,
        _answer: QuestionAnswer,
    ) -> Result<(), ProviderError> {
        self.usable()?;
        Err(ProviderError::unsupported("answer_question"))
    }

    /// Writes the interrupt request (§15.5) on the CLI's stdin; with
    /// `turn_and_tools`, also sends `SIGINT` to the CLI's descendants (the
    /// tools it is running), never to the CLI. `turn_only` leaves every process
    /// alone: background work survives the end of the turn.
    async fn interrupt(&self, scope: InterruptScope) -> Result<InterruptOutcome, ProviderError> {
        let active = {
            let mut state = self.core.lock();
            Core::check_usable(&state)?;
            let Some(turn) = state.turn.clone() else {
                return Ok(InterruptOutcome::default());
            };
            state.map.set_interrupt_requested(true);
            if let Some(stopped) = &state.preparing {
                stopped.notify_one();
                return Ok(InterruptOutcome {
                    turn_interrupted: true,
                    ..Default::default()
                });
            }
            turn
        };
        {
            let _client = self.client.lock().await;
            if !self
                .core
                .lock()
                .turn
                .as_ref()
                .is_some_and(|turn| turn.same_channel(&active))
            {
                return Ok(InterruptOutcome::default());
            }
            if let Err(error) = self.core.write(control::interrupt()).await {
                self.core.lock().map.set_interrupt_requested(false);
                return Err(error);
            }
        }
        let killed = match (scope, self.pid) {
            (InterruptScope::TurnAndTools, Some(pid)) => {
                cancel::signal_descendants(pid, cancel::SIGINT).await
            },
            _ => Vec::new(),
        };
        self.core.mark_killed(&killed);
        Ok(InterruptOutcome {
            turn_interrupted: true,
            tools_cancelled: u32::try_from(killed.len()).unwrap_or(u32::MAX),
            diagnostic: self.pid.map(|pid| ProcessDiagnostic {
                pid: Some(pid),
                killed_pids: killed,
            }),
        })
    }

    /// Stops tools without ending the turn (§10, A6).
    ///
    /// `all`: `SIGINT` to every descendant of the CLI, the CLI untouched; the
    /// turn goes on to its own `done` once the CLI has reported the cut tools.
    /// `task { id }`: `SIGINT` to the subtree of that background task's process,
    /// then the task is `killed` and a snapshot follows. An unknown task is
    /// `invalid_request`; a task whose process was never found (the claim found
    /// no newcomer, or there is no process behind this transport) is left as it
    /// is and `tools_cancelled` is 0 — never a `killed` nothing was sent to.
    /// When the claim is still in flight after [`PID_CLAIM_WAIT`], the answer is
    /// the same and the stop is replayed as soon as the claim finds the process
    /// (the task then turns `killed` in a later snapshot).
    async fn cancel_tools(&self, scope: CancelScope) -> Result<CancelOutcome, ProviderError> {
        self.usable()?;
        // Capability absent (over SSH, off Unix): the written fallback (§5), never a
        // cancellation that reaches nothing.
        if !self.core.capabilities.tool_cancel {
            return Err(ProviderError::unsupported("tool_cancel"));
        }
        let diagnostic = |killed: Vec<u32>| {
            Some(ProcessDiagnostic {
                pid: self.pid,
                killed_pids: killed,
            })
        };
        match scope {
            CancelScope::All => {
                let killed = match self.pid {
                    Some(pid) => cancel::signal_descendants(pid, cancel::SIGINT).await,
                    None => Vec::new(),
                };
                self.core.mark_killed(&killed);
                Ok(CancelOutcome {
                    tools_cancelled: u32::try_from(killed.len()).unwrap_or(u32::MAX),
                    diagnostic: diagnostic(killed),
                })
            },
            CancelScope::Task { id } => {
                if self.core.lock().tasks.get(&id).is_none() {
                    return Err(ProviderError::invalid(format!(
                        "unknown background task `{id}`"
                    )));
                }
                self.core.await_pid_claim(&id).await;
                let target = {
                    let mut state = self.core.lock();
                    Core::check_usable(&state)?;
                    let target = state.tasks.get(&id).and_then(|task| task.pid);
                    if target.is_none() && state.claims.contains(&id) {
                        // The claim outlived the wait (a loaded machine): the
                        // stop is replayed once it finds the process.
                        state.stop_requested.insert(id.clone());
                    }
                    target
                };
                let Some(target) = target else {
                    debug!(task = %id, "background task without a known process yet: nothing signalled now");
                    return Ok(CancelOutcome {
                        tools_cancelled: 0,
                        diagnostic: diagnostic(Vec::new()),
                    });
                };
                let killed = cancel::signal_subtree(target).await;
                {
                    let mut state = self.core.lock();
                    if state.tasks.set_status(&id, BackgroundTaskStatus::Killed) {
                        state.route_tasks();
                    }
                }
                self.core.wake.notify_waiters();
                Ok(CancelOutcome {
                    tools_cancelled: 1,
                    diagnostic: diagnostic(killed),
                })
            },
            // `CancelScope` is `#[non_exhaustive]`.
            #[allow(unreachable_patterns)]
            _ => Err(ProviderError::unsupported("cancel_scope")),
        }
    }

    async fn set_model(&self, model: &str) -> Result<(), ProviderError> {
        self.usable()?;
        self.core.write(control::set_model(model)).await?;
        *self.model.lock().unwrap_or_else(PoisonError::into_inner) = Some(model.to_owned());
        Ok(())
    }

    /// Kept, and written before the input of the next turn ([`Self::settle_effort`]):
    /// the running one keeps its effort.
    async fn set_reasoning_effort(
        &self,
        effort: Option<ReasoningEffort>,
    ) -> Result<(), ProviderError> {
        self.usable()?;
        self.effort().session = effort;
        Ok(())
    }

    async fn set_policy_mode(
        &self,
        mode: PolicyMode,
        native: Option<&str>,
    ) -> Result<(), ProviderError> {
        self.usable()?;
        let native = neutral_to_native(mode, native);
        self.core.write(control::set_permission_mode(&native)).await
    }

    fn out_of_band(&self) -> Option<EventStream> {
        {
            let mut state = self.core.lock();
            if state.out_of_band_taken {
                return None;
            }
            state.out_of_band_taken = true;
        }
        let core = Arc::clone(&self.core);
        Some(Box::pin(async_stream::stream! {
            loop {
                let woken = core.wake.notified();
                tokio::pin!(woken);
                // Registered before the buffer is read: an event pushed in
                // between cannot be missed.
                woken.as_mut().enable();
                match core.next_out_of_band() {
                    OutOfBandNext::Event(event) => yield *event,
                    OutOfBandNext::End => break,
                    OutOfBandNext::Empty => woken.await,
                }
            }
        }))
    }

    async fn close(&self) -> Result<(), ProviderError> {
        {
            let mut state = self.core.lock();
            if state.closed {
                return Ok(());
            }
            if let Some(turn) = state.turn.take() {
                let _ = turn.send(AgentEvent::Error {
                    error: ProviderError::Closed,
                });
            }
            state.closed = true;
            state.pending.clear();
        }
        self.core.awaited().clear();
        self.core.wake.notify_waiters();
        self.core.shutdown.notify_one();
        // A hook still waiting on the host dies with the session.
        self.core
            .hook_tasks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .abort_all();
        // Our clone of the CLI's stdin must go, or its input would stay open.
        self.core
            .stdin
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Err(error) = self.client.lock().await.disconnect().await {
            warn!(%error, "disconnecting the Claude Code CLI failed");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::PolicyMode;
    use crate::agent::StopReason;
    use crate::types::PreToolUseHookInput;

    fn core() -> Arc<Core> {
        Arc::new(Core::new(
            ClaudeCodeConfig::default().capabilities(None),
            CostBasis::Reported,
            CliModels::default(),
        ))
    }

    fn notice(n: usize) -> AgentEvent {
        AgentEvent::ProviderNotice {
            kind: "status".to_owned(),
            data: json!({ "n": n }),
        }
    }

    fn done() -> AgentEvent {
        AgentEvent::Done {
            stop_reason: StopReason::Completed,
            subtype: None,
            is_error: false,
            result_text: None,
            usage: Default::default(),
            cost: Default::default(),
            duration_ms: 0,
            duration_api_ms: None,
            num_turns: 0,
            model: None,
            provider_session_id: None,
            structured_output: None,
            error: None,
        }
    }

    #[test]
    fn an_event_has_one_destination_and_the_terminal_event_ends_the_turn() {
        let core = core();
        core.emit(notice(0));
        let (sender, mut receiver) = mpsc::unbounded_channel();
        core.lock().turn = Some(sender);
        core.emit(notice(1));
        core.emit(done());
        core.emit(notice(2));
        assert_eq!(receiver.try_recv().unwrap(), notice(1));
        assert!(receiver.try_recv().unwrap().is_terminal());
        assert!(
            receiver.try_recv().is_err(),
            "the stream closes after its terminal event"
        );
        let state = core.lock();
        assert!(state.turn.is_none());
        assert_eq!(
            state.out_of_band.iter().cloned().collect::<Vec<_>>(),
            [notice(0), notice(2)]
        );
    }

    #[test]
    fn a_dropped_turn_stream_redirects_the_rest_out_of_band() {
        let core = core();
        let (sender, receiver) = mpsc::unbounded_channel();
        core.lock().turn = Some(sender);
        drop(receiver);
        core.emit(notice(1));
        assert!(
            core.lock().turn.is_some(),
            "dropping the stream does not end the turn"
        );
        core.emit(done());
        let state = core.lock();
        assert!(state.turn.is_none());
        assert_eq!(state.out_of_band.len(), 2);
    }

    #[test]
    fn an_overflowing_out_of_band_buffer_says_what_it_dropped() {
        let core = core();
        for n in 0..OUT_OF_BAND_CAPACITY + 6 {
            core.emit(notice(n));
        }
        match core.next_out_of_band() {
            OutOfBandNext::Event(event) => assert_eq!(
                *event,
                AgentEvent::ProviderNotice {
                    kind: "lagged".to_owned(),
                    data: json!({ "dropped": 6 }),
                }
            ),
            _ => panic!("the loss is reported first"),
        }
        match core.next_out_of_band() {
            OutOfBandNext::Event(event) => assert_eq!(*event, notice(6)),
            _ => panic!("the oldest kept event follows"),
        }
    }

    #[test]
    fn a_repeated_init_is_a_notice_and_a_classified_failure_stays_a_done_with_its_error() {
        let core = core();
        let init = Message::System {
            subtype: "init".to_owned(),
            data: json!({"session_id": "s1", "permissionMode": "default"}),
        };
        core.on_message(&init);
        core.on_message(&init);
        let failure = |text: &str| Message::Result {
            subtype: "error_during_execution".to_owned(),
            duration_ms: 1,
            duration_api_ms: 1,
            is_error: true,
            num_turns: 1,
            session_id: "s2".to_owned(),
            total_cost_usd: None,
            usage: None,
            result: Some(text.to_owned()),
            structured_output: None,
        };
        core.on_message(&failure("API Error: 529 overloaded_error"));
        core.on_message(&failure("the tool crashed"));
        let state = core.lock();
        let events: Vec<_> = state.out_of_band.iter().collect();
        assert!(matches!(
            events[0],
            AgentEvent::SessionStarted {
                policy_mode: Some(PolicyMode::Ask),
                ..
            }
        ));
        assert!(
            matches!(events[1], AgentEvent::ProviderNotice { kind, .. } if kind == "init"),
            "at most one session_started per process"
        );
        // The classified failure stays a `done` (usage and cost are kept) and
        // carries its typed error for the host's retry decision.
        assert!(matches!(
            events[2],
            AgentEvent::Done {
                stop_reason: StopReason::Error,
                is_error: true,
                error: Some(ProviderError::Overloaded),
                ..
            }
        ));
        // A failure nobody can classify carries no error.
        assert!(matches!(
            events[3],
            AgentEvent::Done {
                stop_reason: StopReason::Error,
                is_error: true,
                error: None,
                ..
            }
        ));
        assert_eq!(state.session_id.as_deref(), Some("s2"));
    }

    #[test]
    fn task_messages_travel_as_notices_while_background_tasks_is_absent() {
        // A core declaring the capability absent (§5 fallback).
        let mut capabilities = ClaudeCodeConfig::default().capabilities(None);
        capabilities.background_tasks = false;
        let core = Arc::new(Core::new(
            capabilities,
            CostBasis::Reported,
            CliModels::default(),
        ));
        assert!(!core.capabilities.background_tasks);
        for subtype in ["task_started", "background_tasks_changed"] {
            core.on_message(&Message::System {
                subtype: subtype.to_owned(),
                data: json!({"task_id": "t1"}),
            });
        }
        let state = core.lock();
        for (event, subtype) in state
            .out_of_band
            .iter()
            .zip(["task_started", "background_tasks_changed"])
        {
            assert_eq!(
                event,
                &AgentEvent::ProviderNotice {
                    kind: subtype.to_owned(),
                    data: json!({"task_id": "t1"}),
                }
            );
        }
        assert_eq!(state.map.seq(), 2, "the messages are still numbered");
    }

    fn tool_use(id: &str, name: &str, input: Value) -> Message {
        Message::Assistant {
            message: crate::types::AssistantMessage {
                usage: None,
                content: vec![crate::types::ContentBlock::ToolUse(
                    crate::types::ToolUseContent {
                        id: id.to_owned(),
                        name: name.to_owned(),
                        input,
                    },
                )],
            },
            parent_tool_use_id: None,
        }
    }

    fn snapshots(events: &[AgentEvent]) -> Vec<Vec<(String, BackgroundTaskStatus)>> {
        events
            .iter()
            .filter_map(|event| match event {
                AgentEvent::BackgroundTasks { tasks } => Some(
                    tasks
                        .iter()
                        .map(|task| (task.id.clone(), task.status))
                        .collect(),
                ),
                _ => None,
            })
            .collect()
    }

    /// A5: the table is fed by the tool calls, the CLI's report and the terminal
    /// notifications; every change is followed by the COMPLETE table.
    #[test]
    fn background_tasks_are_a_complete_snapshot_after_every_change() {
        let core = core();
        assert!(core.capabilities.background_tasks);
        core.on_message(&tool_use("toolu_fg", "Bash", json!({"command": "ls"})));
        core.on_message(&tool_use(
            "toolu_bg",
            "Bash",
            json!({"command": "sleep 30", "run_in_background": true, "description": "nap"}),
        ));
        core.on_message(&tool_use(
            "toolu_mon",
            "Monitor",
            json!({"description": "watch"}),
        ));
        core.on_message(&Message::System {
            subtype: "background_tasks_changed".to_owned(),
            data: json!({"tasks": [{"id": "agent-1", "type": "agent", "description": "explore", "status": "running"}]}),
        });
        core.on_message(&Message::System {
            subtype: "task_progress".to_owned(),
            data: json!({"task_id": "toolu_bg", "status": "running"}),
        });
        core.on_message(&Message::System {
            subtype: "task_notification".to_owned(),
            data: json!({"task_id": "toolu_bg", "status": "completed", "summary": "slept"}),
        });
        let state = core.lock();
        let events: Vec<AgentEvent> = state.out_of_band.iter().cloned().collect();
        let names: Vec<&str> = events.iter().map(AgentEvent::type_name).collect();
        assert_eq!(
            names,
            [
                "tool_call",        // foreground: no task
                "tool_call",        // background Bash
                "background_tasks", // … followed by the table
                "tool_call",        // Monitor
                "background_tasks",
                "background_tasks", // the CLI's report, merged
                "task_update",      // progress: typed, no change to the table
                "task_update",      // notification …
                "background_tasks", // … completed
            ]
        );
        use BackgroundTaskStatus::{Completed, Running};
        assert_eq!(
            snapshots(&events),
            [
                vec![("toolu_bg".to_owned(), Running)],
                vec![
                    ("toolu_bg".to_owned(), Running),
                    ("toolu_mon".to_owned(), Running)
                ],
                vec![
                    ("toolu_bg".to_owned(), Running),
                    ("toolu_mon".to_owned(), Running),
                    ("agent-1".to_owned(), Running)
                ],
                vec![
                    ("toolu_bg".to_owned(), Completed),
                    ("toolu_mon".to_owned(), Running),
                    ("agent-1".to_owned(), Running)
                ],
            ]
        );
        assert!(matches!(
            &events[6],
            AgentEvent::TaskUpdate { phase: TaskPhase::Progress, task_id: Some(id), .. } if id == "toolu_bg"
        ));
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, AgentEvent::ProviderNotice { .. })),
            "no task message travels as a notice when the capability is declared"
        );
        // Without a runtime no claim was scheduled: the pids stay unknown.
        assert!(state.claims.is_empty());
        assert!(state.tasks.snapshot().iter().all(|task| task.pid.is_none()));
    }

    /// A `cancel_tools(task)` that gave up waiting for a claim in flight (a
    /// loaded machine) is not lost: when the claim finds the process, the stop
    /// is replayed — the process dies and the task is `killed`.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_stop_that_outlived_the_claim_wait_is_replayed_when_the_claim_lands() {
        let core = core();
        let task = task_from_tool_call(
            "toolu_bg",
            "Bash",
            &json!({"command": "sleep 30", "run_in_background": true}),
            None,
            now_ms(),
        )
        .expect("a background Bash opens a task");
        let mut child = crate::transport::spawn::isolated_command("sleep", &Default::default())
            .arg("30")
            .spawn()
            .expect("sleep starts");
        let pid = child.id().expect("the child has a pid");
        {
            let mut state = core.lock();
            state.tasks.start(task);
            state.claims.insert("toolu_bg".to_owned());
            // What `cancel_tools` records when the wait expires first.
            state.stop_requested.insert("toolu_bg".to_owned());
        }
        core.finish_claim("toolu_bg", |taken| {
            assert!(taken.is_empty(), "no other task owns a process");
            Some(pid)
        })
        .await;
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break Some(status);
            }
            if std::time::Instant::now() > deadline {
                let _ = child.kill().await;
                break None;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        assert!(status.is_some(), "the replayed stop reached the process");
        let state = core.lock();
        let task = state.tasks.get("toolu_bg").unwrap();
        assert_eq!(task.pid, Some(pid));
        assert_eq!(task.status, BackgroundTaskStatus::Killed);
        assert!(state.claims.is_empty() && state.stop_requested.is_empty());
    }

    #[tokio::test]
    async fn a_permission_names_its_tool_call_only_once_that_call_was_emitted() {
        let core = core();
        let request = |id: &str| PermissionRequest {
            request_id: id.to_owned(),
            tool_name: "Bash".to_owned(),
            input: json!({"command": "ls"}),
            tool_use_id: Some("toolu_1".to_owned()),
            permission_suggestions: None,
        };
        core.on_permission_request(request("r1")).await;
        core.on_message(&Message::Assistant {
            message: crate::types::AssistantMessage {
                usage: None,
                content: vec![crate::types::ContentBlock::ToolUse(
                    crate::types::ToolUseContent {
                        id: "toolu_1".to_owned(),
                        name: "Bash".to_owned(),
                        input: json!({"command": "ls"}),
                    },
                )],
            },
            parent_tool_use_id: None,
        });
        core.on_permission_request(request("r2")).await;
        let state = core.lock();
        let links: Vec<_> = state
            .out_of_band
            .iter()
            .filter_map(|event| match event {
                AgentEvent::PermissionAsk { tool_call_id, .. } => Some(tool_call_id.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(links, [None, Some("toolu_1".to_owned())]);
        assert!(state.pending.contains_key("r1") && state.pending.contains_key("r2"));
    }
    // ---------------------------------------------------------------------------------------
    // N23b — a consent about a SUBJECT, asked through the CLI's own permission channel.
    // ---------------------------------------------------------------------------------------

    /// The origin a network call would reach: asserted by the harness (the orchestrator's gate),
    /// never read from the model's text.
    const ORIGIN: &str = "https://html.duckduckgo.com";

    /// A hook that answers every call with one verdict.
    struct ConsentVerdict(HookVerdict);

    #[async_trait]
    impl SessionHooks for ConsentVerdict {
        async fn before_tool(&self, _call: &ToolCallInfo) -> HookVerdict {
            self.0.clone()
        }
    }

    fn consent_hook(core: &Arc<Core>) -> NeutralHook {
        NeutralHook {
            hooks: Arc::new(ConsentVerdict(HookVerdict::RequireConsent {
                subject: ORIGIN.to_owned(),
                reason: format!("tool_origin_not_allowed: no consent to the origin {ORIGIN}"),
            })),
            core: Arc::clone(core),
        }
    }

    /// The decision the façade writes on the wire for one `WebSearch` call, and its reason.
    async fn pre_tool_reply(core: &Arc<Core>) -> (Option<String>, Option<String>) {
        let input = HookInput::PreToolUse(PreToolUseHookInput {
            session_id: "s".to_owned(),
            transcript_path: String::new(),
            cwd: "/tmp".to_owned(),
            permission_mode: None,
            tool_name: "WebSearch".to_owned(),
            tool_input: json!({ "query": "cve-2026-43499" }),
            agent_id: None,
            agent_type: None,
        });
        let output = consent_hook(core)
            .execute(&input, Some("tu1"), &HookContext { signal: None })
            .await
            .expect("the hook answers");
        let HookJSONOutput::Sync(sync) = output else {
            panic!("the façade answers synchronously");
        };
        let Some(HookSpecificOutput::PreToolUse(pre)) = sync.hook_specific_output else {
            panic!("a PreToolUse verdict is answered as a PreToolUse output");
        };
        (pre.permission_decision, pre.permission_decision_reason)
    }

    /// A consent question becomes the CLI ASKING a human — never `allow` (a silent open) and
    /// never `continue` (the CLI's own policy, which allows WebSearch by default) — and the
    /// subject travels with it, because the CLI's permission request carries none.
    #[tokio::test]
    async fn a_consent_question_becomes_the_cli_asking_and_carries_its_subject() {
        let core = core();
        let (decision, reason) = pre_tool_reply(&core).await;
        assert_eq!(
            decision.as_deref(),
            Some("ask"),
            "a human decides; the façade never opens the network itself"
        );
        assert!(
            reason
                .unwrap_or_default()
                .starts_with("tool_origin_not_allowed:"),
            "the model and the card read the same reason"
        );
        let state = core.lock();
        assert_eq!(
            state.consent_asks.len(),
            1,
            "the ask waits for the CLI's request"
        );
        assert_eq!(state.consent_asks[0].subject, ORIGIN);
        assert_eq!(state.consent_asks[0].tool, "WebSearch");
    }

    /// A `session` answer for one origin stops the question for THAT origin, and for no other:
    /// two origins are two consents.
    #[tokio::test]
    async fn a_session_answer_covers_its_origin_and_never_the_next_one() {
        let approved = core();
        approved
            .lock()
            .approved
            .insert(consent_key("WebSearch", ORIGIN));
        let (decision, reason) = pre_tool_reply(&approved).await;
        assert_eq!(decision.as_deref(), Some("allow"));
        assert_eq!(reason, None, "nothing left to explain");
        assert!(
            approved.lock().consent_asks.is_empty(),
            "no question raised, so nothing to remember for an answer"
        );

        // Another origin of the same tool is another question.
        let other = core();
        other
            .lock()
            .approved
            .insert(consent_key("WebSearch", "https://example.com"));
        let (decision, _) = pre_tool_reply(&other).await;
        assert_eq!(
            decision.as_deref(),
            Some("ask"),
            "a consent for example.com says nothing about duckduckgo"
        );
    }

    /// A session where nobody can be asked REFUSES: a token session, a delegation, a runner.
    #[tokio::test]
    async fn nobody_to_ask_means_a_refusal_and_never_a_silent_allow() {
        let mut capabilities = ClaudeCodeConfig::default().capabilities(None);
        capabilities.interactive_permissions = false;
        let core = Arc::new(Core::new(
            capabilities,
            CostBasis::Reported,
            CliModels::default(),
        ));
        let (decision, reason) = pre_tool_reply(&core).await;
        assert_eq!(decision.as_deref(), Some("deny"), "fail closed");
        assert!(reason.is_some(), "the model reads why");
        assert!(
            core.lock().consent_asks.is_empty(),
            "nobody was asked, so no answer is coming"
        );
    }

    fn pending(subject: Option<String>) -> PendingPermission {
        PendingPermission {
            input: json!({ "query": "cve-2026-43499" }),
            suggestions: None,
            tool: "WebSearch".to_owned(),
            subject,
        }
    }

    fn allowing(scope: PermissionScope) -> PermissionDecision {
        PermissionDecision::Allow {
            scope,
            updated_input: None,
        }
    }

    /// An answer about an origin never becomes a rule on the WHOLE tool in the CLI's settings:
    /// the call runs once, and a `session` answer is kept by the façade, against that origin.
    #[test]
    fn an_answer_about_an_origin_never_becomes_a_rule_on_the_whole_tool() {
        let session = allowing(PermissionScope::Session);
        let (line, interrupt) = answer_line("r1", &pending(Some(ORIGIN.to_owned())), &session)
            .expect("a subject is answered without any CLI suggestion");
        assert!(!interrupt);
        assert!(line.contains(r#""behavior":"allow""#), "{line}");
        assert!(
            !line.contains("updatedPermissions"),
            "no `WebSearch` rule is written into the CLI's settings: {line}"
        );
        assert_eq!(
            session_consent(&pending(Some(ORIGIN.to_owned())), &session),
            Some(consent_key("WebSearch", ORIGIN)),
            "the scope the person chose is remembered for that tool and that origin"
        );
        assert_eq!(
            session_consent(
                &pending(Some(ORIGIN.to_owned())),
                &allowing(PermissionScope::Once)
            ),
            None,
            "once remembers nothing"
        );
        assert_eq!(
            session_consent(&pending(None), &session),
            None,
            "an ordinary approval keeps its own path"
        );
    }

    /// Where the CLI gave no suggestion, a scope it cannot carry is a typed refusal, not a silent
    /// downgrade to a plain allow.
    #[test]
    fn a_scope_the_cli_cannot_carry_is_refused_rather_than_downgraded() {
        assert!(matches!(
            answer_line("r1", &pending(None), &allowing(PermissionScope::Session)),
            Err(ProviderError::Unsupported { .. })
        ));
        assert!(matches!(
            answer_line("r1", &pending(None), &allowing(PermissionScope::Always)),
            Err(ProviderError::Unsupported { .. })
        ));
        assert!(
            answer_line("r1", &pending(None), &allowing(PermissionScope::Once)).is_ok(),
            "once needs no suggestion"
        );
    }
}
