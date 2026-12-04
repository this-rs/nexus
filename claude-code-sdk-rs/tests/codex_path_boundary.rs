//! HOST-TOOLCHAIN secret/PATH boundary, measured against `fake_codex` (review of 094da84e).
//!
//! PROVES, with a shim `codex` in front of the real `fake_codex` (no real `codex`, no account):
//! * the preflight (`codex --version`) and the `app-server` run the SAME FROZEN program: a
//!   relative `bin` in the session PATH resolves against the launch cwd (B), so the B shim runs
//!   twice and never the A one — even when the MCP env overrides `PATH` to A afterwards;
//! * the preflight sees NO MCP credential (a synthetic canary name is dumped absent), while the
//!   app-server sees it (dumped present) — `split_launch_env` keeps the token out of `--version`.
//!
//! The shim writes only the NAMES of its environment variables (never a value), and forwards the
//! `app-server` protocol to `fake_codex` so the turn still completes.

use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use nexus_claude::agent::{
    AgentProvider, AgentSession, CostBasis, McpServerSpec, ModelPrice, PolicyMode, SessionSpec,
    ToolPolicy, TurnInput,
};
use nexus_claude::providers::codex::{CodexConfig, CodexProvider, MIN_APP_SERVER_VERSION};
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

    fn marker_text(&self) -> String {
        std::fs::read_to_string(&self.marker).unwrap_or_default()
    }
}

async fn one_turn(session: &dyn AgentSession) {
    let mut stream = session
        .send_turn(TurnInput::text("go"))
        .await
        .expect("send_turn");
    use futures::StreamExt;
    while let Some(_event) = stream.next().await {}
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

    let version = std::fs::read_to_string(&bound.version_dump).unwrap_or_default();
    assert!(
        !version.contains("NEXUS_MCP_CANARY"),
        "the preflight must not see the MCP credential: {version:?}"
    );
    let app = std::fs::read_to_string(&bound.app_dump).unwrap_or_default();
    assert!(
        app.contains("NEXUS_MCP_CANARY"),
        "the app-server must see it: {app:?}"
    );
    let marker = bound.marker_text();
    assert!(
        !marker.contains('A'),
        "the harness must stay frozen on B: {marker:?}"
    );
    assert!(
        marker.contains('B'),
        "the B shim ran (version + app): {marker:?}"
    );
}

/// Case 2: the MCP env overrides `PATH` to A, but the harness stays on the frozen B — and the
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

    let marker = bound.marker_text();
    assert!(
        !marker.contains('A'),
        "the app-server must stay on the frozen B even with mcp PATH=A: {marker:?}"
    );
    assert!(marker.contains('B'), "the B shim ran: {marker:?}");
    let version = std::fs::read_to_string(&bound.version_dump).unwrap_or_default();
    assert!(
        !version.contains("NEXUS_MCP_CANARY"),
        "the preflight never gets the MCP credential: {version:?}"
    );
}
