//! Transport/capability evidence only: scripted executables, not real-model vision.
//! Removing image serialization or its negotiated gate must fail these tests.

#![cfg(any(feature = "provider-codex", feature = "provider-acp"))]

use std::path::Path;

use futures::StreamExt;
use nexus_claude::agent::{AgentProvider, InputBlock, SessionSpec, TurnInput};
use serde_json::{Value, json};

const PIXEL: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+aLuoAAAAASUVORK5CYII=";

fn image() -> InputBlock {
    InputBlock::Image {
        media_type: "image/png".into(),
        data_base64: PIXEL.into(),
    }
}

fn write_script(dir: &Path, name: &str, lines: Vec<Value>) -> String {
    let path = dir.join(name);
    let text = lines
        .into_iter()
        .map(|line| format!("{line}\n"))
        .collect::<String>();
    std::fs::write(&path, text).unwrap();
    path.display().to_string()
}

fn recorded(record: &Path, method: &str) -> Vec<Value> {
    std::fs::read_to_string(record)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|entry| entry["kind"] == "in" && entry["method"] == method)
        .map(|entry| entry["params"].clone())
        .collect()
}

#[cfg(feature = "provider-codex")]
mod codex {
    use super::*;
    use nexus_claude::providers::codex::{CodexConfig, CodexProvider};

    fn models() -> Value {
        json!({"data":[
            {"id":"picker-id", "model":"vision", "displayName":"Vision", "inputModalities":["text","image"]},
            {"model":"text-only", "inputModalities":["text"]},
            {"model":"unknown"},
            {"model":"hidden", "hidden":true, "inputModalities":["text","image"]}
        ]})
    }

    fn initialize() -> Vec<Value> {
        vec![
            json!({"op":"expect","method":"initialize","reply":{"userAgent":"fake_codex/0.162.1"}}),
            json!({"op":"expect_notification","method":"initialized"}),
        ]
    }

    fn provider(dir: &Path, script: String, record: &Path) -> CodexProvider {
        let mut config = CodexConfig::new("image-wire");
        config.program = env!("CARGO_BIN_EXE_fake_codex").into();
        config.codex_home = dir.join("codex-home");
        config.default_model = Some("vision".into());
        config
            .env_set
            .insert("FAKE_CODEX_TRANSCRIPT".into(), script);
        config
            .env_set
            .insert("FAKE_CODEX_RECORD".into(), record.display().to_string());
        CodexProvider::new(config)
    }

    #[tokio::test]
    async fn catalogue_preserves_modalities_without_inventing_a_negative() {
        let dir = tempfile::tempdir().unwrap();
        let mut lines = initialize();
        lines.push(json!({"op":"expect","method":"model/list","reply":{
            "data":[{"model":"text-only", "inputModalities":["text"]}], "nextCursor":"page-two"
        }}));
        let mut second_page = models();
        second_page["data"].as_array_mut().unwrap().remove(1);
        lines.push(json!({"op":"expect","method":"model/list","reply":second_page}));
        let script = write_script(dir.path(), "listing.jsonl", lines);
        let record = dir.path().join("record");
        let provider = provider(dir.path(), script, &record);
        let models = provider.catalog().await.unwrap();
        assert_eq!(models.len(), 3);
        assert!(!models.iter().any(|model| model.id == "hidden"));
        assert_eq!(
            recorded(&record, "model/list"),
            vec![
                json!({"includeHidden":true}),
                json!({"includeHidden":true,"cursor":"page-two"})
            ]
        );
        assert!(
            provider.capabilities(Some("hidden")).images,
            "picker visibility is not an image-capability veto"
        );
        let vision = models.iter().find(|m| m.id == "vision").unwrap();
        assert_eq!(vision.supports_images, Some(true));
        assert_eq!(
            serde_json::to_value(vision).unwrap()["input_modalities"],
            json!(["text", "image"])
        );
        assert_eq!(
            models
                .iter()
                .find(|m| m.id == "text-only")
                .unwrap()
                .supports_images,
            Some(false)
        );
        assert_eq!(
            models
                .iter()
                .find(|m| m.id == "unknown")
                .unwrap()
                .supports_images,
            None
        );
        assert!(provider.capabilities(Some("vision")).images);
        assert!(!provider.capabilities(Some("text-only")).images);
        assert_eq!(
            serde_json::to_value(provider.capabilities(Some("vision"))).unwrap()["images_source"],
            "catalog"
        );
        assert_eq!(
            serde_json::to_value(provider.capabilities(Some("unknown"))).unwrap()["images_source"],
            "unknown"
        );
        // A later unavailable/empty listing must not keep an old positive declaration.
        let mut lines = initialize();
        lines.push(json!({"op":"expect","method":"model/list","reply":{"data":[]}}));
        write_script(dir.path(), "listing.jsonl", lines);
        let fallback = provider.catalog().await.unwrap();
        assert_eq!(fallback[0].supports_images, None);
        let refreshed = provider.capabilities(Some("vision"));
        assert!(!refreshed.images);
        assert_eq!(
            serde_json::to_value(refreshed).unwrap()["images_source"],
            "unknown"
        );
    }

    #[tokio::test]
    async fn hidden_second_page_model_can_send_images_without_becoming_a_picker_entry() {
        let dir = tempfile::tempdir().unwrap();
        let record = dir.path().join("record");
        let mut lines = initialize();
        lines.extend([
            json!({"op":"expect","method":"thread/start","reply":{"thread":{"id":"thread-images"},"model":"hidden"}}),
            json!({"op":"expect","method":"model/list","reply":{"data":[{"model":"text-only","inputModalities":["text"]}],"nextCursor":"two"}}),
            json!({"op":"expect","method":"model/list","reply":{"data":[{"model":"hidden","hidden":true,"inputModalities":["text","image"]}]}}),
            json!({"op":"expect","method":"turn/start","reply":{"turn":{"id":"hidden-images","status":"inProgress"}}}),
            json!({"op":"notify","method":"turn/completed","params":{"threadId":"thread-images","turn":{"id":"hidden-images","status":"completed"}}}),
        ]);
        let script = write_script(dir.path(), "hidden.jsonl", lines);
        let mut spec = SessionSpec::new(dir.path());
        spec.model = Some("hidden".into());
        let session = provider(dir.path(), script, &record)
            .open(spec)
            .await
            .unwrap();
        assert!(session.capabilities().images);
        let _: Vec<_> = session
            .send_turn(TurnInput {
                blocks: vec![image()],
            })
            .await
            .unwrap()
            .collect()
            .await;
        assert_eq!(recorded(&record, "turn/start")[0]["model"], "hidden");
        assert_eq!(recorded(&record, "model/list").len(), 2);
        session.close().await.unwrap();
    }

    #[tokio::test]
    async fn catalogue_pagination_has_a_single_budget_and_discards_partial_evidence() {
        let dir = tempfile::tempdir().unwrap();
        let record = dir.path().join("record");
        let mut lines = initialize();
        // Each page would fit the 1500ms budget on its own; together they do not.
        lines.extend([
            json!({"op":"sleep","ms":850}),
            json!({"op":"expect","method":"model/list","reply":{"data":[{"model":"vision","inputModalities":["text","image"]}],"nextCursor":"two"}}),
            json!({"op":"sleep","ms":850}),
            json!({"op":"expect","method":"model/list","reply":models()}),
        ]);
        let script = write_script(dir.path(), "bounded.jsonl", lines);
        let provider = provider(dir.path(), script, &record);
        let started = std::time::Instant::now();
        let models = provider.catalog().await.unwrap();
        assert!(
            started.elapsed() < std::time::Duration::from_millis(2200),
            "budget must cover the whole inventory"
        );
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].supports_images, None);
        assert!(
            !provider.capabilities(Some("vision")).images,
            "a partial inventory is not trusted"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_model_changes_never_admit_images_for_a_different_wire_model() {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, AtomicUsize, Ordering},
        };
        let dir = tempfile::tempdir().unwrap();
        let record = dir.path().join("record");
        let mut lines = initialize();
        lines.extend([
            json!({"op":"expect","method":"thread/start","reply":{"thread":{"id":"thread-images"},"model":"vision"}}),
            json!({"op":"expect","method":"model/list","reply":models()}),
        ]);
        for turn in 0..24 {
            let id = format!("race-{turn}");
            lines.extend([
                json!({"op":"expect","method":"turn/start","reply":{"turn":{"id":id,"status":"inProgress"}}}),
                json!({"op":"notify","method":"turn/completed","params":{"threadId":"thread-images","turn":{"id":id,"status":"completed"}}}),
            ]);
        }
        let script = write_script(dir.path(), "race.jsonl", lines);
        let session = provider(dir.path(), script, &record)
            .open(SessionSpec::new(dir.path()))
            .await
            .unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let changes = Arc::new(AtomicUsize::new(0));
        let changing = Arc::clone(&session);
        let flag = Arc::clone(&stop);
        let count = Arc::clone(&changes);
        let setter = tokio::spawn(async move {
            while !flag.load(Ordering::Acquire) {
                changing.set_model("text-only").await.unwrap();
                count.fetch_add(1, Ordering::Relaxed);
                tokio::task::yield_now().await;
                changing.set_model("vision").await.unwrap();
                tokio::task::yield_now().await;
            }
        });
        let mut accepted = 0;
        for _ in 0..24 {
            let result = session
                .send_turn(TurnInput {
                    blocks: vec![InputBlock::Image {
                        media_type: "image/png".into(),
                        data_base64: "AAAA".repeat(128 * 1024),
                    }],
                })
                .await;
            match result {
                Ok(events) => {
                    let _: Vec<_> = events.collect().await;
                    accepted += 1;
                },
                Err(error) => assert_eq!(error.kind(), "unsupported"),
            }
        }
        stop.store(true, Ordering::Release);
        setter.await.unwrap();
        // Guarantee a positive turn as well as a genuinely concurrent mutation run.
        session.set_model("vision").await.unwrap();
        if accepted == 0 {
            let _: Vec<_> = session
                .send_turn(TurnInput {
                    blocks: vec![image()],
                })
                .await
                .unwrap()
                .collect()
                .await;
            accepted += 1;
        }
        assert!(changes.load(Ordering::Relaxed) > 0);
        let requests = recorded(&record, "turn/start");
        assert_eq!(requests.len(), accepted);
        assert!(
            requests.iter().all(|request| request["model"] == "vision"),
            "an admitted image and its wire model must use the same locked snapshot"
        );
        session.close().await.unwrap();
    }

    #[tokio::test]
    async fn image_reaches_turn_start_and_model_change_rechecks_the_gate() {
        let dir = tempfile::tempdir().unwrap();
        let record = dir.path().join("record");
        let mut lines = initialize();
        lines.extend([
            json!({"op":"expect","method":"thread/start","reply":{"thread":{"id":"thread-images"},"model":"vision"}}),
            json!({"op":"expect","method":"model/list","reply":models()}),
            json!({"op":"expect","method":"turn/start","reply":{"turn":{"id":"turn-images","status":"inProgress"}}}),
            json!({"op":"notify","method":"turn/completed","params":{"threadId":"thread-images","turn":{"id":"turn-images","status":"completed"}}}),
            json!({"op":"expect","method":"turn/start","reply":{"turn":{"id":"turn-image-only","status":"inProgress"}}}),
            json!({"op":"notify","method":"turn/completed","params":{"threadId":"thread-images","turn":{"id":"turn-image-only","status":"completed"}}}),
        ]);
        let script = write_script(dir.path(), "session.jsonl", lines);
        let session = provider(dir.path(), script, &record)
            .open(SessionSpec::new(dir.path()))
            .await
            .unwrap();
        assert!(
            session.capabilities().images,
            "the session must negotiate the catalogue too"
        );
        for (media_type, data) in [("text/plain", PIXEL), ("image/png", "not base64")] {
            let bad = TurnInput {
                blocks: vec![InputBlock::Image {
                    media_type: media_type.into(),
                    data_base64: data.into(),
                }],
            };
            assert_eq!(
                session.send_turn(bad).await.err().unwrap().kind(),
                "invalid_request"
            );
        }
        assert!(
            recorded(&record, "turn/start").is_empty(),
            "invalid images never leave the adapter"
        );
        let mut input = TurnInput::text("before");
        input.blocks.push(image());
        input.blocks.push(InputBlock::Text {
            text: "after".into(),
        });
        let events: Vec<_> = session.send_turn(input).await.unwrap().collect().await;
        assert!(events.iter().any(|e| e.is_terminal()));
        let requests = recorded(&record, "turn/start");
        assert_eq!(
            requests[0]["input"],
            json!([
                {"type":"text","text":"before"},
                {"type":"image","url":format!("data:image/png;base64,{PIXEL}")},
                {"type":"text","text":"after"}
            ])
        );
        let _: Vec<_> = session
            .send_turn(TurnInput {
                blocks: vec![image()],
            })
            .await
            .unwrap()
            .collect()
            .await;
        assert_eq!(
            recorded(&record, "turn/start")[1]["input"],
            json!([
                {"type":"image","url":format!("data:image/png;base64,{PIXEL}")}
            ])
        );
        session.set_model("text-only").await.unwrap();
        assert!(
            session
                .send_turn(TurnInput {
                    blocks: vec![image()]
                })
                .await
                .is_err()
        );
        session.set_model("unlisted").await.unwrap();
        assert!(
            session
                .send_turn(TurnInput {
                    blocks: vec![image()]
                })
                .await
                .is_err()
        );
        assert_eq!(
            recorded(&record, "turn/start").len(),
            2,
            "refused images never reach the wire"
        );
        session.close().await.unwrap();
    }
}

#[cfg(feature = "provider-acp")]
mod acp {
    use super::*;
    use nexus_claude::providers::acp::{AcpConfig, AcpProvider};

    #[tokio::test]
    async fn negotiated_image_reaches_prompt_and_text_only_agent_is_not_enabled() {
        for images in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let record = dir.path().join("record");
            let mut lines = vec![
                json!({"op":"expect","method":"initialize","reply":{"protocolVersion":1,"agentCapabilities":{"promptCapabilities":{"image":images}}}}),
                json!({"op":"expect","method":"session/new","reply":{"sessionId":"images"}}),
            ];
            if images {
                lines.push(json!({"op":"expect","method":"session/prompt","reply":{"stopReason":"end_turn"}}));
            }
            let script = write_script(dir.path(), "session.jsonl", lines);
            let mut config =
                AcpConfig::new("image-wire", vec![env!("CARGO_BIN_EXE_fake_acp").into()]);
            config.home = dir.path().join("home");
            config.env.insert("FAKE_ACP_TRANSCRIPT".into(), script);
            config
                .env
                .insert("FAKE_ACP_RECORD".into(), record.display().to_string());
            let provider = AcpProvider::new(config);
            let session = provider.open(SessionSpec::new(dir.path())).await.unwrap();
            assert_eq!(session.capabilities().images, images);
            assert_eq!(
                serde_json::to_value(session.capabilities()).unwrap()["images_source"],
                "reported"
            );
            let input = TurnInput {
                blocks: vec![image()],
            };
            if images {
                let bad = TurnInput {
                    blocks: vec![InputBlock::Image {
                        media_type: "image/png".into(),
                        data_base64: "invalid".into(),
                    }],
                };
                assert_eq!(
                    session.send_turn(bad).await.err().unwrap().kind(),
                    "invalid_request"
                );
                let _: Vec<_> = session.send_turn(input).await.unwrap().collect().await;
                assert_eq!(
                    recorded(&record, "session/prompt")[0]["prompt"],
                    json!([
                        {"type":"image","mimeType":"image/png","data":PIXEL}
                    ])
                );
            } else {
                assert!(session.send_turn(input).await.is_err());
                assert!(recorded(&record, "session/prompt").is_empty());
            }
            session.close().await.unwrap();
        }
    }
}
