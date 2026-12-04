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
