//! Daily token caps, from the setting to the held conversation: what is
//! counted, how far concurrent turns can go past a cap, what a lost call
//! leaves behind, and what lifting a cap's hold does and does not lift. The
//! gateway here is the real one over a scripted provider. See docs/usage.md.

use super::*;
use outturn::caps::{self, Admission, Estimate};
use outturn::gateway::llm::provider::{LlmProvider, Provider, ProviderError};
use outturn::inhibitor::{
    InhibitorStore as _, PostgresInhibitorStore, Scope, Strength, TakeInhibitor,
};
use outturn::time::{SignedDuration, Timestamp};

/// A class of traffic with no chain, so the gateway asks the provider the test
/// gave it.
const TRAFFIC: &str = "caps-test";

/// A workspace with an admin, the platform's operator, and an agent.
struct Space {
    acme: Uuid,
    admin: String,
    root: String,
    agent: Uuid,
}

fn id_in(body: &str) -> Uuid {
    serde_json::from_str::<Value>(body).expect("json")["id"]
        .as_str()
        .unwrap_or_else(|| panic!("no id: {body}"))
        .parse()
        .expect("uuid")
}

async fn a_space(h: &Harness) -> Space {
    let acme = h.make_workspace("Acme", "acme").await;
    let admin = h
        .login_as("admin@acme.example", None, Some((acme, "admin")))
        .await;
    let root = h
        .login_as(
            "root@example.com",
            Some(Role::SystemAdmin),
            Some((acme, "admin")),
        )
        .await;
    let (_, body) = h
        .post("/v1/agents", Some(&admin), r#"{"name":"A","slug":"a"}"#)
        .await;
    Space {
        acme,
        admin,
        root,
        agent: id_in(&body),
    }
}

async fn a_session(h: &Harness, s: &Space, agent: Uuid) -> Uuid {
    let (status, body) = h
        .post(
            "/v1/agent-sessions",
            Some(&s.admin),
            &serde_json::json!({ "agent_id": agent, "title": "Named" }).to_string(),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    id_in(&body)
}

async fn put(h: &Harness, uri: &str, token: &str, value: Value) -> StatusCode {
    let req = Request::builder()
        .method("PUT")
        .uri(uri)
        .header("authorization", format!("Bearer {token}"))
        .header("content-type", "application/json")
        .body(Body::from(
            serde_json::json!({ "value": value }).to_string(),
        ))
        .expect("request");
    h.send(req).await.0
}

/// Sets the workspace's cap, as the operator.
async fn cap_workspace(h: &Harness, s: &Space, tokens: u64) {
    let status = put(
        h,
        &format!("/v1/workspaces/{}/settings/workspace_daily_tokens", s.acme),
        &s.root,
        tokens.into(),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
}

/// Writes a finished call's ledger row, as the API does when one is reported.
async fn spend(pool: &PgPool, s: &Space, agent: Uuid, session: Uuid, tokens: [i32; 4]) {
    spend_thinking(pool, s, agent, session, tokens, 0).await
}

/// The same for a call `reasoning` of whose completion tokens were thinking.
async fn spend_thinking(
    pool: &PgPool,
    s: &Space,
    agent: Uuid,
    session: Uuid,
    tokens: [i32; 4],
    reasoning: i32,
) {
    let [prompt, completion, cache_read, cache_write] = tokens;
    outturn::api::usage::UsageStore::record(
        &outturn::api::usage::PostgresUsageStore::new(pool.clone()),
        outturn::api::usage::RecordUsage {
            call_key: Uuid::now_v7(),
            workspace_id: s.acme,
            agent_id: Some(agent),
            session_id: Some(session),
            user_id: None,
            account: None,
            reply_id: None,
            job_id: None,
            round: 0,
            traffic_type: TRAFFIC.into(),
            endpoint: "scripted".into(),
            model: "scripted".into(),
            credential_owner: "operator".into(),
            fallback: "none".into(),
            prompt_tokens: prompt,
            completion_tokens: completion,
            cache_read_tokens: cache_read,
            cache_write_tokens: cache_write,
            reasoning_tokens: reasoning,
            usage_source: outturn::api::usage::UsageSource::Reported,
            provider_usage: None,
            service_tier: None,
            reservation: None,
        },
    )
    .await
    .expect("ledger row");
}

const SMALL: Estimate = Estimate {
    input: 10,
    output: 10,
};

async fn admit(pool: &PgPool, s: &Space, session: Uuid, now: Timestamp) -> Admission {
    caps::admit(pool, s.acme, session, TRAFFIC, SMALL, now)
        .await
        .expect("admit")
}

fn held(admission: Admission) -> String {
    match admission {
        Admission::Held(why) => why,
        other => panic!("not held: {other:?}"),
    }
}

async fn count(pool: &PgPool, table: &str) -> i64 {
    sqlx::query_scalar(sqlx::AssertSqlSafe(format!("select count(*) from {table}")))
        .fetch_one(pool)
        .await
        .expect("count")
}

/// Answers every call with one word.
#[derive(Clone, Default)]
struct Scripted {
    /// What it reports a call cost; nothing where it reports nothing.
    usage: Option<Value>,
    /// Whether it answers a call that does not stream, too.
    buffered: bool,
    /// Where set, a stream stays open after its first words until told to end.
    open_until: Option<Arc<tokio::sync::Notify>>,
    /// Whether a stream declines in place of finishing.
    refuses: bool,
    /// Whether a stream fails after its first words.
    breaks: bool,
}

impl Scripted {
    /// One that reports this many input tokens for every call.
    fn costing(tokens: i32) -> Self {
        Self {
            usage: Some(serde_json::json!({
                "prompt_tokens": tokens, "completion_tokens": 0, "total_tokens": tokens,
            })),
            ..Self::default()
        }
    }

    fn usage(&self) -> Option<outturn::llm::Usage> {
        self.usage
            .clone()
            .map(|u| serde_json::from_value(u).expect("usage"))
    }
}

#[async_trait::async_trait]
impl LlmProvider for Scripted {
    fn provider(&self) -> Provider {
        Provider::Mock
    }

    async fn chat_completion(
        &self,
        _: &outturn::llm::ChatCompletionRequest,
    ) -> Result<outturn::llm::ChatCompletionResponse, ProviderError> {
        if !self.buffered {
            return Err(ProviderError::Unavailable);
        }
        let mut response: outturn::llm::ChatCompletionResponse =
            serde_json::from_value(serde_json::json!({
                "id": "c", "object": "chat.completion", "created": 0, "model": "scripted",
                "choices": [{
                    "index": 0,
                    "message": { "role": "assistant", "content": "Hello" },
                    "finish_reason": "stop",
                }],
            }))
            .expect("response");
        response.usage = self.usage();
        Ok(response)
    }

    async fn chat_completion_stream(
        &self,
        _: &outturn::llm::ChatCompletionRequest,
    ) -> Result<
        futures::stream::BoxStream<'static, Result<outturn::llm::StreamChunk, ProviderError>>,
        ProviderError,
    > {
        use futures::StreamExt;
        let chunk = outturn::llm::StreamChunk {
            id: "scripted".into(),
            object: "chat.completion.chunk".into(),
            created: 0,
            model: "scripted".into(),
            choices: vec![outturn::llm::StreamChoice {
                index: 0,
                delta: outturn::llm::Delta {
                    content: Some("Hello".into()),
                    refusal: self.refuses.then(|| "No.".into()),
                    ..Default::default()
                },
                finish_reason: (!self.breaks && !self.refuses).then(|| "stop".into()),
            }],
            usage: self.usage(),
            service_tier: None,
        };
        let open_until = self.open_until.clone();
        let breaks = self.breaks;
        let end = futures::stream::once(async move {
            if let Some(told) = open_until {
                told.notified().await;
            }
            breaks.then_some(Err(ProviderError::Unavailable))
        })
        .filter_map(std::future::ready);
        Ok(futures::stream::iter([Ok(chunk)]).chain(end).boxed())
    }

    fn endpoint(&self) -> String {
        "scripted".into()
    }
}

/// The real gateway, over this database and a provider whose calls cost five
/// tokens.
fn gateway(h: &Harness, pool: PgPool) -> axum::Router {
    gateway_over(h, pool, Scripted::costing(5))
}

fn gateway_over(h: &Harness, pool: PgPool, provider: Scripted) -> axum::Router {
    let validator = TokenValidator::new(&h.public_key, outturn::auth::AUDIENCE_GATEWAY)
        .expect("gateway validator");
    outturn::gateway::routes(Arc::new(
        outturn::gateway::GatewayState::new(vec![Arc::new(provider)], validator).with_health(pool),
    ))
}

fn turn_token(h: &Harness, s: &Space, session: Uuid) -> String {
    h.minter
        .mint_turn(
            session,
            s.acme,
            outturn::egress::commit::empty_root(),
            outturn::egress::gate::Gates::none().root(s.acme),
            None,
        )
        .expect("token")
}

fn model_request(route: &str, token: &str) -> Request<Body> {
    Request::post(route)
        .header("authorization", format!("Bearer {token}"))
        .header("content-type", "application/json")
        .header(outturn::protocol::TRAFFIC_HEADER, TRAFFIC)
        .body(Body::from(
            r#"{"model":"m","messages":[{"role":"user","content":"hi"}]}"#,
        ))
        .unwrap()
}

/// Asks the gateway for a model call. The reservation it named, and its body.
async fn call(app: &axum::Router, route: &str, token: &str) -> (StatusCode, Option<Uuid>, String) {
    let request = model_request(route, token);
    let response = app.clone().oneshot(request).await.expect("response");
    let status = response.status();
    let reservation = outturn::protocol::reservation_in(response.headers());
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body");
    (
        status,
        reservation,
        String::from_utf8_lossy(&bytes).into_owned(),
    )
}

const STREAM: &str = "/v1/chat/completions/stream";

/// With no cap set a call is answered as it always was: nothing is set aside,
/// nothing is named on the response, and no hold is taken however much is used.
#[tokio::test]
async fn with_no_cap_nothing_is_counted_or_held() {
    let h = harness_or_skip!();
    let s = a_space(&h).await;
    let session = a_session(&h, &s, s.agent).await;
    let pool = &h.db.pool;
    spend(pool, &s, s.agent, session, [i32::MAX, 0, 0, 0]).await;

    let app = gateway(&h, pool.clone());
    let (status, reservation, body) = call(&app, STREAM, &turn_token(&h, &s, session)).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("Hello"), "{body}");
    assert!(!body.contains("outturn"), "{body}");
    assert_eq!(reservation, None);
    assert_eq!(
        admit(pool, &s, session, Timestamp::now()).await,
        Admission::Uncapped
    );
    caps::enforce(pool, s.acme, s.agent, Timestamp::now())
        .await
        .unwrap();
    assert_eq!(count(pool, "token_reservations").await, 0);
    assert_eq!(count(pool, "inhibitors").await, 0);
    finish!(h);
}

/// Input, output and cache writes count, and cache reads do not. An agent's
/// cap counts that agent alone and holds that agent alone.
#[tokio::test]
async fn an_agents_cap_counts_and_holds_that_agent_only() {
    let h = harness_or_skip!();
    let s = a_space(&h).await;
    let (_, body) = h
        .post("/v1/agents", Some(&s.admin), r#"{"name":"B","slug":"b"}"#)
        .await;
    let other = id_in(&body);
    let mine = a_session(&h, &s, s.agent).await;
    let theirs = a_session(&h, &s, other).await;
    let pool = &h.db.pool;
    let now = Timestamp::now();

    // The workspace's value is each agent's default, and an agent's own
    // replaces it.
    let own = format!("/v1/agents/{}/settings/agent_daily_tokens", s.agent);
    assert_eq!(
        put(&h, "/v1/settings/agent_daily_tokens", &s.admin, 1.into()).await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        put(&h, &own, &s.admin, 1000.into()).await,
        StatusCode::NO_CONTENT
    );

    spend(pool, &s, s.agent, mine, [300, 300, 1_000_000, 300]).await;
    let Admission::Reserved(id) = admit(pool, &s, mine, now).await else {
        panic!("900 of 1,000 is under the cap");
    };
    caps::settle(pool, s.acme, id).await.unwrap();

    spend(pool, &s, s.agent, mine, [0, 0, 0, 100]).await;
    let why = held(admit(pool, &s, mine, now).await);
    assert!(
        why.contains("this agent") && why.contains("1,000 tokens used today"),
        "{why}"
    );
    assert!(why.contains("lifts at 00:00 UTC on"), "{why}");

    // The other agent has used nothing, so its own cap of one token allows it.
    assert!(matches!(
        admit(pool, &s, theirs, now).await,
        Admission::Reserved(_)
    ));
    let scope: (String, Option<Uuid>) =
        sqlx::query_as("select level, agent_id from inhibitors where held_by = $1")
            .bind(caps::HOLDER)
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(scope, ("agent".to_string(), Some(s.agent)));
    finish!(h);
}

/// The workspace's cap is the operator's until it is handed over, and never an
/// agent's.
#[tokio::test]
async fn a_workspaces_cap_is_the_operators_unless_handed_over() {
    let h = harness_or_skip!();
    let s = a_space(&h).await;
    let own = "/v1/settings/workspace_daily_tokens";
    assert_eq!(
        put(&h, own, &s.admin, 5.into()).await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        put(
            &h,
            "/v1/platform/settings/daily_tokens_set_by",
            &s.root,
            "workspace".into()
        )
        .await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        put(&h, own, &s.admin, 5.into()).await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        put(
            &h,
            &format!("/v1/agents/{}/settings/workspace_daily_tokens", s.agent),
            &s.admin,
            5.into()
        )
        .await,
        StatusCode::BAD_REQUEST
    );
    finish!(h);
}

/// Eight turns at once, each calling until it is refused, on estimates far
/// below what a call costs. The total goes past the cap by no more than one
/// call each, and every call that started did so under it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_turns_overshoot_a_cap_by_at_most_one_call_each() {
    const TURNS: i64 = 8;
    const CAP: i64 = 20_000;
    const COST: i32 = 3_000;

    let h = harness_or_skip!();
    let s = Arc::new(a_space(&h).await);
    cap_workspace(&h, &s, CAP as u64).await;
    let app = gateway(&h, h.db.pool.clone());
    let together = Arc::new(tokio::sync::Barrier::new(TURNS as usize));

    let mut turns = tokio::task::JoinSet::new();
    for _ in 0..TURNS {
        let session = a_session(&h, &s, s.agent).await;
        let token = turn_token(&h, &s, session);
        let (app, s, pool, together) = (
            app.clone(),
            Arc::clone(&s),
            h.db.pool.clone(),
            Arc::clone(&together),
        );
        turns.spawn(async move {
            let mut calls = 0;
            // Every turn has its first call in flight before any is recorded.
            loop {
                let (status, reservation, body) = call(&app, STREAM, &token).await;
                assert_eq!(status, StatusCode::OK, "{body}");
                if calls == 0 {
                    together.wait().await;
                }
                if body.contains("\"suspended\":true") {
                    assert!(!body.contains("Hello"), "{body}");
                    return calls;
                }
                let reservation = reservation.expect("a capped call names its reservation");
                spend(&pool, &s, s.agent, session, [COST, 0, 0, 0]).await;
                caps::settle(&pool, s.acme, reservation).await.unwrap();
                calls += 1;
            }
        });
    }
    let calls: i64 = turns.join_all().await.into_iter().map(i64::from).sum();

    let used = calls * i64::from(COST);
    assert!(used >= CAP, "turns were held at {used}, under the cap");
    assert!(
        used < CAP + TURNS * i64::from(COST),
        "{used} used of {CAP}: more than one call each past the cap"
    );
    assert_eq!(count(&h.db.pool, "token_reservations").await, 0);
    assert_eq!(count(&h.db.pool, "inhibitors").await, 1, "one hold, shared");
    finish!(h);
}

/// What is set aside for calls in flight counts, so a second call is refused
/// while the first may take the total to the cap, and the reason says so.
///
/// The reason standing afterwards is about the calls as they turned out.
#[tokio::test]
async fn calls_in_flight_count_against_the_cap() {
    let h = harness_or_skip!();
    let s = a_space(&h).await;
    let session = a_session(&h, &s, s.agent).await;
    cap_workspace(&h, &s, 20).await;
    let now = Timestamp::now();

    let Admission::Reserved(first) = admit(&h.db.pool, &s, session, now).await else {
        panic!("nothing was used yet");
    };
    let why = held(admit(&h.db.pool, &s, session, now).await);
    assert!(why.contains("20 set aside for calls in progress"), "{why}");

    // Another call is recorded meanwhile. The hold says what is used now, not
    // what was when it was taken.
    let second = a_session(&h, &s, s.agent).await;
    spend(&h.db.pool, &s, s.agent, second, [15, 0, 0, 0]).await;
    assert_eq!(caps::review(&h.db.pool, now).await.unwrap(), 0);
    let said: String = sqlx::query_scalar("select reason from inhibitors")
        .fetch_one(&h.db.pool)
        .await
        .unwrap();
    assert!(said.contains("15 tokens used today"), "{said}");
    cap_workspace(&h, &s, 30).await;

    // Settled for less than was set aside, the total is under the cap again.
    spend(&h.db.pool, &s, s.agent, session, [5, 0, 0, 0]).await;
    caps::settle(&h.db.pool, s.acme, first).await.unwrap();
    assert_eq!(caps::review(&h.db.pool, now).await.unwrap(), 1);
    assert_eq!(count(&h.db.pool, "inhibitors").await, 0);
    finish!(h);
}

/// A gateway lost mid-call never settles or renews its reservation. It counts
/// until it expires and not after, and the review then deletes it.
#[tokio::test]
async fn a_reservation_left_by_a_crash_stops_counting_when_it_expires() {
    let h = harness_or_skip!();
    let s = a_space(&h).await;
    let session = a_session(&h, &s, s.agent).await;
    cap_workspace(&h, &s, 20).await;
    let pool = &h.db.pool;
    let now = Timestamp::now();

    let Admission::Reserved(lost) = admit(pool, &s, session, now).await else {
        panic!("nothing was used yet");
    };
    let left = async || -> Vec<Uuid> {
        sqlx::query_scalar("select id from token_reservations")
            .fetch_all(pool)
            .await
            .unwrap()
    };
    // Moves its expiry, in place of waiting for it.
    let expires_in = async |seconds: f64| {
        sqlx::query("update token_reservations set expires_at = now() + make_interval(secs => $1)")
            .bind(seconds)
            .execute(pool)
            .await
            .unwrap();
    };
    held(admit(pool, &s, session, now).await);
    assert_eq!(caps::review(pool, now).await.unwrap(), 0);
    assert_eq!(left().await, [lost]);

    // A call still running renews before it lapses, and goes on counting.
    expires_in(-1.0).await;
    caps::renew(pool, lost).await.unwrap();
    held(admit(pool, &s, session, now).await);

    expires_in(-1.0).await;
    assert!(matches!(
        admit(pool, &s, session, now).await,
        Admission::Reserved(_)
    ));
    assert_eq!(
        caps::review(pool, now).await.unwrap(),
        0,
        "held again by the new call"
    );
    let left = left().await;
    assert!(left.len() == 1 && left[0] != lost, "{left:?}");
    finish!(h);
}

/// Whether a reservation has expired is the database's to say. A pod whose
/// clock is wrong by far longer than one lasts neither ends nor extends it.
#[tokio::test]
async fn a_pods_clock_does_not_decide_when_a_reservation_expires() {
    for hours in [-3, 3] {
        let h = harness_or_skip!();
        let s = a_space(&h).await;
        let session = a_session(&h, &s, s.agent).await;
        cap_workspace(&h, &s, 20).await;
        let pool = &h.db.pool;
        let now = Timestamp::now();
        let wrong = now + SignedDuration::from_hours(hours);

        let Admission::Reserved(id) = admit(pool, &s, session, wrong).await else {
            panic!("nothing was used yet");
        };
        let sound: bool = sqlx::query_scalar(
            "select expires_at between now() and now() + interval '10 minutes' \
             from token_reservations where id = $1",
        )
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap();
        assert!(sound, "{hours}: written by the pod's clock");
        held(admit(pool, &s, session, now).await);
        held(admit(pool, &s, session, wrong).await);
        caps::review(pool, wrong).await.unwrap();
        assert_eq!(count(pool, "token_reservations").await, 1, "{hours}");
        finish!(h);
    }
}

/// Lifting a cap's hold deletes that hold and no other. The turn it parked is
/// still held by what else covers it.
#[tokio::test]
async fn lifting_a_caps_hold_leaves_every_other_hold() {
    let h = harness_or_skip!();
    let s = a_space(&h).await;
    let session = a_session(&h, &s, s.agent).await;
    cap_workspace(&h, &s, 100).await;
    let pool = &h.db.pool;
    let now = Timestamp::now();
    spend(pool, &s, s.agent, session, [100, 0, 0, 0]).await;
    held(admit(pool, &s, session, now).await);

    let store = PostgresInhibitorStore::new(pool.clone());
    let mut others = Vec::new();
    for (scope, strength) in [
        (
            Scope::Workspace {
                workspace_id: s.acme,
            },
            Strength::Stopped,
        ),
        (
            Scope::Agent {
                workspace_id: s.acme,
                agent_id: s.agent,
            },
            Strength::Suspended,
        ),
        (
            Scope::Session {
                workspace_id: s.acme,
                session_id: session,
            },
            Strength::Suspended,
        ),
    ] {
        others.push(
            store
                .take(TakeInhibitor {
                    scope,
                    strength,
                    reason: "something else".into(),
                    held_by: Uuid::now_v7().to_string(),
                })
                .await
                .expect("hold")
                .id,
        );
    }

    assert_eq!(caps::review(pool, now).await.unwrap(), 0, "still reached");
    cap_workspace(&h, &s, 101).await;
    assert_eq!(caps::review(pool, now).await.unwrap(), 1);
    let mut left: Vec<Uuid> = sqlx::query_scalar("select id from inhibitors")
        .fetch_all(pool)
        .await
        .unwrap();
    left.sort();
    others.sort();
    assert_eq!(left, others);
    assert_eq!(count(pool, "token_cap_holds").await, 0);
    finish!(h);
}

/// Midnight UTC lifts the hold: the day before it is still held, and at it the
/// day's use starts again from nothing.
#[tokio::test]
async fn a_caps_hold_lifts_at_midnight_utc() {
    let h = harness_or_skip!();
    let s = a_space(&h).await;
    let session = a_session(&h, &s, s.agent).await;
    cap_workspace(&h, &s, 100).await;
    let pool = &h.db.pool;
    spend(pool, &s, s.agent, session, [100, 0, 0, 0]).await;
    // Today as the row has it, whatever the clock has done since.
    let spent_at: Timestamp = sqlx::query_scalar("select occurred_at from usage_ledger")
        .fetch_one(pool)
        .await
        .unwrap();
    held(admit(pool, &s, session, spent_at).await);

    let midnight =
        Timestamp::utc_midnight(spent_at.utc_date()).unwrap() + SignedDuration::from_hours(24);
    let before = midnight - SignedDuration::from_secs(1);
    assert_eq!(caps::review(pool, before).await.unwrap(), 0);
    assert_eq!(caps::review(pool, midnight).await.unwrap(), 1);
    assert!(matches!(
        admit(pool, &s, session, midnight).await,
        Admission::Reserved(_)
    ));
    finish!(h);
}

/// A turn that has been handed to a runtime.
struct Taken {
    /// What the runtime is given as the conversation.
    conversation: Vec<Value>,
    job: Uuid,
    lease: String,
    reply: Uuid,
    token: String,
}

async fn say(h: &Harness, s: &Space, session: Uuid, words: &str) {
    let (status, body) = h
        .post(
            &format!("/v1/agent-sessions/{session}/messages"),
            Some(&s.admin),
            &serde_json::json!({ "content": words }).to_string(),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
}

async fn take(h: &Harness, s: &Space) -> Option<Taken> {
    let (status, body) = h
        .post("/v1/work", Some(&h.runtime_token(s.acme)), "{}")
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let a: Value = serde_json::from_str(&body).unwrap();
    let text = |key: &str| a[key].as_str().unwrap_or_else(|| panic!("{key}: {a}"));
    (!a.is_null()).then(|| Taken {
        conversation: a["conversation"]
            .as_array()
            .unwrap_or_else(|| panic!("no conversation: {a}"))
            .clone(),
        job: text("job_id").parse().unwrap(),
        lease: text("lease_token").into(),
        reply: text("reply_id").parse().unwrap(),
        token: text("gateway_token").into(),
    })
}

/// Whether a runtime asking for work is given none: every turn waiting is
/// refused or parked instead. Ends when none is left to try, rather than when
/// the request gives up asking.
async fn nothing_to_take(h: &Harness, s: &Space) -> bool {
    let tried = async {
        loop {
            let left: bool = sqlx::query_scalar(
                "select exists (select 1 from jobs where kind = 'chat.turn' \
                                and state in ('pending', 'running'))",
            )
            .fetch_one(&h.db.pool)
            .await
            .unwrap();
            if !left {
                return;
            }
            tokio::task::yield_now().await;
        }
    };
    tokio::select! {
        taken = take(h, s) => taken.is_none(),
        _ = tried => true,
    }
}

async fn report(h: &Harness, s: &Space, turn: &Taken, events: &[Value]) {
    let lines: String = events.iter().map(|e| format!("{e}\n")).collect();
    let req = Request::builder()
        .method("POST")
        .uri(format!("/v1/work/{}/events", turn.job))
        .header(
            "authorization",
            format!("Bearer {}", h.runtime_token(s.acme)),
        )
        .header(outturn::api::work::LEASE_HEADER, &turn.lease)
        .body(Body::from(lines))
        .expect("request");
    let (status, body) = h.send(req).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
}

fn done(content: &str, held: Option<&str>) -> Value {
    serde_json::json!({
        "kind": "done", "content": content, "prompt_tokens": 0, "completion_tokens": 0,
        "held": held, "suspended": held.is_some(),
    })
}

async fn job_state(pool: &PgPool, job: Uuid) -> String {
    sqlx::query_scalar("select state from jobs where id = $1")
        .bind(job)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// A turn that meets the cap partway, from the gateway's refusal to the reader.
/// Its call is settled as it is recorded; the turn is parked, not failed, and
/// the session is not latched; the reader is told which cap and until when,
/// live and on a reload; and once the cap is raised the turn carries on, with
/// the message it had taken offered to it again.
#[tokio::test]
async fn a_turn_that_meets_a_cap_is_held_and_carries_on() {
    let h = harness_or_skip!();
    let s = a_space(&h).await;
    let session = a_session(&h, &s, s.agent).await;
    let pool = &h.db.pool;
    cap_workspace(&h, &s, 1000).await;
    say(&h, &s, session, "one").await;
    let turn = take(&h, &s).await.expect("a turn");
    let app = gateway(&h, pool.clone());

    let (_, reservation, body) = call(&app, STREAM, &turn.token).await;
    assert!(body.contains("Hello"), "{body}");
    let reservation = reservation.expect("a reservation");

    // A message sent meanwhile was handed over on that call.
    say(&h, &s, session, "two").await;
    let taken = outturn::gateway::routing::take_pending(pool, session, turn.reply)
        .await
        .unwrap();
    assert_eq!(taken.len(), 1);

    let usage = serde_json::json!({
        "kind": "usage", "round": 0, "endpoint": "scripted", "model": "scripted",
        "paid_by": "operator", "prompt_tokens": 1200, "completion_tokens": 0,
        "cache_read_tokens": 0, "cache_write_tokens": 0, "reasoning_tokens": 0,
        "reservation": reservation, "provider_usage": {},
    });
    // The runtime reports as it goes; here the call is recorded first, so the
    // next one finds the cap reached.
    spend(pool, &s, s.agent, session, [1000, 0, 0, 0]).await;
    let (status, none, body) = call(&app, STREAM, &turn.token).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(none, None);
    let line: Value = serde_json::from_str(body.trim()).expect("one line");
    assert_eq!(line["outturn"]["cancelled"], true);
    assert_eq!(line["outturn"]["suspended"], true);
    let why = line["outturn"]["held"].as_str().expect("why").to_string();
    assert!(why.contains("daily token cap for this workspace"), "{why}");

    report(
        &h,
        &s,
        &turn,
        &[
            usage,
            serde_json::json!({"kind": "delta", "idx": 0, "text": "Hello"}),
            done("Hello", Some(&why)),
        ],
    )
    .await;
    assert_eq!(count(pool, "token_reservations").await, 0, "settled");
    assert_eq!(job_state(pool, turn.job).await, "parked");
    let latched: bool =
        sqlx::query_scalar("select stopped_at is not null from agent_sessions where id = $1")
            .bind(session)
            .fetch_one(pool)
            .await
            .unwrap();
    assert!(!latched);

    let told: Vec<(String, Value)> = sqlx::query_as(
        "select kind, payload from events where session_id = $1 \
         and kind in ('chat.held', 'chat.error')",
    )
    .bind(session)
    .fetch_all(pool)
    .await
    .unwrap();
    assert_eq!(told.len(), 1, "{told:?}");
    assert_eq!(told[0].0, "chat.held");
    assert_eq!(told[0].1["message"], why.as_str());
    assert_eq!(told[0].1["resumable"], true);
    assert_eq!(told[0].1["capped_only"], true);

    let history = format!("/v1/agent-sessions/{session}/messages");
    let (_, body) = h.get(&history, Some(&s.admin)).await;
    let read: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(read["capped"], why.as_str(), "{body}");
    assert_eq!(read["capped_only"], true);

    // The panel of holds says who holds it in words.
    let (_, body) = h.get("/v1/inhibitors", Some(&s.admin)).await;
    assert!(body.contains("a daily token cap"), "{body}");

    // The second message's own turn is refused before it starts, and parked.
    assert!(nothing_to_take(&h, &s).await);

    cap_workspace(&h, &s, 1_000_000).await;
    assert_eq!(caps::review(pool, Timestamp::now()).await.unwrap(), 1);
    let (_, body) = h.get(&history, Some(&s.admin)).await;
    let read: Value = serde_json::from_str(&body).unwrap();
    assert!(read.get("capped").is_none(), "{body}");

    let again = take(&h, &s).await.expect("the turn carries on");
    assert_eq!(again.job, turn.job);
    assert_ne!(again.reply, turn.reply, "what it had said is kept");
    let taken = outturn::gateway::routing::take_pending(pool, session, again.reply)
        .await
        .unwrap();
    assert_eq!(taken.len(), 1, "the message was lost with the refused call");
    finish!(h);
}

/// A conversation that something else holds as well is not said to be held by
/// a cap alone, live or on a reload: more tokens would not start it again.
#[tokio::test]
async fn a_cap_under_another_hold_is_not_the_only_one() {
    let h = harness_or_skip!();
    let s = a_space(&h).await;
    let session = a_session(&h, &s, s.agent).await;
    let pool = &h.db.pool;
    cap_workspace(&h, &s, 100).await;
    spend(pool, &s, s.agent, session, [100, 0, 0, 0]).await;
    PostgresInhibitorStore::new(pool.clone())
        .take(TakeInhibitor {
            scope: Scope::Agent {
                workspace_id: s.acme,
                agent_id: s.agent,
            },
            strength: Strength::Suspended,
            reason: "something else".into(),
            held_by: Uuid::now_v7().to_string(),
        })
        .await
        .expect("hold");
    say(&h, &s, session, "one").await;
    assert!(nothing_to_take(&h, &s).await);

    let told: Value = sqlx::query_scalar(
        "select payload from events where session_id = $1 and kind = 'chat.held'",
    )
    .bind(session)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(told["capped_only"], false, "{told}");
    let (_, body) = h
        .get(
            &format!("/v1/agent-sessions/{session}/messages"),
            Some(&s.admin),
        )
        .await;
    let read: Value = serde_json::from_str(&body).unwrap();
    assert!(read["capped"].is_string(), "{body}");
    assert_eq!(read["capped_only"], false);
    finish!(h);
}

/// A cap's hold can lift between a call being refused and the turn being
/// parked. The turn is given back at once rather than parked under nothing.
#[tokio::test]
async fn a_turn_parked_after_its_hold_lifted_is_given_back() {
    let h = harness_or_skip!();
    let s = a_space(&h).await;
    let session = a_session(&h, &s, s.agent).await;
    say(&h, &s, session, "one").await;
    let turn = take(&h, &s).await.expect("a turn");
    report(&h, &s, &turn, &[done("", Some("a cap since lifted"))]).await;
    assert_eq!(job_state(&h.db.pool, turn.job).await, "pending");
    finish!(h);
}

/// The route that does not stream says a hold as a hold, marked apart from a
/// provider's failure.
#[tokio::test]
async fn a_buffered_call_over_the_cap_is_marked_as_held() {
    let h = harness_or_skip!();
    let s = a_space(&h).await;
    let session = a_session(&h, &s, s.agent).await;
    let app = gateway(&h, h.db.pool.clone());
    let token = turn_token(&h, &s, session);
    cap_workspace(&h, &s, 100).await;

    // No provider answered this one, so nothing stays set aside for it.
    let (status, _, _) = call(&app, "/v1/chat/completions", &token).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY);
    assert_eq!(count(&h.db.pool, "token_reservations").await, 0);

    spend(&h.db.pool, &s, s.agent, session, [100, 0, 0, 0]).await;
    let (status, _, body) = call(&app, "/v1/chat/completions", &token).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert!(body.contains("100 tokens used today"), "{body}");
    finish!(h);
}

/// A gateway that cannot reach the database answers a running turn's calls,
/// and logs at error that caps are not being checked.
#[tokio::test]
async fn an_unreachable_database_lets_the_call_go_ahead_and_says_so() {
    let h = harness_or_skip!();
    let s = a_space(&h).await;
    let session = a_session(&h, &s, s.agent).await;
    let token = turn_token(&h, &s, session);
    // Closed, so every query on it fails at once.
    let gone = sqlx::postgres::PgPoolOptions::new()
        .connect_lazy("postgres://nobody@127.0.0.1:1/gone_test")
        .unwrap();
    gone.close().await;
    let app = gateway(&h, gone);

    let (status, _, body) = call(&app, STREAM, &token).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("Hello"), "{body}");
    let logged = String::from_utf8(ledger_log().lock().unwrap().clone()).unwrap();
    assert!(
        logged.lines().any(|line| line.contains("ERROR")
            && line.contains("daily token caps are not being checked")
            && line.contains(&session.to_string())),
        "{logged}"
    );
    finish!(h);
}

/// Makes writing a ledger row fail until `attempts` have been made, or, on any
/// attempt, where the call's reservation has already gone.
async fn fail_the_ledger_until(pool: &PgPool, attempts: i64) {
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "create sequence ledger_attempts; \
         create function refuse_a_row() returns trigger language plpgsql as $$ begin \
             if nextval('ledger_attempts') < {attempts} \
                 or not exists (select 1 from token_reservations) then \
                 raise exception 'the ledger is not taking rows'; \
             end if; \
             return new; \
         end $$; \
         create trigger refuse_a_row before insert on usage_ledger \
             for each row execute function refuse_a_row();"
    )))
    .execute(pool)
    .await
    .expect("trigger");
}

/// Runs one capped call of a turn and reports its usage against a ledger that
/// refuses rows until `attempts` have been made. Returns the reservation.
async fn report_a_call_when_the_ledger_fails(h: &Harness, s: &Space, attempts: i64) -> Uuid {
    let session = a_session(h, s, s.agent).await;
    let pool = &h.db.pool;
    cap_workspace(h, s, 1_000_000).await;
    say(h, s, session, "one").await;
    let turn = take(h, s).await.expect("a turn");
    let app = gateway(h, pool.clone());
    let (_, reservation, _) = call(&app, STREAM, &turn.token).await;
    let reservation = reservation.expect("a reservation");

    fail_the_ledger_until(pool, attempts).await;
    let usage = serde_json::json!({
        "kind": "usage", "call_key": Uuid::now_v7(), "round": 0, "endpoint": "scripted",
        "model": "scripted", "paid_by": "operator", "prompt_tokens": 1200,
        "completion_tokens": 0, "cache_read_tokens": 0, "cache_write_tokens": 0,
        "reasoning_tokens": 0, "reservation": reservation, "provider_usage": {},
    });
    report(h, s, &turn, &[usage, done("Hello", None)]).await;
    reservation
}

/// A ledger row written on a second attempt settles its reservation, which was
/// still there when that attempt was made.
#[tokio::test]
async fn a_reservation_is_settled_once_a_retried_row_is_written() {
    let h = harness_or_skip!();
    let s = a_space(&h).await;
    report_a_call_when_the_ledger_fails(&h, &s, 2).await;
    assert_eq!(count(&h.db.pool, "usage_ledger").await, 1);
    assert_eq!(count(&h.db.pool, "token_reservations").await, 0);
    finish!(h);
}

/// A call whose ledger row is never written goes on counting by its
/// reservation until midnight, and not after.
#[tokio::test]
async fn a_row_that_is_never_written_leaves_its_call_counted() {
    let h = harness_or_skip!();
    let s = a_space(&h).await;
    let reservation = report_a_call_when_the_ledger_fails(&h, &s, i64::MAX).await;
    let pool = &h.db.pool;
    assert_eq!(count(pool, "usage_ledger").await, 0);
    assert_eq!(standing(pool).await, (reservation, 5, true));

    caps::review(pool, Timestamp::now()).await.unwrap();
    assert_eq!(count(pool, "token_reservations").await, 1);
    sqlx::query("update token_reservations set expires_at = now()")
        .execute(pool)
        .await
        .unwrap();
    caps::review(pool, Timestamp::now()).await.unwrap();
    assert_eq!(count(pool, "token_reservations").await, 0);
    finish!(h);
}

/// A call's ledger row and its reservation are never both there, or neither:
/// where the reservation cannot be deleted the row is not written, and the next
/// attempt does both.
#[tokio::test]
async fn a_row_is_written_as_its_reservation_goes() {
    let h = harness_or_skip!();
    let s = a_space(&h).await;
    let pool = &h.db.pool;
    sqlx::raw_sql(
        "create sequence settle_attempts; \
         create function refuse_to_settle() returns trigger language plpgsql as $$ begin \
             if nextval('settle_attempts') < 2 then raise exception 'not now'; end if; \
             return old; \
         end $$; \
         create trigger refuse_to_settle before delete on token_reservations \
             for each row execute function refuse_to_settle();",
    )
    .execute(pool)
    .await
    .unwrap();
    report_a_call_when_the_ledger_fails(&h, &s, 1).await;
    assert_eq!(count(pool, "usage_ledger").await, 1);
    assert_eq!(count(pool, "token_reservations").await, 0);
    finish!(h);
}

/// Asks a gateway over `provider` for a stream under a cap. Returns the
/// reservation it names, and its body, unread.
async fn stream_under_a_cap(h: &Harness, provider: Scripted) -> (Uuid, Body) {
    let s = a_space(h).await;
    let session = a_session(h, &s, s.agent).await;
    cap_workspace(h, &s, 1_000_000).await;
    let response = gateway_over(h, h.db.pool.clone(), provider)
        .oneshot(model_request(STREAM, &turn_token(h, &s, session)))
        .await
        .expect("response");
    let id = outturn::protocol::reservation_in(response.headers()).expect("a reservation");
    (id, response.into_body())
}

/// A provider that declines has cost something, and the runtime reports no
/// usage for it.
#[tokio::test]
async fn a_call_a_provider_declined_counts_until_midnight() {
    let h = harness_or_skip!();
    let (id, body) = stream_under_a_cap(
        &h,
        Scripted {
            refuses: true,
            ..Scripted::costing(700)
        },
    )
    .await;
    axum::body::to_bytes(body, usize::MAX)
        .await
        .expect("a refusal is a whole reply");
    assert_eq!(standing(&h.db.pool).await, (id, 700, true));
    finish!(h);
}

/// So has one whose stream breaks partway. It is counted by the time the caller
/// sees the failure, since the caller may try again.
#[tokio::test]
async fn a_call_that_broke_partway_counts_until_midnight() {
    let h = harness_or_skip!();
    let (id, body) = stream_under_a_cap(
        &h,
        Scripted {
            breaks: true,
            ..Scripted::costing(700)
        },
    )
    .await;
    axum::body::to_bytes(body, usize::MAX)
        .await
        .expect_err("the stream broke");
    assert_eq!(standing(&h.db.pool).await, (id, 700, true));
    finish!(h);
}

/// And one a runtime stopped reading. Nobody is waiting on that one, so it is
/// counted shortly afterwards; were it never counted, this would not end.
#[tokio::test]
async fn a_call_nobody_read_to_the_end_counts_until_midnight() {
    let h = harness_or_skip!();
    let (id, body) = stream_under_a_cap(
        &h,
        Scripted {
            open_until: Some(Arc::default()),
            ..Scripted::costing(700)
        },
    )
    .await;
    let mut body = body.into_data_stream();
    futures::StreamExt::next(&mut body)
        .await
        .expect("the first words")
        .unwrap();
    drop(body);
    while standing(&h.db.pool).await != (id, 700, true) {
        tokio::task::yield_now().await;
    }
    finish!(h);
}

/// What the gateway counts of a call's reported usage is what the ledger counts
/// of the same call: each kind of token in or out of both. Thinking is part of
/// the completion count, so it counts once and is not added again.
#[tokio::test]
async fn the_gateway_and_the_ledger_count_the_same_tokens() {
    let h = harness_or_skip!();
    let s = a_space(&h).await;
    let session = a_session(&h, &s, s.agent).await;
    let pool = &h.db.pool;
    // A digit for each kind, so a sum says which are in it. Of the 20 completion
    // tokens 7 are thinking, and a sum that added them again would end in 8.
    let (prompt, completion, read, written) = (1, 20, 300, 4_000);
    let reasoning = 7;
    let usage: outturn::llm::Usage = serde_json::from_value(serde_json::json!({
        "prompt_tokens": prompt, "completion_tokens": completion, "total_tokens": 4_321,
        "prompt_tokens_details": { "cached_tokens": read, "cache_creation_tokens": written },
        "completion_tokens_details": { "reasoning_tokens": reasoning },
    }))
    .unwrap();
    assert_eq!(caps::counted(&usage), 4_021);

    spend_thinking(
        pool,
        &s,
        s.agent,
        session,
        [prompt, completion, read, written],
        reasoning,
    )
    .await;
    cap_workspace(&h, &s, 1).await;
    let why = held(admit(pool, &s, session, Timestamp::now()).await);
    assert!(why.contains("4,021 tokens used today"), "{why}");
    finish!(h);
}

/// A turn goes on to its next call as soon as the last one ends, before
/// anything is in the ledger. What a call cost is counted from the moment it
/// ends all the same, so each turn passes the cap by one call and no more.
/// Nothing here is recorded or settled until every turn has been refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_call_counts_what_it_cost_before_it_is_in_the_ledger() {
    const TURNS: u64 = 4;
    const CAP: u64 = 60_000;
    // Well above what is set aside for so short a request.
    const COST: u64 = 9_000;

    for route in [STREAM, BUFFERED] {
        let h = harness_or_skip!();
        let s = a_space(&h).await;
        cap_workspace(&h, &s, CAP).await;
        let provider = Scripted {
            buffered: true,
            ..Scripted::costing(COST as i32)
        };
        let app = gateway_over(&h, h.db.pool.clone(), provider);
        let mut turns = tokio::task::JoinSet::new();
        for _ in 0..TURNS {
            let session = a_session(&h, &s, s.agent).await;
            let token = turn_token(&h, &s, session);
            let app = app.clone();
            turns.spawn(async move {
                for calls in 0.. {
                    let (_, reservation, body) = call(&app, route, &token).await;
                    if reservation.is_none() {
                        assert!(body.contains("is reached"), "{body}");
                        return calls;
                    }
                }
                unreachable!()
            });
        }
        let used = COST * turns.join_all().await.into_iter().sum::<u64>();
        assert!(used >= CAP, "{route}: held at {used}, under the cap");
        assert!(
            used < CAP + TURNS * COST,
            "{route}: {used} used of {CAP}: more than one call each past the cap"
        );
        finish!(h);
    }
}

/// The one reservation there is: its tokens, and whether it counts until the
/// database's next midnight UTC.
async fn standing(pool: &PgPool) -> (Uuid, i64, bool) {
    sqlx::query_as(
        "select id, tokens, expires_at = \
             (date_trunc('day', now() at time zone 'utc') + interval '1 day') \
                 at time zone 'utc' \
         from token_reservations",
    )
    .fetch_one(pool)
    .await
    .expect("still counted")
}

const BUFFERED: &str = "/v1/chat/completions";

/// A provider that never says what a call cost is counted by an estimate, which
/// stands until the day is over: nothing else will ever say.
#[tokio::test]
async fn a_call_whose_cost_is_never_reported_counts_until_midnight() {
    for route in [STREAM, BUFFERED] {
        let h = harness_or_skip!();
        let s = a_space(&h).await;
        let session = a_session(&h, &s, s.agent).await;
        let pool = &h.db.pool;
        cap_workspace(&h, &s, 1_000_000).await;
        let silent = Scripted {
            buffered: true,
            ..Scripted::default()
        };
        let app = gateway_over(&h, pool.clone(), silent);
        let (status, reservation, _) = call(&app, route, &turn_token(&h, &s, session)).await;
        assert_eq!(status, StatusCode::OK);
        let (id, tokens, until_midnight) = standing(pool).await;
        assert_eq!(Some(id), reservation);
        // "hi" in and "Hello" out, at four characters to a token.
        assert_eq!(tokens, 3, "{route}");
        assert!(
            until_midnight,
            "{route}: it stops counting before the day ends"
        );

        // So a cap on such a provider is reached.
        cap_workspace(&h, &s, 3).await;
        let (_, refused, body) = call(&app, route, &turn_token(&h, &s, session)).await;
        assert_eq!(refused, None, "{body}");
        finish!(h);
    }
}

/// An unnamed conversation long enough to have something to summarize.
async fn a_long_session(h: &Harness, s: &Space) -> Uuid {
    let (status, body) = h
        .post(
            "/v1/agent-sessions",
            Some(&s.admin),
            &serde_json::json!({ "agent_id": s.agent, "title": "" }).to_string(),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let session = id_in(&body);
    for _ in 0..=outturn::api::chat::summarize::TAIL_MESSAGES {
        say(h, s, session, &"Another line of conversation. ".repeat(10)).await;
        let turn = take(h, s).await.expect("a turn");
        report(h, s, &turn, &[done("ok", None)]).await;
    }
    session
}

/// Runs the job that names a session, against a gateway at `url`.
async fn name(h: &Harness, s: &Space, session: Uuid, url: &str) {
    outturn::api::naming::run_one(
        &reqwest::Client::new(),
        url,
        &h.db.pool,
        &PostgresChatStore::new(h.db.pool.clone()),
        &h.minter,
        &outturn::jobs::Job {
            id: Uuid::now_v7(),
            workspace_id: s.acme,
            kind: outturn::api::naming::NAME.into(),
            payload: serde_json::json!({ "session_id": session }),
            attempts: 1,
            max_attempts: 1,
            lease_token: None,
        },
    )
    .await
    .expect("the naming job");
}

/// Compacts a session, summarizing through a gateway at `url`.
async fn compact(h: &Harness, s: &Space, session: Uuid, url: String) {
    let pool = || h.db.pool.clone();
    outturn::api::worker::Worker {
        pool: pool(),
        agents: h.agents.clone(),
        templates: Arc::new(outturn::api::agent_template::PostgresAgentTemplateStore::new(pool())),
        skills: h.skills.clone(),
        chat: Arc::new(PostgresChatStore::new(pool())),
        usage: Arc::new(outturn::api::usage::PostgresUsageStore::new(pool())),
        settings: Arc::new(outturn::api::settings::PostgresSettingsStore::new(pool())),
        inhibitors: Arc::new(PostgresInhibitorStore::new(pool())),
        actions: Arc::new(outturn::api::actions::PostgresActionStore::new(pool())),
        minter: Some(h.minter.clone()),
        gateway_url: Some(url),
        storage: None,
    }
    .compact(s.acme, session)
    .await
    .expect("compact");
}

/// Naming and compacting a session write a row for a call whose cost was not
/// reported, with zeros that mean nobody knows. Its reservation is what counts,
/// so it is kept; a call whose cost is known is settled.
#[tokio::test]
async fn naming_and_compaction_settle_only_what_was_reported() {
    for reported in [false, true] {
        let h = harness_or_skip!();
        let s = a_space(&h).await;
        let pool = &h.db.pool;
        cap_workspace(&h, &s, 1_000_000).await;

        // Sets tokens aside for each call, as the gateway does.
        let gateway = {
            let (pool, workspace) = (pool.clone(), s.acme);
            axum::Router::new().route(
                BUFFERED,
                axum::routing::post(move || {
                    let pool = pool.clone();
                    async move {
                        let id = Uuid::now_v7();
                        sqlx::query(
                            "insert into token_reservations \
                                 (id, workspace_id, tokens, expires_at) \
                             values ($1, $2, 50, now() + interval '1 hour')",
                        )
                        .bind(id)
                        .bind(workspace)
                        .execute(&pool)
                        .await
                        .unwrap();
                        let mut answer = serde_json::json!({
                            "id": "c", "object": "chat.completion", "created": 0,
                            "model": "test-model",
                            "choices": [{
                                "index": 0,
                                "message": { "role": "assistant", "content": "Hellos" },
                                "finish_reason": "stop",
                            }],
                        });
                        if reported {
                            answer["usage"] = serde_json::json!({
                                "prompt_tokens": 9, "completion_tokens": 1, "total_tokens": 10,
                            });
                        }
                        (
                            [(outturn::protocol::RESERVATION_HEADER, id.to_string())],
                            axum::Json(answer),
                        )
                    }
                }),
            )
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, gateway).await });

        let session = a_long_session(&h, &s).await;
        name(&h, &s, session, &url).await;
        let left = if reported { 0 } else { 1 };
        assert_eq!(count(pool, "token_reservations").await, left);
        compact(&h, &s, session, url).await;
        assert_eq!(count(pool, "usage_ledger").await, 2);
        assert_eq!(count(pool, "token_reservations").await, left * 2);
        finish!(h);
    }
}

/// A gateway with no database checks no cap, and says so once rather than on
/// every call.
#[tokio::test]
async fn a_gateway_with_no_database_says_caps_are_not_checked() {
    let h = harness_or_skip!();
    let s = a_space(&h).await;
    let session = a_session(&h, &s, s.agent).await;
    let validator =
        TokenValidator::new(&h.public_key, outturn::auth::AUDIENCE_GATEWAY).expect("validator");
    let app = outturn::gateway::routes(Arc::new(outturn::gateway::GatewayState::new(
        vec![Arc::new(Scripted::costing(5))],
        validator,
    )));
    for _ in 0..3 {
        let (_, _, body) = call(&app, STREAM, &turn_token(&h, &s, session)).await;
        assert!(body.contains("Hello"), "{body}");
    }
    let logged = String::from_utf8(ledger_log().lock().unwrap().clone()).unwrap();
    let said = logged
        .lines()
        .filter(|line| {
            line.contains("ERROR")
                && line.contains("daily token caps are not being checked")
                && line.contains(&session.to_string())
        })
        .count();
    assert_eq!(said, 1, "{logged}");
    finish!(h);
}

async fn latched(pool: &PgPool, session: Uuid) -> bool {
    sqlx::query_scalar("select stopped_at is not null from agent_sessions where id = $1")
        .bind(session)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// Stops the workspace as its admin does, and returns the hold.
async fn stop(h: &Harness, s: &Space) -> Uuid {
    let (status, body) = h
        .post(
            "/v1/workspace/stop",
            Some(&s.admin),
            r#"{"reason":"stopped by an admin"}"#,
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    id_in(&body)
}

async fn release(h: &Harness, s: &Space, hold: Uuid) {
    let req = Request::builder()
        .method("DELETE")
        .uri(format!("/v1/inhibitors/{hold}"))
        .header("authorization", format!("Bearer {}", s.admin))
        .body(Body::empty())
        .expect("request");
    assert_eq!(h.send(req).await.0, StatusCode::NO_CONTENT);
}

/// A stop over a workspace that has reached its cap is a stop: the sessions it
/// refuses stay stopped until a person says something, whichever of the two
/// lifts first, and whether the turn met the cap before the stop or after it.
#[tokio::test]
async fn a_stop_latches_under_a_cap() {
    for parked_first in [true, false] {
        for stop_lifts_first in [true, false] {
            let case = format!("parked first: {parked_first}, stop first: {stop_lifts_first}");
            let h = harness_or_skip!();
            let s = a_space(&h).await;
            let session = a_session(&h, &s, s.agent).await;
            let pool = &h.db.pool;
            cap_workspace(&h, &s, 100).await;
            spend(pool, &s, s.agent, session, [100, 0, 0, 0]).await;

            let hold = if parked_first {
                say(&h, &s, session, "one").await;
                assert!(nothing_to_take(&h, &s).await);
                assert!(!latched(pool, session).await, "{case}: a cap latched");
                stop(&h, &s).await
            } else {
                let hold = stop(&h, &s).await;
                say(&h, &s, session, "one").await;
                hold
            };
            assert!(nothing_to_take(&h, &s).await, "{case}");
            assert!(
                latched(pool, session).await,
                "{case}: the stop did not latch"
            );

            let lift_cap = async || {
                cap_workspace(&h, &s, 1_000_000).await;
                assert_eq!(caps::review(pool, Timestamp::now()).await.unwrap(), 1);
            };
            if stop_lifts_first {
                release(&h, &s, hold).await;
                assert!(nothing_to_take(&h, &s).await, "{case}");
                lift_cap().await;
            } else {
                lift_cap().await;
                assert!(nothing_to_take(&h, &s).await, "{case}");
                release(&h, &s, hold).await;
            }
            assert!(
                nothing_to_take(&h, &s).await,
                "{case}: it resumed by itself"
            );

            say(&h, &s, session, "carry on").await;
            assert!(
                take(&h, &s).await.is_some(),
                "{case}: nobody can restart it"
            );
            finish!(h);
        }
    }
}

/// A stop taken while a turn was being refused by a cap is not missed: the turn
/// is parked with the stop already in place, and still latches.
#[tokio::test]
async fn a_stop_taken_as_a_cap_parks_a_turn_latches() {
    let h = harness_or_skip!();
    let s = a_space(&h).await;
    let session = a_session(&h, &s, s.agent).await;
    let pool = &h.db.pool;
    cap_workspace(&h, &s, 100).await;
    say(&h, &s, session, "one").await;
    let turn = take(&h, &s).await.expect("a turn");
    spend(pool, &s, s.agent, session, [100, 0, 0, 0]).await;
    let why = held(admit(pool, &s, session, Timestamp::now()).await);
    stop(&h, &s).await;
    report(&h, &s, &turn, &[done("", Some(&why))]).await;
    assert!(nothing_to_take(&h, &s).await);
    assert!(latched(pool, session).await);
    finish!(h);
}

/// What the runtime is given as a conversation, as role and words.
fn lines(turn: &Taken) -> Vec<(String, String)> {
    turn.conversation
        .iter()
        .map(|m| {
            let words = m["parts"]
                .as_array()
                .unwrap_or_else(|| panic!("no parts: {m}"))
                .iter()
                .map(|p| p["text"].as_str().unwrap_or("<call>"))
                .collect();
            (m["role"].as_str().unwrap().to_string(), words)
        })
        .collect()
}

/// A paused turn took two messages. The first was acted on, and is replayed
/// where it was taken; the second reached no model, and is offered again. The
/// conversation ends on something from outside the agent, since some providers
/// refuse one that ends on the agent's own words.
#[tokio::test]
async fn a_resumed_turn_reads_what_it_acted_on_and_is_offered_the_rest() {
    let h = harness_or_skip!();
    let s = a_space(&h).await;
    let session = a_session(&h, &s, s.agent).await;
    let pool = &h.db.pool;
    say(&h, &s, session, "one").await;
    let turn = take(&h, &s).await.expect("a turn");
    let take_one = async |reply: Uuid| {
        let taken = outturn::gateway::routing::take_pending(pool, session, reply)
            .await
            .unwrap();
        assert_eq!(taken.len(), 1, "{taken:?}");
        taken.into_iter().next().unwrap()
    };
    say(&h, &s, session, "book the second room").await;
    let first = take_one(turn.reply).await;
    say(&h, &s, session, "and breakfast").await;
    let second = take_one(turn.reply).await;

    cap_workspace(&h, &s, 100).await;
    spend(pool, &s, s.agent, session, [100, 0, 0, 0]).await;
    let why = held(admit(pool, &s, session, Timestamp::now()).await);
    let delta =
        |idx: i64, text: &str| serde_json::json!({"kind": "delta", "idx": idx, "text": text});
    report(
        &h,
        &s,
        &turn,
        &[
            delta(0, "First room booked."),
            serde_json::json!({"kind": "absorbed", "ids": [first.id]}),
            delta(1, "\n\n"),
            delta(2, "Second room booked."),
            serde_json::json!({"kind": "absorbed", "ids": [second.id]}),
            done("First room booked.\n\nSecond room booked.", Some(&why)),
        ],
    )
    .await;
    // The messages' own turns are tried meanwhile, and wait as well.
    assert!(nothing_to_take(&h, &s).await);
    cap_workspace(&h, &s, 1_000_000).await;
    caps::review(pool, Timestamp::now()).await.unwrap();

    let again = take(&h, &s).await.expect("the turn carries on");
    let read = lines(&again);
    let at = |words: &str| read.iter().position(|(_, said)| said.contains(words));
    let (before, asked, after) = (
        at("First room booked").expect("the first answer"),
        at("book the second room").unwrap_or_else(|| panic!("not in its place: {read:?}")),
        at("Second room booked").expect("the second answer"),
    );
    assert!(before < asked && asked < after, "{read:?}");
    assert_eq!(read[asked].0, "user");
    assert!(
        at("and breakfast").is_none(),
        "read before it is offered: {read:?}"
    );
    let last = read.last().unwrap();
    assert_eq!(last.0, "user", "it ends on the agent's own words: {read:?}");
    assert!(last.1.contains("the platform wrote this"), "{read:?}");

    let offered = outturn::gateway::routing::take_pending(pool, session, again.reply)
        .await
        .unwrap();
    let offered: Vec<&str> = offered.iter().map(|m| m.content.as_str()).collect();
    assert_eq!(offered, ["and breakfast"]);
    finish!(h);
}

/// Pauses a turn in a fresh conversation after one round of words, and returns
/// the conversation.
async fn a_paused_session(h: &Harness, s: &Space) -> Uuid {
    let session = a_session(h, s, s.agent).await;
    let pool = &h.db.pool;
    say(h, s, session, "one").await;
    let turn = take(h, s).await.expect("a turn");
    cap_workspace(h, s, 100).await;
    spend(pool, s, s.agent, session, [100, 0, 0, 0]).await;
    let why = held(admit(pool, s, session, Timestamp::now()).await);
    report(h, s, &turn, &[done("Half of it.", Some(&why))]).await;
    assert_eq!(job_state(pool, turn.job).await, "parked");
    session
}

/// A paused turn that was cancelled or stopped did not resume. A later message
/// is a turn of its own, and is not told to carry on with the paused one; after
/// a stop it is told what the stop cut short.
#[tokio::test]
async fn a_later_prompt_is_not_told_the_paused_turn_resumed() {
    let h = harness_or_skip!();
    let s = a_space(&h).await;
    let pool = &h.db.pool;
    let raise = async || {
        cap_workspace(&h, &s, 1_000_000).await;
        caps::review(pool, Timestamp::now()).await.unwrap();
    };
    let words = |turn: &Taken| {
        lines(turn)
            .into_iter()
            .map(|(_, said)| said)
            .collect::<Vec<_>>()
            .join("\n")
    };

    let session = a_paused_session(&h, &s).await;
    let (status, body) = h
        .post(
            &format!("/v1/agent-sessions/{session}/cancel"),
            Some(&s.admin),
            "",
        )
        .await;
    assert!(status.is_success(), "{status} {body}");
    raise().await;
    say(&h, &s, session, "something else").await;
    let next = take(&h, &s).await.expect("the next turn");
    let said = words(&next);
    assert!(said.contains("Half of it."), "{said}");
    assert!(!said.contains("resumed"), "after a cancel: {said}");
    report(&h, &s, &next, &[done("ok", None)]).await;

    let session = a_paused_session(&h, &s).await;
    let hold = stop(&h, &s).await;
    assert!(nothing_to_take(&h, &s).await);
    release(&h, &s, hold).await;
    raise().await;
    say(&h, &s, session, "carry on").await;
    let next = take(&h, &s).await.expect("the next turn");
    let said = words(&next);
    assert!(!said.contains("has now resumed"), "after a stop: {said}");
    assert!(said.contains("the reply above stops partway"), "{said}");
    finish!(h);
}

/// A turn refused its first call wrote nothing. It resumes from its prompt,
/// with no empty reply before it.
#[tokio::test]
async fn a_turn_paused_before_it_said_anything_resumes_from_its_prompt() {
    let h = harness_or_skip!();
    let s = a_space(&h).await;
    let session = a_session(&h, &s, s.agent).await;
    say(&h, &s, session, "one").await;
    let turn = take(&h, &s).await.expect("a turn");
    // No hold stands, so the turn is given back at once.
    report(&h, &s, &turn, &[done("", Some("a cap since lifted"))]).await;
    let again = take(&h, &s).await.expect("the turn carries on");
    assert_eq!(lines(&again), [("user".to_string(), "one".to_string())]);
    finish!(h);
}

/// The platform's row is the default for workspaces, not a cap on the platform:
/// an operator testing a model is never refused by it.
#[tokio::test]
async fn the_default_cap_is_not_the_platforms_own() {
    let h = harness_or_skip!();
    let s = a_space(&h).await;
    let session = a_session(&h, &s, s.agent).await;
    let pool = &h.db.pool;
    let now = Timestamp::now();
    for key in ["workspace_daily_tokens", "agent_daily_tokens"] {
        let uri = format!("/v1/platform/settings/{key}");
        assert_eq!(
            put(&h, &uri, &s.root, 1.into()).await,
            StatusCode::NO_CONTENT
        );
    }
    spend(pool, &s, s.agent, session, [5, 0, 0, 0]).await;
    held(admit(pool, &s, session, now).await);

    let platform = outturn::api::usage::PLATFORM_WORKSPACE;
    let asked = caps::admit(pool, platform, Uuid::now_v7(), TRAFFIC, SMALL, now)
        .await
        .unwrap();
    assert_eq!(asked, Admission::Uncapped);
    finish!(h);
}

/// The gateway reads the caps by a query of its own. At every level, from the
/// operator's default to a template's fixed value, it finds what the settings
/// API says applies.
#[tokio::test]
async fn the_caps_enforced_are_the_ones_the_settings_say() {
    let h = harness_or_skip!();
    let s = a_space(&h).await;
    let pool = &h.db.pool;
    let fixed = format!(
        r#"{{"slug":"t","name":"T","availability":"optional","settings":{{"{}":40}}}}"#,
        caps::AGENT_KEY
    );
    let (status, body) = h
        .post("/v1/platform/agent-templates", Some(&s.root), &fixed)
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (status, body) = h
        .post(
            &format!("/v1/agent-templates/{}/install", id_in(&body)),
            Some(&s.admin),
            "",
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let templated: Uuid = serde_json::from_str::<Value>(&body).unwrap()["agent_id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();

    // What applies at a level, as its settings page reads it.
    let value = async |uri: String, key: &str| {
        let (status, body) = h.get(&uri, Some(&s.admin)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        serde_json::from_str::<Vec<Value>>(&body)
            .unwrap()
            .iter()
            .find(|e| e["key"] == key)
            .unwrap_or_else(|| panic!("no {key}: {body}"))["value"]
            .as_u64()
            .unwrap()
    };
    let agrees = async |after: &str| {
        for agent in [s.agent, templated] {
            let said = (
                value("/v1/settings".into(), caps::WORKSPACE_KEY).await,
                value(format!("/v1/agents/{agent}/settings"), caps::AGENT_KEY).await,
            );
            let found = caps::in_force(pool, s.acme, agent).await.unwrap();
            assert_eq!(found, said, "after {after}");
        }
    };
    agrees("nothing").await;
    for (uri, token, value) in [
        (
            "/v1/platform/settings/agent_daily_tokens".into(),
            &s.root,
            10,
        ),
        (
            "/v1/platform/settings/workspace_daily_tokens".into(),
            &s.root,
            11,
        ),
        ("/v1/settings/agent_daily_tokens".into(), &s.admin, 20),
        (
            format!("/v1/workspaces/{}/settings/workspace_daily_tokens", s.acme),
            &s.root,
            21,
        ),
        (
            format!("/v1/agents/{}/settings/agent_daily_tokens", s.agent),
            &s.admin,
            30,
        ),
    ] {
        assert_eq!(
            put(&h, &uri, token, value.into()).await,
            StatusCode::NO_CONTENT,
            "{uri}"
        );
        agrees(&uri).await;
    }
    finish!(h);
}

/// Over the cap, a session stays unnamed and a conversation unsummarized. Both
/// are left for later rather than failed, and neither asks a provider.
#[tokio::test]
async fn naming_and_summarizing_wait_under_a_cap() {
    let h = harness_or_skip!();
    let s = a_space(&h).await;
    let pool = &h.db.pool;
    let provider = Scripted {
        buffered: true,
        ..Scripted::costing(5)
    };
    let app = gateway_over(&h, pool.clone(), provider);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await });
    let session = a_long_session(&h, &s).await;

    cap_workspace(&h, &s, 100).await;
    spend(pool, &s, s.agent, session, [100, 0, 0, 0]).await;
    name(&h, &s, session, &url).await;
    let title: String = sqlx::query_scalar("select title from agent_sessions where id = $1")
        .bind(session)
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(title, "");

    compact(&h, &s, session, url).await;
    let told: Value = sqlx::query_scalar(
        "select payload from events where session_id = $1 and kind = 'chat.compacted'",
    )
    .bind(session)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(told["summarized"], false);
    assert_eq!(count(pool, "usage_ledger").await, 1, "a provider was asked");
    assert_eq!(count(pool, "token_reservations").await, 0);
    finish!(h);
}

/// A call outlasting its reservation keeps it: the gateway renews it for as
/// long as the reply is being sent.
#[tokio::test]
async fn a_call_in_flight_renews_its_reservation() {
    let h = harness_or_skip!();
    let s = a_space(&h).await;
    let session = a_session(&h, &s, s.agent).await;
    let pool = h.db.pool.clone();
    cap_workspace(&h, &s, 1_000_000).await;
    let end = Arc::new(tokio::sync::Notify::new());
    let provider = Scripted {
        open_until: Some(Arc::clone(&end)),
        ..Scripted::costing(5)
    };
    let validator =
        TokenValidator::new(&h.public_key, outturn::auth::AUDIENCE_GATEWAY).expect("validator");
    let app = outturn::gateway::routes(Arc::new(
        outturn::gateway::GatewayState::new(vec![Arc::new(provider)], validator)
            .with_health(pool.clone())
            .with_renewal_every(std::time::Duration::from_millis(5)),
    ));
    let token = turn_token(&h, &s, session);
    let calling = tokio::spawn(async move { call(&app, STREAM, &token).await });

    // Lapsed by hand once it is made, and then found renewed. Without a renewal
    // this never ends, however long it is given.
    loop {
        let lapsed = sqlx::query("update token_reservations set expires_at = now()")
            .execute(&pool)
            .await
            .unwrap()
            .rows_affected();
        if lapsed == 1 {
            break;
        }
        tokio::task::yield_now().await;
    }
    loop {
        let counting: bool = sqlx::query_scalar(
            "select exists (select 1 from token_reservations where expires_at > now())",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        if counting {
            break;
        }
        tokio::task::yield_now().await;
    }
    end.notify_one();
    let (_, reservation, _) = calling.await.unwrap();
    assert!(reservation.is_some());
    finish!(h);
}
