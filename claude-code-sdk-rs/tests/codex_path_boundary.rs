//! HOST-TOOLCHAIN secret/PATH boundary, measured against `fake_codex` (review of 094da84e).
//!
//! PROVES, with a shim `codex` in front of the real `fake_codex` (no real `codex`, no account):
//! * the preflight (`codex --version`) and the `app-server` run the SAME FROZEN program: a
//!   relative `bin` in the session PATH resolves against the launch cwd (B), so the B shim runs
//!   twice and never the A one — even when an MCP server requests its own PATH;
//! * an env-based shim interpreter also stays on the launch PATH, while the two server PATHs
//!   are carried separately by the thread/start and thread/resume RPCs;
//! * the preflight sees NO MCP credential (a synthetic canary name is dumped absent), while the
//!   app-server sees it (dumped present) — `split_launch_env` keeps the token out of `--version`.
//!
//! The shim writes only the NAMES of its environment variables (never a value), and forwards the
//! `app-server` protocol to `fake_codex` so the turn still completes.

#![cfg(unix)]

use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use nexus_claude::agent::{
    AgentEvent, AgentProvider, AgentSession, CostBasis, McpServerSpec, ModelPrice, PolicyMode,
    ProviderKind, ResumeToken, SessionSpec, StopReason, ToolPolicy, TurnInput,
};
use nexus_claude::providers::codex::{CodexConfig, CodexProvider, MIN_APP_SERVER_VERSION};
use serde_json::{Value, json};
use tempfile::TempDir;

const FAKE: &str = env!("CARGO_BIN_EXE_fake_codex");
const MODEL: &str = "gpt-fake";

fn transcript(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/transcripts/codex")
        .join(MIN_APP_SERVER_VERSION)
        .join("sessions")
        .join(format!("{name}.jsonl"))
}

fn price() -> ModelPrice {
    ModelPrice {
        input_per_mtok: 1.0,
        output_per_mtok: 2.0,
        cache_read_per_mtok: Some(0.5),
        cache_write_per_mtok: None,
    }
}

/// A `codex` shim: on `--version` it dumps the NAMES of its env to `$NEXUS_DUMP_VERSION` and
/// echoes 0.200.0; otherwise it dumps to `$NEXUS_DUMP_APP` and `exec`s the real fake. Every run
/// appends `marker` to `$NEXUS_MARKER`, so the test sees which binary the harness chose.
fn write_shim(marker: &str, path: &Path) {
    let body = format!(
        "#!/bin/sh\ncase \" $* \" in\n  *--version*) env | sed 's/=.*//' > \"$NEXUS_DUMP_VERSION\" 2>/dev/null; echo {marker} >> \"$NEXUS_MARKER\"; echo 0.200.0 ;;\n  *) env | sed 's/=.*//' > \"$NEXUS_DUMP_APP\" 2>/dev/null; echo {marker} >> \"$NEXUS_MARKER\"; exec \"$FAKE_CODEX\" \"$@\" ;;\nesac\n"
    );
    std::fs::write(path, body).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

struct Bound {
    home: TempDir,
    b: TempDir, // the launch cwd
    a: TempDir, // an absolute dir listed after the relative `bin`
    record: PathBuf,
    marker: PathBuf,
    version_dump: PathBuf,
    app_dump: PathBuf,
}

impl Bound {
    fn new() -> Self {
        let home = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        let a = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(b.path().join("bin")).unwrap();
        write_shim("B", &b.path().join("bin").join("codex"));
        write_shim("A", &a.path().join("codex"));
        let record = b.path().join("record.jsonl");
        let marker = b.path().join("marker");
        let version_dump = b.path().join("version.names");
        let app_dump = b.path().join("app.names");
        Bound {
            home,
            b,
            a,
            record,
            marker,
            version_dump,
            app_dump,
        }
    }

    fn config(&self) -> CodexConfig {
        let mut config = CodexConfig::new("codex-test");
        config.program = "codex".into(); // bare -> resolved from the session PATH, frozen once
        config.codex_home = self.home.path().join("codex-home").to_path_buf();
        config.default_model = Some(MODEL.to_owned());
        config.cost_basis = CostBasis::Priced;
        config.prices = nexus_claude::model::PriceTable::new().with(MODEL, price());
        config
    }

    fn provider(&self) -> CodexProvider {
        CodexProvider::new(self.config())
    }

    fn spec(&self, mcp_env: BTreeMap<String, String>) -> SessionSpec {
        let mut spec = SessionSpec::new(self.b.path());
        spec.model = Some(MODEL.to_owned());
        spec.policy = ToolPolicy::new(PolicyMode::AutoEdits);
        // Relative `bin` (resolves against cwd B) then the absolute A dir, then the shell tools.
        spec.env.set.insert(
            "PATH".to_string(),
            format!("bin:{}:/usr/bin:/bin", self.a.path().display()),
        );
        spec.env
            .set
            .insert("FAKE_CODEX".to_string(), FAKE.to_string());
        spec.env.set.insert(
            "FAKE_CODEX_TRANSCRIPT".to_string(),
            transcript("plain").display().to_string(),
        );
        spec.env.set.insert(
            "FAKE_CODEX_RECORD".to_string(),
            self.record.display().to_string(),
        );
        spec.env.set.insert(
            "NEXUS_DUMP_VERSION".to_string(),
            self.version_dump.display().to_string(),
        );
        spec.env.set.insert(
            "NEXUS_DUMP_APP".to_string(),
            self.app_dump.display().to_string(),
        );
        spec.env.set.insert(
            "NEXUS_MARKER".to_string(),
            self.marker.display().to_string(),
        );
        spec.mcp_servers.insert(
            "canary".to_string(),
            McpServerSpec::Stdio {
                command: "/bin/true".to_string(),
                args: Vec::new(),
                env: mcp_env,
            },
        );
        spec
    }

    fn assert_boundary(&self) {
        let version = std::fs::read_to_string(&self.version_dump)
            .expect("the real preflight must have produced its environment-name dump");
        assert!(version.lines().any(|name| name == "FAKE_CODEX"));
        assert!(!version.lines().any(|name| name == "NEXUS_MCP_CANARY"));
        let app = std::fs::read_to_string(&self.app_dump)
            .expect("the app-server must have produced its environment-name dump");
        assert!(app.lines().any(|name| name == "NEXUS_MCP_CANARY"));
        let marker = std::fs::read_to_string(&self.marker).expect("both launches are recorded");
        assert_eq!(
            marker.lines().collect::<Vec<_>>(),
            vec!["B", "B"],
            "the preflight and app-server must each run the frozen B shim exactly once"
        );
    }
}

async fn one_turn(session: &dyn AgentSession) {
    let mut stream = session
        .send_turn(TurnInput::text("go"))
        .await
        .expect("send_turn");
    use futures::StreamExt;
    let mut completed = 0;
    while let Some(event) = tokio::time::timeout(std::time::Duration::from_secs(10), stream.next())
        .await
        .expect("the fake stream must make progress")
    {
        match event {
            AgentEvent::Done { stop_reason, .. } => {
                assert_eq!(stop_reason, StopReason::Completed);
                completed += 1;
            },
            AgentEvent::Error { .. } => panic!("a fake Error is not a completed turn"),
            _ => {},
        }
    }
    assert_eq!(completed, 1, "exactly one completed fake turn");
}

/// Case 1: the preflight and the app-server run the SAME frozen program (B, from the relative
/// `bin` + cwd B), the preflight sees NO MCP credential, the app-server sees it.
#[cfg(unix)]
#[tokio::test]
async fn the_preflight_and_app_server_run_the_same_frozen_program_and_split_the_mcp_env() {
    let bound = Bound::new();
    let mut canary = BTreeMap::new();
    canary.insert("NEXUS_MCP_CANARY".to_string(), "invented-token".to_string());
    let session = bound
        .provider()
        .open(bound.spec(canary))
        .await
        .expect("opens");
    one_turn(&*session).await;
    session.close().await.unwrap();

    bound.assert_boundary();
    let entries: Vec<Value> = std::fs::read_to_string(&bound.record)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let start = entries
        .iter()
        .find(|entry| entry["kind"] == "in" && entry["method"] == "thread/start")
        .unwrap();
    assert!(
        start["params"].get("config").is_none(),
        "empty config is omitted, not null"
    );
}

/// Case 2: the MCP server requests `PATH` A, but the harness stays on the frozen B — and the
/// preflight still never sees the MCP credential.
#[cfg(unix)]
#[tokio::test]
async fn an_mcp_path_override_does_not_swap_the_harness_binary() {
    let bound = Bound::new();
    let mut mcp = BTreeMap::new();
    mcp.insert("NEXUS_MCP_CANARY".to_string(), "invented-token".to_string());
    mcp.insert(
        "PATH".to_string(),
        format!("{}:/usr/bin:/bin", bound.a.path().display()),
    );
    let session = bound.provider().open(bound.spec(mcp)).await.expect("opens");
    one_turn(&*session).await;
    session.close().await.unwrap();

    bound.assert_boundary();
}

/// The fake records delivery, not execution of MCP children. Real local 0.162.1 MCP
/// startup and fresh-process resume of server-stored SYNTHETIC history were measured separately.
/// A real model conversation, Windows and account-backed tools remain unmeasured.
#[tokio::test]
async fn distinct_server_paths_reach_both_open_and_resume_without_changing_cli_overrides() {
    for (resuming, method, fixture) in [
        (false, "thread/start", "plain"),
        (true, "thread/resume", "reprise"),
    ] {
        let bound = Bound::new();
        let first = bound.a.path().join("server-one").display().to_string();
        let second = bound.a.path().join("server-two").display().to_string();
        let mut spec = bound.spec(BTreeMap::from([
            ("PATH".to_owned(), first.clone()),
            ("NEXUS_MCP_CANARY".to_owned(), "invented-token".to_owned()),
        ]));
        spec.mcp_servers.insert(
            "other".to_owned(),
            McpServerSpec::Stdio {
                command: "/bin/true".to_owned(),
                args: Vec::new(),
                env: BTreeMap::from([("PATH".to_owned(), second.clone())]),
            },
        );
        spec.env.set.insert(
            "FAKE_CODEX_TRANSCRIPT".to_owned(),
            transcript(fixture).display().to_string(),
        );
        let provider = bound.provider();
        let session = if resuming {
            let token = ResumeToken::new(ProviderKind::Codex, 1, json!({"thread_id": "thr_prev"}));
            provider.resume(spec, token).await.expect("fake resume")
        } else {
            provider.open(spec).await.expect("fake open")
        };
        one_turn(&*session).await;
        session.close().await.expect("close fake Codex");
        bound.assert_boundary();
        let entries: Vec<Value> = std::fs::read_to_string(&bound.record)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let requests: Vec<_> = entries
            .iter()
            .filter(|entry| entry["kind"] == "in" && entry["method"] == method)
            .collect();
        assert_eq!(requests.len(), 1);
        assert_eq!(
            requests[0]["params"]["config"],
            json!({
                "mcp_servers.canary.env.PATH": first,
                "mcp_servers.other.env.PATH": second,
            }),
            "both paths must be delivered as dotted leaves on {method}",
        );
        let start = entries
            .iter()
            .find(|entry| entry["kind"] == "start")
            .unwrap();
        let argv = start["argv"]
            .as_array()
            .unwrap()
            .iter()
            .map(|arg| arg.as_str().unwrap())
            .collect::<Vec<_>>()
            .join("\n");
        for value in [first.as_str(), second.as_str(), "invented-token"] {
            assert!(!argv.contains(value), "scoped values must stay off argv");
        }
        assert!(argv.contains("mcp_servers.canary.command"));
        assert!(argv.contains("mcp_servers.other.command"));
        assert!(argv.contains("mcp_servers.canary.env_vars=[\"NEXUS_MCP_CANARY\"]"));
        assert!(!argv.contains("mcp_servers.other.env_vars="));
        assert!(argv.contains("NEXUS_MCP_CANARY"));
        assert!(!argv.contains("env_vars=[\"PATH\"]"));
    }
}

/// The shim identity alone is insufficient for `#!/usr/bin/env ...`: MCP PATH
/// must not select a different interpreter after a successful version preflight.
/// Shim, cwd, canary and completed-turn checks precede the interpreter gate.
fn write_path_interpreter(path: &Path, identity: &str) {
    let body = format!(
        r#"#!/bin/sh
case " $* " in
  *--version*) phase=version ;;
  *) phase=app ;;
esac
printf '%s:%s\n' "$phase" "{identity}" >> "$NEXUS_INTERPRETER_MARKER"
printf '%s\n' "$1" >> "$NEXUS_INTERPRETER_PROGRAM"
/bin/pwd -P >> "$NEXUS_INTERPRETER_CWD"
exec /bin/sh "$@"
"#
    );
    std::fs::write(path, body).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

#[tokio::test]
async fn an_mcp_path_override_does_not_swap_the_harness_interpreter() {
    const INTERPRETER: &str = "nexus-codex-fixture-interpreter";
    let bound = Bound::new();
    let shim = bound.b.path().join("bin/codex");
    let shim_body = std::fs::read_to_string(&shim).unwrap();
    assert!(shim_body.starts_with("#!/bin/sh\n"));
    std::fs::write(
        &shim,
        shim_body.replacen("#!/bin/sh\n", &format!("#!/usr/bin/env {INTERPRETER}\n"), 1),
    )
    .unwrap();
    write_path_interpreter(&bound.b.path().join("bin").join(INTERPRETER), "launch");
    write_path_interpreter(&bound.a.path().join(INTERPRETER), "mcp");

    let interpreter_marker = bound.b.path().join("interpreter.marker");
    let interpreter_program = bound.b.path().join("interpreter.program");
    let interpreter_cwd = bound.b.path().join("interpreter.cwd");
    let mut mcp = BTreeMap::new();
    mcp.insert("NEXUS_MCP_CANARY".to_owned(), "invented-token".to_owned());
    mcp.insert(
        "PATH".to_owned(),
        format!("{}:/usr/bin:/bin", bound.a.path().display()),
    );
    let mut spec = bound.spec(mcp);
    for (name, value) in [
        ("NEXUS_INTERPRETER_MARKER", &interpreter_marker),
        ("NEXUS_INTERPRETER_PROGRAM", &interpreter_program),
        ("NEXUS_INTERPRETER_CWD", &interpreter_cwd),
    ] {
        spec.env
            .set
            .insert(name.to_owned(), value.display().to_string());
    }
    let session = bound
        .provider()
        .open(spec)
        .await
        .expect("opens with fake Codex");
    let outcome = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        use futures::StreamExt;
        let mut stream = session
            .send_turn(TurnInput::text("go"))
            .await
            .expect("send_turn");
        let mut completed = 0;
        let mut errors = 0;
        while let Some(event) = stream.next().await {
            match event {
                AgentEvent::Done { stop_reason, .. } => {
                    assert_eq!(stop_reason, StopReason::Completed);
                    completed += 1;
                },
                AgentEvent::Error { .. } => errors += 1,
                _ => {},
            }
        }
        (completed, errors)
    })
    .await;
    session.close().await.expect("close fake Codex");
    let (completed, errors) = outcome.expect("fake turn terminates within 10 seconds");
    assert_eq!(completed, 1, "exactly one completed fake turn");
    assert_eq!(
        errors, 0,
        "no Error may substitute for a completed fake turn"
    );

    // These must pass BEFORE the causal interpreter gate: neither an unchanged
    // shim nor a valid answer/cwd/canary is proof of the same env interpreter.
    bound.assert_boundary();
    let actual_programs = std::fs::read_to_string(&interpreter_program).unwrap();
    assert_eq!(actual_programs.lines().count(), 2);
    let expected_shim = std::fs::canonicalize(&shim).unwrap();
    for actual in actual_programs.lines() {
        assert_eq!(std::fs::canonicalize(actual).unwrap(), expected_shim);
    }
    let actual_cwds = std::fs::read_to_string(&interpreter_cwd).unwrap();
    assert_eq!(actual_cwds.lines().count(), 2);
    let expected_cwd = std::fs::canonicalize(bound.b.path()).unwrap();
    for actual in actual_cwds.lines() {
        assert_eq!(std::fs::canonicalize(actual).unwrap(), expected_cwd);
    }
    let interpreters = std::fs::read_to_string(interpreter_marker).unwrap();
    assert_eq!(
        interpreters.lines().collect::<Vec<_>>(),
        vec!["version:launch", "app:launch"],
        "MCP PATH must not replace the harness interpreter after its version preflight"
    );
}
