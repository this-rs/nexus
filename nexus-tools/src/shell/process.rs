//! Starting a command in its own process group, with a clean environment, and ending the
//! whole group (N20).
//!
//! The group is what makes "stop" mean stop: a shell that starts `sleep` or a compiler has
//! children that outlive it if only the shell is killed.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use tokio::process::{Child, Command};

/// Tooling variables a trusted launcher may explicitly let shell commands inherit.
///
/// This is a closed list, not a way to inherit arbitrary server variables. In particular,
/// credentials, `HOME`, shell startup hooks and loader variables are not accepted. The
/// launcher must authorize the requested context before providing these names; a variable
/// merely present in the MCP server's environment is not authorization to pass it on.
pub const INHERITABLE_TOOLING_ENV: &[&str] = &[
    "PATH",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "TZ",
    "TERM",
    "TMPDIR",
    "TMP",
    "TEMP",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "NODE_EXTRA_CA_CERTS",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "NO_PROXY",
    "http_proxy",
    "https_proxy",
    "no_proxy",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_CACHE_HOME",
    "XDG_STATE_HOME",
    "XDG_RUNTIME_DIR",
    "SSH_AUTH_SOCK",
    "GIT_SSH_COMMAND",
    "GIT_EXEC_PATH",
    "EDITOR",
    "VISUAL",
    "PAGER",
    "COLORTERM",
    "NO_COLOR",
    "CARGO_HOME",
    "RUSTUP_HOME",
    "RUSTUP_TOOLCHAIN",
    "GOPATH",
    "GOROOT",
    "GOBIN",
    "JAVA_HOME",
    "NVM_DIR",
    "NVM_BIN",
    "PNPM_HOME",
    "VOLTA_HOME",
    "BUN_INSTALL",
    "PYENV_ROOT",
    "VIRTUAL_ENV",
    "CONDA_PREFIX",
    "HOMEBREW_PREFIX",
    "DOCKER_HOST",
];

/// An inheritance request is outside the closed tooling list. The rejected input is never
/// retained or displayed: a misconfigured launcher may have put a credential in the list.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("shell environment inheritance only accepts known tooling variable names")]
pub struct InvalidInheritedVariable;

/// What the child may see of the host environment.
#[derive(Clone)]
pub struct EnvPolicy {
    /// Host variables passed through by name. Everything else is dropped.
    pub inherit: Vec<String>,
    /// Variables set explicitly.
    pub set: Vec<(String, String)>,
}

impl std::fmt::Debug for EnvPolicy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Explicit credentials and proxy values may be present. Names are useful for
        // diagnostics; values must never become part of a policy or ShellConfig dump.
        f.debug_struct("EnvPolicy")
            .field("inherit", &self.inherit)
            .field(
                "set_names",
                &self.set.iter().map(|(name, _)| name).collect::<Vec<_>>(),
            )
            .finish()
    }
}

impl Default for EnvPolicy {
    fn default() -> Self {
        Self {
            inherit: ["PATH", "LANG", "LC_ALL", "LC_CTYPE", "TZ"]
                .into_iter()
                .map(str::to_owned)
                .collect(),
            set: Vec::new(),
        }
    }
}

impl EnvPolicy {
    /// Preserves context explicitly authorized by the harness through the second (shell)
    /// environment filter. Defaults remain unchanged, and the shell keeps its own `HOME`.
    ///
    /// `NEXUS_TOOLS_ENV_INHERIT` is the binary's equivalent, a comma-separated list of these
    /// names. It carries no values: a requested variable must also reach the MCP process.
    /// Proxy URLs and other allowed values can themselves contain credentials, so callers
    /// must authorize their contents as well; this method only validates the names.
    pub fn with_inherited<I, S>(mut self, names: I) -> Result<Self, InvalidInheritedVariable>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        for name in names {
            let name = name.as_ref();
            if !INHERITABLE_TOOLING_ENV.contains(&name) {
                return Err(InvalidInheritedVariable);
            }
            if !self.inherit.iter().any(|existing| existing == name) {
                self.inherit.push(name.to_owned());
            }
        }
        Ok(self)
    }

    /// Adds the host's git/gh credentials **explicitly** (never by inheritance): `GIT_CONFIG_GLOBAL`
    /// (the host's git config, where the commit identity and the `gh auth git-credential` helper
    /// live) and `GH_TOKEN` (the host's `gh` login), when the harness that provides them gives a
    /// value. `HOME` stays the shell's own: git mirrors the host through the config file, not by
    /// moving the shell into the user's home. Called only with values a trusted harness supplied
    /// (`NEXUS_TOOLS_GIT_CONFIG_GLOBAL` / `NEXUS_TOOLS_GH_TOKEN`), so a `GH_TOKEN` sitting in the
    /// server's own environment never reaches a command by accident.
    #[must_use]
    pub fn with_host_credentials(
        mut self,
        git_config_global: Option<String>,
        gh_token: Option<String>,
    ) -> Self {
        if let Some(path) = git_config_global {
            self.set.push(("GIT_CONFIG_GLOBAL".into(), path));
        }
        if let Some(token) = gh_token {
            self.set.push(("GH_TOKEN".into(), token));
        }
        self
    }

    /// The environment the child gets: the allow-listed host variables that are set, then
    /// the explicit ones, then `HOME` (always a directory of its own, never the user's).
    pub fn build(
        &self,
        host: impl Iterator<Item = (String, String)>,
        home: &Path,
    ) -> Vec<(String, String)> {
        let mut out: Vec<(String, String)> = host
            .filter(|(name, _)| self.inherit.iter().any(|n| n == name))
            .collect();
        for (name, value) in &self.set {
            out.retain(|(n, _)| n != name);
            out.push((name.clone(), value.clone()));
        }
        out.retain(|(n, _)| n != "HOME");
        out.push(("HOME".into(), home.display().to_string()));
        out
    }
}

/// The shell that runs commands: bash when there is one, else the POSIX shell.
pub fn default_shell() -> PathBuf {
    ["/bin/bash", "/usr/bin/bash", "/bin/sh"]
        .iter()
        .map(PathBuf::from)
        .find(|p| p.exists())
        .unwrap_or_else(|| PathBuf::from("/bin/sh"))
}

/// A running command: its child and the id of its process group.
pub struct Running {
    /// The child (the group leader).
    pub child: Child,
    /// Process-group id (equal to the child's pid).
    pub pgid: u32,
}

/// Starts `script` in a new process group. Output (both streams) goes to `output`.
///
/// The command text is handed over in an environment variable that the wrapper unsets
/// before running it, so it is never part of the command line (`ps`) and never quoted into
/// shell source.
pub fn spawn(
    shell: &Path,
    command: &str,
    cwd: &Path,
    env: &[(String, String)],
    output: &std::fs::File,
    cwd_file: Option<&Path>,
) -> std::io::Result<Running> {
    let wrapper = if cwd_file.is_some() {
        "__nx_c=$NEXUS_TOOLS_CMD; __nx_f=$NEXUS_TOOLS_CWDFILE; unset NEXUS_TOOLS_CMD NEXUS_TOOLS_CWDFILE; \
         eval \"$__nx_c\"; __nx_e=$?; pwd -P >\"$__nx_f\"; exit $__nx_e"
    } else {
        "__nx_c=$NEXUS_TOOLS_CMD; unset NEXUS_TOOLS_CMD; eval \"$__nx_c\""
    };
    let mut cmd = Command::new(shell);
    cmd.arg("-c")
        .arg(wrapper)
        .current_dir(cwd)
        .env_clear()
        .envs(env.iter().map(|(k, v)| (k, v)))
        .env("NEXUS_TOOLS_CMD", command)
        .stdin(Stdio::null())
        .stdout(Stdio::from(output.try_clone()?))
        .stderr(Stdio::from(output.try_clone()?))
        .process_group(0)
        .kill_on_drop(false);
    if let Some(file) = cwd_file {
        cmd.env("NEXUS_TOOLS_CWDFILE", file);
    }
    let child = cmd.spawn()?;
    let pgid = child
        .id()
        .ok_or_else(|| std::io::Error::other("the command exited at once"))?;
    Ok(Running { child, pgid })
}

fn signal_group(pgid: u32, signal: nix::sys::signal::Signal) {
    let Ok(raw) = i32::try_from(pgid) else { return };
    // The group may already be gone: that is the goal.
    let _ = nix::sys::signal::killpg(nix::unistd::Pid::from_raw(raw), signal);
}

/// Asks the group to stop (SIGTERM), then, after `grace`, makes it (SIGKILL). Descendants
/// that ignore SIGTERM are killed too: the second signal goes to the whole group, even when
/// its leader has already exited.
pub async fn terminate_group(pgid: u32, grace: Duration) {
    signal_group(pgid, nix::sys::signal::Signal::SIGTERM);
    tokio::time::sleep(grace).await;
    signal_group(pgid, nix::sys::signal::Signal::SIGKILL);
}

/// Kills the group at once, without waiting. Safe to call from `Drop`.
pub fn kill_group_now(pgid: u32) {
    signal_group(pgid, nix::sys::signal::Signal::SIGKILL);
}

/// Kills its group when dropped, unless disarmed: a call that is abandoned (the request was
/// cancelled, the session ended) must not leave its command running.
pub struct GroupGuard {
    pgid: Option<u32>,
}

impl GroupGuard {
    /// Guards `pgid`.
    pub fn new(pgid: u32) -> Self {
        Self { pgid: Some(pgid) }
    }

    /// The command finished by itself: nothing to kill.
    pub fn disarm(&mut self) {
        self.pgid = None;
    }
}

impl Drop for GroupGuard {
    fn drop(&mut self) {
        if let Some(pgid) = self.pgid {
            kill_group_now(pgid);
        }
    }
}

/// What ended a command: how it exited, and whether the output ceiling did it.
pub struct Waited {
    /// The exit status, or the error of waiting.
    pub status: std::io::Result<std::process::ExitStatus>,
    /// The command wrote more than the ceiling and its group was killed.
    pub capped: bool,
}

/// Waits for `child`, and ends its whole group as soon as `output` grows past `cap` bytes. The
/// file is then cut back to `cap` and ends with a line saying why, so whoever reads it later
/// (a `Read` of a background task's file) is told and never mistakes it for the full output.
pub async fn wait_capped(
    child: &mut tokio::process::Child,
    pgid: u32,
    output: &Path,
    cap: u64,
) -> Waited {
    let mut capped = false;
    let mut tick = tokio::time::interval(Duration::from_millis(20));
    loop {
        tokio::select! {
            status = child.wait() => return Waited { status, capped },
            _ = tick.tick(), if !capped => {
                let size = std::fs::metadata(output).map(|m| m.len()).unwrap_or(0);
                if size > cap {
                    capped = true;
                    kill_group_now(pgid);
                    cut_output(output, cap);
                }
            }
        }
    }
}

fn cut_output(output: &Path, cap: u64) {
    use std::io::Write;
    if let Ok(file) = std::fs::OpenOptions::new().write(true).open(output)
        && file.set_len(cap).is_ok()
        && let Ok(mut file) = std::fs::OpenOptions::new().append(true).open(output)
    {
        let _ = writeln!(
            file,
            "\n[output stopped: the command wrote more than {} and was ended]",
            human_bytes(cap)
        );
    }
}

/// `64 MiB`, `512 KiB`: sizes in the messages the model reads.
pub(crate) fn human_bytes(bytes: u64) -> String {
    if bytes >= 1024 * 1024 {
        format!("{} MiB", bytes / (1024 * 1024))
    } else {
        format!("{} KiB", bytes / 1024)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tooling_context_is_opt_in_and_does_not_replace_home() {
        let host = || {
            [
                ("SSH_AUTH_SOCK", "/fixture/agent.sock"),
                ("HTTPS_PROXY", "http://fixture.invalid:8123"),
                ("SSL_CERT_FILE", "/fixture/ca.pem"),
                ("CARGO_HOME", "/fixture/cargo"),
                ("HOME", "/host"),
                ("GH_TOKEN", "fixture-secret"),
            ]
            .into_iter()
            .map(|(name, value)| (name.to_owned(), value.to_owned()))
        };
        let default = EnvPolicy::default().build(host(), Path::new("/isolated"));
        assert_eq!(default, [("HOME".to_owned(), "/isolated".to_owned())]);

        let policy = EnvPolicy::default()
            .with_inherited([
                "SSH_AUTH_SOCK",
                "HTTPS_PROXY",
                "SSL_CERT_FILE",
                "CARGO_HOME",
            ])
            .unwrap();
        let inherited = policy.build(host(), Path::new("/isolated"));
        assert_eq!(inherited.len(), 5);
        assert!(
            inherited
                .iter()
                .any(|(n, v)| n == "SSH_AUTH_SOCK" && v == "/fixture/agent.sock")
        );
        assert!(
            inherited
                .iter()
                .any(|(n, v)| n == "HOME" && v == "/isolated")
        );
        assert!(!inherited.iter().any(|(n, _)| n == "GH_TOKEN"));
    }

    #[test]
    fn inherited_names_are_closed_and_errors_never_echo_the_request() {
        for rejected in [
            "GH_TOKEN",
            "HOME",
            "BASH_ENV",
            "LD_PRELOAD",
            "UNKNOWN",
            "TOKEN=fixture-secret",
        ] {
            let error = EnvPolicy::default().with_inherited([rejected]).unwrap_err();
            assert!(!format!("{error:?} {error}").contains(rejected));
        }
    }

    #[test]
    fn an_absent_or_repeated_authorized_variable_adds_no_value() {
        let policy = EnvPolicy::default()
            .with_inherited(["SSH_AUTH_SOCK", "SSH_AUTH_SOCK", "PATH"])
            .unwrap();
        assert_eq!(
            policy
                .inherit
                .iter()
                .filter(|n| *n == "SSH_AUTH_SOCK")
                .count(),
            1
        );
        assert_eq!(policy.inherit.iter().filter(|n| *n == "PATH").count(), 1);
        assert_eq!(
            policy.build(std::iter::empty(), Path::new("/isolated")),
            [("HOME".to_owned(), "/isolated".to_owned())]
        );
    }

    #[test]
    fn debugging_the_policy_never_discloses_explicit_context_values() {
        let mut policy = EnvPolicy::default().with_host_credentials(
            Some("/fixture-private-home/.gitconfig".into()),
            Some("fixture-host-credential-canary".into()),
        );
        policy.set.push((
            "HTTPS_PROXY".into(),
            "https://fixture-user:fixture-password@proxy.invalid".into(),
        ));
        let debug = format!("{policy:?}");
        for name in ["GIT_CONFIG_GLOBAL", "GH_TOKEN", "HTTPS_PROXY"] {
            assert!(debug.contains(name));
        }
        for forbidden in [
            "fixture-private-home",
            "fixture-host-credential-canary",
            "fixture-user",
            "fixture-password",
        ] {
            assert!(!debug.contains(forbidden));
        }
    }

    /// The explicit host-credential variables reach the command, and `HOME` stays its own.
    #[test]
    fn host_credentials_are_set_explicitly_and_home_stays_its_own() {
        let built = EnvPolicy::default()
            .with_host_credentials(Some("/host/.gitconfig".into()), Some("gho_secret".into()))
            .build(std::iter::empty(), Path::new("/sandbox/home"));
        let has = |name: &str, value: &str| built.iter().any(|(n, v)| n == name && v == value);
        assert!(has("GIT_CONFIG_GLOBAL", "/host/.gitconfig"));
        assert!(has("GH_TOKEN", "gho_secret"));
        assert!(has("HOME", "/sandbox/home"));
        assert!(!has("HOME", "/host"));
    }

    /// Without values, no credential variable appears: the default policy is unchanged.
    #[test]
    fn no_host_credentials_means_no_extra_variable() {
        let built = EnvPolicy::default()
            .with_host_credentials(None, None)
            .build(std::iter::empty(), Path::new("/sandbox/home"));
        assert!(
            built
                .iter()
                .all(|(n, _)| n != "GIT_CONFIG_GLOBAL" && n != "GH_TOKEN")
        );
    }
}
