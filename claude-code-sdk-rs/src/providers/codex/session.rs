//! The Codex session: one `codex app-server` process, a pump that turns what it
//! says into events, permissions and the turn lifecycle (contract §2, §9, §10).
//!
//! # Event routing (§9)
//!
//! Every event has exactly one destination. While a turn runs, events go to the
//! turn's stream; a turn stream that was dropped does not stop the turn, and the
//! rest of it goes out of band. Outside a turn they go to the out-of-band buffer
//! (1024 events; the oldest are dropped and a `provider_notice { lagged }` says how
//! many). The turn is *active* from the acceptance of `send_turn` to the emission
//! of its terminal event, which is `done` for everything the server reports and
//! `error` only for a dead process (or `closed`).
//!
//! # Permissions
//!
//! Each server request that asks something becomes a `permission_ask`, answered
//! with [`AgentSession::answer_permission`] (see [`super::map::answer_for`]). The
//! neutral policy is applied first, locally: a request that the session's
//! [`ToolPolicy`] denies is declined without asking anyone, one it allows (an
//! `allow` pattern, `auto_edits` for a file edit) is accepted. A request the
//! adapter cannot turn into a permission (an MCP elicitation that is not a tool
//! approval, a server method it does not serve) is declined / refused and noted by
//! a `provider_notice`; it never hangs the turn.
//!
//! # Interruption (§10)
//!
//! Codex has `turn/interrupt` only: `interrupt` sends it and the turn ends with
//! `done interrupted` when the server says `turn/completed { interrupted }`.
//! `cancel_tools` is `Unsupported { tool_cancel }`.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::sync::{Notify, mpsc, watch};

use super::CodexConfig;
use super::map::{Ask, AskKind, MapConfig, MapState, answer_for};
use super::transport::{Inbound, Process};
use super::wire::{
    ApprovalPolicy, Notification, SandboxMode, SandboxPolicy, ServerRequest, TurnInterruptParams,
    TurnStartParams, TurnStartResult, UserInput,
};
use crate::agent::{
    AgentEvent, AgentSession, CancelOutcome, CancelScope, Capabilities, EventStream, HookReply,
    InputBlock, InterruptOutcome, InterruptScope, ModelInfo, NotificationInfo, PermissionDecision,
    PermissionScope, PolicyDecision, PolicyMode, ProcessDiagnostic, PromptInfo, ProviderError,
    ProviderKind, QuestionAnswer, ReasoningEffort, ResumeToken, SessionHooks, SessionLimits,
    StopReason, ToolPolicy, TurnInput, prompt_blocked_text,
};

/// Capacity of the out-of-band buffer.
pub(crate) const OUT_OF_BAND_CAPACITY: usize = 1024;

/// How long `turn/start` and `turn/interrupt` may take to be answered.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// Longest a hook may take before it is skipped (`hook_timeout`) — the native
/// harness's `NativeConfig::hook_timeout` default: a hook advises, it never holds
/// the session.
pub(crate) const HOOK_TIMEOUT: Duration = Duration::from_secs(30);

/// A sticky, reservation-local stop. Sender closure also wakes the waiter so
/// the caller rechecks its authoritative State (closed/seq/turn/stop).
/// No watch::Ref escapes this future into the caller's State lock.
async fn prompt_hook_stopped(mut signal: watch::Receiver<bool>) {
    drop(signal.wait_for(|stopped| *stopped).await);
}

#[cfg(test)]
mod prompt_stop_tests {
    use super::*;

    #[tokio::test]
    async fn a_stop_published_before_waiting_is_not_lost() {
        let (signal, _) = watch::channel(false);
        signal.send_replace(true);
        // Subscribe AFTER publication: `changed()` alone would wait for ANOTHER
        // write. The sticky predicate observes the existing true value.
        let receiver = signal.subscribe();
        tokio::time::timeout(Duration::from_secs(2), prompt_hook_stopped(receiver))
            .await
            .expect("a stop already published before waiting remains observable");
    }
}

/// Maps a neutral policy mode to the two Codex axes (contract §6): `ask` and
/// `auto_edits` → `on-request` + `workspace-write`; `plan_only` → `on-request` +
/// `read-only`; `trust` → `on-request` + `workspace-write` (never `danger-full-access`).
///
/// `trust` is NOT `never`: under `never` Codex refuses an MCP tool call that needs
/// an approval with "MCP tool call requires approval, but approval policy is never"
/// and never asks the client, so the user cannot answer it. Under `on-request` Codex
/// asks, and the session's policy answers at once: `trust` allows everything (see
/// `ToolPolicy::decide`), so nothing reaches the user.
pub fn policy_axes(mode: PolicyMode) -> (ApprovalPolicy, SandboxMode) {
    match mode {
        PolicyMode::PlanOnly => (ApprovalPolicy::OnRequest, SandboxMode::ReadOnly),
        PolicyMode::Trust | PolicyMode::Ask | PolicyMode::AutoEdits => {
            (ApprovalPolicy::OnRequest, SandboxMode::WorkspaceWrite)
        },
    }
}

/// A filesystem ceiling independent of the approval policy. In particular Trust
/// still answers MCP approvals through the host instead of sending `never`.
pub(crate) fn policy_axes_with_read_only(
    mode: PolicyMode,
    read_only: bool,
) -> (ApprovalPolicy, SandboxMode) {
    let (approval, sandbox) = policy_axes(mode);
    (
        approval,
        if read_only {
            SandboxMode::ReadOnly
        } else {
            sandbox
        },
    )
}

#[cfg(test)]
mod policy_axes_tests {
    use super::*;

    #[test]
    fn no_mode_sends_approval_never() {
        for mode in [
            PolicyMode::PlanOnly,
            PolicyMode::Ask,
            PolicyMode::AutoEdits,
            PolicyMode::Trust,
        ] {
            let (approval, _) = policy_axes(mode);
            assert_ne!(
                approval,
                ApprovalPolicy::Never,
                "{mode:?} must let Codex ask the client"
            );
        }
    }

    #[test]
    fn trust_never_gets_danger_full_access() {
        let (_, sandbox) = policy_axes(PolicyMode::Trust);
        assert_eq!(sandbox, SandboxMode::WorkspaceWrite);
    }
}

/// Why a turn was stopped from outside.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StopCause {
    Interrupted,
    TimedOut(u64),
}

/// What the session knows of the efforts of the server: the one the thread started at, and
/// what `model/list` says of each model.
///
/// `turn/start.effort` is sticky on the server and has no value for « the default » (the
/// 0.174.0 schema: absent or `null` leaves the one in place), so going back is a level like
/// another, found here.
#[derive(Debug, Default)]
pub(crate) struct Efforts {
    launch: Option<String>,
    launch_model: Option<String>,
    models: Vec<ModelInfo>,
}

impl Efforts {
    pub(crate) fn new(
        launch: Option<String>,
        launch_model: Option<String>,
        models: Vec<ModelInfo>,
    ) -> Self {
        Self {
            launch,
            launch_model,
            models,
        }
    }

    fn info(&self, model: Option<&str>) -> Option<&ModelInfo> {
        self.models
            .iter()
            .find(|info| Some(info.id.as_str()) == model)
    }

    fn default_of(&self, model: Option<&str>) -> Option<&'static str> {
        self.info(model)?
            .default_effort
            .map(ReasoningEffort::as_str)
    }

    /// Whether `model` takes `effort`; a model nobody described is given the benefit.
    fn takes(&self, model: Option<&str>, effort: ReasoningEffort) -> bool {
        self.info(model)
            .and_then(|info| info.supported_efforts.as_ref())
            .is_none_or(|efforts| efforts.contains(&effort))
    }

    /// The level that brings the thread back to what it was launched with: the launch
    /// level when it was chosen (it is not the default of the launch model), else the
    /// default of the model now in force. `None` when neither is known.
    fn back(&self, model: Option<&str>) -> Option<String> {
        let launch = self.launch.as_deref();
        let chosen = launch.filter(|_| launch != self.default_of(self.launch_model.as_deref()));
        chosen
            .filter(|level| {
                ReasoningEffort::parse(level).is_none_or(|effort| self.takes(model, effort))
            })
            .or_else(|| self.default_of(model))
            .or(launch)
            .map(str::to_owned)
    }

    /// The effort of the turn about to start: `asked` by the session, `sent` still in
    /// place on the server.
    fn plan(
        &self,
        asked: Option<ReasoningEffort>,
        sent: Option<ReasoningEffort>,
        model: Option<&str>,
    ) -> EffortPlan {
        if let Some(effort) = asked
            && self.takes(model, effort)
        {
            return EffortPlan {
                field: Some(effort.as_str().to_owned()),
                sent: Some(effort),
                notice: (sent != asked).then(|| effort_applied(asked)),
            };
        }
        // Nobody asks one, or the model does not take the one asked: the turn runs at the
        // launch value, written back when an earlier turn moved it.
        let back = sent.and_then(|_| self.back(model));
        let stuck = sent.is_some() && back.is_none();
        EffortPlan {
            sent: if stuck { sent } else { None },
            field: back,
            notice: if asked.is_some() || stuck {
                Some(effort_ignored(asked))
            } else {
                sent.map(|_| effort_applied(None))
            },
        }
    }
}

/// What a turn writes and says of its effort.
#[derive(Debug, PartialEq)]
struct EffortPlan {
    /// `turn/start.effort`; `None` writes nothing.
    field: Option<String>,
    /// The effort of the session in place on the server once the turn is accepted.
    sent: Option<ReasoningEffort>,
    notice: Option<AgentEvent>,
}

/// `applied` is `null`: the app-server's answer to `turn/start` carries no effort.
fn effort_applied(requested: Option<ReasoningEffort>) -> AgentEvent {
    AgentEvent::ProviderNotice {
        kind: "reasoning_effort_applied".to_owned(),
        data: json!({ "provider": "codex", "requested": requested, "applied": null }),
    }
}

fn effort_ignored(requested: Option<ReasoningEffort>) -> AgentEvent {
    AgentEvent::ProviderNotice {
        kind: "reasoning_effort_ignored".to_owned(),
        data: json!({
            "provider": "codex",
            "reasoning_effort": requested,
            "capability": "reasoning_effort",
        }),
    }
}

struct PendingAsk {
    rpc_id: Value,
    kind: AskKind,
    scopes: Vec<PermissionScope>,
}

/// How far the turn went on the wire. The cancel path reads it so that a
/// `turn/interrupt` can never precede the `turn/start` it is meant to cancel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Dispatch {
    /// Nothing was written.
    Idle,
    /// `turn/start` is in flight: its owner issues any pending interrupt once the turn
    /// id is known.
    Writing,
    /// The server accepted the turn.
    Written,
}

pub(crate) struct State {
    closed: bool,
    dead: Option<ProviderError>,
    turn: Option<mpsc::UnboundedSender<AgentEvent>>,
    turn_id: Option<String>,
    turn_seq: u64,
    /// A `turn/start` may have been written: from that moment the turn exists server-side
    /// even if the `send_turn` future is gone, so the slot can only be released by a
    /// proven refusal or the turn's own terminal.
    dispatch: Dispatch,
    /// A dispatch owner has not resolved yet. Its turn's stream may ALREADY be closed (the
    /// terminal arrived before the `turn/start` answer): admission stays refused until the
    /// owner resolves, so a late answer can never land on a newer turn.
    owner_pending: bool,
    stop: Option<StopCause>,
    /// A fresh sticky signal for THIS pre-dispatch reservation. Never reused by
    /// another seq and never held while the dispatch owner writes an RPC.
    prompt_stop: Option<watch::Sender<bool>>,
    /// What `session_start` added for the model, delivered with the first turn.
    session_context: Option<String>,
    out_of_band: VecDeque<AgentEvent>,
    out_of_band_dropped: u64,
    out_of_band_taken: bool,
    pending: HashMap<String, PendingAsk>,
    policy: ToolPolicy,
    model: Option<String>,
    /// The sticky effort of the session (`set_reasoning_effort`, contract v13).
    effort: Option<ReasoningEffort>,
    /// The effort of an earlier turn, still in place on the server.
    effort_sent: Option<ReasoningEffort>,
    map: MapState,
}

impl State {
    fn push_out_of_band(&mut self, event: AgentEvent) {
        if self.out_of_band.len() >= OUT_OF_BAND_CAPACITY {
            self.out_of_band.pop_front();
            self.out_of_band_dropped += 1;
        }
        self.out_of_band.push_back(event);
    }

    /// Sends the event to its one destination. Returns whether it went out of band.
    fn route(&mut self, event: AgentEvent) -> bool {
        if self.closed && !event.is_terminal() {
            return false;
        }
        let Some(turn) = &self.turn else {
            self.push_out_of_band(event);
            return true;
        };
        let terminal = event.is_terminal();
        let mut out_of_band = false;
        // A dropped turn stream does not stop the turn: the rest goes out of band.
        if let Err(mpsc::error::SendError(event)) = turn.send(event) {
            self.push_out_of_band(event);
            out_of_band = true;
        }
        if terminal {
            self.turn = None;
            self.turn_id = None;
            self.dispatch = Dispatch::Idle;
            self.stop = None;
            self.prompt_stop = None;
            self.pending.clear();
        }
        out_of_band
    }
}

/// What a session shares with its pump.
pub(crate) struct Core {
    pub(crate) capabilities: Capabilities,
    image_models: std::collections::BTreeMap<String, bool>,
    efforts: Efforts,
    process: Arc<Process>,
    thread_id: String,
    cwd: String,
    extra_dirs: Vec<String>,
    turn_timeout_ms: Option<u64>,
    ceiling: Option<ToolPolicy>,
    /// Frozen filesystem ceiling; a live policy-mode change cannot lift it.
    read_only: bool,
    /// The host's hooks at the boundaries this adapter composes itself
    /// (`session_start`, `user_prompt_submit`, `notification`); `None` when the host
    /// gave none or when this provider serves none of those points.
    hooks: Option<Arc<dyn SessionHooks>>,
    hook_timeout: Duration,
    state: Mutex<State>,
    wake: Notify,
    turn_known: Notify,
    ask_seq: AtomicU64,
    /// Serializes the writes that decide WHO owns the wire: the dispatch of a turn and a
    /// cancel. Never held across a hook (a hook can take as long as its timeout).
    wire_gate: tokio::sync::Mutex<()>,
}

/// Everything `open` / `resume` hand over to build a session.
pub(crate) struct CoreParts {
    pub(crate) capabilities: Capabilities,
    pub(crate) image_models: std::collections::BTreeMap<String, bool>,
    pub(crate) efforts: Efforts,
    pub(crate) process: Arc<Process>,
    pub(crate) settings: Arc<CodexConfig>,
    pub(crate) thread_id: String,
    pub(crate) cwd: String,
    pub(crate) extra_dirs: Vec<String>,
    pub(crate) limits: SessionLimits,
    pub(crate) ceiling: Option<ToolPolicy>,
    pub(crate) read_only: bool,
    pub(crate) policy: ToolPolicy,
    pub(crate) model: Option<String>,
    pub(crate) deltas: bool,
    pub(crate) login_hint: Option<String>,
    /// The host's hooks, kept only when this provider serves at least one point.
    pub(crate) hooks: Option<Arc<dyn SessionHooks>>,
    /// What `session_start` added for the model, delivered with the first turn
    /// (Claude Code opens the first user message with it).
    pub(crate) session_context: Option<String>,
    pub(crate) initial_events: Vec<AgentEvent>,
}

impl Core {
    pub(crate) fn start(parts: CoreParts, inbound: mpsc::UnboundedReceiver<Inbound>) -> Arc<Self> {
        let mut map = MapState::new(MapConfig {
            deltas: parts.deltas,
            cost_basis: parts.settings.cost_basis,
            prices: parts.settings.prices.clone(),
            login_hint: parts.login_hint,
        });
        map.set_main_thread(parts.thread_id.clone());
        map.set_model(parts.model.clone());
        let mut state = State {
            closed: false,
            dead: None,
            turn: None,
            turn_id: None,
            turn_seq: 0,
            dispatch: Dispatch::Idle,
            owner_pending: false,
            stop: None,
            prompt_stop: None,
            out_of_band: VecDeque::new(),
            out_of_band_dropped: 0,
            out_of_band_taken: false,
            pending: HashMap::new(),
            policy: parts.policy,
            model: parts.model,
            effort: None,
            effort_sent: None,
            session_context: parts.session_context,
            map,
        };
        for event in parts.initial_events {
            state.push_out_of_band(event);
        }
        let core = Arc::new(Self {
            capabilities: parts.capabilities,
            image_models: parts.image_models,
            efforts: parts.efforts,
            process: parts.process,
            thread_id: parts.thread_id,
            cwd: parts.cwd,
            extra_dirs: parts.extra_dirs,
            turn_timeout_ms: parts.limits.turn_timeout_ms,
            ceiling: parts.ceiling,
            read_only: parts.read_only,
            hooks: parts.hooks,
            hook_timeout: HOOK_TIMEOUT,
            state: Mutex::new(state),
            wake: Notify::new(),
            turn_known: Notify::new(),
            ask_seq: AtomicU64::new(1),
            wire_gate: tokio::sync::Mutex::new(()),
        });
        tokio::spawn(pump(Arc::clone(&core), inbound));
        core
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn emit(&self, event: AgentEvent) {
        let out_of_band = self.lock().route(event);
        if out_of_band {
            self.wake.notify_waiters();
        }
    }

    fn usable(&self) -> Result<(), ProviderError> {
        let state = self.lock();
        if state.closed {
            return Err(ProviderError::Closed);
        }
        if let Some(dead) = &state.dead {
            return Err(dead.clone());
        }
        Ok(())
    }

    fn is_closed(&self) -> bool {
        self.lock().closed
    }

    /// Asks the host's `user_prompt_submit` about the input of the turn (Claude
    /// Code's `UserPromptSubmit`, contract v7), before anything of the turn reaches
    /// the provider. A hook that does not answer in time is skipped (`hook_timeout`)
    /// and the turn goes on: a hook advises, it never holds the session.
    async fn user_prompt_submit(
        &self,
        prompt: &str,
        stop_hook: watch::Receiver<bool>,
    ) -> HookReply {
        let Some(hooks) = &self.hooks else {
            return HookReply::none();
        };
        let info = PromptInfo::new(prompt);
        tokio::select! {
            biased;
            // A stop already published before the first poll is not lost. The
            // helper drops its watch::Ref before the caller can relock State.
            () = prompt_hook_stopped(stop_hook) => HookReply::none(),
            answer = tokio::time::timeout(self.hook_timeout, hooks.user_prompt_submit(&info)) => match answer {
                Ok(reply) => {
                    self.hook_system_message("user_prompt_submit", &reply);
                    reply
                },
                Err(_) => {
                    self.notice(
                        "hook_timeout",
                        json!({ "provider": "codex", "hook": "user_prompt_submit" }),
                    );
                    HookReply::none()
                },
            },
        }
    }

    /// Shows a hook's `system_message` to the user (Claude Code: "<Event> says: …").
    fn hook_system_message(&self, hook: &str, reply: &HookReply) {
        if let Some(message) = reply.system_text() {
            self.notice(
                "hook_system_message",
                json!({ "provider": "codex", "hook": hook, "message": message }),
            );
        }
    }

    /// Tells the host, without waiting for it, that a call waits for a person
    /// (Claude Code's `Notification`, type `permission_prompt`). Its answer is not
    /// read and the turn does not wait for it.
    fn notify_permission_prompt(&self, tool: &str) {
        let Some(hooks) = self.hooks.clone() else {
            return;
        };
        let info = NotificationInfo::permission_prompt(tool);
        let timeout = self.hook_timeout;
        tokio::spawn(async move {
            let _ = tokio::time::timeout(timeout, hooks.notification(&info)).await;
        });
    }

    /// A dispatch whose outcome the protocol cannot tell (a timeout, a dead reader, a
    /// partial write): the turn may exist on the server. The session is CLOSED with a
    /// diagnostic rather than admitting another turn on a slot nobody can account for.
    async fn close_indeterminate(&self, method: &str, detail: &str) {
        {
            let mut state = self.lock();
            // The diagnostic goes out BEFORE `closed` stops non-terminal events.
            state.push_out_of_band(AgentEvent::ProviderNotice {
                kind: "dispatch_outcome_unknown".to_owned(),
                data: json!({
                    "provider": "codex",
                    "method": method,
                    "detail": detail,
                    "note": "the session is closed: a turn may exist on the provider",
                }),
            });
            state.closed = true;
            state.turn = None;
            state.turn_id = None;
            state.dispatch = Dispatch::Idle;
            state.owner_pending = false;
            state.stop = None;
            state.prompt_stop = None;
            state.pending.clear();
        }
        self.wake.notify_waiters();
        let _ = self.process.shutdown().await;
    }

    /// The turn an `interrupt` that arrived before the dispatch ends: nothing left the
    /// adapter, so the turn is `done interrupted` with no round-trip to cancel.
    fn stopped_turn(
        &self,
        sink: &mpsc::UnboundedSender<AgentEvent>,
        _cause: StopCause,
        model: Option<String>,
    ) {
        let _ = sink.send(AgentEvent::Done {
            stop_reason: StopReason::Interrupted,
            subtype: Some("interrupted".to_owned()),
            is_error: false,
            result_text: None,
            usage: crate::agent::Usage::default(),
            cost: crate::agent::Cost::default(),
            duration_ms: 0,
            duration_api_ms: None,
            num_turns: 0,
            model,
            provider_session_id: Some(self.thread_id.clone()),
            structured_output: None,
            error: None,
        });
    }

    /// The turn a blocked `user_prompt_submit` ends: no `turn/start` leaves, the
    /// reason is said, and the reservation closes with `done { num_turns: 0 }`
    /// carrying the CLI's exact text.
    ///
    /// The events go to the stream `send_turn` already reserved, not to a new one: a
    /// `system_message` the hook emitted before blocking must keep its place (notice,
    /// then `prompt_blocked`, then `done`). No lock is taken here — the caller passes
    /// what it read under its own lock.
    fn blocked_turn(
        &self,
        sink: &mpsc::UnboundedSender<AgentEvent>,
        prompt: &str,
        reason: &str,
        model: Option<String>,
    ) {
        let _ = sink.send(AgentEvent::ProviderNotice {
            kind: "prompt_blocked".to_owned(),
            data: json!({
                "provider": "codex",
                "hook": "user_prompt_submit",
                "reason": reason,
            }),
        });
        let _ = sink.send(AgentEvent::Done {
            stop_reason: StopReason::Completed,
            subtype: None,
            is_error: false,
            result_text: Some(prompt_blocked_text(reason, prompt)),
            usage: crate::agent::Usage::default(),
            cost: crate::agent::Cost::default(),
            duration_ms: 0,
            duration_api_ms: None,
            num_turns: 0,
            model,
            provider_session_id: Some(self.thread_id.clone()),
            structured_output: None,
            error: None,
        });
    }

    fn notice(&self, kind: &str, data: Value) {
        self.emit(AgentEvent::ProviderNotice {
            kind: kind.to_owned(),
            data,
        });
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

    // -- inbound ---------------------------------------------------------------

    fn on_notification(&self, method: &str, params: &Value) {
        let notification = match Notification::parse(method, params) {
            Ok(notification) => notification,
            Err(reason) => {
                tracing::warn!(%reason, "codex notification dropped");
                return;
            },
        };
        let mut events = Vec::new();
        {
            let mut state = self.lock();
            match &notification {
                Notification::TurnStarted(envelope) => {
                    let main = envelope
                        .thread_id
                        .as_deref()
                        .is_none_or(|thread| thread == self.thread_id);
                    if main && state.turn.is_some() && state.turn_id.is_none() {
                        state.turn_id = Some(envelope.turn.id.clone());
                        self.turn_known.notify_waiters();
                    }
                },
                Notification::RequestResolved(resolved) => {
                    state
                        .pending
                        .retain(|_, ask| ask.rpc_id != resolved.request_id);
                },
                Notification::TurnCompleted(_) => {
                    // Settle the end of the turn below, with the cause in hand.
                },
                _ => {},
            }
            let stop = state.stop;
            for mut event in state.map.map(notification) {
                if let (
                    Some(StopCause::TimedOut(after_ms)),
                    AgentEvent::Done {
                        stop_reason,
                        is_error,
                        error,
                        ..
                    },
                ) = (stop, &mut event)
                    && *stop_reason == StopReason::Interrupted
                {
                    *stop_reason = StopReason::Error;
                    *is_error = true;
                    *error = Some(ProviderError::Timeout { after_ms });
                }
                events.push(event);
            }
        }
        for event in events {
            self.emit(event);
        }
    }

    async fn on_request(&self, id: Value, method: &str, params: &Value) {
        let request = match ServerRequest::parse(method, params) {
            Ok(request) => request,
            Err(reason) => {
                tracing::warn!(%reason, "codex server request refused");
                let _ = self
                    .process
                    .respond_error(&id, -32602, "invalid params")
                    .await;
                return;
            },
        };
        if let ServerRequest::Unknown(method) = &request {
            let _ = self
                .process
                .respond_error(&id, -32601, "method not supported by this client")
                .await;
            self.notice("unsupported_server_request", json!({ "method": method }));
            return;
        }
        let ask = self.lock().map.ask_for(&request);
        let Some(mut ask) = ask else {
            // An elicitation that is not an MCP tool approval: nobody can fill it in.
            let server = match &request {
                ServerRequest::Elicitation(elicitation) => elicitation.server_name.clone(),
                _ => String::new(),
            };
            let _ = self
                .process
                .respond(&id, super::wire::elicitation_response("decline", None))
                .await;
            self.notice("mcp_elicitation_declined", json!({ "server": server }));
            return;
        };
        // A native approval can execute outside the turn's sandbox or grant a
        // broader permission profile. The frozen read-only ceiling therefore
        // vetoes every native request, even under Trust. MCP elicitations keep
        // the host's separate tool profile/policy (including read approvals).
        let decision = if self.read_only && !matches!(&request, ServerRequest::Elicitation(_)) {
            PolicyDecision::Deny
        } else {
            let state = self.lock();
            state.policy.decide(&ask.tool, Some(&ask.arg), ask.category)
        };
        match decision {
            PolicyDecision::Allow | PolicyDecision::Deny => {
                let allow = decision == PolicyDecision::Allow;
                let verdict = if allow {
                    PermissionDecision::allow_once()
                } else {
                    PermissionDecision::deny()
                };
                if let Ok((answer, _)) = answer_for(&ask.kind, &ask.scopes, &verdict) {
                    let _ = self.process.respond(&id, answer).await;
                }
                self.notice(
                    if allow {
                        "permission_allowed_by_policy"
                    } else {
                        "permission_denied_by_policy"
                    },
                    json!({ "tool": ask.tool }),
                );
                // The synthesised `tool_call`, if any, still has to be announced.
                for event in ask.events.drain(..) {
                    if !matches!(event, AgentEvent::PermissionAsk { .. }) {
                        self.emit(event);
                    }
                }
            },
            PolicyDecision::Ask => self.raise(id, ask),
        }
    }

    /// Registers the request, then emits its events (the request is answerable as
    /// soon as the consumer sees the `permission_ask`).
    fn raise(&self, rpc_id: Value, ask: Ask) {
        // A call now waits for a person: Claude Code's `Notification`
        // (`permission_prompt`, contract v7), told once, without waiting for it.
        self.notify_permission_prompt(&ask.tool);
        let request_id = format!("codex-ask-{}", self.ask_seq.fetch_add(1, Ordering::SeqCst));
        self.lock().pending.insert(
            request_id.clone(),
            PendingAsk {
                rpc_id,
                kind: ask.kind,
                scopes: ask.scopes,
            },
        );
        for mut event in ask.events {
            if let AgentEvent::PermissionAsk {
                request_id: slot, ..
            } = &mut event
            {
                slot.clone_from(&request_id);
            }
            self.emit(event);
        }
    }

    fn on_death(&self, code: Option<i32>) {
        let error = ProviderError::ProcessExited { code };
        let was_closed = {
            let mut state = self.lock();
            state.dead.get_or_insert(error.clone());
            state.pending.clear();
            state.closed
        };
        if !was_closed {
            // Terminal for the running turn; out of band (and harmless) otherwise.
            let turn_running = self.lock().turn.is_some();
            if turn_running {
                self.emit(AgentEvent::Error { error });
            }
        }
        self.wake.notify_waiters();
    }

    fn turn_params(&self, state: &State, input: &TurnInput) -> TurnStartParams {
        let (approval, sandbox) = policy_axes_with_read_only(state.policy.mode, self.read_only);
        let sandbox_policy = match sandbox {
            SandboxMode::ReadOnly => SandboxPolicy::ReadOnly,
            // INVARIANT — these are EFFECTIVE paths, resolved once at the opening
            // (`agent::roots`, called by `CodexProvider::build`): the working directory and
            // every extra directory it kept. A `writableRoots` entry that is a symlink ALIAS
            // describes a path no tool ever touches, so the sandbox refuses the writes the
            // person authorized (measured 04/12/2026: the backend's own root is a symlink).
            // Nothing may put an unresolved path back in here.
            SandboxMode::WorkspaceWrite => SandboxPolicy::WorkspaceWrite {
                writable_roots: if self.extra_dirs.is_empty() {
                    Vec::new()
                } else {
                    std::iter::once(self.cwd.clone())
                        .chain(self.extra_dirs.iter().cloned())
                        .collect()
                },
            },
        };
        TurnStartParams {
            thread_id: self.thread_id.clone(),
            input: input
                .blocks
                .iter()
                .filter_map(|block| match block {
                    InputBlock::Text { text } if text.is_empty() => None,
                    InputBlock::Text { text } => Some(UserInput::Text { text: text.clone() }),
                    InputBlock::Image {
                        media_type,
                        data_base64,
                    } => Some(UserInput::Image {
                        url: format!("data:{media_type};base64,{data_base64}"),
                    }),
                })
                .collect(),
            model: state.model.clone(),
            approval_policy: Some(approval),
            sandbox_policy: Some(sandbox_policy),
            effort: None,
        }
    }

    /// Cancels the turn of `seq`, under the wire gate: the interrupt may only follow the
    /// `turn/start` it cancels, and only while THAT turn still holds the slot. A late
    /// interrupt (the turn ended, or a newer one started) does nothing.
    async fn request_interrupt(&self, seq: u64) -> Result<(), ProviderError> {
        let _gate = self.wire_gate.lock().await;
        let turn_id = {
            let state = self.lock();
            if state.turn_seq != seq || state.turn.is_none() || state.dispatch != Dispatch::Written
            {
                return Ok(());
            }
            state.turn_id.clone().ok_or(ProviderError::Closed)?
        };
        let params = serde_json::to_value(TurnInterruptParams {
            thread_id: self.thread_id.clone(),
            turn_id,
        })
        .map_err(|_| ProviderError::protocol("interrupt parameters"))?;
        self.process
            .request("turn/interrupt", params, REQUEST_TIMEOUT)
            .await
            .map(|_| ())
    }
}

enum OutOfBandNext {
    Event(Box<AgentEvent>),
    Empty,
    End,
}

async fn pump(core: Arc<Core>, mut inbound: mpsc::UnboundedReceiver<Inbound>) {
    while let Some(message) = inbound.recv().await {
        match message {
            Inbound::Notification { method, params } => core.on_notification(&method, &params),
            Inbound::Request { id, method, params } => core.on_request(id, &method, &params).await,
            Inbound::Malformed(reason) => tracing::warn!(%reason, "codex line ignored"),
            Inbound::Closed { code } => {
                core.on_death(code);
                break;
            },
        }
    }
}

/// The turn slot `send_turn` takes before it awaits a hook.
///
/// A `send_turn` future can be dropped while it waits (`interrupt`, a cancelled turn,
/// a dropped stream). Without this guard the reservation would stay in `State::turn`
/// for the life of the session and every later `send_turn` would answer
/// `TurnInProgress`. It only covers the pre-send window: it is disarmed BEFORE the
/// dispatch, because from the first byte written the turn may exist server-side and the
/// slot must stay taken until a refusal or the turn's own terminal.
struct TurnSlot {
    core: Arc<Core>,
    seq: u64,
    armed: bool,
}

impl TurnSlot {
    fn take(core: Arc<Core>, seq: u64) -> Self {
        Self {
            core,
            seq,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for TurnSlot {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let mut state = self.core.lock();
        // A newer turn owns the slot: never clear someone else's.
        if state.turn_seq == self.seq {
            state.turn = None;
            state.turn_id = None;
            state.prompt_stop = None;
        }
    }
}

/// A live Codex session.
pub struct CodexSession {
    core: Arc<Core>,
    capabilities: Capabilities,
}

impl std::fmt::Debug for CodexSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CodexSession")
            .field("thread_id", &self.core.thread_id)
            .field("pid", &self.core.process.pid())
            .finish_non_exhaustive()
    }
}

impl CodexSession {
    pub(crate) fn new(core: Arc<Core>) -> Self {
        let capabilities = core.capabilities.clone();
        Self { core, capabilities }
    }
}

#[async_trait]
impl AgentSession for CodexSession {
    fn capabilities(&self) -> &Capabilities {
        &self.capabilities
    }

    fn resume_token(&self) -> Option<ResumeToken> {
        self.capabilities.resume.then(|| {
            ResumeToken::new(
                ProviderKind::Codex,
                1,
                json!({ "thread_id": self.core.thread_id }),
            )
        })
    }

    async fn send_turn(&self, input: TurnInput) -> Result<EventStream, ProviderError> {
        self.core.usable()?;
        if input.has_images() {
            // Reuse the SDK's conservative, checked MIME/base64/size contract.
            // It writes nothing and creates no temporary file.
            crate::providers::claude_code::input::content_blocks(&input)?;
        }
        if input.joined_text().trim().is_empty() && !input.has_images() {
            return Err(ProviderError::invalid("a turn needs some text"));
        }
        let prompt = input.joined_text();
        let (sender, receiver) = mpsc::unbounded_channel();
        // The blocked path answers on the SAME stream: a `system_message` the hook
        // emits before blocking must not be thrown away with a dropped receiver.
        let sink = sender.clone();
        // The turn slot is taken BEFORE the hook runs, so a second concurrent
        // `send_turn` is refused here instead of asking the hook twice.
        let (seq, stop_hook) = {
            let mut state = self.core.lock();
            if state.closed {
                return Err(ProviderError::Closed);
            }
            if state.turn.is_some() || state.owner_pending {
                return Err(ProviderError::TurnInProgress);
            }
            if input.has_images()
                && !state
                    .model
                    .as_deref()
                    .and_then(|model| self.core.image_models.get(model))
                    .copied()
                    .unwrap_or(false)
            {
                return Err(ProviderError::unsupported("images"));
            }
            state.turn = Some(sender);
            state.turn_id = None;
            state.stop = None;
            let (stop_sender, stop_hook) = watch::channel(false);
            state.prompt_stop = Some(stop_sender);
            state.turn_seq += 1;
            state.map.begin_turn();
            (state.turn_seq, stop_hook)
        };
        // Releases the reservation if this future is dropped mid-hook (interrupt,
        // cancelled turn, dropped stream): the session must not stay in
        // `TurnInProgress` because an abandoned `send_turn` kept the slot.
        let mut slot = TurnSlot::take(Arc::clone(&self.core), seq);
        // Claude Code's `UserPromptSubmit` (contract v7): asked before anything of the
        // turn reaches the provider. A blocked prompt never sends `turn/start`.
        let submitted = self.core.user_prompt_submit(&prompt, stop_hook).await;
        if let Some(reason) = submitted.block_reason() {
            // The guard must be gone before anything else touches the state; the
            // events go to the stream already reserved, so the hook's own
            // `system_message` keeps its place ahead of `prompt_blocked`.
            let model = {
                let mut state = self.core.lock();
                if state.turn_seq == seq {
                    state.prompt_stop = None;
                    state.turn = None;
                }
                state.model.clone()
            };
            slot.disarm();
            self.core.blocked_turn(&sink, &prompt, reason, model);
            drop(sink);
            return Ok(Box::pin(
                tokio_stream::wrappers::UnboundedReceiverStream::new(receiver),
            ));
        }
        // ONE serialized decision, under a single lock: the stop and the close, the image
        // gate, the wire snapshot, and the "turn/start may be written" mark. An
        // `interrupt()` racing this block takes the lock either before it (its `stop` is
        // read here, so nothing is written) or after it (it sees `Writing`, and the
        // dispatch owner issues the interrupt once the turn id is known) — so a
        // `turn/interrupt` can never precede the `turn/start` it cancels.
        let (stopped, params, effort) = {
            let mut state = self.core.lock();
            if state.closed || state.turn_seq != seq || state.turn.is_none() {
                return Err(ProviderError::Closed);
            }
            if state.stop.is_some() {
                (true, None, None)
            } else {
                // The model may have moved while the hook ran (`set_model`): the image gate
                // is decided HERE, at the same atomic boundary as the snapshot.
                if input.has_images()
                    && !state
                        .model
                        .as_deref()
                        .and_then(|model| self.core.image_models.get(model))
                        .copied()
                        .unwrap_or(false)
                {
                    return Err(ProviderError::unsupported("images"));
                }
                let mut params = self.core.turn_params(&state, &input);
                let mut effort =
                    self.core
                        .efforts
                        .plan(state.effort, state.effort_sent, state.model.as_deref());
                params.effort = effort.field.take();
                // `session_start`'s context opens the first user message, and
                // `user_prompt_submit`'s follows the prompt, as the native harness does.
                // Both are CLONED here: they are consumed only once a turn is dispatched,
                // so a turn abandoned before that keeps them for the next one.
                if let Some(text) = state.session_context.clone() {
                    params.input.insert(0, UserInput::Text { text });
                }
                if let Some(text) = submitted.context_text() {
                    params.input.push(UserInput::Text {
                        text: text.to_owned(),
                    });
                }
                state.prompt_stop = None;
                state.dispatch = Dispatch::Writing;
                state.owner_pending = true;
                (
                    false,
                    Some(params),
                    Some((state.effort, effort.sent, effort.notice)),
                )
            }
        };
        if stopped {
            let model = {
                let mut state = self.core.lock();
                if state.turn_seq == seq {
                    state.prompt_stop = None;
                    state.turn = None;
                    state.turn_id = None;
                }
                state.model.clone()
            };
            slot.disarm();
            self.core.stopped_turn(&sink, StopCause::Interrupted, model);
            drop(sink);
            return Ok(Box::pin(
                tokio_stream::wrappers::UnboundedReceiverStream::new(receiver),
            ));
        }
        let params = match params {
            Some(params) => params,
            None => return Err(ProviderError::protocol("turn parameters")),
        };
        let params = match serde_json::to_value(params) {
            Ok(params) => params,
            // Nothing was written: the reservation is released by `slot` on return, and
            // the `Writing` mark goes back to `Idle`.
            Err(_) => {
                let mut state = self.core.lock();
                if state.turn_seq == seq {
                    state.dispatch = Dispatch::Idle;
                    state.owner_pending = false;
                }
                return Err(ProviderError::protocol("turn parameters"));
            },
        };
        // From here on the request may be WRITTEN: the dispatch is handed to an owner a
        // dropped `send_turn` cannot abandon. The slot is released by that owner on a
        // PROVEN refusal, closed on an unknown outcome, and otherwise left to the turn's
        // own terminal.
        slot.disarm();
        let (answered, answer) = tokio::sync::oneshot::channel();
        let (asked_effort, mut effort_sent, notice) = effort.unwrap_or_default();
        {
            let core = Arc::clone(&self.core);
            tokio::spawn(async move {
                // The dispatch write takes the wire gate: a cancel can never be written
                // before the turn it cancels. The gate is dropped before any cancel path
                // (which takes it again).
                let mut effort_refused = false;
                let outcome = {
                    let _gate = core.wire_gate.lock().await;
                    // A refusal of a turn that carries an effort is asked once more
                    // without it: an effort never fails a turn (contract v10). Refused is
                    // proven, no turn exists.
                    let mut plain = params.clone();
                    let carried = plain
                        .as_object_mut()
                        .is_some_and(|fields| fields.remove("effort").is_some());
                    let first = core
                        .process
                        .request_classified("turn/start", params, REQUEST_TIMEOUT)
                        .await;
                    match first {
                        Err((_, super::transport::RequestFailure::Refused)) if carried => {
                            effort_refused = true;
                            core.process
                                .request_classified("turn/start", plain, REQUEST_TIMEOUT)
                                .await
                        },
                        other => other,
                    }
                };
                let turn_id = match outcome {
                    Ok(result) => match serde_json::from_value::<TurnStartResult>(result) {
                        Ok(result) => result.turn.id,
                        // The server answered, we cannot read the id: the turn may exist.
                        // No newer turn could have been admitted (ownership was pending),
                        // so closing here corrupts nobody — it refuses the next admission.
                        Err(_) => {
                            core.close_indeterminate("turn/start", "malformed result")
                                .await;
                            let _ = answered.send(Err(ProviderError::protocol(
                                "malformed `turn/start` result",
                            )));
                            return;
                        },
                    },
                    // A proven refusal (a JSON-RPC error) or a request that never left: no
                    // turn exists, so the ownership — and the slot, if still ours — go back.
                    Err((error, super::transport::RequestFailure::Refused))
                    | Err((error, super::transport::RequestFailure::NotWritten)) => {
                        {
                            let mut state = core.lock();
                            if state.turn_seq == seq {
                                state.turn = None;
                                state.turn_id = None;
                                state.dispatch = Dispatch::Idle;
                            }
                            state.owner_pending = false;
                        }
                        let _ = answered.send(Err(error));
                        return;
                    },
                    // A timeout, a dead reader or a partial write: the server may be
                    // running the turn whose answer was lost. Closing is the only safe
                    // answer, and no newer turn was admitted while we owned the dispatch.
                    Err((error, super::transport::RequestFailure::Indeterminate)) => {
                        core.close_indeterminate("turn/start", &error.to_string())
                            .await;
                        let _ = answered.send(Err(error));
                        return;
                    },
                };
                let stop = {
                    let mut state = core.lock();
                    // The turn ran: its input carried the context, so it is consumed
                    // exactly once — even when the turn's terminal arrived before this
                    // answer and its stream is already closed.
                    state.session_context = None;
                    if effort_refused {
                        effort_sent = state.effort_sent;
                    }
                    state.effort_sent = effort_sent;
                    let alive = state.turn_seq == seq && state.turn.is_some();
                    if alive {
                        if state.turn_id.is_none() {
                            state.turn_id = Some(turn_id);
                        }
                        state.dispatch = Dispatch::Written;
                    }
                    // The ownership ends here: admission is open again, for a turn that
                    // starts with a clean slot.
                    state.owner_pending = false;
                    if alive { state.stop } else { None }
                };
                core.turn_known.notify_waiters();
                // An interrupt that arrived while the request was in flight and whose turn
                // is still alive: the cancel is tied to THIS seq (never to a newer turn).
                if stop.is_some() {
                    let _ = core.request_interrupt(seq).await;
                }
                if let Some(after_ms) = core.turn_timeout_ms {
                    let core = Arc::clone(&core);
                    tokio::spawn(async move {
                        tokio::time::sleep(Duration::from_millis(after_ms)).await;
                        let active = {
                            let mut state = core.lock();
                            let active = state.turn_seq == seq && state.turn.is_some();
                            if active {
                                state.stop.get_or_insert(StopCause::TimedOut(after_ms));
                            }
                            active
                        };
                        if active {
                            let _ = core.request_interrupt(seq).await;
                        }
                    });
                }
                let _ = answered.send(Ok(effort_refused));
            });
        }
        // The retry may have reached its terminal before turn/start even answered.
        // Prepend exactly one verdict to THIS receiver, never to the current (possibly
        // newer) turn or out-of-band queue. Nothing has been yielded to the caller yet.
        let verdict = match answer.await {
            Ok(Ok(true)) => Some(effort_ignored(asked_effort)),
            Ok(Ok(false)) => notice,
            // The refusal is the answer of `send_turn`; the owner already released the slot.
            Ok(Err(error)) => return Err(error),
            Err(_) => return Err(ProviderError::Closed),
        };
        use futures::StreamExt;
        Ok(Box::pin(futures::stream::iter(verdict).chain(
            tokio_stream::wrappers::UnboundedReceiverStream::new(receiver),
        )))
    }

    async fn answer_permission(
        &self,
        request_id: &str,
        decision: PermissionDecision,
    ) -> Result<(), ProviderError> {
        self.core.usable()?;
        let (rpc_id, answer, interrupt, seq) = {
            let mut state = self.core.lock();
            let Some(pending) = state.pending.get(request_id) else {
                return Err(ProviderError::invalid(
                    "unknown or already answered permission request",
                ));
            };
            if let PermissionDecision::Allow { scope, .. } = &decision
                && !self.capabilities.permission_scopes.contains(scope)
            {
                return Err(ProviderError::unsupported("permission_scope"));
            }
            let (answer, interrupt) = answer_for(&pending.kind, &pending.scopes, &decision)?;
            let rpc_id = pending.rpc_id.clone();
            let seq = state.turn_seq;
            state.pending.remove(request_id);
            (rpc_id, answer, interrupt, seq)
        };
        self.core.process.respond(&rpc_id, answer).await?;
        if interrupt {
            // A denial that stops the turn it belongs to (never a newer one): best effort,
            // the answer is already sent.
            let _ = self.core.request_interrupt(seq).await;
        }
        Ok(())
    }

    async fn answer_question(
        &self,
        _question_id: &str,
        _answer: QuestionAnswer,
    ) -> Result<(), ProviderError> {
        self.core.usable()?;
        Err(ProviderError::unsupported("native_question"))
    }

    async fn interrupt(&self, _scope: InterruptScope) -> Result<InterruptOutcome, ProviderError> {
        if self.core.is_closed() {
            return Err(ProviderError::Closed);
        }
        let (running, dispatch, seq) = {
            let mut state = self.core.lock();
            let running = state.turn.is_some();
            if running {
                state.stop.get_or_insert(StopCause::Interrupted);
                if let Some(signal) = &state.prompt_stop {
                    signal.send_replace(true);
                }
            }
            (running, state.dispatch, state.turn_seq)
        };
        if !running {
            return Ok(InterruptOutcome::default());
        }
        match dispatch {
            // Nothing written yet: `send_turn` sees `stop` at its own final check and
            // ends the turn locally — no turn id exists to interrupt.
            Dispatch::Idle => {},
            // `turn/start` is in flight: the dispatch owner issues the interrupt once it
            // knows the turn id, so a cancel can never precede the turn.
            Dispatch::Writing => {},
            Dispatch::Written => self.core.request_interrupt(seq).await?,
        }
        // `turn_only` and `turn_and_tools` stop the same things here: Codex has one
        // interruption, and no tool of its own to cut.
        Ok(InterruptOutcome {
            turn_interrupted: true,
            tools_cancelled: 0,
            diagnostic: Some(ProcessDiagnostic {
                pid: self.core.process.pid(),
                killed_pids: Vec::new(),
            }),
        })
    }

    async fn cancel_tools(&self, _scope: CancelScope) -> Result<CancelOutcome, ProviderError> {
        if self.core.is_closed() {
            return Err(ProviderError::Closed);
        }
        Err(ProviderError::unsupported("tool_cancel"))
    }

    async fn set_model(&self, model: &str) -> Result<(), ProviderError> {
        self.core.usable()?;
        if model.trim().is_empty() || model.chars().any(|c| c.is_whitespace() || c.is_control()) {
            return Err(ProviderError::invalid("empty or malformed model name"));
        }
        let mut state = self.core.lock();
        state.model = Some(model.to_owned());
        state.map.set_model(Some(model.to_owned()));
        Ok(())
    }

    /// Kept, and written on the next `turn/start`: the running turn keeps its effort.
    async fn set_reasoning_effort(
        &self,
        effort: Option<ReasoningEffort>,
    ) -> Result<(), ProviderError> {
        self.core.usable()?;
        self.core.lock().effort = effort;
        Ok(())
    }

    async fn set_policy_mode(
        &self,
        mode: PolicyMode,
        _native: Option<&str>,
    ) -> Result<(), ProviderError> {
        self.core.usable()?;
        if let Some(ceiling) = &self.core.ceiling
            && mode > ceiling.mode
        {
            return Err(ProviderError::unsupported("policy_ceiling"));
        }
        self.core.lock().policy.mode = mode;
        Ok(())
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
        let turn = {
            let mut state = self.core.lock();
            if state.closed {
                return Ok(());
            }
            state.closed = true;
            if let Some(signal) = state.prompt_stop.take() {
                signal.send_replace(true);
            }
            state.pending.clear();
            state.turn.is_some()
        };
        if turn {
            self.core.emit(AgentEvent::Error {
                error: ProviderError::Closed,
            });
        }
        self.core.wake.notify_waiters();
        self.core.process.shutdown().await;
        Ok(())
    }
}

impl Drop for CodexSession {
    fn drop(&mut self) {
        // A session dropped without `close`: the child is `kill_on_drop`, and the
        // group is killed here so nothing it started outlives it.
        let process = Arc::clone(&self.core.process);
        if self.core.is_closed() {
            return;
        }
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move { process.shutdown().await });
        }
    }
}

#[cfg(test)]
mod effort_tests {
    use super::*;
    use ReasoningEffort::{High, Low, Max, Medium};

    fn model(id: &str, default: ReasoningEffort, efforts: &[ReasoningEffort]) -> ModelInfo {
        let mut info = ModelInfo::new(id);
        info.supported_efforts = Some(efforts.to_vec());
        info.default_effort = Some(default);
        info
    }

    fn efforts(launch: Option<&str>) -> Efforts {
        Efforts::new(
            launch.map(str::to_owned),
            Some("a".into()),
            vec![
                model("a", Medium, &[Low, Medium, High]),
                model("b", Low, &[Low, High]),
                model("none", Low, &[]),
            ],
        )
    }

    #[test]
    fn nothing_asked_writes_and_says_nothing() {
        let plan = efforts(Some("high")).plan(None, None, Some("a"));
        assert_eq!(
            plan,
            EffortPlan {
                field: None,
                sent: None,
                notice: None
            }
        );
    }

    #[test]
    fn an_effort_is_on_every_turn_and_said_once() {
        let known = efforts(None);
        let first = known.plan(Some(High), None, Some("a"));
        assert_eq!(first.field.as_deref(), Some("high"));
        assert_eq!(first.notice, Some(effort_applied(Some(High))));
        let second = known.plan(Some(High), first.sent, Some("a"));
        assert_eq!(second.field.as_deref(), Some("high"));
        assert_eq!(second.notice, None);
        // A model nobody described gets the level asked.
        let other = known.plan(Some(Max), None, Some("unlisted"));
        assert_eq!(other.field.as_deref(), Some("max"));
    }

    #[test]
    fn the_way_back_is_the_launch_level_when_it_was_chosen_else_the_models_default() {
        let field = |launch, on| efforts(launch).plan(None, Some(High), Some(on)).field;
        assert_eq!(field(Some("low"), "a").as_deref(), Some("low"));
        assert_eq!(field(Some("low"), "b").as_deref(), Some("low"));
        // Launched on the default of `a`: on `b`, the default of `b`.
        assert_eq!(field(Some("medium"), "a").as_deref(), Some("medium"));
        assert_eq!(field(Some("medium"), "b").as_deref(), Some("low"));
        assert_eq!(field(None, "a").as_deref(), Some("medium"));
        let back = efforts(None).plan(None, Some(High), Some("a"));
        assert_eq!((back.sent, back.notice), (None, Some(effort_applied(None))));
    }

    #[test]
    fn a_way_back_nobody_knows_is_said_and_tried_again() {
        let blind = Efforts::new(None, Some("a".into()), Vec::new());
        let plan = blind.plan(None, Some(High), Some("a"));
        assert_eq!(
            plan,
            EffortPlan {
                field: None,
                sent: Some(High),
                notice: Some(effort_ignored(None))
            }
        );
    }

    #[test]
    fn a_level_the_model_does_not_take_is_ignored_and_leaves_the_launch_value() {
        let known = efforts(None);
        let plan = known.plan(Some(Max), Some(High), Some("a"));
        assert_eq!(plan.field.as_deref(), Some("medium"));
        assert_eq!(plan.notice, Some(effort_ignored(Some(Max))));
        let plan = known.plan(Some(High), None, Some("none"));
        assert_eq!(plan.field, None);
        assert_eq!(plan.notice, Some(effort_ignored(Some(High))));
    }
}
