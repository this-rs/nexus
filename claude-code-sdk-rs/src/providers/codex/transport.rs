//! The `codex app-server` process: launched through the single launcher
//! ([`isolated_command_in`]), JSONL on stdio, request/response correlation, and a
//! shutdown that kills the whole process tree.
//!
//! One process per session. The reader task parses every line: a response goes to
//! the waiting request, anything else (notification, server request) goes to the
//! session's pump as an [`Inbound`]; the end of stdout is [`Inbound::Closed`].
//!
//! # Killing the tree
//!
//! The child is its own process group leader (`process_group(0)`), and
//! [`Process::shutdown`] first reads the child's descendants from the process
//! table, then sends `SIGKILL` to each of them and to the group, then to the child
//! itself. The group catches what the child spawned and left in it; the table
//! catches what moved to another group or session on the way (the Codex sandbox
//! and the MCP servers it starts may do either).

use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use serde_json::Value;
use tokio::io::AsyncWriteExt;
use tokio::process::{Child, ChildStdin, ChildStdout};
use tokio::sync::{mpsc, oneshot};

use super::wire::{self, Frame, RpcError};
use crate::agent::{ProviderError, redact};
use crate::providers::claude_code::cancel;
use crate::providers::lines::{
    BoundedLines, Line, response_id_in_head, too_long_answer_error, too_long_error,
};
use crate::transport::spawn::{EnvPolicy, LaunchContext, isolated_command_in};

/// What the reader hands the session.
#[derive(Debug)]
pub enum Inbound {
    /// A notification.
    Notification {
        /// Method.
        method: String,
        /// Parameters.
        params: Value,
    },
    /// A request the server expects an answer to.
    Request {
        /// Id, echoed untouched in the answer.
        id: Value,
        /// Method.
        method: String,
        /// Parameters.
        params: Value,
    },
    /// A line that is not a JSON-RPC message (counted, never fatal).
    Malformed(String),
    /// The process is gone.
    Closed {
        /// Exit code, when it exited by itself.
        code: Option<i32>,
    },
}

/// How to start a process.
pub struct Launch {
    /// Program.
    pub program: PathBuf,
    /// Arguments, secrets excluded.
    pub args: Vec<String>,
    /// What to inherit from the host.
    pub env_policy: EnvPolicy,
    /// Variables set explicitly, **after** the allowlist: the instance's own
    /// (`CODEX_HOME`), the session's (`SessionSpec::env.set`), MCP credentials
    /// (by name, for `env_vars`) and `CODEX_API_KEY`.
    pub env: Vec<(String, String)>,
    /// Working directory.
    pub cwd: PathBuf,
}

/// What a pending request is woken with: the server's answer (a result or its JSON-RPC
/// error), or the transport's own failure to deliver it (an answer past the line bound).
type Waiting = oneshot::Sender<Result<Result<Value, RpcError>, ProviderError>>;

/// How a request ended, when the difference matters (see
/// [`Process::request_classified`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestFailure {
    /// The request never left this process.
    NotWritten,
    /// The server answered with an error: it never ran the call.
    Refused,
    /// The outcome is unknown: a timeout, a dead reader, a partial write. The call may
    /// be running.
    Indeterminate,
}

/// A running `codex app-server`.
pub struct Process {
    stdin: tokio::sync::Mutex<Option<ChildStdin>>,
    /// The requests waiting for an answer, each with its method (named in the error
    /// when its answer is dropped).
    pending: Mutex<HashMap<i64, (String, Waiting)>>,
    next_id: AtomicI64,
    child: tokio::sync::Mutex<Child>,
    pid: Option<u32>,
    /// `Some(code)` once the process is gone.
    dead: Mutex<Option<Option<i32>>>,
    closing: AtomicBool,
}

impl std::fmt::Debug for Process {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Process")
            .field("pid", &self.pid)
            .finish_non_exhaustive()
    }
}

/// Maps a spawn failure to a typed error.
pub fn spawn_error(error: &std::io::Error, program: &std::path::Path) -> ProviderError {
    if error.kind() == std::io::ErrorKind::NotFound {
        ProviderError::CliNotFound {
            program: redact(&program.display().to_string()),
        }
    } else {
        ProviderError::protocol(format!("codex could not start: {:?}", error.kind()))
    }
}

/// Builds the command of a launch: the single launcher, then explicit variables.
///
/// A bare `launch.program` (`codex`) is resolved against the `PATH` the launch sets — the
/// operator's, from `env_set` — not the server's inherited one: the binary that runs is
/// the one the session's environment selects, so a `codex` the operator pointed at wins
/// over a homonym the server happened to have earlier in its own `PATH`.
pub fn command(launch: &Launch) -> tokio::process::Command {
    let context = LaunchContext::from_env(launch.env.iter().map(|(name, value)| (name, value)))
        .with_cwd(launch.cwd.clone());
    let mut cmd = isolated_command_in(&launch.program, &launch.env_policy, &context);
    cmd.args(&launch.args).current_dir(&launch.cwd);
    for (name, value) in &launch.env {
        cmd.env(name, value);
    }
    cmd
}

impl Process {
    /// Starts the process and its reader.
    pub fn spawn(
        launch: &Launch,
    ) -> Result<(Arc<Self>, mpsc::UnboundedReceiver<Inbound>), ProviderError> {
        let mut cmd = command(launch);
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        #[cfg(unix)]
        cmd.process_group(0);
        let mut child = cmd
            .spawn()
            .map_err(|error| spawn_error(&error, &launch.program))?;
        let pid = child.id();
        let stdin = child.stdin.take();
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| ProviderError::protocol("codex has no stdout"))?;
        let process = Arc::new(Self {
            stdin: tokio::sync::Mutex::new(stdin),
            pending: Mutex::new(HashMap::new()),
            next_id: AtomicI64::new(1),
            child: tokio::sync::Mutex::new(child),
            pid,
            dead: Mutex::new(None),
            closing: AtomicBool::new(false),
        });
        let (sender, receiver) = mpsc::unbounded_channel();
        tokio::spawn(read_loop(Arc::clone(&process), stdout, sender));
        Ok((process, receiver))
    }

    /// The process id.
    pub fn pid(&self) -> Option<u32> {
        self.pid
    }

    /// `Some(exit code)` once the process is gone.
    pub fn death(&self) -> Option<Option<i32>> {
        *self.dead.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn died_error(&self) -> ProviderError {
        ProviderError::ProcessExited {
            code: self.death().flatten(),
        }
    }

    /// Writes one JSON line.
    async fn write(&self, message: &Value) -> Result<(), ProviderError> {
        if self.death().is_some() {
            return Err(self.died_error());
        }
        let mut line = wire::canonical_line(message);
        line.push('\n');
        let mut guard = self.stdin.lock().await;
        let Some(stdin) = guard.as_mut() else {
            return Err(self.died_error());
        };
        if stdin.write_all(line.as_bytes()).await.is_err() || stdin.flush().await.is_err() {
            drop(guard);
            self.wait_for_exit().await;
            return Err(self.died_error());
        }
        Ok(())
    }

    async fn wait_for_exit(&self) {
        for _ in 0..50 {
            if self.death().is_some() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Sends a request and waits for its answer. A JSON-RPC error is mapped:
    /// `-32001` (overloaded) → `overloaded`, other codes → `protocol`.
    pub async fn request(
        &self,
        method: &str,
        params: Value,
        within: Duration,
    ) -> Result<Value, ProviderError> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (sender, receiver) = oneshot::channel();
        self.pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(id, (method.to_owned(), sender));
        if let Err(error) = self.write(&wire::request_line(id, method, params)).await {
            self.pending
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&id);
            return Err(error);
        }
        match tokio::time::timeout(within, receiver).await {
            Ok(Ok(Ok(Ok(result)))) => Ok(result),
            Ok(Ok(Ok(Err(RpcError { code, message })))) => Err(if code == -32001 {
                ProviderError::Overloaded
            } else {
                ProviderError::protocol(format!("`{method}` refused ({code}): {message}"))
            }),
            // The reader saw the answer and could not keep it (a line past the bound).
            Ok(Ok(Err(transport))) => Err(transport),
            // The reader dropped the sender: the process is gone.
            Ok(Err(_)) => Err(self.died_error()),
            Err(_) => {
                self.pending
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .remove(&id);
                Err(ProviderError::Timeout {
                    after_ms: u64::try_from(within.as_millis()).unwrap_or(u64::MAX),
                })
            },
        }
    }

    /// Sends a request whose failure needs to be classified: an error that proves the
    /// request never left (`NotWritten`), one that proves the server refused it
    /// (`Refused`), and one that leaves the outcome unknown (`Indeterminate`: a timeout,
    /// a dead reader — the request may have been executed).
    ///
    /// A caller that reserves a turn must not free it on an `Indeterminate` failure: the
    /// server may be running the very call whose answer was lost.
    pub async fn request_classified(
        &self,
        method: &str,
        params: Value,
        within: Duration,
    ) -> Result<Value, (ProviderError, RequestFailure)> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (sender, receiver) = oneshot::channel();
        self.pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(id, (method.to_owned(), sender));
        if let Err(error) = self.write(&wire::request_line(id, method, params)).await {
            self.pending
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&id);
            // A partial write is not distinguishable from a complete one here: the bytes
            // may have reached the server before the error.
            return Err((error, RequestFailure::Indeterminate));
        }
        match tokio::time::timeout(within, receiver).await {
            Ok(Ok(Ok(Ok(result)))) => Ok(result),
            // The server answered with an error: it processed the request, so no call
            // exists behind it.
            Ok(Ok(Ok(Err(RpcError { code, message })))) => Err((
                if code == -32001 {
                    ProviderError::Overloaded
                } else {
                    ProviderError::protocol(format!("`{method}` refused ({code}): {message}"))
                },
                RequestFailure::Refused,
            )),
            // The server answered and the answer was dropped (a line past the bound):
            // the call ran, its outcome is unknown.
            Ok(Ok(Err(transport))) => Err((transport, RequestFailure::Indeterminate)),
            // The reader dropped the sender: the process died, possibly after running it.
            Ok(Err(_)) => Err((self.died_error(), RequestFailure::Indeterminate)),
            Err(_) => {
                self.pending
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .remove(&id);
                Err((
                    ProviderError::Timeout {
                        after_ms: u64::try_from(within.as_millis()).unwrap_or(u64::MAX),
                    },
                    RequestFailure::Indeterminate,
                ))
            },
        }
    }

    /// Sends a notification.
    pub async fn notify(&self, method: &str, params: Value) -> Result<(), ProviderError> {
        self.write(&wire::notification_line(method, params)).await
    }

    /// Answers a request of the server.
    pub async fn respond(&self, id: &Value, result: Value) -> Result<(), ProviderError> {
        self.write(&wire::response_line(id, result)).await
    }

    /// Refuses a request of the server (`-32601`: method not found).
    pub async fn respond_error(
        &self,
        id: &Value,
        code: i64,
        message: &str,
    ) -> Result<(), ProviderError> {
        self.write(&wire::error_response_line(id, code, message))
            .await
    }

    fn fail_all(&self, code: Option<i32>) {
        *self.dead.lock().unwrap_or_else(PoisonError::into_inner) = Some(code);
        // Dropping the senders wakes every waiting request with the death.
        self.pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    }

    /// Kills the process and **all its descendants**. Idempotent.
    pub async fn shutdown(&self) {
        self.closing.store(true, Ordering::SeqCst);
        if let Some(pid) = self.pid {
            // Read the tree before touching anything: killing the root first would
            // re-parent the children and hide them.
            // A descendant is signalled only if it is still the same process when the
            // tree is read again (`cancel::still_the_same`): a recycled pid is left alone.
            #[cfg(unix)]
            cancel::signal_descendants(pid, libc::SIGKILL).await;
            // The group is signalled only while the child has not been reaped: once it
            // has, its pid may belong to a stranger who leads a group of its own.
            #[cfg(unix)]
            if self.death().is_none()
                && let Ok(group) = i32::try_from(pid)
                && group > 1
            {
                // SAFETY: `killpg` takes two integers; `group` is the pid of our own
                // child, which `process_group(0)` made the leader of its group.
                unsafe {
                    libc::killpg(group, libc::SIGKILL);
                }
            }
        }
        if let Ok(mut child) = self.child.try_lock() {
            let _ = child.start_kill();
        }
        self.stdin.lock().await.take();
        self.fail_all(self.death().flatten());
    }
}

impl Process {
    /// [`Process::shutdown`] for a caller with no runtime to await in (a drop that
    /// may run outside one): the same tree, read and signalled without `await`.
    /// Descendants come from the process table (a child that left the group is
    /// still its parent's descendant), then the group of the pid taken at spawn,
    /// then the child itself. Idempotent.
    pub(crate) fn kill_tree_now(&self) {
        self.closing.store(true, Ordering::SeqCst);
        if let Some(pid) = self.pid {
            #[cfg(unix)]
            cancel::signal_descendants_blocking(pid, libc::SIGKILL);
            #[cfg(unix)]
            if self.death().is_none()
                && let Ok(group) = i32::try_from(pid)
                && group > 1
            {
                // SAFETY: as in `shutdown`: `group` is the pid of our own child, the
                // leader of the group made by `process_group(0)`, and it is not
                // reaped (`death` is `None`), so the pid still names that group.
                unsafe {
                    libc::killpg(group, libc::SIGKILL);
                }
            }
        }
        if let Ok(mut child) = self.child.try_lock() {
            let _ = child.start_kill();
        }
    }
}

async fn read_loop(
    process: Arc<Process>,
    stdout: ChildStdout,
    inbound: mpsc::UnboundedSender<Inbound>,
) {
    let mut lines = BoundedLines::new(stdout);
    while let Ok(Some(line)) = lines.next_line().await {
        let line = match line {
            Line::Text(line) => line,
            // Typed `protocol`, nothing of the line kept but its head (see
            // `providers::lines`). When the head names a request of ours (Codex writes
            // `{"id":N,` first), that request fails now, by name — it would otherwise
            // wait for an answer already gone until its timeout: 30 silent seconds,
            // measured on a `thread/resume` whose history did not fit in a line.
            Line::TooLong { head } => {
                let dropped = response_id_in_head(&head).and_then(|id| {
                    process
                        .pending
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .remove(&id)
                });
                if let Some((method, waiting)) = dropped {
                    let _ = waiting.send(Err(too_long_answer_error(&method)));
                }
                let _ = inbound.send(Inbound::Malformed(too_long_error().to_string()));
                continue;
            },
        };
        if line.trim().is_empty() {
            continue;
        }
        match Frame::parse(&line) {
            Ok(Frame::Response { id, outcome }) => {
                let waiting = id.as_i64().and_then(|id| {
                    process
                        .pending
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .remove(&id)
                });
                if let Some((_, waiting)) = waiting {
                    let _ = waiting.send(Ok(outcome));
                }
            },
            Ok(Frame::Request { id, method, params }) => {
                let _ = inbound.send(Inbound::Request { id, method, params });
            },
            Ok(Frame::Notification { method, params }) => {
                let _ = inbound.send(Inbound::Notification { method, params });
            },
            Err(reason) => {
                let _ = inbound.send(Inbound::Malformed(reason));
            },
        }
    }
    // stdout closed: the process exited, or is about to.
    let code = {
        let mut child = process.child.lock().await;
        match tokio::time::timeout(Duration::from_secs(2), child.wait()).await {
            Ok(Ok(status)) => status.code(),
            _ => None,
        }
    };
    process.fail_all(code);
    if !process.closing.load(Ordering::SeqCst) {
        let _ = inbound.send(Inbound::Closed { code });
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_line_over_the_bound_is_dropped_with_a_protocol_error_and_the_stream_goes_on() {
        // 9 MiB of `a` on one line, then a well-formed notification.
        let script = "head -c 9437184 /dev/zero | tr '\\000' a; echo; \
                      echo '{\"jsonrpc\":\"2.0\",\"method\":\"after\",\"params\":{}}'; sleep 30";
        let launch = Launch {
            program: PathBuf::from("sh"),
            args: vec!["-c".to_owned(), script.to_owned()],
            env_policy: EnvPolicy::allowlist(),
            env: Vec::new(),
            cwd: std::env::temp_dir(),
        };
        let (process, mut inbound) = Process::spawn(&launch).unwrap();
        let wait = Duration::from_secs(20);
        match tokio::time::timeout(wait, inbound.recv()).await {
            Ok(Some(Inbound::Malformed(reason))) => {
                assert!(reason.contains("dropped"), "{reason}");
            },
            other => panic!("expected the over-long line to be reported, got {other:?}"),
        }
        match tokio::time::timeout(wait, inbound.recv()).await {
            Ok(Some(Inbound::Notification { method, .. })) => assert_eq!(method, "after"),
            other => panic!("expected the next line to be read, got {other:?}"),
        }
        process.shutdown().await;
    }

    /// A server that answers the first request it reads with 9 MiB on one line, the
    /// request's own id first (as Codex writes its answers), then stays alive.
    fn over_long_answer_launch() -> Launch {
        let script = "read line; \
                      id=$(printf '%s' \"$line\" | sed -E 's/.*\"id\":([0-9]+).*/\\1/'); \
                      printf '{\"id\":%s,\"result\":{\"thread\":{\"turns\":\"' \"$id\"; \
                      head -c 9437184 /dev/zero | tr '\\000' a; \
                      printf '\"}}}\\n'; sleep 30";
        Launch {
            program: PathBuf::from("sh"),
            args: vec!["-c".to_owned(), script.to_owned()],
            env_policy: EnvPolicy::allowlist(),
            env: Vec::new(),
            cwd: std::env::temp_dir(),
        }
    }

    #[tokio::test]
    async fn a_request_whose_answer_passes_the_bound_fails_at_once_by_name_not_by_timeout() {
        let (process, mut inbound) = Process::spawn(&over_long_answer_launch()).unwrap();
        let started = std::time::Instant::now();
        // A timeout well above what the test allows: reaching it is the defect.
        let error = process
            .request(
                "thread/resume",
                serde_json::json!({}),
                Duration::from_secs(20),
            )
            .await
            .expect_err("an answer past the bound cannot be served");
        let elapsed = started.elapsed();
        assert!(
            matches!(error, ProviderError::Protocol { .. }),
            "typed `protocol`, not a timeout: {error:?}"
        );
        let text = error.to_string();
        assert!(
            text.contains("`thread/resume`"),
            "named after the request: {text}"
        );
        assert!(text.contains("dropped"), "{text}");
        assert!(
            elapsed < Duration::from_secs(10),
            "the request fails when the answer is dropped, not at the timeout: {elapsed:?}"
        );
        // The stream still reports the dropped line, and goes on.
        match tokio::time::timeout(Duration::from_secs(5), inbound.recv()).await {
            Ok(Some(Inbound::Malformed(reason))) => assert!(reason.contains("dropped"), "{reason}"),
            other => panic!("expected the over-long line to be reported, got {other:?}"),
        }
        process.shutdown().await;
    }

    #[tokio::test]
    async fn an_over_long_request_of_the_peer_does_not_fail_a_request_of_ours() {
        // While our request 1 waits, the peer sends ITS OWN request, id 1 too, with a
        // 9 MiB body, then answers ours normally: the dropped line is not an answer.
        let script = "read line; \
                      printf '{\"id\":1,\"method\":\"item/x\",\"params\":{\"t\":\"'; \
                      head -c 9437184 /dev/zero | tr '\\000' a; \
                      printf '\"}}\\n'; \
                      printf '{\"id\":1,\"result\":{\"ok\":true}}\\n'; sleep 30";
        let launch = Launch {
            program: PathBuf::from("sh"),
            args: vec!["-c".to_owned(), script.to_owned()],
            env_policy: EnvPolicy::allowlist(),
            env: Vec::new(),
            cwd: std::env::temp_dir(),
        };
        let (process, _inbound) = Process::spawn(&launch).unwrap();
        let answer = process
            .request("ping", serde_json::json!({}), Duration::from_secs(20))
            .await
            .expect("the real answer is delivered, the peer's request did not steal the wait");
        assert_eq!(answer, serde_json::json!({"ok": true}));
        process.shutdown().await;
    }

    #[tokio::test]
    async fn a_classified_request_whose_answer_passes_the_bound_is_indeterminate() {
        let (process, _inbound) = Process::spawn(&over_long_answer_launch()).unwrap();
        let (error, failure) = process
            .request_classified("turn/start", serde_json::json!({}), Duration::from_secs(20))
            .await
            .expect_err("an answer past the bound cannot be served");
        assert!(matches!(error, ProviderError::Protocol { .. }), "{error:?}");
        // The server answered: the call ran, only its outcome is lost.
        assert_eq!(failure, RequestFailure::Indeterminate);
        process.shutdown().await;
    }

    #[tokio::test]
    async fn kill_tree_now_on_a_child_already_reaped_only_marks_the_process_closing() {
        let launch = Launch {
            program: PathBuf::from("sh"),
            args: vec!["-c".to_owned(), "exit 0".to_owned()],
            env_policy: EnvPolicy::allowlist(),
            env: Vec::new(),
            cwd: std::env::temp_dir(),
        };
        let (process, _inbound) = Process::spawn(&launch).unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        while process.death().is_none() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the child did not exit"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        // The pid is no longer a live child, so no group is signalled; the call is
        // still idempotent and marks the process closing.
        process.kill_tree_now();
        process.kill_tree_now();
        assert!(process.closing.load(Ordering::SeqCst));
    }
}
