//! Model endpoints (contract §12, decision A2): a bare model behind an HTTP API,
//! as opposed to an [`AgentProvider`](crate::agent::AgentProvider) that runs a whole
//! agent. `ModelEndpoint` is a distinct trait: the native harness composes an
//! `AgentProvider` on top of one.
//!
//! The wire-neutral types, [`quirks`] and [`pricing`] are always compiled (the
//! provider registry holds them in its instance configuration); the HTTP client
//! side (`guard`, `sse`, `wire`, `openai`, `anthropic_wire`, `anthropic`) needs the `provider-native` cargo
//! feature (it pulls `reqwest`).
//!
//! | File | Role |
//! |---|---|
//! | `mod.rs` | the trait and the wire-neutral types |
//! | `quirks.rs` | per-instance dialect flags and presets (A39) |
//! | `pricing.rs` | the single price table (A1, A21) |
//! | `sse.rs` | incremental SSE decoder |
//! | `guard.rs` | endpoint guard: https, internal ranges, DNS pinning (A36) |
//! | `wire.rs` | request JSON and stream-to-chunks assembly (pure) |
//! | `openai.rs` | [`OpenAiEndpoint`]: chat/completions over HTTP + SSE, probe (A30) |
//! | `anthropic_wire.rs` | Anthropic Messages request JSON (the three cache points) and stream assembly (pure) |
//! | `anthropic.rs` | [`AnthropicEndpoint`]: the Messages API over HTTP + SSE (CTX5) |

use std::pin::Pin;

use async_trait::async_trait;
use futures::Stream;
use serde::{Deserialize, Serialize};

use crate::agent::{
    ImageSupportSource, ModelInfo, ProviderError, ProviderHealth, ReasoningEffort, Usage,
};

#[cfg(feature = "provider-native")]
pub mod anthropic;
#[cfg(feature = "provider-native")]
pub(crate) mod anthropic_wire;
#[cfg(feature = "provider-native")]
pub mod guard;
#[cfg(feature = "provider-native")]
pub mod openai;
pub mod pricing;
pub mod quirks;
#[cfg(feature = "provider-native")]
pub mod sse;
#[cfg(feature = "provider-native")]
pub(crate) mod wire;

#[cfg(feature = "provider-native")]
pub use anthropic::{AnthropicAuth, AnthropicEndpoint, AnthropicEndpointConfig};
#[cfg(feature = "provider-native")]
pub use guard::{
    CheckedEndpoint, DnsResolver, EndpointGuard, IpClass, SystemResolver, classify_ip,
};
#[cfg(feature = "provider-native")]
pub use openai::{OpenAiEndpoint, OpenAiEndpointConfig};
pub use pricing::PriceTable;
pub use quirks::{EndpointQuirks, ReasoningField};
#[cfg(feature = "provider-native")]
pub use sse::{SseDecoder, SseEvent};

/// Stream of chunks of one completion. Errors end the stream.
pub type CompletionStream =
    Pin<Box<dyn Stream<Item = Result<CompletionChunk, ProviderError>> + Send>>;

/// Author of a [`ChatMessage`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum Role {
    /// Instructions.
    System,
    /// The human.
    User,
    /// The model.
    Assistant,
    /// A tool result.
    Tool,
}

impl Role {
    /// The role name used on the OpenAI wire.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::User => "user",
            Self::Assistant => "assistant",
            Self::Tool => "tool",
        }
    }
}

/// A tool call, whole: `arguments` is the complete JSON text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCallChunk {
    /// Call identifier, echoed in the tool message that answers it.
    pub id: String,
    /// Tool name.
    pub name: String,
    /// Arguments as one complete JSON document, in a string.
    pub arguments: String,
}

/// An image attached to a message (user messages): sent as an `image_url` part
/// carrying a `data:` URL, kept in the transcript as is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImagePart {
    /// MIME type (`image/png`, `image/jpeg`…).
    pub media_type: String,
    /// Base64 payload, without a `data:` prefix.
    pub data_base64: String,
}

impl ImagePart {
    /// The `data:` URL of the image, as the OpenAI wire takes it.
    pub fn data_url(&self) -> String {
        format!("data:{};base64,{}", self.media_type, self.data_base64)
    }
}

/// What stands for an image sent to a model that has no vision (a history
/// written on another model, after `set_model`).
pub const IMAGE_OMITTED: &str = "[image omitted: the active model has no vision]";

/// One message of the transcript sent to the model.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatMessage {
    /// Author.
    pub role: Role,
    /// Text, when the message has some.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    /// Images of the message, after its text (user messages). On the wire the
    /// message becomes a list of parts; in the transcript they stay whole.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<ImagePart>,
    /// Reasoning the model produced for this message (assistant messages only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<String>,
    /// Tool calls requested by this assistant message.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ToolCallChunk>,
    /// For a `tool` message: the call it answers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    /// An assistant message as the endpoint's own wire returned it, for an endpoint
    /// that must be sent it back verbatim (Anthropic: the thinking blocks with their
    /// signature, in their order). Read only by the endpoint of that protocol; the
    /// other fields stay the message for everything else.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wire_echo: Option<WireEcho>,
}

/// The content of an assistant message in an endpoint's own wire form (see
/// [`ChatMessage::wire_echo`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireEcho {
    /// The protocol it is written in (`anthropic_messages`).
    pub protocol: String,
    /// The content blocks, as the endpoint returned them.
    pub content: serde_json::Value,
}

/// Block types of an Anthropic echo that carry the model's reasoning.
const ECHOED_REASONING: [&str; 2] = ["thinking", "redacted_thinking"];

impl WireEcho {
    /// Whether the echo holds a reasoning block (`thinking`, `redacted_thinking`).
    pub fn has_reasoning(&self) -> bool {
        self.content.as_array().is_some_and(|blocks| {
            blocks.iter().any(|block| {
                block
                    .get("type")
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|kind| ECHOED_REASONING.contains(&kind))
            })
        })
    }

    /// The echo without its reasoning blocks.
    pub fn without_reasoning(&self) -> Self {
        let mut echo = self.clone();
        if let Some(blocks) = echo.content.as_array_mut() {
            blocks.retain(|block| {
                !block
                    .get("type")
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|kind| ECHOED_REASONING.contains(&kind))
            });
        }
        echo
    }
}

/// Drops the echoed reasoning blocks of every message (their text and the rest of
/// the echo stay). For a history that was just rewritten — a tool result stubbed, a
/// summary — under messages that echo reasoning: an Anthropic thinking block is valid
/// only while everything before it is unchanged, and replaying one after such an edit
/// is refused. Returns how many messages lost a block.
pub fn forget_echoed_reasoning(messages: &mut [ChatMessage]) -> usize {
    let mut changed = 0;
    for message in messages {
        if let Some(echo) = &message.wire_echo
            && echo.has_reasoning()
        {
            message.wire_echo = Some(echo.without_reasoning());
            changed += 1;
        }
    }
    changed
}

impl ChatMessage {
    fn with(role: Role, content: Option<String>) -> Self {
        Self {
            role,
            content,
            images: Vec::new(),
            reasoning: None,
            tool_calls: Vec::new(),
            tool_call_id: None,
            wire_echo: None,
        }
    }

    /// A system message.
    pub fn system(content: impl Into<String>) -> Self {
        Self::with(Role::System, Some(content.into()))
    }

    /// A user message.
    pub fn user(content: impl Into<String>) -> Self {
        Self::with(Role::User, Some(content.into()))
    }

    /// A user message with images after its text.
    pub fn user_with_images(content: impl Into<String>, images: Vec<ImagePart>) -> Self {
        let mut message = Self::with(Role::User, Some(content.into()));
        message.images = images;
        message
    }

    /// The message for a model without vision: each image replaced by
    /// [`IMAGE_OMITTED`] after the text. Said, never dropped in silence.
    pub fn images_as_text(&self) -> Self {
        let mut message = self.clone();
        if message.images.is_empty() {
            return message;
        }
        let mut text = message.content.take().unwrap_or_default();
        for image in std::mem::take(&mut message.images) {
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(&format!("{IMAGE_OMITTED} ({})", image.media_type));
        }
        message.content = Some(text);
        message
    }

    /// An assistant text message.
    pub fn assistant(content: impl Into<String>) -> Self {
        Self::with(Role::Assistant, Some(content.into()))
    }

    /// An assistant message that only requests tool calls.
    pub fn assistant_tool_calls(tool_calls: Vec<ToolCallChunk>) -> Self {
        let mut message = Self::with(Role::Assistant, None);
        message.tool_calls = tool_calls;
        message
    }

    /// A tool result answering `tool_call_id`.
    pub fn tool(tool_call_id: impl Into<String>, content: impl Into<String>) -> Self {
        let mut message = Self::with(Role::Tool, Some(content.into()));
        message.tool_call_id = Some(tool_call_id.into());
        message
    }

    /// Attaches the reasoning produced with this message.
    pub fn with_reasoning(mut self, reasoning: impl Into<String>) -> Self {
        self.reasoning = Some(reasoning.into());
        self
    }
}

/// A tool the model may call.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolSpec {
    /// Tool name.
    pub name: String,
    /// What the tool does, for the model.
    #[serde(default)]
    pub description: String,
    /// JSON Schema of the arguments.
    pub parameters: serde_json::Value,
}

/// A completion request.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompletionRequest {
    /// Model identifier.
    pub model: String,
    /// The transcript.
    pub messages: Vec<ChatMessage>,
    /// Tools offered; empty means none.
    #[serde(default)]
    pub tools: Vec<ToolSpec>,
    /// Output token limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u32>,
    /// Sampling temperature.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f32>,
    /// Whether several tool calls may come in one turn; `None` leaves it to the
    /// instance quirks (and then to the server).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parallel_tool_calls: Option<bool>,
    /// How hard the model should think on this request (contract v10), when the turn
    /// asked; `None` sends what the instance is configured to send, as always. Each
    /// endpoint writes it in its own dialect (see [`ModelEndpoint::applies_reasoning_effort`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<ReasoningEffort>,
    /// Ask for a stream. `complete` always streams on the wire; `false` is
    /// reserved and currently treated like `true`.
    #[serde(default = "default_true")]
    pub stream: bool,
}

fn default_true() -> bool {
    true
}

impl CompletionRequest {
    /// A streaming request without tools.
    pub fn new(model: impl Into<String>, messages: Vec<ChatMessage>) -> Self {
        Self {
            model: model.into(),
            messages,
            tools: Vec::new(),
            max_tokens: None,
            temperature: None,
            parallel_tool_calls: None,
            reasoning_effort: None,
            stream: true,
        }
    }
}

/// Why a completion ended.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum FinishReason {
    /// The model finished its answer.
    Stop,
    /// The output limit was reached.
    Length,
    /// The model asks for tool calls.
    ToolCalls,
    /// The server filtered the answer.
    ContentFilter,
    /// Any other server-specific reason.
    Other(String),
}

/// One piece of a completion. Whole tool calls and fragmented ones both come out
/// as a single [`CompletionChunk::ToolCall`] (A39).
///
/// Order: texts and reasoning as they come, then the tool calls, then
/// `Usage` when the server reports it, and `Finish` last.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
#[non_exhaustive]
pub enum CompletionChunk {
    /// A piece of the answer.
    Text(String),
    /// A piece of reasoning.
    Reasoning(String),
    /// A complete tool call.
    ToolCall(ToolCallChunk),
    /// Token usage of the whole completion.
    Usage(Usage),
    /// The whole assistant message in the endpoint's wire form, to be kept in the
    /// transcript and sent back verbatim ([`ChatMessage::wire_echo`]). Before `Usage`.
    Echo(WireEcho),
    /// End of the completion.
    Finish(FinishReason),
}

/// Result of the tool-call probe (A30), cached per (instance, model).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EndpointProbe {
    /// The model answered the probe with a tool call.
    pub tools: bool,
    /// Whether parallel tool calls are known to work (`None`: not verified; the
    /// instance's declared quirk is reported).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parallel_tools: Option<bool>,
    /// Name of the reasoning field the endpoint uses, when it emitted reasoning.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_field: Option<String>,
    /// Context window the endpoint's catalogue reports.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
    /// Whether the model takes images: what the catalogue says, else what the
    /// one-pixel probe found, else the instance's declaration; `None` when
    /// nothing said (the harness then claims nothing: `images: false`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub images: Option<bool>,
    /// Where `images` comes from (v11): `Probed` only for the one-pixel vision
    /// probe, `Catalog` for the catalogue, `Configured` for the instance
    /// declaration, `Adapter` for the harness's own knowledge, `Unknown` when
    /// nothing said. Never a negative model verdict by silence.
    #[serde(default)]
    pub images_source: ImageSupportSource,
    /// When the probe ran, milliseconds since the Unix epoch.
    pub checked_at_ms: u64,
}

/// What happened to the reasoning effort on one completion. This is local to the
/// request: another session can teach the same endpoint a refusal concurrently.
/// Sending a value is NOT confirmation that the model used it.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum EffortDispatch {
    /// No observation, including a failure before a stream opened.
    #[default]
    Unknown,
    /// The request that opened the stream carried this setting (None: no override).
    Sent(Option<ReasoningEffort>),
    /// The endpoint dropped the requested level, before sending or on a 400 retry.
    Ignored(ReasoningEffort),
}

#[cfg(feature = "provider-native")]
impl EffortDispatch {
    /// Compare the requested field with the one on the final attempt, not the
    /// shared refusal cache (which can change while this request is in flight).
    fn observed(
        requested: Option<ReasoningEffort>,
        sent: Option<ReasoningEffort>,
        result: Result<CompletionStream, ProviderError>,
    ) -> (Result<CompletionStream, ProviderError>, Self) {
        let report = match (requested, sent) {
            (Some(level), None) => Self::Ignored(level),
            _ if result.is_ok() => Self::Sent(sent),
            _ => Self::Unknown,
        };
        (result, report)
    }
}

/// A bare model behind an API.
#[async_trait]
pub trait ModelEndpoint: Send + Sync {
    /// Identifier of the instance.
    fn id(&self) -> &str;

    /// State of the endpoint. Never fails: failure is a value.
    async fn health(&self) -> ProviderHealth;

    /// Models the endpoint serves.
    async fn models(&self) -> Result<Vec<ModelInfo>, ProviderError>;

    /// Starts a completion and returns its chunks.
    async fn complete(&self, request: CompletionRequest)
    -> Result<CompletionStream, ProviderError>;

    /// Like [`Self::complete`], also reporting a removed effort even if the retry
    /// itself fails. An endpoint without this observation makes no claim.
    async fn complete_observed(
        &self,
        request: CompletionRequest,
    ) -> (Result<CompletionStream, ProviderError>, EffortDispatch) {
        (self.complete(request).await, EffortDispatch::Unknown)
    }

    /// Tool-call probe (A30): cached per (instance, model).
    async fn probe(&self, model: &str) -> Result<EndpointProbe, ProviderError>;

    /// Whether `model` takes images and the evidence behind it (see
    /// [`EndpointProbe::images`] and [`EndpointProbe::images_source`]). Asked on
    /// its own for a model whose tool probe failed: a model without tools may
    /// still have vision. `None` by default.
    async fn probe_images(&self, _model: &str) -> Option<(bool, ImageSupportSource)> {
        None
    }

    /// The vision the instance DECLARES for every model, synchronously (v11):
    /// what `Capabilities.images_source == Configured` reads when neither the
    /// catalogue nor a probe said anything. A declaration is never a
    /// measurement. `None` by default.
    fn declared_vision(&self) -> Option<bool> {
        None
    }

    /// Whether a [`CompletionRequest::reasoning_effort`] reaches the wire (contract v10):
    /// what `Capabilities::reasoning_effort` says of a native session on this endpoint.
    /// `false` by default: an endpoint that never heard of it sends nothing, and the
    /// harness says so to the host instead of asking in silence.
    fn applies_reasoning_effort(&self) -> bool {
        false
    }

    /// The messages of `request` exactly as this endpoint puts them on the wire (its
    /// dialect applied: a reasoning echoed or not, late system messages folded…), one
    /// JSON value each. What a prompt cache sees; the native harness fingerprints it
    /// to say whether a request extends the previous one. `None` when the endpoint
    /// cannot say (the default).
    fn wire_messages(&self, _request: &CompletionRequest) -> Option<Vec<serde_json::Value>> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunk_serialises_with_a_type_tag() {
        let json = serde_json::to_value(CompletionChunk::Text("hi".into())).unwrap();
        assert_eq!(json, serde_json::json!({"type": "text", "data": "hi"}));
        let back: CompletionChunk = serde_json::from_value(json).unwrap();
        assert_eq!(back, CompletionChunk::Text("hi".into()));
    }

    #[test]
    fn message_helpers_set_the_expected_fields() {
        let message = ChatMessage::tool("c1", "ok");
        assert_eq!(message.role, Role::Tool);
        assert_eq!(message.tool_call_id.as_deref(), Some("c1"));
        assert!(ChatMessage::assistant_tool_calls(vec![]).content.is_none());
    }

    #[test]
    fn images_as_text_leaves_a_marker_per_image() {
        let image = ImagePart {
            media_type: "image/png".into(),
            data_base64: "AAAA".into(),
        };
        let message = ChatMessage::user_with_images("look", vec![image.clone(), image]);
        let text = message.images_as_text();
        assert!(text.images.is_empty());
        assert_eq!(
            text.content.as_deref(),
            Some(
                "look\n[image omitted: the active model has no vision] (image/png)\n[image omitted: the active model has no vision] (image/png)"
            )
        );
        let plain = ChatMessage::user("x");
        assert_eq!(plain.images_as_text(), plain);
    }
}

/// What an endpoint learned of the efforts its server refuses, for the life of the instance.
///
/// A refusal of `low`, `medium` or `high` closes the knob: nothing is sent any more. A
/// refusal of `xhigh` or `max` closes only the levels from that one up: many models take
/// the first three alone, and one conversation that asked `max` must not take `low` away
/// from every other conversation of the instance.
#[cfg(feature = "provider-native")]
#[derive(Debug, Default)]
pub(crate) struct RefusedEfforts(std::sync::Mutex<Option<ReasoningEffort>>);

#[cfg(feature = "provider-native")]
impl RefusedEfforts {
    /// The level that may go on this request. A higher level refused in another
    /// conversation never hides a lower one.
    pub(crate) fn filter(&self, requested: Option<ReasoningEffort>) -> Option<ReasoningEffort> {
        requested.filter(|level| !self.refuses(*level))
    }

    fn known(&self) -> std::sync::MutexGuard<'_, Option<ReasoningEffort>> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Remembers that the level was refused.
    pub(crate) fn learn(&self, effort: Option<ReasoningEffort>) {
        let Some(effort) = effort else { return };
        let level = if effort > ReasoningEffort::High {
            effort
        } else {
            ReasoningEffort::Low
        };
        let mut from = self.known();
        *from = Some(from.map_or(level, |known| known.min(level)));
    }

    /// Whether this level is known to be refused.
    pub(crate) fn refuses(&self, effort: ReasoningEffort) -> bool {
        self.known().is_some_and(|from| effort >= from)
    }

    /// Whether every level is.
    pub(crate) fn all(&self) -> bool {
        self.refuses(ReasoningEffort::Low)
    }
}
