//! [`OpenAiEndpoint`]: chat/completions over HTTP + SSE for any OpenAI-compatible
//! server (OpenAI, DeepSeek, vLLM, Ollama, llama-server, NIM, ...).
//!
//! Security properties (decision A36, contract §7 and §11):
//!
//! - every request goes through [`EndpointGuard`]; the connection is pinned on the
//!   addresses the guard validated; proxies are never used (a proxy would resolve
//!   the name itself and defeat the pin); redirects are never followed (so the
//!   credential cannot be replayed to another host);
//! - the credential is resolved by [`CredentialResolver::resolve`] for **each**
//!   request, held only for the duration of that request (or of its stream), sent as
//!   a sensitive `Authorization: Bearer` header, and registered with the redactor
//!   (`redact_with`) for every error built from the server's answer;
//! - an error never carries the credential or more than 512 bytes of the body.
//!
//! The HTTP client is cached per validated address set and rebuilt when DNS now
//! answers differently (the guard runs again at every request).

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures::StreamExt;
use reqwest::header::{AUTHORIZATION, HeaderValue, RETRY_AFTER};
use reqwest::redirect::Policy;
use reqwest::{Client, RequestBuilder, Response};
use serde_json::{Value, json};

use super::guard::{CheckedEndpoint, DnsResolver, EndpointGuard};
use super::quirks::EndpointQuirks;
use super::sse::SseDecoder;
use super::wire::{self, PROBE_TOOL, StreamParser};
use super::{
    ChatMessage, CompletionChunk, CompletionRequest, CompletionStream, EffortDispatch,
    EndpointProbe, FinishReason, ImagePart, ModelEndpoint, RefusedEfforts, ToolSpec,
};
use crate::agent::credentials::WipedText;
use crate::agent::{
    ContextWindow, ContextWindowSource, CredentialRef, CredentialResolver, ImageSupportSource,
    ModelInfo, ProviderError, ProviderHealth, Secret, redact_with,
};

/// Largest part of an error body that is read at all.
const ERROR_BODY_READ_LIMIT: usize = 8 * 1024;
/// Largest `/models` answer accepted.
const CATALOG_LIMIT: usize = 4 * 1024 * 1024;

/// The image of the vision probe: a 1×1 transparent PNG (67 bytes).
pub const PROBE_PIXEL_PNG_BASE64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==";

/// The text of the vision probe (a route of a fake may match on it).
pub const PROBE_VISION_PROMPT: &str = "Reply with the single word: ok.";

/// Static description of one endpoint instance. Holds a credential **reference**,
/// never a credential.
#[derive(Debug, Clone)]
pub struct OpenAiEndpointConfig {
    /// Identifier of the instance (also the `instance` given to the resolver).
    pub instance_id: String,
    /// Base URL up to and including the version segment, e.g. `https://api.deepseek.com/v1`.
    pub base_url: String,
    /// Where the API key lives.
    pub credential: CredentialRef,
    /// Dialect flags.
    pub quirks: EndpointQuirks,
    /// Accept private-network and CGNAT addresses (default `false`, see `guard.rs`).
    pub allow_private_network: bool,
    /// TCP/TLS connection timeout.
    pub connect_timeout: Duration,
    /// Wait for the response headers (and for non-streaming answers).
    pub response_timeout: Duration,
    /// Longest silence tolerated inside a stream.
    pub idle_timeout: Duration,
    /// How long a probe result stays valid.
    pub probe_ttl: Duration,
}

impl OpenAiEndpointConfig {
    /// A configuration with no credential, generic quirks and default timeouts.
    pub fn new(instance_id: impl Into<String>, base_url: impl Into<String>) -> Self {
        Self {
            instance_id: instance_id.into(),
            base_url: base_url.into(),
            credential: CredentialRef::None,
            quirks: EndpointQuirks::generic(),
            allow_private_network: false,
            connect_timeout: Duration::from_secs(10),
            response_timeout: Duration::from_secs(120),
            idle_timeout: Duration::from_secs(120),
            probe_ttl: Duration::from_secs(3600),
        }
    }
}

type SharedField = Arc<Mutex<Option<&'static str>>>;

/// The token budgets of the tool-call probe, one per attempt: a first budget wide
/// enough for most reasoning models (DeepSeek, Qwen3, Kimi, GLM, …), doubled once
/// when the first attempt ends before any answer. Worst case, the probe waits for
/// 4096 + 8192 tokens, synchronously, when a session opens on a model never probed.
const PROBE_BUDGETS: [u32; 2] = [4096, 8192];

/// What one tool-call probe attempt saw.
struct ProbeAttempt {
    /// The model called the probe tool.
    called: bool,
    /// The attempt ended before any answer: cut off by `finish=length`, or ended
    /// (`stop`, possibly synthesised by the parser on `[DONE]` without a
    /// `finish_reason`) with no visible text and no tool call. Nothing can be
    /// concluded from it.
    unanswered: bool,
    /// The forced `tool_choice` was accepted (`false` when it was not sent, or the
    /// server refused it and the attempt went on with `auto`).
    forced: bool,
    field: SharedField,
}

/// Locks, taking the data over when a panicking holder poisoned the mutex: these
/// caches hold plain values, a half-finished update is at worst a stale entry,
/// and a panic elsewhere must not take every later request down with it.
pub(crate) fn locked<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

type VisionCache = HashMap<String, (Instant, Option<(bool, ImageSupportSource)>)>;

/// An OpenAI-compatible model endpoint.
pub struct OpenAiEndpoint {
    config: OpenAiEndpointConfig,
    credentials: Arc<dyn CredentialResolver>,
    guard: EndpointGuard,
    client: Mutex<Option<(String, Vec<SocketAddr>, Client)>>,
    probes: Mutex<HashMap<String, (Instant, EndpointProbe)>>,
    /// What is known of each model's vision, with the same TTL as the probes.
    /// The value carries its evidence: `Probed` only for the one-pixel probe,
    /// `Catalog` for the catalogue — never `Configured` (the declaration is read
    /// live, not cached).
    vision: Mutex<VisionCache>,
    /// The server refused a request for its `reasoning_effort` (contract v10): a locked
    /// quirk, learned once for the life of the instance, so that no later turn pays a
    /// refused request for it. Learned the same way as the reasoning field name: from
    /// what the server answered, never configured.
    /// `xhigh` and `max` (v13) are remembered apart, see [`RefusedEfforts`].
    effort_refused: RefusedEfforts,
}

impl std::fmt::Debug for OpenAiEndpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpenAiEndpoint")
            .field("instance_id", &self.config.instance_id)
            .finish_non_exhaustive()
    }
}

impl OpenAiEndpoint {
    /// Creates the endpoint. Nothing is checked or sent yet: the URL is validated by
    /// the guard at the first request (`health()` is the connection test).
    pub fn new(config: OpenAiEndpointConfig, credentials: Arc<dyn CredentialResolver>) -> Self {
        let guard = EndpointGuard::new().allow_private_network(config.allow_private_network);
        Self {
            config,
            credentials,
            guard,
            client: Mutex::new(None),
            probes: Mutex::new(HashMap::new()),
            vision: Mutex::new(HashMap::new()),
            effort_refused: RefusedEfforts::default(),
        }
    }

    /// Uses another DNS resolver for the guard (tests, hosts with their own).
    pub fn with_dns_resolver(mut self, resolver: Arc<dyn DnsResolver>) -> Self {
        self.guard = self.guard.with_resolver(resolver);
        self
    }

    /// The configuration.
    pub fn config(&self) -> &OpenAiEndpointConfig {
        &self.config
    }

    /// Whether the server refused `reasoning_effort` once (contract v10): from then on
    /// the field is dropped from every request of this instance.
    pub fn reasoning_effort_refused(&self) -> bool {
        self.effort_refused.all()
    }

    async fn prepare(&self) -> Result<(CheckedEndpoint, Client), ProviderError> {
        let checked = self.guard.check(&self.config.base_url).await?;
        if let Some((host, addrs, client)) = locked(&self.client).as_ref()
            && *host == checked.host
            && *addrs == checked.addrs
        {
            return Ok((checked, client.clone()));
        }
        let client = pinned_client(&checked, self.config.connect_timeout)?;
        *locked(&self.client) = Some((checked.host.clone(), checked.addrs.clone(), client.clone()));
        Ok((checked, client))
    }

    fn url(checked: &CheckedEndpoint, suffix: &str) -> String {
        let mut url = checked.url.clone();
        url.set_query(None);
        url.set_fragment(None);
        let path = format!("{}/{suffix}", url.path().trim_end_matches('/'));
        url.set_path(&path);
        url.to_string()
    }

    /// Resolves the credential for this request and attaches it, sensitive.
    async fn authorise(
        &self,
        builder: RequestBuilder,
    ) -> Result<(RequestBuilder, Option<Secret>), ProviderError> {
        let secret = self
            .credentials
            .resolve(&self.config.instance_id, &self.config.credential)
            .await?;
        let Some(secret) = secret else {
            return Ok((builder, None));
        };
        // The `Bearer <key>` text is wiped as soon as the header value is built.
        let bearer = WipedText::bearer(&secret);
        let mut value = HeaderValue::from_bytes(bearer.as_bytes())
            .map_err(|_| ProviderError::invalid("credential cannot be sent as an HTTP header"))?;
        value.set_sensitive(true);
        Ok((builder.header(AUTHORIZATION, value), Some(secret)))
    }

    async fn send(
        &self,
        builder: RequestBuilder,
        secret: Option<&Secret>,
    ) -> Result<Response, ProviderError> {
        send_request(builder, secret, self.config.response_timeout).await
    }

    /// Starts a completion. A request that asks a `reasoning_effort` the server refuses
    /// (`InvalidRequest`) is sent ONCE more without it — the turn never fails for a knob
    /// the host only asked for — and when the plain request goes through, or the refusal
    /// names the field, the instance remembers: later requests drop it before sending.
    async fn start(
        &self,
        mut request: CompletionRequest,
    ) -> (Result<CompletionStream, ProviderError>, EffortDispatch) {
        let requested = request.reasoning_effort;
        let asked = self
            .effort_refused
            .filter(requested)
            .filter(|_| !self.config.quirks.no_reasoning_effort);
        request.reasoning_effort = asked;
        let (result, sent) = match self.start_once(request.clone(), None).await {
            Err(ProviderError::InvalidRequest { detail }) if asked.is_some() => {
                tracing::warn!(
                    instance = %self.config.instance_id,
                    reasoning_effort = %asked.unwrap_or(crate::agent::ReasoningEffort::Medium),
                    detail = %detail,
                    "the endpoint refused the request: retried once without `reasoning_effort`"
                );
                request.reasoning_effort = None;
                let retried = self.start_once(request, None).await;
                if retried.is_ok() || names_reasoning_effort(&detail) {
                    self.effort_refused.learn(asked);
                }
                (retried, None)
            },
            other => (other, asked),
        };
        EffortDispatch::observed(requested, sent, result.map(|(stream, _)| stream))
    }

    async fn start_once(
        &self,
        request: CompletionRequest,
        forced_tool: Option<&str>,
    ) -> Result<(CompletionStream, SharedField), ProviderError> {
        let (checked, client) = self.prepare().await?;
        let body = wire::build_request(&request, &self.config.quirks, forced_tool);
        let payload = serde_json::to_vec(&body)
            .map_err(|_| ProviderError::invalid("request is not serialisable"))?;
        let builder = client
            .post(Self::url(&checked, "chat/completions"))
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .header(reqwest::header::ACCEPT, "text/event-stream")
            .body(payload);
        let (builder, secret) = self.authorise(builder).await?;
        let response = self.send(builder, secret.as_ref()).await?;
        Ok(chunk_stream(
            response,
            secret,
            self.config.quirks.clone(),
            self.config.idle_timeout,
        ))
    }

    fn cached_probe(&self, model: &str) -> Option<EndpointProbe> {
        let probes = locked(&self.probes);
        let (at, probe) = probes.get(model)?;
        (at.elapsed() < self.config.probe_ttl).then(|| probe.clone())
    }

    fn cached_vision(&self, model: &str) -> Option<Option<(bool, ImageSupportSource)>> {
        let vision = locked(&self.vision);
        let (at, known) = vision.get(model)?;
        (at.elapsed() < self.config.probe_ttl).then_some(*known)
    }

    /// Whether `model` takes images, and the evidence behind it: the catalogue's
    /// word (`Catalog`), else the one-pixel probe when the instance allows it
    /// (`Probed`), else the instance's declaration (`Configured`). The probe
    /// decides only on what it can read: a completion is vision, a request
    /// refusal that names images is none, and any other failure (another 400,
    /// 401, 429, 5xx, a timeout) leaves the question open rather than answering
    /// it wrong.
    ///
    /// Only what was ESTABLISHED (catalogue or probe) is cached, with the probe
    /// TTL: an open question is asked again next time (a rate limit does not
    /// become an hour of "unknown"), and the declaration is read live.
    async fn vision(
        &self,
        model: &str,
        from_catalogue: Option<bool>,
    ) -> Option<(bool, ImageSupportSource)> {
        if let Some(known) = self.cached_vision(model) {
            return known;
        }
        let mut known = from_catalogue.map(|images| (images, ImageSupportSource::Catalog));
        if known.is_none() && self.config.quirks.vision_probe {
            known = self
                .probe_vision(model)
                .await
                .map(|images| (images, ImageSupportSource::Probed));
        }
        if known.is_some() {
            locked(&self.vision).insert(model.to_string(), (Instant::now(), known));
        }
        known.or_else(|| {
            self.config
                .quirks
                .vision
                .map(|images| (images, ImageSupportSource::Configured))
        })
    }

    async fn probe_vision(&self, model: &str) -> Option<bool> {
        let mut request = CompletionRequest::new(
            model,
            vec![ChatMessage::user_with_images(
                PROBE_VISION_PROMPT,
                vec![ImagePart {
                    media_type: "image/png".into(),
                    data_base64: PROBE_PIXEL_PNG_BASE64.into(),
                }],
            )],
        );
        request.max_tokens = Some(16);
        request.temperature = Some(0.0);
        let (mut stream, _field) = match self.start_once(request, None).await {
            Ok(started) => started,
            Err(error) => return images_refusal(&error).then_some(false),
        };
        while let Some(item) = stream.next().await {
            if let Err(error) = item {
                return images_refusal(&error).then_some(false);
            }
        }
        Some(true)
    }

    /// Runs one tool-call probe attempt with the given token budget. When `force`
    /// is set, a forced `tool_choice` is tried first and retried with `auto` if the
    /// server refuses the forcing (`InvalidRequest`), since reasoning models in
    /// thinking mode refuse the forcing without saying anything about tools (see
    /// `probe` for the policy). The result says whether the forcing was accepted,
    /// so a second attempt does not send a refused forcing again.
    async fn probe_attempt(
        &self,
        model: &str,
        max_tokens: u32,
        force: bool,
    ) -> Result<ProbeAttempt, ProviderError> {
        let no_tools = || ProviderError::ModelNoTools {
            model: model.to_string(),
        };
        let mut request =
            CompletionRequest::new(model, vec![ChatMessage::user("Call the ping tool now.")]);
        request.tools = vec![ToolSpec {
            name: PROBE_TOOL.into(),
            description: "Connectivity check: call it once, with no arguments.".into(),
            parameters: json!({"type": "object", "properties": {}}),
        }];
        request.max_tokens = Some(max_tokens);
        request.temperature = Some(0.0);
        let mut forced = force;
        let started = if force {
            match self.start_once(request.clone(), Some(PROBE_TOOL)).await {
                Err(ProviderError::InvalidRequest { .. }) => {
                    forced = false;
                    self.start_once(request, None).await
                },
                other => other,
            }
        } else {
            self.start_once(request, None).await
        };
        let (mut stream, field) = started.map_err(|error| tools_refusal(error, &no_tools))?;
        let mut called = false;
        let mut answered = false;
        let mut finish: Option<FinishReason> = None;
        while let Some(item) = stream.next().await {
            match item.map_err(|error| tools_refusal(error, &no_tools))? {
                CompletionChunk::ToolCall(call) => {
                    answered = true;
                    called |= call.name == PROBE_TOOL;
                },
                CompletionChunk::Text(text) => answered |= !text.trim().is_empty(),
                CompletionChunk::Finish(reason) => finish = Some(reason),
                _ => {},
            }
        }
        let unanswered = !called
            && (finish == Some(FinishReason::Length)
                || (!answered && finish != Some(FinishReason::ToolCalls)));
        Ok(ProbeAttempt {
            called,
            unanswered,
            forced,
            field,
        })
    }
}

/// The server refused the REQUEST (not the key, not the load) and said why in
/// terms of image SUPPORT: "image_url is only supported by certain models"
/// (OpenAI), "does not support image input" (DeepSeek, OpenRouter), "image input
/// is not supported" (llama-server), "Unknown part type: image_url" (vLLM), "does
/// not have vision capability", "not multimodal", "unsupported modality".
///
/// Naming an image is not enough: "invalid image", "could not decode the image"
/// or "image too small" come from a server that DOES read images (it failed on
/// this one), so they decide nothing, like a refusal that names no image.
fn images_refusal(error: &ProviderError) -> bool {
    let ProviderError::InvalidRequest { detail } = error else {
        return false;
    };
    let squashed: String = detail
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_lowercase())
        .collect();
    let names_images = ["image", "vision", "multimodal", "modality"]
        .iter()
        .any(|word| squashed.contains(word));
    let about_support = [
        "support",
        "notallowed",
        "unknownpart",
        "capabilit",
        "notmultimodal",
        "modality",
        "textonly",
        "onlytext",
    ]
    .iter()
    .any(|word| squashed.contains(word));
    names_images && about_support
}

/// What a catalogue entry says of a model's vision, when it says anything:
/// OpenRouter's `architecture.modality` (`text+image->text`) and
/// `architecture.input_modalities`, a top-level `input_modalities` / `modalities`
/// list, a `capabilities` list (`vision`), or a boolean `supports_vision` /
/// `supports_images` / `vision`. Absent: `None`, nothing is guessed.
fn catalogue_vision(entry: &Value) -> Option<bool> {
    let lists_image = |value: &Value| {
        value.as_array().map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .any(|item| item.eq_ignore_ascii_case("image"))
        })
    };
    let architecture = entry.get("architecture");
    if let Some(modality) = architecture
        .and_then(|a| a.get("modality"))
        .and_then(Value::as_str)
    {
        let input = modality.split("->").next().unwrap_or(modality);
        return Some(
            input
                .split(['+', ',', ' '])
                .any(|part| part.trim().eq_ignore_ascii_case("image")),
        );
    }
    if let Some(found) = architecture
        .and_then(|a| a.get("input_modalities"))
        .or_else(|| entry.get("input_modalities"))
        .or_else(|| entry.get("modalities"))
        .and_then(lists_image)
    {
        return Some(found);
    }
    if let Some(capabilities) = entry.get("capabilities").and_then(Value::as_array) {
        let names: Vec<&str> = capabilities.iter().filter_map(Value::as_str).collect();
        if !names.is_empty() {
            return Some(names.iter().any(|name| name.eq_ignore_ascii_case("vision")));
        }
    }
    ["supports_vision", "supports_images", "vision"]
        .iter()
        .find_map(|key| entry.get(*key).and_then(Value::as_bool))
}

#[async_trait]
impl ModelEndpoint for OpenAiEndpoint {
    fn id(&self) -> &str {
        &self.config.instance_id
    }

    fn applies_reasoning_effort(&self) -> bool {
        !self.config.quirks.no_reasoning_effort
    }

    fn wire_messages(&self, request: &CompletionRequest) -> Option<Vec<Value>> {
        match wire::build_request(request, &self.config.quirks, None) {
            Value::Object(mut body) => match body.remove("messages") {
                Some(Value::Array(messages)) => Some(messages),
                _ => None,
            },
            _ => None,
        }
    }

    async fn health(&self) -> ProviderHealth {
        match self.models().await {
            Ok(models) => {
                let mut health = ProviderHealth::ok(None);
                health.detail = Some(format!("{} model(s) listed", models.len()));
                health
            },
            Err(error) => ProviderHealth::unavailable(error),
        }
    }

    async fn models(&self) -> Result<Vec<ModelInfo>, ProviderError> {
        let (checked, client) = self.prepare().await?;
        let builder = client.get(Self::url(&checked, "models"));
        let (builder, secret) = self.authorise(builder).await?;
        let response = self.send(builder, secret.as_ref()).await?;
        let body = read_body(response, CATALOG_LIMIT, self.config.response_timeout)
            .await
            .map_err(|e| scrub(e, secret.as_ref()))?;
        parse_models(&body)
    }

    async fn complete(
        &self,
        request: CompletionRequest,
    ) -> Result<CompletionStream, ProviderError> {
        self.start(request).await.0
    }

    async fn complete_observed(
        &self,
        request: CompletionRequest,
    ) -> (Result<CompletionStream, ProviderError>, EffortDispatch) {
        self.start(request).await
    }

    async fn probe(&self, model: &str) -> Result<EndpointProbe, ProviderError> {
        if let Some(hit) = self.cached_probe(model) {
            return Ok(hit);
        }
        // A reasoning model thinks before it calls: a budget per attempt
        // (`PROBE_BUDGETS`), the second one larger. A single very large budget would
        // hide the signal; two attempts tell the "no tools" case from the "no budget
        // to answer" one.
        let mut force =
            !self.config.quirks.omit_tool_choice && !self.config.quirks.no_forced_tool_choice;
        let mut field: Option<SharedField> = None;
        for budget in PROBE_BUDGETS {
            let attempt = self.probe_attempt(model, budget, force).await?;
            if attempt.called {
                field = Some(attempt.field);
                break;
            }
            // An attempt that answered (visible text, or a call to another tool)
            // without calling the probe tool is the "no tools" answer: not retried.
            if !attempt.unanswered {
                return Err(ProviderError::ModelNoTools {
                    model: model.to_string(),
                });
            }
            // Unanswered (cut off by `length`, or an empty end): retried with the
            // next budget and the `tool_choice` that the server accepted.
            force = attempt.forced;
        }
        // Every attempt ended without an answer: nothing is known about the
        // model's tools. Not `ModelNoTools` (which the provider records for the life
        // of the process) and not cached: only the sessions that need tools are
        // refused, for this opening, and the next one probes again.
        let Some(field) = field else {
            return Err(ProviderError::protocol(format!(
                "tool-call probe of {model} inconclusive: no answer within {} tokens, {} attempts",
                PROBE_BUDGETS[PROBE_BUDGETS.len() - 1],
                PROBE_BUDGETS.len()
            )));
        };
        // The catalogue is best effort: a failure here does not fail the probe.
        let listed = self
            .models()
            .await
            .ok()
            .and_then(|models| models.into_iter().find(|info| info.id == model));
        let context_window = listed
            .as_ref()
            .and_then(|info| info.context_window)
            .map(|window| window.value);
        let images = self
            .vision(model, listed.and_then(|info| info.supports_images))
            .await;
        let probe = EndpointProbe {
            tools: true,
            parallel_tools: self.config.quirks.explicit_parallel_tool_calls,
            reasoning_field: locked(&field).map(str::to_string),
            context_window,
            images: images.map(|(images, _)| images),
            images_source: images
                .map(|(_, source)| source)
                .unwrap_or(ImageSupportSource::Unknown),
            checked_at_ms: crate::agent::now_ms(),
        };
        locked(&self.probes).insert(model.to_string(), (Instant::now(), probe.clone()));
        Ok(probe)
    }

    async fn probe_images(&self, model: &str) -> Option<(bool, ImageSupportSource)> {
        if let Some(known) = self.cached_vision(model) {
            return known;
        }
        let from_catalogue = self.models().await.ok().and_then(|models| {
            models
                .into_iter()
                .find(|info| info.id == model)
                .and_then(|info| info.supports_images)
        });
        self.vision(model, from_catalogue).await
    }

    fn declared_vision(&self) -> Option<bool> {
        self.config.quirks.vision
    }
}

/// The refusal names `reasoning_effort` (`reasoning_effort`, `reasoningEffort`,
/// "reasoning effort"): the field was the cause, whatever the retry says.
fn names_reasoning_effort(detail: &str) -> bool {
    let squashed: String = detail
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_lowercase())
        .collect();
    squashed.contains("reasoningeffort")
}

/// The refusal is about a PARAMETER that concerns tools, not about tools, however it
/// is spelled: `tool_choice`, `toolChoice` (Bedrock), "tool choice", and
/// `parallel_tool_calls` (sent by the nim and llama_server presets; OpenAI answers
/// "Unsupported parameter: 'parallel_tool_calls' is not supported with this model").
fn names_a_tool_parameter(detail: &str) -> bool {
    let squashed: String = detail
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_lowercase())
        .collect();
    squashed.contains("toolchoice") || squashed.contains("paralleltoolcalls")
}

/// A 400 that says the model has no tool support is `ModelNoTools` for the probe.
/// One that only refuses a tool parameter (`tool_choice`, `parallel_tool_calls`) is
/// not: the model was never asked.
fn tools_refusal(error: ProviderError, no_tools: &dyn Fn() -> ProviderError) -> ProviderError {
    if let ProviderError::InvalidRequest { detail } = &error {
        let lower = detail.to_ascii_lowercase();
        if lower.contains("tool")
            && !names_a_tool_parameter(&lower)
            && (lower.contains("support") || lower.contains("not allowed"))
        {
            return no_tools();
        }
    }
    error
}

/// The HTTP client of one validated address set (A36): no redirect, no proxy, and —
/// unless the URL is an IP literal — connected to the addresses the guard validated,
/// which closes the DNS-rebinding window.
pub(crate) fn pinned_client(
    checked: &CheckedEndpoint,
    connect_timeout: Duration,
) -> Result<Client, ProviderError> {
    let mut builder = Client::builder()
        .redirect(Policy::none())
        .no_proxy()
        .connect_timeout(connect_timeout)
        .user_agent(concat!("nexus-claude/", env!("CARGO_PKG_VERSION")));
    if !checked.ip_literal {
        builder = builder.resolve_to_addrs(&checked.host, &checked.addrs);
    }
    builder
        .build()
        .map_err(|_| ProviderError::unreachable("HTTP client could not be built"))
}

/// Sends a request and waits for its headers within `limit`. A failed status becomes
/// a [`ProviderError`] ([`classify_http`]), its body masked with `secret`.
pub(crate) async fn send_request(
    builder: RequestBuilder,
    secret: Option<&Secret>,
    limit: Duration,
) -> Result<Response, ProviderError> {
    let response = match tokio::time::timeout(limit, builder.send()).await {
        Err(_) => return Err(timeout_error(limit)),
        Ok(Err(error)) => return Err(map_reqwest(error, secret, limit)),
        Ok(Ok(response)) => response,
    };
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }
    let retry_after = response
        .headers()
        .get(RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let resets_at_ms = rate_limit_resets_at_ms(response.headers(), now_ms());
    let body = read_body(response, ERROR_BODY_READ_LIMIT, limit)
        .await
        .unwrap_or_default();
    let mut error = classify_http(
        status.as_u16(),
        retry_after.as_deref(),
        &String::from_utf8_lossy(&body),
        secret,
    );
    // A 429 says when the limit lifts: `Retry-After`, else the `x-ratelimit-reset-*` headers.
    if let ProviderError::RateLimited {
        resets_at_ms: slot, ..
    } = &mut error
    {
        *slot = resets_at_ms;
    }
    Err(error)
}

/// Epoch milliseconds now.
pub(crate) fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// A reset delay as the `x-ratelimit-reset-*` headers write it: `1s`, `20ms`, `6m0s`, `1h2m3.5s`,
/// or plain seconds (`30`, `1.5`). `None` for anything else.
pub(crate) fn parse_reset_duration_ms(value: &str) -> Option<u64> {
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    if let Ok(seconds) = value.parse::<f64>() {
        return (seconds.is_finite() && seconds >= 0.0).then_some((seconds * 1000.0) as u64);
    }
    let mut total = 0.0_f64;
    let mut rest = value;
    while !rest.is_empty() {
        let end = rest
            .find(|c: char| !(c.is_ascii_digit() || c == '.'))
            .filter(|&e| e > 0)?;
        let number: f64 = rest[..end].parse().ok()?;
        rest = &rest[end..];
        let (factor, len) = if rest.starts_with("ms") {
            (1.0, 2)
        } else if rest.starts_with('h') {
            (3_600_000.0, 1)
        } else if rest.starts_with('m') {
            (60_000.0, 1)
        } else if rest.starts_with('s') {
            (1000.0, 1)
        } else {
            return None;
        };
        total += number * factor;
        rest = &rest[len..];
    }
    Some(total as u64)
}

/// When a rate-limited answer lifts the limit, from its headers (`now_ms` is the clock): the later
/// of the `x-ratelimit-reset-requests` / `-tokens` windows that are used up (`remaining` is 0, or
/// not stated), else `Retry-After`.
pub(crate) fn rate_limit_resets_at_ms(
    headers: &reqwest::header::HeaderMap,
    now_ms: u64,
) -> Option<u64> {
    let text = |name: &str| headers.get(name).and_then(|v| v.to_str().ok());
    let from_windows = ["requests", "tokens"]
        .iter()
        .filter(|kind| {
            text(&format!("x-ratelimit-remaining-{kind}"))
                .is_none_or(|remaining| remaining.trim() == "0")
        })
        .filter_map(|kind| text(&format!("x-ratelimit-reset-{kind}")))
        .filter_map(parse_reset_duration_ms)
        .max();
    from_windows
        .or_else(|| text("retry-after").and_then(parse_retry_after))
        .map(|delay| now_ms + delay)
}

pub(crate) fn timeout_error(after: Duration) -> ProviderError {
    ProviderError::Timeout {
        after_ms: after.as_millis() as u64,
    }
}

pub(crate) fn map_reqwest(
    error: reqwest::Error,
    secret: Option<&Secret>,
    limit: Duration,
) -> ProviderError {
    if error.is_timeout() {
        return timeout_error(limit);
    }
    let connect = error.is_connect();
    let text = error.without_url().to_string();
    let detail = match secret {
        Some(secret) => redact_with(&text, &[secret]),
        None => redact_with(&text, &[]),
    };
    if connect {
        return ProviderError::EndpointUnreachable {
            detail: format!("connection failed: {detail}"),
        };
    }
    ProviderError::EndpointUnreachable { detail }
}

/// Re-masks the free-text part of an error with the request's secret.
pub(crate) fn scrub(error: ProviderError, secret: Option<&Secret>) -> ProviderError {
    let secrets: Vec<&Secret> = secret.into_iter().collect();
    let mask = |detail: String| redact_with(&detail, &secrets);
    match error {
        ProviderError::Protocol { detail } => ProviderError::Protocol {
            detail: mask(detail),
        },
        ProviderError::EndpointUnreachable { detail } => ProviderError::EndpointUnreachable {
            detail: mask(detail),
        },
        ProviderError::InvalidRequest { detail } => ProviderError::InvalidRequest {
            detail: mask(detail),
        },
        other => other,
    }
}

pub(crate) async fn read_body(
    mut response: Response,
    limit: usize,
    per_chunk: Duration,
) -> Result<Vec<u8>, ProviderError> {
    let mut body = Vec::new();
    loop {
        match tokio::time::timeout(per_chunk, response.chunk()).await {
            Err(_) => return Err(timeout_error(per_chunk)),
            Ok(Err(error)) => return Err(map_reqwest(error, None, per_chunk)),
            Ok(Ok(None)) => return Ok(body),
            Ok(Ok(Some(chunk))) => {
                body.extend_from_slice(&chunk);
                if body.len() > limit {
                    body.truncate(limit);
                    return Ok(body);
                }
            },
        }
    }
}

/// Seconds (integer or decimal) of a `Retry-After` header, in milliseconds. The
/// HTTP-date form is not interpreted (`None`).
fn parse_retry_after(value: &str) -> Option<u64> {
    let seconds: f64 = value.trim().parse().ok()?;
    (seconds.is_finite() && seconds >= 0.0).then_some((seconds * 1000.0) as u64)
}

/// Maps a failed HTTP answer to a [`ProviderError`]. The body is masked (with the
/// request's secret registered, then the generic rules) before being truncated to 512 bytes.
pub(crate) fn classify_http(
    status: u16,
    retry_after: Option<&str>,
    body: &str,
    secret: Option<&Secret>,
) -> ProviderError {
    let secrets: Vec<&Secret> = secret.into_iter().collect();
    let detail = || redact_with(&format!("HTTP {status}: {}", body.trim()), &secrets);
    match status {
        300..=399 => ProviderError::Protocol {
            detail: format!("redirect (HTTP {status}) refused: the endpoint must answer directly"),
        },
        401 | 403 => ProviderError::Unauthorized,
        429 => ProviderError::RateLimited {
            retry_after_ms: retry_after.and_then(parse_retry_after),
            resets_at_ms: None,
        },
        503 | 529 => ProviderError::Overloaded,
        404 => ProviderError::InvalidRequest {
            detail: format!("HTTP 404: model or endpoint not found ({})", detail()),
        },
        400 | 413 | 422 => match wire::classify_message(body) {
            Some(classified) => classified,
            None => ProviderError::InvalidRequest { detail: detail() },
        },
        500..=599 => match wire::classify_message(body) {
            Some(ProviderError::Overloaded) => ProviderError::Overloaded,
            _ => ProviderError::EndpointUnreachable { detail: detail() },
        },
        _ => ProviderError::InvalidRequest { detail: detail() },
    }
}

fn parse_models(body: &[u8]) -> Result<Vec<ModelInfo>, ProviderError> {
    let value: Value = serde_json::from_slice(body)
        .map_err(|_| ProviderError::protocol("the model catalogue is not valid JSON"))?;
    let entries = value
        .get("data")
        .or_else(|| value.get("models"))
        .and_then(Value::as_array)
        .ok_or_else(|| ProviderError::protocol("the model catalogue has no `data` list"))?;
    let mut models = Vec::new();
    for entry in entries {
        let Some(id) = entry
            .get("id")
            .or_else(|| entry.get("name"))
            .and_then(Value::as_str)
        else {
            continue;
        };
        let mut info = ModelInfo::new(id);
        let window = [
            "context_length",
            "max_model_len",
            "context_window",
            "max_context_length",
        ]
        .iter()
        .find_map(|key| entry.get(*key).and_then(Value::as_u64))
        .or_else(|| {
            entry
                .get("meta")
                .and_then(|meta| meta.get("n_ctx_train"))
                .and_then(Value::as_u64)
        });
        info.context_window = window.map(|value| ContextWindow {
            value,
            source: ContextWindowSource::Catalog,
        });
        info.supports_images = catalogue_vision(entry);
        models.push(info);
    }
    Ok(models)
}

/// Turns a successful response into a stream of chunks. The secret lives as long as
/// the stream (to mask mid-stream errors) and is dropped (zeroed) with it.
fn chunk_stream(
    mut response: Response,
    secret: Option<Secret>,
    quirks: EndpointQuirks,
    idle: Duration,
) -> (CompletionStream, SharedField) {
    let field: SharedField = Arc::new(Mutex::new(None));
    let shared = Arc::clone(&field);
    let stream = async_stream::stream! {
        let mut decoder = SseDecoder::new();
        let mut parser = StreamParser::new(quirks);
        let mut finished = false;
        'read: loop {
            let bytes = match tokio::time::timeout(idle, response.chunk()).await {
                Err(_) => { yield Err(timeout_error(idle)); return; }
                Ok(Err(error)) => { yield Err(map_reqwest(error, secret.as_ref(), idle)); return; }
                Ok(Ok(bytes)) => bytes,
            };
            let events = match &bytes {
                Some(bytes) => decoder.push(bytes),
                None => Ok(decoder.finish().into_iter().collect()),
            };
            let events = match events {
                Ok(events) => events,
                Err(error) => { yield Err(scrub(error, secret.as_ref())); return; }
            };
            for event in events {
                match parser.feed(&event.data) {
                    Ok(chunks) => {
                        *locked(&shared) = parser.reasoning_field_seen;
                        for chunk in chunks { yield Ok(chunk); }
                    }
                    Err(error) => { yield Err(scrub(error, secret.as_ref())); return; }
                }
                if event.is_done() { finished = true; break 'read; }
            }
            if bytes.is_none() { break; }
        }
        let _ = finished;
        match parser.end() {
            Ok(chunks) => { for chunk in chunks { yield Ok(chunk); } }
            Err(error) => yield Err(scrub(error, secret.as_ref())),
        }
    };
    (Box::pin(stream), field)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn poison<T: Send>(mutex: &Mutex<T>) {
        std::thread::scope(|scope| {
            let _ = scope
                .spawn(|| {
                    let _guard = mutex.lock().unwrap();
                    panic!("poisoning the mutex on purpose");
                })
                .join();
        });
        assert!(mutex.is_poisoned());
    }

    #[tokio::test]
    async fn a_poisoned_cache_does_not_take_the_endpoint_down() {
        let mut config = OpenAiEndpointConfig::new("poisoned", "http://127.0.0.1:9/v1");
        config.allow_private_network = true;
        let endpoint = OpenAiEndpoint::new(config, Arc::new(crate::agent::EnvCredentialResolver));
        poison(&endpoint.client);
        poison(&endpoint.probes);
        poison(&endpoint.vision);
        // Reading and filling the caches goes on, on the data the panic left.
        assert!(endpoint.cached_probe("m").is_none());
        assert!(endpoint.cached_vision("m").is_none());
        let (_checked, _client) = endpoint.prepare().await.expect("prepare after poison");
        let (_checked, _client) = endpoint.prepare().await.expect("the cache is reused");
        let field: SharedField = Arc::new(Mutex::new(None));
        poison(&field);
        assert_eq!(locked(&field).map(str::to_string), None);
    }

    #[test]
    fn reset_durations_are_read_in_every_form_openai_writes_them() {
        assert_eq!(parse_reset_duration_ms("1s"), Some(1000));
        assert_eq!(parse_reset_duration_ms("20ms"), Some(20));
        assert_eq!(parse_reset_duration_ms("6m0s"), Some(360_000));
        assert_eq!(parse_reset_duration_ms("1h2m3.5s"), Some(3_723_500));
        assert_eq!(parse_reset_duration_ms("30"), Some(30_000));
        assert_eq!(parse_reset_duration_ms("soon"), None);
        assert_eq!(parse_reset_duration_ms(""), None);
    }

    #[test]
    fn a_429_is_dated_by_the_used_up_window_else_by_retry_after() {
        use reqwest::header::{HeaderMap, HeaderValue};
        let headers = |pairs: &[(&str, &str)]| {
            let mut map = HeaderMap::new();
            for (name, value) in pairs {
                map.insert(
                    reqwest::header::HeaderName::from_bytes(name.as_bytes()).unwrap(),
                    HeaderValue::from_str(value).unwrap(),
                );
            }
            map
        };
        // Requests are used up (resets in 6m), tokens are not: only the first counts.
        let map = headers(&[
            ("x-ratelimit-remaining-requests", "0"),
            ("x-ratelimit-reset-requests", "6m0s"),
            ("x-ratelimit-remaining-tokens", "5000"),
            ("x-ratelimit-reset-tokens", "1s"),
            ("retry-after", "2"),
        ]);
        assert_eq!(rate_limit_resets_at_ms(&map, 1_000), Some(361_000));
        // No x-ratelimit-*: Retry-After is relative to the clock.
        assert_eq!(
            rate_limit_resets_at_ms(&headers(&[("retry-after", "7")]), 1_000),
            Some(8_000)
        );
        assert_eq!(rate_limit_resets_at_ms(&headers(&[]), 1_000), None);
    }

    #[test]
    fn http_statuses_are_classified() {
        assert_eq!(
            classify_http(401, None, "", None),
            ProviderError::Unauthorized
        );
        assert_eq!(
            classify_http(403, None, "", None),
            ProviderError::Unauthorized
        );
        assert_eq!(
            classify_http(429, Some("7"), "", None),
            ProviderError::RateLimited {
                retry_after_ms: Some(7000),
                resets_at_ms: None,
            }
        );
        assert_eq!(
            classify_http(429, Some("1.5"), "", None),
            ProviderError::RateLimited {
                retry_after_ms: Some(1500),
                resets_at_ms: None,
            }
        );
        assert_eq!(
            classify_http(429, Some("Wed, 21 Oct 2026 07:28:00 GMT"), "", None),
            ProviderError::RateLimited {
                retry_after_ms: None,
                resets_at_ms: None,
            }
        );
        assert_eq!(
            classify_http(503, None, "", None),
            ProviderError::Overloaded
        );
        assert_eq!(
            classify_http(529, None, "", None),
            ProviderError::Overloaded
        );
        assert_eq!(
            classify_http(500, None, "model is overloaded", None),
            ProviderError::Overloaded
        );
        assert!(matches!(
            classify_http(502, None, "bad gateway", None),
            ProviderError::EndpointUnreachable { .. }
        ));
        assert!(matches!(
            classify_http(
                400,
                None,
                r#"{"error":{"code":"context_length_exceeded"}}"#,
                None
            ),
            ProviderError::ContextTooSmall { .. }
        ));
        assert!(matches!(
            classify_http(404, None, "no such model", None),
            ProviderError::InvalidRequest { .. }
        ));
        assert!(matches!(
            classify_http(302, None, "", None),
            ProviderError::Protocol { .. }
        ));
        assert!(matches!(
            classify_http(418, None, "teapot", None),
            ProviderError::InvalidRequest { .. }
        ));
    }

    #[test]
    fn error_bodies_are_masked_then_truncated() {
        let secret = Secret::new("zz-registered-secret-value");
        let body = format!("bad key zz-registered-secret-value {}", "x".repeat(2000));
        let error = classify_http(400, None, &body, Some(&secret));
        let ProviderError::InvalidRequest { detail } = error else {
            panic!()
        };
        assert!(!detail.contains("zz-registered-secret-value"));
        assert!(detail.len() <= 512 + '…'.len_utf8());
        assert!(detail.starts_with("HTTP 400"));
    }

    #[test]
    fn a_secret_split_by_truncation_cannot_leak() {
        // The secret straddles the 512-byte mark: masking happens before truncation.
        let secret = Secret::new("tok_ABCDEFGHIJKLMNOP");
        let body = format!("{}tok_ABCDEFGHIJKLMNOP tail", "a".repeat(500));
        let ProviderError::InvalidRequest { detail } =
            classify_http(400, None, &body, Some(&secret))
        else {
            panic!()
        };
        assert!(!detail.contains("tok_ABC"), "{detail}");
    }

    #[test]
    fn catalogue_parsing_reads_context_windows() {
        let body = br#"{"data":[{"id":"a","max_model_len":8192},{"id":"b","meta":{"n_ctx_train":4096}},{"id":"c"},{"nope":1}]}"#;
        let models = parse_models(body).unwrap();
        assert_eq!(models.len(), 3);
        assert_eq!(models[0].context_window.unwrap().value, 8192);
        assert_eq!(models[1].context_window.unwrap().value, 4096);
        assert_eq!(models[2].context_window, None);
        assert!(parse_models(b"[]").is_err());
        assert!(parse_models(b"not json").is_err());
    }

    #[test]
    fn catalogue_parsing_reads_vision_only_where_it_is_stated() {
        let body = br#"{"data":[
            {"id":"openrouter-vl","architecture":{"modality":"text+image->text"}},
            {"id":"openrouter-text","architecture":{"modality":"text->text"}},
            {"id":"openrouter-new","architecture":{"input_modalities":["text","image"],"output_modalities":["text"]}},
            {"id":"modalities","modalities":["text"]},
            {"id":"caps-vision","capabilities":["completion","vision"]},
            {"id":"caps-none","capabilities":["completion","tools"]},
            {"id":"bool-yes","supports_vision":true},
            {"id":"bool-no","supports_images":false},
            {"id":"silent","max_model_len":8192}
        ]}"#;
        let models = parse_models(body).unwrap();
        let vision: Vec<(&str, Option<bool>)> = models
            .iter()
            .map(|info| (info.id.as_str(), info.supports_images))
            .collect();
        assert_eq!(
            vision,
            vec![
                ("openrouter-vl", Some(true)),
                ("openrouter-text", Some(false)),
                ("openrouter-new", Some(true)),
                ("modalities", Some(false)),
                ("caps-vision", Some(true)),
                ("caps-none", Some(false)),
                ("bool-yes", Some(true)),
                ("bool-no", Some(false)),
                ("silent", None),
            ]
        );
    }

    #[test]
    fn only_a_request_refusal_naming_images_counts_as_no_vision() {
        let refusal = |detail: &str| ProviderError::InvalidRequest {
            detail: detail.to_owned(),
        };
        for wording in [
            "Invalid content type. image_url is only supported by certain models.",
            "This model does not support image input",
            "No endpoints found that support image input",
            "image input is not supported - hint: you may need to provide the mmproj",
            "Unknown part type: image_url",
            "Model does not have vision capability",
            "unsupported modality",
            "The model is not multimodal",
        ] {
            assert!(images_refusal(&refusal(wording)), "{wording}");
        }
        // A 400 about something else decides nothing, and neither does any
        // failure that is not a refusal of the request.
        assert!(!images_refusal(&refusal(
            "Unsupported parameter: 'temperature' is not supported with this model"
        )));
        // A server that failed on THIS image reads images: nothing is decided.
        for wording in [
            "Invalid image: could not decode the payload",
            "image too small: height:1 or width:1 must be larger than factor:28",
            "Image exceeds the 20 MB limit",
        ] {
            assert!(!images_refusal(&refusal(wording)), "{wording}");
        }
        assert!(!images_refusal(&ProviderError::Unauthorized));
        assert!(!images_refusal(&ProviderError::RateLimited {
            retry_after_ms: None,
            resets_at_ms: None,
        }));
        assert!(!images_refusal(&ProviderError::Overloaded));
        assert!(!images_refusal(&ProviderError::protocol(
            "the model does not support image input"
        )));
        assert!(!images_refusal(&ProviderError::Timeout { after_ms: 1 }));
    }

    #[test]
    fn the_probe_pixel_is_a_png() {
        // Decoded by hand (no base64 crate): the eight-byte PNG signature.
        let alphabet = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let digits: Vec<u32> = PROBE_PIXEL_PNG_BASE64
            .chars()
            .take(12)
            .map(|c| alphabet.find(c).unwrap() as u32)
            .collect();
        let mut bytes = Vec::new();
        for group in digits.chunks(4) {
            let word = (group[0] << 18) | (group[1] << 12) | (group[2] << 6) | group[3];
            bytes.extend([(word >> 16) as u8, (word >> 8) as u8, word as u8]);
        }
        assert_eq!(&bytes[..8], b"\x89PNG\r\n\x1a\n");
        assert_eq!(PROBE_PIXEL_PNG_BASE64.len() % 4, 0);
    }

    #[test]
    fn urls_are_joined_without_double_slashes_or_query() {
        let checked = CheckedEndpoint {
            url: reqwest::Url::parse("http://127.0.0.1:9/v1/?x=1#f").unwrap(),
            host: "127.0.0.1".into(),
            port: 9,
            addrs: vec!["127.0.0.1:9".parse().unwrap()],
            ip_literal: true,
        };
        assert_eq!(
            OpenAiEndpoint::url(&checked, "chat/completions"),
            "http://127.0.0.1:9/v1/chat/completions"
        );
    }
}
