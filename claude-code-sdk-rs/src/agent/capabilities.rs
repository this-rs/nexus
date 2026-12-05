//! Capabilities of a provider for a model (contract §5, decision A4).
//!
//! Capabilities are **per model** (`AgentProvider::capabilities(model)`) and frozen
//! on the session when it opens. Every absent capability has a written fallback in
//! `docs/agent-contract.md` §5 and a conformance scenario: an absent capability
//! answers `ProviderError::Unsupported` or applies that fallback, never a silent
//! success.

use serde::{Deserialize, Serialize};

/// How long an approval given by the user lasts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum PermissionScope {
    /// This call only.
    Once,
    /// Until the session ends.
    Session,
    /// Persisted by the provider beyond the session.
    Always,
}

/// Isolation the provider gives to the tools it runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum SandboxLevel {
    /// No operating-system sandbox. Information for the user (what isolates the tools), not a gate: `trust` opens on every provider.
    #[default]
    None,
    /// Writes confined to the workspace.
    Workspace,
    /// Full isolation (filesystem and network).
    Full,
}

/// How the provider runs the host's hooks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum HookSupport {
    /// Hooks are callbacks inside the program's loop for the tool/compaction points
    /// (`before_tool`, `after_tool`, `before_compaction`): `SessionSpec::hooks` is
    /// honoured there. The lifecycle points served outside that loop are declared by
    /// [`Capabilities::hook_points`].
    InProtocol,
    /// The provider can only launch a command; not used in v1 (no relay executable).
    Command,
    /// No hook in the tool/compaction loop: those three points of
    /// `SessionSpec::hooks` are ignored and the host applies its fallback. The
    /// lifecycle points the provider serves at boundaries it composes itself are
    /// declared by [`Capabilities::hook_points`]; what is not served is named, point
    /// by point, by `provider_notice { hooks_not_supported }` ([`HookPointLimit`]).
    #[default]
    None,
}

/// One point of [`SessionHooks`](crate::agent::SessionHooks) (contract §3), as a
/// notice names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum HookPoint {
    /// Before a tool runs: the hook may inject, replace the input or deny.
    BeforeTool,
    /// After a tool ran: the hook's text follows the result in the same turn.
    AfterTool,
    /// Before a compaction: the hook's text joins the summary instructions.
    BeforeCompaction,
    /// Once, before the session's first turn.
    SessionStart,
    /// Before the prompt reaches the model: the hook may block the turn and add context.
    UserPromptSubmit,
    /// Right before a turn concludes: a block would keep it going.
    BeforeStop,
    /// Right before a sub-agent's turn concludes.
    BeforeSubagentStop,
    /// An observation only: the harness tells the host a person is awaited; nothing comes
    /// back, and the turn does not wait for it.
    Notification,
}

impl HookPoint {
    /// Every point, in the contract's order.
    pub const ALL: [Self; 8] = [
        Self::BeforeTool,
        Self::AfterTool,
        Self::BeforeCompaction,
        Self::SessionStart,
        Self::UserPromptSubmit,
        Self::BeforeStop,
        Self::BeforeSubagentStop,
        Self::Notification,
    ];

    /// The point's spelling in a notice (`snake_case`).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::BeforeTool => "before_tool",
            Self::AfterTool => "after_tool",
            Self::BeforeCompaction => "before_compaction",
            Self::SessionStart => "session_start",
            Self::UserPromptSubmit => "user_prompt_submit",
            Self::BeforeStop => "before_stop",
            Self::BeforeSubagentStop => "before_subagent_stop",
            Self::Notification => "notification",
        }
    }

    /// Whether the point belongs to the tool/compaction loop — the three that
    /// [`Capabilities::hooks`] governs.
    pub fn in_loop(self) -> bool {
        matches!(
            self,
            Self::BeforeTool | Self::AfterTool | Self::BeforeCompaction
        )
    }
}

/// The lifecycle points of [`SessionHooks`](crate::agent::SessionHooks) a provider
/// serves **outside** its tool/compaction loop — the boundaries it composes itself:
/// `session_start` before the first turn, `user_prompt_submit` before the model
/// request, `notification` when a tool waits for a person.
///
/// Absent on [`Capabilities`] (`None`): every point follows `hooks` (`InProtocol` →
/// all), so a provider that declares nothing new keeps its meaning and its snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct HookPoints {
    /// `session_start` is called once, before the first turn.
    pub session_start: bool,
    /// `user_prompt_submit` is called before the request; a block sends none.
    pub user_prompt_submit: bool,
    /// `before_stop` is called at the end of a turn.
    pub before_stop: bool,
    /// `before_subagent_stop` is called at the end of a sub-agent's turn.
    pub before_subagent_stop: bool,
    /// `notification` is called (never awaited) when a call waits for a person.
    pub notification: bool,
}

impl HookPoints {
    /// Serves none of them.
    pub const NONE: Self = Self {
        session_start: false,
        user_prompt_submit: false,
        before_stop: false,
        before_subagent_stop: false,
        notification: false,
    };

    /// Whether this point is served. The loop points are [`Capabilities::hooks`]'
    /// business: always `false` here.
    pub fn serves(self, point: HookPoint) -> bool {
        match point {
            HookPoint::SessionStart => self.session_start,
            HookPoint::UserPromptSubmit => self.user_prompt_submit,
            HookPoint::BeforeStop => self.before_stop,
            HookPoint::BeforeSubagentStop => self.before_subagent_stop,
            HookPoint::Notification => self.notification,
            HookPoint::BeforeTool | HookPoint::AfterTool | HookPoint::BeforeCompaction => false,
        }
    }
}

/// Why one hook point cannot be honoured by a provider whose
/// [`Capabilities::hooks`] is not [`HookSupport::InProtocol`].
///
/// Declared per point (HOOKS-PARITE, 04/12/2026): a protocol that only announces a
/// call, or carries no channel for what the hook answers, says so with one of
/// these; it never calls an announcement a control point.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum HookPointLimit {
    /// The protocol announces the point with a notification nothing answers: it can
    /// be observed, never blocked, never replaced, and nothing can be injected
    /// before it. A notification is not a control point — in particular, an event
    /// emitted once the call started never controls what happens before it.
    AnnouncementOnly,
    /// The point is announced (the tool ended), but no channel carries the host's
    /// text to the model before its next turn: `after_tool` could only be played at
    /// the next turn's boundary, never inside the turn that ran the tool.
    NoMidTurnInjection,
    /// The signal exists (a compaction started or ended) and carries no instruction
    /// channel: the text a `before_compaction` hook returns has nowhere to go.
    NoInstructionChannel,
    /// The protocol carries no such event at all.
    NotCarried,
}

impl HookPointLimit {
    /// Its spelling in `hooks_not_supported`'s `data.points` (`snake_case`).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::AnnouncementOnly => "announcement_only",
            Self::NoMidTurnInjection => "no_mid_turn_injection",
            Self::NoInstructionChannel => "no_instruction_channel",
            Self::NotCarried => "not_carried",
        }
    }
}

/// The `data` of a `provider_notice { kind: "hooks_not_supported" }`: the points the
/// provider serves (`honored`) and, for every point it does not serve, why the
/// protocol cannot.
///
/// `points` must cover exactly the points [`Capabilities::serves_hook`] says are not
/// served: the conformance suite refuses a notice that forgets one, adds one, or
/// contradicts the capability.
pub fn hooks_not_supported_data(
    provider: &str,
    caps: &Capabilities,
    points: &[(HookPoint, HookPointLimit)],
) -> serde_json::Value {
    let honoured: Vec<&str> = HookPoint::ALL
        .into_iter()
        .filter(|point| caps.serves_hook(*point))
        .map(HookPoint::as_str)
        .collect();
    let mut named = serde_json::Map::new();
    for (point, limit) in points {
        named.insert(
            point.as_str().to_owned(),
            serde_json::Value::String(limit.as_str().to_owned()),
        );
    }
    serde_json::json!({
        "provider": provider,
        "honored": honoured,
        "points": named,
    })
}

/// How the provider reports sub-agents.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum SubagentSupport {
    /// Events of a sub-agent carry `parent` = the spawning tool call.
    Nested,
    /// Events of a sub-agent arrive on another thread; `parent` = that thread's id.
    SeparateThread,
    /// No sub-agent: the host falls back to a child session.
    #[default]
    None,
}

/// Where a cost figure comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum CostBasis {
    /// Reported by the provider for a model it knows.
    Reported,
    /// Computed from token usage and the price table.
    Priced,
    /// The endpoint is free (local model).
    Free,
    /// Covered by a subscription: no marginal cost.
    Subscription,
    /// No price known: the amount is `None`, never zero.
    #[default]
    Unknown,
}

/// Where a context-window figure comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ContextWindowSource {
    /// Reported by the provider at run time.
    Reported,
    /// Read from the provider's model catalogue.
    Catalog,
    /// Set in the instance configuration.
    Configured,
    /// Measured by the endpoint probe.
    Probed,
    /// A default nobody verified; treat with suspicion.
    Assumed,
}

/// Size of the context window and how it is known.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ContextWindow {
    /// Size in tokens.
    pub value: u64,
    /// Origin of the figure.
    pub source: ContextWindowSource,
}

/// Why an adapter accepts or refuses images. A declaration is not a vision test.
/// `Unknown` plus `images: false` is conservative, not a negative model verdict.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ImageSupportSource {
    /// The adapter's transport, not a model measurement.
    Adapter,
    /// A model catalogue declaration.
    Catalog,
    /// A protocol handshake declaration for this session.
    Reported,
    /// An explicit instance configuration.
    Configured,
    /// A vision-specific probe, not just a successful tool/text turn.
    Probed,
    /// No evidence (also the default when reading older snapshots).
    #[default]
    #[serde(other)]
    Unknown,
}

/// What a provider can do for a given model.
///
/// Build with [`Capabilities::none`] and set the fields; the struct is
/// `#[non_exhaustive]` so a new capability is not a breaking change.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Capabilities {
    /// The provider asks before running a tool and waits for the answer.
    pub interactive_permissions: bool,
    /// Scopes an approval may carry.
    pub permission_scopes: Vec<PermissionScope>,
    /// Isolation of the tools the provider runs.
    pub sandbox: SandboxLevel,
    /// The provider process cannot read the host's secrets (clean environment,
    /// MCP credentials off the command line).
    pub secret_isolation: bool,
    /// MCP servers can be attached to one session.
    pub per_session_mcp: bool,
    /// How hooks run in the tool/compaction loop.
    pub hooks: HookSupport,
    /// The lifecycle points of `SessionHooks` served outside that loop (contract v12,
    /// additive). Absent: derived from `hooks` (`InProtocol` → all), so an older
    /// provider or snapshot keeps its meaning.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hook_points: Option<HookPoints>,
    /// How sub-agents are reported.
    pub subagents: SubagentSupport,
    /// The provider signals context compaction.
    pub compaction_signal: bool,
    /// `AgentSession::compact` works: the history can be compacted on request.
    #[serde(default)]
    pub compaction_manual: bool,
    /// The summary of a compaction can be written by another model of the provider than the
    /// session's, named by `SessionHooks::compaction_directive` (contract v8).
    #[serde(default)]
    pub compaction_model: bool,
    /// The provider emits reasoning.
    pub thinking: bool,
    /// The provider accepts image input.
    pub images: bool,
    /// Evidence behind `images` (v11). Never infer a model limitation from `unknown`.
    #[serde(default)]
    pub images_source: ImageSupportSource,
    /// The model can call tools.
    pub tools: bool,
    /// Context window, when known. `None` is never read as a default size.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<ContextWindow>,
    /// The model can be changed on a live session.
    pub set_model_live: bool,
    /// A `before_turn` directive may ask how hard the model thinks on that turn
    /// (`TurnDirective::reasoning_effort`, contract v10) and the provider applies it to
    /// the requests of that turn. Absent: the directive is said with
    /// `provider_notice { reasoning_effort_ignored }` and the turn runs as it would have.
    #[serde(default)]
    pub reasoning_effort: bool,
    /// The provider has its own "ask the user a question" tool.
    pub native_question: bool,
    /// Running tools can be cancelled without ending the turn.
    pub tool_cancel: bool,
    /// The provider reports background tasks.
    pub background_tasks: bool,
    /// A session can be resumed from a `ResumeToken`.
    pub resume: bool,
    /// Where cost figures come from.
    pub cost: CostBasis,
}

impl Capabilities {
    /// Nothing supported. The starting point of every adapter.
    pub fn none() -> Self {
        Self {
            interactive_permissions: false,
            permission_scopes: Vec::new(),
            sandbox: SandboxLevel::None,
            secret_isolation: false,
            per_session_mcp: false,
            hooks: HookSupport::None,
            hook_points: None,
            subagents: SubagentSupport::None,
            compaction_signal: false,
            compaction_manual: false,
            compaction_model: false,
            thinking: false,
            images: false,
            images_source: ImageSupportSource::Unknown,
            tools: false,
            context_window: None,
            set_model_live: false,
            reasoning_effort: false,
            native_question: false,
            tool_cancel: false,
            background_tasks: false,
            resume: false,
            cost: CostBasis::Unknown,
        }
    }

    /// Whether the provider serves this point of [`SessionHooks`](crate::agent::SessionHooks)
    /// (contract §5).
    ///
    /// The three points of the tool/compaction loop follow [`Self::hooks`]; the
    /// lifecycle points follow [`Self::hook_points`] when it is set, and `hooks`
    /// otherwise — so a provider that declares nothing new keeps the old meaning.
    pub fn serves_hook(&self, point: HookPoint) -> bool {
        if point.in_loop() {
            return self.hooks == HookSupport::InProtocol;
        }
        match self.hook_points {
            Some(points) => points.serves(point),
            None => self.hooks == HookSupport::InProtocol,
        }
    }

    /// Names of the 23 fields, in declaration order. The conformance suite walks
    /// this list so that a capability added without a scenario fails a test.
    pub const FIELDS: [&'static str; 23] = [
        "interactive_permissions",
        "permission_scopes",
        "sandbox",
        "secret_isolation",
        "per_session_mcp",
        "hooks",
        "hook_points",
        "subagents",
        "compaction_signal",
        "compaction_manual",
        "compaction_model",
        "thinking",
        "images",
        "images_source",
        "tools",
        "context_window",
        "set_model_live",
        "reasoning_effort",
        "native_question",
        "tool_cancel",
        "background_tasks",
        "resume",
        "cost",
    ];
}

impl Default for Capabilities {
    fn default() -> Self {
        Self::none()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fields_constant_matches_the_serialised_shape() {
        let mut caps = Capabilities::none();
        caps.context_window = Some(ContextWindow {
            value: 1,
            source: ContextWindowSource::Assumed,
        });
        caps.hook_points = Some(HookPoints::NONE);
        let value = serde_json::to_value(&caps).unwrap();
        let keys: Vec<&str> = value
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        let mut expected = Capabilities::FIELDS.to_vec();
        expected.sort_unstable();
        let mut actual = keys.clone();
        actual.sort_unstable();
        assert_eq!(actual, expected);
    }

    #[test]
    fn an_unknown_context_window_is_absent_not_a_default() {
        let json = serde_json::to_string(&Capabilities::none()).unwrap();
        assert!(!json.contains("context_window"));
        assert!(!json.contains("200000"));
        let back: Capabilities = serde_json::from_str(&json).unwrap();
        assert_eq!(back.context_window, None);
        assert_eq!(back.cost, CostBasis::Unknown);
    }

    #[test]
    fn reasoning_effort_is_absent_by_default_and_read_from_a_v9_peer() {
        assert!(!Capabilities::none().reasoning_effort);
        assert!(Capabilities::FIELDS.contains(&"reasoning_effort"));
        // A v9 peer never writes the field: it parses as absent, never as an error.
        let mut json = serde_json::to_value(Capabilities::none()).unwrap();
        json.as_object_mut().unwrap().remove("reasoning_effort");
        let back: Capabilities = serde_json::from_value(json).unwrap();
        assert!(!back.reasoning_effort);
        let mut declared = Capabilities::none();
        declared.reasoning_effort = true;
        let json = serde_json::to_value(&declared).unwrap();
        assert_eq!(json["reasoning_effort"], true);
        assert_eq!(
            serde_json::from_value::<Capabilities>(json).unwrap(),
            declared
        );
    }

    #[test]
    fn image_provenance_reads_old_and_future_snapshots_conservatively() {
        let mut old = serde_json::to_value(Capabilities::none()).unwrap();
        old.as_object_mut().unwrap().remove("images_source");
        let back: Capabilities = serde_json::from_value(old.clone()).unwrap();
        assert_eq!(back.images_source, ImageSupportSource::Unknown);
        assert!(!back.images);
        old["images_source"] = serde_json::json!("future_source");
        let back: Capabilities = serde_json::from_value(old).unwrap();
        assert_eq!(back.images_source, ImageSupportSource::Unknown);
    }
}
