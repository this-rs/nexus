//! `model::OpenAiEndpoint` against the `fake_openai` server: streaming, tool calls,
//! usage, HTTP errors, secret hygiene, redirects, the tool-call probe and its cache,
//! and the endpoint guard. No network beyond 127.0.0.1.

#[path = "support/fake_openai.rs"]
mod fake_openai;

use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use fake_openai::FakeOpenAi;
use futures::StreamExt;
use nexus_claude::agent::{
    CredentialRef, CredentialResolver, HealthStatus, ImageSupportSource, ProviderError, Secret,
};
use nexus_claude::model::{
    ChatMessage, CompletionChunk, CompletionRequest, DnsResolver, EndpointQuirks, FinishReason,
    ModelEndpoint, OpenAiEndpoint, OpenAiEndpointConfig, ToolCallChunk, ToolSpec,
};
use serde_json::{Value, json};

const KEY: &str = "tok_Zq81mLpWx39vNbR2";

/// Resolver that always answers `KEY` and counts how often it is asked.
struct CountingResolver(AtomicUsize);

#[async_trait]
impl CredentialResolver for CountingResolver {
    async fn resolve(
        &self,
        instance: &str,
        reference: &CredentialRef,
    ) -> Result<Option<Secret>, ProviderError> {
        assert_eq!(instance, "test");
        assert_eq!(reference, &CredentialRef::Vault("k".into()));
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(Some(Secret::new(KEY)))
    }
}

fn endpoint_with(
    url: String,
    quirks: EndpointQuirks,
    tweak: impl FnOnce(&mut OpenAiEndpointConfig),
) -> (OpenAiEndpoint, Arc<CountingResolver>) {
    let resolver = Arc::new(CountingResolver(AtomicUsize::new(0)));
    let mut config = OpenAiEndpointConfig::new("test", url);
    config.credential = CredentialRef::Vault("k".into());
    config.quirks = quirks;
    config.response_timeout = Duration::from_secs(10);
    config.idle_timeout = Duration::from_secs(10);
    tweak(&mut config);
    (OpenAiEndpoint::new(config, resolver.clone()), resolver)
}

fn endpoint(server: &FakeOpenAi, quirks: EndpointQuirks) -> OpenAiEndpoint {
    endpoint_with(server.base_url(), quirks, |_| {}).0
}

fn route_sse(events: &[Value]) -> Value {
    json!({"method": "POST", "path": "/v1/chat/completions", "status": 200, "sse": events})
}

fn delta(delta: Value) -> Value {
    json!({"choices": [{"index": 0, "delta": delta}]})
}

fn finish(reason: &str) -> Value {
    json!({"choices": [{"index": 0, "delta": {}, "finish_reason": reason}]})
}

fn hello() -> CompletionRequest {
    CompletionRequest::new("m", vec![ChatMessage::user("hi")])
}

async fn run(
    endpoint: &OpenAiEndpoint,
    request: CompletionRequest,
) -> Result<Vec<CompletionChunk>, ProviderError> {
    let mut stream = endpoint.complete(request).await?;
    let mut chunks = Vec::new();
    while let Some(item) = stream.next().await {
        chunks.push(item?);
    }
    Ok(chunks)
}

fn expect_err<T: std::fmt::Debug>(result: Result<T, ProviderError>) -> ProviderError {
    result.expect_err("an error was expected")
}

fn assert_no_key(error: &ProviderError) {
    let text = format!(
        "{error} {error:?} {}",
        serde_json::to_string(error).unwrap()
    );
    assert!(!text.contains(KEY), "credential leaked: {text}");
}

// ---------------------------------------------------------------------------
// Streams
// ---------------------------------------------------------------------------

#[tokio::test]
async fn text_stream() {
    let server = FakeOpenAi::start(json!([route_sse(&[
        delta(json!({"role": "assistant", "content": ""})),
        delta(json!({"content": "Hel"})),
        delta(json!({"content": "lo"})),
        finish("stop"),
        json!("[DONE]"),
    ])]));
    let chunks = run(&endpoint(&server, EndpointQuirks::generic()), hello())
        .await
        .unwrap();
    assert_eq!(
        chunks,
        vec![
            CompletionChunk::Text("Hel".into()),
            CompletionChunk::Text("lo".into()),
            CompletionChunk::Finish(FinishReason::Stop),
        ]
    );
    let sent = &server.requests_to("POST", "/v1/chat/completions")[0];
    assert_eq!(sent["authorization_present"], true);
    assert_eq!(sent["body"]["stream"], true);
    assert_eq!(sent["body"]["stream_options"]["include_usage"], true);
    assert_eq!(sent["body"]["messages"][0]["content"], "hi");
    assert!(
        !server.raw_log().contains(KEY),
        "the log must never hold the key value"
    );
}

#[tokio::test]
async fn reasoning_stream_under_both_field_names() {
    for (quirks, field) in [
        (EndpointQuirks::deepseek(), "reasoning_content"),
        (EndpointQuirks::vllm(), "reasoning"),
    ] {
        let server = FakeOpenAi::start(json!([route_sse(&[
            delta(json!({field: "think "})),
            delta(json!({field: "hard"})),
            delta(json!({"content": "42"})),
            finish("stop"),
            json!("[DONE]"),
        ])]));
        let chunks = run(&endpoint(&server, quirks), hello()).await.unwrap();
        assert_eq!(
            chunks[0],
            CompletionChunk::Reasoning("think ".into()),
            "{field}"
        );
        assert_eq!(chunks[1], CompletionChunk::Reasoning("hard".into()));
        assert_eq!(chunks[2], CompletionChunk::Text("42".into()));
    }
}

#[tokio::test]
async fn fragmented_tool_call_is_assembled() {
    let server = FakeOpenAi::start(json!([route_sse(&[
        delta(
            json!({"tool_calls": [{"index": 0, "id": "call_1", "type": "function", "function": {"name": "read", "arguments": ""}}]})
        ),
        delta(json!({"tool_calls": [{"index": 0, "function": {"arguments": "{\"pa"}}]})),
        delta(json!({"tool_calls": [{"index": 0, "function": {"arguments": "th\":\"a.txt\"}"}}]})),
        finish("tool_calls"),
        json!("[DONE]"),
    ])]));
    let chunks = run(&endpoint(&server, EndpointQuirks::generic()), hello())
        .await
        .unwrap();
    assert_eq!(
        chunks,
        vec![
            CompletionChunk::ToolCall(ToolCallChunk {
                id: "call_1".into(),
                name: "read".into(),
                arguments: r#"{"path":"a.txt"}"#.into()
            }),
            CompletionChunk::Finish(FinishReason::ToolCalls),
        ]
    );
}

#[tokio::test]
async fn whole_tool_call_gives_the_same_chunk() {
    let server = FakeOpenAi::start(json!([route_sse(&[
        delta(
            json!({"tool_calls": [{"index": 0, "id": "call_1", "type": "function", "function": {"name": "read", "arguments": "{\"path\":\"a.txt\"}"}}]})
        ),
        finish("tool_calls"),
        json!("[DONE]"),
    ])]));
    let chunks = run(&endpoint(&server, EndpointQuirks::generic()), hello())
        .await
        .unwrap();
    assert_eq!(
        chunks[0],
        CompletionChunk::ToolCall(ToolCallChunk {
            id: "call_1".into(),
            name: "read".into(),
            arguments: r#"{"path":"a.txt"}"#.into()
        })
    );
}

#[tokio::test]
async fn usage_is_reported_before_finish() {
    let server = FakeOpenAi::start(json!([route_sse(&[
        delta(json!({"content": "x"})),
        finish("stop"),
        json!({"choices": [], "usage": {"prompt_tokens": 20, "completion_tokens": 7, "total_tokens": 27,
            "prompt_tokens_details": {"cached_tokens": 8}, "completion_tokens_details": {"reasoning_tokens": 3}}}),
        json!("[DONE]"),
    ])]));
    let chunks = run(&endpoint(&server, EndpointQuirks::generic()), hello())
        .await
        .unwrap();
    let CompletionChunk::Usage(usage) = &chunks[1] else {
        panic!("{chunks:?}")
    };
    assert_eq!(usage.input_tokens, Some(12));
    assert_eq!(usage.cache_read_tokens, Some(8));
    assert_eq!(usage.output_tokens, Some(7));
    assert_eq!(usage.reasoning_tokens, Some(3));
    assert_eq!(
        chunks.last(),
        Some(&CompletionChunk::Finish(FinishReason::Stop))
    );
}

#[tokio::test]
async fn truncated_stream_is_a_protocol_error() {
    let server = FakeOpenAi::start(json!([{
        "method": "POST", "path": "/v1/chat/completions", "status": 200,
        "sse": [delta(json!({"content": "partial"})), delta(json!({"content": "more"}))], "close_after": 1
    }]));
    let error = expect_err(run(&endpoint(&server, EndpointQuirks::generic()), hello()).await);
    assert!(
        matches!(
            error,
            ProviderError::Protocol { .. } | ProviderError::EndpointUnreachable { .. }
        ),
        "{error:?}"
    );
}

#[tokio::test]
async fn silent_stream_times_out() {
    let server = FakeOpenAi::start(json!([{
        "method": "POST", "path": "/v1/chat/completions", "status": 200,
        "sse": [delta(json!({"content": "a"}))], "event_delay_ms": 1500
    }]));
    let (endpoint, _) = endpoint_with(server.base_url(), EndpointQuirks::generic(), |c| {
        c.idle_timeout = Duration::from_millis(300)
    });
    let error = expect_err(run(&endpoint, hello()).await);
    assert!(matches!(error, ProviderError::Timeout { .. }), "{error:?}");
    assert!(error.retryable());
}

// ---------------------------------------------------------------------------
// HTTP errors and secret hygiene
// ---------------------------------------------------------------------------

async fn error_for(route: Value) -> ProviderError {
    let server = FakeOpenAi::start(json!([route]));
    expect_err(run(&endpoint(&server, EndpointQuirks::generic()), hello()).await)
}

fn post(status: u16, extra: Value) -> Value {
    let mut route = json!({"method": "POST", "path": "/v1/chat/completions", "status": status});
    route
        .as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    route
}

#[tokio::test]
async fn http_401_is_unauthorized() {
    let error = error_for(post(
        401,
        json!({"body": {"error": {"message": "bad key"}}}),
    ))
    .await;
    assert_eq!(error, ProviderError::Unauthorized);
    assert_no_key(&error);
}

#[tokio::test]
async fn http_429_carries_retry_after() {
    let error = error_for(post(
        429,
        json!({"headers": {"Retry-After": "3"}, "body": "slow down"}),
    ))
    .await;
    let before = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    match &error {
        ProviderError::RateLimited {
            retry_after_ms: Some(3000),
            resets_at_ms: Some(resets),
        } => assert!(
            *resets >= before + 3000 - 1000 && *resets <= before + 3000 + 30_000,
            "Retry-After: 3 is dated from the clock: {resets} vs {before}"
        ),
        other => panic!("expected a dated rate limit, got {other:?}"),
    }
    assert!(error.retryable());
}

#[tokio::test]
async fn http_503_is_overloaded() {
    assert_eq!(
        error_for(post(503, json!({"body": "busy"}))).await,
        ProviderError::Overloaded
    );
}

#[tokio::test]
async fn context_length_400_is_context_too_small() {
    let error = error_for(post(400, json!({"body": {"error": {"code": "context_length_exceeded", "message": "maximum context length is 8192 tokens"}}}))).await;
    assert!(matches!(error, ProviderError::ContextTooSmall { .. }));
}

#[tokio::test]
async fn connection_refused_is_unreachable() {
    // Bind then drop a listener to get a port nobody listens on.
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let (endpoint, _) = endpoint_with(
        format!("http://127.0.0.1:{port}/v1"),
        EndpointQuirks::generic(),
        |_| {},
    );
    let error = expect_err(run(&endpoint, hello()).await);
    assert!(
        matches!(error, ProviderError::EndpointUnreachable { .. }),
        "{error:?}"
    );
    assert!(error.retryable());
    assert_no_key(&error);
}

#[tokio::test]
async fn error_body_echoing_the_key_is_redacted_and_truncated() {
    let long_tail = "y".repeat(3000);
    let body = format!("Invalid API key {KEY} for this account. {long_tail}");
    let error = error_for(post(400, json!({"body": body}))).await;
    assert_no_key(&error);
    let ProviderError::InvalidRequest { detail } = &error else {
        panic!("{error:?}")
    };
    assert!(detail.len() <= 520, "detail is {} bytes", detail.len());
    // also when the server answers in JSON, chunked
    let error = error_for(post(
        400,
        json!({"body": {"error": {"message": format!("key {KEY} rejected")}}, "chunked": true}),
    ))
    .await;
    assert_no_key(&error);
    // and for a 5xx
    let error = error_for(post(
        500,
        json!({"body": format!("crash while using {KEY}")}),
    ))
    .await;
    assert_no_key(&error);
}

#[tokio::test]
async fn error_object_inside_the_stream_is_redacted() {
    let server = FakeOpenAi::start(json!([route_sse(&[
        json!({"error": {"message": format!("upstream refused {KEY}")}})
    ])]));
    let error = expect_err(run(&endpoint(&server, EndpointQuirks::generic()), hello()).await);
    assert!(matches!(error, ProviderError::Protocol { .. }));
    assert_no_key(&error);
}

#[tokio::test]
async fn redirect_is_not_followed() {
    let server = FakeOpenAi::start(json!([
        post(302, json!({"headers": {"Location": "/v1/elsewhere"}, "body": ""})),
        {"method": "POST", "path": "/v1/elsewhere", "status": 200, "sse": [finish("stop"), "[DONE]"]},
    ]));
    let error = expect_err(run(&endpoint(&server, EndpointQuirks::generic()), hello()).await);
    assert!(matches!(error, ProviderError::Protocol { .. }), "{error:?}");
    assert_eq!(
        server.requests().len(),
        1,
        "no second request: the key would have followed the redirect"
    );
    assert!(server.requests_to("POST", "/v1/elsewhere").is_empty());
}

#[tokio::test]
async fn credential_is_resolved_on_every_request_and_never_shown() {
    let server = FakeOpenAi::start(json!([route_sse(&[finish("stop"), json!("[DONE]")])]));
    let (endpoint, resolver) = endpoint_with(server.base_url(), EndpointQuirks::generic(), |_| {});
    run(&endpoint, hello()).await.unwrap();
    run(&endpoint, hello()).await.unwrap();
    assert_eq!(resolver.0.load(Ordering::SeqCst), 2);
    assert!(!format!("{endpoint:?} {:?}", endpoint.config()).contains(KEY));
    assert!(
        server
            .requests()
            .iter()
            .all(|r| r["authorization_present"] == true)
    );
}

#[tokio::test]
async fn locked_vault_is_not_papered_over() {
    struct Locked;
    #[async_trait]
    impl CredentialResolver for Locked {
        async fn resolve(
            &self,
            _: &str,
            _: &CredentialRef,
        ) -> Result<Option<Secret>, ProviderError> {
            Err(ProviderError::CredentialsLocked)
        }
    }
    let server = FakeOpenAi::start(json!([]));
    let mut config = OpenAiEndpointConfig::new("test", server.base_url());
    config.credential = CredentialRef::Vault("k".into());
    let endpoint = OpenAiEndpoint::new(config, Arc::new(Locked));
    assert_eq!(
        expect_err(run(&endpoint, hello()).await),
        ProviderError::CredentialsLocked
    );
    assert!(
        server.requests().is_empty(),
        "no unauthenticated request when the vault is locked"
    );
}

// ---------------------------------------------------------------------------
// Quirks end to end
// ---------------------------------------------------------------------------

fn tool_transcript() -> CompletionRequest {
    let mut request = CompletionRequest::new(
        "m",
        vec![
            ChatMessage::user("read it"),
            ChatMessage::assistant_tool_calls(vec![ToolCallChunk {
                id: "c1".into(),
                name: "read".into(),
                arguments: "{}".into(),
            }])
            .with_reasoning("need the file"),
            ChatMessage::tool("c1", "data"),
        ],
    );
    request.tools = vec![ToolSpec {
        name: "read".into(),
        description: "".into(),
        parameters: json!({"type": "object"}),
    }];
    request
}

#[tokio::test]
async fn deepseek_reasoning_is_sent_back_with_or_without_tools() {
    let server = FakeOpenAi::start(json!([route_sse(&[finish("stop"), json!("[DONE]")])]));
    let endpoint = endpoint(&server, EndpointQuirks::deepseek());
    run(&endpoint, tool_transcript()).await.unwrap();
    let mut without_tools = tool_transcript();
    without_tools.tools.clear();
    run(&endpoint, without_tools).await.unwrap();
    let sent = server.requests_to("POST", "/v1/chat/completions");
    assert_eq!(
        sent[0]["body"]["messages"][1]["reasoning_content"],
        "need the file"
    );
    // The reasoning comes back on a request without tools too: dropping it would
    // re-serialise the earlier assistant messages differently and break the
    // prefix cache on the first tool-less turn after a reasoned one.
    assert_eq!(
        sent[1]["body"]["messages"][1]["reasoning_content"],
        "need the file"
    );
    assert!(sent[1]["body"].get("tools").is_none());
}

#[tokio::test]
async fn ollama_preset_sends_no_tool_choice() {
    let server = FakeOpenAi::start(json!([route_sse(&[finish("stop"), json!("[DONE]")])]));
    run(
        &endpoint(&server, EndpointQuirks::ollama()),
        tool_transcript(),
    )
    .await
    .unwrap();
    assert!(server.requests()[0]["body"].get("tool_choice").is_none());
}

// ---------------------------------------------------------------------------
// Catalogue, health, probe
// ---------------------------------------------------------------------------

fn models_route() -> Value {
    json!({"method": "GET", "path": "/v1/models", "status": 200,
        "body": {"object": "list", "data": [{"id": "m", "max_model_len": 32768}, {"id": "other"}]}})
}

#[tokio::test]
async fn models_and_health() {
    let server = FakeOpenAi::start(json!([models_route()]));
    let endpoint = endpoint(&server, EndpointQuirks::generic());
    let models = endpoint.models().await.unwrap();
    assert_eq!(models.len(), 2);
    assert_eq!(models[0].context_window.unwrap().value, 32768);
    assert_eq!(endpoint.health().await.status, HealthStatus::Ok);
    assert_eq!(endpoint.id(), "test");
}

#[tokio::test]
async fn health_failure_is_a_value() {
    let server = FakeOpenAi::start(
        json!([{"method": "GET", "path": "/v1/models", "status": 401, "body": "no"}]),
    );
    let health = endpoint(&server, EndpointQuirks::generic()).health().await;
    assert_eq!(health.status, HealthStatus::Unavailable);
    assert_eq!(health.error, Some(ProviderError::Unauthorized));
}

fn probe_sse(call: bool, reasoning_field: Option<&str>) -> Value {
    let mut events = Vec::new();
    if let Some(field) = reasoning_field {
        events.push(delta(json!({field: "hmm"})));
    }
    if call {
        events.push(delta(json!({"tool_calls": [{"index": 0, "id": "p1", "function": {"name": "ping", "arguments": "{}"}}]})));
        events.push(finish("tool_calls"));
    } else {
        events.push(delta(json!({"content": "I cannot call tools"})));
        events.push(finish("stop"));
    }
    events.push(json!("[DONE]"));
    route_sse(&events)
}

#[tokio::test]
async fn probe_ok_reports_tools_reasoning_field_and_context() {
    let server = FakeOpenAi::start(json!([probe_sse(true, Some("reasoning")), models_route()]));
    let probe = endpoint(&server, EndpointQuirks::vllm())
        .probe("m")
        .await
        .unwrap();
    assert!(probe.tools);
    assert_eq!(probe.reasoning_field.as_deref(), Some("reasoning"));
    assert_eq!(probe.context_window, Some(32768));
    assert!(probe.checked_at_ms > 1_700_000_000_000);
    let sent = &server.requests_to("POST", "/v1/chat/completions")[0]["body"];
    assert_eq!(sent["tools"][0]["function"]["name"], "ping");
    assert_eq!(sent["tool_choice"]["function"]["name"], "ping");
}

#[tokio::test]
async fn probe_without_tool_call_is_model_no_tools() {
    let server = FakeOpenAi::start(json!([probe_sse(false, None)]));
    let error = expect_err(
        endpoint(&server, EndpointQuirks::generic())
            .probe("m")
            .await,
    );
    assert_eq!(error, ProviderError::ModelNoTools { model: "m".into() });
}

/// A reasoning model (DeepSeek V4 style) that fills its token budget with
/// `reasoning_content` and ends with `finish_reason=length` is not "no tools":
/// the probe never saw an answer. One retry with a larger budget before concluding.
#[tokio::test]
async fn probe_truncated_in_reasoning_retries_with_a_larger_budget() {
    // First attempt: reasoning only, cut off by `length`, no tool call seen.
    let truncated = route_sse(&[
        delta(json!({"reasoning_content": "thinking very hard"})),
        delta(json!({"reasoning_content": "almost there"})),
        finish("length"),
        json!("[DONE]"),
    ]);
    // Second attempt: with a larger budget, the model calls the tool.
    let server = FakeOpenAi::start(json!([
        truncated,
        probe_sse(true, Some("reasoning_content")),
        models_route()
    ]));
    let probe = endpoint(&server, EndpointQuirks::deepseek())
        .probe("deepseek-v4-pro")
        .await
        .expect("the retry succeeds");
    assert!(probe.tools);
    let sent = server.requests_to("POST", "/v1/chat/completions");
    assert_eq!(sent.len(), 2, "the probe retries once on truncation");
    // The budgets are part of the contract (latency at opening): 4096, then 8192.
    assert_eq!(sent[0]["body"]["max_tokens"], 4096);
    assert_eq!(sent[1]["body"]["max_tokens"], 8192);
}

/// Truncation on BOTH attempts: the model consumed every budget without an answer.
/// Nothing is known about its tools: the probe is INCONCLUSIVE (a `Protocol` error,
/// never `ModelNoTools`, which the provider records for the life of the process),
/// and nothing is cached: the next probe asks again.
#[tokio::test]
async fn probe_truncated_twice_is_inconclusive_and_not_cached() {
    let truncated = || {
        route_sse(&[
            delta(json!({"reasoning_content": "lots of thinking"})),
            finish("length"),
            json!("[DONE]"),
        ])
    };
    let server = FakeOpenAi::start(json!([
        truncated(),
        truncated(),
        probe_sse(true, Some("reasoning_content")),
        models_route()
    ]));
    let endpoint = endpoint(&server, EndpointQuirks::deepseek());
    let error = expect_err(endpoint.probe("deepseek-v4-pro").await);
    assert!(
        matches!(&error, ProviderError::Protocol { detail } if detail.contains("inconclusive")),
        "{error:?}"
    );
    assert_eq!(
        server.requests_to("POST", "/v1/chat/completions").len(),
        2,
        "the probe tries twice before giving up"
    );
    // Not cached: the next probe asks the server again, and concludes this time.
    let probe = endpoint.probe("deepseek-v4-pro").await.unwrap();
    assert!(probe.tools);
    assert_eq!(server.requests_to("POST", "/v1/chat/completions").len(), 3);
}

/// A stream that closes on `[DONE]` without any `finish_reason`, after reasoning
/// only: the parser synthesises `stop`, but the model never answered. Retried like
/// a truncation, not concluded "no tools".
#[tokio::test]
async fn probe_ended_without_finish_reason_nor_text_is_retried() {
    let silent = route_sse(&[
        delta(json!({"reasoning_content": "thinking"})),
        json!("[DONE]"),
    ]);
    let server = FakeOpenAi::start(json!([
        silent,
        probe_sse(true, Some("reasoning_content")),
        models_route()
    ]));
    let probe = endpoint(&server, EndpointQuirks::deepseek())
        .probe("deepseek-v4-pro")
        .await
        .expect("the retry succeeds");
    assert!(probe.tools);
    assert_eq!(server.requests_to("POST", "/v1/chat/completions").len(), 2);
}

/// A `generic` instance (forcing allowed) on a thinking model: the forced
/// `tool_choice` is refused (400), `auto` is truncated (`length`), and the retry
/// goes straight to `auto` with the larger budget: the refused forcing is not sent
/// again. Exactly three requests.
#[tokio::test]
async fn probe_retry_after_a_refused_forcing_reuses_auto() {
    let server = FakeOpenAi::start(json!([
        post(
            400,
            json!({"body": {"error": {"message": THINKING_REFUSAL}}})
        ),
        route_sse(&[
            delta(json!({"reasoning_content": "thinking"})),
            finish("length"),
            json!("[DONE]"),
        ]),
        probe_sse(true, Some("reasoning_content")),
        models_route()
    ]));
    let probe = endpoint(&server, EndpointQuirks::generic())
        .probe("deepseek-v4-pro")
        .await
        .expect("the retry with auto succeeds");
    assert!(probe.tools);
    assert_eq!(probe.reasoning_field.as_deref(), Some("reasoning_content"));
    let sent = server.requests_to("POST", "/v1/chat/completions");
    assert_eq!(sent.len(), 3, "forced, auto, auto: never forced twice");
    assert_eq!(sent[0]["body"]["tool_choice"]["function"]["name"], "ping");
    assert_eq!(sent[1]["body"]["tool_choice"], "auto");
    assert_eq!(sent[2]["body"]["tool_choice"], "auto");
    assert_eq!(sent[1]["body"]["max_tokens"], 4096);
    assert_eq!(sent[2]["body"]["max_tokens"], 8192);
}

/// A probe that stopped cleanly (`finish=stop`) and did not call the tool is
/// `ModelNoTools` in ONE shot: no retry wasted on a model that answered without tools.
#[tokio::test]
async fn probe_that_stopped_without_a_tool_call_is_not_retried() {
    let server = FakeOpenAi::start(json!([probe_sse(false, None), probe_sse(false, None)]));
    let error = expect_err(
        endpoint(&server, EndpointQuirks::generic())
            .probe("m")
            .await,
    );
    assert_eq!(error, ProviderError::ModelNoTools { model: "m".into() });
    assert_eq!(
        server.requests_to("POST", "/v1/chat/completions").len(),
        1,
        "finish=stop is a final answer, not a candidate for retry"
    );
}

#[tokio::test]
async fn probe_refused_by_the_server_with_a_tools_message_is_model_no_tools() {
    let server = FakeOpenAi::start(json!([post(
        400,
        json!({"body": {"error": {"message": "registry.ollama.ai/library/x does not support tools"}}})
    )]));
    let error = expect_err(endpoint(&server, EndpointQuirks::ollama()).probe("x").await);
    assert_eq!(error, ProviderError::ModelNoTools { model: "x".into() });
}

const THINKING_REFUSAL: &str = "Thinking mode does not support this tool_choice";

#[tokio::test]
async fn probe_refused_only_for_tool_choice_is_asked_again_with_auto() {
    // A generic instance (no preset) on DeepSeek: the forced choice gets a 400
    // that mentions "support" and "tool". That is not "the model has no tools".
    let server = FakeOpenAi::start(json!([
        post(
            400,
            json!({"body": {"error": {"message": THINKING_REFUSAL}}})
        ),
        probe_sse(true, Some("reasoning_content")),
        models_route()
    ]));
    let probe = endpoint(&server, EndpointQuirks::generic())
        .probe("deepseek-v4-pro")
        .await
        .unwrap();
    assert!(probe.tools);
    let sent = server.requests_to("POST", "/v1/chat/completions");
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0]["body"]["tool_choice"]["function"]["name"], "ping");
    assert_eq!(sent[1]["body"]["tool_choice"], "auto");
}

#[tokio::test]
async fn probe_on_the_deepseek_preset_never_forces_the_tool() {
    let server = FakeOpenAi::start(json!([
        probe_sse(true, Some("reasoning_content")),
        models_route()
    ]));
    let probe = endpoint(&server, EndpointQuirks::deepseek())
        .probe("deepseek-v4-pro")
        .await
        .unwrap();
    assert!(probe.tools);
    let sent = server.requests_to("POST", "/v1/chat/completions");
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0]["body"]["tool_choice"], "auto");
}

#[tokio::test]
async fn a_tool_choice_refusal_that_persists_is_not_reported_as_no_tools() {
    let refusal = || {
        post(
            400,
            json!({"body": {"error": {"message": THINKING_REFUSAL}}}),
        )
    };
    let server = FakeOpenAi::start(json!([refusal(), refusal()]));
    let error = expect_err(
        endpoint(&server, EndpointQuirks::generic())
            .probe("m")
            .await,
    );
    assert!(
        !matches!(error, ProviderError::ModelNoTools { .. }),
        "got {error:?}"
    );
}

/// 400s that refuse the FORCED `tool_choice` of a reasoning model, not tools. Each one is
/// answered once by the forced probe; the probe must ask again with `auto` and find the tool.
const FORCING_REFUSALS: [&str; 7] = [
    // DeepSeek V4 (thinking by default).
    "Thinking mode does not support this tool_choice",
    // Anthropic (OpenAI-compatible layer, Bedrock) with extended thinking.
    "Thinking may not be enabled when tool_choice forces tool use.",
    // Qwen3 on DashScope in thinking mode.
    "The tool_choice parameter does not support being set to required or object in thinking mode.",
    // Kimi K2 thinking (Moonshot).
    "tool_choice 'specified' is incompatible with thinking enabled",
    // Bedrock Converse spells it toolChoice: "support" + "tool", and no "tool_choice".
    "This model doesn't support the toolConfig.toolChoice.any field. Remove toolConfig.toolChoice.any and try again.",
    // Spelled with a space (vLLM-style wording).
    "Named tool choice is not supported for reasoning models",
    // Names neither tool_choice nor tools: only the forcing is refused.
    "Forced function calling is not supported in thinking mode",
];

#[tokio::test]
async fn every_known_refusal_of_a_forced_tool_is_asked_again_with_auto() {
    for refusal in FORCING_REFUSALS {
        let server = FakeOpenAi::start(json!([
            post(400, json!({"body": {"error": {"message": refusal}}})),
            probe_sse(true, Some("reasoning_content")),
            models_route()
        ]));
        let probe = endpoint(&server, EndpointQuirks::generic())
            .probe("reasoner")
            .await;
        assert!(
            probe.as_ref().is_ok_and(|p| p.tools),
            "{refusal:?} -> {probe:?}"
        );
        let sent = server.requests_to("POST", "/v1/chat/completions");
        assert_eq!(sent.len(), 2, "{refusal:?}");
        assert_eq!(sent[1]["body"]["tool_choice"], "auto", "{refusal:?}");
    }
}

#[tokio::test]
async fn a_refusal_about_tool_choice_is_never_reported_as_no_tools() {
    // Refused twice (the `auto` retry too): the endpoint is in trouble, but nothing
    // says the MODEL has no tools.
    for refusal in FORCING_REFUSALS {
        let answer = || post(400, json!({"body": {"error": {"message": refusal}}}));
        let server = FakeOpenAi::start(json!([answer(), answer()]));
        let error = expect_err(
            endpoint(&server, EndpointQuirks::generic())
                .probe("m")
                .await,
        );
        // Every form, not only those that spell "tool" and "choice": the last one
        // names neither, and must not slip through either.
        assert!(
            matches!(error, ProviderError::InvalidRequest { .. }),
            "{refusal:?} -> {error:?}"
        );
        assert_eq!(
            server.requests_to("POST", "/v1/chat/completions").len(),
            2,
            "{refusal:?}"
        );
    }
}

#[tokio::test]
async fn a_model_without_tools_is_still_model_no_tools_after_the_auto_retry() {
    // A generic endpoint that forced the tool: the refusal names tools, the
    // retry with auto names them again. That one is a model without tools.
    let refusal = || {
        post(
            400,
            json!({"body": {"error": {"message": "tools is not supported with this model"}}}),
        )
    };
    let server = FakeOpenAi::start(json!([refusal(), refusal()]));
    let error = expect_err(
        endpoint(&server, EndpointQuirks::generic())
            .probe("o1-mini")
            .await,
    );
    assert_eq!(
        error,
        ProviderError::ModelNoTools {
            model: "o1-mini".into()
        }
    );
}

#[tokio::test]
async fn a_refusal_of_parallel_tool_calls_is_not_reported_as_no_tools() {
    // OpenAI's wording for a model that refuses the `parallel_tool_calls` PARAMETER
    // (sent by the nim and llama_server presets). It names "tool" and "support",
    // but the model may well call tools: refusing one parameter is not refusing tools.
    let refusal = || {
        post(
            400,
            json!({"body": {"error": {
                "message": "Unsupported parameter: 'parallel_tool_calls' is not supported with this model.",
                "type": "invalid_request_error", "param": "parallel_tool_calls",
                "code": "unsupported_parameter"
            }}}),
        )
    };
    let server = FakeOpenAi::start(json!([refusal(), refusal()]));
    let error = expect_err(endpoint(&server, EndpointQuirks::nim()).probe("m").await);
    assert!(
        matches!(error, ProviderError::InvalidRequest { .. }),
        "{error:?}"
    );
}

#[tokio::test]
async fn openrouter_404_about_tool_choice_is_asked_again_with_auto() {
    // OpenRouter answers a tool_choice no routed provider supports with a 404.
    let server = FakeOpenAi::start(json!([
        post(
            404,
            json!({"body": {"error": {"message": "No endpoints found that support the provided 'tool_choice' value.", "code": 404}}})
        ),
        probe_sse(true, None),
        models_route()
    ]));
    let probe = endpoint(&server, EndpointQuirks::generic())
        .probe("m")
        .await
        .unwrap();
    assert!(probe.tools);
    assert_eq!(server.requests_to("POST", "/v1/chat/completions").len(), 2);
}

#[tokio::test]
async fn a_400_without_a_json_body_is_asked_again_with_auto() {
    for body in [json!(""), json!("<html><body>Bad Request</body></html>")] {
        let server = FakeOpenAi::start(json!([
            post(400, json!({ "body": body })),
            probe_sse(true, None),
            models_route()
        ]));
        let probe = endpoint(&server, EndpointQuirks::generic())
            .probe("m")
            .await;
        assert!(probe.as_ref().is_ok_and(|p| p.tools), "{body} -> {probe:?}");
        assert_eq!(server.requests_to("POST", "/v1/chat/completions").len(), 2);
    }
}

#[tokio::test]
async fn a_transient_failure_of_the_auto_retry_is_returned_as_is() {
    let cases = [
        (
            post(
                429,
                json!({"headers": {"Retry-After": "2"}, "body": "slow down"}),
            ),
            ProviderError::RateLimited {
                retry_after_ms: Some(2000),
                resets_at_ms: None,
            },
        ),
        (
            post(503, json!({"body": "busy"})),
            ProviderError::Overloaded,
        ),
    ];
    for (retry, expected) in cases {
        let server = FakeOpenAi::start(json!([
            post(
                400,
                json!({"body": {"error": {"message": THINKING_REFUSAL}}})
            ),
            retry
        ]));
        let error = expect_err(
            endpoint(&server, EndpointQuirks::generic())
                .probe("m")
                .await,
        );
        // A 429 is dated from the clock (Retry-After: 2): compare without the instant.
        let error = match error {
            ProviderError::RateLimited {
                retry_after_ms,
                resets_at_ms: Some(_),
            } => ProviderError::RateLimited {
                retry_after_ms,
                resets_at_ms: None,
            },
            other => other,
        };
        assert_eq!(error, expected);
        // Exactly two requests: no loop on a transient answer.
        assert_eq!(server.requests_to("POST", "/v1/chat/completions").len(), 2);
    }
    let server = FakeOpenAi::start(json!([
        post(
            400,
            json!({"body": {"error": {"message": THINKING_REFUSAL}}})
        ),
        post(500, json!({"body": "<html>oops</html>"}))
    ]));
    let error = expect_err(
        endpoint(&server, EndpointQuirks::generic())
            .probe("m")
            .await,
    );
    assert!(
        matches!(error, ProviderError::EndpointUnreachable { .. }),
        "{error:?}"
    );
}

#[tokio::test]
async fn a_timeout_of_the_auto_retry_is_a_timeout() {
    let server = FakeOpenAi::start(json!([
        post(
            400,
            json!({"body": {"error": {"message": THINKING_REFUSAL}}})
        ),
        // Never answered within the test: only the client's timeout ends the retry.
        post(200, json!({"body": "late", "delay_ms": 60_000}))
    ]));
    // The timeout applies to the FIRST request too: it must leave a loaded runner all the
    // time it needs to answer the refusal. 300 ms did not on Windows CI (one request seen:
    // the first one had timed out, the retry was never sent).
    let (endpoint, _) = endpoint_with(server.base_url(), EndpointQuirks::generic(), |c| {
        c.response_timeout = Duration::from_secs(3)
    });
    let error = expect_err(endpoint.probe("m").await);
    assert!(matches!(error, ProviderError::Timeout { .. }), "{error:?}");
    // The fake records a request once it has read it: wait for that, not for a margin.
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while server.requests_to("POST", "/v1/chat/completions").len() < 2
        && std::time::Instant::now() < deadline
    {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(server.requests_to("POST", "/v1/chat/completions").len(), 2);
}

#[tokio::test]
async fn presets_that_never_force_are_not_asked_twice() {
    for quirks in [EndpointQuirks::deepseek(), EndpointQuirks::ollama()] {
        let server = FakeOpenAi::start(json!([
            post(400, json!({"body": {"error": {"message": "bad request"}}})),
            probe_sse(true, None)
        ]));
        let error = expect_err(endpoint(&server, quirks.clone()).probe("m").await);
        assert!(
            matches!(error, ProviderError::InvalidRequest { .. }),
            "{quirks:?} -> {error:?}"
        );
        assert_eq!(server.requests_to("POST", "/v1/chat/completions").len(), 1);
    }
}

#[tokio::test]
async fn probe_is_cached_per_model_and_expires() {
    let server = FakeOpenAi::start(json!([probe_sse(true, None), models_route()]));
    let (endpoint, _) = endpoint_with(server.base_url(), EndpointQuirks::generic(), |c| {
        c.probe_ttl = Duration::from_millis(600)
    });
    let first = endpoint.probe("m").await.unwrap();
    let second = endpoint.probe("m").await.unwrap();
    assert_eq!(first, second);
    assert_eq!(
        server.requests_to("POST", "/v1/chat/completions").len(),
        1,
        "second probe must come from the cache"
    );
    endpoint.probe("another").await.unwrap();
    assert_eq!(
        server.requests_to("POST", "/v1/chat/completions").len(),
        2,
        "cache is per model"
    );
    tokio::time::sleep(Duration::from_millis(700)).await;
    endpoint.probe("m").await.unwrap();
    assert_eq!(
        server.requests_to("POST", "/v1/chat/completions").len(),
        3,
        "expired entry is probed again"
    );
}

#[tokio::test]
async fn failed_probe_is_not_cached() {
    let server = FakeOpenAi::start(json!([
        probe_sse(false, None),
        probe_sse(true, None),
        models_route()
    ]));
    let endpoint = endpoint(&server, EndpointQuirks::generic());
    assert!(endpoint.probe("m").await.is_err());
    assert!(endpoint.probe("m").await.is_ok());
}

#[tokio::test]
async fn probe_only_talks_to_the_instance_url() {
    let server = FakeOpenAi::start(json!([probe_sse(true, None), models_route()]));
    endpoint(&server, EndpointQuirks::generic())
        .probe("m")
        .await
        .unwrap();
    for request in server.requests() {
        assert!(request["path"].as_str().unwrap().starts_with("/v1/"));
    }
}

// ---------------------------------------------------------------------------
// Guard
// ---------------------------------------------------------------------------

struct MapResolver(IpAddr, AtomicUsize);

#[async_trait]
impl DnsResolver for MapResolver {
    async fn resolve(&self, _host: &str, port: u16) -> io::Result<Vec<SocketAddr>> {
        self.1.fetch_add(1, Ordering::SeqCst);
        Ok(vec![SocketAddr::new(self.0, port)])
    }
}

#[tokio::test]
async fn plain_http_outside_loopback_is_refused_before_any_request() {
    let (endpoint, resolver) = endpoint_with(
        "http://models.example.com/v1".into(),
        EndpointQuirks::generic(),
        |_| {},
    );
    let error = expect_err(run(&endpoint, hello()).await);
    assert!(
        matches!(error, ProviderError::InvalidRequest { .. }),
        "{error:?}"
    );
    assert_eq!(
        resolver.0.load(Ordering::SeqCst),
        0,
        "the credential must not even be resolved"
    );
    assert_no_key(&error);
}

#[tokio::test]
async fn private_range_is_refused_after_dns_resolution() {
    let (endpoint, resolver) = endpoint_with(
        "https://models.example.com/v1".into(),
        EndpointQuirks::generic(),
        |_| {},
    );
    let dns = Arc::new(MapResolver(
        "10.1.2.3".parse().unwrap(),
        AtomicUsize::new(0),
    ));
    let endpoint = endpoint.with_dns_resolver(dns.clone());
    let error = expect_err(endpoint.models().await);
    assert!(
        matches!(error, ProviderError::InvalidRequest { .. }),
        "{error:?}"
    );
    assert_eq!(dns.1.load(Ordering::SeqCst), 1);
    assert_eq!(resolver.0.load(Ordering::SeqCst), 0);
    let health = endpoint.health().await;
    assert_eq!(health.status, HealthStatus::Unavailable);
    // cloud metadata stays refused even with the private-network switch
    let (lan, _) = endpoint_with(
        "https://models.example.com/v1".into(),
        EndpointQuirks::generic(),
        |c| c.allow_private_network = true,
    );
    let lan = lan.with_dns_resolver(Arc::new(MapResolver(
        "169.254.169.254".parse().unwrap(),
        AtomicUsize::new(0),
    )));
    assert!(matches!(
        expect_err(lan.models().await),
        ProviderError::InvalidRequest { .. }
    ));
}

/// Answers each call with the next address of its list (the last one repeats).
struct SequenceResolver(Vec<IpAddr>, AtomicUsize);

#[async_trait]
impl DnsResolver for SequenceResolver {
    async fn resolve(&self, _host: &str, port: u16) -> io::Result<Vec<SocketAddr>> {
        let call = self.1.fetch_add(1, Ordering::SeqCst);
        let ip = self.0[call.min(self.0.len() - 1)];
        Ok(vec![SocketAddr::new(ip, port)])
    }
}

/// A listener that only counts TCP connections: the TLS handshake that follows
/// an `https` request to it fails, which is irrelevant here.
async fn counting_listener() -> (u16, Arc<AtomicUsize>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let accepted = Arc::new(AtomicUsize::new(0));
    let counter = accepted.clone();
    tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            counter.fetch_add(1, Ordering::SeqCst);
            drop(socket);
        }
    });
    (port, accepted)
}

#[tokio::test]
async fn connection_is_pinned_on_the_validated_address() {
    // `pin-test.invalid` is reserved (RFC 6761) and never resolves through the
    // system: only the address the guard validated can make the TCP connection.
    let (port, accepted) = counting_listener().await;
    let (endpoint, _) = endpoint_with(
        format!("https://pin-test.invalid:{port}/v1"),
        EndpointQuirks::generic(),
        |_| {},
    );
    let dns = Arc::new(SequenceResolver(
        vec!["127.0.0.1".parse().unwrap()],
        AtomicUsize::new(0),
    ));
    let endpoint = endpoint.with_dns_resolver(dns.clone());
    // The handshake fails (the listener is not TLS); the connection was made.
    let _ = endpoint.models().await;
    assert_eq!(dns.1.load(Ordering::SeqCst), 1);
    assert!(
        accepted.load(Ordering::SeqCst) >= 1,
        "the client must connect to the validated address, not re-resolve the name"
    );
}

#[tokio::test]
async fn a_rebound_name_is_checked_again_and_refused() {
    // First answer: an allowed address. Second answer for the same name: an
    // internal one. The second request must be refused, and must not reuse the
    // client pinned on the first answer.
    let (port, accepted) = counting_listener().await;
    let (endpoint, _) = endpoint_with(
        format!("https://rebind.invalid:{port}/v1"),
        EndpointQuirks::generic(),
        |_| {},
    );
    let dns = Arc::new(SequenceResolver(
        vec!["127.0.0.1".parse().unwrap(), "10.9.8.7".parse().unwrap()],
        AtomicUsize::new(0),
    ));
    let endpoint = endpoint.with_dns_resolver(dns.clone());
    let _ = endpoint.models().await;
    let after_first = accepted.load(Ordering::SeqCst);
    assert!(after_first >= 1);
    let error = expect_err(endpoint.models().await);
    assert!(
        matches!(error, ProviderError::InvalidRequest { .. }),
        "{error:?}"
    );
    assert_eq!(
        accepted.load(Ordering::SeqCst),
        after_first,
        "no connection after the rebinding"
    );
    assert_eq!(dns.1.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn credentials_in_the_url_are_refused_and_not_echoed() {
    let (endpoint, _) = endpoint_with(
        "http://alice:hunter2@127.0.0.1:1/v1".into(),
        EndpointQuirks::generic(),
        |_| {},
    );
    let error = expect_err(run(&endpoint, hello()).await);
    let text = format!("{error} {error:?}");
    assert!(matches!(error, ProviderError::InvalidRequest { .. }));
    assert!(!text.contains("hunter2") && !text.contains("alice"));
}

#[tokio::test]
async fn localhost_name_works_with_the_system_resolver() {
    let server = FakeOpenAi::start(json!([models_route()]));
    let (endpoint, _) = endpoint_with(
        format!("http://localhost:{}/v1", server.port()),
        EndpointQuirks::generic(),
        |_| {},
    );
    assert_eq!(endpoint.models().await.unwrap().len(), 2);
}

// ---------------------------------------------------------------------------
// Vision: the catalogue's word, the one-pixel probe, the instance's declaration
// ---------------------------------------------------------------------------

fn catalogue_route(modality: Option<&str>) -> Value {
    let mut entry = json!({"id": "m", "max_model_len": 32768});
    if let Some(modality) = modality {
        entry["architecture"] = json!({"modality": modality});
    }
    json!({"method": "GET", "path": "/v1/models", "status": 200, "body": {"data": [entry]}})
}

/// The answer of a model that saw the pixel: matched on the `image_url` part.
fn pixel_reply() -> Value {
    let mut route = route_sse(&[
        delta(json!({"content": "ok"})),
        finish("stop"),
        json!("[DONE]"),
    ]);
    route["body_contains"] = json!("image_url");
    route
}

fn probing() -> EndpointQuirks {
    let mut quirks = EndpointQuirks::generic();
    quirks.vision_probe = true;
    quirks
}

fn chat_bodies(server: &FakeOpenAi) -> Vec<Value> {
    server
        .requests_to("POST", "/v1/chat/completions")
        .into_iter()
        .map(|r| r["body"].clone())
        .collect()
}

#[tokio::test]
async fn the_catalogue_decides_vision_before_any_pixel_is_sent() {
    for (modality, expected) in [("text+image->text", true), ("text->text", false)] {
        let server = FakeOpenAi::start(json!([
            probe_sse(true, None),
            catalogue_route(Some(modality)),
            pixel_reply()
        ]));
        let probe = endpoint(&server, probing()).probe("m").await.unwrap();
        assert_eq!(probe.images, Some(expected), "{modality}");
        assert_eq!(
            probe.images_source,
            ImageSupportSource::Catalog,
            "{modality}"
        );
        // One request only, the tool probe: the pixel was never sent.
        let bodies = chat_bodies(&server);
        assert_eq!(bodies.len(), 1, "{modality}: {bodies:?}");
        assert!(!bodies[0].to_string().contains("image_url"));
    }
}

#[tokio::test]
async fn a_silent_catalogue_gets_one_pixel_and_a_completion_means_vision() {
    let server = FakeOpenAi::start(json!([
        probe_sse(true, None),
        catalogue_route(None),
        pixel_reply()
    ]));
    let endpoint = endpoint(&server, probing());
    let probe = endpoint.probe("m").await.unwrap();
    assert_eq!(probe.images, Some(true));
    // A pixel probe that completed is the vision-specific probe: `Probed`, never
    // the tool/text probe's by-product.
    assert_eq!(probe.images_source, ImageSupportSource::Probed);
    let bodies = chat_bodies(&server);
    assert_eq!(bodies.len(), 2, "{bodies:?}");
    let pixel = &bodies[1];
    let parts = pixel["messages"][0]["content"].as_array().unwrap();
    assert_eq!(
        parts[0],
        json!({"type": "text", "text": nexus_claude::model::openai::PROBE_VISION_PROMPT})
    );
    assert_eq!(parts[1]["type"], "image_url");
    let url = parts[1]["image_url"]["url"].as_str().unwrap();
    assert_eq!(
        url,
        format!(
            "data:image/png;base64,{}",
            nexus_claude::model::openai::PROBE_PIXEL_PNG_BASE64
        )
    );
    assert_eq!(pixel["max_tokens"], 16);
    assert!(pixel.get("tools").is_none());
    // Cached with the probe: asking again sends nothing.
    assert_eq!(endpoint.probe("m").await.unwrap().images, Some(true));
    assert_eq!(
        endpoint.probe_images("m").await,
        Some((true, ImageSupportSource::Probed))
    );
    assert_eq!(chat_bodies(&server).len(), 2);
}

#[tokio::test]
async fn only_a_refusal_naming_images_means_no_vision() {
    let cases: [(u16, Value, Option<bool>); 6] = [
        (
            400,
            json!({"error": {"message": "Invalid content type. image_url is only supported by certain models."}}),
            Some(false),
        ),
        (
            400,
            json!({"error": {"message": "This model does not support image input"}}),
            Some(false),
        ),
        // A 400 about something else, a bad key, a rate limit, an outage: the
        // question stays open, the model is never called blind.
        (
            400,
            json!({"error": {"message": "Unsupported parameter: 'max_tokens'"}}),
            None,
        ),
        (401, json!({"error": {"message": "bad key"}}), None),
        (429, json!({"error": {"message": "slow down"}}), None),
        (503, json!({"error": {"message": "overloaded"}}), None),
    ];
    for (status, body, expected) in cases {
        let server = FakeOpenAi::start(json!([
            probe_sse(true, None),
            catalogue_route(None),
            post(status, json!({"body_contains": "image_url", "body": body}))
        ]));
        let probe = endpoint(&server, probing()).probe("m").await.unwrap();
        assert!(probe.tools);
        assert_eq!(probe.images, expected, "HTTP {status} {body}");
        assert_eq!(chat_bodies(&server).len(), 2, "HTTP {status}");
    }
}

#[tokio::test]
async fn without_the_probe_the_declaration_speaks_and_the_catalogue_still_wins() {
    let declared = |vision: Option<bool>| {
        let mut quirks = EndpointQuirks::generic();
        quirks.vision = vision;
        quirks
    };
    // Nothing declared, nothing probed, a silent catalogue: nothing is claimed.
    let server = FakeOpenAi::start(json!([probe_sse(true, None), catalogue_route(None)]));
    let probe = endpoint(&server, declared(None)).probe("m").await.unwrap();
    assert_eq!(probe.images, None);
    assert_eq!(probe.images_source, ImageSupportSource::Unknown);
    assert_eq!(chat_bodies(&server).len(), 1);
    // The instance declares vision for its models: taken, without a request.
    let server = FakeOpenAi::start(json!([probe_sse(true, None), catalogue_route(None)]));
    let probe = endpoint(&server, declared(Some(true)))
        .probe("m")
        .await
        .unwrap();
    assert_eq!(probe.images, Some(true));
    // A declaration is `configured`, never `probed`: no pixel was sent.
    assert_eq!(probe.images_source, ImageSupportSource::Configured);
    assert_eq!(chat_bodies(&server).len(), 1);
    // The catalogue knows better than the declaration.
    let server = FakeOpenAi::start(json!([
        probe_sse(true, None),
        catalogue_route(Some("text->text"))
    ]));
    let probe = endpoint(&server, declared(Some(true)))
        .probe("m")
        .await
        .unwrap();
    assert_eq!(probe.images, Some(false));
    assert_eq!(probe.images_source, ImageSupportSource::Catalog);
}

#[tokio::test]
async fn a_model_without_tools_is_still_asked_for_its_vision() {
    let server = FakeOpenAi::start(json!([
        probe_sse(false, None),
        catalogue_route(None),
        pixel_reply()
    ]));
    let endpoint = endpoint(&server, probing());
    let error = expect_err(endpoint.probe("m").await);
    assert_eq!(error, ProviderError::ModelNoTools { model: "m".into() });
    assert_eq!(
        endpoint.probe_images("m").await,
        Some((true, ImageSupportSource::Probed))
    );
    assert_eq!(chat_bodies(&server).len(), 2);
    // Cached like the probe.
    assert_eq!(
        endpoint.probe_images("m").await,
        Some((true, ImageSupportSource::Probed))
    );
    assert_eq!(chat_bodies(&server).len(), 2);
}

#[tokio::test]
async fn an_open_vision_question_is_asked_again_not_cached_as_unknown() {
    // The pixel meets a rate limit first, then a completion.
    let server = FakeOpenAi::start(json!([
        catalogue_route(None),
        post(
            429,
            json!({"body_contains": "image_url", "body": {"error": {"message": "slow down"}}})
        ),
        pixel_reply()
    ]));
    let endpoint = endpoint(&server, probing());
    assert_eq!(endpoint.probe_images("m").await, None);
    assert_eq!(
        endpoint.probe_images("m").await,
        Some((true, ImageSupportSource::Probed))
    );
    // Established now: cached, nothing more is sent.
    assert_eq!(
        endpoint.probe_images("m").await,
        Some((true, ImageSupportSource::Probed))
    );
    let pixels = chat_bodies(&server)
        .iter()
        .filter(|body| body.to_string().contains("image_url"))
        .count();
    assert_eq!(pixels, 2);
}

/// The fake's request log keeps one whole line per request even when many arrive at
/// once: tests that count requests (the backend's probe bounds) must not lose any.
/// Before, `writeln!` wrote each entry in pieces and concurrent entries interleaved.
#[test]
fn the_fake_logs_every_concurrent_request_on_its_own_line() {
    use std::io::{Read, Write};
    let server = FakeOpenAi::start(json!([
        {"method": "POST", "path": "/v1/chat/completions", "status": 200, "body": "{}"}
    ]));
    let port = server.port();
    let n = 32;
    let threads: Vec<_> = (0..n)
        .map(|i| {
            std::thread::spawn(move || {
                // Many small tokens: many formatted pieces per log entry.
                let body = json!({"id": i, "filler": vec!["x"; 2_000]}).to_string();
                let mut stream = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
                write!(
                    stream,
                    "POST /v1/chat/completions HTTP/1.1\r\nHost: x\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
                let mut answer = String::new();
                let _ = stream.read_to_string(&mut answer);
            })
        })
        .collect();
    for thread in threads {
        thread.join().unwrap();
    }
    let mut ids: Vec<i64> = server
        .requests()
        .iter()
        .filter_map(|r| r["body"]["id"].as_i64())
        .collect();
    ids.sort_unstable();
    assert_eq!(ids, (0..n).collect::<Vec<i64>>());
}

// ---------------------------------------------------------------------------
// The effort of a turn (contract v10): `reasoning_effort` on the wire, and a server
// that refuses it is asked once more without it, then never again.
// ---------------------------------------------------------------------------

/// Reads a stream to its end and returns its text.
async fn text_of(
    endpoint: &OpenAiEndpoint,
    request: CompletionRequest,
) -> Result<String, ProviderError> {
    let mut stream = endpoint.complete(request).await?;
    let mut text = String::new();
    while let Some(item) = stream.next().await {
        if let CompletionChunk::Text(piece) = item? {
            text.push_str(&piece);
        }
    }
    Ok(text)
}

fn ok_reply(body_contains: Option<&str>, text: &str) -> Value {
    let mut route = json!({"method": "POST", "path": "/v1/chat/completions", "status": 200,
        "sse": [delta(json!({"content": text})), finish("stop"), "[DONE]"]});
    if let Some(needle) = body_contains {
        route["body_contains"] = json!(needle);
    }
    route
}

fn effort_request(effort: Option<nexus_claude::agent::ReasoningEffort>) -> CompletionRequest {
    let mut request = CompletionRequest::new("m", vec![ChatMessage::user("think")]);
    request.reasoning_effort = effort;
    request
}

#[tokio::test]
async fn a_server_that_refuses_reasoning_effort_is_asked_once_more_without_it_and_remembered() {
    use nexus_claude::agent::ReasoningEffort;
    let server = FakeOpenAi::start(json!([
        {"method": "POST", "path": "/v1/chat/completions", "body_contains": "\"reasoning_effort\"",
            "status": 400, "body": {"error": {"message": "Unrecognized request argument supplied: reasoning_effort", "type": "invalid_request_error"}}},
        ok_reply(None, "fine"),
    ]));
    let endpoint = endpoint(&server, EndpointQuirks::generic());
    assert!(endpoint.applies_reasoning_effort());
    assert!(!endpoint.reasoning_effort_refused());
    // First request: refused, retried without the field, the turn gets its answer.
    let text = text_of(&endpoint, effort_request(Some(ReasoningEffort::High)))
        .await
        .expect("the retry without the field answers");
    assert_eq!(text, "fine");
    let posts = server.requests_to("POST", "/v1/chat/completions");
    assert_eq!(posts.len(), 2, "{posts:?}");
    assert_eq!(posts[0]["body"]["reasoning_effort"], "high");
    assert!(
        posts[1]["body"].get("reasoning_effort").is_none(),
        "{}",
        posts[1]
    );
    assert!(endpoint.reasoning_effort_refused());
    // Second request with an effort: the instance remembers, one request, no field.
    let text = text_of(&endpoint, effort_request(Some(ReasoningEffort::Low)))
        .await
        .expect("sent plain");
    assert_eq!(text, "fine");
    let posts = server.requests_to("POST", "/v1/chat/completions");
    assert_eq!(posts.len(), 3, "{posts:?}");
    assert!(
        posts[2]["body"].get("reasoning_effort").is_none(),
        "{}",
        posts[2]
    );
}

/// A model that takes three levels refuses `max`: the request goes again without it, and
/// `high` is still sent afterwards — the refusal of a level does not close the knob.
#[tokio::test]
async fn a_refused_max_does_not_take_the_other_levels_away() {
    use nexus_claude::agent::ReasoningEffort;
    let server = FakeOpenAi::start(json!([
        {"method": "POST", "path": "/v1/chat/completions", "body_contains": "\"reasoning_effort\":\"max\"",
            "status": 400, "body": {"error": {"message": "Invalid value: 'max'. Supported values are: 'low', 'medium', and 'high'. (reasoning_effort)", "type": "invalid_request_error"}}},
        ok_reply(None, "fine"),
    ]));
    let endpoint = endpoint(&server, EndpointQuirks::generic());
    for effort in [
        ReasoningEffort::Max,
        ReasoningEffort::Max,
        ReasoningEffort::Xhigh,
        ReasoningEffort::High,
    ] {
        text_of(&endpoint, effort_request(Some(effort)))
            .await
            .expect("an effort never fails a turn");
    }
    let sent: Vec<Option<String>> = server
        .requests_to("POST", "/v1/chat/completions")
        .iter()
        .map(|post| post["body"]["reasoning_effort"].as_str().map(str::to_owned))
        .collect();
    let sent: Vec<Option<&str>> = sent.iter().map(Option::as_deref).collect();
    assert_eq!(sent, [Some("max"), None, None, Some("xhigh"), Some("high")]);
    assert!(!endpoint.reasoning_effort_refused());
}

#[tokio::test]
async fn a_server_that_takes_reasoning_effort_gets_it_on_every_request_that_asks() {
    use nexus_claude::agent::ReasoningEffort;
    let server = FakeOpenAi::start(json!([ok_reply(None, "ok")]));
    let endpoint = endpoint(&server, EndpointQuirks::generic());
    for (effort, expected) in [
        (Some(ReasoningEffort::Medium), Some("medium")),
        (None, None),
        (Some(ReasoningEffort::High), Some("high")),
    ] {
        text_of(&endpoint, effort_request(effort))
            .await
            .expect("ok");
        let last = server
            .requests_to("POST", "/v1/chat/completions")
            .pop()
            .unwrap();
        assert_eq!(
            last["body"].get("reasoning_effort").and_then(Value::as_str),
            expected
        );
    }
    assert_eq!(server.requests_to("POST", "/v1/chat/completions").len(), 3);
    assert!(!endpoint.reasoning_effort_refused());
}

#[tokio::test]
async fn a_refusal_that_is_not_about_the_effort_is_retried_once_and_not_remembered() {
    use nexus_claude::agent::ReasoningEffort;
    // Every request is refused for another reason: the retry fails too, the error is the
    // retry's, and the field is not blamed (the next request still carries it).
    let server = FakeOpenAi::start(json!([
        {"method": "POST", "path": "/v1/chat/completions", "status": 400,
            "body": {"error": {"message": "model `m` is not available", "type": "invalid_request_error"}}},
    ]));
    let endpoint = endpoint(&server, EndpointQuirks::generic());
    let error = text_of(&endpoint, effort_request(Some(ReasoningEffort::Low)))
        .await
        .expect_err("refused twice");
    assert!(
        matches!(error, ProviderError::InvalidRequest { .. }),
        "{error:?}"
    );
    assert_eq!(server.requests_to("POST", "/v1/chat/completions").len(), 2);
    assert!(!endpoint.reasoning_effort_refused());
    // A DeepSeek instance never sends it and never asks twice: one request, no field.
    let server = FakeOpenAi::start(json!([ok_reply(None, "ok")]));
    let deepseek = self::endpoint(&server, EndpointQuirks::deepseek());
    assert!(!deepseek.applies_reasoning_effort());
    text_of(&deepseek, effort_request(Some(ReasoningEffort::High)))
        .await
        .expect("ok");
    let posts = server.requests_to("POST", "/v1/chat/completions");
    assert_eq!(posts.len(), 1);
    assert!(
        posts[0]["body"].get("reasoning_effort").is_none(),
        "{}",
        posts[0]
    );
}
