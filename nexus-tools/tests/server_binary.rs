//! The real `nexus-tools` binary, over stdio: what an MCP client actually launches (N18).
//!
//! Built with `--features test-tools` (the production binary has no test tools).
#![cfg(unix)]

use std::io::{BufRead, BufReader, Write};
use std::process::{Child, Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

use nexus_tools::{Claims, SigningKey, issue};
use serde_json::{Value, json};

const KEY: &str = "0123456789abcdef0123456789abcdef-test-key";

fn binary() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_nexus-tools"));
    command
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        // Under `cargo llvm-cov`, where the binary writes its coverage profile: without this, the
        // cleared environment sends it to the working directory and the coverage job never sees
        // what the binary ran. Absent in an ordinary run.
        .envs(std::env::vars_os().filter(|(k, _)| k.to_string_lossy().starts_with("LLVM_PROFILE")))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

fn profile_token(tools: &[&str]) -> String {
    let exp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + 600;
    issue(
        &SigningKey::new(KEY.as_bytes().to_vec()).unwrap(),
        &Claims {
            sid: "bin".into(),
            tools: tools.iter().map(|t| (*t).to_owned()).collect(),
            exp,
            unscoped: false,
        },
    )
}

/// Sends the requests, reads `expected` answers (they may come in any order: calls run
/// concurrently), then closes stdin. Closing early would abort calls still in flight, by design.
fn talk(mut child: Child, requests: &[Value], expected: usize) -> (Vec<Value>, String) {
    let mut stdin = child.stdin.take().unwrap();
    for request in requests {
        writeln!(stdin, "{request}").unwrap();
    }
    let mut answers: Vec<Value> = Vec::new();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    while answers.len() < expected {
        let mut line = String::new();
        assert!(
            stdout.read_line(&mut line).unwrap() > 0,
            "stdout closed early: {answers:?}"
        );
        answers.push(serde_json::from_str(&line).expect("stdout is JSON lines only"));
    }
    drop(stdin); // EOF ends the session
    let mut rest = String::new();
    std::io::Read::read_to_string(&mut stdout, &mut rest).unwrap();
    assert!(rest.is_empty(), "unexpected extra output: {rest}");
    let mut stderr = String::new();
    std::io::Read::read_to_string(&mut child.stderr.take().unwrap(), &mut stderr).unwrap();
    child.wait().unwrap();
    answers.sort_by_key(|a| a["id"].as_u64());
    (answers, stderr)
}

#[test]
fn serves_the_token_profile_over_stdio_and_logs_no_argument() {
    let child = binary()
        .env("NEXUS_TOOLS_KEY", KEY)
        .env("NEXUS_TOOLS_PROFILE", profile_token(&["echo"]))
        .env("NEXUS_TOOLS_LOG", "info")
        .spawn()
        .unwrap();
    let sentinel = "sk-sentinel-binary-7c1d";
    let (answers, stderr) = talk(
        child,
        &[
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26"}}),
            json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
            json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"echo","arguments":{"text":sentinel}}}),
            json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"write","arguments":{"text":"x"}}}),
        ],
        4,
    );
    assert_eq!(answers.len(), 4, "{answers:?}");
    let names: Vec<&str> = answers[1]["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["echo"]);
    assert_eq!(
        answers[2]["result"]["content"][0]["text"],
        format!("echo: {sentinel}")
    );
    assert_eq!(answers[3]["error"]["code"], -32602, "outside the profile");
    assert!(
        !stderr.contains(sentinel),
        "stderr holds the argument: {stderr}"
    );
    assert!(!stderr.contains(KEY), "stderr holds the key: {stderr}");
}

#[test]
fn stdio_without_a_profile_or_the_explicit_flag_refuses_to_start() {
    let output = binary().output().unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("NEXUS_TOOLS_PROFILE") && stderr.contains("--unrestricted"),
        "{stderr}"
    );
    assert!(output.stdout.is_empty());
}

#[test]
fn unrestricted_must_be_asked_for_and_then_lists_everything() {
    let child = binary().arg("--unrestricted").spawn().unwrap();
    let (answers, _) = talk(
        child,
        &[json!({"jsonrpc":"2.0","id":1,"method":"tools/list"})],
        1,
    );
    let names: Vec<&str> = answers[0]["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert!(
        names.contains(&"echo") && names.contains(&"write"),
        "{names:?}"
    );
}

/// A real MCP process and its final Bash child: the optional context survives both
/// filters, but merely putting it in the parent environment does not grant it.
#[test]
fn shell_tooling_context_reaches_only_the_explicitly_authorized_session() {
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixListener;

    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("agent.sock");
    let _fake_agent = UnixListener::bind(&socket).unwrap();
    let ca = dir.path().join("fixture-ca.pem");
    std::fs::write(&ca, "fixture certificate, not a credential").unwrap();
    let cargo = dir.path().join("cargo");
    std::fs::create_dir(&cargo).unwrap();
    let helper = dir.path().join("fake-ssh");
    std::fs::write(
        &helper,
        r#"#!/bin/sh
set -eu
test "$HOME" != /fixture/host
test -z "${GH_TOKEN-}${SERVER_SECRET_CANARY-}${NEXUS_TOOLS_ENV_INHERIT-}"
if [ -n "${SSH_AUTH_SOCK-}" ]; then
    test -S "$SSH_AUTH_SOCK"
    test "$HTTPS_PROXY" = http://fixture.invalid:8123
    test -f "$SSL_CERT_FILE"
    test -d "$CARGO_HOME"
    printf 'authorized-context\n'
else
    test -z "${HTTPS_PROXY-}${SSL_CERT_FILE-}${CARGO_HOME-}"
    printf 'isolated-context\n'
fi
"#,
    )
    .unwrap();
    std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o700)).unwrap();

    // The second process is deliberately given the same parent values but no grant.
    for (grant, expected) in [(true, "authorized-context"), (false, "isolated-context")] {
        let mut command = binary();
        command
            .args(["--trust-harness", "--tools", "Bash", "--cwd"])
            .arg(dir.path())
            .env("HOME", "/fixture/host")
            .env("SSH_AUTH_SOCK", &socket)
            .env("HTTPS_PROXY", "http://fixture.invalid:8123")
            .env("SSL_CERT_FILE", &ca)
            .env("CARGO_HOME", &cargo)
            .env("GH_TOKEN", "fixture-credential-not-authorized")
            .env("SERVER_SECRET_CANARY", "fixture-server-secret");
        if grant {
            command.env(
                "NEXUS_TOOLS_ENV_INHERIT",
                " SSH_AUTH_SOCK, HTTPS_PROXY, SSL_CERT_FILE, CARGO_HOME, SSH_AUTH_SOCK, ",
            );
        }
        let (answers, stderr) = talk(
            command.spawn().unwrap(),
            &[
                json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{
                    "name":"Bash", "arguments":{"command":"./fake-ssh", "timeout":5000}
                }}),
            ],
            1,
        );
        assert_eq!(answers[0]["result"]["isError"], false, "{answers:?}");
        assert_eq!(answers[0]["result"]["content"][0]["text"], expected);
        for forbidden in ["fixture-credential-not-authorized", "fixture-server-secret"] {
            assert!(!serde_json::to_string(&answers).unwrap().contains(forbidden));
            assert!(!stderr.contains(forbidden));
        }
    }
}

#[test]
fn shell_inheritance_rejects_credentials_and_home_without_echoing_input() {
    for request in [
        "HOME",
        "GH_TOKEN",
        "BASH_ENV",
        "TOKEN=fixture-credential-7c1d",
    ] {
        let output = binary()
            .args(["--trust-harness", "--tools", "Bash"])
            .env("NEXUS_TOOLS_ENV_INHERIT", request)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2));
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("invalid NEXUS_TOOLS_ENV_INHERIT"));
        assert!(!stderr.contains(request), "request was echoed: {stderr}");
        assert!(output.stdout.is_empty());
    }
}

#[test]
fn an_authorized_but_absent_shell_variable_is_not_invented() {
    let (answers, _) = talk(
        binary()
            .args(["--trust-harness", "--tools", "Bash"])
            .env("NEXUS_TOOLS_ENV_INHERIT", "SSH_AUTH_SOCK")
            .spawn()
            .unwrap(),
        &[
            json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{
                "name":"Bash", "arguments":{"command":"test -z \"${SSH_AUTH_SOCK-}\" && printf absent", "timeout":5000}
            }}),
        ],
        1,
    );
    assert_eq!(answers[0]["result"]["isError"], false, "{answers:?}");
    assert_eq!(answers[0]["result"]["content"][0]["text"], "absent");
}

#[test]
fn a_shell_context_grant_cannot_be_shared_with_http_clients() {
    let output = binary()
        .args(["--listen", "127.0.0.1:0"])
        .env("NEXUS_TOOLS_ENV_INHERIT", "SSH_AUTH_SOCK")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("one harness session over stdio, not --listen"));
    assert!(output.stdout.is_empty());
}

#[test]
fn a_non_utf8_shell_inheritance_request_is_rejected_without_echoing_it() {
    use std::os::unix::ffi::OsStringExt;

    let output = binary()
        .args(["--trust-harness", "--tools", "Bash"])
        .env(
            "NEXUS_TOOLS_ENV_INHERIT",
            std::ffi::OsString::from_vec(vec![0xff]),
        )
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("invalid NEXUS_TOOLS_ENV_INHERIT: expected tooling names"));
    assert!(!stderr.contains('\u{fffd}'));
    assert!(output.stdout.is_empty());
}

#[test]
fn a_bad_or_expired_profile_token_refuses_to_start() {
    let output = binary()
        .env("NEXUS_TOOLS_KEY", KEY)
        .env("NEXUS_TOOLS_PROFILE", "v1.garbage.garbage")
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("garbage.garbage"),
        "the token is not echoed: {stderr}"
    );
}

#[test]
fn listening_without_a_long_enough_key_refuses_to_start() {
    for env in [None, Some("short")] {
        let mut command = binary();
        command.args(["--listen", "127.0.0.1:0"]);
        if let Some(value) = env {
            command.env("NEXUS_TOOLS_KEY", value);
        }
        let output = command.output().unwrap();
        assert!(!output.status.success(), "{env:?} started");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("NEXUS_TOOLS_KEY"), "{stderr}");
        assert!(!stderr.contains("short"), "the key is not echoed: {stderr}");
    }
}

// ---------------------------------------------------------------------------
// WebSearch is configured, never assumed (N22)
// ---------------------------------------------------------------------------

fn names(answer: &Value) -> Vec<String> {
    answer["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_owned())
        .collect()
}

/// Starts the `fake_search` binary and returns it with its address.
fn fake_search(key: &str) -> (Child, String) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_fake_search"))
        .args(["127.0.0.1:0", key])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut line = String::new();
    BufReader::new(child.stdout.as_mut().unwrap())
        .read_line(&mut line)
        .unwrap();
    let addr = line
        .trim()
        .strip_prefix("listening on ")
        .expect("the fake says where it listens")
        .to_owned();
    (child, addr)
}

#[test]
fn web_search_is_absent_until_an_engine_is_configured() {
    let child = binary().arg("--unrestricted").spawn().unwrap();
    let (answers, _) = talk(
        child,
        &[json!({"jsonrpc":"2.0","id":1,"method":"tools/list"})],
        1,
    );
    let tools = names(&answers[0]);
    assert!(!tools.contains(&"WebSearch".to_owned()), "{tools:?}");
    for expected in [
        "Read",
        "Write",
        "Edit",
        "Glob",
        "Grep",
        "NotebookEdit",
        "Bash",
        "TaskStop",
        "Monitor",
        "WebFetch",
    ] {
        assert!(
            tools.contains(&expected.to_owned()),
            "{expected} missing from {tools:?}"
        );
    }
}

#[test]
fn a_keyed_engine_works_end_to_end_and_its_key_stays_in_the_environment() {
    let key = "sk-binary-search-key-91e7";
    let (mut fake, addr) = fake_search(key);
    let child = binary()
        .args([
            "--unrestricted",
            "--search-engine",
            "brave:MY_SEARCH_KEY",
            "--search-allow-private",
        ])
        .args(["--brave-endpoint", &format!("http://{addr}/brave")])
        .env("MY_SEARCH_KEY", key)
        .spawn()
        .unwrap();
    let (answers, stderr) = talk(
        child,
        &[
            json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}),
            json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"WebSearch","arguments":{"query":"end to end search","blocked_domains":["blocked.test"]}}}),
        ],
        2,
    );
    fake.kill().ok();
    assert!(names(&answers[0]).contains(&"WebSearch".to_owned()));
    let text = answers[1]["result"]["content"][0]["text"].as_str().unwrap();
    assert_eq!(answers[1]["result"]["isError"], false, "{text}");
    assert!(
        text.contains("(via brave)") && text.contains("Result 1 for end to end search"),
        "{text}"
    );
    assert!(!text.contains("blocked.test"), "{text}");
    assert!(
        !text.contains(key) && !stderr.contains(key),
        "the key leaked:\n{text}\n{stderr}"
    );
}

#[test]
fn a_key_pasted_where_a_variable_name_belongs_is_refused_without_being_echoed() {
    let pasted = "sk-live-abcdef-0123456789";
    let output = binary()
        .args([
            "--unrestricted",
            "--search-engine",
            &format!("brave:{pasted}"),
        ])
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("NAME of the environment variable"),
        "{stderr}"
    );
    assert!(
        !stderr.contains(pasted),
        "the pasted key was echoed: {stderr}"
    );
    assert!(output.stdout.is_empty());
}

#[test]
fn the_html_engine_needs_its_name_and_says_what_it_is() {
    let child = binary()
        .args(["--unrestricted", "--search-engine", "html"])
        .spawn()
        .unwrap();
    let (answers, stderr) = talk(
        child,
        &[json!({"jsonrpc":"2.0","id":1,"method":"tools/list"})],
        1,
    );
    assert!(names(&answers[0]).contains(&"WebSearch".to_owned()));
    assert!(
        stderr.contains("fragile"),
        "the operator is warned: {stderr}"
    );
}

#[cfg(unix)]
#[test]
fn the_obscura_engine_is_named_by_path_and_answers_through_websearch() {
    // The committed stand-in, linked: a script written then executed races with the forks of
    // other test threads on Linux (ETXTBSY). Its behaviour is the sourced `body.sh`.
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("body.sh"),
        "echo '[{\"url\":\"https://docs.rs/obscura\",\"title\":\"From Obscura\",\"snippet\":\"s\"}]'\n",
    )
    .unwrap();
    let program = dir.path().join("obscura");
    std::os::unix::fs::symlink(
        concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/fake_obscura.sh"),
        &program,
    )
    .unwrap();
    let child = binary()
        .args(["--unrestricted", "--search-engine"])
        .arg(format!("obscura:{}", program.display()))
        .spawn()
        .unwrap();
    let (answers, _) = talk(
        child,
        &[
            json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}),
            json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"WebSearch","arguments":{"query":"keyless search"}}}),
        ],
        2,
    );
    assert!(names(&answers[0]).contains(&"WebSearch".to_owned()));
    let text = answers[1]["result"]["content"][0]["text"].as_str().unwrap();
    assert_eq!(answers[1]["result"]["isError"], false, "{text}");
    assert!(
        text.contains("(via obscura)") && text.contains("From Obscura"),
        "{text}"
    );
}

// With the `obscura` feature, `obscura` alone is the embedded engine (tests/obscura_embedded.rs).
#[cfg(not(feature = "obscura"))]
#[test]
fn obscura_alone_without_an_executable_on_the_path_warns_and_websearch_says_why() {
    let empty = tempfile::tempdir().unwrap();
    let child = binary()
        .env("PATH", empty.path())
        .args(["--unrestricted", "--search-engine", "obscura"])
        .spawn()
        .unwrap();
    let (answers, stderr) = talk(
        child,
        &[
            json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}),
            json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"WebSearch","arguments":{"query":"keyless search"}}}),
        ],
        2,
    );
    assert!(
        stderr.contains("none of") && stderr.contains("dsh-obscura-nav"),
        "{stderr}"
    );
    assert!(names(&answers[0]).contains(&"WebSearch".to_owned()));
    let text = answers[1]["result"]["content"][0]["text"].as_str().unwrap();
    assert_eq!(answers[1]["result"]["isError"], true, "{text}");
    assert!(text.contains("not installed"), "{text}");
}

#[test]
fn capabilities_say_what_the_build_carries() {
    let out = binary().arg("--capabilities").output().unwrap();
    assert!(out.status.success());
    let caps: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(caps["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(caps["tls"], cfg!(feature = "tls"));
    assert_eq!(caps["obscura"], cfg!(feature = "obscura"));
    assert_eq!(caps["shell_env_inherit"], true);
}

// Without the feature, `nexus-tools obscura …` says so instead of running anything
// (tests/obscura_embedded.rs covers the build that has it).
#[cfg(not(feature = "obscura"))]
#[test]
fn the_obscura_subcommand_says_the_browser_is_not_embedded_in_this_build() {
    for args in [
        &["obscura", "mcp"][..],
        &["obscura", "serp", "q"][..],
        &["obscura"][..],
    ] {
        let out = binary().args(args).output().unwrap();
        assert_eq!(out.status.code(), Some(2), "{args:?}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("without the `obscura` feature"), "{stderr}");
        assert!(out.stdout.is_empty());
    }
}
