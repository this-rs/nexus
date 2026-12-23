//! The reasoning effort of a live CLI session (contract v13).
//!
//! What the CLI offers, measured on 2.1.347 over a stream-json session (control
//! requests only, no model turn):
//!
//! * `apply_flag_settings { effortLevel }` changes the effort of the next request, and
//!   `get_settings` reads the one in force at `applied.effort`. Each answers in a few
//!   milliseconds.
//! * An unknown level answers `success` and changes nothing; a level above what the
//!   model takes is lowered; `CLAUDE_CODE_EFFORT_LEVEL` wins over both. Hence the
//!   reading after every write: what is reported is what was read, never what was asked.
//! * `effortLevel: null` gives the MODEL's default, not what the session was launched
//!   with (`--effort`, `--settings` or a settings file). The launch value is therefore
//!   read before the first change, and written back by name.
//! * A model without effort reads `null` whatever was written.
//!
//! [`EffortState`] holds what a session wants and what the CLI holds, and decides the
//! lines of a turn; the session writes them and waits for the answers, for a bounded time.
//! A session nobody asks an effort of writes nothing at all.

use std::time::Duration;

use serde_json::{Value, json};

use super::control;
use crate::agent::{AgentEvent, ModelInfo, ReasoningEffort, TurnDirective};

/// How long a turn waits for the CLI to confirm its effort before it goes on without
/// knowing. The answers take a few milliseconds; the margin is for a CLI still starting.
pub(super) const ANSWER_WAIT: Duration = Duration::from_secs(2);

/// The same wait once the CLI let one run out: a CLI that never answers must not cost
/// two seconds a turn.
pub(super) const ANSWER_WAIT_AFTER_TIMEOUT: Duration = Duration::from_millis(250);

/// What brings the session back to the effort it was launched with.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Launch {
    /// The model's own default: nobody asked an effort at launch.
    ModelDefault,
    /// This level, asked at launch.
    Level(String),
}

impl Launch {
    fn setting(&self) -> Value {
        match self {
            Self::ModelDefault => Value::Null,
            Self::Level(level) => json!(level),
        }
    }
}

/// What the CLI said of the effort asked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Verdict {
    /// Taken; the level read back, `None` when the CLI could not be read.
    Applied(Option<ReasoningEffort>),
    /// Refused, unanswered, or the model has no effort.
    Ignored,
}

/// The effort of one session.
#[derive(Debug, Default)]
pub(super) struct EffortState {
    /// The sticky value (`AgentSession::set_reasoning_effort`).
    pub(super) session: Option<ReasoningEffort>,
    launch: Option<Launch>,
    /// A level was written, and the launch value has not been written back since.
    moved: bool,
    /// The level the CLI answered for, the model it answered on, and what it said.
    settled: Option<(ReasoningEffort, Option<String>, Verdict)>,
    /// The CLI let a wait run out, and has not answered since.
    silent: bool,
}

/// The control lines of a turn, and how to read their answers.
#[derive(Debug, Default)]
pub(super) struct Exchange {
    requested: Option<ReasoningEffort>,
    /// Session override withheld on this turn: report an omission, not a second
    /// verdict about the internal restoration of the launch setting.
    omitted: Option<ReasoningEffort>,
    /// `(request_id, line)`, in the order they are written.
    pub(super) requests: Vec<(String, String)>,
    /// Indexes in `requests`.
    pub(super) launch_read: Option<usize>,
    /// Before dispatch: an abandoned exchange may already have reached the CLI.
    was_moved: bool,
    default_write: Option<usize>,
    default_read: Option<usize>,
    write: Option<usize>,
    read: usize,
}

impl Exchange {
    fn push(&mut self, (id, line): (String, String)) -> usize {
        self.requests.push((id, line));
        self.requests.len() - 1
    }
}

/// What a turn has to do about its effort.
#[derive(Debug)]
pub(super) enum Plan {
    /// Nothing to write, nothing to say.
    Nothing,
    /// Nothing to write, the same thing to say again.
    Say(Box<AgentEvent>),
    /// Lines to write before the turn's input.
    Write(Exchange),
}

/// The effort a `get_settings` answer reports: `None` when it reports nothing readable,
/// `Some(Null)` when the model has none.
fn applied_effort(answer: Option<&Value>) -> Option<&Value> {
    let answer = answer?;
    control::is_success(answer)
        .then(|| answer.pointer("/response/applied/effort"))
        .flatten()
}

fn notice(requested: Option<ReasoningEffort>, verdict: Verdict) -> AgentEvent {
    match verdict {
        Verdict::Applied(applied) => AgentEvent::ProviderNotice {
            kind: "reasoning_effort_applied".to_owned(),
            data: json!({
                "provider": "claude_code",
                "requested": requested,
                "applied": applied,
            }),
        },
        Verdict::Ignored => AgentEvent::ProviderNotice {
            kind: "reasoning_effort_ignored".to_owned(),
            data: json!({
                "provider": "claude_code",
                "reasoning_effort": requested,
                "capability": "reasoning_effort",
            }),
        },
    }
}

impl EffortState {
    /// `launched_with` is the `--effort` the host put on the command line, when it did.
    pub(super) fn new(launched_with: Option<String>) -> Self {
        Self {
            launch: launched_with.map(Launch::Level),
            ..Self::default()
        }
    }

    /// How long to wait for the answers of a turn.
    pub(super) fn wait(&self) -> Duration {
        if self.silent {
            ANSWER_WAIT_AFTER_TIMEOUT
        } else {
            ANSWER_WAIT
        }
    }

    /// What the turn about to start needs: `directive` is the effort of this turn alone,
    /// `model` the one it runs on.
    pub(super) fn plan(&self, directive: &TurnDirective, model: Option<&str>) -> Plan {
        let (requested, omitted) = if directive.omit_reasoning_effort {
            (None, self.session.or(directive.reasoning_effort))
        } else {
            (directive.reasoning_effort.or(self.session), None)
        };
        let mut exchange = Exchange {
            requested,
            omitted,
            was_moved: self.moved,
            ..Exchange::default()
        };
        let setting = match exchange.requested {
            None if !self.moved => {
                return omitted.map_or(Plan::Nothing, |level| {
                    Plan::Say(Box::new(notice(Some(level), Verdict::Ignored)))
                });
            },
            None => self
                .launch
                .as_ref()
                .map_or(Value::Null, |launch| launch.setting()),
            Some(level) => {
                if let Some((settled, on, verdict)) = &self.settled
                    && *settled == level
                {
                    if on.as_deref() == model {
                        return match verdict {
                            Verdict::Applied(_) => Plan::Nothing,
                            Verdict::Ignored => Plan::Say(Box::new(notice(Some(level), *verdict))),
                        };
                    }
                    // The CLI keeps the level across a change of model; what the new
                    // model makes of it is read again.
                    exchange.read = exchange.push(control::get_settings());
                    return Plan::Write(exchange);
                }
                if self.launch.is_none() && !self.moved {
                    exchange.launch_read = Some(exchange.push(control::get_settings()));
                    exchange.default_write =
                        Some(exchange.push(control::apply_effort(&Value::Null)));
                    exchange.default_read = Some(exchange.push(control::get_settings()));
                }
                json!(level)
            },
        };
        exchange.write = Some(exchange.push(control::apply_effort(&setting)));
        exchange.read = exchange.push(control::get_settings());
        Plan::Write(exchange)
    }

    /// Remember the first reading BEFORE sending any writes. Without a readable launch
    /// value, there is no safe way to undo a change. Treat that as a refusal.
    /// Once the writes may leave, even an interrupted or abandoned turn owes a restore.
    pub(super) fn begin_write(
        &mut self,
        exchange: &Exchange,
        first: Option<&Value>,
    ) -> Option<AgentEvent> {
        if exchange.launch_read.is_some() {
            let Some(level) = applied_effort(first)
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            else {
                self.silent = first.is_none();
                return Some(notice(exchange.requested, Verdict::Ignored));
            };
            self.launch = Some(Launch::Level(level.to_owned()));
        }
        if exchange.write.is_some() {
            self.moved = true;
            self.settled = None;
        }
        None
    }

    /// Takes the answers of an exchange (`None`: not answered in time) and gives what the
    /// turn says of its effort.
    pub(super) fn settle(
        &mut self,
        exchange: &Exchange,
        model: Option<&str>,
        answers: &[Option<Value>],
    ) -> AgentEvent {
        let answer = |index: usize| answers.get(index).and_then(Option::as_ref);
        let succeeded = |index: Option<usize>| {
            index.is_some_and(|index| answer(index).is_some_and(control::is_success))
        };
        self.silent = answers.iter().any(Option::is_none);
        if let (Some(before), Some(default)) = (exchange.launch_read, exchange.default_read)
            && let Some(before) = applied_effort(answer(before))
            && succeeded(exchange.default_write)
            && applied_effort(answer(default)) == Some(before)
        {
            // Only a successful comparison can replace the level saved by begin_write.
            self.launch = Some(Launch::ModelDefault);
        }
        // A line that was not answered is in the CLI's queue all the same.
        let written = |index: Option<usize>| {
            index.is_some_and(|index| answer(index).is_none_or(control::is_success))
        };
        let refused = exchange.write.is_some() && !succeeded(exchange.write);
        let read = answer(exchange.read);
        let verdict = if refused {
            Verdict::Ignored
        } else {
            match applied_effort(read) {
                Some(Value::Null) if exchange.requested.is_some() => Verdict::Ignored,
                Some(level) => Verdict::Applied(level.as_str().and_then(ReasoningEffort::parse)),
                None if read.is_none() && exchange.write.is_none() => Verdict::Ignored,
                None => Verdict::Applied(None),
            }
        };
        match exchange.requested {
            Some(level) => {
                self.moved = exchange.was_moved
                    || written(exchange.write)
                    || written(exchange.default_write);
                self.settled = (!refused && read.is_some())
                    .then(|| (level, model.map(str::to_owned), verdict));
            },
            None => {
                if written(exchange.write) {
                    self.moved = false;
                }
                self.settled = None;
            },
        }
        match exchange.omitted {
            Some(level) => notice(Some(level), Verdict::Ignored),
            None => notice(exchange.requested, verdict),
        }
    }
}

/// The `--effort` of the session's extra arguments, when the host gave one.
pub(super) fn launch_effort(
    extra_args: &std::collections::HashMap<String, Option<String>>,
) -> Option<String> {
    extra_args
        .iter()
        .find(|(flag, _)| flag.trim_start_matches('-') == "effort")
        .and_then(|(_, value)| value.clone())
}

/// The models of an `initialize` answer, each with the efforts it takes, under every name
/// the CLI gives it (`value`, `resolvedModel`). `None` for any other control answer.
///
/// A model listed without effort has none (`Some([])`, Haiku 4.5) **when the CLI speaks of
/// effort at all**; a CLI that names it on no model leaves every one unknown.
pub(super) fn models_of_initialize(message: &Value) -> Option<Vec<ModelInfo>> {
    let listed = message.pointer("/response/response/models")?.as_array()?;
    let speaks = listed.iter().any(|model| {
        model.get("supportsEffort").is_some() || model.get("supportedEffortLevels").is_some()
    });
    let mut models: Vec<ModelInfo> = Vec::new();
    for model in listed {
        let supports = model.get("supportsEffort").and_then(Value::as_bool);
        let levels = model
            .get("supportedEffortLevels")
            .and_then(Value::as_array)
            .map(|levels| efforts(levels.iter().filter_map(Value::as_str)));
        let supported = match (supports, levels) {
            (Some(false), _) => Some(Vec::new()),
            (_, Some(levels)) => Some(levels),
            (Some(true), None) => None,
            (None, None) => speaks.then(Vec::new),
        };
        for name in ["value", "resolvedModel"] {
            let Some(id) = model.get(name).and_then(Value::as_str) else {
                continue;
            };
            if models.iter().any(|known| known.id == id) {
                continue;
            }
            let mut info = ModelInfo::new(id);
            info.display_name = model
                .get("displayName")
                .and_then(Value::as_str)
                .map(str::to_owned);
            info.supported_efforts.clone_from(&supported);
            models.push(info);
        }
    }
    Some(models)
}

/// The levels of the contract among `names`, in order, once each.
fn efforts<'a>(names: impl Iterator<Item = &'a str>) -> Vec<ReasoningEffort> {
    let mut levels: Vec<ReasoningEffort> = names.filter_map(ReasoningEffort::parse).collect();
    levels.sort_unstable();
    levels.dedup();
    levels
}

#[cfg(test)]
mod tests {
    use super::*;

    const OPUS: Option<&str> = Some("opus");

    fn ok(effort: Value) -> Option<Value> {
        Some(json!({"subtype": "success", "response": {"applied": {"effort": effort}}}))
    }

    fn done() -> Option<Value> {
        Some(json!({"subtype": "success"}))
    }

    fn error() -> Option<Value> {
        Some(json!({"subtype": "error", "error": "Unsupported control request subtype"}))
    }

    /// The settings written by a plan, `"read"` standing for a `get_settings`.
    fn written(plan: &Plan) -> Vec<Value> {
        let Plan::Write(exchange) = plan else {
            return Vec::new();
        };
        exchange
            .requests
            .iter()
            .map(|(id, line)| {
                let line: Value = serde_json::from_str(line).unwrap();
                assert_eq!(line["request_id"], json!(id));
                match line["request"]["subtype"].as_str().unwrap() {
                    "get_settings" => json!("read"),
                    "apply_flag_settings" => line["request"]["settings"]["effortLevel"].clone(),
                    other => panic!("unexpected {other}"),
                }
            })
            .collect()
    }

    fn turn(
        state: &mut EffortState,
        directive: Option<ReasoningEffort>,
        model: Option<&str>,
        answers: &[Option<Value>],
    ) -> (Vec<Value>, Option<AgentEvent>) {
        let directive = directive.map_or_else(TurnDirective::none, TurnDirective::reasoning_effort);
        let plan = state.plan(&directive, model);
        let lines = written(&plan);
        let said = match plan {
            Plan::Nothing => None,
            Plan::Say(event) => Some(*event),
            Plan::Write(exchange) => {
                if let Some(event) =
                    state.begin_write(&exchange, answers.first().and_then(Option::as_ref))
                {
                    assert_eq!(answers.len(), 1);
                    return (lines[..1].to_vec(), Some(event));
                }
                assert_eq!(exchange.requests.len(), answers.len(), "{lines:?}");
                Some(state.settle(&exchange, model, answers))
            },
        };
        (lines, said)
    }

    fn said(event: Option<AgentEvent>) -> (String, Value) {
        match event {
            Some(AgentEvent::ProviderNotice { kind, data }) => {
                let read = data.get("applied").cloned();
                (kind, read.unwrap_or(json!("ignored")))
            },
            other => panic!("a notice was expected, got {other:?}"),
        }
    }

    #[test]
    fn a_session_nobody_asks_an_effort_of_writes_nothing() {
        let state = EffortState::default();
        assert!(matches!(
            state.plan(&TurnDirective::none(), OPUS),
            Plan::Nothing
        ));
    }

    #[test]
    fn a_launch_level_that_is_not_the_models_default_is_written_back_by_name() {
        let mut state = EffortState::default();
        let answers = [
            ok(json!("high")),
            done(),
            ok(json!("medium")),
            done(),
            ok(json!("low")),
        ];
        let (lines, event) = turn(&mut state, Some(ReasoningEffort::Low), OPUS, &answers);
        assert_eq!(
            lines,
            [
                json!("read"),
                Value::Null,
                json!("read"),
                json!("low"),
                json!("read")
            ]
        );
        assert_eq!(
            said(event),
            ("reasoning_effort_applied".into(), json!("low"))
        );
        let (lines, event) = turn(&mut state, None, OPUS, &[done(), ok(json!("high"))]);
        assert_eq!(lines, [json!("high"), json!("read")]);
        assert_eq!(said(event).1, json!("high"));
        assert!(matches!(
            state.plan(&TurnDirective::none(), OPUS),
            Plan::Nothing
        ));
        // The launch value is known: the second time costs a write and a reading.
        let (lines, _) = turn(
            &mut state,
            Some(ReasoningEffort::Low),
            OPUS,
            &[done(), ok(json!("low"))],
        );
        assert_eq!(lines, [json!("low"), json!("read")]);
    }

    #[test]
    fn effort_preserves_a_known_launch_when_the_default_probe_fails() {
        for probe in [error(), None] {
            let mut state = EffortState::default();
            let answers = [ok(json!("high")), done(), probe, done(), ok(json!("low"))];
            turn(&mut state, Some(ReasoningEffort::Low), OPUS, &answers);
            assert_eq!(
                written(&state.plan(&TurnDirective::none(), OPUS)),
                [json!("high"), json!("read")]
            );
        }
    }

    #[test]
    fn a_launch_on_the_models_default_goes_back_with_null_so_that_another_model_keeps_its_own() {
        let mut state = EffortState::default();
        let medium = || ok(json!("medium"));
        turn(
            &mut state,
            Some(ReasoningEffort::Max),
            OPUS,
            &[medium(), done(), medium(), done(), ok(json!("max"))],
        );
        let (lines, _) = turn(&mut state, None, Some("sonnet"), &[done(), medium()]);
        assert_eq!(lines, [Value::Null, json!("read")]);
    }

    #[test]
    fn an_effort_on_the_command_line_is_the_launch_value_without_a_reading() {
        let args = std::collections::HashMap::from([("effort".to_owned(), Some("max".to_owned()))]);
        let mut state = EffortState::new(launch_effort(&args));
        let (lines, _) = turn(
            &mut state,
            Some(ReasoningEffort::Low),
            OPUS,
            &[done(), ok(json!("low"))],
        );
        assert_eq!(lines, [json!("low"), json!("read")]);
        assert_eq!(
            written(&state.plan(&TurnDirective::none(), OPUS)),
            [json!("max"), json!("read")]
        );
    }

    #[test]
    fn the_session_value_holds_and_a_directive_covers_its_turn_alone() {
        let mut state = EffortState::new(Some("medium".into()));
        state.session = Some(ReasoningEffort::High);
        let high = [done(), ok(json!("high"))];
        assert_eq!(turn(&mut state, None, OPUS, &high).0[0], json!("high"));
        assert!(matches!(
            state.plan(&TurnDirective::none(), OPUS),
            Plan::Nothing
        ));
        // The same level asked by a directive changes nothing.
        assert!(matches!(
            state.plan(
                &TurnDirective::reasoning_effort(ReasoningEffort::High),
                OPUS
            ),
            Plan::Nothing
        ));
        let low = [done(), ok(json!("low"))];
        turn(&mut state, Some(ReasoningEffort::Low), OPUS, &low);
        assert_eq!(turn(&mut state, None, OPUS, &high).0[0], json!("high"));
        state.session = None;
        assert_eq!(
            written(&state.plan(&TurnDirective::none(), OPUS))[0],
            json!("medium")
        );
    }

    #[test]
    fn what_is_said_is_what_was_read_never_what_was_asked() {
        let mut state = EffortState::new(Some("medium".into()));
        let (_, event) = turn(
            &mut state,
            Some(ReasoningEffort::Xhigh),
            OPUS,
            &[done(), ok(json!("high"))],
        );
        assert_eq!(
            event,
            Some(AgentEvent::ProviderNotice {
                kind: "reasoning_effort_applied".into(),
                data: json!({"provider": "claude_code", "requested": "xhigh", "applied": "high"}),
            })
        );
        // Another model: the level is still in place, only read again.
        let (lines, event) = turn(
            &mut state,
            Some(ReasoningEffort::Xhigh),
            Some("fable"),
            &[ok(json!("xhigh"))],
        );
        assert_eq!(lines, [json!("read")]);
        assert_eq!(said(event).1, json!("xhigh"));
    }

    #[test]
    fn a_model_without_effort_is_said_ignored_on_every_turn_and_written_once() {
        let mut state = EffortState::new(Some("medium".into()));
        state.session = Some(ReasoningEffort::High);
        let (_, event) = turn(&mut state, None, Some("haiku"), &[done(), ok(Value::Null)]);
        assert_eq!(said(event).0, "reasoning_effort_ignored");
        let (lines, event) = turn(&mut state, None, Some("haiku"), &[]);
        assert!(lines.is_empty());
        assert_eq!(said(event).0, "reasoning_effort_ignored");
    }

    #[test]
    fn a_cli_that_refuses_is_ignored_and_has_nothing_to_undo() {
        let mut state = EffortState::default();
        let refused = [error()];
        let (_, event) = turn(&mut state, Some(ReasoningEffort::High), OPUS, &refused);
        assert_eq!(said(event).0, "reasoning_effort_ignored");
        assert_eq!(state.wait(), ANSWER_WAIT);
        assert!(matches!(
            state.plan(&TurnDirective::none(), OPUS),
            Plan::Nothing
        ));
    }

    #[test]
    fn a_cli_that_does_not_answer_is_ignored_and_waited_for_less() {
        let mut state = EffortState::default();
        let silent = [None];
        let (_, event) = turn(&mut state, Some(ReasoningEffort::High), OPUS, &silent);
        assert_eq!(said(event).0, "reasoning_effort_ignored");
        assert_eq!(state.wait(), ANSWER_WAIT_AFTER_TIMEOUT);
        // No setting was changed before we knew what to put back.
        assert!(matches!(
            state.plan(&TurnDirective::none(), OPUS),
            Plan::Nothing
        ));
    }

    #[test]
    fn a_write_taken_by_a_cli_that_cannot_be_read_is_applied_with_an_unknown_level() {
        let mut state = EffortState::new(Some("medium".into()));
        let (_, event) = turn(
            &mut state,
            Some(ReasoningEffort::High),
            OPUS,
            &[done(), error()],
        );
        assert_eq!(
            said(event),
            ("reasoning_effort_applied".into(), Value::Null)
        );
    }

    #[test]
    fn unknown_and_none_stay_distinct_in_what_initialize_lists() {
        let answer = |models: Value| {
            models_of_initialize(
                &json!({"type": "control_response", "response": {"subtype": "success", "response": {"models": models}}}),
            )
        };
        let models = answer(json!([
            {"value": "opus", "resolvedModel": "claude-opus-4-6", "supportsEffort": true,
             "supportedEffortLevels": ["low", "medium", "high", "max", "brand-new"]},
            {"value": "claude-haiku-4-5", "resolvedModel": "claude-haiku-4-5"},
            {"value": "vague", "supportsEffort": true},
        ]))
        .unwrap();
        let of = |id: &str| {
            models
                .iter()
                .find(|model| model.id == id)
                .unwrap()
                .supported_efforts
                .clone()
        };
        use ReasoningEffort::{High, Low, Max, Medium};
        assert_eq!(of("opus"), Some(vec![Low, Medium, High, Max]));
        assert_eq!(of("claude-opus-4-6"), of("opus"));
        assert_eq!(of("claude-haiku-4-5"), Some(vec![]));
        assert_eq!(of("vague"), None);
        // A CLI that never speaks of effort: unknown, not « none ».
        let old = answer(json!([{"value": "opus"}])).unwrap();
        assert_eq!(old[0].supported_efforts, None);
        assert_eq!(
            models_of_initialize(&json!({"response": {"subtype": "success"}})),
            None
        );
    }
}
