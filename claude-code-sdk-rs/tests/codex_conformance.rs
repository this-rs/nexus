//! The Codex adapter (`providers::codex`) against the conformance suite of the
//! agent contract, and the tests of what is specific to it.
//!
//! **What this proves and what it does not.** `CodexProvider` launches
//! `fake_codex`, a fake executable replaying a JSONL transcript (one per scenario)
//! written from the README of `codex app-server` at `rust-v0.130.0`. Nothing here
//! talked to a real `codex app-server`: the installed `codex` is 0.38.0, which has
//! no such subcommand. A pass says the adapter implements the protocol *as the
//! documentation describes it*, and the contract on top of it.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use nexus_claude::agent::{
    AgentEvent, AgentProvider, AgentSession, CancelScope, CostBasis, CredentialRef,
    CredentialResolver, EventStream, HealthStatus, HookReply, InterruptScope, McpServerSpec,
    ModelPrice, NotificationInfo, PermissionDecision, PermissionScope, PolicyMode, PromptInfo,
    ProviderError, ProviderKind, QuestionAnswer, ReasoningEffort, ResumeToken, Secret,
    SessionHooks, SessionSpec, SessionStartInfo, StopReason, SubagentSupport, ToolPolicy,
    TurnInput,
};
use nexus_claude::providers::codex::wire;
use nexus_claude::providers::codex::{
    CodexConfig, CodexProvider, MIN_APP_SERVER_VERSION, MIN_NATIVE_SUBAGENT_CONTROL_VERSION,
};
use nexus_claude::testkit::conformance::{
    ConformanceTarget, Prepared, Scenario, ScenarioOutcome, run_all,
};
use serde_json::{Value, json};
use tempfile::TempDir;

const FAKE: &str = env!("CARGO_BIN_EXE_fake_codex");
const MODEL: &str = "gpt-fake";
/// A key-shaped value that must never leave the one variable it was given in.
const CANARY: &str = "sk-canary-Zq81mLpWx39vNbR2kT";

fn sessions_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/transcripts/codex")
        .join(MIN_APP_SERVER_VERSION)
        .join("sessions")
}

fn transcript(name: &str) -> PathBuf {
    sessions_dir().join(format!("{name}.jsonl"))
}

fn price() -> ModelPrice {
    ModelPrice {
        input_per_mtok: 1.0,
        output_per_mtok: 2.0,
        cache_read_per_mtok: Some(0.5),
        cache_write_per_mtok: None,
    }
}

fn config(home: &Path) -> CodexConfig {
    let mut config = CodexConfig::new("codex-test");
    config.program = PathBuf::from(FAKE);
    config.codex_home = home.to_path_buf();
    config.default_model = Some(MODEL.to_owned());
    config.cost_basis = CostBasis::Priced;
    config.prices = nexus_claude::model::PriceTable::new().with(MODEL, price());
    config
}

/// One staged session: a spec for `fake_codex` playing `transcript`, and where it
/// records what it saw.
struct Staging {
    _cwd: TempDir,
    home: TempDir,
    record: PathBuf,
}

impl Staging {
    fn new() -> Self {
        let cwd = tempfile::tempdir().expect("a temp dir");
        let home = tempfile::tempdir().expect("a temp dir");
        let record = cwd.path().join("record.jsonl");
        Self {
            _cwd: cwd,
            home,
            record,
        }
    }

    fn home(&self) -> PathBuf {
        self.home.path().join("codex-home")
    }

    fn spec(&self, name: &str) -> SessionSpec {
        let mut spec = SessionSpec::new(self._cwd.path());
        spec.model = Some(MODEL.to_owned());
        spec.env.set.insert(
            "FAKE_CODEX_TRANSCRIPT".to_owned(),
            transcript(name).display().to_string(),
        );
        spec.env.set.insert(
            "FAKE_CODEX_RECORD".to_owned(),
            self.record.display().to_string(),
        );
        spec
    }

    fn provider(&self) -> CodexProvider {
        CodexProvider::new(config(&self.home()))
    }

    /// Every line the fake recorded, parsed.
    fn recorded(&self) -> Vec<Value> {
        std::fs::read_to_string(&self.record)
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect()
    }

    fn requests(&self, method: &str) -> Vec<Value> {
        self.recorded()
            .into_iter()
            .filter(|entry| entry["kind"] == "in" && entry["method"] == method)
            .collect()
    }

    fn start(&self) -> Value {
        self.recorded()
            .into_iter()
            .find(|entry| entry["kind"] == "start")
            .expect("the fake recorded its start")
    }

    /// The raw answers the fake received to its server requests.
    fn responses(&self) -> Vec<String> {
        self.recorded()
            .into_iter()
            .filter(|entry| entry["kind"] == "response")
            .map(|entry| entry["raw"].as_str().unwrap_or_default().to_owned())
            .collect()
    }
}

async fn open(staging: &Staging, name: &str) -> Arc<dyn AgentSession> {
    staging
        .provider()
        .open(staging.spec(name))
        .await
        .expect("the session opens")
}

async fn collect(mut stream: EventStream) -> Vec<AgentEvent> {
    let mut events = Vec::new();
    while let Some(event) = tokio::time::timeout(Duration::from_secs(10), stream.next())
        .await
        .expect("the turn stream makes progress")
    {
        events.push(event);
    }
    events
}

async fn turn(session: &dyn AgentSession) -> Vec<AgentEvent> {
    collect(
        session
            .send_turn(TurnInput::text("go"))
            .await
            .expect("send_turn"),
    )
    .await
}

fn done(events: &[AgentEvent]) -> &AgentEvent {
    events
        .last()
        .filter(|event| event.is_terminal())
        .expect("a terminal event")
}

/// Waits (bounded) for the stream's next event matching `wanted`.
async fn next_matching(
    stream: &mut EventStream,
    wanted: impl Fn(&AgentEvent) -> bool,
) -> AgentEvent {
    loop {
        let event = tokio::time::timeout(Duration::from_secs(10), stream.next())
            .await
            .expect("an event in time")
            .expect("the stream is open");
        if wanted(&event) {
            return event;
        }
    }
}

// ---------------------------------------------------------------------------
// The conformance suite
// ---------------------------------------------------------------------------

fn transcript_of(scenario: Scenario) -> &'static str {
    match scenario {
        Scenario::Raisonnement => "raisonnement",
        Scenario::AppelOutilResultat => "appel_outil_resultat",
        Scenario::OutilsParalleles => "outils_paralleles",
        Scenario::PermissionAccordee => "permission_accordee",
        Scenario::PermissionRefusee => "permission_refusee",
        Scenario::PermissionHorsTour => "permission_hors_tour",
        Scenario::InterruptionEnFlux => "interruption_en_flux",
        Scenario::InterruptionOutil => "interruption_outil",
        Scenario::Reprise => "reprise",
        Scenario::Compaction => "compaction",
        Scenario::SousAgent => "sous_agent",
        Scenario::TourConcurrent => "tour_concurrent",
        Scenario::ErreurRetryable => "erreur_retryable",
        Scenario::ProcessusMort => "processus_mort",
        Scenario::FermetureIdempotente => "fermeture_idempotente",
        // A plain turn: the text turns, and the fallbacks of absent capabilities.
        _ => "plain",
    }
}

struct CodexTarget {
    base: Arc<CodexProvider>,
    _home: TempDir,
    stagings: Mutex<Vec<Staging>>,
}

impl CodexTarget {
    fn new() -> Self {
        let home = tempfile::tempdir().expect("a temp dir");
        Self {
            base: Arc::new(CodexProvider::new(config(&home.path().join("codex-home")))),
            _home: home,
            stagings: Mutex::new(Vec::new()),
        }
    }

    /// What every `fake_codex` of the run recorded.
    fn records(&self) -> Vec<Value> {
        self.stagings
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .flat_map(Staging::recorded)
            .collect()
    }
}

#[async_trait]
impl ConformanceTarget for CodexTarget {
    fn name(&self) -> &str {
        "codex (CodexProvider on fake_codex, JSONL transcripts from the app-server README)"
    }

    fn provider(&self) -> Arc<dyn AgentProvider> {
        self.base.clone()
    }

    async fn prepare(&self, scenario: Scenario) -> Option<Prepared> {
        let staging = Staging::new();
        let mut spec = staging.spec(transcript_of(scenario));
        // The suite opens and asks nothing else of the spec.
        spec.deltas = true;
        let provider: Arc<dyn AgentProvider> = Arc::new(staging.provider());
        let mut prepared = Prepared::new(provider, spec);
        if scenario == Scenario::Reprise {
            prepared.resume = Some(ResumeToken::new(
                ProviderKind::Codex,
                1,
                json!({ "thread_id": "thr_prev" }),
            ));
        }
        let record_home = staging.home();
        self.stagings
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(staging);
        prepared.guard = Some(Box::new(record_home));
        Some(prepared)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_codex_adapter_passes_the_conformance_suite() {
    let target = CodexTarget::new();
    let report = run_all(&target).await;
    eprintln!("{}", report.summary());
    report.assert_conformant();

    // What Codex does not have is proven through its written fallback (§5).
    for absent in [
        Scenario::QuestionUtilisateur,
        Scenario::AnnulationTourPreserve,
        Scenario::AnnulationTache,
        Scenario::MessageImages,
    ] {
        assert_eq!(
            report.outcome(absent),
            Some(&ScenarioOutcome::FallbackVerified),
            "{absent} must verify its fallback\n{}",
            report.summary()
        );
    }
    // What it has is played, not skipped.
    for present in [
        Scenario::TourTexteSimple,
        Scenario::FluxDeltas,
        Scenario::Raisonnement,
        Scenario::AppelOutilResultat,
        Scenario::OutilsParalleles,
        Scenario::PermissionAccordee,
        Scenario::PermissionRefusee,
        Scenario::PermissionHorsTour,
        Scenario::InterruptionEnFlux,
        Scenario::InterruptionOutil,
        Scenario::ChangementModele,
        Scenario::ChangementPolitique,
        Scenario::Reprise,
        Scenario::SousAgent,
        Scenario::Compaction,
        Scenario::HorsTour,
        Scenario::TourConcurrent,
        Scenario::ErreurRetryable,
        Scenario::FinUsageCout,
        Scenario::ProcessusMort,
        Scenario::FermetureIdempotente,
    ] {
        assert_eq!(
            report.outcome(present),
            Some(&ScenarioOutcome::Passed),
            "{present} must pass for real\n{}",
            report.summary()
        );
    }
    let caps = &report.capabilities;
    assert!(caps.resume && caps.interactive_permissions && caps.set_model_live);
    assert!(!caps.tool_cancel && !caps.images && !caps.native_question && !caps.background_tasks);
    assert_eq!(caps.cost, CostBasis::Priced);
    assert_eq!(caps.subagents, SubagentSupport::SeparateThread);
    assert_eq!(caps.context_window, None, "no window is invented");

    // Every request the adapter wrote during the run is one the versioned schema
    // describes, and none carried a canary or a credential-shaped value.
    let mut checked = 0;
    for entry in target.records() {
        if entry["kind"] != "in" || entry["has_id"] != true {
            continue;
        }
        let method = entry["method"].as_str().unwrap_or_default();
        let kind = format!("{method}.params");
        if let Err(reason) = wire::validate_kind(&kind, &entry["params"]) {
            panic!("the adapter wrote a `{method}` the schema refuses: {reason}\n{entry}");
        }
        checked += 1;
    }
    assert!(checked >= 40, "only {checked} requests were checked");
}

// ---------------------------------------------------------------------------
// health()
// ---------------------------------------------------------------------------

fn health_provider(version: &str, home: &Path) -> CodexProvider {
    health_provider_playing(version, home, "health_probe")
}

/// `health()` now starts a throwaway `app-server` (CODEX-163): the instance's
/// explicit variables reach it, so the transcript it plays is set there.
fn health_provider_playing(version: &str, home: &Path, probe: &str) -> CodexProvider {
    let mut config = config(home);
    config
        .env_set
        .insert("FAKE_CODEX_VERSION".to_owned(), version.to_owned());
    config.env_set.insert(
        "FAKE_CODEX_TRANSCRIPT".to_owned(),
        transcript(probe).display().to_string(),
    );
    CodexProvider::new(config)
}

/// CODEX-163: a `codex` whose `--version` is recent enough and which has a login, but
/// whose `app-server` does not answer the handshake, was shown HEALTHY (health read
/// only the version and `auth.json`) while every `open` failed. The probe makes it
/// unavailable, typed, with the version and the reason.
#[tokio::test]
async fn a_codex_whose_app_server_does_not_answer_the_handshake_is_not_healthy() {
    let home = tempfile::tempdir().unwrap();
    std::fs::write(home.path().join("auth.json"), "{}").unwrap();
    let health = health_provider_playing("0.162.1", home.path(), "health_probe_dead")
        .health()
        .await;
    assert_eq!(health.status, HealthStatus::Unavailable, "{health:?}");
    assert!(
        matches!(health.error, Some(ProviderError::ProcessExited { .. })),
        "{health:?}"
    );
    assert_eq!(health.version.as_deref(), Some("0.162.1"));
    let detail = health.detail.expect("a typed explanation");
    assert!(detail.contains("initialize"), "{detail}");
}

/// The probe is `initialize` only: no `initialized`, no thread (so no model call),
/// no API key in its environment, and the process is gone afterwards.
#[tokio::test]
async fn the_health_probe_sends_initialize_only_and_no_credential() {
    let home = tempfile::tempdir().unwrap();
    std::fs::write(home.path().join("auth.json"), "{}").unwrap();
    let record = home.path().join("probe-record.jsonl");
    let mut config = config(home.path());
    config
        .env_set
        .insert("FAKE_CODEX_VERSION".to_owned(), "0.162.1".to_owned());
    config.env_set.insert(
        "FAKE_CODEX_TRANSCRIPT".to_owned(),
        transcript("health_probe").display().to_string(),
    );
    config
        .env_set
        .insert("FAKE_CODEX_RECORD".to_owned(), record.display().to_string());
    let health = CodexProvider::new(config).health().await;
    assert_eq!(health.status, HealthStatus::Ok, "{health:?}");
    let text = std::fs::read_to_string(&record).expect("the probe ran the fake");
    let lines: Vec<Value> = text
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let start = lines
        .iter()
        .find(|line| line["kind"] == "start")
        .unwrap_or_else(|| panic!("no start in {text}"));
    assert!(start["api_key_len"].is_null(), "{start}");
    let methods: Vec<&str> = lines
        .iter()
        .filter(|line| line["kind"] == "in")
        .filter_map(|line| line["method"].as_str())
        .collect();
    assert_eq!(methods, ["initialize"], "{text}");
}

#[tokio::test]
async fn a_codex_older_than_the_minimum_is_refused_by_health() {
    let home = tempfile::tempdir().unwrap();
    // The version that was actually installed where this was written.
    let health = health_provider("0.38.0", home.path()).health().await;
    assert_eq!(health.status, HealthStatus::Unavailable);
    assert_eq!(health.version.as_deref(), Some("0.38.0"));
    assert_eq!(health.error, Some(ProviderError::unsupported("app_server")));
    let detail = health.detail.expect("a typed explanation");
    assert!(detail.contains(MIN_APP_SERVER_VERSION) && detail.contains("update codex"));
    // Just below the minimum is still too old; the minimum itself is not.
    let health = health_provider("0.129.9", home.path()).health().await;
    assert_eq!(health.error, Some(ProviderError::unsupported("app_server")));
    std::fs::write(home.path().join("auth.json"), "{}").unwrap();
    let health = health_provider(MIN_APP_SERVER_VERSION, home.path())
        .health()
        .await;
    assert_eq!(health.status, HealthStatus::Ok, "{health:?}");
    assert_eq!(health.version.as_deref(), Some(MIN_APP_SERVER_VERSION));
}

#[tokio::test]
async fn a_missing_binary_is_cli_not_found() {
    let home = tempfile::tempdir().unwrap();
    let mut config = config(home.path());
    config.program = PathBuf::from("/nonexistent/dir/codex-that-does-not-exist");
    let provider = CodexProvider::new(config);
    let health = provider.health().await;
    assert_eq!(health.status, HealthStatus::Unavailable);
    assert!(
        matches!(health.error, Some(ProviderError::CliNotFound { .. })),
        "{health:?}"
    );
    let error = provider
        .open(SessionSpec::new(home.path()))
        .await
        .err()
        .expect("open fails too");
    assert!(
        matches!(error, ProviderError::CliNotFound { .. }),
        "{error:?}"
    );
}

#[tokio::test]
async fn nobody_logged_in_is_auth_required_with_the_command_to_run_and_nothing_is_run() {
    let home = tempfile::tempdir().unwrap();
    let codex_home = home.path().join("codex-home");
    let mut config = config(&codex_home);
    config.env_set.insert(
        "FAKE_CODEX_VERSION".to_owned(),
        MIN_APP_SERVER_VERSION.to_owned(),
    );
    let health = CodexProvider::new(config).health().await;
    assert_eq!(health.status, HealthStatus::Unavailable);
    let Some(ProviderError::AuthRequired {
        login_hint: Some(hint),
    }) = &health.error
    else {
        panic!("expected auth_required with a hint: {health:?}");
    };
    assert!(hint.contains("codex login"), "{hint}");
    assert!(
        hint.contains(&codex_home.display().to_string()),
        "the login targets this instance's home: {hint}"
    );
    assert_eq!(health.login_hint.as_deref(), Some(hint.as_str()));
    // `health` neither logs in nor creates the home.
    assert!(!codex_home.exists());
}

/// No `auth.json` in the home, but `codex login status` says logged in (a login
/// kept elsewhere, or a token the file test cannot judge): the login counts.
#[tokio::test]
async fn a_login_reported_by_codex_login_status_counts_without_an_auth_json() {
    let home = tempfile::tempdir().unwrap();
    let mut config = config(home.path());
    config
        .env_set
        .insert("FAKE_CODEX_VERSION".to_owned(), "0.162.1".to_owned());
    config
        .env_set
        .insert("FAKE_CODEX_LOGGED_IN".to_owned(), "1".to_owned());
    config.env_set.insert(
        "FAKE_CODEX_TRANSCRIPT".to_owned(),
        transcript("health_probe").display().to_string(),
    );
    assert!(!home.path().join("auth.json").exists());
    let health = CodexProvider::new(config).health().await;
    assert_eq!(health.status, HealthStatus::Ok, "{health:?}");
}

// ---------------------------------------------------------------------------
// CODEX_HOME
// ---------------------------------------------------------------------------

#[cfg(unix)]
fn mode_of(path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
}

#[cfg(unix)]
#[tokio::test]
async fn codex_home_is_created_private_and_is_one_per_instance() {
    let root = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let mut homes = Vec::new();
    for instance in ["codex-a", "codex-b"] {
        let home = root.path().join(instance).join("home");
        let mut config = config(&home);
        config.instance_id = instance.to_owned();
        let provider = CodexProvider::new(config);
        let record = root.path().join(format!("{instance}.jsonl"));
        let mut spec = SessionSpec::new(cwd.path());
        spec.env.set.insert(
            "FAKE_CODEX_TRANSCRIPT".into(),
            transcript("plain").display().to_string(),
        );
        spec.env
            .set
            .insert("FAKE_CODEX_RECORD".into(), record.display().to_string());
        let session = provider.open(spec).await.expect("opens");
        assert_eq!(mode_of(&home), 0o700, "{} is private", home.display());
        let start: Value = std::fs::read_to_string(&record)
            .unwrap()
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .find(|entry| entry["kind"] == "start")
            .unwrap();
        assert_eq!(
            start["codex_home"],
            home.display().to_string(),
            "the process runs with this CODEX_HOME"
        );
        homes.push(home);
        session.close().await.unwrap();
    }
    assert_ne!(homes[0], homes[1]);
    // Two sessions of one instance share the home; a wider existing one is tightened.
    let shared = root.path().join("shared");
    std::fs::create_dir(&shared).unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let provider = CodexProvider::new(config(&shared));
    let mut spec = SessionSpec::new(cwd.path());
    spec.env.set.insert(
        "FAKE_CODEX_TRANSCRIPT".into(),
        transcript("plain").display().to_string(),
    );
    provider
        .open(spec)
        .await
        .expect("opens")
        .close()
        .await
        .unwrap();
    assert_eq!(mode_of(&shared), 0o700);
    assert_ne!(
        nexus_claude::providers::codex::default_codex_home("one"),
        nexus_claude::providers::codex::default_codex_home("two")
    );
}

#[tokio::test]
async fn the_session_cannot_override_the_instances_home_or_key() {
    let staging = Staging::new();
    for name in ["CODEX_HOME", "CODEX_API_KEY"] {
        let mut spec = staging.spec("plain");
        spec.env
            .set
            .insert(name.to_owned(), "/elsewhere".to_owned());
        let error = staging.provider().open(spec).await.err().expect("refused");
        assert_eq!(error.kind(), "invalid_request", "{name}");
    }
    assert!(staging.recorded().is_empty(), "nothing was started");
}

// ---------------------------------------------------------------------------
// Secrets and environment
// ---------------------------------------------------------------------------

struct CanaryVault;

struct CountCredentialReads(Arc<AtomicU32>);

#[async_trait]
impl CredentialResolver for CountCredentialReads {
    async fn resolve(
        &self,
        _instance: &str,
        _reference: &CredentialRef,
    ) -> Result<Option<Secret>, ProviderError> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Err(ProviderError::protocol("unexpected credential resolution"))
    }
}

fn codex_controls(spec: &mut SessionSpec, controls: Value) {
    spec.extensions.insert("codex".to_owned(), controls);
}

#[tokio::test]
async fn native_subagent_control_reaches_open_and_resume_without_changing_mcp() {
    for resuming in [false, true] {
        let staging = Staging::new();
        let mut cfg = config(&staging.home());
        cfg.env_set.insert(
            "FAKE_CODEX_VERSION".to_owned(),
            MIN_NATIVE_SUBAGENT_CONTROL_VERSION.to_owned(),
        );
        cfg.credential = CredentialRef::Vault("codex-key".to_owned());
        let provider = CodexProvider::with_resolver(cfg, Arc::new(CanaryVault));
        let mut spec = staging.spec(if resuming { "reprise" } else { "plain" });
        codex_controls(&mut spec, json!({"disable_native_subagents": true}));
        spec.env
            .set
            .insert("FAKE_CODEX_CANARY".into(), CANARY.into());
        spec.mcp_servers.insert(
            "keep".into(),
            McpServerSpec::Stdio {
                command: "fake-mcp".into(),
                args: vec!["--stdio".into()],
                env: BTreeMap::from([
                    ("PATH".into(), "/isolated/mcp/bin".into()),
                    ("NEXUS_TEST_MCP_TOKEN".into(), "fixture-mcp-value".into()),
                ]),
            },
        );
        let session = if resuming {
            provider
                .resume(
                    spec,
                    ResumeToken::new(ProviderKind::Codex, 1, json!({"thread_id":"thr_prev"})),
                )
                .await
        } else {
            provider.open(spec).await
        }
        .expect("a qualified CLI opens with host controls");
        let events = turn(&*session).await;
        session.close().await.unwrap();
        let start = staging.start();
        let argv = start["argv"].as_array().unwrap();
        for expected in [
            "agents.enabled=false",
            "features.multi_agent_v2.disable_native_tools=true",
        ] {
            assert_eq!(
                argv.iter()
                    .filter(|arg| arg.as_str() == Some(expected))
                    .count(),
                1,
                "the measured override is passed exactly once"
            );
        }
        let argv_text = argv
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(argv_text.contains("mcp_servers.keep.command="));
        assert!(!argv_text.contains(CANARY));
        assert!(!argv_text.contains("fixture-mcp-value"));
        assert!(!argv_text.contains("/isolated/mcp/bin"));
        assert_eq!(start["canary_in_argv"], false);
        let method = if resuming {
            "thread/resume"
        } else {
            "thread/start"
        };
        assert_eq!(
            staging.requests(method)[0]["params"]["config"]["mcp_servers.keep.env.PATH"],
            "/isolated/mcp/bin",
            "the server-scoped PATH still travels on stdin"
        );
        assert!(!format!("{events:?}").contains(CANARY));
        assert!(
            !staging
                .recorded()
                .iter()
                .any(|entry| entry["canary"] == true)
        );
    }
}

#[tokio::test]
async fn absent_or_false_session_controls_leave_old_codex_launches_unchanged() {
    for controls in [
        None,
        Some(json!({"disable_native_subagents":false,"read_only":false})),
    ] {
        let staging = Staging::new();
        let mut spec = staging.spec("plain");
        if let Some(controls) = controls {
            codex_controls(&mut spec, controls);
        }
        // fake_codex's default is the old general floor, not the takeover floor.
        let session = staging.provider().open(spec).await.unwrap();
        turn(&*session).await;
        session.close().await.unwrap();
        let argv = staging.start()["argv"].to_string();
        assert!(!argv.contains("agents.enabled"));
        assert!(!argv.contains("disable_native_tools"));
        assert_eq!(
            staging.requests("thread/start")[0]["params"]["sandbox"],
            "workspace-write"
        );
    }
}

#[tokio::test]
async fn malformed_codex_controls_refuse_before_process_or_credential_access() {
    for controls in [
        json!(CANARY),
        json!({"disable_native_subagents":CANARY}),
        json!({"disable_native_subagents":null}),
        json!({"read_only":1}),
        json!({"read_only":CANARY}),
        // A misspelt key must not open a session with the control silently OFF.
        json!({"readonly":true}),
        json!({"readOnly":true}),
        json!({"read_only":true,"disable_native_subagent":true}),
    ] {
        let staging = Staging::new();
        let reads = Arc::new(AtomicU32::new(0));
        let mut cfg = config(&staging.home());
        cfg.program = PathBuf::from("/nonexistent/codex-must-not-start");
        cfg.credential = CredentialRef::Vault("codex-key".into());
        let provider =
            CodexProvider::with_resolver(cfg, Arc::new(CountCredentialReads(reads.clone())));
        let mut spec = staging.spec("plain");
        codex_controls(&mut spec, controls);
        for resuming in [false, true] {
            let result = if resuming {
                provider
                    .resume(
                        spec.clone(),
                        ResumeToken::new(ProviderKind::Codex, 1, json!({"thread_id":"t"})),
                    )
                    .await
            } else {
                provider.open(spec.clone()).await
            };
            let error = result.err().expect("a malformed control is refused");
            assert_eq!(error.kind(), "invalid_request");
            assert!(!format!("{error:?}").contains(CANARY));
            assert_eq!(reads.load(Ordering::SeqCst), 0);
            assert!(staging.recorded().is_empty());
        }
    }
}

#[tokio::test]
async fn native_subagent_control_refuses_an_unqualified_version_before_credentials() {
    let staging = Staging::new();
    let reads = Arc::new(AtomicU32::new(0));
    let mut cfg = config(&staging.home());
    cfg.env_set
        .insert("FAKE_CODEX_VERSION".into(), "0.173.9".into());
    cfg.credential = CredentialRef::Vault("codex-key".into());
    let provider = CodexProvider::with_resolver(cfg, Arc::new(CountCredentialReads(reads.clone())));
    let mut spec = staging.spec("plain");
    codex_controls(&mut spec, json!({"disable_native_subagents":true}));
    for resuming in [false, true] {
        let result = if resuming {
            provider
                .resume(
                    spec.clone(),
                    ResumeToken::new(ProviderKind::Codex, 1, json!({"thread_id":"t"})),
                )
                .await
        } else {
            provider.open(spec.clone()).await
        };
        assert_eq!(
            result.err().unwrap(),
            ProviderError::unsupported("disable_native_subagents")
        );
    }
    assert_eq!(reads.load(Ordering::SeqCst), 0);
    assert!(staging.recorded().is_empty(), "no app-server was launched");
    assert!(!staging.home().exists(), "no persistent home was created");
}

#[tokio::test]
async fn read_only_is_a_filesystem_ceiling_at_open_resume_and_after_a_policy_change() {
    for resuming in [false, true] {
        let staging = Staging::new();
        let mut spec = staging.spec(if resuming { "reprise" } else { "plain" });
        spec.policy = ToolPolicy::new(PolicyMode::AutoEdits);
        codex_controls(&mut spec, json!({"read_only":true}));
        let provider = staging.provider();
        let session = if resuming {
            provider
                .resume(
                    spec,
                    ResumeToken::new(ProviderKind::Codex, 1, json!({"thread_id":"thr_prev"})),
                )
                .await
        } else {
            provider.open(spec).await
        }
        .unwrap();
        session
            .set_policy_mode(PolicyMode::Trust, None)
            .await
            .unwrap();
        turn(&*session).await;
        session.close().await.unwrap();
        let method = if resuming {
            "thread/resume"
        } else {
            "thread/start"
        };
        let params = &staging.requests(method)[0]["params"];
        assert_eq!(params["sandbox"], "read-only");
        assert_eq!(params["approvalPolicy"], "on-request");
        let params = &staging.requests("turn/start")[0]["params"];
        assert_eq!(params["sandboxPolicy"]["type"], "readOnly");
        assert_eq!(params["approvalPolicy"], "on-request");
    }
}

#[tokio::test]
async fn read_only_does_not_replace_trust_with_plan_or_block_mcp_read_approvals() {
    let staging = Staging::new();
    let script_dir = tempfile::tempdir().unwrap();
    let fixture = std::fs::read_to_string(transcript("permission_accordee")).unwrap();
    let fixture = fixture.replace("write", "read");
    let script = staged_transcript(script_dir.path(), "read_only_mcp.jsonl", &[&fixture]);
    let mut spec = staging.spec("plain");
    spec.env
        .set
        .insert("FAKE_CODEX_TRANSCRIPT".into(), script.display().to_string());
    spec.policy = ToolPolicy::new(PolicyMode::Trust);
    codex_controls(&mut spec, json!({"read_only":true}));
    let session = staging.provider().open(spec).await.unwrap();
    let events = turn(&*session).await;
    session.close().await.unwrap();
    assert!(matches!(
        done(&events),
        AgentEvent::Done {
            stop_reason: StopReason::Completed,
            ..
        }
    ));
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AgentEvent::PermissionAsk { .. }))
    );
    assert_eq!(
        staging.responses(),
        [r#"{"id":"srv_7","result":{"action":"accept","content":null}}"#]
    );
    assert_eq!(
        staging.requests("turn/start")[0]["params"]["sandboxPolicy"]["type"],
        "readOnly"
    );
}

/// A native approval may bypass the filesystem sandbox. A read-only session
/// must refuse it before Trust can grant it, without asking a person to lift
/// that ceiling. The non-read-only witness retains normal Trust behavior.
async fn assert_read_only_vetoes_native_approval(
    method: &str,
    params: Value,
    allowed: Value,
    denied: Value,
) {
    for read_only in [false, true] {
        let staging = Staging::new();
        let script_dir = tempfile::tempdir().unwrap();
        let expected = if read_only { &denied } else { &allowed };
        let request = json!({
            "op":"server_request", "id":"native_ceiling", "method":method, "params":params,
        })
        .to_string();
        let answer = json!({
            "op":"await_response", "id":"native_ceiling", "expect":expected,
        })
        .to_string();
        let script = staged_transcript(
            script_dir.path(),
            "native_read_only.jsonl",
            &[
                r#"{"op":"include","file":"prelude.jsonl"}"#,
                r#"{"op":"include","file":"turn1_start.jsonl"}"#,
                &request,
                &answer,
                r#"{"op":"include","file":"turn1_end.jsonl"}"#,
            ],
        );
        let mut spec = staging.spec("plain");
        spec.env
            .set
            .insert("FAKE_CODEX_TRANSCRIPT".into(), script.display().to_string());
        spec.policy = ToolPolicy::new(PolicyMode::Trust);
        codex_controls(&mut spec, json!({"read_only":read_only}));
        let session = staging.provider().open(spec).await.unwrap();
        let events = tokio::time::timeout(Duration::from_secs(10), turn(&*session))
            .await
            .expect("a native approval is answered without a permission prompt");
        session.close().await.unwrap();
        assert!(matches!(
            done(&events),
            AgentEvent::Done {
                stop_reason: StopReason::Completed,
                ..
            }
        ));
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, AgentEvent::PermissionAsk { .. }))
        );
        let responses: Vec<Value> = staging
            .responses()
            .iter()
            .map(|response| serde_json::from_str(response).unwrap())
            .collect();
        assert_eq!(
            responses,
            [json!({"id":"native_ceiling", "result":expected})],
            "read_only={read_only}, method={method}"
        );
    }
}

#[tokio::test]
async fn read_only_vetoes_native_command_approval_even_under_trust() {
    assert_read_only_vetoes_native_approval(
        "item/commandExecution/requestApproval",
        json!({
            "itemId":"cmd_ceiling", "command":"touch /work/not-allowed", "cwd":"/work",
            "reason":"write outside the sandbox", "availableDecisions":["accept","decline"],
        }),
        json!({"decision":"accept"}),
        json!({"decision":"decline"}),
    )
    .await;
}

#[tokio::test]
async fn read_only_vetoes_native_file_change_approval_even_under_trust() {
    assert_read_only_vetoes_native_approval(
        "item/fileChange/requestApproval",
        json!({"itemId":"edit_ceiling", "reason":"write outside the sandbox"}),
        json!({"decision":"accept"}),
        json!({"decision":"decline"}),
    )
    .await;
}

#[tokio::test]
async fn read_only_vetoes_native_permission_grants_even_under_trust() {
    let permissions = json!({"fileSystem":{"write":["/work"]}, "network":{"enabled":true}});
    assert_read_only_vetoes_native_approval(
        "item/permissions/requestApproval",
        json!({"itemId":"permissions_ceiling", "permissions":permissions}),
        json!({"permissions":permissions}),
        json!({"permissions":{}}),
    )
    .await;
}

#[async_trait]
impl CredentialResolver for CanaryVault {
    async fn resolve(
        &self,
        instance: &str,
        reference: &CredentialRef,
    ) -> Result<Option<Secret>, ProviderError> {
        assert_eq!(instance, "codex-test", "the instance id is the asker's");
        match reference {
            CredentialRef::Vault(_) => Ok(Some(Secret::new(CANARY))),
            _ => Ok(None),
        }
    }
}

#[tokio::test]
async fn the_api_key_reaches_the_process_through_its_environment_only() {
    let staging = Staging::new();
    let mut config = config(&staging.home());
    config.credential = CredentialRef::Vault("codex-key".to_owned());
    let provider = CodexProvider::with_resolver(config, Arc::new(CanaryVault));
    let mut spec = staging.spec("plain");
    spec.env
        .set
        .insert("FAKE_CODEX_CANARY".to_owned(), CANARY.to_owned());
    spec.mcp_servers.insert(
        "fake".to_owned(),
        McpServerSpec::Stdio {
            command: "/bin/fake-mcp".to_owned(),
            args: vec!["--stdio".to_owned()],
            env: BTreeMap::from([(
                "NEO4J_PASSWORD".to_owned(),
                "mcp-env-secret-value".to_owned(),
            )]),
        },
    );
    spec.mcp_servers.insert(
        "remote".to_owned(),
        McpServerSpec::Http {
            url: "https://mcp.example/api".to_owned(),
            headers: BTreeMap::from([(
                "Authorization".to_owned(),
                "Bearer mcp-header-secret-value".to_owned(),
            )]),
        },
    );
    let session = provider.open(spec).await.expect("opens");
    let events = turn(&*session).await;
    session.close().await.unwrap();

    let start = staging.start();
    assert_eq!(start["api_key_len"], CANARY.len(), "CODEX_API_KEY was set");
    assert_eq!(start["canary_in_argv"], false);
    assert_eq!(
        start["canary_in_env_of"],
        json!([]),
        "the key is in no other variable"
    );
    let argv = start["argv"].as_array().unwrap();
    assert_eq!(argv.last().and_then(Value::as_str), Some("app-server"));
    let argv_text = argv
        .iter()
        .filter_map(Value::as_str)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        argv_text.contains("mcp_servers.fake.command="),
        "{argv_text}"
    );
    for secret in [CANARY, "mcp-env-secret-value", "mcp-header-secret-value"] {
        assert!(
            !argv_text.contains(secret),
            "{secret} is on the command line"
        );
    }
    let names: Vec<&str> = start["env_names"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(
        names.contains(&"NEO4J_PASSWORD") && names.contains(&"NEXUS_MCP_REMOTE_BEARER"),
        "MCP secrets travel by variable name: {names:?}"
    );
    assert!(
        staging
            .recorded()
            .iter()
            .all(|entry| entry["canary"] != true),
        "the key was written to the process"
    );
    // Nothing the adapter produced holds it either.
    let printed = format!(
        "{events:?}{:?}{:?}",
        staging.provider(),
        session.capabilities()
    );
    assert!(!printed.contains(CANARY));
    // And a refusal does not echo what it refused.
    let mut bad = staging.spec("plain");
    bad.mcp_servers.insert(
        "x".to_owned(),
        McpServerSpec::Stdio {
            command: "x".to_owned(),
            args: vec![format!("--token={CANARY}")],
            env: BTreeMap::new(),
        },
    );
    let error = staging.provider().open(bad).await.err().expect("refused");
    assert_eq!(error.kind(), "invalid_request");
    assert!(!error.to_string().contains(CANARY) && !format!("{error:?}").contains(CANARY));
}

#[tokio::test]
async fn the_process_starts_from_an_empty_environment_plus_the_allowlist() {
    let staging = Staging::new();
    let session = open(&staging, "plain").await;
    session.close().await.unwrap();
    let start = staging.start();
    let names: Vec<&str> = start["env_names"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    // The test runs under cargo, whose own variables (and the runner's secrets, on
    // a developer machine) must not reach the child.
    let leaked: Vec<&&str> = names
        .iter()
        .filter(|name| {
            name.starts_with("CARGO")
                || name.starts_with("RUST")
                || name.contains("TOKEN")
                || name.contains("SECRET")
        })
        .collect();
    assert!(
        leaked.is_empty(),
        "the host's environment leaked: {leaked:?}"
    );
    assert!(names.contains(&"CODEX_HOME") && names.contains(&"PATH"));
    assert!(
        !names.contains(&"CODEX_API_KEY"),
        "no key is set when no credential is configured"
    );
}

// ---------------------------------------------------------------------------
// MCP approvals, byte for byte
// ---------------------------------------------------------------------------

async fn permission_ask(
    stream: &mut EventStream,
) -> (String, Vec<PermissionScope>, Option<String>) {
    match next_matching(stream, |event| {
        matches!(event, AgentEvent::PermissionAsk { .. })
    })
    .await
    {
        AgentEvent::PermissionAsk {
            request_id,
            scopes,
            tool_call_id,
            ..
        } => (request_id, scopes, tool_call_id),
        _ => unreachable!(),
    }
}

#[tokio::test]
async fn an_mcp_approval_accepted_is_answered_exactly() {
    let staging = Staging::new();
    let session = open(&staging, "permission_accordee").await;
    let mut stream = session.send_turn(TurnInput::text("go")).await.unwrap();
    let (request_id, scopes, call) = permission_ask(&mut stream).await;
    assert_eq!(
        scopes,
        [
            PermissionScope::Once,
            PermissionScope::Session,
            PermissionScope::Always
        ]
    );
    assert_eq!(
        call.as_deref(),
        Some("call_1"),
        "the ask names the call it is about"
    );
    session
        .answer_permission(&request_id, PermissionDecision::allow_once())
        .await
        .unwrap();
    let events = collect(stream).await;
    assert!(matches!(
        done(&events),
        AgentEvent::Done {
            stop_reason: StopReason::Completed,
            ..
        }
    ));
    session.close().await.unwrap();
    assert_eq!(
        staging.responses(),
        [r#"{"id":"srv_7","result":{"action":"accept","content":null}}"#],
        "the id comes back untouched"
    );
}

#[tokio::test]
async fn an_mcp_approval_declined_is_answered_exactly() {
    let staging = Staging::new();
    let session = open(&staging, "permission_refusee").await;
    let mut stream = session.send_turn(TurnInput::text("go")).await.unwrap();
    let (request_id, _, _) = permission_ask(&mut stream).await;
    session
        .answer_permission(&request_id, PermissionDecision::deny())
        .await
        .unwrap();
    let events = collect(stream).await;
    // The denied call did not succeed, and the turn still ends with `done`.
    assert!(events.iter().any(
        |event| matches!(event, AgentEvent::ToolResult { id, is_error: true, .. } if id == "call_1")
    ));
    assert!(matches!(
        done(&events),
        AgentEvent::Done {
            is_error: false,
            ..
        }
    ));
    session.close().await.unwrap();
    assert_eq!(
        staging.responses(),
        [r#"{"id":42,"result":{"action":"decline","content":null}}"#],
        "an integer id stays an integer"
    );
}

#[tokio::test]
async fn an_mcp_approval_cancelled_is_answered_exactly_and_interrupts_the_turn() {
    let staging = Staging::new();
    let session = open(&staging, "permission_cancel").await;
    let mut stream = session.send_turn(TurnInput::text("go")).await.unwrap();
    let (request_id, _, _) = permission_ask(&mut stream).await;
    session
        .answer_permission(
            &request_id,
            PermissionDecision::Deny {
                message: None,
                interrupt: true,
            },
        )
        .await
        .unwrap();
    let events = collect(stream).await;
    assert!(matches!(
        done(&events),
        AgentEvent::Done {
            stop_reason: StopReason::Interrupted,
            ..
        }
    ));
    session.close().await.unwrap();
    assert_eq!(
        staging.responses(),
        [r#"{"id":"srv_8","result":{"action":"cancel","content":null}}"#]
    );
    assert_eq!(staging.requests("turn/interrupt").len(), 1);
}

#[tokio::test]
async fn a_persistent_approval_carries_its_scope() {
    let staging = Staging::new();
    let session = open(&staging, "permission_persist").await;
    let mut stream = session.send_turn(TurnInput::text("go")).await.unwrap();
    let (request_id, _, _) = permission_ask(&mut stream).await;
    let decision = PermissionDecision::Allow {
        scope: PermissionScope::Always,
        updated_input: Some(json!({"x": 1})),
    };
    // Codex cannot rewrite the input of an approved call: refused, still pending.
    assert_eq!(
        session
            .answer_permission(&request_id, decision)
            .await
            .unwrap_err(),
        ProviderError::unsupported("permission_updated_input")
    );
    session
        .answer_permission(
            &request_id,
            PermissionDecision::Allow {
                scope: PermissionScope::Always,
                updated_input: None,
            },
        )
        .await
        .unwrap();
    assert!(matches!(
        done(&collect(stream).await),
        AgentEvent::Done { .. }
    ));
    session.close().await.unwrap();
    assert_eq!(
        staging.responses(),
        [
            r#"{"id":"srv_10","result":{"_meta":{"persist":"always"},"action":"accept","content":null}}"#
        ]
    );
}

#[tokio::test]
async fn a_command_approval_is_answered_with_a_decision_and_offers_what_the_server_offers() {
    let staging = Staging::new();
    let session = open(&staging, "command_approval").await;
    let mut stream = session.send_turn(TurnInput::text("go")).await.unwrap();
    let (request_id, scopes, call) = permission_ask(&mut stream).await;
    assert_eq!(
        scopes,
        [PermissionScope::Once, PermissionScope::Session],
        "Always is not offered by a command approval"
    );
    assert_eq!(call.as_deref(), Some("cmd_1"));
    let always = PermissionDecision::Allow {
        scope: PermissionScope::Always,
        updated_input: None,
    };
    assert_eq!(
        session
            .answer_permission(&request_id, always)
            .await
            .unwrap_err(),
        ProviderError::unsupported("permission_scope")
    );
    session
        .answer_permission(
            &request_id,
            PermissionDecision::Allow {
                scope: PermissionScope::Session,
                updated_input: None,
            },
        )
        .await
        .unwrap();
    assert!(matches!(
        done(&collect(stream).await),
        AgentEvent::Done { .. }
    ));
    session.close().await.unwrap();
    assert_eq!(
        staging.responses(),
        [r#"{"id":11,"result":{"decision":"acceptForSession"}}"#]
    );
}

#[tokio::test]
async fn what_the_adapter_cannot_serve_is_refused_and_never_hangs_the_turn() {
    let staging = Staging::new();
    let session = open(&staging, "unknown_requests").await;
    let mut oob = session.out_of_band().expect("the out-of-band stream");
    let events = turn(&*session).await;
    assert!(matches!(done(&events), AgentEvent::Done { .. }));
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AgentEvent::PermissionAsk { .. })),
        "no permission is raised for what nobody can fill in"
    );
    // The notices come while the turn runs, so they travel on its stream.
    let _ = &mut oob;
    let notices: Vec<String> = events
        .iter()
        .filter_map(|event| match event {
            AgentEvent::ProviderNotice { kind, .. } => Some(kind.clone()),
            _ => None,
        })
        .collect();
    assert!(
        notices.contains(&"mcp_elicitation_declined".to_owned()),
        "{notices:?}"
    );
    assert!(
        notices.contains(&"unsupported_server_request".to_owned()),
        "{notices:?}"
    );
    session.close().await.unwrap();
    let responses = staging.responses();
    assert_eq!(
        responses[0],
        r#"{"id":"srv_20","result":{"action":"decline","content":null}}"#
    );
    assert!(
        responses[1].contains(r#""id":"srv_21""#) && responses[1].contains("-32601"),
        "{}",
        responses[1]
    );
}

#[tokio::test]
async fn an_elicitation_outside_a_turn_goes_out_of_band_and_can_be_answered() {
    let staging = Staging::new();
    let session = open(&staging, "permission_hors_tour").await;
    let mut oob = session.out_of_band().expect("first call");
    assert!(session.out_of_band().is_none(), "a single consumer");
    let ask = next_matching(&mut oob, |event| {
        matches!(event, AgentEvent::PermissionAsk { .. })
    })
    .await;
    let AgentEvent::PermissionAsk {
        request_id,
        scopes,
        tool_name,
        tool_call_id,
        ..
    } = ask
    else {
        unreachable!()
    };
    assert_eq!(tool_name, "mcp__fake__write");
    assert_eq!(scopes, [PermissionScope::Once, PermissionScope::Session]);
    assert_eq!(tool_call_id, None, "no call is running");
    session
        .answer_permission(&request_id, PermissionDecision::allow_once())
        .await
        .unwrap();
    assert_eq!(
        session
            .answer_permission(&request_id, PermissionDecision::allow_once())
            .await
            .unwrap_err()
            .kind(),
        "invalid_request"
    );
    session.close().await.unwrap();
    assert_eq!(
        staging.responses(),
        [r#"{"id":"srv_9","result":{"action":"accept","content":null}}"#]
    );
}

#[tokio::test]
async fn the_local_policy_answers_for_the_requests_it_decides() {
    // plan_only: a tool that is not a read is declined without asking anybody.
    let staging = Staging::new();
    let mut spec = staging.spec("permission_refusee");
    spec.policy = ToolPolicy::new(PolicyMode::PlanOnly);
    let session = staging.provider().open(spec).await.unwrap();
    let events = turn(&*session).await;
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AgentEvent::PermissionAsk { .. }))
    );
    assert!(matches!(
        done(&events),
        AgentEvent::Done {
            is_error: false,
            ..
        }
    ));
    session.close().await.unwrap();
    assert_eq!(
        staging.responses(),
        [r#"{"id":42,"result":{"action":"decline","content":null}}"#]
    );

    // An `allow` pattern accepts it.
    let staging = Staging::new();
    let mut spec = staging.spec("permission_accordee");
    spec.policy = ToolPolicy::from_patterns(PolicyMode::Ask, &["mcp__fake__write"], &[]).unwrap();
    let session = staging.provider().open(spec).await.unwrap();
    let events = turn(&*session).await;
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AgentEvent::PermissionAsk { .. }))
    );
    session.close().await.unwrap();
    assert_eq!(
        staging.responses(),
        [r#"{"id":"srv_7","result":{"action":"accept","content":null}}"#]
    );
}

// ---------------------------------------------------------------------------
// Policy, model, resume, limits
// ---------------------------------------------------------------------------

#[tokio::test]
async fn the_policy_modes_map_to_the_two_codex_axes_and_never_to_full_access() {
    for (mode, approval, sandbox, policy_type) in [
        (
            PolicyMode::Ask,
            "on-request",
            "workspace-write",
            "workspaceWrite",
        ),
        (
            PolicyMode::AutoEdits,
            "on-request",
            "workspace-write",
            "workspaceWrite",
        ),
        (PolicyMode::PlanOnly, "on-request", "read-only", "readOnly"),
        // Trust asks nobody: `on-request` lets Codex ask the client, and the session's
        // policy answers allow. `never` would make Codex refuse MCP calls that need approval.
        (
            PolicyMode::Trust,
            "on-request",
            "workspace-write",
            "workspaceWrite",
        ),
    ] {
        let staging = Staging::new();
        let mut spec = staging.spec("plain");
        spec.policy = ToolPolicy::new(mode);
        let session = staging.provider().open(spec).await.expect("opens");
        turn(&*session).await;
        session.close().await.unwrap();
        let thread = &staging.requests("thread/start")[0]["params"];
        assert_eq!(
            (
                thread["approvalPolicy"].as_str(),
                thread["sandbox"].as_str()
            ),
            (Some(approval), Some(sandbox)),
            "{mode:?}"
        );
        let turn_params = &staging.requests("turn/start")[0]["params"];
        assert_eq!(turn_params["approvalPolicy"], approval, "{mode:?}");
        assert_eq!(
            turn_params["sandboxPolicy"]["type"], policy_type,
            "{mode:?}"
        );
        let text = std::fs::read_to_string(&staging.record).unwrap();
        assert!(
            !text.contains("dangerFullAccess") && !text.contains("externalSandbox"),
            "{mode:?}"
        );
    }
}

#[tokio::test]
async fn model_and_policy_changes_apply_from_the_next_turn() {
    let staging = Staging::new();
    let session = open(&staging, "tour_concurrent").await;
    session.set_model("gpt-other").await.unwrap();
    session
        .set_policy_mode(PolicyMode::PlanOnly, None)
        .await
        .unwrap();
    let stream = session.send_turn(TurnInput::text("go")).await.unwrap();
    let mut stream = stream;
    next_matching(&mut stream, |event| {
        matches!(event, AgentEvent::Delta { .. })
    })
    .await;
    session.interrupt(InterruptScope::TurnOnly).await.unwrap();
    collect(stream).await;
    let params = &staging.requests("turn/start")[0]["params"];
    assert_eq!(params["model"], "gpt-other");
    assert_eq!(params["sandboxPolicy"]["type"], "readOnly");
    assert!(session.set_model("  ").await.is_err());
    session.close().await.unwrap();

    // A ceiling holds for the live change too.
    let capped = Staging::new();
    let mut spec = capped.spec("plain");
    spec.policy = ToolPolicy::new(PolicyMode::Ask);
    spec.policy_ceiling = Some(ToolPolicy::new(PolicyMode::Ask));
    let session = capped.provider().open(spec).await.unwrap();
    assert_eq!(
        session
            .set_policy_mode(PolicyMode::Trust, None)
            .await
            .unwrap_err(),
        ProviderError::unsupported("policy_ceiling")
    );
    session
        .set_policy_mode(PolicyMode::PlanOnly, None)
        .await
        .unwrap();
    session.close().await.unwrap();
}

#[tokio::test]
async fn resume_reopens_the_thread_of_the_token() {
    let staging = Staging::new();
    let token = ResumeToken::new(ProviderKind::Codex, 1, json!({ "thread_id": "thr_prev" }));
    let session = staging
        .provider()
        .resume(staging.spec("reprise"), token)
        .await
        .expect("resumes");
    assert!(
        staging.requests("thread/start").is_empty(),
        "a resume starts no new thread"
    );
    let resume = &staging.requests("thread/resume")[0]["params"];
    assert_eq!(resume["threadId"], "thr_prev");
    assert_eq!(
        resume["excludeTurns"], true,
        "the history is never read by the adapter, and a long one does not fit in a line"
    );
    let events = turn(&*session).await;
    assert!(
        matches!(done(&events), AgentEvent::Done { provider_session_id: Some(id), .. } if id == "thr_prev")
    );
    assert_eq!(
        session.resume_token().unwrap().to_wire(),
        r#"{"k":"codex","v":1,"d":{"thread_id":"thr_prev"}}"#
    );
    // The replayed usage of the thread is not charged to the new turn.
    let AgentEvent::Done { usage, .. } = done(&events) else {
        unreachable!()
    };
    assert_eq!(
        usage.output_tokens,
        Some(60),
        "260 - 200 cumulative output tokens: {usage:?}"
    );
    session.close().await.unwrap();

    // A token that carries no usable thread id never starts a process.
    let fresh = Staging::new();
    for data in [
        json!({}),
        json!({"thread_id": ""}),
        json!({"thread_id": "a b"}),
        json!({"thread_id": 5}),
    ] {
        let error = fresh
            .provider()
            .resume(
                fresh.spec("reprise"),
                ResumeToken::new(ProviderKind::Codex, 1, data),
            )
            .await
            .err()
            .expect("refused");
        assert_eq!(error.kind(), "invalid_request");
    }
    assert!(fresh.recorded().is_empty());
}

#[tokio::test]
async fn limits_codex_cannot_keep_are_refused_before_anything_starts() {
    let staging = Staging::new();
    for tweak in [
        (|spec: &mut SessionSpec| spec.max_turns = Some(3)) as fn(&mut SessionSpec),
        |spec| spec.limits.max_tokens = Some(10),
        |spec| spec.limits.max_cost_usd = Some(1.0),
        |spec| spec.limits.max_tool_iterations = Some(2),
    ] {
        let mut spec = staging.spec("plain");
        tweak(&mut spec);
        let error = staging.provider().open(spec).await.err().expect("refused");
        assert_eq!(error, ProviderError::unsupported("limits"));
    }
    assert!(staging.recorded().is_empty());
}

#[tokio::test]
async fn a_turn_timeout_ends_the_turn_with_a_typed_timeout() {
    let staging = Staging::new();
    let mut spec = staging.spec("interruption_en_flux");
    spec.limits.turn_timeout_ms = Some(300);
    let session = staging.provider().open(spec).await.unwrap();
    let events = turn(&*session).await;
    let AgentEvent::Done {
        stop_reason,
        is_error,
        error,
        ..
    } = done(&events)
    else {
        panic!("{events:?}")
    };
    assert_eq!((*stop_reason, *is_error), (StopReason::Error, true));
    assert_eq!(*error, Some(ProviderError::Timeout { after_ms: 300 }));
    session.close().await.unwrap();
}

// ---------------------------------------------------------------------------
// Turns, errors, the process
// ---------------------------------------------------------------------------

#[tokio::test]
async fn one_turn_at_a_time_and_nothing_else_is_sent_for_the_refused_one() {
    let staging = Staging::new();
    let session = open(&staging, "interruption_en_flux").await;
    let mut stream = session.send_turn(TurnInput::text("one")).await.unwrap();
    next_matching(&mut stream, |event| {
        matches!(event, AgentEvent::Delta { .. })
    })
    .await;
    assert_eq!(
        session.send_turn(TurnInput::text("two")).await.err(),
        Some(ProviderError::TurnInProgress)
    );
    let outcome = session
        .interrupt(InterruptScope::TurnAndTools)
        .await
        .unwrap();
    assert!(outcome.turn_interrupted);
    let events = collect(stream).await;
    assert!(matches!(
        done(&events),
        AgentEvent::Done {
            stop_reason: StopReason::Interrupted,
            ..
        }
    ));
    assert_eq!(staging.requests("turn/start").len(), 1);
    assert_eq!(staging.requests("turn/interrupt").len(), 1);
    session.close().await.unwrap();
}

#[tokio::test]
async fn a_failed_turn_is_a_done_carrying_the_classified_error() {
    let staging = Staging::new();
    let session = open(&staging, "erreur_retryable").await;
    let events = turn(&*session).await;
    let AgentEvent::Done {
        stop_reason,
        is_error,
        error,
        ..
    } = done(&events)
    else {
        panic!("{events:?}")
    };
    assert_eq!((*stop_reason, *is_error), (StopReason::Error, true));
    let error = error.clone().expect("classified");
    assert_eq!(
        error,
        ProviderError::RateLimited {
            retry_after_ms: None,
            resets_at_ms: None,
        }
    );
    assert!(error.retryable());
    // The session survives and the second turn counts its own usage.
    let events = turn(&*session).await;
    assert!(matches!(
        done(&events),
        AgentEvent::Done {
            is_error: false,
            ..
        }
    ));
    session.close().await.unwrap();
}

#[tokio::test]
async fn a_dead_process_is_a_terminal_non_retryable_error_and_the_session_stays_dead() {
    let staging = Staging::new();
    let session = open(&staging, "processus_mort").await;
    let events = turn(&*session).await;
    let AgentEvent::Error { error } = done(&events) else {
        panic!("{events:?}")
    };
    assert_eq!(*error, ProviderError::ProcessExited { code: Some(3) });
    assert!(!error.retryable());
    assert_eq!(
        session.send_turn(TurnInput::text("again")).await.err(),
        Some(ProviderError::ProcessExited { code: Some(3) })
    );
    session.close().await.unwrap();
}

#[tokio::test]
async fn a_started_session_says_what_it_is_and_what_it_ignores() {
    let staging = Staging::new();
    let mut spec = staging.spec("plain");
    spec.policy = ToolPolicy::from_patterns(PolicyMode::Ask, &["Bash(git *)"], &[]).unwrap();
    let provider = staging.provider();
    let session = provider.open(spec).await.unwrap();
    let mut oob = session.out_of_band().unwrap();
    let started = next_matching(&mut oob, |event| {
        matches!(event, AgentEvent::SessionStarted { .. })
    })
    .await;
    let AgentEvent::SessionStarted {
        provider_session_id,
        model,
        policy_mode,
        native_mode,
        ..
    } = started
    else {
        unreachable!()
    };
    assert_eq!(provider_session_id.as_deref(), Some("thr_fake1"));
    assert_eq!(model.as_deref(), Some(MODEL));
    assert_eq!(policy_mode, Some(PolicyMode::Ask));
    assert_eq!(native_mode.as_deref(), Some("on-request/workspace-write"));
    let caps = session.capabilities();
    assert_eq!(caps, &provider.capabilities(Some(MODEL)));
    assert!(
        caps.secret_isolation && caps.per_session_mcp && caps.compaction_signal && caps.thinking
    );
    assert_eq!(caps.hooks, nexus_claude::agent::HookSupport::None);
    assert_eq!(caps.sandbox, nexus_claude::agent::SandboxLevel::Workspace);
    // The capabilities of an unconfigured instance never invent a window or a cost.
    let bare = CodexProvider::new(CodexConfig::new("bare")).capabilities(None);
    assert_eq!((bare.context_window, bare.cost), (None, CostBasis::Unknown));
    session.close().await.unwrap();
}

#[tokio::test]
async fn unsupported_calls_name_their_capability() {
    let staging = Staging::new();
    let session = open(&staging, "plain").await;
    assert_eq!(
        session.cancel_tools(CancelScope::All).await.unwrap_err(),
        ProviderError::unsupported("tool_cancel")
    );
    assert_eq!(
        session
            .answer_question("q", QuestionAnswer::Cancelled)
            .await
            .unwrap_err(),
        ProviderError::unsupported("native_question")
    );
    let mut image = TurnInput::text("look");
    image.blocks.push(nexus_claude::agent::InputBlock::Image {
        media_type: "image/png".to_owned(),
        data_base64: "AAAA".to_owned(),
    });
    assert_eq!(
        session.send_turn(image).await.err(),
        Some(ProviderError::unsupported("images"))
    );
    session.close().await.unwrap();
}

#[cfg(unix)]
fn alive(pid: u32) -> bool {
    // SAFETY: signal 0 only checks that the process exists.
    unsafe { libc::kill(i32::try_from(pid).unwrap(), 0) == 0 }
}

#[cfg(unix)]
#[tokio::test]
async fn close_kills_the_process_and_every_descendant() {
    let staging = Staging::new();
    let session = open(&staging, "descendants").await;
    // The fake starts two children (one in its own process group) once the
    // handshake is over.
    let mut pids = Vec::new();
    for _ in 0..200 {
        pids = staging
            .recorded()
            .iter()
            .filter(|entry| entry["kind"] == "child")
            .map(|entry| entry["pid"].as_u64().unwrap() as u32)
            .collect();
        if pids.len() == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(pids.len(), 2, "the fake started its children");
    let fake_pid = staging.start()["pid"].as_u64().unwrap() as u32;
    assert!(alive(fake_pid) && pids.iter().all(|pid| alive(*pid)));
    session.close().await.unwrap();
    session.close().await.expect("close is idempotent");
    for _ in 0..200 {
        if !alive(fake_pid) && pids.iter().all(|pid| !alive(*pid)) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    for pid in pids.iter().chain([&fake_pid]) {
        if alive(*pid) {
            // Do not leave it behind a failing test.
            // SAFETY: SIGKILL to a process we started.
            unsafe { libc::kill(i32::try_from(*pid).unwrap(), libc::SIGKILL) };
        }
    }
    panic!("close left a process of the tree alive");
}

#[tokio::test]
async fn an_old_codex_without_app_server_fails_open_with_a_typed_error() {
    // fake_codex without the transcript variable behaves like a codex that cannot
    // serve: here, one that exits at once.
    let staging = Staging::new();
    let mut spec = SessionSpec::new(staging._cwd.path());
    spec.model = Some(MODEL.to_owned());
    let error = staging
        .provider()
        .open(spec)
        .await
        .err()
        .expect("open fails");
    assert!(
        matches!(
            error,
            ProviderError::ProcessExited { .. } | ProviderError::Protocol { .. }
        ),
        "{error:?}"
    );
}

// ── defer/reply and emit_json (ISO4-2) ──────────────────────────────────────

#[tokio::test]
async fn defer_reply_defers_the_turn_start_response_and_answers_later() {
    let staging = Staging::new();
    let session = open(&staging, "defer_reply").await;
    let events = turn(&*session).await;
    // The turn must complete successfully (the deferred reply reaches the adapter).
    assert!(
        matches!(
            done(&events),
            AgentEvent::Done {
                is_error: false,
                ..
            }
        ),
        "deferred turn/start reply must not break the session: {events:?}"
    );
    // The text streamed while the reply was pending must arrive.
    let text: String = events
        .iter()
        .filter_map(|event| match event {
            AgentEvent::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert!(
        text.contains("deferred reply works"),
        "text during deferred reply must arrive: {text:?}"
    );
    session.close().await.unwrap();
}

#[tokio::test]
async fn emit_json_sends_raw_json_to_the_adapter() {
    let staging = Staging::new();
    let session = open(&staging, "emit_json").await;
    let events = turn(&*session).await;
    assert!(
        matches!(
            done(&events),
            AgentEvent::Done {
                is_error: false,
                ..
            }
        ),
        "emit_json transcript must complete: {events:?}"
    );
    let text: String = events
        .iter()
        .filter_map(|event| match event {
            AgentEvent::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert!(
        text.contains("emit_json works"),
        "text from emit_json must arrive: {text:?}"
    );
    session.close().await.unwrap();
}

#[tokio::test]
async fn open_and_resume_refuse_a_codex_older_than_the_minimum_like_health_does() {
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    for version in ["0.38.0", "0.129.9"] {
        let provider = health_provider(version, home.path());
        let mut spec = SessionSpec::new(cwd.path());
        spec.model = Some(MODEL.to_owned());
        let error = provider.open(spec.clone()).await.err().expect("open fails");
        assert_eq!(error, ProviderError::unsupported("app_server"), "{version}");
        let token = ResumeToken::new(ProviderKind::Codex, 1, json!({"thread_id": "t-1"}));
        let error = provider
            .resume(spec, token)
            .await
            .err()
            .expect("resume fails");
        assert_eq!(error, ProviderError::unsupported("app_server"), "{version}");
    }
}

/// `send_turn` under a deadline: a turn that deadlocks (the blocked path re-entering
/// the state lock, for instance) must fail the test, not hang the CI.
async fn send_bounded(session: &dyn AgentSession, input: TurnInput) -> Vec<AgentEvent> {
    let stream = tokio::time::timeout(Duration::from_secs(10), session.send_turn(input))
        .await
        .expect("send_turn returns (a deadlock would hang the test)")
        .expect("send_turn");
    collect(stream).await
}

/// Writes a transcript into `dir`, copying the pieces it includes from the repo's
/// session directory (the fake splices `include`s from the transcript's own directory).
fn staged_transcript(dir: &Path, name: &str, lines: &[&str]) -> PathBuf {
    for piece in [
        "prelude.jsonl",
        "turn1_start.jsonl",
        "turn1_text.jsonl",
        "turn1_end.jsonl",
    ] {
        let _ = std::fs::copy(sessions_dir().join(piece), dir.join(piece));
    }
    let path = dir.join(name);
    std::fs::write(&path, lines.join("\n") + "\n").expect("the transcript is written");
    path
}

// ---------------------------------------------------------------------------
// HOOKS-PARITE — the lifecycle points this adapter composes itself
// ---------------------------------------------------------------------------

/// Counts the lifecycle points the adapter asks, and answers what the test wants.
#[derive(Default)]
struct LifecycleHooks {
    block: Option<String>,
    prompt_context: Option<String>,
    session_context: Option<String>,
    system_message: Option<String>,
    session_starts: AtomicU32,
    prompts: AtomicU32,
    notifications: AtomicU32,
    /// When set, `user_prompt_submit` waits on `gate` before answering: the test holds
    /// the hook open and decides when it resumes (interrupt, abort).
    blocking: std::sync::atomic::AtomicBool,
    gate: Option<Arc<tokio::sync::Semaphore>>,
}

#[async_trait]
impl SessionHooks for LifecycleHooks {
    async fn session_start(&self, _info: &SessionStartInfo) -> HookReply {
        self.session_starts.fetch_add(1, Ordering::SeqCst);
        let mut reply = HookReply::none();
        reply.additional_context = self.session_context.clone();
        reply.system_message = self.system_message.clone();
        reply
    }

    async fn user_prompt_submit(&self, _prompt: &PromptInfo) -> HookReply {
        self.prompts.fetch_add(1, Ordering::SeqCst);
        if self.blocking.load(Ordering::SeqCst)
            && let Some(gate) = &self.gate
        {
            let _ = gate.acquire().await;
        }
        let mut reply = HookReply::none();
        reply.block = self.block.clone();
        reply.additional_context = self.prompt_context.clone();
        // Also on the PROMPT point: the `hook_system_message` the test asserts on must be
        // emitted while the turn is reserved (it reaches the returned stream), not at the
        // session's opening where it goes out of band.
        reply.system_message = self.system_message.clone();
        reply
    }

    async fn notification(&self, _info: &NotificationInfo) {
        self.notifications.fetch_add(1, Ordering::SeqCst);
    }
}

/// A first prompt callback with NO release path. Its drop witness distinguishes
/// preemption from the hook timeout or a callback the test quietly let finish.
struct NeverAnswerFirstPrompt {
    entered: tokio::sync::Semaphore,
    prompts: AtomicU32,
    dropped: AtomicU32,
}

impl NeverAnswerFirstPrompt {
    fn new() -> Self {
        Self {
            entered: tokio::sync::Semaphore::new(0),
            prompts: AtomicU32::new(0),
            dropped: AtomicU32::new(0),
        }
    }
}

struct PendingPromptDrop<'a>(&'a AtomicU32);

impl Drop for PendingPromptDrop<'_> {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

#[async_trait]
impl SessionHooks for NeverAnswerFirstPrompt {
    async fn user_prompt_submit(&self, _prompt: &PromptInfo) -> HookReply {
        if self.prompts.fetch_add(1, Ordering::SeqCst) == 0 {
            let _drop_witness = PendingPromptDrop(&self.dropped);
            self.entered.add_permits(1);
            return std::future::pending::<HookReply>().await;
        }
        HookReply::none()
    }
}

/// Drive the OWNED send future until the never-returning callback has entered.
/// No task is spawned/detached; dropping the Box::pin below really drops send_turn.
async fn wait_for_never_answering_hook<F>(
    hooks: &NeverAnswerFirstPrompt,
    sending: std::pin::Pin<&mut F>,
) where
    F: std::future::Future<Output = Result<EventStream, ProviderError>>,
{
    tokio::time::timeout(Duration::from_secs(3), async {
        tokio::select! {
            permit = hooks.entered.acquire() => {
                permit.expect("the entry semaphore stays open").forget();
            }
            _ = sending => panic!("send_turn returned before the pending callback entered"),
        }
    })
    .await
    .expect("the first prompt hook enters under a deadline");
    assert_eq!(hooks.prompts.load(Ordering::SeqCst), 1);
    assert_eq!(hooks.dropped.load(Ordering::SeqCst), 0);
}

/// HOOKS-PARITE: a blocked `user_prompt_submit` ends the turn **before**
/// `turn/start`. The fake is the witness: it records every request it receives, and
/// none of them is a turn.
#[tokio::test]
async fn a_blocked_prompt_sends_no_turn_start() {
    let staging = Staging::new();
    let hooks = Arc::new(LifecycleHooks {
        block: Some("the graph refuses this prompt".into()),
        ..LifecycleHooks::default()
    });
    let mut spec = staging.spec("plain");
    spec.hooks = Some(hooks.clone());
    let session = staging
        .provider()
        .open(spec)
        .await
        .expect("the session opens");
    let events = send_bounded(&*session, TurnInput::text("go")).await;
    assert!(
        staging.requests("turn/start").is_empty(),
        "a blocked prompt must send no `turn/start`, got {:?}",
        staging.requests("turn/start")
    );
    assert!(
        events.iter().any(|event| matches!(
            event,
            AgentEvent::ProviderNotice { kind, .. } if kind == "prompt_blocked"
        )),
        "{events:?}"
    );
    match done(&events) {
        AgentEvent::Done {
            num_turns,
            result_text,
            is_error,
            ..
        } => {
            assert_eq!(*num_turns, 0);
            assert!(!*is_error);
            let text = result_text.as_deref().unwrap_or_default();
            assert!(
                text.starts_with("UserPromptSubmit operation blocked by hook:"),
                "{text}"
            );
            assert!(text.contains("the graph refuses this prompt"), "{text}");
        },
        other => panic!("expected a `done`, got {other:?}"),
    }
    assert_eq!(hooks.prompts.load(Ordering::SeqCst), 1);
    let _ = session.close().await;
}

/// HOOKS-PARITE: `session_start`'s context opens the first `turn/start` input and
/// `user_prompt_submit`'s follows the prompt — the boundaries this adapter
/// composes itself (contract v7), on the wire, not in a comment.
#[tokio::test]
async fn the_session_and_prompt_context_reach_the_first_turn_input() {
    let staging = Staging::new();
    let hooks = Arc::new(LifecycleHooks {
        session_context: Some("START-CTX".into()),
        prompt_context: Some("TURN-CTX".into()),
        system_message: Some("welcome".into()),
        ..LifecycleHooks::default()
    });
    let mut spec = staging.spec("plain");
    spec.hooks = Some(hooks.clone());
    let session = staging
        .provider()
        .open(spec)
        .await
        .expect("the session opens");
    let _ = send_bounded(&*session, TurnInput::text("go")).await;
    let starts = staging.requests("turn/start");
    assert_eq!(starts.len(), 1, "one turn, one `turn/start`: {starts:?}");
    let input = starts[0]["params"]["input"]
        .as_array()
        .expect("the turn input");
    let texts: Vec<&str> = input
        .iter()
        .filter_map(|block| block["text"].as_str())
        .collect();
    assert_eq!(
        texts,
        vec!["START-CTX", "go", "TURN-CTX"],
        "session_start opens the input, user_prompt_submit follows the prompt"
    );
    assert_eq!(hooks.session_starts.load(Ordering::SeqCst), 1);
    assert_eq!(hooks.prompts.load(Ordering::SeqCst), 1);
    let _ = session.close().await;
}

/// HOOKS-PARITE: a call that waits for a person tells the host once
/// (`notification`, `permission_prompt`), and the turn does not wait for it.
#[tokio::test]
async fn a_permission_ask_notifies_the_hook_once() {
    let staging = Staging::new();
    let hooks = Arc::new(LifecycleHooks::default());
    let mut spec = staging.spec("permission_accordee");
    spec.hooks = Some(hooks.clone());
    let session = staging
        .provider()
        .open(spec)
        .await
        .expect("the session opens");
    let mut stream = session
        .send_turn(TurnInput::text("go"))
        .await
        .expect("send_turn");
    let ask = next_matching(&mut stream, |event| {
        matches!(event, AgentEvent::PermissionAsk { .. })
    })
    .await;
    if let AgentEvent::PermissionAsk { request_id, .. } = &ask {
        session
            .answer_permission(request_id, PermissionDecision::allow_once())
            .await
            .expect("answer_permission");
    }
    let _ = collect(stream).await;
    // The notification is spawned, never awaited by the turn: bounded wait.
    for _ in 0..200 {
        if hooks.notifications.load(Ordering::SeqCst) > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(
        hooks.notifications.load(Ordering::SeqCst),
        1,
        "one permission ask, one notification"
    );
    let _ = session.close().await;
}

/// HOOKS-PARITE: a blocking hook that also carries a `system_message` keeps
/// everything on the ONE stream the turn reserved — the message first, then
/// `prompt_blocked`, then `done { num_turns: 0 }` — no request leaves, and the slot
/// is free for the next turn (no `TurnInProgress`, no deadlock on the state lock).
#[tokio::test]
async fn a_blocked_prompt_keeps_the_hook_message_and_frees_the_slot() {
    let staging = Staging::new();
    let hooks = Arc::new(LifecycleHooks {
        block: Some("stop".into()),
        prompt_context: Some("never delivered".into()),
        system_message: Some("say this to the user".into()),
        ..LifecycleHooks::default()
    });
    let mut spec = staging.spec("plain");
    spec.hooks = Some(hooks.clone());
    let session = staging
        .provider()
        .open(spec)
        .await
        .expect("the session opens");

    let events = send_bounded(&*session, TurnInput::text("go")).await;
    let notices: Vec<&str> = events
        .iter()
        .filter_map(|event| match event {
            AgentEvent::ProviderNotice { kind, .. } => Some(kind.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(
        notices,
        vec!["hook_system_message", "prompt_blocked"],
        "the hook's message keeps its place on the returned stream: {events:?}"
    );
    assert!(matches!(
        done(&events),
        AgentEvent::Done { num_turns: 0, .. }
    ));
    assert_eq!(hooks.prompts.load(Ordering::SeqCst), 1);
    assert!(staging.requests("turn/start").is_empty());

    // The slot was released: the next turn is accepted (and blocked again), never
    // answered `TurnInProgress`.
    let again = send_bounded(&*session, TurnInput::text("go again")).await;
    assert!(matches!(
        done(&again),
        AgentEvent::Done { num_turns: 0, .. }
    ));
    assert_eq!(hooks.prompts.load(Ordering::SeqCst), 2);
    assert!(
        staging.requests("turn/start").is_empty(),
        "still no turn/start"
    );
    let _ = session.close().await;
}

/// Unlike the older semaphore test, the callback is NEVER released. An interrupt
/// must drop it and finish the reserved stream before the adapter's 30s hook timeout.
/// This is a fake-process timing oracle, not a real provider/account measurement.
#[tokio::test]
async fn an_interrupt_preempts_a_prompt_hook_that_never_returns() {
    let staging = Staging::new();
    let hooks = Arc::new(NeverAnswerFirstPrompt::new());
    let mut spec = staging.spec("plain");
    spec.hooks = Some(hooks.clone());
    let session = staging
        .provider()
        .open(spec)
        .await
        .expect("the session opens");

    let mut sending = Box::pin(session.send_turn(TurnInput::text("go")));
    wait_for_never_answering_hook(&hooks, sending.as_mut()).await;
    assert!(staging.requests("turn/start").is_empty());
    assert!(staging.requests("turn/interrupt").is_empty());

    tokio::time::timeout(
        Duration::from_secs(2),
        session.interrupt(InterruptScope::TurnOnly),
    )
    .await
    .expect("interrupt itself must not wait for the pending callback")
    .expect("interrupt");
    let stream = match tokio::time::timeout(Duration::from_secs(2), sending.as_mut()).await {
        Ok(result) => result.expect("interruption returns the reserved stream, not Closed/Timeout"),
        Err(_) => {
            // On the expected pre-fix failure, drop our OWN future before closing the
            // fake. Never detach a task or leave the callback alive after a red test.
            drop(sending);
            tokio::time::timeout(Duration::from_secs(5), session.close())
                .await
                .expect("the fake closes after the owned future is dropped")
                .expect("close");
            panic!("interrupt did not preempt the never-returning prompt hook within 2s");
        },
    };
    drop(sending);
    let events = tokio::time::timeout(Duration::from_secs(2), collect(stream))
        .await
        .expect("the interrupted reserved stream terminates promptly");
    assert_eq!(
        hooks.dropped.load(Ordering::SeqCst),
        1,
        "the callback future was dropped"
    );
    assert!(
        events
            .iter()
            .all(|event| !matches!(event, AgentEvent::Error { .. }))
    );
    assert!(
        matches!(
            done(&events),
            AgentEvent::Done {
                stop_reason: StopReason::Interrupted,
                num_turns: 0,
                is_error: false,
                error: None,
                ..
            }
        ),
        "the interrupted pre-dispatch turn has a real, non-error terminal: {events:?}"
    );
    assert!(
        staging.requests("turn/start").is_empty(),
        "no dispatch for the interrupted prompt"
    );
    assert!(
        staging.requests("turn/interrupt").is_empty(),
        "no cancel can precede a dispatch"
    );

    let next = send_bounded(&*session, TurnInput::text("again")).await;
    assert!(
        next.iter()
            .all(|event| !matches!(event, AgentEvent::Error { .. }))
    );
    assert!(
        matches!(
            done(&next),
            AgentEvent::Done {
                stop_reason: StopReason::Completed,
                is_error: false,
                error: None,
                ..
            }
        ),
        "a real second turn must complete, not merely be admitted: {next:?}"
    );
    assert_eq!(hooks.prompts.load(Ordering::SeqCst), 2);
    assert_eq!(hooks.dropped.load(Ordering::SeqCst), 1);
    assert_eq!(
        staging.requests("turn/start").len(),
        1,
        "only the second turn was dispatched"
    );
    assert!(staging.requests("turn/interrupt").is_empty());
    session.close().await.expect("close");
}

/// Abandon the OWNED future while the callback is pending and before any write.
/// This proves pre-dispatch RAII only; it does NOT claim an abandoned wire write,
/// stdin backpressure, a discarded returned EventStream, or post-send ownership.
#[tokio::test]
async fn dropping_send_turn_during_a_never_returning_hook_releases_the_slot() {
    let staging = Staging::new();
    let hooks = Arc::new(NeverAnswerFirstPrompt::new());
    let mut spec = staging.spec("plain");
    spec.hooks = Some(hooks.clone());
    let session = staging
        .provider()
        .open(spec)
        .await
        .expect("the session opens");

    let mut sending = Box::pin(session.send_turn(TurnInput::text("go")));
    wait_for_never_answering_hook(&hooks, sending.as_mut()).await;
    assert!(staging.requests("turn/start").is_empty());
    drop(sending);
    assert_eq!(
        hooks.dropped.load(Ordering::SeqCst),
        1,
        "drop reaches the pending callback"
    );
    assert!(
        staging.requests("turn/start").is_empty(),
        "drop before dispatch writes no prompt"
    );
    assert!(
        staging.requests("turn/interrupt").is_empty(),
        "drop alone is not a wire cancel"
    );

    let next = send_bounded(&*session, TurnInput::text("again")).await;
    assert!(
        next.iter()
            .all(|event| !matches!(event, AgentEvent::Error { .. }))
    );
    assert!(
        matches!(
            done(&next),
            AgentEvent::Done {
                stop_reason: StopReason::Completed,
                is_error: false,
                error: None,
                ..
            }
        ),
        "drop releases the reservation for a real second completed turn: {next:?}"
    );
    assert_eq!(hooks.prompts.load(Ordering::SeqCst), 2);
    assert_eq!(hooks.dropped.load(Ordering::SeqCst), 1);
    assert_eq!(staging.requests("turn/start").len(), 1);
    assert!(staging.requests("turn/interrupt").is_empty());
    session.close().await.expect("close");
}

/// Close also preempts the pending callback. Do NOT poll the send future while
/// close runs: the signal must still be observable when that future resumes.
#[tokio::test]
async fn closing_a_session_preempts_a_prompt_hook_that_never_returns() {
    let staging = Staging::new();
    let hooks = Arc::new(NeverAnswerFirstPrompt::new());
    let mut spec = staging.spec("plain");
    spec.hooks = Some(hooks.clone());
    let session = staging
        .provider()
        .open(spec)
        .await
        .expect("the session opens");
    let mut sending = Box::pin(session.send_turn(TurnInput::text("go")));
    wait_for_never_answering_hook(&hooks, sending.as_mut()).await;
    tokio::time::timeout(Duration::from_secs(5), session.close())
        .await
        .expect("close itself does not wait for the pending callback")
        .expect("close");
    let result = tokio::time::timeout(Duration::from_secs(2), sending.as_mut())
        .await
        .expect("close preempts the never-returning callback promptly");
    let error = result
        .err()
        .expect("a closed session cannot return a turn stream");
    assert_eq!(error, ProviderError::Closed);
    drop(sending);
    assert_eq!(hooks.dropped.load(Ordering::SeqCst), 1);
    assert_eq!(hooks.prompts.load(Ordering::SeqCst), 1);
    assert!(staging.requests("turn/start").is_empty());
    assert!(staging.requests("turn/interrupt").is_empty());
}

/// HOOKS-PARITE: an `interrupt` that lands while `user_prompt_submit` runs ends the
/// turn **before** any dispatch — no `turn/start`, no five-second wait for a turn id
/// that cannot exist — and the slot is released for the next turn.
#[tokio::test]
async fn an_interrupt_during_the_hook_ends_the_turn_without_any_rpc() {
    let staging = Staging::new();
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let hooks = Arc::new(LifecycleHooks {
        blocking: std::sync::atomic::AtomicBool::new(true),
        gate: Some(Arc::clone(&gate)),
        ..LifecycleHooks::default()
    });
    let mut spec = staging.spec("plain");
    spec.hooks = Some(hooks.clone());
    let session = staging
        .provider()
        .open(spec)
        .await
        .expect("the session opens");

    let sending = {
        let session = Arc::clone(&session);
        tokio::spawn(async move { session.send_turn(TurnInput::text("go")).await })
    };
    for _ in 0..400 {
        if hooks.prompts.load(Ordering::SeqCst) > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(hooks.prompts.load(Ordering::SeqCst), 1, "the hook ran");

    let started = std::time::Instant::now();
    session
        .interrupt(InterruptScope::TurnOnly)
        .await
        .expect("interrupt");
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "an interrupt before any dispatch must not wait for a turn id"
    );

    gate.add_permits(1);
    let stream = tokio::time::timeout(Duration::from_secs(10), sending)
        .await
        .expect("send_turn answers")
        .expect("the task did not panic")
        .expect("send_turn returns the reserved stream");
    let events = collect(stream).await;
    assert!(
        matches!(
            done(&events),
            AgentEvent::Done {
                stop_reason: StopReason::Interrupted,
                ..
            }
        ),
        "{events:?}"
    );
    assert!(
        staging.requests("turn/start").is_empty(),
        "a turn interrupted before dispatch sends no `turn/start`: {:?}",
        staging.requests("turn/start")
    );

    // The slot was released: the next turn is accepted (and dispatched).
    hooks.blocking.store(false, Ordering::SeqCst);
    let next = tokio::time::timeout(
        Duration::from_secs(10),
        session.send_turn(TurnInput::text("again")),
    )
    .await
    .expect("send_turn answers");
    let events = collect(next.expect("the next turn is admitted after the interrupt")).await;
    assert!(
        matches!(
            done(&events),
            AgentEvent::Done {
                stop_reason: StopReason::Completed,
                is_error: false,
                error: None,
                ..
            }
        ),
        "the newly admitted turn must really complete: {events:?}"
    );
    let _ = session.close().await;
}

#[tokio::test]
async fn the_session_start_context_is_consumed_once_even_when_the_turn_started_first() {
    let staging = Staging::new();
    let custom = staged_transcript(
        staging._cwd.path(),
        "started_before_reply_two_turns.jsonl",
        &[
            r#"{"op":"include","file":"prelude.jsonl"}"#,
            r#"{"op":"expect","method":"turn/start","defer":true,"defer_name":"t1"}"#,
            r#"{"op":"notify","method":"turn/started","params":{"threadId":"thr_fake1","turn":{"id":"turn_d1","status":"inProgress","items":[],"error":null}}}"#,
            r#"{"op":"notify","method":"item/completed","params":{"threadId":"thr_fake1","turnId":"turn_d1","item":{"type":"agentMessage","id":"msg_d1","text":"one"}}}"#,
            r#"{"op":"reply","name":"t1","result":{"turn":{"id":"turn_d1","status":"inProgress","items":[],"error":null}}}"#,
            r#"{"op":"notify","method":"turn/completed","params":{"threadId":"thr_fake1","turn":{"id":"turn_d1","status":"completed","items":[],"error":null}}}"#,
            r#"{"op":"expect","method":"turn/start","reply":{"turn":{"id":"turn_2","status":"inProgress","items":[],"error":null}}}"#,
            r#"{"op":"notify","method":"turn/started","params":{"threadId":"thr_fake1","turn":{"id":"turn_2","status":"inProgress","items":[],"error":null}}}"#,
            r#"{"op":"notify","method":"item/completed","params":{"threadId":"thr_fake1","turnId":"turn_2","item":{"type":"agentMessage","id":"msg_2","text":"two"}}}"#,
            r#"{"op":"notify","method":"turn/completed","params":{"threadId":"thr_fake1","turn":{"id":"turn_2","status":"completed","items":[],"error":null}}}"#,
        ],
    );
    let hooks = Arc::new(LifecycleHooks {
        session_context: Some("START-CTX".into()),
        ..LifecycleHooks::default()
    });
    let mut spec = staging.spec("plain");
    spec.env.set.insert(
        "FAKE_CODEX_TRANSCRIPT".to_owned(),
        custom.display().to_string(),
    );
    spec.hooks = Some(hooks.clone());
    let session = staging
        .provider()
        .open(spec)
        .await
        .expect("the session opens");

    let _ = send_bounded(&*session, TurnInput::text("go")).await;
    let _ = send_bounded(&*session, TurnInput::text("again")).await;

    let starts = staging.requests("turn/start");
    assert_eq!(starts.len(), 2, "two turns: {starts:?}");
    let first: Vec<&str> = starts[0]["params"]["input"]
        .as_array()
        .expect("input")
        .iter()
        .filter_map(|block| block["text"].as_str())
        .collect();
    assert_eq!(first.first(), Some(&"START-CTX"), "{first:?}");
    let second: Vec<&str> = starts[1]["params"]["input"]
        .as_array()
        .expect("input")
        .iter()
        .filter_map(|block| block["text"].as_str())
        .collect();
    assert!(
        !second.contains(&"START-CTX"),
        "the context is delivered once: {second:?}"
    );
    assert_eq!(hooks.session_starts.load(Ordering::SeqCst), 1);
    let _ = session.close().await;
}

/// HOOKS-PARITE: the turn's terminal can arrive BEFORE the deferred `turn/start`
/// answer. The dispatch ownership is distinct from the stream: admission stays refused
/// until the owner resolves, so a second turn cannot start (and replay `START-CTX`)
/// while the first one's answer is still outstanding. Once resolved, a real second turn
/// runs with a clean context.
#[tokio::test]
async fn a_terminal_before_the_deferred_answer_keeps_the_slot_and_the_context() {
    let staging = Staging::new();
    let gate = staging._cwd.path().join("reply-now");
    let wait = format!(r#"{{"op":"wait_file","path":"{}"}}"#, gate.display());
    let custom = staged_transcript(
        staging._cwd.path(),
        "terminal_before_reply.jsonl",
        &[
            r#"{"op":"include","file":"prelude.jsonl"}"#,
            r#"{"op":"expect","method":"turn/start","defer":true,"defer_name":"t1"}"#,
            r#"{"op":"notify","method":"turn/started","params":{"threadId":"thr_fake1","turn":{"id":"turn_d1","status":"inProgress","items":[],"error":null}}}"#,
            r#"{"op":"notify","method":"item/completed","params":{"threadId":"thr_fake1","turnId":"turn_d1","item":{"type":"agentMessage","id":"msg_d1","text":"one"}}}"#,
            r#"{"op":"notify","method":"turn/completed","params":{"threadId":"thr_fake1","turn":{"id":"turn_d1","status":"completed","items":[],"error":null}}}"#,
            // A BARRIER, not a delay: the client's inbox is ordered, so its answer to
            // this request proves the terminal above was already routed. The test waits
            // for that answer in the record (never a sleep).
            r#"{"op":"server_request","id":"sync-1","method":"fake/sync","params":{}}"#,
            r#"{"op":"await_response","id":"sync-1"}"#,
            wait.as_str(),
            r#"{"op":"reply","name":"t1","result":{"turn":{"id":"turn_d1","status":"inProgress","items":[],"error":null}}}"#,
            r#"{"op":"expect","method":"turn/start","reply":{"turn":{"id":"turn_2","status":"inProgress","items":[],"error":null}}}"#,
            r#"{"op":"notify","method":"turn/started","params":{"threadId":"thr_fake1","turn":{"id":"turn_2","status":"inProgress","items":[],"error":null}}}"#,
            r#"{"op":"notify","method":"item/completed","params":{"threadId":"thr_fake1","turnId":"turn_2","item":{"type":"agentMessage","id":"msg_2","text":"two"}}}"#,
            r#"{"op":"notify","method":"turn/completed","params":{"threadId":"thr_fake1","turn":{"id":"turn_2","status":"completed","items":[],"error":null}}}"#,
        ],
    );
    let hooks = Arc::new(LifecycleHooks {
        session_context: Some("START-CTX".into()),
        ..LifecycleHooks::default()
    });
    let mut spec = staging.spec("plain");
    spec.env.set.insert(
        "FAKE_CODEX_TRANSCRIPT".to_owned(),
        custom.display().to_string(),
    );
    spec.hooks = Some(hooks.clone());
    let session = staging
        .provider()
        .open(spec)
        .await
        .expect("the session opens");

    let first = {
        let session = Arc::clone(&session);
        tokio::spawn(async move { session.send_turn(TurnInput::text("go")).await })
    };
    for _ in 0..400 {
        if !staging.requests("turn/start").is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    // The terminal was ROUTED before the client answered the sync request (ordered
    // inbox): the check below is about the ownership, not about a terminal still in
    // flight — on a build without `owner_pending`, the slot would already be free.
    let mut synced = false;
    for _ in 0..400 {
        if staging
            .recorded()
            .iter()
            .any(|entry| entry["kind"] == "response" && entry["id"] == "sync-1")
        {
            synced = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(synced, "the terminal must be routed before the sync answer");

    // The terminal is processed; the `turn/start` answer is not. The owner still holds
    // the admission.
    let early = tokio::time::timeout(
        Duration::from_secs(5),
        session.send_turn(TurnInput::text("too early")),
    )
    .await
    .expect("send_turn answers");
    assert!(
        matches!(early, Err(ProviderError::TurnInProgress)),
        "a pending owner still holds the slot"
    );

    std::fs::write(&gate, b"go").expect("the gate is written");
    let stream = tokio::time::timeout(Duration::from_secs(10), first)
        .await
        .expect("the first send answers")
        .expect("the task did not panic")
        .expect("the first turn is accepted");
    let events = collect(stream).await;
    assert!(
        matches!(done(&events), AgentEvent::Done { .. }),
        "{events:?}"
    );

    // The owner resolved: a REAL second turn runs, and its input carries no START-CTX.
    let second = send_bounded(&*session, TurnInput::text("again")).await;
    match done(&second) {
        AgentEvent::Done {
            stop_reason,
            is_error,
            error,
            result_text,
            ..
        } => {
            // A real completed turn, never an error or a timeout dressed as a `done`.
            assert_eq!(*stop_reason, StopReason::Completed);
            assert!(!is_error);
            assert!(error.is_none(), "{error:?}");
            assert_eq!(result_text.as_deref(), Some("two"));
        },
        other => panic!("expected a completed `done`, got {other:?}"),
    }
    let starts = staging.requests("turn/start");
    assert_eq!(starts.len(), 2, "one turn per admission: {starts:?}");
    let second_input: Vec<&str> = starts[1]["params"]["input"]
        .as_array()
        .expect("input")
        .iter()
        .filter_map(|block| block["text"].as_str())
        .collect();
    assert!(
        !second_input.contains(&"START-CTX"),
        "the context is not replayed: {second_input:?}"
    );
    let _ = session.close().await;
}

/// HOOKS-PARITE: a malformed `turn/start` answer after dispatch is INDETERMINATE. No
/// newer turn was admitted while the owner was pending, so closing the session corrupts
/// nobody — and a later `send_turn` is refused (`Closed`), never silently admitted on an
/// unknown slot.
#[tokio::test]
async fn a_malformed_deferred_answer_closes_the_session_without_admitting_another_turn() {
    let staging = Staging::new();
    let gate = staging._cwd.path().join("reply-now");
    let wait = format!(r#"{{"op":"wait_file","path":"{}"}}"#, gate.display());
    let custom = staged_transcript(
        staging._cwd.path(),
        "malformed_reply.jsonl",
        &[
            r#"{"op":"include","file":"prelude.jsonl"}"#,
            r#"{"op":"expect","method":"turn/start","defer":true,"defer_name":"t1"}"#,
            r#"{"op":"notify","method":"turn/started","params":{"threadId":"thr_fake1","turn":{"id":"turn_d1","status":"inProgress","items":[],"error":null}}}"#,
            wait.as_str(),
            r#"{"op":"reply","name":"t1","result":{"turn":{}}}"#,
        ],
    );
    let mut spec = staging.spec("plain");
    spec.env.set.insert(
        "FAKE_CODEX_TRANSCRIPT".to_owned(),
        custom.display().to_string(),
    );
    let session = staging
        .provider()
        .open(spec)
        .await
        .expect("the session opens");
    let first = {
        let session = Arc::clone(&session);
        tokio::spawn(async move { session.send_turn(TurnInput::text("go")).await })
    };
    for _ in 0..400 {
        if !staging.requests("turn/start").is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let early = tokio::time::timeout(
        Duration::from_secs(5),
        session.send_turn(TurnInput::text("too early")),
    )
    .await
    .expect("send_turn answers");
    assert!(matches!(early, Err(ProviderError::TurnInProgress)));

    std::fs::write(&gate, b"go").expect("the gate is written");
    let outcome = tokio::time::timeout(Duration::from_secs(10), first)
        .await
        .expect("the send answers")
        .expect("the task did not panic");
    assert!(outcome.is_err(), "a malformed answer is not a turn");

    let later = tokio::time::timeout(
        Duration::from_secs(5),
        session.send_turn(TurnInput::text("after")),
    )
    .await
    .expect("send_turn answers");
    assert!(
        matches!(later, Err(ProviderError::Closed)),
        "an unknown dispatch refuses the next admission"
    );
    let _ = session.close().await;
}
/// HOOKS-PARITE: a cancel never precedes the turn it cancels, and is tied to ITS turn.
/// The interrupt lands while `turn/start` is in flight (`Writing`), so the cancel must be
/// deferred to the owner: the record proves the turn first, the cancel second.
#[tokio::test]
async fn a_cancel_never_precedes_the_turn_it_cancels() {
    let staging = Staging::new();
    let gate = staging._cwd.path().join("reply-now");
    let wait = format!(r#"{{"op":"wait_file","path":"{}"}}"#, gate.display());
    let custom = staged_transcript(
        staging._cwd.path(),
        "interrupt_while_writing.jsonl",
        &[
            r#"{"op":"include","file":"prelude.jsonl"}"#,
            r#"{"op":"expect","method":"turn/start","defer":true,"defer_name":"t1"}"#,
            r#"{"op":"notify","method":"turn/started","params":{"threadId":"thr_fake1","turn":{"id":"turn_d1","status":"inProgress","items":[],"error":null}}}"#,
            wait.as_str(),
            r#"{"op":"reply","name":"t1","result":{"turn":{"id":"turn_d1","status":"inProgress","items":[],"error":null}}}"#,
            r#"{"op":"expect","method":"turn/interrupt","reply":{}}"#,
            r#"{"op":"notify","method":"turn/completed","params":{"threadId":"thr_fake1","turn":{"id":"turn_d1","status":"interrupted","items":[],"error":null}}}"#,
        ],
    );
    let mut spec = staging.spec("plain");
    spec.env.set.insert(
        "FAKE_CODEX_TRANSCRIPT".to_owned(),
        custom.display().to_string(),
    );
    let session = staging
        .provider()
        .open(spec)
        .await
        .expect("the session opens");
    let sending = {
        let session = Arc::clone(&session);
        tokio::spawn(async move { session.send_turn(TurnInput::text("go")).await })
    };
    for _ in 0..400 {
        if !staging.requests("turn/start").is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    // While the answer is deferred, `dispatch` is `Writing`: the cancel is deferred.
    session
        .interrupt(InterruptScope::TurnOnly)
        .await
        .expect("interrupt");
    std::fs::write(&gate, b"go").expect("the gate is written");
    let sent = tokio::time::timeout(Duration::from_secs(10), sending)
        .await
        .expect("the send answers")
        .expect("the task did not panic");
    assert!(
        sent.is_ok(),
        "the dispatch is accepted once the turn is real"
    );

    // The cancel exists (it was not silently dropped) and follows the turn.
    let mut order: Vec<String> = Vec::new();
    for _ in 0..400 {
        order = staging
            .recorded()
            .into_iter()
            .filter(|entry| entry["kind"] == "in")
            .filter_map(|entry| entry["method"].as_str().map(str::to_owned))
            .collect();
        if order.iter().any(|method| method == "turn/interrupt") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let turn = order.iter().position(|method| method == "turn/start");
    let cancel = order.iter().position(|method| method == "turn/interrupt");
    assert!(turn.is_some(), "the turn was written: {order:?}");
    assert!(cancel.is_some(), "the deferred cancel was sent: {order:?}");
    assert!(turn < cancel, "cancel before the turn: {order:?}");
    let _ = session.close().await;
}

// ---------------------------------------------------------------------------
// The reasoning effort (contract v13). Shapes from the 0.174.0 schema, not from a real turn.
// ---------------------------------------------------------------------------

/// A session of `turns` plain turns: the thread starts at `launch`, `model/list` answers
/// `models`, and the first turn is refused once when `refuse` says so.
fn effort_transcript(launch: Value, models: Value, turns: usize, refuse: bool) -> String {
    let mut lines = vec![
        json!({"op": "expect", "method": "initialize", "reply": {"userAgent": "fake_codex/0.174.0", "codexHome": "/fake", "platformFamily": "unix", "platformOs": "macos"}}),
        json!({"op": "expect_notification", "method": "initialized"}),
        json!({"op": "expect", "method": "thread/start", "reply": {"thread": {"id": "thr_1"}, "model": MODEL, "reasoningEffort": launch}}),
        json!({"op": "expect", "method": "model/list", "reply": {"data": models}}),
    ];
    if refuse {
        lines.push(json!({"op": "expect", "method": "turn/start", "error": {"code": -32602, "message": "unsupported effort"}}));
    }
    for index in 0..turns {
        let turn = json!({"id": format!("turn_{index}"), "status": "inProgress", "items": []});
        let mut end = turn.clone();
        end["status"] = json!("completed");
        lines.push(json!({"op": "expect", "method": "turn/start", "reply": {"turn": turn}}));
        lines.push(json!({"op": "notify", "method": "turn/started", "params": {"threadId": "thr_1", "turn": turn}}));
        lines.push(json!({"op": "notify", "method": "turn/completed", "params": {"threadId": "thr_1", "turn": end}}));
    }
    lines.push(json!({"op": "wait_eof"}));
    let lines: Vec<String> = lines.iter().map(Value::to_string).collect();
    lines.join("\n") + "\n"
}

fn effort_models(default: &str, efforts: &[&str]) -> Value {
    let efforts: Vec<Value> = efforts
        .iter()
        .map(|effort| json!({"reasoningEffort": effort, "description": ""}))
        .collect();
    json!([{"model": MODEL, "defaultReasoningEffort": default, "supportedReasoningEfforts": efforts}])
}

async fn open_effort(staging: &Staging, transcript: &str) -> Arc<dyn AgentSession> {
    let path = staging.home.path().join("effort.jsonl");
    std::fs::write(&path, transcript).expect("the transcript is written");
    let mut spec = staging.spec("plain");
    spec.env.set.insert(
        "FAKE_CODEX_TRANSCRIPT".to_owned(),
        path.display().to_string(),
    );
    staging
        .provider()
        .open(spec)
        .await
        .expect("the session opens")
}

/// The effort notices of a turn: `kind` without its prefix, and the effort asked.
async fn effort_said(session: &dyn AgentSession) -> Vec<(String, Value)> {
    send_bounded(session, TurnInput::text("go"))
        .await
        .into_iter()
        .filter_map(|event| match event {
            AgentEvent::ProviderNotice { kind, data } => {
                let kind = kind.strip_prefix("reasoning_effort_")?.to_owned();
                let asked = data
                    .get("requested")
                    .or_else(|| data.get("reasoning_effort"));
                assert_eq!(data["provider"], "codex");
                assert!(
                    data.get("applied").is_none_or(Value::is_null),
                    "never read back"
                );
                Some((kind, asked.cloned().unwrap_or_default()))
            },
            _ => None,
        })
        .collect()
}

fn efforts_sent(staging: &Staging) -> Vec<Option<String>> {
    staging
        .requests("turn/start")
        .iter()
        .map(|request| request["params"]["effort"].as_str().map(str::to_owned))
        .collect()
}

#[tokio::test]
async fn an_effort_goes_on_turn_start_and_the_way_back_is_the_launch_level() {
    let staging = Staging::new();
    let models = effort_models("medium", &["low", "medium", "high", "xhigh"]);
    let session = open_effort(&staging, &effort_transcript(json!("low"), models, 5, false)).await;
    assert!(session.capabilities().reasoning_effort);
    assert!(effort_said(&*session).await.is_empty());
    session
        .set_reasoning_effort(Some(ReasoningEffort::Xhigh))
        .await
        .unwrap();
    assert_eq!(
        effort_said(&*session).await,
        [("applied".to_owned(), json!("xhigh"))]
    );
    assert!(effort_said(&*session).await.is_empty(), "nothing changed");
    session.set_reasoning_effort(None).await.unwrap();
    assert_eq!(
        effort_said(&*session).await,
        [("applied".to_owned(), Value::Null)]
    );
    assert!(effort_said(&*session).await.is_empty());
    session.close().await.unwrap();
    // The server keeps a level until another replaces it: `low`, the launch's, is written
    // once, and a turn nobody asked anything of carries no key at all.
    let sent = efforts_sent(&staging);
    let sent: Vec<Option<&str>> = sent.iter().map(Option::as_deref).collect();
    assert_eq!(
        sent,
        [None, Some("xhigh"), Some("xhigh"), Some("low"), None]
    );
    let first = &staging.requests("turn/start")[0]["params"];
    assert!(first.get("effort").is_none(), "{first}");
}

#[tokio::test]
async fn an_effort_codex_refuses_does_not_fail_the_turn() {
    let staging = Staging::new();
    // No description of the model: the level is sent, the server refuses the turn.
    let session = open_effort(
        &staging,
        &effort_transcript(Value::Null, json!([]), 1, true),
    )
    .await;
    session
        .set_reasoning_effort(Some(ReasoningEffort::Max))
        .await
        .unwrap();
    let said = effort_said(&*session).await;
    assert_eq!(said, [("ignored".to_owned(), json!("max"))]);
    session.close().await.unwrap();
    assert_eq!(efforts_sent(&staging), [Some("max".to_owned()), None]);
}

// The fake's sync response proves the terminal was routed before the retry answered.
#[tokio::test]
async fn a_refused_effort_belongs_to_the_turn_even_when_its_terminal_precedes_the_retry_reply() {
    let staging = Staging::new();
    let setup = effort_transcript(Value::Null, json!([]), 0, true);
    let mut transcript = setup.lines().take(5).collect::<Vec<_>>().join("\n");
    transcript.push_str(r#"
{"op":"expect","method":"turn/start","defer":true,"defer_name":"retry"}
{"op":"notify","method":"turn/started","params":{"threadId":"thr_1","turn":{"id":"t","status":"inProgress","items":[]}}}
{"op":"notify","method":"turn/completed","params":{"threadId":"thr_1","turn":{"id":"t","status":"completed","items":[]}}}
{"op":"server_request","id":"sync","method":"fake/sync","params":{}}
{"op":"await_response","id":"sync"}
{"op":"reply","name":"retry","result":{"turn":{"id":"t","status":"inProgress","items":[]}}}
{"op":"wait_eof"}
"#);
    let session = open_effort(&staging, &transcript).await;
    session
        .set_reasoning_effort(Some(ReasoningEffort::Max))
        .await
        .unwrap();
    assert_eq!(
        effort_said(&*session).await,
        [("ignored".to_owned(), json!("max"))]
    );
    session.close().await.unwrap();
}

#[tokio::test]
async fn a_codex_model_listed_without_effort_does_not_declare_it_and_gets_none() {
    let staging = Staging::new();
    let session = open_effort(
        &staging,
        &effort_transcript(Value::Null, effort_models("none", &[]), 1, false),
    )
    .await;
    assert!(!session.capabilities().reasoning_effort);
    session
        .set_reasoning_effort(Some(ReasoningEffort::High))
        .await
        .expect("kept: the model may change");
    assert_eq!(
        effort_said(&*session).await,
        [("ignored".to_owned(), json!("high"))]
    );
    session.close().await.unwrap();
    assert_eq!(efforts_sent(&staging), [None]);
}
