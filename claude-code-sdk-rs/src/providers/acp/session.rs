//! The ACP session: one agent process, a pump that turns what it says into events,
//! permissions and the turn lifecycle (contract §2, §9, §10).
//!
//! # Event routing (§9)
//!
//! Every event has exactly one destination. While a turn runs, events go to the
//! turn's stream; a turn stream that was dropped does not stop the turn, and the rest
//! of it goes out of band. Outside a turn they go to the out-of-band buffer (1024
//! events; the oldest are dropped and a `provider_notice { lagged }` says how many).
//! A turn lasts from the acceptance of `send_turn` (the `session/prompt` request) to
//! the emission of its terminal event: `done` for every answer of the agent, `error`
//! only for a dead process (or `closed`).
//!
//! # Permissions
//!
//! Each `session/request_permission` becomes a `permission_ask`, answered with
//! [`AgentSession::answer_permission`] (see [`super::map::answer_for`]). The neutral
//! policy is applied first, locally: a request the session's [`ToolPolicy`] denies is
//! rejected without asking anyone, one it allows is accepted.
//!
//! # Interruption (§10)
//!
//! ACP has `session/cancel` only: `interrupt` answers every pending permission request
//! `cancelled` (the protocol requires it), sends the notification, and the turn ends
//! with `done interrupted` when the agent answers `session/prompt` with `cancelled`.
//! `cancel_tools` is `Unsupported { tool_cancel }`.
//!
//! # Requests of the agent this client does not serve
//!
//! The client announces no `fs` and no `terminal` capability. A `fs/*`, `terminal/*`
//! (or any unknown) request is answered `-32601` (method not found) and noted once per
//! method by `provider_notice { unsupported_agent_request }`.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::sync::{Notify, mpsc, watch};

use super::AcpConfig;
use super::map::{Ask, MapConfig, MapState, answer_for, auto_answer, mode_id_for, session_answer};
use super::transport::{Inbound, Process};
use super::wire::{
    CancelParams, ModeInfo, ModeState, PermissionOption, PermissionRequest, PromptBlock,
    PromptParams, SessionNotification, SetModeParams,
};
use crate::agent::{
    AgentEvent, AgentSession, CancelOutcome, CancelScope, Capabilities, EventStream, HookReply,
    InputBlock, InterruptOutcome, InterruptScope, NotificationInfo, PermissionDecision,
    PermissionScope, PolicyDecision, PolicyMode, ProcessDiagnostic, PromptInfo, ProviderError,
    ProviderKind, QuestionAnswer, ResumeToken, SessionHooks, SessionLimits, StopReason, ToolPolicy,
    TurnInput, prompt_blocked_text,
};

/// Capacity of the out-of-band buffer.
pub(crate) const OUT_OF_BAND_CAPACITY: usize = 1024;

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

/// How long `session/set_mode` may take to be answered.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// What a provider shares with its sessions.
#[derive(Debug, Default)]
pub struct Shared {
    /// A thought chunk was received by some session.
    pub thinking_seen: AtomicBool,
}

/// Why a turn was stopped from outside.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StopCause {
    Interrupted,
    TimedOut(u64),
}

struct PendingAsk {
    rpc_id: Value,
    options: Vec<PermissionOption>,
    /// Canonical tool name the ask is about, for a session-scoped approval.
    tool: String,
}

/// How far the turn went on the wire. The cancel path reads it so that a
/// `session/cancel` can never precede the `session/prompt` it is meant to cancel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Dispatch {
    /// Nothing was written.
    Idle,
    /// `session/prompt` is in flight: its owner issues any pending cancel once the
    /// prompt is written.
    Writing,
    /// The prompt was written.
    Written,
}

pub(crate) struct State {
    closed: bool,
    dead: Option<ProviderError>,
    turn: Option<mpsc::UnboundedSender<AgentEvent>>,
    prompt_id: Option<i64>,
    turn_seq: u64,
    stop: Option<StopCause>,
    /// A fresh sticky signal for THIS pre-dispatch reservation. Never reused by
    /// another seq and never held while the dispatch owner writes an RPC.
    prompt_stop: Option<watch::Sender<bool>>,
    out_of_band: VecDeque<AgentEvent>,
    out_of_band_dropped: u64,
    out_of_band_taken: bool,
    /// A `session/prompt` may have been written: from that moment the turn exists on the
    /// agent even if `send_turn` is gone, so the slot can only be released by a proven
    /// failure or the turn's own terminal.
    dispatch: Dispatch,
    /// A dispatch owner has not resolved yet: its turn's stream may already be closed (the
    /// terminal arrived first), but admission stays refused until the owner resolves.
    owner_pending: bool,
    pending: HashMap<String, PendingAsk>,
    /// Tools approved for the session (session-scoped approvals, mirrors native).
    approved: HashSet<String>,
    policy: ToolPolicy,
    modes: Vec<ModeInfo>,
    noticed: HashSet<String>,
    map: MapState,
    /// Text of the session's `SystemPromptSpec`, kept for the FIRST `send_turn` to
    /// deliver as a leading `text` content block of its `session/prompt` prompt;
    /// taken (and left `None`) on that first turn. `None` from the start when the
    /// session was resumed (the agent has that first turn in its history already,
    /// a notice announced it: resend would duplicate the prompt mid-conversation).
    pending_system_prompt: Option<String>,
    /// What `session_start` added for the model, delivered as a leading text block
    /// of the first `session/prompt`; taken on that first turn, like the system
    /// prompt.
    pending_session_context: Option<String>,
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
            self.prompt_id = None;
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
    process: Arc<Process>,
    session_id: String,
    turn_timeout_ms: Option<u64>,
    ceiling: Option<ToolPolicy>,
    /// The host's hooks at the boundaries this adapter composes itself
    /// (`session_start`, `user_prompt_submit`, `notification`).
    hooks: Option<Arc<dyn SessionHooks>>,
    hook_timeout: Duration,
    shared: Arc<Shared>,
    state: Mutex<State>,
    wake: Notify,
    ask_seq: AtomicU64,
    /// Serializes the writes that decide WHO owns the wire: the dispatch of a prompt and a
    /// cancel. Never held across a hook.
    wire_gate: tokio::sync::Mutex<()>,
}

/// Everything `open` / `resume` hand over to build a session.
pub(crate) struct CoreParts {
    pub(crate) capabilities: Capabilities,
    pub(crate) process: Arc<Process>,
    pub(crate) settings: Arc<AcpConfig>,
    pub(crate) session_id: String,
    pub(crate) limits: SessionLimits,
    pub(crate) ceiling: Option<ToolPolicy>,
    pub(crate) policy: ToolPolicy,
    pub(crate) model: Option<String>,
    pub(crate) deltas: bool,
    pub(crate) login_hint: Option<String>,
    pub(crate) mcp_servers: Vec<String>,
    pub(crate) modes: Option<ModeState>,
    pub(crate) shared: Arc<Shared>,
    pub(crate) initial_events: Vec<AgentEvent>,
    /// Text of the session's `SystemPromptSpec`, delivered as a leading `text`
    /// content block of the first `send_turn`. `None` for a resumed session (ACP
    /// has no system prompt; the agent received it in the first turn of the
    /// original session, which `session/load` replays).
    pub(crate) pending_system_prompt: Option<String>,
    /// The host's hooks, kept only when this provider serves at least one point.
    pub(crate) hooks: Option<Arc<dyn SessionHooks>>,
    /// What `session_start` added for the model, delivered with the first turn.
    pub(crate) pending_session_context: Option<String>,
}

impl Core {
    pub(crate) fn start(parts: CoreParts, inbound: mpsc::UnboundedReceiver<Inbound>) -> Arc<Self> {
        let mut map = MapState::new(MapConfig {
            deltas: parts.deltas,
            cost_basis: parts.capabilities.cost,
            prices: parts.settings.prices.clone(),
            login_hint: parts.login_hint,
            mcp_servers: parts.mcp_servers,
            thinking: parts.capabilities.thinking,
        });
        map.set_model(parts.model);
        let mut state = State {
            closed: false,
            dead: None,
            turn: None,
            prompt_id: None,
            turn_seq: 0,
            stop: None,
            prompt_stop: None,
            out_of_band: VecDeque::new(),
            out_of_band_dropped: 0,
            out_of_band_taken: false,
            dispatch: Dispatch::Idle,
            owner_pending: false,
            pending: HashMap::new(),
            approved: HashSet::new(),
            policy: parts.policy,
            modes: parts
                .modes
                .map(|modes| modes.available_modes)
                .unwrap_or_default(),
            noticed: HashSet::new(),
            map,
            pending_system_prompt: parts.pending_system_prompt,
            pending_session_context: parts.pending_session_context,
        };
        for event in parts.initial_events {
            state.push_out_of_band(event);
        }
        let core = Arc::new(Self {
            capabilities: parts.capabilities,
            process: parts.process,
            session_id: parts.session_id,
            turn_timeout_ms: parts.limits.turn_timeout_ms,
            ceiling: parts.ceiling,
            hooks: parts.hooks,
            hook_timeout: HOOK_TIMEOUT,
            shared: parts.shared,
            state: Mutex::new(state),
            wake: Notify::new(),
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
    /// Code's `UserPromptSubmit`, contract v7), before `session/prompt` leaves. A
    /// hook that does not answer in time is skipped (`hook_timeout`) and the turn
    /// goes on: a hook advises, it never holds the session.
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
                        json!({ "provider": "acp", "hook": "user_prompt_submit" }),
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
                json!({ "provider": "acp", "hook": hook, "message": message }),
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

    /// A prompt whose write failed: it may have been partial, so the prompt may exist on
    /// the agent. The session is CLOSED with a diagnostic rather than admitting another
    /// turn on a slot nobody can account for.
    async fn close_indeterminate(&self, method: &str, detail: &str) {
        {
            let mut state = self.lock();
            // The diagnostic goes out BEFORE `closed` stops non-terminal events.
            state.push_out_of_band(AgentEvent::ProviderNotice {
                kind: "dispatch_outcome_unknown".to_owned(),
                data: json!({
                    "provider": "acp",
                    "method": method,
                    "detail": detail,
                    "note": "the session is closed: a prompt may exist on the agent",
                }),
            });
            state.closed = true;
            state.turn = None;
            state.prompt_id = None;
            state.dispatch = Dispatch::Idle;
            state.owner_pending = false;
            state.stop = None;
            state.prompt_stop = None;
            state.pending.clear();
        }
        self.wake.notify_waiters();
        let _ = self.process.shutdown().await;
    }

    /// The turn an `interrupt` that arrived before the dispatch ends: nothing was written
    /// to the agent, so the turn is `done interrupted` with no `session/cancel`.
    fn stopped_turn(&self, sink: &mpsc::UnboundedSender<AgentEvent>, _cause: StopCause) {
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
            model: None,
            provider_session_id: Some(self.session_id.clone()),
            structured_output: None,
            error: None,
        });
    }

    /// The turn a blocked `user_prompt_submit` ends: no `session/prompt` leaves, the
    /// reason is said, and the reservation closes with `done { num_turns: 0 }` carrying
    /// the CLI's exact text.
    ///
    /// The events go to the stream `send_turn` already reserved, not to a new one: a
    /// `system_message` the hook emitted before blocking must keep its place (notice,
    /// then `prompt_blocked`, then `done`). No lock is taken here.
    fn blocked_turn(&self, sink: &mpsc::UnboundedSender<AgentEvent>, prompt: &str, reason: &str) {
        let _ = sink.send(AgentEvent::ProviderNotice {
            kind: "prompt_blocked".to_owned(),
            data: json!({ "provider": "acp", "hook": "user_prompt_submit", "reason": reason }),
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
            // The turn never reached the agent: no model answered it.
            model: None,
            provider_session_id: Some(self.session_id.clone()),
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
        if method != "session/update" {
            tracing::debug!(%method, "acp notification ignored");
            return;
        }
        let notification = match SessionNotification::parse(params) {
            Ok(notification) => notification,
            Err(reason) => {
                tracing::warn!(%reason, "acp session/update dropped");
                return;
            },
        };
        if notification
            .session_id
            .as_deref()
            .is_some_and(|id| id != self.session_id)
        {
            return;
        }
        let events = {
            let mut state = self.lock();
            let events = state.map.map_update(notification.update);
            if state.map.thinking_seen() {
                self.shared.thinking_seen.store(true, Ordering::SeqCst);
            }
            events
        };
        for event in events {
            self.emit(event);
        }
    }

    async fn on_request(&self, id: Value, method: &str, params: &Value) {
        if method != "session/request_permission" {
            let _ = self
                .process
                .respond_error(
                    &id,
                    -32601,
                    "method not found: this client serves no fs or terminal",
                )
                .await;
            let first = self.lock().noticed.insert(method.to_owned());
            if first {
                self.notice("unsupported_agent_request", json!({ "method": method }));
            }
            return;
        }
        let request: PermissionRequest = match serde_json::from_value(params.clone()) {
            Ok(request) => request,
            Err(_) => {
                let _ = self
                    .process
                    .respond_error(&id, -32602, "invalid params")
                    .await;
                return;
            },
        };
        let mut ask = self.lock().map.ask_for(&request);
        // The policy decides first, and a `deny` wins over any earlier approval
        // (mirrors native policy_args): a tool approved for the session is not
        // asked again, UNLESS the policy denies it.
        let decision = {
            let state = self.lock();
            state.policy.decide(&ask.tool, Some(&ask.arg), ask.category)
        };
        let auto: Option<(Value, &'static str)> = match decision {
            PolicyDecision::Deny => auto_answer(&ask.options, false)
                .map(|answer| (answer, "permission_denied_by_policy")),
            PolicyDecision::Allow => auto_answer(&ask.options, true)
                .map(|answer| (answer, "permission_allowed_by_policy")),
            PolicyDecision::Ask => {
                // A session-scoped approval answers the call without asking again;
                // it is scoped to that tool only (the canonical name), never to
                // another tool. `allow_once` only: a session scope is never
                // translated into a persistent `allow_always`.
                let session_approved = {
                    let state = self.lock();
                    state.approved.contains(&ask.tool)
                };
                if session_approved {
                    session_answer(&ask.options)
                        .map(|answer| (answer, "permission_allowed_by_session"))
                } else {
                    None
                }
            },
        };
        match auto {
            Some((answer, notice)) => {
                let _ = self.process.respond(&id, answer).await;
                self.notice(notice, json!({ "tool": ask.tool }));
                // The synthesised `tool_call`, if any, still has to be announced.
                for event in ask.events.drain(..) {
                    if !matches!(event, AgentEvent::PermissionAsk { .. }) {
                        self.emit(event);
                    }
                }
            },
            None => self.raise(id, ask),
        }
    }

    /// Registers the request, then emits its events (the request is answerable as
    /// soon as the consumer sees the `permission_ask`).
    fn raise(&self, rpc_id: Value, ask: Ask) {
        // A call now waits for a person: Claude Code's `Notification`
        // (`permission_prompt`, contract v7), told once, without waiting for it.
        self.notify_permission_prompt(&ask.tool);
        let request_id = format!("acp-ask-{}", self.ask_seq.fetch_add(1, Ordering::SeqCst));
        self.lock().pending.insert(
            request_id.clone(),
            PendingAsk {
                rpc_id,
                options: ask.options,
                tool: ask.tool,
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

    fn on_prompt_response(&self, id: i64, outcome: Result<Value, super::wire::RpcError>) {
        let events = {
            let mut state = self.lock();
            if state.prompt_id != Some(id) {
                return;
            }
            let stop = state.stop;
            let parsed = match outcome {
                Ok(value) => match serde_json::from_value::<super::wire::PromptResult>(value) {
                    Ok(result) => Ok(result),
                    Err(_) => Err(super::wire::RpcError {
                        code: -32603,
                        message: "malformed session/prompt result".to_owned(),
                        detail: None,
                    }),
                },
                Err(error) => Err(error),
            };
            let mut events = state.map.finish(parsed);
            for event in &mut events {
                if let AgentEvent::Done {
                    stop_reason,
                    is_error,
                    error,
                    provider_session_id,
                    ..
                } = event
                {
                    *provider_session_id = Some(self.session_id.clone());
                    if let Some(StopCause::TimedOut(after_ms)) = stop
                        && *stop_reason == StopReason::Interrupted
                    {
                        *stop_reason = StopReason::Error;
                        *is_error = true;
                        *error = Some(ProviderError::Timeout { after_ms });
                    }
                }
            }
            events
        };
        for event in events {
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

    /// `session/cancel`: every pending permission request is answered `cancelled`
    /// first (the protocol requires it), then the notification goes out.
    /// Cancels the turn of `seq`, under the wire gate: the cancel may only follow the
    /// prompt it cancels, and only while THAT turn still holds the slot. A late cancel
    /// (the turn ended, or a newer one started) writes nothing.
    async fn request_cancel(&self, seq: u64) -> Result<(), ProviderError> {
        let _gate = self.wire_gate.lock().await;
        let pending: Vec<PendingAsk> = {
            let mut state = self.lock();
            if state.turn_seq != seq || state.turn.is_none() || state.dispatch != Dispatch::Written
            {
                return Ok(());
            }
            state.pending.drain().map(|(_, ask)| ask).collect()
        };
        for ask in pending {
            let _ = self
                .process
                .respond(&ask.rpc_id, super::wire::permission_cancelled())
                .await;
        }
        let params = serde_json::to_value(CancelParams {
            session_id: self.session_id.clone(),
        })
        .map_err(|_| ProviderError::protocol("cancel parameters"))?;
        self.process.notify("session/cancel", params).await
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
            Inbound::Response { id, outcome } => core.on_prompt_response(id, outcome),
            Inbound::Malformed(reason) => tracing::warn!(%reason, "acp line ignored"),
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
/// dispatch, because from the first byte written the prompt may exist on the agent and
/// the slot must stay taken until a write failure or the turn's own terminal.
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
            state.prompt_id = None;
            state.prompt_stop = None;
        }
    }
}

/// A live ACP session.
pub struct AcpSession {
    core: Arc<Core>,
    capabilities: Capabilities,
}

impl std::fmt::Debug for AcpSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AcpSession")
            .field("session_id", &self.core.session_id)
            .field("pid", &self.core.process.pid())
            .finish_non_exhaustive()
    }
}

impl AcpSession {
    pub(crate) fn new(core: Arc<Core>) -> Self {
        let capabilities = core.capabilities.clone();
        Self { core, capabilities }
    }

    /// Process id of the agent, for diagnostics and tests.
    pub fn pid(&self) -> Option<u32> {
        self.core.process.pid()
    }
}

#[async_trait]
impl AgentSession for AcpSession {
    fn capabilities(&self) -> &Capabilities {
        &self.capabilities
    }

    fn resume_token(&self) -> Option<ResumeToken> {
        self.capabilities.resume.then(|| {
            ResumeToken::new(
                ProviderKind::Acp,
                1,
                json!({ "session_id": self.core.session_id }),
            )
        })
    }

    async fn send_turn(&self, input: TurnInput) -> Result<EventStream, ProviderError> {
        self.core.usable()?;
        if input.has_images() {
            if !self.capabilities.images {
                return Err(ProviderError::unsupported("images"));
            }
            // Same checked MIME/base64/size envelope as the SDK's CLI image input.
            crate::providers::claude_code::input::content_blocks(&input)?;
        }
        if input.joined_text().trim().is_empty() && !input.has_images() {
            return Err(ProviderError::invalid("a turn needs some text"));
        }
        let prompt = input.joined_text();
        // The turn slot is taken BEFORE the hook runs, so a second concurrent
        // `send_turn` is refused here instead of asking the hook twice.
        let (sender, receiver) = mpsc::unbounded_channel();
        // The blocked path answers on the SAME stream: a `system_message` the hook
        // emits before blocking must not be thrown away with a dropped receiver.
        let sink = sender.clone();
        let id = self.core.process.next_id();
        let (seq, stop_hook) = {
            let mut state = self.core.lock();
            if state.closed {
                return Err(ProviderError::Closed);
            }
            if state.turn.is_some() || state.owner_pending {
                return Err(ProviderError::TurnInProgress);
            }
            state.turn = Some(sender);
            // Recorded before the request leaves: the answer may beat us back.
            state.prompt_id = Some(id);
            state.stop = None;
            let (stop_sender, stop_hook) = watch::channel(false);
            state.prompt_stop = Some(stop_sender);
            state.turn_seq += 1;
            state.map.begin_turn();
            (state.turn_seq, stop_hook)
        };
        // Releases the reservation if this future is dropped mid-hook (interrupt,
        // cancelled turn, dropped stream).
        let mut slot = TurnSlot::take(Arc::clone(&self.core), seq);
        // Claude Code's `UserPromptSubmit` (contract v7): asked before `session/prompt`
        // leaves. A blocked prompt never sends the request.
        let submitted = self.core.user_prompt_submit(&prompt, stop_hook).await;
        if let Some(reason) = submitted.block_reason() {
            // The guard is gone before anything else touches the state; the events go
            // to the stream already reserved, so the hook's own `system_message` keeps
            // its place ahead of `prompt_blocked`.
            {
                let mut state = self.core.lock();
                if state.turn_seq == seq {
                    state.prompt_stop = None;
                    state.turn = None;
                    state.prompt_id = None;
                }
            }
            slot.disarm();
            self.core.blocked_turn(&sink, &prompt, reason);
            drop(sink);
            return Ok(Box::pin(
                tokio_stream::wrappers::UnboundedReceiverStream::new(receiver),
            ));
        }
        // ONE serialized decision, under a single lock: the stop and the close, the
        // session's pending contexts (cloned, not taken), and the "session/prompt may be
        // written" mark. An `interrupt()` racing this block takes the lock either before
        // it (its `stop` is read here, so nothing is written) or after it (it sees
        // `Writing`, and the dispatch owner sends the cancel once the prompt is written) —
        // so a `session/cancel` can never precede the prompt it cancels.
        let (stopped, system_prompt, session_context) = {
            let mut state = self.core.lock();
            if state.closed || state.turn_seq != seq || state.turn.is_none() {
                return Err(ProviderError::Closed);
            }
            if state.stop.is_some() {
                (true, None, None)
            } else {
                // The "may be written" mark is taken in THIS lock: an `interrupt()` after
                // it sees `Writing` and defers its cancel to the dispatch owner.
                state.prompt_stop = None;
                state.dispatch = Dispatch::Writing;
                state.owner_pending = true;
                (
                    false,
                    state.pending_system_prompt.clone(),
                    state.pending_session_context.clone(),
                )
            }
        };
        if stopped {
            {
                let mut state = self.core.lock();
                if state.turn_seq == seq {
                    state.prompt_stop = None;
                    state.turn = None;
                    state.prompt_id = None;
                }
            }
            slot.disarm();
            self.core.stopped_turn(&sink, StopCause::Interrupted);
            drop(sink);
            return Ok(Box::pin(
                tokio_stream::wrappers::UnboundedReceiverStream::new(receiver),
            ));
        }
        let before = usize::from(system_prompt.is_some()) + usize::from(session_context.is_some());
        let after = usize::from(submitted.context_text().is_some());
        let mut blocks = Vec::with_capacity(input.blocks.len() + before + after);
        if let Some(text) = session_context {
            blocks.push(PromptBlock::Text { text });
        }
        if let Some(text) = system_prompt {
            blocks.push(PromptBlock::Text { text });
        }
        blocks.extend(input.blocks.into_iter().filter_map(|block| match block {
            InputBlock::Text { text } if text.is_empty() => None,
            InputBlock::Text { text } => Some(PromptBlock::Text { text }),
            InputBlock::Image {
                media_type,
                data_base64,
            } => Some(PromptBlock::Image {
                mime_type: media_type,
                data: data_base64,
            }),
        }));
        if let Some(text) = submitted.context_text() {
            blocks.push(PromptBlock::Text {
                text: text.to_owned(),
            });
        }
        let params = match serde_json::to_value(PromptParams {
            session_id: self.core.session_id.clone(),
            prompt: blocks,
        }) {
            Ok(params) => params,
            // Nothing was written: the reservation is released by `slot` on return, and
            // the `Writing` mark goes back to `Idle`.
            Err(_) => {
                let mut state = self.core.lock();
                if state.turn_seq == seq {
                    state.dispatch = Dispatch::Idle;
                    state.owner_pending = false;
                }
                return Err(ProviderError::protocol("prompt parameters"));
            },
        };
        // From here on the prompt may be WRITTEN: the dispatch goes to an owner a dropped
        // `send_turn` cannot abandon. The slot is released by that owner when it can prove
        // the prompt never left, closed when it cannot, and otherwise left to the turn's
        // own terminal.
        slot.disarm();
        let (answered, answer) = tokio::sync::oneshot::channel();
        {
            let core = Arc::clone(&self.core);
            tokio::spawn(async move {
                // The dispatch write takes the wire gate: a cancel can never be written
                // before the prompt it cancels. The gate is dropped before any cancel path.
                let written = {
                    let _gate = core.wire_gate.lock().await;
                    core.process
                        .send_ordered(id, "session/prompt", params)
                        .await
                };
                if let Err(error) = written {
                    // A write that failed may have been partial: the prompt may exist on
                    // the agent. No newer turn was admitted while we owned the dispatch, so
                    // closing here corrupts nobody — it refuses the next admission.
                    core.close_indeterminate("session/prompt", &error.to_string())
                        .await;
                    let _ = answered.send(Err(error));
                    return;
                }
                let stop = {
                    let mut state = core.lock();
                    // The prompt was written: what it carried is consumed exactly once,
                    // even when the turn's terminal arrived before we got here.
                    state.pending_system_prompt = None;
                    state.pending_session_context = None;
                    let alive = state.turn_seq == seq && state.turn.is_some();
                    if alive {
                        state.dispatch = Dispatch::Written;
                    }
                    // The ownership ends here: admission is open again.
                    state.owner_pending = false;
                    if alive { state.stop } else { None }
                };
                // An interrupt that arrived while the prompt was in flight and whose turn
                // is still alive: the cancel is tied to THIS seq.
                if stop.is_some() {
                    let _ = core.request_cancel(seq).await;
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
                            let _ = core.request_cancel(seq).await;
                        }
                    });
                }
                let _ = answered.send(Ok(()));
            });
        }
        match answer.await {
            Ok(Ok(())) => {},
            // The refusal is the answer of `send_turn`; the owner already released the slot.
            Ok(Err(error)) => return Err(error),
            Err(_) => return Err(ProviderError::Closed),
        }
        Ok(Box::pin(
            tokio_stream::wrappers::UnboundedReceiverStream::new(receiver),
        ))
    }

    async fn answer_permission(
        &self,
        request_id: &str,
        decision: PermissionDecision,
    ) -> Result<(), ProviderError> {
        self.core.usable()?;
        let (rpc_id, answer, cancel, seq) = {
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
            let (answer, cancel) = answer_for(&pending.options, &decision)?;
            let rpc_id = pending.rpc_id.clone();
            // A "session" approval is remembered for that tool only (mirrors native
            // session.rs:651): it never leaks to another tool or session. The tool
            // is captured after the last borrow of `pending`, so `approved` can be
            // written without holding that borrow.
            let session_tool = if let PermissionDecision::Allow { scope, .. } = &decision
                && *scope == PermissionScope::Session
            {
                Some(pending.tool.clone())
            } else {
                None
            };
            state.pending.remove(request_id);
            if let Some(tool) = session_tool {
                state.approved.insert(tool);
            }
            let seq = state.turn_seq;
            (rpc_id, answer, cancel, seq)
        };
        self.core.process.respond(&rpc_id, answer).await?;
        if cancel {
            // A denial that stops the turn it belongs to (never a newer one): best effort,
            // the answer is already sent.
            let _ = self.core.request_cancel(seq).await;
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
            // Nothing written yet (the turn is still inside its hook): a `session/cancel`
            // sent now would arrive BEFORE the prompt it is meant to cancel. `send_turn`
            // sees `stop` at its own final check and ends the turn locally.
            Dispatch::Idle => {},
            // The prompt is in flight: the dispatch owner sends the cancel once the prompt
            // is written, so the two can never be inverted.
            Dispatch::Writing => {},
            Dispatch::Written => self.core.request_cancel(seq).await?,
        }
        // `turn_only` and `turn_and_tools` stop the same things here: ACP has one
        // cancellation, and no tool of its own to cut.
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
        // `session/set_model` is unstable in the protocol: not used.
        Err(ProviderError::unsupported("set_model_live"))
    }

    async fn set_policy_mode(
        &self,
        mode: PolicyMode,
        native: Option<&str>,
    ) -> Result<(), ProviderError> {
        self.core.usable()?;
        if let Some(ceiling) = &self.core.ceiling
            && mode > ceiling.mode
        {
            return Err(ProviderError::unsupported("policy_ceiling"));
        }
        let mode_id = {
            let state = self.core.lock();
            mode_id_for(mode, native, &state.modes)
        };
        let Some(mode_id) = mode_id else {
            // The agent publishes no mode that matches: the neutral policy cannot
            // reach it (`session/set_mode` only changes modes the agent published).
            return Err(ProviderError::unsupported("set_policy_mode"));
        };
        let params = serde_json::to_value(SetModeParams {
            session_id: self.core.session_id.clone(),
            mode_id,
        })
        .map_err(|_| ProviderError::protocol("set_mode parameters"))?;
        self.core
            .process
            .request("session/set_mode", params, REQUEST_TIMEOUT)
            .await?;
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

impl Drop for AcpSession {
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
