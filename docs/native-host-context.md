# Native shell: explicit host tooling context

`nexus-tools` keeps its default shell environment unchanged: `PATH`, locale and `TZ`, plus a
private `HOME`. A variable reaching the MCP server does **not** by itself authorize its Bash
children to inherit it. In particular, SSH agent access is never enabled by its mere presence.

## Launcher seam

A trusted harness can set **`NEXUS_TOOLS_ENV_INHERIT`**, a comma-separated list of variable
**names** it has authorized for this session, for example:

```text
NEXUS_TOOLS_ENV_INHERIT=SSH_AUTH_SOCK,CARGO_HOME,HTTPS_PROXY,SSL_CERT_FILE
```

It must also provide the corresponding authorized variables to the MCP process. This option
is for one stdio harness session; it is refused with `--listen` to avoid giving every HTTP client
the same process-wide grant. It does not discover a host login, move `HOME`, read credentials or
create absent values. An absent or empty list preserves the default policy. Surrounding whitespace,
empty entries and duplicate
names are harmless. An unknown or forbidden name refuses startup with a generic error, without
echoing the supplied list. Names are case-sensitive.

Before relying on this seam, the launcher must check that `nexus-tools --capabilities` reports
`"shell_env_inherit": true`. Older binaries do not consume the variable; missing/false support
must be diagnosed rather than advertised as working context propagation. The flag is false on
platforms without the Unix shell tools.

The public library equivalent is:

```rust,ignore
let env = nexus_tools::shell::EnvPolicy::default()
    .with_inherited(["SSH_AUTH_SOCK", "CARGO_HOME", "SSL_CERT_FILE"])?;
let shell = shell.with_env(env);
```

`shell::INHERITABLE_TOOLING_ENV` is the authoritative closed list. It covers the host tooling
names already used by the SDK/harness, including SSH agent/tooling, runtime installation
directories, XDG directories, proxy and certificate settings. It does not accept `HOME`,
credential names such as `GH_TOKEN`, arbitrary server variables, shell startup hooks such as
`BASH_ENV`, or dynamic loader variables. The shell's private `HOME` is still applied last.

**Authorizing names is not inspecting values.** Proxy URLs and other allowed settings can
themselves contain credentials. The launcher must authorize their contents, avoid logging them,
and grant only the needed context. Forwarding an SSH socket grants use of that agent; it does
not copy a private key. Neither socket forwarding nor XDG access should be enabled implicitly.
The existing explicit git/gh credential seam remains separate: `NEXUS_TOOLS_GIT_CONFIG_GLOBAL`
and `NEXUS_TOOLS_GH_TOKEN`. Credentials are not added to the inheritance list.

## Boundaries and verification

This is environment propagation, **not** an operating-system sandbox or a new approval policy.
It neither authorizes a tool call, opens network access, changes file roots, enables SSH agent
forwarding to a remote provider, nor changes the permissions of another harness. Shared HTTP
launches must retain the default context, not use a process-wide grant as per-session authorization.

`nexus-tools/tests/server_binary.rs` exercises the real stdio MCP process and final Bash with
a fake SSH helper, a fixture Unix socket, fake certificate/runtime paths and fake credentials:
an explicit grant reaches the final shell; the same parent values without a grant stay absent;
separate processes do not share grants; a listed but absent variable is not invented; forbidden
names fail startup without being echoed. No account, real SSH agent, network connection or
model turn is needed.

```sh
cargo test -p nexus-tools --features test-tools --lib shell::process::tests
cargo test -p nexus-tools --features test-tools --test server_binary shell_
cargo test -p nexus-tools --features test-tools --test server_binary an_authorized_but_absent
```

## Roots: effective paths, without a wider perimeter (HOST-ROOTS)

A session's roots are its working directory and its extra directories. A declared root is often
an **alias**: this installation registers its own project root as a symlink. Every harness builds
a sandbox description out of the roots it is given — Codex fills `thread/start`'s `cwd` and the
`writableRoots` of its `turn/start` — and a policy that names an alias describes **no path a tool
ever touches**: the filesystem answers with the resolved path, so the directory the person
authorized looked unwritable, with nothing saying why (measured 04/12/2026, audit `401bf564`).

The rule, applied once at the opening and before the first tool:

| Declared | Effective | Decision |
|---|---|---|
| a real directory | itself | kept |
| an alias of an existing directory (internal or external) — the leaf, or any PARENT (`po/backend` where `po` is a link) | the directory it names | kept, **in its effective spelling**, and the person is told (`roots_resolved`, `notices`); the system's own prefixes (`/var`, `/tmp`, `/etc`) are not news |
| a relative extra directory | joined to the session's working directory | never to the process that launched the harness |
| absent, dangling alias, moved target, not a directory | — | **working directory**: refuses the opening, by name (`invalid_request`, or `root_unrepresentable` for a caller's extra directory); **extra directory offered by a workspace**: left out and said, never granted |
| any of the above whose target is a denied place | a place no file tool may reach | refused — naming an alias must never grant its target |

Resolving is **not** a widening: the effective path names the very same inode, so the perimeter
remains exactly the directories that were declared. What the rule forbids is the opposite two
mistakes: reading a dangling alias lexically (it would become a grant the day its target
appears), and dropping an unresolvable root in silence (a session that quietly works in fewer
directories than asked for).

Separate axes are untouched: this decides no network access, no approval, no permission mode, no
HOME and no environment variable — a root is a directory, nothing else. The deny list is the one
already in force (`host_deny_paths`); it is checked **on the effective path**, which is the
addition, never relaxed.

**Where it lives.** `agent::roots` (SDK) resolves a session's roots and is called by the Codex
adapter before any process or sandbox description exists; the backend resolves the extra
directories it derives (workspace membership) and the ones a caller names, stores the effective
list on the session (so opening, delegation, engine switch and resume all read the same one), and
reports what changed in the opening's `notices`.

**Working directory across a resume.** The declared `cwd` keeps anchoring the project; alongside
it, the backend records its effective spelling (`cwd_effective`) atomically at the opening,
before any tool can start. A resume / switch / restart verifies the declared `cwd` against that
reference: gone, denied, or no longer resolving to it → refused by name; a pre-reference session
whose `cwd` runs through a custom link → refused with an explicit reopen (never silently
followed, never silently re-anchored); a legacy plain `cwd` resumes. The absence of proof for a
pre-reference link is documented, not guessed. A remote session's path is never canonicalized
with the local filesystem.

**System aliases are pairs, not names.** A symlink is silenced as "the operating system's" only
when both its name and its target match a recognized pair for that OS (`system_alias_pairs`,
macOS: `/tmp`→`/private/tmp`, `/var`→`/private/var`, `/etc`→`/private/etc`, `/home`→`/System/Volumes/Data/home`;
Linux: none by default). A chosen link bearing a system name on another OS is announced.

**Verified here.** `cargo test -p nexus-claude --test codex_roots` (against `fake_codex`, no
connection, no paid turn): the symlinked working directory reaches `thread/start` as the real
tree and the alias never reaches the wire; `writableRoots` carries the effective working
directory and the effective extra directories; a dangling extra directory is never a writable
root; an unresolvable working directory refuses the opening by name before any handshake.
Backend side: `cargo test --lib chat::envelope::tests` and the `resolve_add_dirs` /
`verified_resume_add_dirs` tests (explicit alias resolved and said, dangling explicit root
refused, relative root joined to the session, workspace member on another machine left out and
said, cwd never duplicated, and a stored root verified again before a resume spawns anything:
gone or now denied → left out and logged; a stored path that runs through a link → refused by
name, since a record written by this seam holds effective paths).

**Not verified here.** That a real `codex app-server` sandbox then accepts the writes: the fake
replays the protocol, it does not enforce a seatbelt profile. That end-to-end proof needs a real
Codex instance, and stays open as a residual of HOST-ROOTS. Harnesses other than Codex are not
changed: nexus-tools canonicalizes its own scope, and a CLI that does not resolve a root is its
own gap to declare — the effective list this seam stores is what keeps them consistent.
