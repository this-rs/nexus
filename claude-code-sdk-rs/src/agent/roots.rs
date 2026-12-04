//! The EFFECTIVE paths of a session's roots.
//!
//! A host opens a session in a directory the person named. That name is often an alias:
//! `/Users/x/projects/po/backend` is a symlink to the real tree (measured 04/12/2026 on this
//! very installation, and the audit `401bf564` made it a parity task). Every harness then
//! builds a sandbox description out of the roots it is given — Codex fills `cwd` of
//! `thread/start` and the `writableRoots` of its `turn/start`, nexus-tools canonicalizes on
//! its own, a CLI may or may not. A sandbox policy that names an ALIAS does not describe the
//! paths the tools actually touch: the alias resolves elsewhere, so a write to the real tree
//! is refused although the person authorized that very directory, and a write the person did
//! NOT authorize could pass if the alias would have resolved there.
//!
//! So the roots are made effective ONCE, before anything is opened:
//!
//! * the declared path is resolved (`canonicalize`: symlinks, `..`, case);
//! * the resolved path names exactly the same directory (same inode) — resolving is faithful,
//!   never a widening: it says the same place in the spelling the filesystem uses;
//! * a root that cannot be resolved (absent, dangling, unreadable) is never invented from a
//!   lexical guess: the working directory refuses the opening (a [`RootProblem`]), an extra
//!   directory is dropped and REPORTED ([`Roots::dropped`], a `roots_resolved` notice) —
//!   never silently granted, never silently ignored;
//! * an extra directory that resolves to a file is dropped the same way.
//!
//! This module decides nothing about PERMISSION: it does not know the deny list, the parent
//! envelope or the project consents. It answers "which directories did the person name, in
//! the spelling the sandbox must use". The perimeter stays the caller's decision.

use std::path::{Path, PathBuf};

/// An extra directory the host asked for and that cannot be represented.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DroppedRoot {
    /// The path as it was declared.
    pub declared: PathBuf,
    /// The bounded OS answer, for the notice.
    pub reason: String,
}

/// The roots of one session, in their effective spelling.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Roots {
    /// The working directory, resolved.
    pub cwd: PathBuf,
    /// The extra directories that exist, resolved, in the order they were given.
    pub extra_dirs: Vec<PathBuf>,
    /// `(declared, effective)` for every root whose spelling changed.
    pub renamed: Vec<(PathBuf, PathBuf)>,
    /// Extra directories that could not be kept. Never silently granted.
    pub dropped: Vec<DroppedRoot>,
}

impl Roots {
    /// Whether the resolution changed anything worth telling the host about.
    pub fn changed(&self) -> bool {
        !self.dropped.is_empty() || !self.renamed.is_empty()
    }

    /// The `roots_resolved` notice payload: what was renamed and what was dropped. Empty when
    /// nothing changed (`None`).
    pub fn notice_data(&self) -> Option<serde_json::Value> {
        if !self.changed() {
            return None;
        }
        Some(serde_json::json!({
            "renamed": self
                .renamed
                .iter()
                .map(|(declared, effective)| {
                    serde_json::json!({
                        "declared": declared.display().to_string(),
                        "effective": effective.display().to_string(),
                    })
                })
                .collect::<Vec<_>>(),
            "dropped": self
                .dropped
                .iter()
                .map(|root| {
                    serde_json::json!({
                        "declared": root.declared.display().to_string(),
                        "reason": root.reason,
                    })
                })
                .collect::<Vec<_>>(),
        }))
    }
}

/// Why a session cannot be opened with the working directory it was given.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RootProblem {
    /// The working directory does not resolve (absent, dangling link, unreadable).
    CwdUnresolvable {
        /// The path the host wrote.
        declared: String,
        /// The bounded OS answer.
        reason: String,
    },
    /// The working directory resolves, but it is not a directory.
    CwdNotADirectory {
        /// The path the host wrote.
        declared: String,
    },
}

impl std::fmt::Display for RootProblem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::CwdUnresolvable { declared, reason } => write!(
                f,
                "the session's working directory '{declared}' cannot be resolved ({reason}): \
                 the sandbox cannot represent a directory that is not there"
            ),
            Self::CwdNotADirectory { declared } => write!(
                f,
                "the session's working directory '{declared}' is not a directory"
            ),
        }
    }
}

impl std::error::Error for RootProblem {}

/// The system's own symlinked prefixes, as `(name, target)` PAIRS, recognized only on the OS
/// where the operating system puts them there. A NAME alone is not enough: on Linux `/home` is
/// normally a real directory, and a chosen link there must be announced; on macOS `/home` is a
/// system link to the data volume. The pair rule silences exactly the links the OS made.
#[cfg(target_os = "macos")]
pub fn system_alias_pairs() -> &'static [(&'static str, &'static str)] {
    &[
        ("/tmp", "/private/tmp"),
        ("/var", "/private/var"),
        ("/etc", "/private/etc"),
        ("/home", "/System/Volumes/Data/home"),
    ]
}

/// No pair is recognized by default on other operating systems: a symlink there is announced.
#[cfg(not(target_os = "macos"))]
pub fn system_alias_pairs() -> &'static [(&'static str, &'static str)] {
    &[]
}

/// Whether `path` is a symlink the OPERATING SYSTEM made, for the given pairs. Pure in `pairs`
/// so the rule is testable without touching the machine.
pub fn is_recognized_system_alias(path: &Path, pairs: &[(&str, &str)]) -> bool {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return false;
    };
    if !meta.file_type().is_symlink() {
        return false;
    }
    let Ok(target) = std::fs::canonicalize(path) else {
        return false;
    };
    pairs
        .iter()
        .any(|(name, expected)| Path::new(name) == path && Path::new(expected) == target)
}

/// [`is_recognized_system_alias`] with this operating system's pairs.
pub fn is_system_alias(path: &Path) -> bool {
    is_recognized_system_alias(path, system_alias_pairs())
}

/// The OUTERMOST component of `path` that is a symlink the PERSON chose, not one the operating
/// system made.
///
/// Lexical ancestors: an aliased PARENT is exactly what must be found — `/root/alias/project`
/// is one alias, not a plain path, and detecting only the last component missed every case
/// where the person's whole tree is reached through a link (found by review, 04/12/2026).
fn alias_component(path: &Path) -> Option<PathBuf> {
    let mut found: Option<PathBuf> = None;
    for ancestor in path.ancestors() {
        if is_system_alias(ancestor) {
            continue;
        }
        let is_link = std::fs::symlink_metadata(ancestor)
            .map(|meta| meta.file_type().is_symlink())
            .unwrap_or(false);
        if is_link {
            // Walk UP: the outermost link is the one the person named.
            found = Some(ancestor.to_path_buf());
        }
    }
    found
}

/// Resolve the roots of a session: see the module documentation.
///
/// The working directory is mandatory (a [`RootProblem`] refuses the opening); extra
/// directories are optional and are dropped when they cannot be represented.
pub fn resolve(cwd: &Path, extra_dirs: &[PathBuf]) -> Result<Roots, RootProblem> {
    let effective_cwd =
        std::fs::canonicalize(cwd).map_err(|error| RootProblem::CwdUnresolvable {
            declared: cwd.display().to_string(),
            reason: error.to_string(),
        })?;
    if !effective_cwd.is_dir() {
        return Err(RootProblem::CwdNotADirectory {
            declared: cwd.display().to_string(),
        });
    }
    // `/var` and `/tmp` are themselves symlinks on macOS: a temporary directory can be
    // rewritten without the person having named any alias. That rename is kept out of the
    // notice (it is the same directory, spelled as the filesystem spells it) but the path
    // itself is always the effective one. A link the person DID name — the leaf, or any
    // ancestor — is announced.
    let mut roots = Roots {
        cwd: effective_cwd.clone(),
        extra_dirs: Vec::new(),
        renamed: Vec::new(),
        dropped: Vec::new(),
    };
    if effective_cwd != cwd && alias_component(cwd).is_some() {
        roots
            .renamed
            .push((cwd.to_path_buf(), effective_cwd.clone()));
    }
    for dir in extra_dirs {
        // A relative extra directory means "relative to where this session works", never
        // relative to the process that happened to start the harness (review, 04/12/2026).
        let declared = if dir.is_absolute() {
            dir.clone()
        } else {
            effective_cwd.join(dir)
        };
        match std::fs::canonicalize(&declared) {
            Ok(effective) if effective.is_dir() => {
                if effective != declared && alias_component(&declared).is_some() {
                    roots.renamed.push((dir.clone(), effective.clone()));
                }
                roots.extra_dirs.push(effective);
            },
            Ok(_) => roots.dropped.push(DroppedRoot {
                declared: dir.clone(),
                reason: "not a directory".to_owned(),
            }),
            Err(error) => roots.dropped.push(DroppedRoot {
                declared: dir.clone(),
                reason: error.to_string(),
            }),
        }
    }
    Ok(roots)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A temporary tree, and symlinks that survive the test.
    struct Bench {
        _dir: tempfile::TempDir,
        root: PathBuf,
    }

    impl Bench {
        fn new() -> Self {
            let dir = tempfile::tempdir().expect("a temp dir");
            let root = dir.path().canonicalize().expect("resolvable");
            Self { _dir: dir, root }
        }

        fn child(&self, name: &str) -> PathBuf {
            let path = self.root.join(name);
            std::fs::create_dir_all(&path).expect("a directory");
            path
        }

        /// A symlink. Unix only: a Windows symlink needs a privilege and a different call, so
        /// every test that needs one is gated rather than silently unrunnable (review, P1).
        #[cfg(unix)]
        fn link(&self, name: &str, target: &Path) -> PathBuf {
            let path = self.root.join(name);
            std::os::unix::fs::symlink(target, &path).expect("a symlink");
            path
        }
    }

    /// THE DEFECT (measured 04/12/2026, audit `401bf564`): the host's own root is a
    /// symlink, and the harness was handed the alias. The sandbox then names a path that no
    /// tool ever touches, so a write to the authorized tree is refused.
    #[cfg(unix)]
    #[test]
    fn a_symlinked_working_directory_resolves_to_the_tree_it_names() {
        let bench = Bench::new();
        let real = bench.child("real");
        let alias = bench.link("alias", &real);
        let roots = resolve(&alias, &[]).expect("resolves");
        assert_eq!(roots.cwd, real, "the harness is given the real tree");
        assert_eq!(
            roots.renamed,
            vec![(alias, real)],
            "the alias is said, never substituted silently"
        );
        assert_eq!(
            roots
                .notice_data()
                .and_then(|data| data["renamed"].as_array().cloned()),
            Some(vec![serde_json::json!({
                "declared": roots.renamed[0].0.display().to_string(),
                "effective": roots.renamed[0].1.display().to_string(),
            })])
        );
    }

    /// An alias whose target is OUTSIDE the directory that holds it: resolved, and said. The
    /// resolution does not grant anything by itself — the caller still decides whether that
    /// directory is authorized; what it must never do is hand a sandbox a path that resolves
    /// elsewhere.
    #[cfg(unix)]
    #[test]
    fn an_external_alias_is_resolved_and_reported() {
        let bench = Bench::new();
        let outside = bench.child("elsewhere");
        let alias = bench.link("escape", &outside);
        let roots = resolve(&bench.root, std::slice::from_ref(&alias)).expect("resolves");
        assert_eq!(roots.extra_dirs, vec![outside.clone()]);
        assert_eq!(roots.renamed, vec![(alias, outside)]);
    }

    /// A directory that is not there. An extra directory is dropped AND said; the working
    /// directory refuses the opening before anything runs.
    #[test]
    fn a_missing_directory_is_named_and_never_invented() {
        let bench = Bench::new();
        let missing = bench.root.join("not-there");
        let roots = resolve(&bench.root, std::slice::from_ref(&missing)).expect("the cwd resolves");
        assert!(roots.extra_dirs.is_empty(), "nothing is granted");
        assert_eq!(roots.dropped.len(), 1);
        assert_eq!(roots.dropped[0].declared, missing);
        assert!(roots.notice_data().is_some());

        let refused = resolve(&missing, &[]).expect_err("the cwd refuses");
        assert!(matches!(refused, RootProblem::CwdUnresolvable { .. }));
        assert!(refused.to_string().contains("not-there"));
    }

    /// A dangling WORKING directory (Unix: a link whose target is not there): nothing to
    /// represent, and no lexical guess.
    #[cfg(unix)]
    #[test]
    fn a_dangling_working_directory_refuses_the_opening() {
        let bench = Bench::new();
        let target = bench.root.join("not-yet");
        let alias = bench.link("later", &target);
        let err = resolve(&alias, &[]).expect_err("a dangling cwd refuses");
        assert!(matches!(err, RootProblem::CwdUnresolvable { .. }));
    }

    /// A DANGLING alias: today it reads as a lexically innocent path and would become a grant
    /// the day the target appears. It is dropped, and never kept as a root.
    #[cfg(unix)]
    #[test]
    fn a_dangling_alias_is_dropped_not_kept_for_later() {
        let bench = Bench::new();
        let target = bench.root.join("not-yet");
        let alias = bench.link("later", &target);
        let roots = resolve(&bench.root, std::slice::from_ref(&alias)).expect("the cwd resolves");
        assert!(
            roots.extra_dirs.is_empty(),
            "a dangling alias grants nothing"
        );
        assert_eq!(roots.dropped.len(), 1);
        assert_eq!(roots.dropped[0].declared, alias);

        let refused = resolve(&alias, &[]).expect_err("a dangling cwd refuses");
        assert!(matches!(refused, RootProblem::CwdUnresolvable { .. }));
    }

    /// A target that MOVED: the alias resolves while the target is there, and stops resolving
    /// after it moved. The same alias never silently keeps the old grant.
    #[cfg(unix)]
    #[test]
    fn a_moved_target_stops_resolving() {
        let bench = Bench::new();
        let target = bench.child("before");
        let alias = bench.link("moved", &target);
        assert_eq!(
            resolve(&bench.root, std::slice::from_ref(&alias))
                .expect("resolves")
                .extra_dirs,
            vec![target.clone()]
        );
        std::fs::rename(&target, bench.root.join("after")).expect("moved");
        let after = resolve(&bench.root, std::slice::from_ref(&alias)).expect("the cwd resolves");
        assert!(after.extra_dirs.is_empty(), "no root outlives its target");
        assert_eq!(after.dropped.len(), 1);
    }

    /// A file where a directory was asked for.
    #[test]
    fn a_file_is_not_a_root() {
        let bench = Bench::new();
        let file = bench.root.join("a-file");
        std::fs::write(&file, b"x").expect("a file");
        let roots = resolve(&bench.root, std::slice::from_ref(&file)).expect("the cwd resolves");
        assert!(roots.extra_dirs.is_empty());
        assert_eq!(roots.dropped[0].reason, "not a directory");

        let refused = resolve(&file, &[]).expect_err("a file refuses");
        assert!(matches!(refused, RootProblem::CwdNotADirectory { .. }));
    }

    /// The system's own temporary prefix is a symlink on macOS (`/var` → `/private/var`):
    /// the path is still made effective, but nobody named an alias, so nothing is announced.
    #[test]
    fn a_rewritten_temporary_prefix_is_not_announced() {
        let bench = Bench::new();
        let roots = resolve(&bench.root, &[bench.child("plain")]).expect("resolves");
        assert!(
            roots.renamed.is_empty(),
            "no alias was named: {}",
            roots.root_strings()
        );
        assert!(roots.notice_data().is_none());
    }

    impl Roots {
        fn root_strings(&self) -> String {
            format!(
                "cwd={} extra={:?}",
                self.cwd.display(),
                self.extra_dirs
                    .iter()
                    .map(|p| p.display().to_string())
                    .collect::<Vec<_>>()
            )
        }
    }

    /// An ALIASED PARENT — the person's whole tree reached through a link: the notice names it,
    /// so the effective spelling it grants is said (review, P2: only the leaf used to be seen).
    #[cfg(unix)]
    #[test]
    fn an_aliased_parent_is_announced() {
        let bench = Bench::new();
        let real_parent = bench.child("real-parent");
        let project = real_parent.join("project");
        std::fs::create_dir_all(&project).unwrap();
        let alias_parent = bench.link("alias-parent", &real_parent);
        let through_alias = alias_parent.join("project");

        let roots = resolve(&through_alias, &[]).expect("resolves");
        assert_eq!(roots.cwd, project.canonicalize().unwrap());
        assert_eq!(
            roots.renamed,
            vec![(through_alias, roots.cwd.clone())],
            "the aliased parent is said, not silently accepted"
        );
    }

    /// On a system with no recognized pair, NO name is silenced: a chosen link anywhere — even
    /// one named like a system prefix on another OS — is announced. The fake Linux `/home` case.
    #[test]
    fn on_linux_no_pair_is_recognized_by_default() {
        #[cfg(target_os = "macos")]
        assert!(system_alias_pairs().contains(&("/home", "/System/Volumes/Data/home")));
        #[cfg(not(target_os = "macos"))]
        assert!(
            system_alias_pairs().is_empty(),
            "Linux recognises no pair by default"
        );
    }

    /// The matcher is pure in its pairs: a link is a system alias only when BOTH its name and
    /// its target match a recognized pair.
    #[cfg(unix)]
    #[test]
    fn a_link_is_system_only_when_name_and_target_match() {
        let bench = Bench::new();
        let target = bench.child("real-target");
        let link = bench.link("chosen-link", &target);
        // The pair names the link by its REAL absolute path: the matcher compares `Path` values,
        // so a bare "/chosen-link" could never match (measured: the first version of this test
        // asserted a pair the matcher refuses by construction).
        let link_str = link.to_string_lossy().into_owned();
        let target_str = target.to_string_lossy().into_owned();

        assert!(is_recognized_system_alias(
            &link,
            &[(link_str.as_str(), target_str.as_str())]
        ));
        // Same name, wrong target: not the system's link.
        assert!(!is_recognized_system_alias(
            &link,
            &[(link_str.as_str(), "/somewhere/else")]
        ));
        // Right target, another name: not this link.
        assert!(!is_recognized_system_alias(
            &link,
            &[("/home", target_str.as_str())]
        ));
    }
}
