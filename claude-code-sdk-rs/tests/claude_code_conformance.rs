//! Conformance of `providers::claude_code` to the agent contract.
//!
//! The provider under test is the real [`ClaudeCodeProvider`]: it spawns an
//! executable, speaks stream-json with it and writes control JSON to its stdin.
//! The executable is `fake_claude`, scripted by one transcript per scenario — no
//! real `claude`, no network.
//!
//! Two parts:
//!
//! 1. the suite of `testkit::conformance`, the same one every provider runs;
//! 2. what only this adapter must prove: the lines written to the CLI's stdin,
//!    byte for byte (contract §15); the child's environment and command line
//!    (§11); the routing of an out-of-turn permission; the death of the process;
//!    the neutral hooks.

mod support;

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use nexus_claude::agent::{
    AgentEvent, AgentProvider, AgentSession, CancelScope, CompactionDirective, CompactionInfo,
    CompactionPhase, CompactionTrigger, EventStream, HookVerdict, InputBlock, InterruptScope,
    McpServerSpec, ModelInfo, PermissionDecision, PermissionScope, PolicyMode, ProviderError,
    ProviderKind, QuestionAnswer, QuestionReply, ReasoningEffort, ResumeToken, SessionHooks,
    SessionSpec, StopReason, ToolCallInfo, ToolCategory, ToolResultInfo, TurnInput,
};
use nexus_claude::providers::claude_code::{ClaudeCodeConfig, ClaudeCodeProvider};
use nexus_claude::testkit::{ConformanceTarget, Prepared, Scenario, ScenarioOutcome, run_all};
use serde_json::{Value, json};
use support::{FakeCli, Transcript, msg};

const WAIT: Duration = Duration::from_secs(5);

// ---------------------------------------------------------------------------
// Staging
// ---------------------------------------------------------------------------

/// The instance under test: defaults (allowlist environment, MCP configuration
/// in a file, reported cost), a two-model catalogue, and the fake as CLI.
fn config(fake: Option<&FakeCli>) -> ClaudeCodeConfig {
    let mut default_model = ModelInfo::new("fake-claude");
    default_model.is_default = true;
    let mut config = ClaudeCodeConfig::default();
    config.models = vec![default_model, ModelInfo::new("fake-claude-2")];
    config.cli_path = fake.map(|fake| fake.cli_path().to_path_buf());
    config
}

/// A provider pointed at the fake, and a spec that hands the fake its
/// transcript and its recording files through `EnvSpec::set`.
fn stage(transcript: Transcript) -> (FakeCli, Arc<ClaudeCodeProvider>, SessionSpec) {
    let fake = transcript.build();
    let provider = Arc::new(ClaudeCodeProvider::new(config(Some(&fake))));
    let mut spec = SessionSpec::new(fake.dir());
    spec.env.set = fake.options().env.into_iter().collect();
    (fake, provider, spec)
}

fn assistant(content: Value, parent: Option<&str>) -> Value {
    json!({
        "type": "assistant",
        "message": {"id": "msg_fake", "type": "message", "role": "assistant",
                    "model": "fake-claude", "content": content},
        "parent_tool_use_id": parent,
    })
}

fn tool_use(id: &str, name: &str, input: Value) -> Value {
    assistant(
        json!([{"type": "tool_use", "id": id, "name": name, "input": input}]),
        None,
    )
}

fn tool_result(id: &str, content: &str, is_error: bool) -> Value {
    json!({
        "type": "user",
        "message": {"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": id, "content": content, "is_error": is_error}
        ]},
    })
}

fn can_use_tool(request_id: &str, tool: &str, input: Value, tool_use_id: Option<&str>) -> Value {
    let mut message = msg::permission_request(request_id, tool, input);
    if let Some(id) = tool_use_id {
        message["request"]["tool_use_id"] = json!(id);
    }
    message
}

fn stream_event(event: Value) -> Value {
    json!({"type": "stream_event", "session_id": "fake-session", "event": event})
}

fn hook_input(event: &str, extra: Value) -> Value {
    let mut input = json!({
        "hook_event_name": event,
        "session_id": "fake-session",
        "transcript_path": "/tmp/transcript.jsonl",
        "cwd": "/work",
    });
    for (key, value) in extra.as_object().into_iter().flatten() {
        input[key] = value.clone();
    }
    input
}

/// Waits for the prompt of a scenario, then opens the session like the CLI.
fn begin(scenario: Scenario) -> Transcript {
    Transcript::new()
        .directive(json!({"op": "effort", "launch": "medium"}))
        .await_stdin_containing(scenario.prompt())
        .init("fake-session")
}

/// A plain turn: text, then a successful result.
fn answer(transcript: Transcript, text: &str) -> Transcript {
    transcript.assistant_text(text).result_ok(text)
}

/// The fake stays alive until the session is closed.
fn until_closed(transcript: Transcript) -> Transcript {
    transcript.wait_eof_for(10_000)
}

fn interrupted_result() -> Value {
    msg::result("error_during_execution", "", true)
}

/// What the CLI writes as the `tool_result` of an `AskUserQuestion` the host closed
/// (§15.6). Copied from the measurement of 2026-11-24 (orchestrator session 76faba47,
/// event 39616).
const QUESTION_REJECTED: &str = "The user doesn't want to proceed with this tool use. The tool use was rejected (eg. if it was a file edit, the new_string was NOT written to the file). STOP what you are doing and wait for the user to tell you how to proceed.";

const INTERRUPT_MARK: &str = r#""subtype":"interrupt""#;

/// The transcript that stages a scenario as its documentation says.
fn transcript_for(scenario: Scenario) -> Transcript {
    let script = match scenario {
        Scenario::TourTexteSimple
        | Scenario::ChangementModele
        | Scenario::DirectiveModele
        | Scenario::ChangementEffort
        | Scenario::ChangementPolitique
        | Scenario::Reprise
        | Scenario::FinUsageCout => answer(begin(scenario), "bonjour"),
        // The prompt and the image are blocks of one line: the fake waits for the
        // image block (its exact shape is proved byte for byte below).
        Scenario::MessageImages => answer(
            Transcript::new()
                .await_stdin_containing(r#"{"source":{"data":"iVBORw0KGgo"#)
                .init("fake-session"),
            "bonjour",
        ),
        // Off Unix the adapter declares no `tool_cancel` (no process table, no
        // signal): the suite checks the fallback, a refused cancellation then a
        // plain turn.
        Scenario::AnnulationTourPreserve if !cfg!(unix) => answer(begin(scenario), "went on"),
        // A tool is a real child process of the fake; cancelling the tools
        // signals it, the tool ends in error and the turn goes on to its end.
        Scenario::AnnulationTourPreserve => answer(
            begin(scenario)
                // The tool's process exists before the call is announced: the
                // suite cancels as soon as it sees the complete call.
                .spawn_child()
                .json(tool_use("toolu_cut", "Bash", json!({"command": "sleep 600"})))
                .wait_children_exit(15_000)
                .json(tool_result("toolu_cut", "interrupted by cancel_tools", true)),
            "went on",
        ),
        // A background task: a `Bash` call with `run_in_background`, its process
        // appearing after the adapter has read the process table, then the turn
        // ends and the process lives on until the task is cancelled.
        Scenario::AnnulationTache => {
            let script = answer(
                begin(scenario)
                    .json(tool_use(
                        "toolu_bg",
                        "Bash",
                        json!({"command": "sleep 600", "run_in_background": true}),
                    ))
                    .sleep_ms(400)
                    .spawn_child()
                    .json(tool_result("toolu_bg", "started", false)),
                "started a task",
            )
            .wait_children_exit(15_000);
            return until_closed(script);
        },
        Scenario::FluxDeltas => begin(scenario)
            .json(stream_event(json!({"type": "message_start", "message": {}})))
            .json(stream_event(json!({
                "type": "content_block_start", "index": 0,
                "content_block": {"type": "text", "text": ""}
            })))
            .text_delta("bon")
            .text_delta("jour")
            .json(stream_event(json!({"type": "content_block_stop", "index": 0})))
            .json(stream_event(json!({"type": "message_stop"})))
            .assistant_text("bonjour")
            .result_ok("bonjour"),
        Scenario::Raisonnement => begin(scenario)
            .json(assistant(
                json!([
                    {"type": "thinking", "thinking": "let me think", "signature": "sig"},
                    {"type": "text", "text": "42"}
                ]),
                None,
            ))
            .result_ok("42"),
        // The suite opens this scenario with hooks: the CLI calls them around
        // the tool, as the real one does.
        Scenario::AppelOutilResultat => answer(
            Transcript::new()
                .capture_hooks()
                .await_stdin_containing(scenario.prompt())
                .init("fake-session")
                .json(tool_use("toolu_1", "Read", json!({"file_path": "/work/a.rs"})))
                .emit_hook(
                    "PreToolUse",
                    "hook-pre",
                    hook_input(
                        "PreToolUse",
                        json!({"tool_name": "Read", "tool_input": {"file_path": "/work/a.rs"}}),
                    ),
                    Some("toolu_1"),
                )
                .json(tool_result("toolu_1", "fn main() {}", false))
                .emit_hook(
                    "PostToolUse",
                    "hook-post",
                    hook_input(
                        "PostToolUse",
                        json!({"tool_name": "Read", "tool_input": {"file_path": "/work/a.rs"},
                               "tool_response": {"content": "fn main() {}"}}),
                    ),
                    Some("toolu_1"),
                ),
            "read",
        ),
        Scenario::OutilsParalleles => answer(
            begin(scenario)
                .json(assistant(
                    json!([
                        {"type": "tool_use", "id": "toolu_a", "name": "Glob", "input": {"pattern": "*.rs"}},
                        {"type": "tool_use", "id": "toolu_b", "name": "Grep", "input": {"pattern": "fn"}}
                    ]),
                    None,
                ))
                .json(tool_result("toolu_a", "a.rs", false))
                .json(tool_result("toolu_b", "a.rs:1", false)),
            "found",
        ),
        Scenario::PermissionAccordee => answer(
            begin(scenario)
                .json(tool_use("toolu_p", "Bash", json!({"command": "ls"})))
                .json(can_use_tool(
                    "req-perm",
                    "Bash",
                    json!({"command": "ls"}),
                    Some("toolu_p"),
                ))
                .await_stdin_containing("req-perm")
                .json(tool_result("toolu_p", "a.rs", false)),
            "listed",
        ),
        Scenario::PermissionRefusee => answer(
            begin(scenario)
                .json(tool_use("toolu_p", "Bash", json!({"command": "rm -rf /"})))
                .json(can_use_tool(
                    "req-perm",
                    "Bash",
                    json!({"command": "rm -rf /"}),
                    Some("toolu_p"),
                ))
                .await_stdin_containing("req-perm")
                .json(tool_result("toolu_p", "permission denied", true)),
            "not done",
        ),
        // Reply mode `turn`: the adapter denies the question AND interrupts the turn to
        // end it (§15.6), and the answer comes as a second turn.
        //
        // The shape below is the one MEASURED on Claude Code 2.1.329, 2026-11-24 (the
        // orchestrator, session 76faba47, events 39613-39618): the CLI answers the denied
        // tool call with an error `tool_result` ("The user doesn't want to proceed…") and
        // closes the turn with `subtype: "error_during_execution", is_error: false` — the
        // shape of a stop. The earlier script (a successful `tool_result` followed by a
        // `success` result, no interrupt awaited) described a CLI that does not exist: it
        // made the facade look right while every real question was reported as an
        // interruption, which closed the question card 8 ms after it appeared.
        Scenario::QuestionUtilisateur => {
            let question = json!({"questions": [{
                "question": "Which one?", "header": "Choice", "multiSelect": false,
                "options": [{"label": "A", "description": "first"}, {"label": "B"}]
            }]});
            answer(
                begin(scenario)
                    .json(tool_use("toolu_q", "AskUserQuestion", question.clone()))
                    .json(can_use_tool(
                        "req-question",
                        "AskUserQuestion",
                        question,
                        Some("toolu_q"),
                    ))
                    .await_stdin_containing("req-question")
                    .await_stdin_containing(INTERRUPT_MARK)
                    .json(tool_result("toolu_q", QUESTION_REJECTED, true))
                    .json(msg::result("error_during_execution", "", false))
                    .await_stdin_containing(scenario.prompt()),
                "thanks",
            )
        },
        Scenario::InterruptionEnFlux | Scenario::FermetureIdempotente => begin(scenario)
            .assistant_text("working")
            .await_stdin_containing(INTERRUPT_MARK)
            .json(interrupted_result()),
        Scenario::InterruptionOutil => begin(scenario)
            .json(tool_use("toolu_long", "Bash", json!({"command": "sleep 600"})))
            .await_stdin_containing(INTERRUPT_MARK)
            .json(tool_result("toolu_long", "interrupted", true))
            .json(interrupted_result()),
        Scenario::SousAgent => answer(
            begin(scenario)
                .json(tool_use("toolu_task", "Task", json!({"prompt": "explore"})))
                .json(assistant(
                    json!([{"type": "text", "text": "exploring"}]),
                    Some("toolu_task"),
                ))
                .json(assistant(
                    json!([{"type": "tool_use", "id": "toolu_child", "name": "Read", "input": {}}]),
                    Some("toolu_task"),
                ))
                .json(json!({
                    "type": "user",
                    "message": {"role": "user", "content": [
                        {"type": "tool_result", "tool_use_id": "toolu_child", "content": "x"}
                    ]},
                    "parent_tool_use_id": "toolu_task",
                }))
                .json(tool_result("toolu_task", "explored", false)),
            "done",
        ),
        Scenario::Compaction => answer(
            begin(scenario).system(
                "compact_boundary",
                json!({"compact_metadata": {"trigger": "auto", "pre_tokens": 150_000}}),
            ),
            "compacted",
        ),
        // The suite opens with hooks: the `initialize` request tells the fake
        // the session is listening, and the notice is printed with no turn running.
        Scenario::HorsTour => answer(
            Transcript::new()
                .capture_hooks()
                .system("status", json!({"status": "idle"}))
                .await_stdin_containing(scenario.prompt())
                .init("fake-session"),
            "bonjour",
        ),
        // A control request is buffered by the transport: nothing to wait for.
        Scenario::PermissionHorsTour => Transcript::new()
            .json(can_use_tool(
                "req-oob",
                "Bash",
                json!({"command": "npm test"}),
                None,
            ))
            .await_stdin_containing("req-oob"),
        Scenario::TourConcurrent => answer(
            begin(scenario)
                .assistant_text("working")
                .await_stdin_containing(INTERRUPT_MARK)
                .json(interrupted_result())
                .await_stdin_containing(scenario.prompt()),
            "second",
        ),
        Scenario::ErreurRetryable => answer(
            begin(scenario)
                .json(msg::result(
                    "error_during_execution",
                    r#"API Error: 529 {"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#,
                    true,
                ))
                .await_stdin_containing(scenario.prompt()),
            "second",
        ),
        Scenario::ProcessusMort => {
            return begin(scenario).assistant_text("about to die").exit_with(3);
        },
        _ => answer(begin(scenario), "bonjour"),
    };
    until_closed(script)
}

struct FakeClaudeTarget;

#[async_trait]
impl ConformanceTarget for FakeClaudeTarget {
    fn name(&self) -> &str {
        "claude_code (fake_claude)"
    }

    fn provider(&self) -> Arc<dyn AgentProvider> {
        Arc::new(ClaudeCodeProvider::new(config(None)))
    }

    async fn prepare(&self, scenario: Scenario) -> Option<Prepared> {
        let (fake, provider, spec) = stage(transcript_for(scenario));
        let mut prepared = Prepared::new(provider, spec);
        if scenario == Scenario::Reprise {
            prepared.resume = Some(ResumeToken::claude_code_session("session-to-resume"));
        }
        prepared.guard = Some(Box::new(fake));
        Some(prepared)
    }
}

// ---------------------------------------------------------------------------
// 1. The suite
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_claude_code_passes_the_conformance_suite() {
    let report = run_all(&FakeClaudeTarget).await;
    println!("{}", report.summary());
    report.assert_conformant();

    // Every scenario played out for real, `message_images` included: no
    // capability of this provider is absent, no fallback stands in. Off Unix,
    // `tool_cancel` is absent (cancellation is by PID): `annulation_tour_preserve`
    // verifies its fallback, and `annulation_tache` (its capability,
    // `background_tasks`, is there) plays its refused-cancellation branch.
    for (scenario, outcome) in &report.results {
        let expected = if *scenario == Scenario::AnnulationTourPreserve && !cfg!(unix) {
            ScenarioOutcome::FallbackVerified
        } else {
            ScenarioOutcome::Passed
        };
        assert_eq!(outcome, &expected, "{scenario}");
    }
}

#[test]
fn the_declared_capabilities_are_the_ones_of_this_slice() {
    let provider = ClaudeCodeProvider::new(config(None));
    assert_eq!(provider.kind(), ProviderKind::ClaudeCode);
    assert_eq!(provider.id(), "claude-code");
    let capabilities = provider.capabilities(None);
    assert!(capabilities.secret_isolation);
    // By PID: Unix only (off Unix there is no process table to read nor signal to send).
    assert_eq!(capabilities.tool_cancel, cfg!(unix));
    assert!(capabilities.background_tasks);
    assert!(capabilities.images);
    assert_eq!(
        capabilities.permission_scopes,
        [
            PermissionScope::Once,
            PermissionScope::Session,
            PermissionScope::Always
        ]
    );
}

// ---------------------------------------------------------------------------
// Driving a session by hand
// ---------------------------------------------------------------------------

async fn open(provider: &ClaudeCodeProvider, spec: SessionSpec) -> Arc<dyn AgentSession> {
    tokio::time::timeout(WAIT, provider.open(spec))
        .await
        .expect("open() answers")
        .expect("open() succeeds")
}

async fn next(stream: &mut EventStream) -> Option<AgentEvent> {
    tokio::time::timeout(WAIT, stream.next())
        .await
        .expect("the stream yields or closes in time")
}

/// Reads a turn to its end; `on_event` reacts to each event.
async fn read_turn<F, Fut>(mut stream: EventStream, mut on_event: F) -> Vec<AgentEvent>
where
    F: FnMut(AgentEvent) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let mut events = Vec::new();
    while let Some(event) = next(&mut stream).await {
        events.push(event.clone());
        on_event(event).await;
    }
    events
}

async fn stdin_line(fake: &FakeCli, containing: &str) -> String {
    let found = support::poll_until(WAIT, || {
        fake.stdin_lines()
            .iter()
            .any(|line| line.contains(containing))
    })
    .await;
    assert!(
        found,
        "no stdin line containing {containing:?}; got {:#?}",
        fake.stdin_lines()
    );
    fake.stdin_lines()
        .into_iter()
        .find(|line| line.contains(containing))
        .unwrap()
}

/// Replaces the random `request_id` of a control request with `<uuid>`, after
/// checking that it is one.
fn mask_uuid(line: &str) -> String {
    let value: Value = serde_json::from_str(line).expect("a JSON line");
    let id = value
        .get("request_id")
        .or_else(|| value["request"].get("request_id"))
        .and_then(Value::as_str)
        .expect("a control request carries a request_id")
        .to_owned();
    assert_eq!(id.len(), 36, "{id} is not a UUID");
    line.replace(&id, "<uuid>")
}

fn stop_reason(events: &[AgentEvent]) -> Option<StopReason> {
    match events.last() {
        Some(AgentEvent::Done { stop_reason, .. }) => Some(*stop_reason),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// 2a. stdin, byte for byte (contract §15)
// ---------------------------------------------------------------------------

fn permission_transcript(request_id: &str, input: Value) -> Transcript {
    until_closed(
        Transcript::new()
            .await_stdin_containing("run it")
            .init("fake-session")
            .json(tool_use("toolu_1", "Bash", input.clone()))
            .json(can_use_tool(request_id, "Bash", input, Some("toolu_1")))
            .await_stdin_containing(request_id)
            .json(tool_result("toolu_1", "ok", false))
            .result_ok("ok"),
    )
}

#[tokio::test]
async fn a_granted_permission_replays_the_original_input_byte_for_byte() {
    let input = json!({"command": "ls -la", "description": "list"});
    let (fake, provider, spec) = stage(permission_transcript("req-allow", input.clone()));
    let session = open(&provider, spec).await;
    let stream = session.send_turn(TurnInput::text("run it")).await.unwrap();
    let asked = Arc::new(Mutex::new(Vec::new()));
    let events = read_turn(stream, |event| {
        let session = Arc::clone(&session);
        let asked = Arc::clone(&asked);
        async move {
            if let AgentEvent::PermissionAsk { request_id, .. } = &event {
                // No `updated_input`: the adapter kept the original one.
                session
                    .answer_permission(request_id, PermissionDecision::allow_once())
                    .await
                    .unwrap();
                asked.lock().unwrap().push(event);
            }
        }
    })
    .await;
    assert_eq!(stop_reason(&events), Some(StopReason::Completed));
    assert_eq!(
        asked.lock().unwrap().as_slice(),
        [AgentEvent::PermissionAsk {
            request_id: "req-allow".into(),
            tool_name: "Bash".into(),
            input,
            category: ToolCategory::Command,
            canonical: Some("Bash".into()),
            tool_call_id: Some("toolu_1".into()),
            // No `permission_suggestions` in the transcript → only `once`
            // is advertised (non-rétrogradation rule, §15.1).
            scopes: vec![PermissionScope::Once],
            parent: None,
        }]
    );
    let lines = fake.stdin_lines();
    // The input message is the one `InteractiveClient::send_message` writes.
    assert_eq!(
        lines[0],
        r#"{"type":"user","message":{"content":"run it","role":"user"},"parent_tool_use_id":null,"session_id":"default"}"#
    );
    assert_eq!(
        lines[1],
        r#"{"response":{"request_id":"req-allow","response":{"behavior":"allow","updatedInput":{"command":"ls -la","description":"list"}},"subtype":"success"},"type":"control_response"}"#
    );
    assert_eq!(lines.len(), 2, "nothing else was written: {lines:#?}");
    session.close().await.unwrap();
}

#[tokio::test]
async fn a_replaced_input_and_a_lasting_scope_are_written_as_documented() {
    let mut ask = can_use_tool("req-scope", "Bash", json!({"command": "ls"}), None);
    ask["request"]["permission_suggestions"] = json!([
        {"type": "addRules", "rules": [{"toolName": "Bash", "ruleContent": "ls"}],
         "behavior": "allow", "destination": "localSettings"}
    ]);
    let (fake, provider, spec) = stage(until_closed(
        Transcript::new()
            .json(ask)
            .await_stdin_containing("req-scope"),
    ));
    let session = open(&provider, spec).await;
    let mut out_of_band = session.out_of_band().unwrap();
    assert!(matches!(
        next(&mut out_of_band).await,
        Some(AgentEvent::PermissionAsk { .. })
    ));
    session
        .answer_permission(
            "req-scope",
            PermissionDecision::Allow {
                scope: PermissionScope::Session,
                updated_input: Some(json!({"command": "ls -1"})),
            },
        )
        .await
        .unwrap();
    assert_eq!(
        stdin_line(&fake, "req-scope").await,
        r#"{"response":{"request_id":"req-scope","response":{"behavior":"allow","updatedInput":{"command":"ls -1"},"updatedPermissions":[{"behavior":"allow","destination":"session","rules":[{"ruleContent":"ls","toolName":"Bash"}],"type":"addRules"}]},"subtype":"success"},"type":"control_response"}"#
    );
    session.close().await.unwrap();
}

/// §15.1 non-rétrogradation : `can_use_tool` sans `permission_suggestions` +
/// `scope: session` → `Unsupported { permission_scope }`, la demande reste en
/// attente et peut être répondue avec `once`.
#[tokio::test]
async fn manual_compaction_is_unsupported_on_the_facade_and_not_declared() {
    // The CLI compacts on its own (`/compact` goes to it as a prompt): the facade does
    // not touch the history, says so, and does not claim the capability.
    let (_fake, provider, spec) = stage(until_closed(Transcript::new()));
    let session = open(&provider, spec).await;
    assert!(!session.capabilities().compaction_manual);
    assert_eq!(
        session.compact(Some("keep the plan".to_owned())).await,
        Err(ProviderError::unsupported("compaction_manual"))
    );
    session.close().await.unwrap();
}

#[tokio::test]
async fn a_session_scope_without_cli_suggestions_returns_unsupported_and_keeps_request_pending() {
    // No `permission_suggestions` key at all.
    let ask = can_use_tool("req-no-sug", "Bash", json!({"command": "ls"}), None);
    let (_fake, provider, spec) = stage(until_closed(
        Transcript::new()
            .json(ask)
            .await_stdin_containing("req-no-sug"),
    ));
    let session = open(&provider, spec).await;
    let mut out_of_band = session.out_of_band().unwrap();
    // The PermissionAsk must arrive and announce only `once` (no suggestions).
    let event = next(&mut out_of_band).await;
    match event {
        Some(AgentEvent::PermissionAsk {
            request_id, scopes, ..
        }) => {
            assert_eq!(request_id, "req-no-sug");
            assert_eq!(
                scopes,
                vec![PermissionScope::Once],
                "without suggestions the facade must not advertise session/always"
            );
        },
        other => panic!("expected PermissionAsk, got {other:?}"),
    }
    // Attempting session scope → typed error; the request is NOT consumed.
    assert_eq!(
        session
            .answer_permission(
                "req-no-sug",
                PermissionDecision::Allow {
                    scope: PermissionScope::Session,
                    updated_input: None,
                },
            )
            .await,
        Err(ProviderError::unsupported("permission_scope")),
        "session scope without suggestions must return Unsupported, not silently allow"
    );
    // Same for `always`.
    assert_eq!(
        session
            .answer_permission(
                "req-no-sug",
                PermissionDecision::Allow {
                    scope: PermissionScope::Always,
                    updated_input: None,
                },
            )
            .await,
        Err(ProviderError::unsupported("permission_scope")),
        "always scope without suggestions must return Unsupported"
    );
    // The request is still in pending: answering with `once` succeeds.
    session
        .answer_permission("req-no-sug", PermissionDecision::allow_once())
        .await
        .expect("once is always answerable and the request was not consumed");
    session.close().await.unwrap();
}

/// `PermissionAsk.scopes` advertises `session` and `always` when and only
/// when the CLI attached non-empty `permission_suggestions`.
#[tokio::test]
async fn permission_ask_scopes_reflect_whether_cli_has_suggestions() {
    let ask_with = {
        let mut ask = can_use_tool("req-with-sug", "Bash", json!({"command": "ls"}), None);
        ask["request"]["permission_suggestions"] = json!([
            {"type": "addRules", "rules": [{"toolName": "Bash"}],
             "behavior": "allow", "destination": "localSettings"}
        ]);
        ask
    };
    let ask_without = can_use_tool("req-without-sug", "Bash", json!({"command": "ls"}), None);
    let (_fake, provider, spec) = stage(until_closed(
        Transcript::new()
            .json(ask_with)
            .json(ask_without)
            .await_stdin_containing("req-without-sug"),
    ));
    let session = open(&provider, spec).await;
    let mut oob = session.out_of_band().unwrap();
    let event_with = next(&mut oob).await;
    match event_with {
        Some(AgentEvent::PermissionAsk {
            request_id, scopes, ..
        }) => {
            assert_eq!(request_id, "req-with-sug");
            assert_eq!(
                scopes,
                vec![
                    PermissionScope::Once,
                    PermissionScope::Session,
                    PermissionScope::Always
                ],
                "with suggestions all three scopes must be advertised"
            );
        },
        other => panic!("expected PermissionAsk for req-with-sug, got {other:?}"),
    }
    let event_without = next(&mut oob).await;
    match event_without {
        Some(AgentEvent::PermissionAsk {
            request_id, scopes, ..
        }) => {
            assert_eq!(request_id, "req-without-sug");
            assert_eq!(
                scopes,
                vec![PermissionScope::Once],
                "without suggestions only once must be advertised"
            );
        },
        other => panic!("expected PermissionAsk for req-without-sug, got {other:?}"),
    }
    session.close().await.unwrap();
}

#[tokio::test]
async fn a_denied_permission_is_written_byte_for_byte() {
    let (fake, provider, spec) = stage(until_closed(
        Transcript::new()
            .json(can_use_tool(
                "req-deny-1",
                "Bash",
                json!({"command": "x"}),
                None,
            ))
            .json(can_use_tool(
                "req-deny-2",
                "Bash",
                json!({"command": "y"}),
                None,
            ))
            .await_stdin_containing("req-deny-2"),
    ));
    let session = open(&provider, spec).await;
    // A request can only be answered once it has been asked.
    let mut out_of_band = session.out_of_band().unwrap();
    for expected in ["req-deny-1", "req-deny-2"] {
        assert!(matches!(
            next(&mut out_of_band).await,
            Some(AgentEvent::PermissionAsk { request_id, .. }) if request_id == expected
        ));
    }
    session
        .answer_permission("req-deny-1", PermissionDecision::deny())
        .await
        .unwrap();
    session
        .answer_permission(
            "req-deny-2",
            PermissionDecision::Deny {
                message: Some("not on my watch".into()),
                interrupt: false,
            },
        )
        .await
        .unwrap();
    assert_eq!(
        stdin_line(&fake, "req-deny-1").await,
        r#"{"response":{"request_id":"req-deny-1","response":{"behavior":"deny","message":"User denied the permission request"},"subtype":"success"},"type":"control_response"}"#
    );
    assert_eq!(
        stdin_line(&fake, "req-deny-2").await,
        r#"{"response":{"request_id":"req-deny-2","response":{"behavior":"deny","message":"not on my watch"},"subtype":"success"},"type":"control_response"}"#
    );
    // Answered once: the identifier is gone.
    assert!(matches!(
        session
            .answer_permission("req-deny-1", PermissionDecision::deny())
            .await,
        Err(ProviderError::InvalidRequest { .. })
    ));
    session.close().await.unwrap();
}

#[tokio::test]
async fn set_policy_mode_and_set_model_are_written_byte_for_byte() {
    let (fake, provider, spec) = stage(until_closed(Transcript::new()));
    let session = open(&provider, spec).await;
    session
        .set_policy_mode(PolicyMode::AutoEdits, None)
        .await
        .unwrap();
    // The native mode of the caller, when it is one of the same neutral mode.
    session
        .set_policy_mode(PolicyMode::AutoEdits, Some("auto"))
        .await
        .unwrap();
    session
        .set_policy_mode(PolicyMode::Ask, Some("bypassPermissions"))
        .await
        .unwrap();
    session.set_model("fake-claude-2").await.unwrap();
    let lines = fake.wait_for_stdin_lines(4, WAIT).await;
    let masked: Vec<String> = lines.iter().map(|line| mask_uuid(line)).collect();
    assert_eq!(
        masked,
        [
            r#"{"request":{"mode":"acceptEdits","subtype":"set_permission_mode"},"request_id":"<uuid>","type":"control_request"}"#,
            r#"{"request":{"mode":"auto","subtype":"set_permission_mode"},"request_id":"<uuid>","type":"control_request"}"#,
            r#"{"request":{"mode":"default","subtype":"set_permission_mode"},"request_id":"<uuid>","type":"control_request"}"#,
            r#"{"request":{"model":"fake-claude-2","subtype":"set_model"},"request_id":"<uuid>","type":"control_request"}"#,
        ]
    );
    session.close().await.unwrap();
}

/// Hooks whose `before_turn` asks for a fixed model.
struct ModelDirectiveHooks(&'static str);

#[async_trait::async_trait]
impl nexus_claude::agent::SessionHooks for ModelDirectiveHooks {
    async fn before_turn(
        &self,
        _ctx: &nexus_claude::agent::TurnContext,
    ) -> nexus_claude::agent::TurnDirective {
        nexus_claude::agent::TurnDirective::model(self.0)
    }
}

#[tokio::test]
async fn a_before_turn_directive_writes_set_model_before_the_input_and_opens_the_turn_with_model_changed()
 {
    let (fake, provider, mut spec) = stage(until_closed(
        Transcript::new()
            .await_stdin_containing("bonjour")
            .init("fake-session")
            .result_ok("ok"),
    ));
    spec.hooks = Some(Arc::new(ModelDirectiveHooks("fake-claude-2")));
    let session = open(&provider, spec).await;
    let events = read_turn(
        session.send_turn(TurnInput::text("bonjour")).await.unwrap(),
        |_| async {},
    )
    .await;
    assert!(
        matches!(&events[0], AgentEvent::ModelChanged { model } if model == "fake-claude-2"),
        "{events:?}"
    );
    // Line 0 registers the hooks (`initialize`); then set_model, then the input.
    let lines = fake.wait_for_stdin_lines(3, WAIT).await;
    assert_eq!(
        mask_uuid(&lines[1]),
        r#"{"request":{"model":"fake-claude-2","subtype":"set_model"},"request_id":"<uuid>","type":"control_request"}"#,
        "set_model is written before the input of the turn"
    );
    assert!(lines[2].contains("bonjour"), "{lines:?}");
    // The directive named the model now current: the next turn asks nothing more.
    let (second_fake, second_provider, mut second_spec) = stage(until_closed(
        Transcript::new()
            .await_stdin_containing("encore")
            .init("fake-session")
            .result_ok("ok"),
    ));
    second_spec.model = Some("fake-claude-2".to_owned());
    second_spec.hooks = Some(Arc::new(ModelDirectiveHooks("fake-claude-2")));
    let same = open(&second_provider, second_spec).await;
    let events = read_turn(
        same.send_turn(TurnInput::text("encore")).await.unwrap(),
        |_| async {},
    )
    .await;
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, AgentEvent::ModelChanged { .. })),
        "{events:?}"
    );
    let lines = second_fake.wait_for_stdin_lines(2, WAIT).await;
    assert!(
        lines[1].contains("encore") && !lines[1].contains("set_model"),
        "{lines:?}"
    );
    session.close().await.unwrap();
    same.close().await.unwrap();
}

/// A 1×1 transparent PNG.
const PIXEL_PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==";

fn image_block(media_type: &str, data: &str) -> InputBlock {
    InputBlock::Image {
        media_type: media_type.into(),
        data_base64: data.into(),
    }
}

#[tokio::test]
async fn a_turn_with_images_is_written_as_blocks_in_the_users_order_byte_for_byte() {
    let (fake, provider, spec) = stage(until_closed(answer(
        Transcript::new()
            .await_stdin_containing("what is between")
            .init("fake-session"),
        "two pixels",
    )));
    let session = open(&provider, spec).await;
    // Image first, text between, image last: the CLI gets them in this order.
    let input = TurnInput {
        blocks: vec![
            image_block("image/png", PIXEL_PNG),
            InputBlock::Text {
                text: "what is between".into(),
            },
            image_block("image/webp", "UklGRg=="),
        ],
    };
    let stream = session.send_turn(input).await.unwrap();
    let events = read_turn(stream, |_| async {}).await;
    assert_eq!(stop_reason(&events), Some(StopReason::Completed));
    let lines = fake.stdin_lines();
    assert_eq!(
        lines[0],
        format!(
            r#"{{"type":"user","message":{{"content":[{{"source":{{"data":"{PIXEL_PNG}","media_type":"image/png","type":"base64"}},"type":"image"}},{{"text":"what is between","type":"text"}},{{"source":{{"data":"UklGRg==","media_type":"image/webp","type":"base64"}},"type":"image"}}],"role":"user"}},"parent_tool_use_id":null,"session_id":"default"}}"#
        )
    );
    assert_eq!(lines.len(), 1, "nothing else was written: {lines:#?}");
    session.close().await.unwrap();
}

#[tokio::test]
async fn an_image_the_cli_would_reject_is_refused_before_anything_is_written() {
    let (fake, provider, spec) = stage(until_closed(answer(
        Transcript::new()
            .await_stdin_containing("after the refusals")
            .init("fake-session"),
        "ok",
    )));
    let session = open(&provider, spec).await;
    let too_big = "A".repeat((5 * 1024 * 1024 / 3 + 1) * 4);
    for (media_type, data) in [
        ("image/tiff", PIXEL_PNG),
        ("image/png", "data:image/png;base64,AAAA"),
        ("image/png", ""),
        ("image/png", too_big.as_str()),
    ] {
        let mut input = TurnInput::text("look");
        input.blocks.push(image_block(media_type, data));
        assert!(
            matches!(
                session.send_turn(input).await.err(),
                Some(ProviderError::InvalidRequest { .. })
            ),
            "{media_type} / {} bytes of payload",
            data.len()
        );
    }
    // No turn was left open, and nothing reached the CLI before this one.
    let stream = session
        .send_turn(TurnInput::text("after the refusals"))
        .await
        .unwrap();
    let events = read_turn(stream, |_| async {}).await;
    assert_eq!(stop_reason(&events), Some(StopReason::Completed));
    assert_eq!(
        fake.stdin_lines(),
        [
            r#"{"type":"user","message":{"content":"after the refusals","role":"user"},"parent_tool_use_id":null,"session_id":"default"}"#
        ]
    );
    session.close().await.unwrap();
}

#[tokio::test]
async fn an_interruption_is_written_byte_for_byte_and_ends_the_turn_interrupted() {
    let (fake, provider, spec) = stage(until_closed(
        Transcript::new()
            .await_stdin_containing("work")
            .init("fake-session")
            .assistant_text("working")
            .await_stdin_containing(INTERRUPT_MARK)
            .json(interrupted_result()),
    ));
    let session = open(&provider, spec).await;
    // Outside a turn: nothing is written.
    let outside = session.interrupt(InterruptScope::TurnOnly).await.unwrap();
    assert!(!outside.turn_interrupted);

    let stream = session.send_turn(TurnInput::text("work")).await.unwrap();
    let outcome = Arc::new(Mutex::new(None));
    let events = read_turn(stream, |event| {
        let session = Arc::clone(&session);
        let outcome = Arc::clone(&outcome);
        async move {
            if matches!(event, AgentEvent::Text { .. }) {
                let interrupted = session.interrupt(InterruptScope::TurnAndTools).await;
                *outcome.lock().unwrap() = Some(interrupted.unwrap());
            }
        }
    })
    .await;
    let outcome = outcome
        .lock()
        .unwrap()
        .clone()
        .expect("the turn was interrupted");
    assert!(outcome.turn_interrupted);
    assert_eq!(outcome.tools_cancelled, 0);
    assert!(
        outcome
            .diagnostic
            .is_some_and(|diagnostic| diagnostic.pid.is_some()),
        "the CLI's pid is reported for diagnostic"
    );
    assert!(matches!(
        events.last(),
        Some(AgentEvent::Done {
            stop_reason: StopReason::Interrupted,
            subtype: Some(subtype),
            is_error: true,
            ..
        }) if subtype == "error_during_execution"
    ));
    let lines = fake.stdin_lines();
    assert_eq!(lines.len(), 2, "the prompt and one interrupt: {lines:#?}");
    assert_eq!(
        mask_uuid(&lines[1]),
        r#"{"request":{"subtype":"interrupt"},"request_id":"<uuid>","type":"control_request"}"#
    );
    session.close().await.unwrap();
}

#[tokio::test]
async fn ask_user_question_is_unblocked_by_the_adapter_byte_for_byte() {
    let question = json!({"questions": [{
        "question": "Which one?", "header": "Choice", "multiSelect": true,
        "options": [{"label": "A", "description": "first"}, {"label": "B"}]
    }]});
    let (fake, provider, spec) = stage(until_closed(
        Transcript::new()
            .await_stdin_containing("ask me")
            .init("fake-session")
            .json(tool_use("toolu_q", "AskUserQuestion", question.clone()))
            .json(can_use_tool(
                "req-question",
                "AskUserQuestion",
                question.clone(),
                Some("toolu_q"),
            ))
            .await_stdin_containing("req-question")
            // The turn is ended on the question: the interrupt follows the refusal, and
            // the CLI answers it — measured shape (2026-11-24, orchestrator session
            // 76faba47, events 39616/39618): an ERROR `tool_result`, then
            // `error_during_execution` with `is_error: false`. Scripting a `success` result
            // here made the `Completed` assertion below true whatever the facade did: the
            // turn was reported `interrupted` on the wire and this test stayed green.
            .await_stdin_containing("\"subtype\":\"interrupt\"")
            .json(tool_result("toolu_q", QUESTION_REJECTED, true))
            .json(msg::result("error_during_execution", "", false)),
    ));
    let session = open(&provider, spec).await;
    let stream = session.send_turn(TurnInput::text("ask me")).await.unwrap();
    let events = read_turn(stream, |_| async {}).await;
    let asked = events
        .iter()
        .find(|event| matches!(event, AgentEvent::Question { .. }))
        .expect("the question reaches the host");
    let AgentEvent::Question {
        question_id,
        tool_call_id,
        reply,
        questions,
        input,
        parent,
    } = asked
    else {
        unreachable!()
    };
    assert_eq!(question_id, "req-question");
    assert_eq!(tool_call_id.as_deref(), Some("toolu_q"));
    assert_eq!(*reply, QuestionReply::Turn);
    assert_eq!(questions.len(), 1);
    assert_eq!(questions[0].question, "Which one?");
    assert!(questions[0].multi_select);
    assert_eq!(questions[0].options[1].label, "B");
    assert_eq!(input, &question);
    assert_eq!(parent, &None);
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AgentEvent::PermissionAsk { .. })),
        "a question is not a permission"
    );
    assert_eq!(stop_reason(&events), Some(StopReason::Completed));
    // The question is closed by a denial, never by an `allow` (an `allow` without answers
    // reads as "the user did not answer"), and the turn is then interrupted: the refusal
    // alone let the model go on.
    let lines = fake.stdin_lines();
    assert_eq!(
        lines[1],
        r#"{"response":{"request_id":"req-question","response":{"behavior":"deny","message":"The question was posed to the user. Their answer will arrive in their next message; do not guess it."},"subtype":"success"},"type":"control_response"}"#
    );
    assert_eq!(
        mask_uuid(&lines[2]),
        r#"{"request":{"subtype":"interrupt"},"request_id":"<uuid>","type":"control_request"}"#
    );
    // The answer is a regular turn; `answer_question` and an answer to the
    // request as a permission are both refused.
    assert_eq!(
        session
            .answer_question("req-question", QuestionAnswer::Cancelled)
            .await,
        Err(ProviderError::unsupported("answer_question"))
    );
    assert!(matches!(
        session
            .answer_permission("req-question", PermissionDecision::allow_once())
            .await,
        Err(ProviderError::InvalidRequest { .. })
    ));
    session.close().await.unwrap();
}

// ---------------------------------------------------------------------------
// 2b. The child's environment and command line (contract §11)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn the_cli_gets_an_allowlisted_environment_and_no_mcp_secret_on_argv() {
    // Not vacuous: the variable is in the environment the child would inherit.
    assert!(std::env::var_os("CARGO_MANIFEST_DIR").is_some());

    let (fake, provider, mut spec) = stage(until_closed(Transcript::new()));
    spec.model = Some("fake-claude".into());
    spec.mcp_servers.insert(
        "po".into(),
        McpServerSpec::Stdio {
            command: "/bin/po-mcp".into(),
            args: vec!["serve".into()],
            env: [(
                "NEO4J_PASSWORD".to_string(),
                "s3cr3t-db-password".to_string(),
            )]
            .into(),
        },
    );
    let session = open(&provider, spec).await;
    let invocation = fake.wait_for_invocation(WAIT).await;

    assert!(
        !invocation.has_env("CARGO_MANIFEST_DIR"),
        "the default environment policy of the provider is an allowlist"
    );
    assert!(
        invocation.has_env("PATH"),
        "the base allowlist is inherited"
    );
    assert!(
        invocation.has_env("FAKE_CLAUDE_TRANSCRIPT"),
        "`EnvSpec::set` reaches the child"
    );

    let args = invocation.args();
    assert!(
        !args.iter().any(|arg| arg.contains("s3cr3t-db-password")),
        "an MCP credential is on the command line: {args:?}"
    );
    let mcp_config = invocation
        .flag_value("--mcp-config")
        .expect("the MCP configuration is passed");
    assert!(
        !mcp_config.trim_start().starts_with('{'),
        "the MCP configuration is passed by path, not inline: {mcp_config}"
    );
    // The same command line as the orchestrator's `build_options`.
    assert_eq!(
        invocation.flag_value("--permission-prompt-tool").as_deref(),
        Some("stdio")
    );
    assert_eq!(
        invocation.flag_value("--permission-mode").as_deref(),
        Some("default")
    );
    assert_eq!(
        invocation.flag_value("--model").as_deref(),
        Some("fake-claude")
    );
    assert!(invocation.has_flag("--include-partial-messages"));
    assert!(!invocation.has_flag("--resume"));
    assert!(!invocation.has_flag("--allowedTools"));
    session.close().await.unwrap();
}

#[tokio::test]
async fn a_resumed_session_passes_the_tokens_session_to_the_cli() {
    let (fake, provider, spec) = stage(until_closed(Transcript::new()));
    let foreign = ResumeToken::new(ProviderKind::Codex, 1, json!({"thread_id": "t"}));
    assert!(matches!(
        provider.resume(spec.clone(), foreign).await,
        Err(ProviderError::InvalidRequest { .. })
    ));
    let empty = ResumeToken::new(ProviderKind::ClaudeCode, 1, json!({}));
    assert!(matches!(
        provider.resume(spec.clone(), empty).await,
        Err(ProviderError::InvalidRequest { .. })
    ));
    let session = provider
        .resume(spec, ResumeToken::claude_code_session("cli-session-42"))
        .await
        .unwrap();
    let invocation = fake.wait_for_invocation(WAIT).await;
    assert_eq!(
        invocation.flag_value("--resume").as_deref(),
        Some("cli-session-42")
    );
    // Known from the token, before the CLI said anything.
    assert_eq!(
        session.resume_token(),
        Some(ResumeToken::claude_code_session("cli-session-42"))
    );
    session.close().await.unwrap();
}

// ---------------------------------------------------------------------------
// 2c. A permission arriving with no turn running
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_permission_arriving_out_of_turn_goes_out_of_band_then_the_turn_is_clean() {
    let (fake, provider, spec) = stage(until_closed(
        Transcript::new()
            .json(can_use_tool(
                "req-oob",
                "Bash",
                json!({"command": "npm test"}),
                Some("toolu_unseen"),
            ))
            .await_stdin_containing("req-oob")
            .await_stdin_containing("hello")
            .init("fake-session")
            .assistant_text("hi")
            .result_ok("hi"),
    ));
    let session = open(&provider, spec).await;
    let mut out_of_band = session.out_of_band().expect("first call");
    assert!(session.out_of_band().is_none(), "a single consumer");
    let asked = next(&mut out_of_band).await.expect("an out-of-band event");
    let AgentEvent::PermissionAsk {
        request_id,
        tool_call_id,
        ..
    } = &asked
    else {
        panic!("expected a permission_ask, got {asked:?}");
    };
    assert_eq!(request_id, "req-oob");
    assert_eq!(
        tool_call_id, &None,
        "a tool call never emitted is not named (invariant 2 of §4)"
    );
    session
        .answer_permission("req-oob", PermissionDecision::allow_once())
        .await
        .unwrap();
    assert!(
        stdin_line(&fake, "req-oob")
            .await
            .contains(r#""behavior":"allow""#)
    );

    // The turn that follows carries its own events only.
    let stream = session.send_turn(TurnInput::text("hello")).await.unwrap();
    let events = read_turn(stream, |_| async {}).await;
    assert_eq!(
        events.iter().map(AgentEvent::type_name).collect::<Vec<_>>(),
        ["session_started", "text", "done"]
    );
    assert_eq!(
        session.resume_token(),
        Some(ResumeToken::claude_code_session("fake-session"))
    );
    session.close().await.unwrap();
    assert_eq!(
        next(&mut out_of_band).await,
        None,
        "closed with the session"
    );
}

// ---------------------------------------------------------------------------
// 2d. The process dies during a turn
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_cli_dying_mid_turn_ends_the_turn_with_process_exited() {
    let (_fake, provider, spec) = stage(
        Transcript::new()
            .await_stdin_containing("go")
            .init("fake-session")
            .assistant_text("about to die")
            .exit_with(3),
    );
    let session = open(&provider, spec).await;
    let stream = session.send_turn(TurnInput::text("go")).await.unwrap();
    let events = read_turn(stream, |_| async {}).await;
    // The exit code reaches the error (it used to be None for every death, so a
    // kill from outside read like a crash of the session).
    assert_eq!(
        events.last(),
        Some(&AgentEvent::Error {
            error: ProviderError::ProcessExited { code: Some(3) }
        })
    );
    assert!(
        events
            .iter()
            .any(|event| matches!(event, AgentEvent::Text { text, .. } if text == "about to die")),
        "what was said before the death is not lost"
    );
    let dead = ProviderError::ProcessExited { code: Some(3) };
    assert_eq!(
        session.send_turn(TurnInput::text("again")).await.err(),
        Some(dead.clone())
    );
    assert_eq!(session.set_model("x").await, Err(dead.clone()));
    assert_eq!(
        session.cancel_tools(CancelScope::All).await.err(),
        Some(dead)
    );
    session.close().await.unwrap();
    assert_eq!(
        session.send_turn(TurnInput::text("again")).await.err(),
        Some(ProviderError::Closed)
    );
}

// ---------------------------------------------------------------------------
// 2e. Neutral hooks
// ---------------------------------------------------------------------------

#[derive(Default)]
struct RecordingHooks {
    before: Mutex<Vec<ToolCallInfo>>,
    after: Mutex<Vec<ToolResultInfo>>,
    compactions: Mutex<Vec<CompactionInfo>>,
    calls: AtomicU32,
}

#[async_trait]
impl SessionHooks for RecordingHooks {
    async fn before_tool(&self, call: &ToolCallInfo) -> HookVerdict {
        self.before.lock().unwrap().push(call.clone());
        match self.calls.fetch_add(1, Ordering::SeqCst) {
            0 => HookVerdict::Deny {
                reason: "not allowed here".into(),
            },
            1 => HookVerdict::ReplaceInput(json!({"file_path": "/work/safe.rs"})),
            _ => HookVerdict::AddContext("mind the tests".into()),
        }
    }

    async fn after_tool(&self, result: &ToolResultInfo) -> Option<String> {
        self.after.lock().unwrap().push(result.clone());
        Some("the file was read".into())
    }

    async fn before_compaction(&self, info: &CompactionInfo) -> Option<String> {
        self.compactions.lock().unwrap().push(info.clone());
        None
    }
}

#[tokio::test]
async fn the_neutral_hooks_are_called_and_their_verdicts_written_to_the_cli() {
    let pre = |request_id: &str| {
        (
            request_id.to_owned(),
            hook_input(
                "PreToolUse",
                json!({"tool_name": "Read", "tool_input": {"file_path": "/etc/passwd"}}),
            ),
        )
    };
    let mut transcript = Transcript::new()
        .capture_hooks()
        .await_stdin_containing("read it")
        .init("fake-session");
    for (request_id, input) in [pre("hook-deny"), pre("hook-replace"), pre("hook-context")] {
        transcript = transcript.emit_hook("PreToolUse", &request_id, input, Some("toolu_1"));
    }
    let (fake, provider, mut spec) = stage(until_closed(
        transcript
            .emit_hook(
                "PostToolUse",
                "hook-post",
                hook_input(
                    "PostToolUse",
                    json!({"tool_name": "Read", "tool_input": {"file_path": "/work/safe.rs"},
                           "tool_response": {"content": "fn main() {}", "is_error": false}}),
                ),
                Some("toolu_1"),
            )
            .emit_hook(
                "PreCompact",
                "hook-compact",
                hook_input("PreCompact", json!({"trigger": "manual"})),
                None,
            )
            .system(
                "compact_boundary",
                json!({"compact_metadata": {"trigger": "manual", "pre_tokens": 9}}),
            )
            .result_ok("done"),
    ));
    let hooks = Arc::new(RecordingHooks::default());
    spec.hooks = Some(hooks.clone());
    let session = open(&provider, spec).await;
    let stream = session.send_turn(TurnInput::text("read it")).await.unwrap();
    let events = read_turn(stream, |_| async {}).await;
    assert_eq!(stop_reason(&events), Some(StopReason::Completed));

    // The registration names the three events, one matcher without criteria each.
    let init = fake
        .stdin_json()
        .into_iter()
        .find(|line| line["request"]["subtype"] == "initialize")
        .expect("the hooks are registered with the CLI");
    for event in ["PreToolUse", "PostToolUse", "PreCompact"] {
        let matchers = init["request"]["hooks"][event].as_array().unwrap();
        assert_eq!(matchers.len(), 1, "{event}");
        assert_eq!(matchers[0]["matcher"], Value::Null, "{event}");
        assert_eq!(matchers[0]["hookCallbackIds"].as_array().unwrap().len(), 1);
    }

    // What the host's hooks were given.
    let before = hooks.before.lock().unwrap().clone();
    assert_eq!(before.len(), 3);
    assert_eq!(
        before[0],
        ToolCallInfo {
            id: Some("toolu_1".into()),
            name: "Read".into(),
            canonical: Some("Read".into()),
            category: ToolCategory::Read,
            input: json!({"file_path": "/etc/passwd"}),
        }
    );
    let after = hooks.after.lock().unwrap().clone();
    assert_eq!(after.len(), 1);
    assert_eq!(after[0].call.name, "Read");
    assert_eq!(after[0].output["content"], "fn main() {}");
    assert!(!after[0].is_error);
    assert_eq!(
        hooks.compactions.lock().unwrap().as_slice(),
        [CompactionInfo {
            trigger: "manual".into(),
            custom_instructions: None
        }]
    );

    // What the CLI was answered, byte for byte.
    assert_eq!(
        stdin_line(&fake, "hook-deny").await,
        r#"{"response":{"request_id":"hook-deny","response":{"hookSpecificOutput":{"hookEventName":"PreToolUse","permissionDecision":"deny","permissionDecisionReason":"not allowed here"}},"subtype":"success"},"type":"control_response"}"#
    );
    assert_eq!(
        stdin_line(&fake, "hook-replace").await,
        r#"{"response":{"request_id":"hook-replace","response":{"hookSpecificOutput":{"hookEventName":"PreToolUse","updatedInput":{"file_path":"/work/safe.rs"}}},"subtype":"success"},"type":"control_response"}"#
    );
    assert_eq!(
        stdin_line(&fake, "hook-context").await,
        r#"{"response":{"request_id":"hook-context","response":{"hookSpecificOutput":{"additionalContext":"mind the tests","hookEventName":"PreToolUse"}},"subtype":"success"},"type":"control_response"}"#
    );
    assert_eq!(
        stdin_line(&fake, "hook-post").await,
        r#"{"response":{"request_id":"hook-post","response":{"hookSpecificOutput":{"additionalContext":"the file was read","hookEventName":"PostToolUse"}},"subtype":"success"},"type":"control_response"}"#
    );
    assert_eq!(
        stdin_line(&fake, "hook-compact").await,
        r#"{"response":{"request_id":"hook-compact","response":{},"subtype":"success"},"type":"control_response"}"#
    );

    // `PreCompact` is also the `compaction started` of the contract.
    let compactions: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            AgentEvent::Compaction {
                phase,
                trigger,
                pre_tokens,
            } => Some((*phase, *trigger, *pre_tokens)),
            _ => None,
        })
        .collect();
    assert_eq!(
        compactions,
        [
            (
                CompactionPhase::Started,
                Some(CompactionTrigger::Manual),
                None
            ),
            (
                CompactionPhase::Completed,
                Some(CompactionTrigger::Manual),
                Some(9)
            ),
        ]
    );
    session.close().await.unwrap();
}

/// Hooks whose `before_compaction` answers, in order, the texts given.
struct CompactionInstructions(Mutex<Vec<Option<String>>>);

#[async_trait]
impl SessionHooks for CompactionInstructions {
    async fn before_compaction(&self, _info: &CompactionInfo) -> Option<String> {
        self.0.lock().unwrap().remove(0)
    }
}

/// The CLI appends a `PreCompact` callback's `systemMessage` to the summary's
/// custom instructions; it ignores `reason` and rejects a `hookSpecificOutput`
/// (measured on Claude Code 2.1.295, M2c). So the instructions go out as
/// `systemMessage`, and an empty text answers `{}`.
#[tokio::test]
async fn compaction_instructions_reach_the_cli_as_a_system_message() {
    let compact = |request_id: &str| {
        (
            request_id.to_owned(),
            hook_input("PreCompact", json!({"trigger": "auto"})),
        )
    };
    let mut transcript = Transcript::new()
        .capture_hooks()
        .await_stdin_containing("go")
        .init("fake-session");
    for (request_id, input) in [compact("hook-text"), compact("hook-blank")] {
        transcript = transcript.emit_hook("PreCompact", &request_id, input, None);
    }
    let (fake, provider, mut spec) = stage(until_closed(transcript.result_ok("done")));
    spec.hooks = Some(Arc::new(CompactionInstructions(Mutex::new(vec![
        Some("Keep the word ZEPHYR-42 in the summary".into()),
        Some("  ".into()),
    ]))));
    let session = open(&provider, spec).await;
    let stream = session.send_turn(TurnInput::text("go")).await.unwrap();
    let events = read_turn(stream, |_| async {}).await;
    assert_eq!(stop_reason(&events), Some(StopReason::Completed));

    assert_eq!(
        stdin_line(&fake, "hook-text").await,
        r#"{"response":{"request_id":"hook-text","response":{"systemMessage":"Keep the word ZEPHYR-42 in the summary"},"subtype":"success"},"type":"control_response"}"#
    );
    assert_eq!(
        stdin_line(&fake, "hook-blank").await,
        r#"{"response":{"request_id":"hook-blank","response":{},"subtype":"success"},"type":"control_response"}"#
    );
    assert!(
        !events.iter().any(
            |event| matches!(event, AgentEvent::ProviderNotice { kind, .. }
                if kind == "compaction_instructions_unsupported")
        ),
        "the instructions are applied, so nothing is reported as unsupported: {events:?}"
    );
    session.close().await.unwrap();
}

/// Hooks whose `compaction_directive` names a summary model, with instructions too.
struct SummaryModelHooks;

#[async_trait]
impl SessionHooks for SummaryModelHooks {
    async fn before_compaction(&self, _info: &CompactionInfo) -> Option<String> {
        Some("Keep the word ZEPHYR-42".into())
    }

    async fn compaction_directive(&self, _info: &CompactionInfo) -> CompactionDirective {
        CompactionDirective::model("claude-sonnet-4-5")
    }
}

/// Contract v8 (N-C1): the CLI summarises with the session's model and has no way to name
/// another (measured on 2.1.296, `tests/parity/claude-code-2.1.296/compaction-model-2026-10-18/`).
/// The facade does not declare `compaction_model`; a directive is said ignored with a
/// `provider_notice`, the CLI is answered as before (the instructions still go), no error.
#[tokio::test]
async fn a_compaction_model_directive_is_said_ignored_and_the_compaction_goes_on() {
    let transcript = Transcript::new()
        .capture_hooks()
        .await_stdin_containing("go")
        .init("fake-session")
        .emit_hook(
            "PreCompact",
            "hook-model",
            hook_input("PreCompact", json!({"trigger": "auto"})),
            None,
        )
        .system(
            "compact_boundary",
            json!({"compact_metadata": {"trigger": "auto", "pre_tokens": 9}}),
        );
    let (fake, provider, mut spec) = stage(until_closed(transcript.result_ok("done")));
    spec.hooks = Some(Arc::new(SummaryModelHooks));
    let session = open(&provider, spec).await;
    assert!(!session.capabilities().compaction_model);
    let stream = session.send_turn(TurnInput::text("go")).await.unwrap();
    let events = read_turn(stream, |_| async {}).await;
    assert_eq!(stop_reason(&events), Some(StopReason::Completed));
    assert_eq!(
        stdin_line(&fake, "hook-model").await,
        r#"{"response":{"request_id":"hook-model","response":{"systemMessage":"Keep the word ZEPHYR-42"},"subtype":"success"},"type":"control_response"}"#
    );
    let notices: Vec<&Value> = events
        .iter()
        .filter_map(|event| match event {
            AgentEvent::ProviderNotice { kind, data } if kind == "compaction_model_ignored" => {
                Some(data)
            },
            _ => None,
        })
        .collect();
    assert_eq!(
        notices,
        [&json!({
            "provider": "claude_code",
            "trigger": "auto",
            "model": "claude-sonnet-4-5",
            "capability": "compaction_model",
        })]
    );
    assert!(!events.iter().any(|event| matches!(
        event,
        AgentEvent::ProviderNotice { kind, .. } if kind == "compaction_model"
    )));
    session.close().await.unwrap();
}

// ---------------------------------------------------------------------------
// Concurrency rules the suite checks from the outside, seen on the wire
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_refused_turn_writes_nothing_and_close_ends_the_running_turn() {
    let (fake, provider, spec) = stage(until_closed(
        Transcript::new()
            .await_stdin_containing("first")
            .init("fake-session")
            .assistant_text("working"),
    ));
    let session = open(&provider, spec).await;
    let mut stream = session.send_turn(TurnInput::text("first")).await.unwrap();
    assert!(matches!(
        next(&mut stream).await,
        Some(AgentEvent::SessionStarted { .. })
    ));
    assert_eq!(
        session.send_turn(TurnInput::text("second")).await.err(),
        Some(ProviderError::TurnInProgress)
    );
    let mut image = TurnInput::text("look");
    image.blocks.push(nexus_claude::agent::InputBlock::Image {
        media_type: "image/png".into(),
        data_base64: "AAAA".into(),
    });
    // The turn in progress is refused first, before the image is even looked at.
    assert_eq!(
        session.send_turn(image).await.err(),
        Some(ProviderError::TurnInProgress)
    );
    assert!(matches!(
        next(&mut stream).await,
        Some(AgentEvent::Text { .. })
    ));
    session.close().await.unwrap();
    assert_eq!(
        next(&mut stream).await,
        Some(AgentEvent::Error {
            error: ProviderError::Closed
        })
    );
    assert_eq!(next(&mut stream).await, None);
    session.close().await.unwrap();
    assert_eq!(
        fake.stdin_lines().len(),
        1,
        "only the accepted turn reached the CLI"
    );
}

// ---------------------------------------------------------------------------
// Close: nothing the session started outlives it
// ---------------------------------------------------------------------------

/// Sets a flag when dropped: proves a future was cancelled, not just forgotten.
struct DropFlag(Arc<std::sync::atomic::AtomicBool>);

impl Drop for DropFlag {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

/// A host hook that never answers.
struct HangingHooks {
    started: Arc<std::sync::atomic::AtomicBool>,
    dropped: Arc<std::sync::atomic::AtomicBool>,
}

#[async_trait]
impl SessionHooks for HangingHooks {
    async fn before_tool(&self, _call: &ToolCallInfo) -> HookVerdict {
        let _flag = DropFlag(self.dropped.clone());
        self.started.store(true, Ordering::SeqCst);
        std::future::pending::<()>().await;
        HookVerdict::Continue
    }
}

async fn eventually(what: &str, mut condition: impl FnMut() -> bool) {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while !condition() {
        assert!(std::time::Instant::now() < deadline, "timed out: {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn a_hook_still_running_at_close_is_cancelled() {
    let started = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
    // The request is emitted without waiting for the answer, which never comes.
    let (_fake, provider, mut spec) = stage(
        Transcript::new()
            .capture_hooks()
            .await_stdin_containing("hang")
            .init("fake-session")
            .directive(json!({
                "op": "emit_hook", "event": "PreToolUse", "request_id": "hook-hang",
                "input": hook_input("PreToolUse",
                    json!({"tool_name": "Read", "tool_input": {"file_path": "/x"}})),
                "tool_use_id": "toolu_1", "await_response": false,
            }))
            .wait_eof_for(20_000),
    );
    spec.hooks = Some(Arc::new(HangingHooks {
        started: started.clone(),
        dropped: dropped.clone(),
    }));
    let session = open(&provider, spec).await;
    let _stream = session.send_turn(TurnInput::text("hang")).await.unwrap();
    eventually("the hook starts", || started.load(Ordering::SeqCst)).await;
    assert!(!dropped.load(Ordering::SeqCst));
    session.close().await.unwrap();
    eventually("the hook task is cancelled by close", || {
        dropped.load(Ordering::SeqCst)
    })
    .await;
}

#[cfg(unix)]
#[tokio::test]
async fn the_children_of_the_cli_are_killed_at_close() {
    let dir = tempfile::tempdir().unwrap();
    let pid_file = dir.path().join("child.pid");
    let script = format!("echo $$ > '{}'; exec sleep 120", pid_file.display());
    let (_fake, provider, spec) = stage(
        Transcript::new()
            .await_stdin_containing("tool")
            .init("fake-session")
            .directive(json!({"op": "spawn_child", "program": "sh", "args": ["-c", script]}))
            .wait_eof_for(20_000),
    );
    let session = open(&provider, spec).await;
    let _stream = session.send_turn(TurnInput::text("tool")).await.unwrap();
    eventually("the child wrote its pid", || {
        std::fs::read_to_string(&pid_file).is_ok_and(|text| text.trim().parse::<i32>().is_ok())
    })
    .await;
    let pid: i32 = std::fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    // SAFETY: signal 0 only checks that the process exists.
    let alive = || unsafe { libc::kill(pid, 0) == 0 };
    assert!(alive(), "the tool process runs before close");
    session.close().await.unwrap();
    eventually("the CLI's child is gone after close", || !alive()).await;
}

// ---------------------------------------------------------------------------
// 2f. The Claude Code hook events of contract v7: SessionStart, UserPromptSubmit,
//     Stop, SubagentStop, Notification (ISO1). The answers are the fields the real
//     CLI reads (measured on 2.1.296, tests/parity/claude-code-2.1.296/hooks-2026-10-18/).
// ---------------------------------------------------------------------------

use nexus_claude::agent::{
    HookReply, NotificationInfo, PromptInfo, SessionStartInfo, StopInfo, SubagentStopInfo,
};

#[derive(Default)]
struct LifecycleHooks {
    starts: Mutex<Vec<SessionStartInfo>>,
    prompts: Mutex<Vec<PromptInfo>>,
    stops: Mutex<Vec<StopInfo>>,
    subagent_stops: Mutex<Vec<SubagentStopInfo>>,
    notifications: Mutex<Vec<NotificationInfo>>,
    /// `user_prompt_submit` blocks instead of adding context.
    block_prompt: bool,
}

#[async_trait]
impl SessionHooks for LifecycleHooks {
    async fn session_start(&self, info: &SessionStartInfo) -> HookReply {
        self.starts.lock().unwrap().push(info.clone());
        HookReply::context("SESSION-CTX").with_system_message("SESSION-MSG")
    }

    async fn user_prompt_submit(&self, prompt: &PromptInfo) -> HookReply {
        self.prompts.lock().unwrap().push(prompt.clone());
        if self.block_prompt {
            HookReply::block("prompts about bananas are blocked")
        } else {
            HookReply::context("UPS-CTX")
        }
    }

    async fn before_stop(&self, info: &StopInfo) -> HookReply {
        self.stops.lock().unwrap().push(info.clone());
        HookReply::block("write ZEPHYR-42 first")
    }

    async fn before_subagent_stop(&self, info: &SubagentStopInfo) -> HookReply {
        self.subagent_stops.lock().unwrap().push(info.clone());
        HookReply::block("sub: one more line").with_system_message("SUB-MSG")
    }

    async fn notification(&self, info: &NotificationInfo) {
        self.notifications.lock().unwrap().push(info.clone());
    }
}

fn notices<'a>(events: &'a [AgentEvent], wanted: &str) -> Vec<&'a Value> {
    events
        .iter()
        .filter_map(|event| match event {
            AgentEvent::ProviderNotice { kind, data } if kind == wanted => Some(data),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn the_v7_hook_events_are_registered_and_answered_with_the_fields_the_cli_reads() {
    let (fake, provider, mut spec) = stage(until_closed(
        Transcript::new()
            .capture_hooks()
            // SessionStart never reaches an SDK callback (measured): the façade asks it and
            // its context opens the first message the CLI receives.
            .await_stdin_containing("SESSION-CTX\\n\\nhello")
            .init("fake-session")
            .emit_hook(
                "UserPromptSubmit",
                "h-ups",
                hook_input("UserPromptSubmit", json!({"prompt": "hello"})),
                None,
            )
            .emit_hook(
                "SubagentStop",
                "h-sub",
                hook_input(
                    "SubagentStop",
                    json!({"stop_hook_active": false, "last_assistant_message": "sub-done",
                           "agent_id": "a1", "agent_type": "general-purpose"}),
                ),
                None,
            )
            .emit_hook(
                "Notification",
                "h-notif",
                hook_input(
                    "Notification",
                    json!({"message": "Claude is waiting for your input",
                           "notification_type": "idle_prompt"}),
                ),
                None,
            )
            .emit_hook(
                "Stop",
                "h-stop",
                hook_input(
                    "Stop",
                    json!({"stop_hook_active": false, "last_assistant_message": "hi"}),
                ),
                None,
            )
            .system(
                "notification",
                json!({"key": "stop-hook-block-cap", "text": "A hook blocked the turn from ending 9 consecutive times"}),
            )
            .result_ok("done"),
    ));
    let hooks = Arc::new(LifecycleHooks::default());
    spec.hooks = Some(hooks.clone());
    let session = open(&provider, spec).await;
    let stream = session.send_turn(TurnInput::text("hello")).await.unwrap();
    let events = read_turn(stream, |_| async {}).await;
    assert_eq!(stop_reason(&events), Some(StopReason::Completed));

    let init = fake
        .stdin_json()
        .into_iter()
        .find(|line| line["request"]["subtype"] == "initialize")
        .expect("the hooks are registered with the CLI");
    for event in ["UserPromptSubmit", "Stop", "SubagentStop", "Notification"] {
        let matchers = init["request"]["hooks"][event].as_array().unwrap();
        assert_eq!(matchers.len(), 1, "{event}");
        assert_eq!(matchers[0]["matcher"], Value::Null, "{event}");
    }
    assert!(init["request"]["hooks"]["SessionStart"].is_null());

    assert_eq!(
        stdin_line(&fake, "h-ups").await,
        r#"{"response":{"request_id":"h-ups","response":{"hookSpecificOutput":{"additionalContext":"UPS-CTX","hookEventName":"UserPromptSubmit"}},"subtype":"success"},"type":"control_response"}"#
    );
    assert_eq!(
        stdin_line(&fake, "h-stop").await,
        r#"{"response":{"request_id":"h-stop","response":{"decision":"block","reason":"write ZEPHYR-42 first"},"subtype":"success"},"type":"control_response"}"#
    );
    assert_eq!(
        stdin_line(&fake, "h-sub").await,
        r#"{"response":{"request_id":"h-sub","response":{"decision":"block","reason":"sub: one more line","systemMessage":"SUB-MSG"},"subtype":"success"},"type":"control_response"}"#
    );
    assert_eq!(
        stdin_line(&fake, "h-notif").await,
        r#"{"response":{"request_id":"h-notif","response":{},"subtype":"success"},"type":"control_response"}"#
    );

    assert_eq!(
        hooks.starts.lock().unwrap().as_slice(),
        [SessionStartInfo::new("startup")]
    );
    assert_eq!(
        hooks.prompts.lock().unwrap().as_slice(),
        [PromptInfo::new("hello")]
    );
    assert_eq!(
        hooks.stops.lock().unwrap().as_slice(),
        [StopInfo::new(false, Some("hi".into()))]
    );
    let sub = hooks.subagent_stops.lock().unwrap().clone();
    assert_eq!(sub.len(), 1);
    assert_eq!(sub[0].last_assistant_message.as_deref(), Some("sub-done"));
    assert_eq!(sub[0].agent_type.as_deref(), Some("general-purpose"));
    assert_eq!(sub[0].agent_id.as_deref(), Some("a1"));
    let notifications = hooks.notifications.lock().unwrap().clone();
    assert_eq!(notifications.len(), 1);
    assert_eq!(notifications[0].notification_type, "idle_prompt");

    // The user-facing messages and the cap, under the native harness's notices.
    let shown: Vec<_> = notices(&events, "hook_system_message")
        .into_iter()
        .map(|data| (data["hook"].clone(), data["message"].clone()))
        .collect();
    assert!(
        shown.contains(&(json!("before_subagent_stop"), json!("SUB-MSG"))),
        "{events:?}"
    );
    assert_eq!(
        notices(&events, "stop_hook_block_cap").len(),
        1,
        "{events:?}"
    );
    // The session start's message was shown before the turn opened: out of band.
    let mut out_of_band = session.out_of_band().expect("the out-of-band stream");
    let mut early = Vec::new();
    while let Ok(Some(event)) =
        tokio::time::timeout(Duration::from_millis(200), out_of_band.next()).await
    {
        early.push(event);
    }
    let all: Vec<AgentEvent> = early.into_iter().chain(events).collect();
    assert!(
        notices(&all, "hook_system_message")
            .iter()
            .any(|data| data["hook"] == "session_start" && data["message"] == "SESSION-MSG"),
        "{all:?}"
    );
    session.close().await.unwrap();
}

#[tokio::test]
async fn a_blocked_prompt_is_answered_with_a_block_and_told_to_the_host() {
    let (fake, provider, mut spec) = stage(until_closed(
        Transcript::new()
            .capture_hooks()
            .await_stdin_containing("bananas")
            .init("fake-session")
            .emit_hook(
                "UserPromptSubmit",
                "h-ups",
                hook_input("UserPromptSubmit", json!({"prompt": "bananas"})),
                None,
            )
            .result_ok("UserPromptSubmit operation blocked by hook"),
    ));
    let hooks = Arc::new(LifecycleHooks {
        block_prompt: true,
        ..LifecycleHooks::default()
    });
    spec.hooks = Some(hooks.clone());
    let session = open(&provider, spec).await;
    let stream = session.send_turn(TurnInput::text("bananas")).await.unwrap();
    let events = read_turn(stream, |_| async {}).await;
    assert_eq!(
        stdin_line(&fake, "h-ups").await,
        r#"{"response":{"request_id":"h-ups","response":{"decision":"block","reason":"prompts about bananas are blocked"},"subtype":"success"},"type":"control_response"}"#
    );
    let blocked = notices(&events, "prompt_blocked");
    assert_eq!(blocked.len(), 1, "{events:?}");
    assert_eq!(blocked[0]["reason"], "prompts about bananas are blocked");
    session.close().await.unwrap();
}

#[tokio::test]
async fn a_permission_prompt_is_notified_to_the_host_as_claude_code_does() {
    let (_fake, provider, mut spec) = stage(until_closed(
        Transcript::new()
            .await_stdin_containing("run it")
            .init("fake-session")
            .tool_use("toolu_1", "Bash", json!({"command": "ls"}))
            .json(can_use_tool(
                "perm-1",
                "Bash",
                json!({"command": "ls"}),
                Some("toolu_1"),
            ))
            .await_stdin_containing("perm-1")
            .result_ok("done"),
    ));
    let hooks = Arc::new(LifecycleHooks::default());
    spec.hooks = Some(hooks.clone());
    let session = open(&provider, spec).await;
    let stream = session.send_turn(TurnInput::text("run it")).await.unwrap();
    let events = read_turn(stream, |event| {
        let session = Arc::clone(&session);
        async move {
            if let AgentEvent::PermissionAsk { request_id, .. } = event {
                session
                    .answer_permission(&request_id, PermissionDecision::deny())
                    .await
                    .unwrap();
            }
        }
    })
    .await;
    assert_eq!(stop_reason(&events), Some(StopReason::Completed));
    let notified =
        support::poll_until(WAIT, || !hooks.notifications.lock().unwrap().is_empty()).await;
    assert!(notified);
    assert_eq!(
        hooks.notifications.lock().unwrap().as_slice(),
        [NotificationInfo::permission_prompt("Bash")]
    );
    session.close().await.unwrap();
}

/// The CLI forks a background tool right after it prints the call, often before
/// the adapter's first reading of the process table: the process is then no
/// newcomer between the two readings. The claim still attributes it (the one
/// recent descendant no other task owns) and the stop reaches it. Deterministic
/// form of the race: the process is forked before the call is even printed.
#[cfg(unix)]
#[tokio::test]
async fn a_background_process_forked_before_the_first_reading_is_claimed_and_stopped() {
    let dir = tempfile::tempdir().unwrap();
    let pid_file = dir.path().join("bg.pid");
    let script = format!("echo $$ > '{}'; exec sleep 120", pid_file.display());
    let (_fake, provider, spec) = stage(until_closed(
        answer(
            Transcript::new()
                .await_stdin_containing("early fork")
                .init("fake-session")
                .directive(json!({"op": "spawn_child", "program": "sh", "args": ["-c", script]}))
                .json(tool_use(
                    "toolu_bg",
                    "Bash",
                    json!({"command": "sleep 120", "run_in_background": true}),
                ))
                .json(tool_result("toolu_bg", "started", false)),
            "started a task",
        )
        .wait_children_exit(15_000),
    ));
    let session = open(&provider, spec).await;
    let stream = session
        .send_turn(TurnInput::text("early fork"))
        .await
        .unwrap();
    let events = read_turn(stream, |_| async {}).await;
    assert_eq!(stop_reason(&events), Some(StopReason::Completed));
    eventually("the background process wrote its pid", || {
        std::fs::read_to_string(&pid_file).is_ok_and(|text| text.trim().parse::<u32>().is_ok())
    })
    .await;
    let pid: u32 = std::fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let outcome = session
        .cancel_tools(CancelScope::Task {
            id: "toolu_bg".into(),
        })
        .await
        .expect("cancel_tools(task) answers");
    assert_eq!(
        outcome.tools_cancelled, 1,
        "the process of the task was claimed: {outcome:?}"
    );
    assert!(
        outcome
            .diagnostic
            .as_ref()
            .is_some_and(|diagnostic| diagnostic.killed_pids.contains(&pid)),
        "the stop reached the task's process {pid}: {outcome:?}"
    );
    // SAFETY: signal 0 only checks that the process exists.
    let alive = || unsafe { libc::kill(pid as i32, 0) == 0 };
    eventually("the background process is gone after the stop", || !alive()).await;
    session.close().await.unwrap();
}

// ---------------------------------------------------------------------------
// The reasoning effort of a live session (contract v13)
// ---------------------------------------------------------------------------

/// Hooks whose `before_turn` asks the effort and the model set for the turn.
#[derive(Default)]
struct EffortHooks {
    effort: std::sync::Mutex<Option<ReasoningEffort>>,
    model: std::sync::Mutex<Option<String>>,
}

impl EffortHooks {
    fn ask(&self, effort: Option<ReasoningEffort>) {
        *self.effort.lock().unwrap() = effort;
    }
}

#[async_trait::async_trait]
impl nexus_claude::agent::SessionHooks for EffortHooks {
    async fn before_turn(
        &self,
        _ctx: &nexus_claude::agent::TurnContext,
    ) -> nexus_claude::agent::TurnDirective {
        let mut directive = nexus_claude::agent::TurnDirective::none();
        directive.reasoning_effort = *self.effort.lock().unwrap();
        directive.model = self.model.lock().unwrap().take();
        directive
    }
}

/// `turns` plain turns behind the directives of `first`.
fn effort_turns(first: Transcript, turns: usize) -> Transcript {
    let script = (0..turns).fold(first, |script, _| {
        script
            .await_stdin_containing(r#""type":"user""#)
            .result_ok("ok")
    });
    until_closed(script)
}

fn effort_script(effort: Value, turns: usize) -> Transcript {
    let mut directive = effort;
    directive["op"] = json!("effort");
    effort_turns(Transcript::new().directive(directive), turns)
}

/// Plays a turn and gives what it said of its effort: `(kind, data)`.
async fn effort_turn(session: &dyn AgentSession) -> Vec<(String, Value)> {
    let stream = session.send_turn(TurnInput::text("go")).await.unwrap();
    let events = read_turn(stream, |_| async {}).await;
    assert_eq!(stop_reason(&events), Some(StopReason::Completed));
    events
        .into_iter()
        .filter_map(|event| match event {
            AgentEvent::ProviderNotice { kind, data } if kind.starts_with("reasoning_effort") => {
                Some((kind, data))
            },
            _ => None,
        })
        .collect()
}

fn applied(requested: Value, applied: Value) -> (String, Value) {
    (
        "reasoning_effort_applied".to_owned(),
        json!({"provider": "claude_code", "requested": requested, "applied": applied}),
    )
}

fn ignored(effort: Value) -> (String, Value) {
    (
        "reasoning_effort_ignored".to_owned(),
        json!({"provider": "claude_code", "reasoning_effort": effort, "capability": "reasoning_effort"}),
    )
}

/// What the CLI read, in order: the level of each `apply_flag_settings`, `"read"`, `"turn"`,
/// the subtype of any other control request.
fn effort_lines(lines: &[Value]) -> Vec<Value> {
    lines
        .iter()
        .map(|line| match line["request"]["subtype"].as_str() {
            Some("apply_flag_settings") => line["request"]["settings"]["effortLevel"].clone(),
            Some("get_settings") => json!("read"),
            Some(other) => json!(other),
            None => json!("turn"),
        })
        .collect()
}

/// A session value holds over the turns, is written once, before the input, and `None`
/// goes back to the level of the launch, which is not the model's default here.
#[tokio::test]
async fn the_session_effort_is_written_before_the_input_only_when_it_changes_and_undone_to_the_launch_value()
 {
    let (fake, provider, spec) = stage(effort_script(
        json!({"launch": "high", "default": "medium"}),
        5,
    ));
    let session = open(&provider, spec).await;
    assert!(session.capabilities().reasoning_effort);
    assert!(effort_turn(&*session).await.is_empty());
    session
        .set_reasoning_effort(Some(ReasoningEffort::Low))
        .await
        .unwrap();
    assert_eq!(
        effort_turn(&*session).await,
        [applied(json!("low"), json!("low"))]
    );
    assert!(effort_turn(&*session).await.is_empty(), "nothing changed");
    session.set_reasoning_effort(None).await.unwrap();
    assert_eq!(
        effort_turn(&*session).await,
        [applied(Value::Null, json!("high"))]
    );
    assert!(effort_turn(&*session).await.is_empty(), "undone once");
    session.close().await.unwrap();
    assert_eq!(
        effort_lines(&fake.stdin_json()),
        [
            json!("turn"),
            json!("read"),
            Value::Null,
            json!("read"),
            json!("low"),
            json!("read"),
            json!("turn"),
            json!("turn"),
            json!("high"),
            json!("read"),
            json!("turn"),
            json!("turn"),
        ]
    );
}

/// A directive covers its one turn: the next one is back on the session's effort, then,
/// without one, on the launch's.
#[tokio::test]
async fn a_directive_effort_covers_one_turn_and_gives_way_to_the_session_value_then_the_launch_value()
 {
    let hooks = Arc::new(EffortHooks::default());
    let (_fake, provider, mut spec) = stage(effort_script(
        json!({"launch": "xhigh", "default": "high"}),
        4,
    ));
    spec.hooks = Some(hooks.clone());
    let session = open(&provider, spec).await;
    session
        .set_reasoning_effort(Some(ReasoningEffort::Medium))
        .await
        .unwrap();
    hooks.ask(Some(ReasoningEffort::Max));
    assert_eq!(
        effort_turn(&*session).await,
        [applied(json!("max"), json!("max"))]
    );
    hooks.ask(None);
    assert_eq!(
        effort_turn(&*session).await,
        [applied(json!("medium"), json!("medium"))]
    );
    session.set_reasoning_effort(None).await.unwrap();
    hooks.ask(Some(ReasoningEffort::Low));
    assert_eq!(
        effort_turn(&*session).await,
        [applied(json!("low"), json!("low"))]
    );
    hooks.ask(None);
    assert_eq!(
        effort_turn(&*session).await,
        [applied(Value::Null, json!("xhigh"))]
    );
    session.close().await.unwrap();
}

/// The level said is the one read back: `xhigh` on a model that stops at `high`.
#[tokio::test]
async fn a_level_above_the_model_is_said_at_the_level_read_back() {
    let (_fake, provider, spec) = stage(effort_script(
        json!({"levels": ["low", "medium", "high"]}),
        1,
    ));
    let session = open(&provider, spec).await;
    session
        .set_reasoning_effort(Some(ReasoningEffort::Xhigh))
        .await
        .unwrap();
    assert_eq!(
        effort_turn(&*session).await,
        [applied(json!("xhigh"), json!("high"))]
    );
    session.close().await.unwrap();
}

/// A CLI too old to know the request, and a model without effort: said ignored, the turn
/// runs.
#[tokio::test]
async fn an_effort_the_cli_or_the_model_does_not_take_is_said_ignored_and_the_turn_runs() {
    for effort in [json!({"mode": "error"}), json!({"levels": []})] {
        let (_fake, provider, mut spec) = stage(effort_script(effort, 1));
        let hooks = Arc::new(EffortHooks::default());
        hooks.ask(Some(ReasoningEffort::High));
        spec.hooks = Some(hooks);
        let session = open(&provider, spec).await;
        assert_eq!(effort_turn(&*session).await, [ignored(json!("high"))]);
        session.close().await.unwrap();
    }
}

/// A CLI that never answers costs a bounded wait, once; the turn runs.
#[tokio::test]
async fn a_cli_that_never_answers_delays_the_turn_by_a_bounded_wait_and_less_the_next_time() {
    let (_fake, provider, spec) = stage(effort_script(json!({"mode": "silent"}), 2));
    let session = open(&provider, spec).await;
    session
        .set_reasoning_effort(Some(ReasoningEffort::High))
        .await
        .unwrap();
    let started = std::time::Instant::now();
    assert_eq!(effort_turn(&*session).await, [ignored(json!("high"))]);
    assert!(started.elapsed() < Duration::from_secs(5), "bounded");
    let again = std::time::Instant::now();
    assert_eq!(effort_turn(&*session).await, [ignored(json!("high"))]);
    assert!(again.elapsed() < Duration::from_millis(1_800), "shorter");
    session.close().await.unwrap();
}

#[tokio::test]
async fn effort_never_overwrites_an_unreadable_launch_setting() {
    let (fake, provider, spec) = stage(effort_script(json!({"mode": "error"}), 1));
    let session = open(&provider, spec).await;
    session
        .set_reasoning_effort(Some(ReasoningEffort::High))
        .await
        .unwrap();
    assert_eq!(effort_turn(&*session).await, [ignored(json!("high"))]);
    session.close().await.unwrap();
    assert_eq!(
        effort_lines(&fake.stdin_json()),
        [json!("read"), json!("turn")]
    );
}

#[tokio::test]
async fn interrupt_during_effort_never_sends_the_stopped_prompt() {
    let (fake, provider, spec) = stage(effort_script(json!({"mode": "silent"}), 2));
    let session = open(&provider, spec).await;
    session
        .set_reasoning_effort(Some(ReasoningEffort::High))
        .await
        .unwrap();
    let mut sending = session.send_turn(TurnInput::text("must not leave"));
    tokio::select! {
        _ = stdin_line(&fake, "get_settings") => {},
        _ = &mut sending => panic!("turn dispatched before the effort probe"),
    }
    assert!(
        session
            .interrupt(InterruptScope::TurnOnly)
            .await
            .unwrap()
            .turn_interrupted
    );
    let events = read_turn(sending.await.unwrap(), |_| async {}).await;
    assert_eq!(stop_reason(&events), Some(StopReason::Interrupted));
    session.set_reasoning_effort(None).await.unwrap();
    effort_turn(&*session).await;
    assert!(
        !fake
            .stdin_lines()
            .iter()
            .any(|line| line.contains("must not leave") || line.contains(INTERRUPT_MARK))
    );
    session.close().await.unwrap();
}

#[tokio::test]
async fn dropping_a_send_during_effort_releases_its_reservation_and_restores_the_launch() {
    let (fake, provider, mut spec) = stage(effort_script(json!({"mode": "silent"}), 1));
    // With --effort the launch is known, so the first read follows a real write.
    spec.extensions.insert(
        "claude_code".to_owned(),
        json!({"extra_args":{"effort":"low"}}),
    );
    let session = open(&provider, spec).await;
    session
        .set_reasoning_effort(Some(ReasoningEffort::High))
        .await
        .unwrap();
    let mut sending = session.send_turn(TurnInput::text("dropped"));
    tokio::select! {
        _ = stdin_line(&fake, "get_settings") => {},
        _ = &mut sending => panic!("turn dispatched before the effort probe"),
    }
    drop(sending);
    session.set_reasoning_effort(None).await.unwrap();
    effort_turn(&*session).await;
    assert_eq!(
        effort_lines(&fake.stdin_json()),
        [
            json!("high"),
            json!("read"),
            json!("low"),
            json!("read"),
            json!("turn")
        ]
    );
    assert!(
        !fake
            .stdin_lines()
            .iter()
            .any(|line| line.contains("dropped"))
    );
    session.close().await.unwrap();
}

#[tokio::test]
async fn omitted_effort_restores_launch_on_a_switch_then_resumes_the_sticky_level() {
    struct Switch;
    #[async_trait::async_trait]
    impl SessionHooks for Switch {
        async fn before_turn(
            &self,
            ctx: &nexus_claude::agent::TurnContext,
        ) -> nexus_claude::agent::TurnDirective {
            use nexus_claude::agent::TurnDirective;
            match ctx.turn_index {
                1 => serde_json::from_value(json!({"model":"plain","omit_reasoning_effort":true}))
                    .unwrap(),
                2 => TurnDirective::model("fake-claude"),
                _ => TurnDirective::none(),
            }
        }
    }
    let (fake, provider, mut spec) =
        stage(effort_script(json!({"launch":"low","default":"medium"}), 3));
    spec.hooks = Some(Arc::new(Switch));
    let session = open(&provider, spec).await;
    session
        .set_reasoning_effort(Some(ReasoningEffort::High))
        .await
        .unwrap();
    let high = applied(json!("high"), json!("high"));
    assert_eq!(
        effort_turn(&*session).await.as_slice(),
        std::slice::from_ref(&high)
    );
    assert_eq!(effort_turn(&*session).await, [ignored(json!("high"))]);
    assert_eq!(effort_turn(&*session).await, [high]);
    session.close().await.unwrap();
    let lines = effort_lines(&fake.stdin_json());
    assert_eq!(
        &lines[lines.len() - 8..],
        [
            json!("set_model"),
            json!("low"),
            json!("read"),
            json!("turn"),
            json!("set_model"),
            json!("high"),
            json!("read"),
            json!("turn"),
        ]
    );
}

#[tokio::test]
async fn omitted_effort_on_the_first_turn_says_ignored_without_writing() {
    struct Plain;
    #[async_trait::async_trait]
    impl SessionHooks for Plain {
        async fn before_turn(
            &self,
            _: &nexus_claude::agent::TurnContext,
        ) -> nexus_claude::agent::TurnDirective {
            serde_json::from_value(json!({"model":"plain","omit_reasoning_effort":true})).unwrap()
        }
    }
    let (fake, provider, mut spec) = stage(effort_script(json!({}), 1));
    spec.hooks = Some(Arc::new(Plain));
    let session = open(&provider, spec).await;
    session
        .set_reasoning_effort(Some(ReasoningEffort::High))
        .await
        .unwrap();
    assert_eq!(effort_turn(&*session).await, [ignored(json!("high"))]);
    session.close().await.unwrap();
    assert_eq!(
        effort_lines(&fake.stdin_json()),
        [json!("initialize"), json!("set_model"), json!("turn")]
    );
}

/// A directive that names a model and an effort: the model is written first, so the effort
/// is read on the model that runs the turn.
#[tokio::test]
async fn an_effort_is_written_after_the_model_of_the_same_directive() {
    let (fake, provider, mut spec) = stage(effort_script(json!({}), 1));
    let hooks = Arc::new(EffortHooks::default());
    hooks.ask(Some(ReasoningEffort::Low));
    *hooks.model.lock().unwrap() = Some("other".to_owned());
    spec.hooks = Some(hooks);
    let session = open(&provider, spec).await;
    assert_eq!(effort_turn(&*session).await.len(), 1);
    session.close().await.unwrap();
    let lines = effort_lines(&fake.stdin_json());
    assert_eq!(
        lines[..3],
        [json!("initialize"), json!("set_model"), json!("read")],
        "{lines:?}"
    );
    assert_eq!(lines.last(), Some(&json!("turn")));
}

/// A host that asks no effort writes the bytes of contract v12, with or without hooks:
/// the hook registration, then each input, and nothing else.
#[tokio::test]
async fn a_host_that_asks_no_effort_writes_the_same_bytes_as_before() {
    const INPUT: &str = r#"{"type":"user","message":{"content":"go","role":"user"},"parent_tool_use_id":null,"session_id":"default"}"#;
    for hooked in [false, true] {
        let (fake, provider, mut spec) = stage(effort_script(json!({}), 2));
        if hooked {
            spec.hooks = Some(Arc::new(EffortHooks::default()));
        }
        let session = open(&provider, spec).await;
        for _ in 0..2 {
            assert!(effort_turn(&*session).await.is_empty());
        }
        session.close().await.unwrap();
        let mut lines = fake.stdin_lines();
        if hooked {
            assert!(lines.remove(0).contains(r#""subtype":"initialize""#));
        }
        assert_eq!(lines, [INPUT, INPUT], "hooks: {hooked}");
    }
}

/// `initialize` lists the efforts of each model: the configured catalogue is completed with
/// them, « none » and « unknown » apart, and a model without effort loses the capability.
#[tokio::test]
async fn the_models_of_initialize_complete_the_catalogue_and_the_capability() {
    let models = json!([
        {"value": "opus", "resolvedModel": "claude-opus-4-6", "supportsEffort": true,
         "supportedEffortLevels": ["low", "medium", "high", "max"]},
        {"value": "claude-haiku-4-5", "resolvedModel": "claude-haiku-4-5"},
    ]);
    let script = Transcript::new()
        .directive(json!({"op": "capture_hooks", "models": models}))
        .await_stdin_containing("go")
        .result_ok("ok");
    let fake = until_closed(script).build();
    let mut config = config(Some(&fake));
    config.models = ["claude-opus-4-6[1m]", "claude-haiku-4-5", "unlisted"]
        .map(ModelInfo::new)
        .to_vec();
    let provider = ClaudeCodeProvider::new(config);
    let mut spec = SessionSpec::new(fake.dir());
    spec.env.set = fake.options().env.into_iter().collect();
    spec.hooks = Some(Arc::new(EffortHooks::default()));
    let before = provider.catalog().await.unwrap();
    assert!(before.iter().all(|model| model.supported_efforts.is_none()));
    let session = provider.open(spec).await.unwrap();
    assert!(effort_turn(&*session).await.is_empty());
    let efforts: Vec<_> = provider
        .catalog()
        .await
        .unwrap()
        .into_iter()
        .map(|model| model.supported_efforts)
        .collect();
    use ReasoningEffort::{High, Low, Max, Medium};
    assert_eq!(
        efforts,
        [Some(vec![Low, Medium, High, Max]), Some(vec![]), None]
    );
    assert!(
        provider
            .capabilities(Some("claude-opus-4-6"))
            .reasoning_effort
    );
    assert!(
        !provider
            .capabilities(Some("claude-haiku-4-5"))
            .reasoning_effort
    );
    assert!(provider.capabilities(Some("unlisted")).reasoning_effort);
    assert_eq!(provider.cli_models().len(), 3);
    session.close().await.unwrap();
}
