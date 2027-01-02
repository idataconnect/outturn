//! A stand-in for the gateway, for tests that should not need a live model.
//!
//! Real providers are slow and nondeterministic: a long generation has been
//! measured at ~5 minutes, and the same prompt yields different text each run.
//! This serves scripted chunks over the same wire format, so the tiers above it
//! -- the component host, the worker, the event feed -- can be tested for
//! behavior rather than for whatever a model happened to say.
//!
//! It deliberately does not validate tokens: it exists to exercise the callers,
//! and the gateway's own auth is covered against the real thing.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};

/// How the fake should answer the next request.
/// The id the gateway gives the message it reports as sent mid-turn.
pub const STEER_ID: &str = "01a0d324-7a4b-73e2-ac02-0057d28599a2";

/// The reservation `ToolThenCapped` names on the call it answers.
pub const CALL_RESERVATION: &str = "01a0d324-7a4b-73e2-ac02-0057d28599a3";

/// What `ToolThenReply` signs its call with.
pub const CALL_SIGNATURE: &str = "c2lnbmVkIGNhbGw=";

/// The thinking `ToolThenReply` did before its call.
pub fn thinking_block() -> serde_json::Value {
    serde_json::json!({"type": "thinking", "thinking": "Check the clock.", "signature": "c2ln"})
}

#[derive(Clone, Debug)]
pub enum Behavior {
    /// Stream this text, split into chunks of a few characters.
    Reply(String),
    /// Stream this text, then decline to go on, saying why.
    Refuse { text: String, why: String },
    /// Stream this text and end it with the given usage object, as the
    /// gateway would have translated it from some provider.
    ReplyCosting {
        text: String,
        usage: serde_json::Value,
    },
    /// Stream some text, then drop the connection mid-generation.
    TruncateAfter { text: String, chunks: usize },
    /// Fail the request outright.
    Status(StatusCode, String),
    /// Fail as the gateway does when the model's reply could not be used:
    /// a 502 marked as a malformed reply.
    MalformedReply,
    /// Hold the request open without responding, to exercise timeouts.
    Hang,
    /// Say that a request arrived, hold it until the test says so, then
    /// answer with this text. For a test that has to do something *while*
    /// the model is being waited on, and must not guess at when that is.
    HoldThenReply(String),
    /// Ask for a tool, and report a message the user sent mid-turn, then
    /// answer. Stands in for the gateway noticing pending input.
    ToolThenSteer {
        name: String,
        arguments: String,
        steer: String,
        reply: String,
    },
    /// Answer in prose, with a message the user sent mid-turn appended, then
    /// answer that message in prose on the next call. Two rounds of text and
    /// no tools, which is what a steer during an ordinary reply looks like.
    TextThenSteer {
        first: String,
        steer: String,
        reply: String,
    },
    /// Ask for a tool, and report that somebody stopped the turn, on every
    /// request. A guest that heeds the stop makes one call; one that runs
    /// the tool anyway is what the host has to refuse.
    ToolThenStopped { name: String, arguments: String },
    /// Ask for a tool on the first request, naming `CALL_RESERVATION` on the
    /// response, and refuse every later one as a daily token cap does.
    ToolThenCapped {
        name: String,
        arguments: String,
        why: String,
    },
    /// Ask for a tool in a reply that was cut off at the token limit, so the
    /// arguments cannot be trusted.
    TruncatedToolCall { name: String, arguments: String },
    /// Ask for a tool on every request, so only a limit ends the loop.
    AlwaysToolCall {
        name: String,
        arguments: String,
        /// Said alongside the tool call, so a bounded turn has something to
        /// show rather than ending empty.
        content: String,
    },
    /// Load tools, then call one of them, then answer with text.
    ///
    /// Three phases because that is what a deferred tool loop is: the model
    /// sees a name it wants, asks for the definition, calls the tool, and
    /// answers. Scripted rather than inferred, so the test says which tool is
    /// loaded and no model has to be trusted to choose.
    LoadThenToolThenReply {
        /// Names for `load_tools` to be asked for, as they go in the array.
        load: Vec<String>,
        /// The tool called once the definitions are in hand.
        name: String,
        arguments: String,
        reply: String,
    },
    /// Ask for a tool on the first request, then answer with text.
    ///
    /// Two phases because that is what a tool loop is: the model asks, the
    /// guest runs the tool, the model answers with the result in hand.
    ToolThenReply {
        name: String,
        /// Sent split across chunks, as a provider does, so a caller that
        /// fails to reassemble the fragments is caught.
        arguments: String,
        reply: String,
    },
}

#[derive(Clone)]
pub struct FakeGateway {
    pub url: String,
    state: Arc<GatewayInner>,
}

struct GatewayInner {
    behavior: Mutex<Behavior>,
    /// Requests answered so far, so a two-phase behavior knows which turn
    /// of the loop it is serving.
    calls: Mutex<usize>,
    /// Requests received, for asserting what the caller actually sent.
    seen: Mutex<Vec<serde_json::Value>>,
    /// What `/v1/egress` answers with, when a test has said; until then it
    /// is not found, as it was before the route existed, so a fetch handed
    /// over still comes back refused.
    egress: Mutex<Option<(u16, String)>>,
    /// Where set, `/v1/egress` fails as the gateway does when the transport
    /// did: a 502 with this sentence, said to have not completed or not.
    egress_failure: Mutex<Option<(Option<&'static str>, String)>>,
    /// Where set, `/v1/egress` says 200 and then cuts its own reply off,
    /// as a gateway lost mid-response would.
    egress_garbled: Mutex<bool>,
    /// Requests the agent asked the gateway to make.
    fetched: Mutex<Vec<serde_json::Value>>,
    /// Signaled when a held request arrives, and what lets it go.
    arrived: tokio::sync::Notify,
    released: tokio::sync::Notify,
}

impl FakeGateway {
    /// Binds to an ephemeral port and serves until dropped.
    pub async fn start(behavior: Behavior) -> Self {
        let inner = Arc::new(GatewayInner {
            behavior: Mutex::new(behavior),
            calls: Mutex::new(0),
            seen: Mutex::new(Vec::new()),
            egress: Mutex::new(None),
            egress_failure: Mutex::new(None),
            egress_garbled: Mutex::new(false),
            fetched: Mutex::new(Vec::new()),
            arrived: tokio::sync::Notify::new(),
            released: tokio::sync::Notify::new(),
        });

        let app = Router::new()
            .route("/v1/chat/completions", post(completions))
            .route("/v1/chat/completions/stream", post(completions_stream))
            .route("/v1/egress", post(egress))
            .with_state(Arc::clone(&inner));

        // Port 0 lets the OS choose, so tests never contend for a fixed one.
        let listener = tokio::net::TcpListener::bind::<SocketAddr>("127.0.0.1:0".parse().unwrap())
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");

        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        Self {
            url: format!("http://{addr}"),
            state: inner,
        }
    }

    /// Resolves once a held request has arrived. A permit is kept, so this
    /// returns at once when it arrived before anyone was waiting.
    pub async fn held_request_arrived(&self) {
        self.state.arrived.notified().await;
    }

    /// Lets a held request be answered.
    pub fn release_held(&self) {
        self.state.released.notify_one();
    }

    /// Requests received so far.
    pub fn requests(&self) -> Vec<serde_json::Value> {
        self.state.seen.lock().unwrap().clone()
    }

    /// Answers every outbound request the agent makes with this status and
    /// body, as the upstream's reply relayed by the gateway.
    pub fn answer_egress(&self, status: u16, body: &str) {
        *self.state.egress.lock().unwrap() = Some((status, body.to_string()));
    }

    /// Fails every outbound request the way the gateway does when its
    /// transport failed: a 502 with `detail`, and the header saying the
    /// request did not complete where `did_not_complete`.
    pub fn fail_egress(&self, did_not_complete: bool, detail: &str) {
        let mark = did_not_complete.then_some(outturn::protocol::DID_NOT_COMPLETE);
        *self.state.egress_failure.lock().unwrap() = Some((mark, detail.to_string()));
    }

    /// Fails every outbound request the way the gateway does when the
    /// connection was never made: a 502 marked as not sent.
    pub fn fail_egress_unsent(&self, detail: &str) {
        *self.state.egress_failure.lock().unwrap() =
            Some((Some(outturn::protocol::NOT_SENT), detail.to_string()));
    }

    /// Answers every outbound request with a 200 whose body is cut off before
    /// it parses: the gateway's own reply, lost on the way back.
    pub fn garble_egress(&self) {
        *self.state.egress_garbled.lock().unwrap() = true;
    }

    /// The outbound requests the agent asked for, as the gateway received
    /// them: method, url, headers and body.
    pub fn fetched(&self) -> Vec<serde_json::Value> {
        self.state.fetched.lock().unwrap().clone()
    }
}

async fn egress(
    State(state): State<Arc<GatewayInner>>,
    headers: axum::http::HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    // Either form the runtime sends: JSON, or the streamed form with a file
    // behind its head, recorded here with the file's bytes as `file`.
    let streamed = headers
        .get("content-type")
        .is_some_and(|v| v == outturn::egress::file_body::CONTENT_TYPE);
    let request: serde_json::Value = if streamed {
        let n = u32::from_be_bytes(body[..4].try_into().expect("a head")) as usize;
        let mut request: serde_json::Value =
            serde_json::from_slice(&body[4..4 + n]).expect("the head is JSON");
        request["file"] = serde_json::Value::from(body[4 + n..].to_vec());
        request
    } else {
        serde_json::from_slice(&body).expect("JSON")
    };
    let failure = state.egress_failure.lock().unwrap().clone();
    if let Some((mark, detail)) = failure {
        state.fetched.lock().unwrap().push(request);
        let mut response = (StatusCode::BAD_GATEWAY, detail).into_response();
        if let Some(mark) = mark {
            response.headers_mut().insert(
                outturn::protocol::FAILURE_HEADER,
                axum::http::HeaderValue::from_static(mark),
            );
        }
        return response;
    }
    if *state.egress_garbled.lock().unwrap() {
        state.fetched.lock().unwrap().push(request);
        return (
            StatusCode::OK,
            [("content-type", "application/json")],
            r#"{"status":201,"headers":[],"bo"#,
        )
            .into_response();
    }
    let Some((status, body)) = state.egress.lock().unwrap().clone() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    state.fetched.lock().unwrap().push(request);
    Json(serde_json::json!({
        "status": status,
        "headers": [],
        "body": body,
        "truncated": false,
    }))
    .into_response()
}

/// Splits text into small pieces, so a caller that only handles whole
/// responses is distinguishable from one that streams.
fn chunk_text(text: &str) -> Vec<String> {
    text.split_inclusive(' ')
        .map(str::to_string)
        .collect::<Vec<_>>()
}

fn chunk_json(text: &str, finish: Option<&str>) -> String {
    let mut chunk = serde_json::json!({
        "id": "chatcmpl-fake",
        "object": "chat.completion.chunk",
        "created": 0,
        "model": "fake",
        "choices": [{
            "index": 0,
            "delta": { "role": "assistant", "content": text },
            "finish_reason": finish,
        }],
    });
    // Providers report usage on the final chunk, so the fake does too --
    // otherwise nothing here would exercise the accounting.
    if finish.is_some() {
        // In the gateway's meaning, which is what this stands in for: the
        // prompt count is the full-rate input alone, with the cache beside
        // it. A reader that subtracts the cache again, as it would from the
        // raw OpenAI protocol, comes up short here.
        chunk["usage"] = serde_json::json!({
            "prompt_tokens": 7,
            "completion_tokens": 7,
            "total_tokens": 20,
            "prompt_tokens_details": { "cached_tokens": 4, "cache_creation_tokens": 2 },
            "completion_tokens_details": { "reasoning_tokens": 3 },
        });
    }
    chunk.to_string()
}

/// One chunk of a tool call being streamed in pieces.
fn tool_chunk(id: Option<&str>, name: Option<&str>, arguments: &str) -> String {
    let mut call = serde_json::json!({ "index": 0 });
    if let Some(id) = id {
        call["id"] = serde_json::json!(id);
        call["type"] = serde_json::json!("function");
    }
    let mut function = serde_json::json!({ "arguments": arguments });
    if let Some(name) = name {
        function["name"] = serde_json::json!(name);
    }
    call["function"] = function;

    serde_json::json!({
        "id": "chatcmpl-fake",
        "object": "chat.completion.chunk",
        "created": 0,
        "model": "fake",
        "choices": [{
            "index": 0,
            "delta": { "role": "assistant", "tool_calls": [call] },
            "finish_reason": null,
        }],
    })
    .to_string()
}

async fn completions_stream(
    State(state): State<Arc<GatewayInner>>,
    Json(request): Json<serde_json::Value>,
) -> Response {
    state.seen.lock().unwrap().push(request);
    let behavior = state.behavior.lock().unwrap().clone();
    let call_number = {
        let mut calls = state.calls.lock().unwrap();
        *calls += 1;
        *calls
    };

    match behavior {
        Behavior::ToolThenSteer {
            name,
            arguments,
            steer,
            reply,
        } => {
            if call_number > 1 {
                let mut lines: Vec<String> = chunk_text(&reply)
                    .iter()
                    .map(|piece| format!("{}\n", chunk_json(piece, None)))
                    .collect();
                lines.push(format!("{}\n", chunk_json("", Some("stop"))));
                return ndjson(lines);
            }

            let mut lines = vec![format!(
                "{}\n",
                tool_chunk(Some("call_steer"), Some(&name), &arguments)
            )];
            lines.push(format!("{}\n", chunk_json("", Some("tool_calls"))));
            // The trailing control line the real gateway appends.
            lines.push(format!(
                "{}\n",
                serde_json::json!({
                    "outturn": { "pending": [{ "id": STEER_ID, "content": steer, "delivery": "steer" }] }
                })
            ));
            ndjson(lines)
        }

        Behavior::ToolThenStopped { name, arguments } => ndjson(vec![
            format!(
                "{}\n",
                tool_chunk(Some("call_stop"), Some(&name), &arguments)
            ),
            format!("{}\n", chunk_json("", Some("tool_calls"))),
            format!(
                "{}\n",
                serde_json::json!({ "outturn": { "cancelled": true } })
            ),
        ]),

        Behavior::ToolThenCapped {
            name,
            arguments,
            why,
        } => {
            if call_number > 1 {
                return ndjson(vec![format!(
                    "{}\n",
                    serde_json::json!({
                        "outturn": { "cancelled": true, "held": why, "suspended": true }
                    })
                )]);
            }
            let mut response = ndjson(vec![
                format!(
                    "{}\n",
                    tool_chunk(Some("call_cap"), Some(&name), &arguments)
                ),
                format!("{}\n", chunk_json("", Some("tool_calls"))),
            ]);
            response.headers_mut().insert(
                outturn::protocol::RESERVATION_HEADER,
                axum::http::HeaderValue::from_static(CALL_RESERVATION),
            );
            response
        }

        Behavior::TextThenSteer {
            first,
            steer,
            reply,
        } => {
            let text = if call_number > 1 { reply } else { first };
            let mut lines: Vec<String> = chunk_text(&text)
                .iter()
                .map(|piece| format!("{}\n", chunk_json(piece, None)))
                .collect();
            lines.push(format!("{}\n", chunk_json("", Some("stop"))));
            if call_number == 1 {
                lines.push(format!(
                    "{}\n",
                    serde_json::json!({
                        "outturn": { "pending": [{ "id": STEER_ID, "content": steer, "delivery": "steer" }] }
                    })
                ));
            }
            ndjson(lines)
        }

        Behavior::TruncatedToolCall { name, arguments } => {
            let mut lines = vec![format!(
                "{}\n",
                tool_chunk(Some("call_cut"), Some(&name), &arguments)
            )];
            // finish_reason "length": the model ran out of room mid-call.
            lines.push(format!("{}\n", chunk_json("", Some("length"))));
            ndjson(lines)
        }

        Behavior::AlwaysToolCall {
            name,
            arguments,
            content,
        } => {
            let mut lines = Vec::new();
            if !content.is_empty() {
                lines.push(format!("{}\n", chunk_json(&content, None)));
            }
            lines.push(format!(
                "{}\n",
                tool_chunk(Some("call_loop"), Some(&name), &arguments)
            ));
            lines.push(format!("{}\n", chunk_json("", Some("tool_calls"))));
            ndjson(lines)
        }

        Behavior::LoadThenToolThenReply {
            load,
            name,
            arguments,
            reply,
        } => {
            // Third request: the tool has run, so answer in prose.
            if call_number > 2 {
                let mut lines: Vec<String> = chunk_text(&reply)
                    .iter()
                    .map(|piece| format!("{}\n", chunk_json(piece, None)))
                    .collect();
                lines.push(format!("{}\n", chunk_json("", Some("stop"))));
                return ndjson(lines);
            }

            // Second request: the definitions are loaded, so call the tool.
            let (id, call_name, call_args) = if call_number == 2 {
                ("call_fake_2", name.clone(), arguments.clone())
            } else {
                // First request: only the loader is on offer, so ask it for
                // the tools by name.
                let names = serde_json::to_string(&load).expect("names");
                (
                    "call_load_1",
                    "load_tools".to_string(),
                    format!(r#"{{"names":{names},"action":"Getting the tools ready"}}"#),
                )
            };

            let mut lines = vec![format!("{}\n", tool_chunk(Some(id), Some(&call_name), ""))];
            for piece in call_args.as_bytes().chunks(7) {
                let piece = String::from_utf8_lossy(piece).to_string();
                lines.push(format!("{}\n", tool_chunk(None, None, &piece)));
            }
            lines.push(format!("{}\n", chunk_json("", Some("tool_calls"))));
            ndjson(lines)
        }

        Behavior::ToolThenReply {
            name,
            arguments,
            reply,
        } => {
            // The second request is the model answering with the tool result
            // in hand, so it replies with prose and asks for nothing more.
            if call_number > 1 {
                let mut lines: Vec<String> = chunk_text(&reply)
                    .iter()
                    .map(|piece| format!("{}\n", chunk_json(piece, None)))
                    .collect();
                lines.push(format!("{}\n", chunk_json("", Some("stop"))));
                return ndjson(lines);
            }

            // Signed, as a thinking model's call is: a block the gateway
            // assembled, and a signature on the call itself. Both must come
            // back on the next round without the guest ever seeing them.
            let mut first: serde_json::Value =
                serde_json::from_str(&tool_chunk(Some("call_fake_1"), Some(&name), "")).unwrap();
            first["choices"][0]["delta"]["tool_calls"][0]["provider_signature"] =
                serde_json::json!(CALL_SIGNATURE);
            let mut thought: serde_json::Value =
                serde_json::from_str(&chunk_json("", None)).unwrap();
            thought["choices"][0]["delta"]["thinking_block"] = thinking_block();
            let mut lines = vec![format!("{thought}\n"), format!("{first}\n")];
            // Arguments in pieces: a caller that reads only the first chunk
            // ends up with a fragment of JSON rather than an argument object.
            for piece in arguments.as_bytes().chunks(7) {
                let piece = String::from_utf8_lossy(piece).to_string();
                lines.push(format!("{}\n", tool_chunk(None, None, &piece)));
            }
            lines.push(format!("{}\n", chunk_json("", Some("tool_calls"))));
            ndjson(lines)
        }
        Behavior::Status(code, message) => (code, message).into_response(),
        Behavior::MalformedReply => malformed_reply(),

        Behavior::Hang => {
            // Never resolves; the caller must impose its own deadline.
            std::future::pending::<()>().await;
            unreachable!()
        }
        Behavior::HoldThenReply(text) => {
            state.arrived.notify_one();
            state.released.notified().await;
            let mut lines: Vec<String> = chunk_text(&text)
                .iter()
                .map(|piece| format!("{}\n", chunk_json(piece, None)))
                .collect();
            lines.push(format!("{}\n", chunk_json("", Some("stop"))));
            ndjson(lines)
        }

        Behavior::Reply(text) => {
            let mut lines: Vec<String> = chunk_text(&text)
                .iter()
                .map(|piece| format!("{}\n", chunk_json(piece, None)))
                .collect();
            lines.push(format!("{}\n", chunk_json("", Some("stop"))));
            ndjson(lines)
        }

        Behavior::ReplyCosting { text, usage } => {
            let mut lines: Vec<String> = chunk_text(&text)
                .iter()
                .map(|piece| format!("{}\n", chunk_json(piece, None)))
                .collect();
            let mut last: serde_json::Value =
                serde_json::from_str(&chunk_json("", Some("stop"))).expect("chunk");
            last["usage"] = usage;
            lines.push(format!("{last}\n"));
            ndjson(lines)
        }

        Behavior::Refuse { text, why } => {
            let mut lines: Vec<String> = chunk_text(&text)
                .iter()
                .map(|piece| format!("{}\n", chunk_json(piece, None)))
                .collect();
            let mut end: serde_json::Value =
                serde_json::from_str(&chunk_json("", Some("content_filter"))).unwrap();
            end["choices"][0]["delta"]["refusal"] = serde_json::json!(why);
            end["choices"][0]["delta"]["refusal_category"] =
                serde_json::json!("reasoning_extraction");
            lines.push(format!("{end}\n"));
            ndjson(lines)
        }

        Behavior::TruncateAfter { text, chunks } => {
            // Ends without a finish_reason, as a dropped upstream would.
            let lines: Vec<String> = chunk_text(&text)
                .iter()
                .take(chunks)
                .map(|piece| format!("{}\n", chunk_json(piece, None)))
                .collect();
            ndjson(lines)
        }
    }
}

async fn completions(
    State(state): State<Arc<GatewayInner>>,
    Json(request): Json<serde_json::Value>,
) -> Response {
    state.seen.lock().unwrap().push(request);
    let behavior = state.behavior.lock().unwrap().clone();

    let text = match behavior {
        Behavior::Reply(text) => text,
        Behavior::ReplyCosting { text, .. } => text,
        Behavior::Refuse { text, .. } => text,
        Behavior::ToolThenReply { reply, .. } => reply,
        Behavior::LoadThenToolThenReply { reply, .. } => reply,
        Behavior::AlwaysToolCall { content, .. } => content,
        Behavior::TruncatedToolCall { .. } => String::new(),
        Behavior::ToolThenStopped { .. } | Behavior::ToolThenCapped { .. } => String::new(),
        Behavior::ToolThenSteer { reply, .. } => reply,
        Behavior::TextThenSteer { reply, .. } => reply,
        Behavior::TruncateAfter { text, .. } => text,
        Behavior::Status(code, message) => return (code, message).into_response(),
        Behavior::MalformedReply => return malformed_reply(),
        Behavior::Hang => {
            std::future::pending::<()>().await;
            unreachable!()
        }
        Behavior::HoldThenReply(text) => {
            state.arrived.notify_one();
            state.released.notified().await;
            text
        }
    };

    Json(serde_json::json!({
        "id": "chatcmpl-fake",
        "object": "chat.completion",
        "created": 0,
        "model": "fake",
        "choices": [{
            "index": 0,
            "message": { "role": "assistant", "content": text },
            "finish_reason": "stop",
        }],
        "usage": { "prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2 },
    }))
    .into_response()
}

fn ndjson(lines: Vec<String>) -> Response {
    let stream = futures::stream::iter(
        lines
            .into_iter()
            .map(|line| Ok::<_, std::io::Error>(axum::body::Bytes::from(line))),
    );
    (
        [(axum::http::header::CONTENT_TYPE, "application/x-ndjson")],
        Body::from_stream(stream),
    )
        .into_response()
}

fn malformed_reply() -> axum::response::Response {
    (
        StatusCode::BAD_GATEWAY,
        [(
            outturn::gateway::FAILURE_HEADER,
            outturn::gateway::MALFORMED_REPLY,
        )],
        // What the gateway says for one, built the way it builds it, so a test
        // passing the message on checks the words a person would see.
        outturn::gateway::failure_message(Some(
            &outturn::gateway::llm::provider::ProviderError::Upstream {
                status: Some(500),
                detail: "500: Failed to parse tool call arguments as JSON".into(),
            },
        )),
    )
        .into_response()
}
