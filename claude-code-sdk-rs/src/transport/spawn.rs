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
/// `env_clear` also drops variables already set on the command.
pub fn apply_env_policy(cmd: &mut Command, policy: &EnvPolicy) {
    apply_env_policy_from(cmd, policy, std::env::vars_os());
}

/// [`apply_env_policy`] over an explicit host environment (for tests).
pub(crate) fn apply_env_policy_from<I>(cmd: &mut Command, policy: &EnvPolicy, host_env: I)
where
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
            // The child gets the same executable search as the Claude Code CLI (see
            // [`search_dirs`]): a daemon's PATH is `/usr/bin:/bin`, which hides `gh`,
            // `codex` and the npm-installed tools a login shell sees. The host's own
            // SPELLING is kept: Windows names it `Path`, and setting `PATH` as well would
            // write the same variable twice — measured 03/12/2026, that empty second
            // spelling made the child lose its PATH and the Windows conformance suite fail
            // with "provider process exited".
            cmd.env(&name, augmented_path(&value));
            saw_path = true;
        } else if policy.allows(name_str) {
            cmd.env(&name, &value);
        }
    }
    if !saw_path {
        cmd.env("PATH", augmented_path(OsStr::new("")));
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
fn is_path_var(name: &str) -> bool {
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
/// the `PATH` the child will actually carry, so the binary that runs is the one the
/// environment selects — the same rule `execvp` applies to the child, never the server's
/// inherited `PATH`. The environment `policy` installs is unchanged.
pub fn isolated_command_in(
    program: impl AsRef<OsStr>,
    policy: &EnvPolicy,
    context: &LaunchContext,
) -> Command {
    let program = resolve_program_in(program.as_ref(), policy, context);
    let mut cmd = Command::new(program);
    apply_env_policy(&mut cmd, policy);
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

/// An immutable snapshot of what a launch may search: at minimum the `PATH` its child
/// environment will carry. Captured ONCE at a boundary (a session opening, a cache
/// entry, a probe) and shared by resolution, the child environment and any cache key, so
/// none of them can read two different `PATH`s and disagree about which `codex`, `gh` or
/// `claude` runs.
///
/// `None` means "the server's own `PATH`", whatever it inherited: nothing is invented, so
/// a host with no `PATH` still resolves exactly as before.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LaunchContext {
    path: Option<std::ffi::OsString>,
}

impl LaunchContext {
    /// The host's `PATH` as it is right now (read once, then immutable).
    pub fn capture() -> Self {
        Self {
            path: std::env::var_os("PATH"),
        }
    }

    /// A context pinned to an explicit `PATH` (the child's final one); `None` falls back
    /// to the host's.
    pub fn from_path(path: Option<std::ffi::OsString>) -> Self {
        Self { path }
    }

    /// The context an explicit launch environment pins: its `PATH` entry, the last one
    /// winning — the same rule `Command::env` applies to the child, and the same
    /// case-insensitive spelling on Windows (`Path` counts). The `PATH` a launch does
    /// NOT set leaves [`Self::capture`]'s value in force.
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
        Self { path }
    }

    /// The `PATH` this context resolves with: the pinned one, else the host's.
    pub fn path(&self) -> Option<&OsStr> {
        self.path.as_deref()
    }

    /// The file a bare `program` designates under this context, when one exists.
    pub fn locate(&self, program: &OsStr) -> Option<PathBuf> {
        find_in(program, &search_dirs(self.effective_path().as_os_str()))
    }

    /// The `PATH` to search: what was pinned, else what the host has now.
    fn effective_path(&self) -> std::ffi::OsString {
        self.path
            .clone()
            .unwrap_or_else(|| std::env::var_os("PATH").unwrap_or_default())
    }
}

/// The first directory of `dirs` holding a file called `program`.
fn find_in(program: &OsStr, dirs: &[PathBuf]) -> Option<PathBuf> {
    dirs.iter()
        .map(|dir| dir.join(program))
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
        let found = find_in(OsStr::new("nexus-fake-tool"), std::slice::from_ref(&dir));
        assert_eq!(found.as_deref(), Some(tool.as_path()));
        let missing = find_in(OsStr::new("nexus-absent"), std::slice::from_ref(&dir));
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
        // A launch that sets no PATH leaves the snapshot on the host: nothing invented.
        assert_eq!(
            LaunchContext::from_env(std::iter::empty::<(&str, &str)>()).path(),
            None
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
            assert_eq!(spelled.path(), None);
        }
    }
}
