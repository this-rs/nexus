//! Configured Claude CLI boundary, using only env-based shims and `fake_claude`.
//! The parent subprocess isolates PATH/HOME/XDG; no real CLI or account is touched.
//! Version + open must run A and its A helper, never the service's B homonyms.

#![cfg(unix)]

mod support;

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use futures::StreamExt;
use nexus_claude::transport::spawn::EnvPolicy;
use nexus_claude::{ClaudeCodeOptions, Message, SdkError, query};
use support::{InputMessage, SubprocessTransport, Transcript, Transport};

const FAKE: &str = env!("CARGO_BIN_EXE_fake_claude");
const SENTINEL: &str = "CLAUDE-PATH-BOUNDARY-COMPLETED";

fn quote(path: &Path) -> String {
    format!("'{}'", path.to_str().unwrap().replace('\'', "'\\''"))
}

fn executable(path: &Path, body: &str) {
    std::fs::write(path, body).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

async fn isolated_case(case: &str) {
    let root = tempfile::tempdir().unwrap();
    let a_name = if case.starts_with("colon:") {
        "a:colon"
    } else {
        "a"
    };
    for sub in [
        format!("{a_name}/bin"),
        "b/bin".into(),
        "home".into(),
        "xdg".into(),
    ] {
        std::fs::create_dir_all(root.path().join(sub)).unwrap();
    }
    // Only the child mutates its own PATH. Other tests cannot race this process's env.
    let mut command = tokio::process::Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", "configured_cli_boundary_child", "--nocapture"])
        .env_clear()
        .env("HOME", root.path().join("home"))
        .env("XDG_CONFIG_HOME", root.path().join("xdg"))
        .env("XDG_DATA_HOME", root.path().join("xdg"))
        .env("XDG_CACHE_HOME", root.path().join("xdg"))
        .env(
            "PATH",
            format!("{}:/usr/bin:/bin", root.path().join("b/bin").display()),
        )
        .env("NEXUS_CLI_BOUNDARY_ROOT", root.path())
        .env("NEXUS_CLI_BOUNDARY_CASE", case)
        .current_dir(root.path().join("b"))
        .kill_on_drop(true);
    if let Some(profile) = std::env::var_os("LLVM_PROFILE_FILE") {
        command.env("LLVM_PROFILE_FILE", profile);
    }
    let output = tokio::time::timeout(Duration::from_secs(20), command.output())
        .await
        .expect("the isolated constructor/preflight/open case must be bounded")
        .expect("spawn the isolated test binary");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "{case}: {stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        stdout.contains(SENTINEL),
        "{case}: the child must really run its assertions, not zero tests"
    );
}

#[tokio::test]
async fn configured_names_share_preflight_and_open_context_for_every_constructor() {
    for constructor in ["new", "async", "with_path", "print", "query"] {
        isolated_case(constructor).await;
    }
}

#[tokio::test]
async fn relative_paths_share_preflight_and_open_cwd_and_query_uses_the_same_resolution() {
    for constructor in ["new", "async", "with_path", "print", "query"] {
        isolated_case(&format!("relative:{constructor}")).await;
    }
}

#[tokio::test]
async fn discovery_resolves_relative_path_entries_against_the_launch_cwd() {
    for constructor in ["new", "async", "print", "query"] {
        isolated_case(&format!("discovery:{constructor}")).await;
    }
}

#[tokio::test]
async fn a_colon_in_the_launch_cwd_does_not_change_the_configured_or_discovered_cli() {
    for constructor in ["new", "async", "with_path", "print", "query"] {
        isolated_case(&format!("colon:{constructor}")).await;
    }
    for constructor in ["new", "async", "print", "query"] {
        isolated_case(&format!("colon:discovery:{constructor}")).await;
    }
}

#[tokio::test]
async fn a_missing_configured_name_neither_falls_back_nor_downloads_or_probes() {
    isolated_case("missing").await;
}

/// A custom env shebang interpreter, not just a shell wrapper: resolving the CLI
/// to A is insufficient if `--version` still searches B for its interpreter.
fn runtime(root: &Path, marker: &str, wire: &ClaudeCodeOptions) -> String {
    let transcript = PathBuf::from(&wire.env["FAKE_CLAUDE_TRANSCRIPT"]);
    format!(
        "#!/bin/sh\nprogram=\"$1\"\nshift\ncase \"$1\" in\n  --version) phase=version ;;\n  *) phase=open ;;\nesac\nprintf '%s\\n' \"$program\" > {program_prefix}.\"$phase\"\nprintf '%s\\n' '{marker}:'\"$phase\" >> {marker_file}\nprintf '%s\\n' \"${{NEXUS_MCP_CANARY+present}}\" > {dump_prefix}.\"$phase\"\npwd -P > {cwd_prefix}.\"$phase\"\nif [ \"$phase\" = version ]; then printf '9.9.9\\n'; exit 0; fi\nexec /usr/bin/env -i HOME={home} XDG_CONFIG_HOME={xdg} XDG_DATA_HOME={xdg} XDG_CACHE_HOME={xdg} FAKE_CLAUDE_TRANSCRIPT={transcript} FAKE_CLAUDE_STDIN_TIMEOUT_MS=5000 FAKE_CLAUDE_MAX_RUNTIME_MS=10000 LLVM_PROFILE_FILE={profile} {fake} \"$@\"\n",
        marker_file = quote(&root.join("marker")),
        program_prefix = quote(&root.join("program")),
        dump_prefix = quote(&root.join("canary")),
        cwd_prefix = quote(&root.join("cwd")),
        home = quote(&root.join("home")),
        xdg = quote(&root.join("xdg")),
        transcript = quote(&transcript),
        profile = quote(&root.join("fake-%p-%16m.profraw")),
        fake = quote(Path::new(FAKE)),
    )
}

fn assert_config_error<T>(result: Result<T, SdkError>) {
    assert!(
        matches!(result, Err(SdkError::ConfigError(_))),
        "a configured missing name must be refused, never rediscovered/downloaded"
    );
}

#[tokio::test]
async fn configured_cli_boundary_child() {
    let Some(root) = std::env::var_os("NEXUS_CLI_BOUNDARY_ROOT") else {
        return;
    };
    let root = PathBuf::from(root);
    let case_name = std::env::var("NEXUS_CLI_BOUNDARY_CASE").unwrap();
    let (a_name, case) = case_name
        .strip_prefix("colon:")
        .map_or(("a", case_name.as_str()), |name| ("a:colon", name));
    let (discovery, case) = case
        .strip_prefix("discovery:")
        .map_or((false, case), |name| (true, name));
    let (relative, constructor) = case
        .strip_prefix("relative:")
        .map_or((false, case), |name| (true, name));
    let transcript = if constructor == "query" {
        Transcript::new()
    } else {
        Transcript::new().await_stdin()
    };
    let fake = transcript
        .init("path-boundary")
        .assistant_text("A")
        .result_ok("A")
        .build();
    let wire = fake.options();
    for marker in ["A", "B"] {
        let bin = root
            .join(if marker == "A" { a_name } else { "b" })
            .join("bin");
        executable(
            &bin.join("nexus-cli-runtime"),
            &runtime(&root, marker, &wire),
        );
        executable(&bin.join("claude"), "#!/usr/bin/env nexus-cli-runtime\n");
    }
    // A name present ONLY on the service PATH. It must not be used by a missing
    // explicit session name, even with auto_download_cli enabled.
    executable(
        &root.join("b/bin/missing-claude-boundary"),
        "#!/usr/bin/env nexus-cli-runtime\n",
    );
    let requested = if constructor == "missing" {
        "missing-claude-boundary"
    } else if relative {
        "bin/claude"
    } else {
        "claude"
    };
    let mut options = ClaudeCodeOptions::builder()
        .cli_path(requested)
        .cwd(root.join(a_name))
        .env("PATH", "bin:/usr/bin:/bin")
        .env("NEXUS_MCP_CANARY", "invented-test-token")
        .env_policy(EnvPolicy::allowlist().with_home(root.join("home")))
        .build();
    if discovery {
        options.cli_path = None;
    }
    if constructor == "missing" {
        options.auto_download_cli = true;
        assert_config_error(SubprocessTransport::new(options.clone()));
        assert_config_error(SubprocessTransport::new_async(options.clone()).await);
        assert_config_error(SubprocessTransport::for_print_mode(
            options.clone(),
            "go".into(),
        ));
        assert_config_error(query("go", Some(options.clone())).await);
        let mut transport = SubprocessTransport::with_cli_path(options, requested);
        assert_config_error(transport.connect().await);
        assert_config_error(transport.connect().await); // a refusal must not be consumed
        assert!(
            !root.join("marker").exists(),
            "not even a version probe may reach B or an auto-discovered A"
        );
    } else {
        if constructor == "query" {
            let stream = query("go", Some(options))
                .await
                .expect("query opens the configured fake");
            let mut stream = Box::pin(stream);
            tokio::time::timeout(Duration::from_secs(10), async {
                let mut completed = false;
                while let Some(message) = stream.next().await {
                    if let Message::Result {
                        is_error, result, ..
                    } = message.expect("valid fake message")
                    {
                        assert!(!is_error);
                        assert_eq!(result.as_deref(), Some("A"));
                        completed = true;
                    }
                }
                assert!(
                    completed,
                    "query must receive a successful result, not just spawn a process"
                );
            })
            .await
            .expect("query result is bounded");
        } else {
            let mut transport = match constructor {
                "new" => SubprocessTransport::new(options).expect("new"),
                "async" => SubprocessTransport::new_async(options)
                    .await
                    .expect("new_async"),
                "print" => SubprocessTransport::for_print_mode(options, "go".into())
                    .expect("for_print_mode"),
                "with_path" => {
                    options.cli_path = None; // this constructor must perform its OWN resolution
                    SubprocessTransport::with_cli_path(options, requested)
                },
                _ => panic!("unknown constructor"),
            };
            transport.connect().await.expect("preflight + open");
            let mut stream = transport.receive_messages();
            transport
                .send_message(InputMessage::user("go".into(), "path-boundary".into()))
                .await
                .unwrap();
            tokio::time::timeout(Duration::from_secs(10), async {
                let mut completed = false;
                while let Some(message) = stream.next().await {
                    if let Message::Result {
                        is_error, result, ..
                    } = message.expect("valid fake message")
                    {
                        assert!(!is_error);
                        assert_eq!(result.as_deref(), Some("A"));
                        completed = true;
                        break;
                    }
                }
                assert!(
                    completed,
                    "open must yield a successful result, not Closed/Timeout"
                );
            })
            .await
            .expect("stream result is bounded");
            transport.disconnect().await.unwrap();
        }
        let marker = std::fs::read_to_string(root.join("marker"))
            .expect("the real launches must write their markers");
        let expected = if constructor == "query" {
            vec!["A:open"]
        } else {
            vec!["A:version", "A:open"]
        };
        assert_eq!(
            marker.lines().collect::<Vec<_>>(),
            expected,
            "both CLI identity AND env-based interpreter must use A exactly once"
        );
        let cwd = std::fs::canonicalize(root.join(a_name)).unwrap();
        assert_eq!(
            std::fs::read_to_string(root.join("cwd.open"))
                .unwrap()
                .trim(),
            cwd.to_str().unwrap()
        );
        assert_eq!(
            std::fs::read_to_string(root.join("canary.open"))
                .unwrap()
                .trim(),
            "present"
        );
        if constructor != "query" {
            assert_eq!(
                std::fs::read_to_string(root.join("cwd.version"))
                    .unwrap()
                    .trim(),
                cwd.to_str().unwrap()
            );
            assert!(
                std::fs::read_to_string(root.join("canary.version"))
                    .expect("the real preflight must write its presence-only dump")
                    .trim()
                    .is_empty(),
                "the preflight must never copy secret-bearing session env"
            );
        }
        let expected_program = std::fs::canonicalize(root.join(a_name).join("bin/claude")).unwrap();
        for phase in expected
            .iter()
            .map(|value| value.strip_prefix("A:").unwrap())
        {
            let program = std::fs::read_to_string(root.join(format!("program.{phase}")))
                .expect("the env interpreter must record the CLI shim path before shifting it");
            assert_eq!(
                std::fs::canonicalize(program.trim()).unwrap(),
                expected_program,
                "the actual CLI shim must be A, not a B shim using A's interpreter"
            );
        }
    }
    println!("{SENTINEL}");
}
