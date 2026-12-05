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

## PATH: one launch context, not a second lookup

The SDK captures the launch PATH, including its **absence**, in `LaunchContext`. Program lookup
and the child's PATH use that same context; an explicit non-empty session PATH wins. Relative
PATH entries are resolved against the launch working directory, not the service's working
directory. An explicit executable path remains explicit. This does not grant HOME, SSH, network
access or any additional environment name. Backend cache/reconfiguration parity is a separate
consumer change; the SDK context alone does not attest it.

Claude Code auto-discovery retains a historical fallback: if the captured session PATH has no
matching CLI, the SDK can still search its cache, the host lookup and common installation paths.
This fallback belongs to auto-discovery (`cli_path: None`), not to a configured local name.
It is not a promise that a missing auto-discovery candidate fails closed.

### Claude Code: configured program, preflight and opening

`SubprocessTransport::{new,new_async,with_cli_path,for_print_mode}` capture the local PATH/cwd
once. A configured bare name is resolved only on that captured PATH; relative PATH entries,
including empty entries, are searched against the launch cwd, not the service cwd. Each absolute
candidate is checked with `which` in PATH order, retaining executable/PATHEXT checks without
serializing the cwd into a PATH string (a valid Unix cwd may contain `:`). A configured path
with a separator is made absolute against the launch cwd; an absolute path stays explicit.

A missing configured bare name is refused, with no different CLI or automatic download as a
replacement. `with_cli_path` keeps its `Self` signature and reports that refusal at every
`connect`, before any version probe. Absolute paths still do not execute at construction;
ordinary spawn errors for an invalid absolute path are not a fallback to another binary.

The session's version probe and opening use the same frozen program, PATH and cwd, including
for a `#!/usr/bin/env` interpreter. The preflight keeps its environment policy, but does not
copy the secret-bearing `options.env` map: only its PATH coordinate is installed. Other
session variables are added for the actual opening. The standalone version API is unchanged.
`query()` shares program resolution and the command builder, but has **no version preflight**;
its fixture therefore expects only an opening marker, not a fictional version launch.

`claude_path_boundary` uses A/B shims and the real `fake_claude` binary, private HOME/XDG and
isolated subprocesses. It separately records the CLI shim path and its env-based interpreter:
interpreter A or answer A alone cannot prove that program A ran. Positive openings assert a
completed fake result, exact launch markers, each actual launch's working directory and the
presence-only canary gates before the program-path gate. The canary is absent from an actual
version probe and present at opening. The missing-name case instead requires refusals and no
shim marker; it does not execute a fake turn.
There are **six Cargo tests: five functional parent tests plus one child entrypoint that is
neutral in the normal run**, driving **24 isolated subcases**: 5 configured names + 5 relative
paths + 4 auto-discovery + 9 colon-cwd cases + 1 missing-name refusal.

The regression fixtures distinguish the actual shim from its interpreter: before the fix,
program B could use interpreter A and return the expected fake answer. The strict shim-path
assertion still rejects that launch after checking the interpreter/cwd/canary gates. The
colon-cwd fixture also failed before the absolute-candidate fix. A separate temporary
wrong-program control reached the strict B-versus-A assertion, then the restored test passed;
its archived script-oracle error and corrected trace recheck are recorded separately in the
HOST-TOOLCHAIN audit, not counted as another successful Cargo run.

These local fake fixtures are **not** Windows, real-account, SSH or installed-binary
attestation. Freezing launch coordinates is not a filesystem inode lock or a guarantee against
later symlink/file replacement (TOCTOU). They do not prove backend cache/restart parity, grant
HOME/SSH access or remove the default Claude auto-discovery fallback.

### Codex: the harness PATH is not an MCP server's PATH

Codex freezes the resolved harness program **once**, before checking its version. The version
process receives only the closed instance/session environment, never generated MCP credentials
or the resolved API credential. The app-server receives the authorized credential variables
afterwards. An MCP server's PATH is **not** added to that global environment: otherwise an
unchanged `#!/usr/bin/env` shim could select a different interpreter after a successful
preflight. The regression test reached exactly that failure before this fix.

Each explicit MCP PATH instead travels as a dotted `mcp_servers.<name>.env.PATH` override in
the `config` object of **both** `thread/start` and `thread/resume`, on the stdio pipe, never
argv. It is omitted from that server's inherited `env_vars`. Distinct servers can therefore
keep distinct PATHs, including an explicit empty value, without changing the harness PATH.
Case follows the host platform: Windows `Path`/`pAtH` are PATH; Unix `path` is not. Other MCP
credentials retain their existing environment transport; this change does not send them in
thread config or to `--version`. An empty config is omitted, not sent as null.

The stable fields and dotted-leaf merge are present in the official
[0.130.0 protocol](https://github.com/openai/codex/blob/58573da43ab697e8b79f152c53df4b42230395a8/codex-rs/app-server-protocol/src/protocol/v2/thread.rs)
and [config merger](https://github.com/openai/codex/blob/58573da43ab697e8b79f152c53df4b42230395a8/codex-rs/config/src/overrides.rs).
That version was **read, not executed**; the minimum version is unchanged. The captured
0.160.0/0.162.1 schemas check the serialized overrides offline.

A local **0.162.1** app-server, with empty HOME/CODEX_HOME and all network and operator-home
access denied, actually started two fake stdio MCP servers with their distinct PATHs. Their
CLI-provided command/args/env_vars remained effective. A partially nested `mcp_servers` table
instead refused startup: it replaces the transport table, so it must not be used here.
No model turn, account or SSH connection was used. Resume without a rollout first refused
with `no rollout found`. A second offline measurement used stable `thread/inject_items` to
store **one synthetic message**: the server itself created the rollout, without a model turn
or manual history-file edits. A fresh app-server then resumed that same id and actually
restarted both MCP servers on their **new**, distinct PATHs. Their scoped canaries/cwd and
CLI-provided command/args/env_vars were preserved. All four fixture children exited.
This attests **synthetic stored-history resume on 0.162.1**, not a real model conversation.
No synthetic credential canary appeared in the output or any of the 102 inspected state
files; the synthetic message was persisted. This is not a general all-secrets-at-rest claim,
nor a measurement of persistence after an actual model turn.

`codex_path_boundary` exercises an actual provider opening and completed turn against
`fake_codex`: the relative-PATH shim runs once for `--version` and once for `app-server`, while a
synthetic MCP canary is absent from the first environment and present in the second. It prints
only variable names. A separate env-shebang test checks the actual interpreter/cwd as well as
the program and completed fake turn; the wire fixture checks two distinct server paths on
open and resume. The fake does not execute MCP children. These are not real-account, Windows
or installed-backend attestation. Freezing a path is not an inode lock or a guarantee against
later same-user replacement.

```sh
cargo test -p nexus-claude --test claude_path_boundary
cargo test -p nexus-claude --lib transport
cargo test -p nexus-claude --features provider-codex --test codex_path_boundary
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
adapter before any process or sandbox description exists. The corresponding backend opening
change resolves caller/workspace extra directories, stores the effective list and reports changes
in opening notices; it is tracked and validated separately, not implied by the SDK transport.

**Backend scope and remaining work.** The backend's declared `cwd` must keep anchoring the
project: canonicalizing only this side breaks graph-hook project matching. Backend extra-directory
resolution is a separate opening-only change under review, not a capability supplied by this SDK.
A stored effective directory list is not proof that its targets stayed unchanged after an opening,
delegation, switch or restart. Backend resume/reference checks, neutral-directory ownership and
cleanup, remote paths and their lifecycle remain **unattested** here; no `cwd_effective` or durable
root-identity guarantee is made by this document.

**System aliases are pairs, not names.** A symlink is silenced as "the operating system's" only
when both its name and its target match a recognized pair for that OS (`system_alias_pairs`,
macOS: `/tmp`→`/private/tmp`, `/var`→`/private/var`, `/etc`→`/private/etc`, `/home`→`/System/Volumes/Data/home`;
Linux: none by default). A chosen link bearing a system name on another OS is announced.

**Fixture coverage.** `cargo test -p nexus-claude --features provider-codex --test codex_roots` (against `fake_codex`, no
connection, no paid turn): the symlinked working directory reaches `thread/start` as the real
tree and the alias never reaches the wire; `writableRoots` carries the effective working
directory and the effective extra directories; a dangling extra directory is never a writable
root; an unresolvable working directory refuses the opening by name before any handshake.
The backend's opening-only `resolve_add_dirs`/envelope fixtures have their own results and
publication status; this SDK command neither runs them nor verifies backend resume behavior.

**Not verified here.** That a real `codex app-server` sandbox then accepts the writes: the fake
replays the protocol, it does not enforce a seatbelt profile. That end-to-end proof needs a real
Codex instance, and stays open as a residual of HOST-ROOTS. Harnesses other than Codex are not
changed: nexus-tools canonicalizes its own scope, and a CLI that does not resolve a root is its
own gap to declare — the effective list this seam stores is what keeps them consistent.
