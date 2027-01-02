use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatCompletionRequest {
    pub model: String,
    pub messages: Vec<Message>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<Tool>>,
    /// OpenAI's knob for how much the model deliberates before answering.
    /// "none" turns thinking off where a provider honors it -- ollama does.
    /// Passed through rather than interpreted: providers that do not know it
    /// ignore it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    #[serde(default)]
    pub stream: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stream_options: Option<StreamOptions>,
    /// What the model being asked accepts, set by the gateway per attempt
    /// from the model it configured. Never on the wire: a caller does not
    /// get to say what a model takes.
    #[serde(skip)]
    pub facts: Option<std::sync::Arc<crate::facts::ModelFacts>>,
}

/// Streaming leaves usage out unless it is asked for.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StreamOptions {
    pub include_usage: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Message {
    pub role: Role,
    pub content: MessageContent,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<ToolCall>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    /// The thinking blocks a reply carried, signed, exactly as the provider
    /// streamed them -- `{"type": "thinking", "thinking", "signature"}` or
    /// `{"type": "redacted_thinking", "data"}`. Given back with the reply so
    /// the model keeps the reasons for the calls it made (docs/thinking.md).
    ///
    /// Read, never written: the protocol translators that know the shape
    /// take it from here, and a body forwarded as-is to an OpenAI-compatible
    /// endpoint must not carry a field it never defined.
    #[serde(default, skip_serializing)]
    pub thinking_blocks: Vec<serde_json::Value>,
    /// The model that wrote this reply's thinking and signed its calls, as the
    /// gateway named it when it served the reply. A signature is that model's
    /// alone: Anthropic's API drops a block another model cannot read, but
    /// Gemini refuses a call signed by another, so it is checked here.
    #[serde(default, skip_serializing)]
    pub signed_by: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    System,
    User,
    Assistant,
    Tool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum MessageContent {
    Text(String),
    Parts(Vec<ContentPart>),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum ContentPart {
    #[serde(rename = "text")]
    Text { text: String },
    #[serde(rename = "image_url")]
    ImageUrl { image_url: ImageUrl },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImageUrl {
    pub url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Tool {
    #[serde(rename = "type")]
    pub tool_type: String,
    pub function: FunctionDef,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FunctionDef {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parameters: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ToolCall {
    pub id: String,
    #[serde(rename = "type")]
    pub tool_type: String,
    pub function: FunctionCall,
    /// An opaque token a provider hands back with a tool call and demands to
    /// see again when the call's result is replayed.
    ///
    /// Gemini's `thoughtSignature` is the one that exists today, and it is not
    /// advisory: a later round that omits it is refused outright, not merely
    /// answered worse. So it has to survive a round trip through the canonical
    /// shape, which means living on the call it belongs to rather than in a
    /// provider's own corner of the response.
    ///
    /// Absent for providers that do not use one, and skipped when absent, so
    /// nothing else changes shape on account of it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_signature: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct FunctionCall {
    pub name: String,
    pub arguments: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatCompletionResponse {
    pub id: String,
    pub object: String,
    pub created: u64,
    pub model: String,
    pub choices: Vec<Choice>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<Usage>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Choice {
    pub index: u32,
    pub message: Message,
    pub finish_reason: Option<String>,
    /// The reply in the order the model produced it.
    ///
    /// A reply is a sequence, not a body of text with some calls attached to
    /// it. Anthropic says so outright -- its content is a list of blocks that
    /// may alternate text and tool_use -- and any model asked to say something
    /// before it looks something up produces exactly that shape. Order cannot
    /// be recovered once the pieces are sorted into "all the text" and "all
    /// the calls", so it is carried here rather than reconstructed later.
    ///
    /// `message.content` and `message.tool_calls` are the flattening of this,
    /// kept for the OpenAI-shaped wire until the callers of this gateway read
    /// parts directly.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub parts: Vec<Part>,
}

/// One piece of an assistant's reply.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Part {
    Text { text: String },
    ToolCall { call: ToolCall },
}

impl Part {
    /// The OpenAI-shaped projection: every text joined, every call listed
    /// after it.
    ///
    /// Lossy on purpose and named so, because the protocol it is shaped for
    /// cannot say what the parts can. Everything that reads a reply should
    /// move to the parts; this exists so that moving them can happen one
    /// caller at a time.
    pub fn flatten(parts: &[Part]) -> (String, Vec<ToolCall>) {
        let mut text = String::new();
        let mut calls = Vec::new();
        for part in parts {
            match part {
                Part::Text { text: t } => text.push_str(t),
                Part::ToolCall { call } => calls.push(call.clone()),
            }
        }
        (text, calls)
    }
}

/// What one model call cost, in the canonical shape every tier reads.
///
/// The shape is the OpenAI protocol's; the meaning is this crate's, and it is
/// defined here and nowhere else. `prompt_tokens` is the input billed at full
/// rate: what the model evaluated afresh, with cache reads and cache writes
/// *out* of it and reported beside it in `prompt_tokens_details`. The
/// providers disagree on this -- the OpenAI protocol and Gemini fold cached
/// tokens into the prompt total, Anthropic reports them apart -- and the
/// gateway settles the disagreement when it translates, for every protocol
/// including the one whose shape this already is. Nothing past the gateway
/// adds or subtracts anything. Two tiers each applying a protocol's own
/// convention is how a cached conversation came to be billed at a fraction of
/// its cost: subtracted once where Anthropic had already excluded it, and once
/// more where the runtime assumed OpenAI's folding.
///
/// `total_tokens` is every token the call touched, cached or not.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Usage {
    /// Input evaluated at full rate. Never includes a cached token.
    pub prompt_tokens: u32,
    /// Everything the model produced, thinking included. The thinking part is
    /// repeated in `completion_tokens_details`, so adding the two counts it
    /// twice.
    pub completion_tokens: u32,
    /// Prompt, completion, cache reads and cache writes together. Zero when
    /// the provider reported no total.
    #[serde(default)]
    pub total_tokens: u32,
    /// Carried through rather than dropped: the breakdown is where the price
    /// differences live, and a field this type does not know about is a field
    /// that vanishes on the way past.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_tokens_details: Option<PromptTokensDetails>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completion_tokens_details: Option<CompletionTokensDetails>,
    /// Everything else the provider put in its usage object, passed through
    /// untouched. The ledger keeps the whole object verbatim so a dimension
    /// this type does not model -- a cache write priced by TTL, a server-side
    /// tool billed per call -- is still there to price later.
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

/// How much of the prompt was served from cache, which is billed lower.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PromptTokensDetails {
    /// Input read from a cache. Beside `prompt_tokens`, never inside it: see
    /// the definition on [`Usage`].
    #[serde(default)]
    pub cached_tokens: u32,
    /// Input written into a cache. Not part of the OpenAI protocol, which
    /// does not charge for writes -- Anthropic does, at a premium over a
    /// fresh token, so a canonical form that could not carry it would lose
    /// real money on every cached conversation.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub cache_creation_tokens: u32,
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

fn is_zero(n: &u32) -> bool {
    *n == 0
}

/// How much of the output was the model thinking. Billed as output, reported
/// apart, and not derivable from the text.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompletionTokensDetails {
    #[serde(default)]
    pub reasoning_tokens: u32,
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StreamChunk {
    pub id: String,
    pub object: String,
    pub created: u64,
    pub model: String,
    pub choices: Vec<StreamChoice>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<Usage>,
    /// Which price tier served this, where a provider has them. Changes the
    /// price of every token on the call, so it travels with the usage.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_tier: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StreamChoice {
    pub index: u32,
    pub delta: Delta,
    pub finish_reason: Option<String>,
}

#[derive(Default, Debug, Clone, Serialize, Deserialize)]
pub struct Delta {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role: Option<Role>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    /// A thinking model's reasoning, where the provider sends it.
    ///
    /// Carried because a chunk is decoded into this struct and re-serialized
    /// from it, so a field absent here is a field the tier above never sees --
    /// however carefully it looks. Thinking arrives with `content` set to `""`
    /// beside it, so dropping it made a turn the model spent deliberating
    /// stream nothing at all: an empty reply stored, no delta emitted, and the
    /// tokens it cost recorded in the ledger with nothing to show for them.
    ///
    /// `reasoning_content` is the same field under the name DeepSeek's API and
    /// several of its compatibles use; both are accepted and it is written back
    /// out under the name it came in as.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_content: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<ToolCallDelta>>,
    /// A thinking block complete with its signature, once the provider has
    /// closed it -- the same block [`Message::thinking_blocks`] gives back.
    /// Its text already streamed as `reasoning`; this is what makes it
    /// replayable, and it arrives only for a block that was signed, since an
    /// unsigned one cannot go back at all.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_block: Option<serde_json::Value>,
    /// Why the provider declined to answer, where it did -- the field the
    /// OpenAI protocol defines for it, on the chunk that ends the stream. A
    /// refusal can arrive after output has begun, when the response is
    /// already a 200, so it travels in the stream rather than as a status.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refusal: Option<String>,
    /// What the provider filed a refusal under, beside it. Not part of the
    /// OpenAI protocol, which has no category; read by the runtime so a
    /// refusal can be shown with what kind it was.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refusal_category: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCallDelta {
    pub index: u32,
    /// The provider artifact this call arrived with, if any. See
    /// [`ToolCall::provider_signature`] -- it reaches a streaming reply the
    /// same way and matters the same amount, so it cannot only exist on the
    /// assembled form.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_signature: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(rename = "type")]
    pub tool_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub function: Option<FunctionCallDelta>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FunctionCallDelta {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub arguments: Option<String>,
}

/// A rough token count from a character count, for a call whose provider
/// never said. Four characters a token is the usual rule of thumb for
/// English prose and JSON alike; it is wrong for any particular text and
/// about right over a month of them, which is what a bill is. Rounded up, so
/// a single character is not a free one.
pub fn estimated_tokens(chars: usize) -> u32 {
    chars.div_ceil(4) as u32
}

#[cfg(test)]
mod reasoning_survives_the_gateway {
    use super::StreamChunk;

    /// The gateway decodes a provider's chunk into `StreamChunk` and writes it
    /// out again, so a field this struct does not carry is a field no tier above
    /// can ever see. Thinking was such a field: the runtime read the chunk as
    /// raw JSON and looked for `reasoning`, and it was never there to find --
    /// serde had dropped it one tier below, before the runtime was handed
    /// anything.
    #[test]
    fn a_chunks_thinking_is_still_there_after_a_round_trip() {
        // Exactly what ollama sends for qwen3: thinking under `reasoning`, with
        // `content` present and empty beside it.
        let wire = serde_json::json!({
            "id": "chatcmpl-605",
            "object": "chat.completion.chunk",
            "created": 1790574500u64,
            "model": "qwen3",
            "choices": [{
                "index": 0,
                "delta": {"role": "assistant", "content": "", "reasoning": "The user wants"},
                "finish_reason": null
            }]
        });

        let chunk: StreamChunk = serde_json::from_value(wire).expect("decode");
        assert_eq!(
            chunk.choices[0].delta.reasoning.as_deref(),
            Some("The user wants")
        );

        let again = serde_json::to_value(&chunk).expect("re-encode");
        assert_eq!(
            again["choices"][0]["delta"]["reasoning"].as_str(),
            Some("The user wants"),
            "thinking must survive being written back out, which is what the runtime reads"
        );
    }

    /// The name DeepSeek and several compatibles use for the same thing.
    #[test]
    fn reasoning_content_survives_under_its_own_name() {
        let wire = serde_json::json!({
            "id": "c", "object": "chat.completion.chunk", "created": 1u64, "model": "m",
            "choices": [{"index": 0, "delta": {"reasoning_content": "hmm"}, "finish_reason": null}]
        });
        let chunk: StreamChunk = serde_json::from_value(wire).expect("decode");
        let again = serde_json::to_value(&chunk).expect("re-encode");
        assert_eq!(
            again["choices"][0]["delta"]["reasoning_content"].as_str(),
            Some("hmm")
        );
    }

    /// A reply that was only ever prose must not grow a null field on the way
    /// through: some providers reject unknown or null members outright.
    #[test]
    fn a_chunk_without_thinking_gains_no_thinking_field() {
        let wire = serde_json::json!({
            "id": "c", "object": "chat.completion.chunk", "created": 1u64, "model": "m",
            "choices": [{"index": 0, "delta": {"content": "Hello"}, "finish_reason": null}]
        });
        let chunk: StreamChunk = serde_json::from_value(wire).expect("decode");
        let again = serde_json::to_value(&chunk).expect("re-encode");
        assert!(again["choices"][0]["delta"].get("reasoning").is_none());
        assert!(
            again["choices"][0]["delta"]
                .get("reasoning_content")
                .is_none()
        );
    }
}
