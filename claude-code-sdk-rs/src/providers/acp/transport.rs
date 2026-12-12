//! The agent process: launched through the single launcher ([`isolated_command_in`]),
//! JSON-RPC lines on stdio, request/response correlation, and a shutdown that kills
//! the whole process tree.
//!
//! One process per session. The reader task parses every line: a response goes to the
//! waiting request, anything else (notification, agent request) goes to the session's
//! pump as an [`Inbound`]; the end of stdout is [`Inbound::Closed`].
//!
//! The answer to a `session/prompt` is **ordered** with the notifications: it reaches
//! the pump through the same channel, so the turn never ends before the last
//! `session/update` that preceded its answer has been mapped.
//!
//! # Duplication with `providers::codex::transport`
//!
//! This file is a deliberate copy of the Codex transport, adapted: the
//! `"jsonrpc":"2.0"` header (wire), ordered responses, no `-32001` mapping. Sharing it
//! would make `provider-acp` depend on `provider-codex` (a cargo feature of its own,
//! non-default) or move Codex code; neither was worth the risk in this slice. A later
//! `providers/jsonrpc/` extraction would absorb both.
//!
//! # Killing the tree
//!
//! The child is its own process group leader (`process_group(0)`), and
//! [`Process::shutdown`] first reads the child's descendants from the process table,
//! then sends `SIGKILL` to each of them and to the group, then to the child itself.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use serde_json::Value;
use tokio::io::AsyncWriteExt;
use tokio::process::{Child, ChildStdin, ChildStdout};
use tokio::sync::{mpsc, oneshot};

use super::map::classify_rpc_error;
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
    /// A request the agent expects an answer to.
    Request {
        /// Id, echoed untouched in the answer.
        id: Value,
        /// Method.
        method: String,
        /// Parameters.
        params: Value,
    },
    /// The answer to a request sent with [`Process::send_ordered`].
    Response {
        /// Id of the request.
        id: i64,
        /// Result or error.
        outcome: Result<Value, RpcError>,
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
    /// Variables set explicitly, **after** the allowlist: the instance's own and the
    /// session's (`SessionSpec::env.set`).
    pub env: Vec<(String, String)>,
    /// Working directory.
    pub cwd: PathBuf,
}

/// What a pending request is woken with: the agent's answer (a result or its JSON-RPC
/// error), or the transport's own failure to deliver it (an answer past the line bound).
type Waiting = oneshot::Sender<Result<Result<Value, RpcError>, ProviderError>>;

/// A running agent.
pub struct Process {
    stdin: tokio::sync::Mutex<Option<ChildStdin>>,
    /// The requests waiting for an answer, each with its method (named in the error
    /// when its answer is dropped).
    pending: Mutex<HashMap<i64, (String, Waiting)>>,
    ordered: Mutex<HashSet<i64>>,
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
        ProviderError::protocol(format!("the agent could not start: {:?}", error.kind()))
    }
}

/// Builds the command of a launch: the single launcher, then explicit variables.
///
/// A bare `launch.program` (`npx`, `opencode`, the agent's `argv[0]`) is resolved against
/// the `PATH` the launch sets — the operator's, from the instance's `env` — not the
/// server's inherited one, so the program the session's environment selects is the one
/// that runs (never a homonym earlier in the server's own `PATH`).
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
            .ok_or_else(|| ProviderError::protocol("the agent has no stdout"))?;
        let process = Arc::new(Self {
            stdin: tokio::sync::Mutex::new(stdin),
            pending: Mutex::new(HashMap::new()),
            ordered: Mutex::new(HashSet::new()),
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

    /// Reserves the id of a request (so a caller can record it before sending).
    pub fn next_id(&self) -> i64 {
        self.next_id.fetch_add(1, Ordering::SeqCst)
    }

    /// Sends a request and waits for its answer. A JSON-RPC error is classified
    /// ([`classify_rpc_error`]).
    pub async fn request(
        &self,
        method: &str,
        params: Value,
        within: Duration,
    ) -> Result<Value, ProviderError> {
        self.request_raw(method, params, within)
            .await?
            .map_err(|error| classify_rpc_error(&error))
    }

    /// [`Process::request`], the agent's JSON-RPC error kept as it came (the caller
    /// reads it before classifying it); the outer error is the transport's.
    pub async fn request_raw(
        &self,
        method: &str,
        params: Value,
        within: Duration,
    ) -> Result<Result<Value, RpcError>, ProviderError> {
        let id = self.next_id();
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
            Ok(Ok(Ok(outcome))) => Ok(outcome),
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

    /// Sends a request whose answer comes back **in order** on the inbound channel
    /// ([`Inbound::Response`]), with the id reserved by [`Process::next_id`].
    pub async fn send_ordered(
        &self,
        id: i64,
        method: &str,
        params: Value,
    ) -> Result<(), ProviderError> {
        self.ordered
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(id);
        if let Err(error) = self.write(&wire::request_line(id, method, params)).await {
            self.ordered
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&id);
            return Err(error);
        }
        Ok(())
    }

    /// Sends a notification.
    pub async fn notify(&self, method: &str, params: Value) -> Result<(), ProviderError> {
        self.write(&wire::notification_line(method, params)).await
    }

    /// Answers a request of the agent.
    pub async fn respond(&self, id: &Value, result: Value) -> Result<(), ProviderError> {
        self.write(&wire::response_line(id, result)).await
    }

    /// Refuses a request of the agent (`-32601`: method not found).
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
            // `providers::lines`). When the head names a request of ours, that request
            // fails now, by name, instead of waiting for its timeout. An ordered request
            // (`send_ordered`) gets its failure on the channel, with its id.
            Line::TooLong { head } => {
                if let Some(id) = response_id_in_head(&head) {
                    // An ordered request is answered ON THE CHANNEL, in order: its
                    // answer is replaced by a JSON-RPC error carrying the same id, so
                    // the session sees a correlated failure, not an id-less warning.
                    let ordered = process
                        .ordered
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .remove(&id);
                    if ordered {
                        let _ = inbound.send(Inbound::Response {
                            id,
                            outcome: Err(RpcError {
                                code: -32603,
                                message: too_long_error().to_string(),
                                detail: None,
                            }),
                        });
                    } else if let Some((method, waiting)) = process
                        .pending
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .remove(&id)
                    {
                        let _ = waiting.send(Err(too_long_answer_error(&method)));
                    }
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
                let Some(id) = id.as_i64() else { continue };
                let ordered = process
                    .ordered
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .remove(&id);
                if ordered {
                    let _ = inbound.send(Inbound::Response { id, outcome });
                    continue;
                }
                let waiting = process
                    .pending
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .remove(&id);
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

    #[tokio::test]
    async fn a_request_whose_answer_passes_the_bound_fails_at_once_by_name_not_by_timeout() {
        // The agent answers the first request it reads with 9 MiB on one line, the
        // request's own id first, then stays alive.
        let script = "read line; \
                      id=$(printf '%s' \"$line\" | sed -E 's/.*\"id\":([0-9]+).*/\\1/'); \
                      printf '{\"id\":%s,\"result\":{\"blob\":\"' \"$id\"; \
                      head -c 9437184 /dev/zero | tr '\\000' a; \
                      printf '\"}}\\n'; sleep 30";
        let launch = Launch {
            program: PathBuf::from("sh"),
            args: vec!["-c".to_owned(), script.to_owned()],
            env_policy: EnvPolicy::allowlist(),
            env: Vec::new(),
            cwd: std::env::temp_dir(),
        };
        let (process, _inbound) = Process::spawn(&launch).unwrap();
        let started = std::time::Instant::now();
        let error = process
            .request(
                "session/load",
                serde_json::json!({}),
                Duration::from_secs(20),
            )
            .await
            .expect_err("an answer past the bound cannot be served");
        assert!(
            matches!(error, ProviderError::Protocol { .. }),
            "typed `protocol`, not a timeout: {error:?}"
        );
        let text = error.to_string();
        assert!(
            text.contains("`session/load`") && text.contains("dropped"),
            "{text}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "the request fails when the answer is dropped, not at the timeout"
        );
        process.shutdown().await;
    }
    #[tokio::test]
    async fn an_ordered_answer_past_the_bound_reaches_the_channel_as_an_error_with_its_id() {
        let script = "read line; \
                      id=$(printf '%s' \"$line\" | sed -E 's/.*\"id\":([0-9]+).*/\\1/'); \
                      printf '{\"id\":%s,\"result\":{\"blob\":\"' \"$id\"; \
                      head -c 9437184 /dev/zero | tr '\\000' a; \
                      printf '\"}}\\n'; sleep 30";
        let launch = Launch {
            program: PathBuf::from("sh"),
            args: vec!["-c".to_owned(), script.to_owned()],
            env_policy: EnvPolicy::allowlist(),
            env: Vec::new(),
            cwd: std::env::temp_dir(),
        };
        let (process, mut inbound) = Process::spawn(&launch).unwrap();
        let id = process.next_id();
        process
            .send_ordered(id, "session/prompt", serde_json::json!({}))
            .await
            .unwrap();
        match tokio::time::timeout(Duration::from_secs(10), inbound.recv()).await {
            Ok(Some(Inbound::Response {
                id: got,
                outcome: Err(error),
            })) => {
                assert_eq!(got, id, "the failure carries the id of the request");
                assert!(error.message.contains("dropped"), "{}", error.message);
            },
            other => panic!("expected a correlated error, got {other:?}"),
        }
        process.shutdown().await;
    }
}
