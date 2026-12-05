//! The roots of a Codex session, measured against `fake_codex` (audit `401bf564`, HOST-ROOTS).
//!
//! THE DEFECT THIS FILE REPRODUCES. This installation's own project root is a symlink
//! (`.../project-orchestrator/backend` → the real tree). A session opened there was handed to
//! Codex as the ALIAS: `thread/start` carried the alias as its `cwd`, and `turn/start`'s
//! `writableRoots` named aliases too. A sandbox policy that names an alias does not describe
//! the paths the tools actually touch (the filesystem answers with the resolved path), so the
//! directory the person authorized looked unwritable — with nothing saying why.
//!
//! WHAT IS PROVEN HERE. Against the fake (no real `codex`, no paid turn):
//! * the effective working directory is what `thread/start` receives;
//! * `writableRoots` carries the effective working directory and the effective extra
//!   directories, in that order, and never an alias;
//! * an extra directory that does not resolve (absent, dangling alias) is NOT kept — a
//!   dangling alias must not become a grant the day its target appears;
//! * a working directory that does not resolve refuses the opening BY NAME.
//!
//! WHAT IS NOT PROVEN HERE. That a real `codex app-server` sandbox then accepts the writes:
//! `fake_codex` replays the protocol, it does not enforce a seatbelt profile. That end-to-end
//! proof needs a real Codex instance, and is tracked as a residual of HOST-ROOTS.

use std::path::{Path, PathBuf};

use nexus_claude::agent::{
    AgentProvider, AgentSession, CostBasis, ModelPrice, PolicyMode, ProviderError, SessionSpec,
    ToolPolicy, TurnInput,
};
use nexus_claude::providers::codex::{CodexConfig, CodexProvider, MIN_APP_SERVER_VERSION};
use serde_json::Value;
use tempfile::TempDir;

const FAKE: &str = env!("CARGO_BIN_EXE_fake_codex");
const MODEL: &str = "gpt-fake";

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

/// A tree with a REAL directory and an ALIAS of it, plus a home and a record file for the fake.
struct Bench {
    dir: TempDir,
    home: TempDir,
    record: PathBuf,
}

impl Bench {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("a temp dir");
        let home = tempfile::tempdir().expect("a temp dir");
        let record = dir.path().join("record.jsonl");
        Self { dir, home, record }
    }

    fn real(&self) -> PathBuf {
        let path = self
            .dir
            .path()
            .canonicalize()
            .expect("resolvable")
            .join("real");
        std::fs::create_dir_all(&path).expect("the real tree");
        path
    }

    /// A symlink. Unix only (a Windows symlink needs a privilege and its own call), so every
    /// test that needs one is gated instead of failing to compile there (review, P1).
    #[cfg(unix)]
    fn alias(&self, name: &str, target: &Path) -> PathBuf {
        let path = self
            .dir
            .path()
            .canonicalize()
            .expect("resolvable")
            .join(name);
        std::os::unix::fs::symlink(target, &path).expect("a symlink");
        path
    }

    fn provider(&self) -> CodexProvider {
        CodexProvider::new(config(&self.home.path().join("codex-home")))
    }

    fn spec(&self, cwd: &Path) -> SessionSpec {
        let mut spec = SessionSpec::new(cwd);
        spec.model = Some(MODEL.to_owned());
        spec.policy = ToolPolicy::new(PolicyMode::AutoEdits);
        spec.env.set.insert(
            "FAKE_CODEX_TRANSCRIPT".to_owned(),
            transcript("plain").display().to_string(),
        );
        spec.env.set.insert(
            "FAKE_CODEX_RECORD".to_owned(),
            self.record.display().to_string(),
        );
        spec
    }

    fn recorded(&self) -> Vec<Value> {
        std::fs::read_to_string(&self.record)
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .collect()
    }

    fn requests(&self, method: &str) -> Vec<Value> {
        self.recorded()
            .into_iter()
            .filter(|entry| entry["kind"] == "in" && entry["method"] == method)
            .collect()
    }
}

fn transcript(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/transcripts/codex")
        .join(MIN_APP_SERVER_VERSION)
        .join("sessions")
        .join(format!("{name}.jsonl"))
}

async fn one_turn(session: &dyn AgentSession) {
    let mut stream = session
        .send_turn(TurnInput::text("go"))
        .await
        .expect("send_turn");
    use futures::StreamExt;
    while let Some(_event) = stream.next().await {}
}

/// THE REPRODUCTION. A symlinked working directory is handed to the harness as what it
/// names — the real tree — and the alias never reaches the wire.
#[cfg(unix)]
#[tokio::test]
async fn a_symlinked_working_directory_reaches_codex_as_the_real_tree() {
    let bench = Bench::new();
    let real = bench.real();
    let alias = bench.alias("backend-alias", &real);
    let session = bench
        .provider()
        .open(bench.spec(&alias))
        .await
        .expect("opens");
    one_turn(&*session).await;
    session.close().await.unwrap();

    let thread = &bench.requests("thread/start")[0]["params"];
    assert_eq!(
        thread["cwd"].as_str(),
        Some(real.display().to_string().as_str()),
        "thread/start names the real tree, not the alias"
    );
    let text = std::fs::read_to_string(&bench.record).unwrap_or_default();
    assert!(
        !text.contains("backend-alias"),
        "no alias reached the wire: {text}"
    );
}

/// The extra directories are effective too, and their order is the one the host gives.
#[cfg(unix)]
#[tokio::test]
async fn writable_roots_carry_the_effective_directories() {
    let bench = Bench::new();
    let real = bench.real();
    let alias = bench.alias("backend-alias", &real);
    let extra_real = real.join("extra");
    std::fs::create_dir_all(&extra_real).expect("the extra directory");
    let extra_alias = bench.alias("extra-alias", &extra_real);
    let mut spec = bench.spec(&alias);
    spec.extra_dirs = vec![extra_alias];
    let session = bench.provider().open(spec).await.expect("opens");
    one_turn(&*session).await;
    session.close().await.unwrap();

    let turn = &bench.requests("turn/start")[0]["params"];
    let roots: Vec<&str> = turn["sandboxPolicy"]["writableRoots"]
        .as_array()
        .expect("workspace-write names its roots")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert_eq!(
        roots,
        vec![
            real.display().to_string().as_str(),
            extra_real.display().to_string().as_str()
        ],
        "the sandbox is given the directories tools actually write"
    );
}

/// An extra directory that does not resolve is NOT kept: not today (nothing is there) and
/// not later (the dangling alias would become a silent grant when its target appears).
#[cfg(unix)]
#[tokio::test]
async fn a_dangling_extra_directory_is_never_a_writable_root() {
    let bench = Bench::new();
    let real = bench.real();
    let missing = real.join("not-yet");
    let dangling = bench.alias("later-alias", &missing);
    let mut spec = bench.spec(&real);
    spec.extra_dirs = vec![dangling.clone()];
    let session = bench.provider().open(spec).await.expect("still opens");
    one_turn(&*session).await;
    session.close().await.unwrap();

    let turn = &bench.requests("turn/start")[0]["params"];
    let roots = turn["sandboxPolicy"]["writableRoots"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert!(
        !roots
            .iter()
            .any(|root| root.as_str() == Some(dangling.display().to_string().as_str())),
        "a dangling alias grants nothing: {roots:?}"
    );
    let text = std::fs::read_to_string(&bench.record).unwrap_or_default();
    assert!(
        !text.contains("later-alias"),
        "no dangling alias on the wire"
    );
}

/// A working directory that cannot be resolved refuses the opening, BY NAME, before any
/// process exists — a lexical reading must never stand in for a directory that is not there.
#[cfg(unix)]
#[tokio::test]
async fn an_unresolvable_working_directory_is_refused_by_name() {
    let bench = Bench::new();
    let real = bench.real();
    let dangling = bench.alias("gone-alias", &real.join("absent"));
    let error = bench
        .provider()
        .open(bench.spec(&dangling))
        .await
        .err()
        .expect("refused");
    assert!(
        matches!(error, ProviderError::InvalidRequest { .. }),
        "{error:?}"
    );
    let message = error.to_string();
    assert!(message.contains("gone-alias"), "{message}");
    assert!(
        bench.recorded().is_empty(),
        "nothing was started: no handshake reached the fake"
    );
}

/// An absent working directory is refused BY NAME on every platform (no symlink needed): no
/// sandbox can describe a directory that is not there, and nothing is started.
#[tokio::test]
async fn an_absent_working_directory_is_refused_by_name() {
    let bench = Bench::new();
    let missing = bench
        .dir
        .path()
        .canonicalize()
        .expect("resolvable")
        .join("not-there");
    let error = bench
        .provider()
        .open(bench.spec(&missing))
        .await
        .err()
        .expect("refused");
    assert!(
        matches!(error, ProviderError::InvalidRequest { .. }),
        "{error:?}"
    );
    assert!(error.to_string().contains("not-there"), "{error}");
    assert!(
        bench.recorded().is_empty(),
        "nothing was started: no handshake reached the fake"
    );
}

/// A relative extra directory means "relative to where this session works", never relative to
/// the process that launched the harness (review, P2).
#[tokio::test]
async fn a_relative_extra_directory_is_resolved_against_the_session() {
    let bench = Bench::new();
    let real = bench.real();
    let shared = real.join("shared");
    std::fs::create_dir_all(&shared).expect("the extra directory");
    let mut spec = bench.spec(&real);
    spec.extra_dirs = vec![PathBuf::from("shared")];
    let session = bench.provider().open(spec).await.expect("opens");
    one_turn(&*session).await;
    session.close().await.unwrap();

    let turn = &bench.requests("turn/start")[0]["params"];
    let roots: Vec<&str> = turn["sandboxPolicy"]["writableRoots"]
        .as_array()
        .expect("workspace-write names its roots")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert_eq!(
        roots,
        vec![
            real.display().to_string().as_str(),
            shared
                .canonicalize()
                .unwrap()
                .display()
                .to_string()
                .as_str()
        ],
        "the relative directory is the session's, not the launcher's"
    );
}
