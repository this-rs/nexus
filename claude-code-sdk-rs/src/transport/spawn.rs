//! The single process launcher (contract §11, decision A33).
//!
//! A provider process must not inherit the host's environment: the orchestrator
//! runs with database passwords and signing keys in its own, and a child that
//! inherits them hands them to whatever the model decides to run. Every provider
//! adapter therefore builds its `Command` here — [`isolated_command`] starts from
//! an **empty** environment and adds back an explicit allowlist — and a guard
//! test forbids `Command::new` under `src/providers/`.
//!
//! Secrets that a CLI wants as a configuration blob (MCP servers and their
//! credentials) go through [`SecretFile`]: a `0600` file in a `0700` directory,
//! passed by path and deleted when the session closes, instead of a command-line
//! argument any local user can read with `ps`.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use tokio::process::Command;

/// Variables every provider process may inherit: what a program needs to find
/// executables, a home, a locale, a temp dir, certificates and a proxy. Nothing
/// credential-shaped.
pub const BASE_ENV_ALLOWLIST: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "TERM",
    "TMPDIR",
    "TZ",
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
    // Windows: a process without these cannot load system DLLs or find its profile.
    "SYSTEMROOT",
    "SystemRoot",
    "SYSTEMDRIVE",
    "WINDIR",
    "COMSPEC",
    "PATHEXT",
    "APPDATA",
    "LOCALAPPDATA",
    "PROGRAMDATA",
    "PROGRAMFILES",
    "USERPROFILE",
    "USERNAME",
    "HOMEDRIVE",
    "HOMEPATH",
    "TEMP",
    "TMP",
    "Path",
];

/// Name prefixes the Claude Code CLI needs on top of the base list: its own
/// settings and the Anthropic credentials it authenticates with.
pub const CLAUDE_CODE_ENV_PREFIXES: &[&str] = &["ANTHROPIC_", "CLAUDE_"];

/// What a child process inherits from the host's environment.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum EnvPolicy {
    /// Inherit everything. The historical behaviour of `ClaudeCodeOptions`, kept
    /// as its default so existing callers are not changed behind their back. Not
    /// available to the provider adapters.
    #[default]
    InheritAll,
    /// Start from an empty environment and inherit only [`BASE_ENV_ALLOWLIST`]
    /// plus what is listed here.
    Allowlist {
        /// Extra variable names inherited from the host.
        inherit: Vec<String>,
        /// Variables inherited when their name starts with one of these prefixes.
        inherit_prefixes: Vec<String>,
        /// Replaces `HOME` (and `USERPROFILE`) with a dedicated directory, so the
        /// provider cannot read the host user's dotfiles and credentials.
        home: Option<PathBuf>,
    },
}

impl EnvPolicy {
    /// Clean environment with the base allowlist only.
    pub fn allowlist() -> Self {
        Self::Allowlist {
            inherit: Vec::new(),
            inherit_prefixes: Vec::new(),
            home: None,
        }
    }

    /// Clean environment for the Claude Code CLI: the base allowlist plus the
    /// `ANTHROPIC_*` and `CLAUDE_*` variables. `HOME` stays the real one — the
    /// CLI's login lives there.
    pub fn claude_code() -> Self {
        Self::Allowlist {
            inherit: Vec::new(),
            inherit_prefixes: CLAUDE_CODE_ENV_PREFIXES
                .iter()
                .map(|prefix| (*prefix).to_string())
                .collect(),
            home: None,
        }
    }

    /// Adds variable names to inherit. No effect on [`EnvPolicy::InheritAll`].
    pub fn with_inherited<I, S>(mut self, names: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        if let Self::Allowlist { inherit, .. } = &mut self {
            inherit.extend(names.into_iter().map(Into::into));
        }
        self
    }

    /// Gives the child a dedicated home directory. No effect on [`EnvPolicy::InheritAll`].
    pub fn with_home(mut self, dir: impl Into<PathBuf>) -> Self {
        if let Self::Allowlist { home, .. } = &mut self {
            *home = Some(dir.into());
        }
        self
    }

    /// Whether the child starts from an empty environment.
    pub fn is_isolated(&self) -> bool {
        matches!(self, Self::Allowlist { .. })
    }

    /// Whether this policy lets the host variable `name` through.
    pub fn allows(&self, name: &str) -> bool {
        match self {
            Self::InheritAll => true,
            Self::Allowlist {
                inherit,
                inherit_prefixes,
                ..
            } => {
                BASE_ENV_ALLOWLIST.contains(&name)
                    || inherit.iter().any(|allowed| allowed == name)
                    || inherit_prefixes
                        .iter()
                        .any(|prefix| !prefix.is_empty() && name.starts_with(prefix.as_str()))
            },
        }
    }
}

/// Applies `policy` to a command **before** any explicit `cmd.env(..)`:
/// `env_clear` also drops variables already set on the command. The child `PATH` comes from the
/// host's (for [`isolated_command`], which captures the host); [`isolated_command_in`] passes the
/// launch context's PATH so resolution and the child env are one reading.
pub fn apply_env_policy(cmd: &mut Command, policy: &EnvPolicy) {
    apply_env_policy_from(cmd, policy, std::env::vars_os());
}

/// [`apply_env_policy`] over an explicit host environment (for tests).
pub(crate) fn apply_env_policy_from<I>(cmd: &mut Command, policy: &EnvPolicy, host_env: I)
where
    I: IntoIterator<Item = (std::ffi::OsString, std::ffi::OsString)>,
{
    apply_env_policy_with_path(cmd, policy, host_env, PathBase::Host);
}

/// Where the child `PATH` comes from. `Host` is the historical behaviour (the host's own PATH);
/// `Context` is the launch context's — `Some` is its captured PATH, and `None` is a context that
/// captured NO PATH, which must NOT fall back to a LATER host read (that was the late-B leak:
/// capture with no PATH, host gains B before the command is built).
#[derive(Clone, Copy)]
enum PathBase<'a> {
    Host,
    Context(Option<&'a OsStr>),
}

/// [`apply_env_policy`] with the child `PATH` taken from the launch context (the same directories
/// resolution used), so a program resolved from the launch PATH and every helper the child runs
/// search the SAME places — and a context that captured no PATH never inherits a later host one.
pub(crate) fn apply_env_policy_with_context(
    cmd: &mut Command,
    policy: &EnvPolicy,
    path: Option<&OsStr>,
) {
    apply_env_policy_with_path(cmd, policy, std::env::vars_os(), PathBase::Context(path));
}

fn apply_env_policy_with_path<I>(
    cmd: &mut Command,
    policy: &EnvPolicy,
    host_env: I,
    base: PathBase<'_>,
) where
    I: IntoIterator<Item = (std::ffi::OsString, std::ffi::OsString)>,
{
    let EnvPolicy::Allowlist { home, .. } = policy else {
        return;
    };
    cmd.env_clear();
    let mut saw_path = false;
    for (name, value) in host_env {
        // A name that is not UTF-8 cannot be on the allowlist: drop it.
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if is_path_var(name_str) {
            // The base of the child PATH is the launch context's when there is one (so it
            // matches the PATH resolution used), else the host's. The host's own SPELLING is
            // kept: Windows names it `Path`, and setting `PATH` as well would write the same
            // variable twice — measured 03/12/2026, that empty second spelling made the child
            // lose its PATH and the Windows conformance suite fail with "provider process
            // exited".
            let path_base: &OsStr = match base {
                PathBase::Host => value.as_os_str(),
                PathBase::Context(Some(captured)) => captured,
                PathBase::Context(None) => OsStr::new(""),
            };
            cmd.env(&name, augmented_path(path_base));
            saw_path = true;
        } else if policy.allows(name_str) {
            cmd.env(&name, &value);
        }
    }
    if !saw_path {
        let path_base: &OsStr = match base {
            PathBase::Host | PathBase::Context(None) => OsStr::new(""),
            PathBase::Context(Some(captured)) => captured,
        };
        cmd.env("PATH", augmented_path(path_base));
    }
    if let Some(home) = home {
        cmd.env("HOME", home);
        cmd.env("USERPROFILE", home);
    }
}

/// Whether `name` is the variable a process searches its programs with.
///
/// Case-INSENSITIVE on Windows, which spells it `Path` as often as `PATH`: a strict
/// comparison missed it there, so the allowlist copied `Path` verbatim and the fallback
/// added an empty `PATH` — the same variable twice, which is how the child ended up
/// without a usable PATH.
pub(crate) fn is_path_var(name: &str) -> bool {
    if cfg!(windows) {
        name.eq_ignore_ascii_case("PATH")
    } else {
        name == "PATH"
    }
}

/// Builds the command every provider adapter starts from: `program` with an
/// environment reduced by `policy`. Add arguments and explicit variables afterwards.
///
/// A bare `program` is resolved against the host's `PATH`, captured here. A caller that
/// sets an explicit `PATH` on the returned command (every adapter does, from its launch
/// environment) MUST use [`isolated_command_in`] with the snapshot built from that same
/// environment: resolving here and overriding afterwards is how a homonym on the server's
/// `PATH` won against the binary the environment explicitly chose (measured 04/12/2026).
pub fn isolated_command(program: impl AsRef<OsStr>, policy: &EnvPolicy) -> Command {
    isolated_command_in(program, policy, &LaunchContext::capture())
}

/// [`isolated_command`] against an explicit [`LaunchContext`]: a bare name is resolved in
/// the `PATH` the child will actually carry, and the child environment INSTALLS that same
/// `PATH` (per the allowlist) — so the binary that runs and every helper it spawns search the
/// same directories, never the server's on one side and the launch's on the other. An explicit
/// path (containing a separator), or a non-isolated policy, is left untouched.
pub fn isolated_command_in(
    program: impl AsRef<OsStr>,
    policy: &EnvPolicy,
    context: &LaunchContext,
) -> Command {
    let program = resolve_program_in(program.as_ref(), policy, context);
    let mut cmd = Command::new(program);
    apply_env_policy_with_context(&mut cmd, policy, context.path());
    cmd
}

/// Directories where the tools a user installs by hand or through a package manager
/// usually live, after the host's own `PATH`. The same places the Claude Code CLI
/// probes (`find_claude_cli`), plus the bin directory of each installed Node version
/// (npm-global tools such as `codex`). Only the ones that exist are returned.
#[cfg(unix)]
fn standard_dirs() -> Vec<PathBuf> {
    let mut dirs = vec![
        PathBuf::from("/opt/homebrew/bin"),
        PathBuf::from("/opt/homebrew/sbin"),
        PathBuf::from("/usr/local/bin"),
    ];
    if let Some(home) = dirs::home_dir() {
        dirs.extend(
            [
                ".npm-global/bin",
                ".local/bin",
                ".yarn/bin",
                ".cargo/bin",
                ".bun/bin",
                "Library/pnpm",
            ]
            .into_iter()
            .map(|sub| home.join(sub)),
        );
        // nvm: every installed Node version may hold a globally installed CLI.
        if let Ok(versions) = std::fs::read_dir(home.join(".nvm/versions/node")) {
            let mut bins: Vec<PathBuf> = versions
                .flatten()
                .map(|entry| entry.path().join("bin"))
                .collect();
            bins.sort();
            bins.reverse();
            dirs.extend(bins);
        }
    }
    dirs.retain(|dir| dir.is_dir());
    dirs
}

#[cfg(not(unix))]
fn standard_dirs() -> Vec<PathBuf> {
    Vec::new()
}

/// The directories a provider program is searched in, in order: the host's `PATH`,
/// then the usual install places (`standard_dirs`) not already listed. A host `PATH`
/// wins, as it does for the Claude Code CLI.
pub fn search_dirs(host_path: &OsStr) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = std::env::split_paths(host_path)
        .filter(|dir| !dir.as_os_str().is_empty())
        .collect();
    for dir in standard_dirs() {
        if !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }
    dirs
}

/// The `PATH` a provider child runs with: [`search_dirs`] joined.
pub fn augmented_path(host_path: &OsStr) -> std::ffi::OsString {
    std::env::join_paths(search_dirs(host_path)).unwrap_or_else(|_| host_path.to_owned())
}

/// The file a bare program name designates, looked up in [`search_dirs`] of the given
/// [`LaunchContext`]; an explicit path (containing a separator) or an unknown name is
/// returned unchanged, so a missing program still fails at spawn as `NotFound` — absence
/// is a spawn error, never a silent fallback to another `PATH`.
fn resolve_program_in(program: &OsStr, policy: &EnvPolicy, context: &LaunchContext) -> PathBuf {
    let given = PathBuf::from(program);
    if !policy.is_isolated() || given.components().count() != 1 {
        return given;
    }
    context.locate(program).unwrap_or(given)
}

/// An immutable snapshot of what a launch may search: the `PATH` its child environment will
/// carry AND the working directory relative `PATH` entries are resolved against. Captured
/// ONCE at a boundary (a session opening, a cache entry, a probe) and shared by resolution,
/// the child environment and any cache key, so none of them can read two different `PATH`s
/// (or two different cwds) and disagree about which `codex`, `gh` or `claude` runs.
///
/// The `PATH` is CAPTURED here, never re-read: when the launch environment names one that
/// value is used, otherwise the host's `PATH` is taken NOW (so a later host change cannot make
/// resolution and the child env disagree).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LaunchContext {
    path: Option<std::ffi::OsString>,
    /// The directory the launch runs in; a RELATIVE `PATH` entry is resolved against it (the
    /// child gets that cwd as `current_dir`, so this is the same base the child would use).
    cwd: Option<PathBuf>,
}

impl LaunchContext {
    /// The host's `PATH` and no explicit cwd (read once, then immutable).
    pub fn capture() -> Self {
        Self {
            path: std::env::var_os("PATH"),
            cwd: None,
        }
    }

    /// A context pinned to an explicit `PATH` (the child's final one); `None` captures the
    /// host's `PATH` now (still a snapshot, never a later read).
    pub fn from_path(path: Option<std::ffi::OsString>) -> Self {
        Self {
            path: path.or_else(|| std::env::var_os("PATH")),
            cwd: None,
        }
    }

    /// The context an explicit launch environment pins: its `PATH` entry, the last one
    /// winning — the same rule `Command::env` applies to the child, and the same
    /// case-insensitive spelling on Windows (`Path` counts). An environment that sets NO
    /// `PATH` captures the host's now, so resolution and the child env are one reading.
    pub fn from_env<I, K, V>(env: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: AsRef<OsStr>,
        V: AsRef<OsStr>,
    {
        let mut path = None;
        for (name, value) in env {
            let Some(name) = name.as_ref().to_str() else {
                continue;
            };
            if is_path_var(name) {
                path = Some(value.as_ref().to_owned());
            }
        }
        Self {
            path: path.or_else(|| std::env::var_os("PATH")),
            cwd: None,
        }
    }

    /// Pins the directory the launch runs in, so a relative `PATH` entry resolves against the
    /// same base the child would use (the adapters pass `launch.cwd`/`options.cwd`). It is made
    /// ABSOLUTE here: a relative cwd would resolve `bin` to `cwd/bin` for the server crawl and
    /// the child would then resolve `cwd/bin` again against its own `current_dir(cwd)` — a
    /// double prefix (review of 3db8122f).
    pub fn with_cwd(mut self, cwd: impl Into<PathBuf>) -> Self {
        let cwd = cwd.into();
        self.cwd = Some(std::path::absolute(&cwd).unwrap_or(cwd));
        self
    }

    /// The `PATH` this context resolves with (captured; `None` = the host had none).
    pub fn path(&self) -> Option<&OsStr> {
        self.path.as_deref()
    }

    /// The optional working directory pinned with [`Self::with_cwd`]. Internal
    /// probes use the same coordinate rather than resolving under a later cwd.
    pub(crate) fn cwd(&self) -> Option<&Path> {
        self.cwd.as_deref()
    }

    /// The launch cwd (already absolutized by [`Self::with_cwd`]). Test-only.
    #[cfg(test)]
    pub(crate) fn cwd_for_test(&self) -> Option<&Path> {
        self.cwd.as_deref()
    }

    /// The file a bare `program` designates under this context, when one exists.
    pub fn locate(&self, program: &OsStr) -> Option<PathBuf> {
        find_in_in(
            program,
            &search_dirs(self.effective_path().as_os_str()),
            self.cwd.as_deref(),
        )
    }

    /// The program a launch runs, resolved ONCE under this context: an explicit path (containing
    /// a separator) is returned as-is; a bare name is looked up in the context's `PATH` (with the
    /// launch cwd for relative entries); an unknown name comes back bare so spawn reports
    /// `NotFound`. This is what the adapters use to FREEZE the harness binary before the preflight
    /// and the app-server run it, so the MCP env cannot swap it (review of 094da84e).
    #[cfg(feature = "provider-codex")]
    pub(crate) fn resolve_program(&self, program: &OsStr, policy: &EnvPolicy) -> PathBuf {
        resolve_program_in(program, policy, self)
    }

    /// The `PATH` to search: what was captured. Never re-read from the host.
    fn effective_path(&self) -> std::ffi::OsString {
        self.path.clone().unwrap_or_default()
    }
}

/// The first directory of `dirs` holding a file called `program`. A RELATIVE directory is
/// resolved against `cwd` (the launch's), not the server's process cwd — the child runs in
/// `cwd`, so that is the base its own `PATH` entries mean. Without a cwd the server's stands.
fn find_in_in(program: &OsStr, dirs: &[PathBuf], cwd: Option<&Path>) -> Option<PathBuf> {
    dirs.iter()
        .map(|dir| {
            let dir = if dir.is_absolute() {
                dir.clone()
            } else if let Some(cwd) = cwd {
                cwd.join(dir)
            } else {
                dir.clone()
            };
            dir.join(program)
        })
        .find(|candidate| candidate.is_file())
}

/// A file holding a secret-bearing configuration, readable by its owner only and
/// deleted on drop.
///
/// The file lives alone in a fresh `0700` directory, so the directory can be
/// removed with it and no other user can list or replace the file.
#[derive(Debug)]
pub struct SecretFile {
    dir: PathBuf,
    path: PathBuf,
}

impl SecretFile {
    /// Writes `contents` to a new owner-only file named `file_name` under the
    /// system temp dir (or `TMPDIR`).
    pub fn create(file_name: &str, contents: &[u8]) -> std::io::Result<Self> {
        Self::create_in(&std::env::temp_dir(), file_name, contents)
    }

    /// Same as [`SecretFile::create`], under `parent`.
    pub fn create_in(parent: &Path, file_name: &str, contents: &[u8]) -> std::io::Result<Self> {
        let dir = parent.join(format!("nexus-{}", uuid::Uuid::new_v4().simple()));
        create_private_dir(&dir)?;
        let path = dir.join(file_name);
        let written = write_private_file(&path, contents);
        if let Err(error) = written {
            let _ = std::fs::remove_dir_all(&dir);
            return Err(error);
        }
        Ok(Self { dir, path })
    }

    /// Path to hand to the child process.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for SecretFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
        let _ = std::fs::remove_dir(&self.dir);
    }
}

/// Creates a directory (and its parents) that only the current user can enter, or
/// tightens one that already exists. Used for the dedicated `HOME` of a provider
/// instance, which holds that agent's own credentials.
#[cfg(unix)]
pub fn ensure_private_dir(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    // A directory that already existed keeps its mode through `create`: tighten it.
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
}

/// See the Unix variant.
#[cfg(not(unix))]
pub fn ensure_private_dir(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)
}

#[cfg(unix)]
fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new().mode(0o700).create(dir)
}

#[cfg(not(unix))]
fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir(dir)
}

#[cfg(unix)]
fn write_private_file(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    // `create_new`: never follow or reuse something already at that path.
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(contents)?;
    file.sync_all()
}

#[cfg(not(unix))]
fn write_private_file(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)?;
    file.write_all(contents)?;
    file.sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::ffi::OsString;

    fn host() -> Vec<(OsString, OsString)> {
        [
            ("PATH", "/usr/bin"),
            ("HOME", "/home/host"),
            ("LANG", "C.UTF-8"),
            ("NEO4J_PASSWORD", "db-secret"),
            ("PO_JWT_SECRET", "signing-secret"),
            ("ANTHROPIC_API_KEY", "anthropic-secret"),
            ("CLAUDE_CODE_USE_BEDROCK", "1"),
            ("AWS_SECRET_ACCESS_KEY", "aws-secret"),
            ("OPENAI_API_KEY", "openai-secret"),
            ("MY_TOOLCHAIN", "stable"),
        ]
        .into_iter()
        .map(|(name, value)| (OsString::from(name), OsString::from(value)))
        .collect()
    }

    fn envs_after(policy: &EnvPolicy) -> HashMap<String, String> {
        let mut cmd = Command::new("/nonexistent/provider");
        // Set before the policy on purpose: it must not survive `env_clear`.
        cmd.env("SET_TOO_EARLY", "x");
        apply_env_policy_from(&mut cmd, policy, host());
        cmd.as_std()
            .get_envs()
            .filter_map(|(name, value)| {
                Some((
                    name.to_string_lossy().into_owned(),
                    value?.to_string_lossy().into_owned(),
                ))
            })
            .collect()
    }

    #[test]
    fn base_allowlist_keeps_what_a_program_needs_and_nothing_secret() {
        let envs = envs_after(&EnvPolicy::allowlist());
        let mut names: Vec<&str> = envs.keys().map(String::as_str).collect();
        names.sort_unstable();
        assert_eq!(names, ["HOME", "LANG", "PATH"]);
    }

    #[test]
    fn claude_code_policy_adds_only_its_two_prefixes() {
        let envs = envs_after(&EnvPolicy::claude_code());
        let mut names: Vec<&str> = envs.keys().map(String::as_str).collect();
        names.sort_unstable();
        assert_eq!(
            names,
            [
                "ANTHROPIC_API_KEY",
                "CLAUDE_CODE_USE_BEDROCK",
                "HOME",
                "LANG",
                "PATH"
            ]
        );
        assert_eq!(envs["HOME"], "/home/host", "Claude keeps the real home");
    }

    #[test]
    fn named_inheritance_and_dedicated_home() {
        let policy = EnvPolicy::allowlist()
            .with_inherited(["MY_TOOLCHAIN"])
            .with_home("/var/lib/po/providers/codex-1");
        let envs = envs_after(&policy);
        assert_eq!(envs.get("MY_TOOLCHAIN").map(String::as_str), Some("stable"));
        assert_eq!(envs["HOME"], "/var/lib/po/providers/codex-1");
        assert_eq!(envs["USERPROFILE"], "/var/lib/po/providers/codex-1");
        assert!(!envs.contains_key("OPENAI_API_KEY"));
        assert!(!envs.contains_key("NEO4J_PASSWORD"));
    }

    #[test]
    fn inherit_all_touches_nothing() {
        let envs = envs_after(&EnvPolicy::InheritAll);
        assert_eq!(envs.len(), 1, "only what the caller set explicitly");
        assert!(envs.contains_key("SET_TOO_EARLY"));
        assert!(EnvPolicy::InheritAll.allows("NEO4J_PASSWORD"));
        assert!(!EnvPolicy::InheritAll.is_isolated());
        // The builders are no-ops on InheritAll rather than a silent upgrade.
        assert_eq!(
            EnvPolicy::InheritAll.with_inherited(["X"]).with_home("/h"),
            EnvPolicy::InheritAll
        );
    }

    #[test]
    fn an_empty_prefix_does_not_open_everything() {
        let policy = EnvPolicy::Allowlist {
            inherit: Vec::new(),
            inherit_prefixes: vec![String::new()],
            home: None,
        };
        assert!(!policy.allows("NEO4J_PASSWORD"));
        assert!(policy.allows("PATH"));
    }

    #[test]
    fn secret_file_is_private_and_removed_on_drop() {
        let parent = tempfile::tempdir().unwrap();
        let file = SecretFile::create_in(parent.path(), "mcp.json", b"{\"token\":\"t\"}").unwrap();
        let path = file.path().to_path_buf();
        let dir = path.parent().unwrap().to_path_buf();
        assert_eq!(std::fs::read(&path).unwrap(), b"{\"token\":\"t\"}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let file_mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            let dir_mode = std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
            assert_eq!(file_mode, 0o600);
            assert_eq!(dir_mode, 0o700);
        }
        drop(file);
        assert!(!path.exists());
        assert!(!dir.exists());
    }

    /// A fresh directory under the system temp dir, removed by the caller.
    fn scratch_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("nexus-spawn-{tag}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn the_child_path_keeps_the_host_path_first_then_the_standard_tool_dirs() {
        // Built with `join_paths`, never a literal `:`: the separator of a `PATH` is `;` on
        // Windows, where `split_paths("/usr/bin:/bin")` yields ONE entry (measured by this
        // very test failing on windows-latest).
        let host = std::env::join_paths(["/usr/bin", "/bin"]).unwrap();
        let dirs = search_dirs(&host);
        assert_eq!(dirs[0], PathBuf::from("/usr/bin"));
        assert_eq!(dirs[1], PathBuf::from("/bin"));
        // No entry twice, even when the host already lists a standard dir.
        let again = search_dirs(&std::env::join_paths(["/usr/local/bin", "/usr/bin"]).unwrap());
        assert_eq!(
            again
                .iter()
                .filter(|d| **d == Path::new("/usr/local/bin"))
                .count(),
            1
        );
        let envs = envs_after(&EnvPolicy::allowlist());
        let child_path = envs.get("PATH").expect("PATH is on the allowlist");
        assert!(child_path.starts_with("/usr/bin"), "{child_path}");
    }

    /// Windows spells the variable `Path` as often as `PATH`. MESURÉ le 03/12/2026 : une
    /// comparaison stricte laissait `Path` recopié tel quel, puis le repli ajoutait un
    /// `PATH` vide — la MÊME variable écrite deux fois. L'enfant perdait son PATH et la
    /// conformance Windows tombait sur « provider process exited ».
    ///
    /// La branche Windows de ce test ne s'exécute que sur Windows (c'est la CI qui la
    /// joue, et elle était rouge avant ce correctif).
    #[test]
    fn a_host_path_spelled_with_another_case_is_augmented_once_under_its_own_name() {
        let host = vec![(OsString::from("Path"), OsString::from("/usr/bin"))];
        let mut cmd = Command::new("/nonexistent/provider");
        apply_env_policy_from(&mut cmd, &EnvPolicy::allowlist(), host);
        let envs: Vec<(String, String)> = cmd
            .as_std()
            .get_envs()
            .filter_map(|(name, value)| {
                Some((
                    name.to_string_lossy().into_owned(),
                    value?.to_string_lossy().into_owned(),
                ))
            })
            .collect();
        if cfg!(windows) {
            let path_like: Vec<&(String, String)> = envs
                .iter()
                .filter(|(name, _)| name.eq_ignore_ascii_case("PATH"))
                .collect();
            assert_eq!(
                path_like.len(),
                1,
                "one PATH-like variable, never two: {envs:?}"
            );
            assert_eq!(
                path_like[0].0, "Path",
                "the host spelling is kept: {envs:?}"
            );
            assert!(path_like[0].1.starts_with("/usr/bin"), "{}", path_like[0].1);
        } else {
            // Off Windows, `Path` is an ordinary variable and the child gets the
            // platform's own `PATH` — exactly one.
            assert_eq!(
                envs.iter().filter(|(name, _)| name == "PATH").count(),
                1,
                "{envs:?}"
            );
        }
    }

    #[test]
    fn a_bare_program_name_resolves_on_the_search_path() {
        let dir = scratch_dir("resolve");
        let tool = dir.join("nexus-fake-tool");
        std::fs::write(&tool, b"#!/bin/sh\n").unwrap();
        let found = find_in_in(
            OsStr::new("nexus-fake-tool"),
            std::slice::from_ref(&dir),
            None,
        );
        assert_eq!(found.as_deref(), Some(tool.as_path()));
        let missing = find_in_in(OsStr::new("nexus-absent"), std::slice::from_ref(&dir), None);
        assert_eq!(missing, None);
        // An explicit path is never searched: it is used as given.
        let explicit = resolve_program_in(
            OsStr::new("/nonexistent/dir/codex"),
            &EnvPolicy::allowlist(),
            &LaunchContext::capture(),
        );
        assert_eq!(explicit, PathBuf::from("/nonexistent/dir/codex"));
        // An unknown bare name comes back unchanged: it fails at spawn as NotFound.
        let unknown = resolve_program_in(
            OsStr::new("nexus-no-such-tool-anywhere"),
            &EnvPolicy::allowlist(),
            &LaunchContext::capture(),
        );
        assert_eq!(unknown, PathBuf::from("nexus-no-such-tool-anywhere"));
        // Inherit-all is the legacy Claude Code behaviour: no resolution at all.
        let legacy = resolve_program_in(
            OsStr::new("nexus-no-such-tool-anywhere"),
            &EnvPolicy::InheritAll,
            &LaunchContext::capture(),
        );
        assert_eq!(legacy, PathBuf::from("nexus-no-such-tool-anywhere"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// RESOLUTION only (the command is inspected, never run): a bare name present under the
    /// SAME name in two directories resolves to the one the launch environment names, not the
    /// one the server's own `PATH` names. This is the defect of 04/12/2026 — `isolated_command`
    /// resolved against the server's `PATH` BEFORE the launch environment was applied, so a
    /// homonym A won against the explicitly chosen B. The process that actually RUNS is
    /// covered by `a_bare_program_actually_runs_the_explicit_binary_and_not_the_host_homonym`.
    ///
    /// ROUGE without the fix: no context existed, so `isolated_command` could only read
    /// the host's `PATH`. Here both readings are supplied explicitly, so the test does
    /// not mutate `std::env` and can run in parallel with the others.
    #[test]
    fn a_bare_program_resolves_to_the_explicit_path_over_the_host_homonym() {
        let a_dir = scratch_dir("homonym-a-host");
        let b_dir = scratch_dir("homonym-b-explicit");
        let name = "nexus-homonym-tool";
        std::fs::write(a_dir.join(name), b"#!/bin/sh\n# A (host)\n").unwrap();
        std::fs::write(b_dir.join(name), b"#!/bin/sh\n# B (explicit)\n").unwrap();
        let a_path = std::env::join_paths([&a_dir]).unwrap();
        let b_path = std::env::join_paths([&b_dir]).unwrap();
        // The two readings a launch could produce: the server's PATH (A), the launch
        // environment (B). Only the second is what the child actually carries.
        let host = LaunchContext::from_path(Some(a_path.clone()));
        let explicit = LaunchContext::from_path(Some(b_path.clone()));
        assert_eq!(
            resolve_program_in(OsStr::new(name), &EnvPolicy::allowlist(), &host),
            a_dir.join(name),
            "the server's PATH does name A — the old, wrong reading"
        );
        assert_eq!(
            resolve_program_in(OsStr::new(name), &EnvPolicy::allowlist(), &explicit),
            b_dir.join(name),
            "the final explicit PATH must name B, never A"
        );
        // The command the fix builds starts B, not A.
        let cmd = isolated_command_in(name, &EnvPolicy::allowlist(), &explicit);
        assert_eq!(cmd.as_std().get_program(), b_dir.join(name).as_os_str());
        // A context built from an explicit launch environment pins the same PATH
        // (last entry wins, exactly as `Command::env` will apply it).
        let from_env = LaunchContext::from_env([("PATH", b_path.to_str().unwrap())]);
        assert_eq!(
            from_env.locate(OsStr::new(name)),
            Some(b_dir.join(name)),
            "the context built from the launch env resolves B"
        );
        // A launch that sets no PATH captures the host's NOW (a snapshot, not a later read):
        // it resolves exactly as `capture` does, because that is the value it took.
        assert_eq!(
            LaunchContext::from_env(std::iter::empty::<(&str, &str)>()).path(),
            LaunchContext::capture().path()
        );
        // Absence is real, not a PATH defect: an unknown name comes back bare so spawn
        // reports `NotFound` instead of silently running the server's homonym.
        assert_eq!(
            resolve_program_in(
                OsStr::new("nexus-no-such-tool-anywhere"),
                &EnvPolicy::allowlist(),
                &explicit,
            ),
            PathBuf::from("nexus-no-such-tool-anywhere")
        );
        let _ = std::fs::remove_dir_all(&a_dir);
        let _ = std::fs::remove_dir_all(&b_dir);
    }

    /// The measured LAUNCH (Unix): two EXECUTABLES of the SAME name, A on the host `PATH`
    /// and B the binary the launch environment names. The command the fix builds RUNS B and
    /// B's own marker — not A's — is what comes out, so the resolution above is proven by a
    /// real process, not only by inspecting the command.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_bare_program_actually_runs_the_explicit_binary_and_not_the_host_homonym() {
        use std::os::unix::fs::PermissionsExt;
        let a_dir = scratch_dir("run-a-host");
        let b_dir = scratch_dir("run-b-explicit");
        let name = "nexus-run-homonym";
        let a_bin = a_dir.join(name);
        let b_bin = b_dir.join(name);
        std::fs::write(&a_bin, b"#!/bin/sh\necho A\n").unwrap();
        std::fs::write(&b_bin, b"#!/bin/sh\necho B\n").unwrap();
        for bin in [&a_bin, &b_bin] {
            std::fs::set_permissions(bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let b_path = std::env::join_paths([&b_dir]).unwrap();
        let context = LaunchContext::from_path(Some(b_path));
        let mut cmd = isolated_command_in(name, &EnvPolicy::allowlist(), &context);
        cmd.stdout(std::process::Stdio::piped());
        let output = cmd.output().await.expect("the explicit binary runs");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success(), "exit: {:?}", output.status);
        assert!(
            stdout.contains('B'),
            "ran the explicit binary B, got: {stdout:?}"
        );
        assert!(
            !stdout.contains('A'),
            "the host homonym A must not run: {stdout:?}"
        );
        let _ = std::fs::remove_dir_all(&a_dir);
        let _ = std::fs::remove_dir_all(&b_dir);
    }

    /// The launch context takes the LAST `PATH` entry — the rule `Command::env` applies to
    /// the child — and recognises the Windows spelling of the variable only there.
    #[test]
    fn the_launch_context_takes_the_last_path_and_the_windows_spelling() {
        let last = LaunchContext::from_env([("PATH", "/first"), ("PATH", "/second")]);
        assert_eq!(last.path(), Some(OsStr::new("/second")));
        let spelled = LaunchContext::from_env([("Path", "/win")]);
        if cfg!(windows) {
            assert_eq!(spelled.path(), Some(OsStr::new("/win")));
        } else {
            // `Path` is not the variable off Windows: the entry is ignored and the host's PATH
            // is captured (a snapshot), never the `/win` value.
            assert_ne!(
                spelled.path(),
                Some(OsStr::new("/win")),
                "a `Path` spelling is not honored off Windows"
            );
            assert_eq!(spelled.path(), LaunchContext::capture().path());
        }
    }

    /// `with_cwd` makes the launch cwd ABSOLUTE, so a relative `PATH` entry resolved against it
    /// is not prefixed twice (`cwd/bin` for the server crawl, then `cwd` again by the child's
    /// `current_dir`). Deterministic: no chdir needed (review of 3db8122f).
    #[test]
    fn with_cwd_absolutizes_so_a_relative_entry_is_not_double_prefixed() {
        let ctx = LaunchContext::from_path(None).with_cwd("relative-dir");
        assert!(
            ctx.cwd_for_test().expect("cwd set").is_absolute(),
            "with_cwd must absolutize the launch cwd"
        );
    }

    /// A context that captured NO `PATH` must not inherit a LATER host `PATH`: the child PATH is
    /// the empty base (standard directories), never the host's late `B`. Injected host env, so no
    /// process-global mutation (review of 3db8122f).
    #[cfg(unix)]
    #[tokio::test]
    async fn a_context_that_captured_no_path_does_not_inherit_a_late_host_path() {
        let mut sh = Command::new("/bin/sh");
        apply_env_policy_with_path(
            &mut sh,
            &EnvPolicy::allowlist(),
            vec![(
                std::ffi::OsString::from("PATH"),
                std::ffi::OsString::from("/late-B-dir:/bin"),
            )],
            PathBase::Context(None),
        );
        sh.args(["-c", "printf %s \"$PATH\""]);
        let out = sh.output().await.expect("the shell runs");
        let child_path = String::from_utf8_lossy(&out.stdout);
        assert!(
            !child_path.contains("late-B-dir"),
            "a captured-absent PATH must not inherit a late host PATH: {child_path}"
        );
    }

    /// A RELATIVE launch cwd and a relative `bin` PATH entry: the resolved program is ABSOLUTE
    /// (the cwd was absolutized), so setting a relative `current_dir` does not double-prefix and
    /// the tool RUNS (not just an `is_absolute` accessor) — review of 365dfad5.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_relative_launch_cwd_runs_the_resolved_tool() {
        use std::os::unix::fs::PermissionsExt;
        let base = std::env::current_dir().expect("a cwd");
        let t = tempfile::Builder::new()
            .prefix("toolchain-relcwd-")
            .tempdir_in(&base)
            .expect("a temp under the cwd");
        std::fs::create_dir_all(t.path().join("bin")).unwrap();
        let tool = t.path().join("bin").join("tool");
        std::fs::write(&tool, b"#!/bin/sh\necho REL-CWD-OK\n").unwrap();
        std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
        let rel = t.path().file_name().unwrap().to_os_string(); // relative to the server cwd
        let ctx = LaunchContext::from_path(Some("bin".into())).with_cwd(rel.clone());
        let mut cmd = isolated_command_in("tool", &EnvPolicy::allowlist(), &ctx);
        assert!(
            Path::new(cmd.as_std().get_program()).is_absolute(),
            "the resolution must be absolute (no double prefix)"
        );
        cmd.current_dir(rel); // a caller sets a RELATIVE cwd, as Codex/ACP do
        let out = cmd.output().await.expect("the tool runs");
        assert!(
            String::from_utf8_lossy(&out.stdout).contains("REL-CWD-OK"),
            "the resolved tool ran: {:?}",
            String::from_utf8_lossy(&out.stdout)
        );
    }

    /// A RELATIVE `PATH` entry resolves against the LAUNCH cwd (the child runs there), not the
    /// server's process cwd. The launch cwd's `bin/tool` wins over an absolute directory listed
    /// after it — and the adapters pass that cwd (`codex` checked here as the representative).
    #[cfg(unix)]
    #[test]
    fn a_relative_path_entry_resolves_against_the_launch_cwd() {
        use std::os::unix::fs::PermissionsExt;
        let launch = tempfile::tempdir().unwrap(); // the launch cwd (B)
        let other = tempfile::tempdir().unwrap(); // an absolute dir listed after `bin`
        std::fs::create_dir_all(launch.path().join("bin")).unwrap();
        let b_tool = launch.path().join("bin").join("tool");
        let a_tool = other.path().join("tool");
        std::fs::write(&b_tool, b"#!/bin/sh\necho B\n").unwrap();
        std::fs::write(&a_tool, b"#!/bin/sh\necho A\n").unwrap();
        for f in [&b_tool, &a_tool] {
            std::fs::set_permissions(f, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        // PATH = a RELATIVE `bin` (means "bin under the launch cwd") then the absolute other dir.
        let path = std::env::join_paths([std::path::Path::new("bin"), other.path()]).unwrap();
        let ctx =
            LaunchContext::from_path(Some(path.clone())).with_cwd(launch.path().to_path_buf());
        let cmd = isolated_command_in("tool", &EnvPolicy::allowlist(), &ctx);
        assert_eq!(
            cmd.as_std().get_program(),
            b_tool.as_os_str(),
            "the relative `bin` must resolve against the launch cwd (B), not the server cwd"
        );
        // The Codex caller passes `launch.cwd` to the same resolution. `provider-codex` is OFF
        // by default, so this block is compiled only with the feature — the generic assertion
        // above proves the resolution without it.
        #[cfg(feature = "provider-codex")]
        {
            let launch_spec = crate::providers::codex::transport::Launch {
                program: std::path::PathBuf::from("tool"),
                args: Vec::new(),
                env_policy: EnvPolicy::allowlist(),
                env: vec![("PATH".to_string(), path.to_string_lossy().into_owned())],
                cwd: launch.path().to_path_buf(),
            };
            let cmd = crate::providers::codex::transport::command(&launch_spec);
            assert_eq!(
                cmd.as_std().get_program(),
                b_tool.as_os_str(),
                "the Codex caller must pass the launch cwd through"
            );
        }
    }

    /// The CHILD half of the snapshot test (subprocess-isolated, host PATH = B from the parent):
    /// a context pinned to A makes BOTH the resolved program AND the child environment's PATH A,
    /// so a helper the child spawns by name resolves A too — never the host B.
    #[cfg(unix)]
    #[tokio::test]
    async fn path_snapshot_child() {
        let Ok(a_dir) = std::env::var("NEXUS_PATH_SNAP_A") else {
            return; // not the isolated child
        };
        println!("PATH-SNAP-CHILD-RAN");
        let ctx = LaunchContext::from_path(Some(std::ffi::OsString::from(a_dir.clone())));
        // Program: resolved from the snapshot A, not the host B.
        let cmd = isolated_command_in("tool", &EnvPolicy::allowlist(), &ctx);
        assert_eq!(
            cmd.as_std().get_program(),
            std::path::Path::new(&a_dir).join("tool").as_os_str(),
            "the program must come from the snapshot A, not the host B"
        );
        // Helper: the child environment carries the SAME PATH (A first), so a helper the child
        // spawns by bare name resolves A.
        let mut sh = isolated_command_in("/bin/sh", &EnvPolicy::allowlist(), &ctx);
        sh.args(["-c", "printf %s \"$PATH\""]);
        let out = sh.output().await.expect("the shell runs");
        let child_path = String::from_utf8_lossy(&out.stdout).into_owned();
        let first = std::env::split_paths(&std::ffi::OsString::from(child_path.clone()))
            .next()
            .map(|p| p.to_string_lossy().into_owned());
        assert_eq!(
            first,
            Some(a_dir.clone()),
            "the child PATH must start with the snapshot A (helpers resolve A): {child_path}"
        );
    }

    /// The PARENT half: pins the CHILD's host `PATH` to B and passes A in the environment, so a
    /// context pinned to A must make program AND child PATH A. Asserts the child's sentinel so a
    /// filter that matched nothing cannot pass silently.
    #[cfg(unix)]
    #[test]
    fn the_child_path_and_program_come_from_the_snapshot_not_the_host() {
        use std::os::unix::fs::PermissionsExt;
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        for (dir, marker) in [(&a, "A"), (&b, "B")] {
            let f = dir.path().join("tool");
            std::fs::write(&f, format!("#!/bin/sh\necho {marker}\n")).unwrap();
            std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let mut host: Vec<_> =
            std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()).collect();
        host.insert(0, b.path().to_path_buf()); // host PATH = B first
        let exe = std::env::current_exe().expect("the test binary");
        let out = std::process::Command::new(&exe)
            .args(["path_snapshot_child", "--test-threads", "1", "--nocapture"])
            .env("PATH", std::env::join_paths(&host).unwrap())
            .env("NEXUS_PATH_SNAP_A", a.path().to_string_lossy().into_owned())
            .output()
            .expect("spawn the isolated child");
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success() && stdout.contains("PATH-SNAP-CHILD-RAN"),
            "the isolated child must have run and passed; stdout={stdout:?} stderr={:?}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}
