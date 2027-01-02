//! The OpenAI chat-completions protocol.
//!
//! A protocol rather than a vendor: OpenAI, ollama, Groq, OpenRouter, Together
//! and most others speak it, differing only in base URL, credential and which
//! models they host. Those are configuration, so they do not each need a file.
//! Anthropic is the exception that earns one, because its wire format is
//! genuinely different.

use std::collections::BTreeMap;

use futures::stream::{BoxStream, Stream, StreamExt, TryStreamExt};

use super::{LlmProvider, Provider, ProviderError};
use crate::llm::translate::is_malformed_finish;
use outturn_core::llm::{
    ChatCompletionRequest, ChatCompletionResponse, Delta, Role, StreamChunk, Usage,
};

/// The key a stored `reasoning_details` entry carries naming the endpoint and
/// model that wrote it. Added when the entry is handed to the runtime, and
/// taken off before the entry is sent back.
const SOURCE_KEY: &str = "outturn_source";

pub struct OpenAiProvider {
    base_url: String,
    /// Absent for endpoints that want no credential, such as a local ollama.
    /// Sending an empty bearer token makes some of them reject the request.
    api_key: Option<String>,
    client: reqwest::Client,
}

impl OpenAiProvider {
    pub fn new(base_url: String, api_key: Option<String>) -> Self {
        Self {
            // Trailing slashes would produce `//v1/...`, which some gateways
            // route differently and others reject outright.
            base_url: base_url.trim_end_matches('/').to_string(),
            api_key,
            client: outturn_core::http_client::streaming_client(
                outturn_core::http_client::IDLE_TIMEOUT,
            ),
        }
    }

    fn request(&self, path: &str) -> reqwest::RequestBuilder {
        let builder = self.client.post(format!("{}{path}", self.base_url));
        match &self.api_key {
            Some(key) => builder.bearer_auth(key),
            None => builder,
        }
    }

    async fn fail(response: reqwest::Response) -> ProviderError {
        ProviderError::from_response(response).await
    }

    /// The endpoint and model a reply's `reasoning_details` are recorded as
    /// written by, and the only ones they are sent back to.
    fn source(&self, model: &str) -> serde_json::Value {
        serde_json::json!({ "endpoint": self.endpoint(), "model": model })
    }

    /// The request as this protocol's body, with each assistant message's
    /// `reasoning_details` put back where this endpoint and model wrote them.
    ///
    /// A relay that serves signed reasoning on this protocol -- Claude's
    /// thinking, Gemini's thought signatures -- streams it as
    /// `reasoning_details` and asks for it back on the assistant message.
    /// Gemini behind such a relay refuses the round after a tool call without
    /// it. Entries written by another endpoint or model are left out, as the
    /// Gemini translation leaves out a call another model signed: they are
    /// that model's alone, and an endpoint that never defined the field may
    /// refuse it.
    fn body(&self, request: &ChatCompletionRequest) -> Result<serde_json::Value, ProviderError> {
        let mut body =
            serde_json::to_value(request).map_err(|e| ProviderError::Translation(e.to_string()))?;
        let source = self.source(&request.model);
        let Some(messages) = body["messages"].as_array_mut() else {
            return Ok(body);
        };
        for (message, sent) in request.messages.iter().zip(messages) {
            if message.role != Role::Assistant {
                continue;
            }
            let details: Vec<serde_json::Value> = message
                .thinking_blocks
                .iter()
                .filter(|block| block[SOURCE_KEY] == source)
                .map(|block| {
                    let mut block = block.clone();
                    if let Some(entry) = block.as_object_mut() {
                        entry.remove(SOURCE_KEY);
                    }
                    block
                })
                .collect();
            if !details.is_empty() {
                sent["reasoning_details"] = serde_json::json!(details);
            }
        }
        Ok(body)
    }
}

#[async_trait::async_trait]
impl LlmProvider for OpenAiProvider {
    fn provider(&self) -> Provider {
        Provider::OpenAi
    }

    async fn chat_completion(
        &self,
        request: &ChatCompletionRequest,
    ) -> Result<ChatCompletionResponse, ProviderError> {
        let response = self
            .request("/v1/chat/completions")
            .json(&self.body(request)?)
            .send()
            .await
            .map_err(|e| ProviderError::sending(&e))?;

        if !response.status().is_success() {
            return Err(Self::fail(response).await);
        }

        let mut response: ChatCompletionResponse =
            response.json().await.map_err(|e| ProviderError::lost(&e))?;
        response.usage = response.usage.map(canonical_usage);
        Ok(response)
    }

    async fn chat_completion_stream(
        &self,
        request: &ChatCompletionRequest,
    ) -> Result<BoxStream<'static, Result<StreamChunk, ProviderError>>, ProviderError> {
        let mut streaming = request.clone();
        streaming.stream = true;
        // Asked for explicitly, because a streamed response omits usage
        // otherwise -- and a turn that cannot say what it cost is a turn
        // nobody can be billed for. The final chunk carries it with an empty
        // `choices`, which readers of the stream already tolerate.
        streaming.stream_options = Some(outturn_core::llm::StreamOptions {
            include_usage: true,
        });

        let response = self
            .request("/v1/chat/completions")
            .json(&self.body(&streaming)?)
            .send()
            .await
            .map_err(|e| ProviderError::sending(&e))?;

        if !response.status().is_success() {
            return Err(Self::fail(response).await);
        }

        // Server-Sent Events: `data: {json}` lines, blank-line separated,
        // terminated by `data: [DONE]`. Unwrapped here so no other tier has to
        // know the framing.
        let stream = response.bytes_stream().map_err(|e| ProviderError::lost(&e));

        Ok(Box::pin(unwrap_sse(stream, self.source(&request.model))))
    }

    fn endpoint(&self) -> String {
        format!("openai:{}", self.base_url)
    }
}

/// Turns a byte stream of Server-Sent Events into decoded chunks.
///
/// The framing is shared with every other provider that speaks SSE; only the
/// shape behind it is this protocol's own. `source` is the endpoint and model
/// the reply's `reasoning_details` are recorded as written by.
fn unwrap_sse<S>(
    stream: S,
    source: serde_json::Value,
) -> impl Stream<Item = Result<StreamChunk, ProviderError>>
where
    S: Stream<Item = Result<bytes::Bytes, ProviderError>>,
{
    let mut state = OpenAiStream::new(source);
    super::sse_payloads(stream).flat_map(move |payload| {
        let items = match payload {
            Ok(value) => state.read(value),
            Err(e) => vec![Err(e)],
        };
        futures::stream::iter(items)
    })
}

/// What reading one stream needs to remember from one payload to the next.
struct OpenAiStream {
    /// Recorded on each `reasoning_details` entry handed on. See
    /// [`OpenAiProvider::body`].
    source: serde_json::Value,
    /// The reply's `reasoning_details` entries so far, by their `index`.
    /// They arrive in pieces across deltas, like a tool call's arguments.
    details: BTreeMap<u64, serde_json::Value>,
    /// Whether any text or tool call has arrived.
    said_anything: bool,
}

impl OpenAiStream {
    fn new(source: serde_json::Value) -> Self {
        Self {
            source,
            details: BTreeMap::new(),
            said_anything: false,
        }
    }

    /// The chunks one payload becomes, or the failure it reports.
    fn read(&mut self, value: serde_json::Value) -> Vec<Result<StreamChunk, ProviderError>> {
        // A failure after the stream began arrives as an error object in
        // place of a chunk. It does not decode as one, and was once logged
        // and dropped, leaving a stream that ended with no finish reason and
        // the provider's message in the gateway log only.
        if value["error"].is_object() {
            tracing::warn!(error = %value["error"], "the provider failed partway through a stream");
            return vec![Err(stream_error(&value["error"]))];
        }

        // Read from the payload as it came: neither field is part of the
        // canonical chunk, which the tiers above read.
        let mut native_finish = None;
        for choice in value["choices"].as_array().into_iter().flatten() {
            for entry in choice["delta"]["reasoning_details"]
                .as_array()
                .into_iter()
                .flatten()
            {
                self.absorb(entry);
            }
            if let Some(native) = choice["native_finish_reason"].as_str() {
                native_finish = Some(native.to_string());
            }
        }

        let mut chunk = match serde_json::from_value::<StreamChunk>(value) {
            Ok(chunk) => chunk,
            Err(e) => {
                tracing::warn!(error = %e, "malformed stream chunk");
                return Vec::new();
            }
        };
        chunk.usage = chunk.usage.map(canonical_usage);

        if chunk.choices.iter().any(|c| {
            c.delta.content.as_deref().is_some_and(|t| !t.is_empty())
                || c.delta.tool_calls.is_some()
        }) {
            self.said_anything = true;
        }

        let Some(finish) = chunk.choices.iter().find_map(|c| c.finish_reason.clone()) else {
            return vec![Ok(chunk)];
        };
        let native = native_finish.as_deref().unwrap_or("no reason given");
        // A relay's way of saying the model behind it failed: the turn did
        // not finish, so it is not read as though it had.
        if finish == "error" {
            tracing::warn!(native, "the provider ended the stream with an error");
            return vec![Err(ProviderError::reported(
                502,
                &serde_json::json!({
                    "message": format!("the model behind the endpoint failed ({native})")
                }),
            ))];
        }
        // A relay passes a stop through for a reply the model behind it
        // marked unusable, and says so only in the native reason. With
        // nothing in the reply, it goes to the malformed-reply handling.
        if finish == "stop" && !self.said_anything && is_malformed_finish(native) {
            tracing::warn!(native, "the provider marked its reply as unusable");
            return vec![Err(ProviderError::malformed_reply(native))];
        }

        // The reply's reasoning, whole, handed on before the chunk that ends
        // it, one entry to a chunk, as the Anthropic translation hands on
        // each signed block.
        let mut out: Vec<Result<StreamChunk, ProviderError>> = std::mem::take(&mut self.details)
            .into_values()
            .map(|mut entry| {
                entry[SOURCE_KEY] = self.source.clone();
                let mut carrier = chunk.clone();
                carrier.usage = None;
                for choice in &mut carrier.choices {
                    choice.finish_reason = None;
                    choice.delta = Delta {
                        thinking_block: Some(entry.clone()),
                        ..Delta::default()
                    };
                }
                Ok(carrier)
            })
            .collect();
        out.push(Ok(chunk));
        out
    }

    /// Merges one `reasoning_details` piece into the entry at its `index`:
    /// the text-bearing fields are appended, and any other field is taken as
    /// the latest piece gives it.
    fn absorb(&mut self, piece: &serde_json::Value) {
        let Some(fields) = piece.as_object() else {
            return;
        };
        let index = piece["index"].as_u64().unwrap_or(self.details.len() as u64);
        let entry = self
            .details
            .entry(index)
            .or_insert_with(|| serde_json::json!({}));
        for (key, value) in fields {
            match (key.as_str(), &entry[key], value) {
                (
                    "text" | "summary" | "data" | "signature",
                    serde_json::Value::String(held),
                    serde_json::Value::String(more),
                ) => entry[key] = serde_json::json!(format!("{held}{more}")),
                (_, _, serde_json::Value::Null) => {}
                _ => entry[key] = value.clone(),
            }
        }
    }
}

/// The error for an error object a provider sent inside a stream.
///
/// Classified by its numeric `code` where it has one, as the response it
/// stands in for would have been. Otherwise by its words: a rate limit is
/// `RateLimited`, an invalid request a 400, and anything else a server
/// failure, which the router moves past to the next route.
fn stream_error(error: &serde_json::Value) -> ProviderError {
    let status = error["code"]
        .as_u64()
        .filter(|code| (400..600).contains(code))
        .map(|code| code as u16)
        .unwrap_or_else(|| {
            let said = format!(
                "{} {}",
                error["code"].as_str().unwrap_or_default(),
                error["type"].as_str().unwrap_or_default()
            )
            .to_lowercase();
            if said.contains("rate_limit") {
                429
            } else if said.contains("invalid_request") {
                400
            } else if said.contains("overloaded") || said.contains("unavailable") {
                503
            } else {
                500
            }
        });
    ProviderError::reported(status, error)
}

/// This protocol's usage, in the canonical meaning.
///
/// The shape is already the canonical one, which is exactly why the meaning
/// used to slip past: the protocol counts cached tokens *inside*
/// `prompt_tokens`, and a reader that took the number as it came billed every
/// cached token twice -- once at the cached rate and once at full. Taken out
/// here, where this protocol is spoken, so the runtime is handed the same
/// meaning from every route and has no subtraction of its own to get wrong.
/// The provider's own object rides through untouched in `extra`, as it does
/// for the protocols that are translated.
///
/// Endpoints also differ on whether `completion_tokens` includes reasoning.
/// The provider's own total tells them apart: when it equals the prompt, the
/// completion and the reasoning added together, the reasoning is outside the
/// completion count, and it is added here. Otherwise the completion count is
/// left as it came, which includes an endpoint that reports no total.
fn canonical_usage(mut usage: Usage) -> Usage {
    let cached = usage
        .prompt_tokens_details
        .as_ref()
        .map_or(0, |d| d.cached_tokens);
    let reasoning = usage
        .completion_tokens_details
        .as_ref()
        .map_or(0, |d| d.reasoning_tokens);
    // Compared before the cache is taken out, because the provider's total
    // counts the whole prompt.
    let apart =
        u64::from(usage.prompt_tokens) + u64::from(usage.completion_tokens) + u64::from(reasoning);
    if reasoning > 0 && u64::from(usage.total_tokens) == apart {
        usage.completion_tokens = usage.completion_tokens.saturating_add(reasoning);
    }
    usage.prompt_tokens = usage.prompt_tokens.saturating_sub(cached);
    usage
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The same facts every protocol's test states: 80 fresh, 20 read from
    /// cache, 5 written. This protocol says 100 and lets the detail explain.
    #[test]
    fn cached_tokens_come_out_of_the_prompt_count() {
        let usage: Usage = serde_json::from_value(serde_json::json!({
            "prompt_tokens": 100,
            "completion_tokens": 7,
            "total_tokens": 107,
            "prompt_tokens_details": { "cached_tokens": 20, "cache_creation_tokens": 5 },
        }))
        .expect("usage");
        let usage = canonical_usage(usage);
        assert_eq!(usage.prompt_tokens, 80, "full-rate input only");
        let details = usage.prompt_tokens_details.expect("detail");
        assert_eq!(details.cached_tokens, 20);
        assert_eq!(details.cache_creation_tokens, 5);
        assert_eq!(usage.total_tokens, 107);
    }

    /// An endpoint that reports no breakdown reports no cache, and nothing
    /// changes.
    #[test]
    fn a_prompt_count_without_a_breakdown_is_taken_whole() {
        let usage: Usage = serde_json::from_value(serde_json::json!({
            "prompt_tokens": 100, "completion_tokens": 7, "total_tokens": 107,
        }))
        .expect("usage");
        assert_eq!(canonical_usage(usage).prompt_tokens, 100);
    }

    /// What the provider hands on for a usage object, from a whole reply and
    /// from a stream, asked for over HTTP.
    async fn both_paths(reported: serde_json::Value) -> [Usage; 2] {
        use axum::{Json, Router, response::IntoResponse, routing::post};

        let app = Router::new().route(
            "/v1/chat/completions",
            post(move |Json(asked): Json<serde_json::Value>| async move {
                if asked["stream"] == true {
                    let mut end = chunk(serde_json::json!({}), Some("stop"));
                    end["usage"] = reported;
                    return format!("data: {end}\n\ndata: [DONE]\n\n").into_response();
                }
                Json(serde_json::json!({
                    "id": "c", "object": "chat.completion", "created": 1u64, "model": "m",
                    "choices": [{
                        "index": 0,
                        "message": {"role": "assistant", "content": "Hi"},
                        "finish_reason": "stop",
                    }],
                    "usage": reported,
                }))
                .into_response()
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move { axum::serve(listener, app).await });

        let provider = OpenAiProvider::new(format!("http://{addr}"), None);
        let request: ChatCompletionRequest = serde_json::from_value(serde_json::json!({
            "model": "m",
            "messages": [{"role": "user", "content": "hi"}],
        }))
        .expect("request");
        let whole = provider.chat_completion(&request).await.expect("a reply");
        let chunks: Vec<_> = provider
            .chat_completion_stream(&request)
            .await
            .expect("a stream")
            .collect()
            .await;
        let streamed = chunks
            .into_iter()
            .filter_map(|c| c.expect("a chunk").usage)
            .next_back()
            .expect("the stream reported usage");
        [whole.usage.expect("the reply reported usage"), streamed]
    }

    fn reported(
        completion: u32,
        cached: u32,
        reasoning: u32,
        total: Option<u32>,
    ) -> serde_json::Value {
        let mut usage = serde_json::json!({
            "prompt_tokens": 32,
            "completion_tokens": completion,
            "prompt_tokens_details": {"cached_tokens": cached},
            "completion_tokens_details": {"reasoning_tokens": reasoning},
        });
        if let Some(total) = total {
            usage["total_tokens"] = serde_json::json!(total);
        }
        usage
    }

    /// The same call, as an endpoint that reports reasoning outside the
    /// completion count and as one that reports it inside.
    #[tokio::test]
    async fn reasoning_is_in_the_completion_count_once() {
        for (endpoint, completion) in [("outside", 9), ("inside", 103)] {
            for cached in [0, 20] {
                for usage in both_paths(reported(completion, cached, 94, Some(135))).await {
                    let case = format!("{endpoint}, {cached} cached");
                    assert_eq!(usage.completion_tokens, 103, "{case}");
                    assert_eq!(usage.prompt_tokens, 32 - cached, "{case}");
                    assert_eq!(usage.total_tokens, 135, "{case}");
                    let details = usage.completion_tokens_details.expect("detail");
                    assert_eq!(details.reasoning_tokens, 94, "{case}");
                }
            }
        }
    }

    /// Without a total there is nothing to tell the two kinds apart by, so
    /// the completion count stays as reported. The usage is still read.
    #[tokio::test]
    async fn a_completion_count_without_a_total_is_left_as_reported() {
        for usage in both_paths(reported(103, 20, 94, None)).await {
            assert_eq!(usage.completion_tokens, 103);
            assert_eq!(usage.prompt_tokens, 12);
            assert_eq!(usage.total_tokens, 0);
        }
    }

    fn source() -> serde_json::Value {
        serde_json::json!({"endpoint": "openai:https://relay.example.com", "model": "m"})
    }

    /// Runs payloads through the stream reader as one provider stream.
    fn read(payloads: Vec<serde_json::Value>) -> Vec<Result<StreamChunk, ProviderError>> {
        let mut state = OpenAiStream::new(source());
        payloads.into_iter().flat_map(|p| state.read(p)).collect()
    }

    fn chunk(delta: serde_json::Value, finish: Option<&str>) -> serde_json::Value {
        serde_json::json!({
            "id": "c", "object": "chat.completion.chunk", "created": 1u64, "model": "m",
            "choices": [{"index": 0, "delta": delta, "finish_reason": finish}]
        })
    }

    #[test]
    fn an_error_object_in_the_stream_is_a_provider_error() {
        let got = read(vec![
            chunk(serde_json::json!({"content": "Hi"}), None),
            serde_json::json!({"error": {"message": "Upstream overloaded", "code": 503}}),
        ]);
        assert_eq!(got.len(), 2);
        let e = got[1].as_ref().unwrap_err();
        assert_eq!(
            e.to_string(),
            "the model provider failed: Upstream overloaded"
        );
        assert!(!e.is_client_error());

        let got = read(vec![serde_json::json!({
            "error": {"message": "Too many requests", "code": "rate_limit_exceeded"}
        })]);
        assert!(matches!(got[0], Err(ProviderError::RateLimited)));
        let got = read(vec![serde_json::json!({
            "error": {"message": "bad", "type": "invalid_request_error"}
        })]);
        assert!(got[0].as_ref().unwrap_err().is_client_error());
    }

    #[test]
    fn a_finish_reason_of_error_is_not_a_finished_turn() {
        let mut end = chunk(serde_json::json!({}), Some("error"));
        end["choices"][0]["native_finish_reason"] = serde_json::json!("OTHER");
        let got = read(vec![end]);
        let e = got[0].as_ref().unwrap_err();
        assert!(e.to_string().contains("OTHER"), "{e}");
        assert!(!e.is_client_error());
    }

    #[test]
    fn an_empty_stop_the_model_marked_unusable_is_a_malformed_reply() {
        let mut end = chunk(serde_json::json!({"content": ""}), Some("stop"));
        end["choices"][0]["native_finish_reason"] = serde_json::json!("MALFORMED_RESPONSE");
        let got = read(vec![end.clone()]);
        assert!(got[0].as_ref().unwrap_err().is_malformed_reply());

        // With text before it, the reply is kept.
        let got = read(vec![
            chunk(serde_json::json!({"content": "Done."}), None),
            end,
        ]);
        assert!(got.iter().all(|c| c.is_ok()));
        assert_eq!(
            got.last().unwrap().as_ref().unwrap().choices[0]
                .finish_reason
                .as_deref(),
            Some("stop")
        );
    }

    /// Reasoning details arrive in pieces, merge by index, and are handed on
    /// whole, tagged with where they came from, before the closing chunk.
    #[test]
    fn reasoning_details_are_assembled_and_handed_on_at_the_end() {
        let got = read(vec![
            chunk(
                serde_json::json!({"reasoning": "Let me", "reasoning_details": [
                    {"type": "reasoning.text", "text": "Let me", "index": 0, "format": "anthropic-claude-v1"}
                ]}),
                None,
            ),
            chunk(
                serde_json::json!({"reasoning": " look.", "reasoning_details": [
                    {"type": "reasoning.text", "text": " look.", "index": 0}
                ]}),
                None,
            ),
            chunk(
                serde_json::json!({"reasoning_details": [
                    {"type": "reasoning.text", "signature": "sig", "index": 0},
                    {"type": "reasoning.encrypted", "data": "opaque", "index": 1}
                ]}),
                None,
            ),
            chunk(
                serde_json::json!({"tool_calls": [{"index": 0, "id": "call_1", "type": "function",
                    "function": {"name": "f", "arguments": "{}"}}]}),
                Some("tool_calls"),
            ),
        ]);
        let chunks: Vec<StreamChunk> = got.into_iter().map(|c| c.unwrap()).collect();
        let blocks: Vec<&serde_json::Value> = chunks
            .iter()
            .filter_map(|c| c.choices[0].delta.thinking_block.as_ref())
            .collect();
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0]["text"], "Let me look.");
        assert_eq!(blocks[0]["signature"], "sig");
        assert_eq!(blocks[0]["format"], "anthropic-claude-v1");
        assert_eq!(blocks[0][SOURCE_KEY], source());
        assert_eq!(blocks[1]["data"], "opaque");
        assert_eq!(
            chunks.last().unwrap().choices[0].finish_reason.as_deref(),
            Some("tool_calls")
        );
        // The streamed reasoning still reaches the runtime as it did.
        assert_eq!(
            chunks[0].choices[0].delta.reasoning.as_deref(),
            Some("Let me")
        );
    }

    /// Given back on the assistant message for the endpoint and model that
    /// wrote them, without the tag, and never to another.
    #[test]
    fn reasoning_details_go_back_only_where_they_were_written() {
        let provider = OpenAiProvider::new("https://relay.example.com".into(), None);
        let mut entry = serde_json::json!({"type": "reasoning.encrypted", "data": "opaque"});
        entry[SOURCE_KEY] = provider.source("vendor/model-a");
        let anthropic_block =
            serde_json::json!({"type": "thinking", "thinking": "x", "signature": "s"});
        let request = |model: &str| -> ChatCompletionRequest {
            serde_json::from_value(serde_json::json!({
                "model": model,
                "messages": [
                    {"role": "user", "content": "hi"},
                    {"role": "assistant", "content": "", "tool_calls": [{"id": "call_1",
                        "type": "function", "function": {"name": "f", "arguments": "{}"}}],
                     "thinking_blocks": [entry.clone(), anthropic_block.clone()]},
                    {"role": "tool", "tool_call_id": "call_1", "content": "ok"}
                ]
            }))
            .unwrap()
        };

        let body = provider.body(&request("vendor/model-a")).unwrap();
        assert_eq!(
            body["messages"][1]["reasoning_details"],
            serde_json::json!([{"type": "reasoning.encrypted", "data": "opaque"}])
        );
        assert!(body["messages"][1].get("thinking_blocks").is_none());

        let body = provider.body(&request("vendor/model-b")).unwrap();
        assert!(body["messages"][1].get("reasoning_details").is_none());
        let elsewhere = OpenAiProvider::new("https://other.example.com".into(), None);
        let body = elsewhere.body(&request("vendor/model-a")).unwrap();
        assert!(body["messages"][1].get("reasoning_details").is_none());
    }
}
