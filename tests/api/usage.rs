//! The usage ledger and its export.

use super::*;

// -- Usage ledger ---------------------------------------------------------------

/// Every model call a turn reports becomes a ledger row, tagged with the
/// session's account, and the export pages through them by cursor.
#[tokio::test]
async fn each_model_call_is_written_to_the_ledger_and_exported() {
    let h = harness_or_skip!();
    let acme = h.make_workspace("Acme", "acme").await;
    let admin = h
        .login_as("admin@acme.example", None, Some((acme, "admin")))
        .await;

    let (_, body) = h
        .post(
            "/v1/agents",
            Some(&admin),
            r#"{"name":"A","slug":"a","policy":{"model":"test-model"}}"#,
        )
        .await;
    let agent: serde_json::Value = serde_json::from_str(&body).expect("agent");
    let (status, body) = h
        .post(
            "/v1/agent-sessions",
            Some(&admin),
            &format!(
                r#"{{"agent_id":"{}","title":"","account":"shipper-northvale"}}"#,
                agent["id"].as_str().expect("id")
            ),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "body: {body}");
    let session: serde_json::Value = serde_json::from_str(&body).expect("session");
    assert_eq!(
        session["account"], "shipper-northvale",
        "the account was not stored: {body}"
    );
    let session_id = session["id"].as_str().expect("id");

    let (status, _) = h
        .post(
            &format!("/v1/agent-sessions/{session_id}/messages"),
            Some(&admin),
            r#"{"content":"hello"}"#,
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let runtime = h.runtime_token(acme);
    let (status, body) = h.post("/v1/work", Some(&runtime), "{}").await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    let assignment: serde_json::Value = serde_json::from_str(&body).expect("assignment");
    let job = assignment["job_id"].as_str().expect("job");
    let lease = assignment["lease_token"].as_str().expect("lease");

    // A turn of two model calls: the second fell back to another endpoint.
    let stream = [
        r#"{"kind":"delta","idx":0,"text":"Hi"}"#,
        r#"{"kind":"usage","round":0,"endpoint":"openai:http://vllm:8000","model":"qwen","paid_by":"operator","prompt_tokens":10,"completion_tokens":2,"cache_read_tokens":0,"cache_write_tokens":0,"reasoning_tokens":0}"#,
        r#"{"kind":"usage","round":1,"endpoint":"anthropic:https://api.anthropic.com","model":"claude-sonnet-5","paid_by":"operator","prompt_tokens":20,"completion_tokens":5,"cache_read_tokens":3,"cache_write_tokens":0,"reasoning_tokens":1,"service_tier":"priority","provider_usage":{"input_tokens":20,"cache_creation":{"ephemeral_1h_input_tokens":7}}}"#,
        r#"{"kind":"done","content":"Hi","prompt_tokens":30,"completion_tokens":7,"cache_read_tokens":3,"cache_write_tokens":0,"reasoning_tokens":1,"provider":"anthropic:https://api.anthropic.com","model":"claude-sonnet-5"}"#,
    ]
    .join("\n");
    let req = Request::builder()
        .method("POST")
        .uri(format!("/v1/work/{job}/events"))
        .header("authorization", format!("Bearer {runtime}"))
        .header(outturn::api::work::LEASE_HEADER, lease)
        .body(Body::from(format!("{stream}\n")))
        .expect("request");
    let (status, body) = h.send(req).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "body: {body}");

    // The reply names the model that served its last round, not the one the
    // agent was configured with.
    let (status, body) = h
        .get(
            &format!("/v1/agent-sessions/{session_id}/messages"),
            Some(&admin),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert!(
        body.contains(r#""role":"assistant""#) && body.contains(r#""model":"claude-sonnet-5""#),
        "the reply was not credited to the model that served it: {body}"
    );

    // The rows are too young to export: a cursor handed out now could pass a
    // row that has yet to commit. The events above name no `call_key`, as an
    // older runtime's do not, and each row was given one.
    let keys = call_keys(&h.db.pool, acme).await;
    assert!(keys.iter().all(Option::is_some), "{keys:?}");
    age_the_ledger(&h.db.pool).await;

    // Paged one at a time, to prove the cursor.
    let (status, body) = h.get("/v1/usage?limit=1", Some(&admin)).await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    let page: serde_json::Value = serde_json::from_str(&body).expect("page");
    let first = &page["entries"][0];
    assert_eq!(first["round"], 0);
    assert_eq!(first["model"], "qwen");
    assert_eq!(first["account"], "shipper-northvale");
    assert_eq!(first["session_id"], session_id);
    assert_eq!(first["credential_owner"], "operator");
    assert_eq!(first["prompt_tokens"], 10);
    // This round carried no usage object, so its numbers came from nowhere a
    // bill can be argued from. The row says so rather than presenting them as
    // measured.
    assert_eq!(
        first["usage_source"], "unknown",
        "a round with no provider usage was recorded as though somebody had \
         counted it: {body}"
    );
    let next = page["next"].as_str().expect("cursor");

    let (status, body) = h
        .get(&format!("/v1/usage?limit=1&after={next}"), Some(&admin))
        .await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    let page: serde_json::Value = serde_json::from_str(&body).expect("page");
    assert_eq!(page["entries"][0]["round"], 1);
    assert_eq!(page["entries"][0]["model"], "claude-sonnet-5");
    assert_eq!(page["entries"][0]["reasoning_tokens"], 1);
    // What the provider said, verbatim, beside what was normalized from it.
    assert_eq!(page["entries"][0]["service_tier"], "priority");
    assert_eq!(
        page["entries"][0]["provider_usage"]["cache_creation"]["ephemeral_1h_input_tokens"], 7,
        "the raw usage object was not kept: {body}"
    );
    let next = page["next"].as_str().expect("cursor");

    let (_, body) = h
        .get(&format!("/v1/usage?limit=1&after={next}"), Some(&admin))
        .await;
    let page: serde_json::Value = serde_json::from_str(&body).expect("page");
    assert!(
        page["next"].is_null(),
        "the ledger should be exhausted: {body}"
    );

    // Another workspace's ledger is not this admin's to read.
    let globex = h.make_workspace("Globex", "globex").await;
    let (status, _) = h
        .get(&format!("/v1/usage?workspace_id={globex}"), Some(&admin))
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // The summary is a reading of the same rows: what the export pages, these
    // figures add up.
    let (status, body) = h.get("/v1/usage/summary", Some(&admin)).await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    let summary: serde_json::Value = serde_json::from_str(&body).expect("summary");
    assert_eq!(
        summary["totals"]["calls"], 2,
        "both rounds should be counted: {body}"
    );
    assert_eq!(summary["totals"]["prompt_tokens"], 30);
    assert_eq!(summary["totals"]["completion_tokens"], 7);
    assert_eq!(summary["totals"]["sessions"], 1);

    // Every day of the window is present, including the ones nothing happened
    // on -- a chart drawn from a series that skips them draws an idle day as no
    // day at all.
    let daily = summary["daily"].as_array().expect("daily");
    assert_eq!(
        daily.len(),
        30,
        "the default window is 30 days of buckets: {body}"
    );
    // The last bucket is today's, whole rather than cut off at the moment of
    // the call, which is why the window ends at the next midnight.
    assert_eq!(
        daily.last().expect("a bucket")["calls"],
        2,
        "the turn just recorded belongs in the last bucket: {body}"
    );
    let charged: i64 = daily
        .iter()
        .map(|d| d["prompt_tokens"].as_i64().expect("tokens"))
        .sum();
    assert_eq!(
        charged, 30,
        "the daily series must add up to the total above it: {body}"
    );

    // Every bucket opens at midnight UTC, whatever timezone the database
    // session is in. `date_trunc` in its two-argument form reads the session's
    // TimeZone, which nothing in this path sets, so a deployment whose server
    // or pooler defaults elsewhere would shift every boundary -- and the
    // browser, which labels buckets in UTC, would print the wrong day against
    // the right figures. The explicit zone in the query is what pins this.
    for day in daily {
        let at = day["at"].as_str().expect("a bucket opens somewhere");
        assert!(
            at.ends_with("T00:00:00Z"),
            "a bucket opened at {at} rather than at midnight UTC: {body}"
        );
    }

    // The slices carry names, not just ids, and the account label the session
    // was opened with.
    let by_model = summary["by_model"].as_array().expect("by_model");
    assert_eq!(by_model.len(), 2, "two models answered: {body}");
    let models: Vec<&str> = by_model
        .iter()
        .map(|m| m["key"].as_str().expect("key"))
        .collect();
    assert!(
        models.contains(&"qwen") && models.contains(&"claude-sonnet-5"),
        "{body}"
    );
    // 20 prompt, 5 completion and 3 cached. The 1 reasoning token is one of the
    // 5 completion tokens, so it is not added again.
    let claude = by_model
        .iter()
        .find(|m| m["key"] == "claude-sonnet-5")
        .expect("claude's slice");
    assert_eq!(claude["tokens"], 28, "{body}");
    assert_eq!(
        summary["by_account"][0]["key"], "shipper-northvale",
        "{body}"
    );
    assert_eq!(
        summary["by_workspace"][0]["label"], "Acme",
        "the workspace was not named: {body}"
    );

    // Whose spend it was. A turn's own rounds bill to the agent that ran them,
    // and both carry the session's account label -- which is what a workspace
    // joins its bill to its own records by, so a row missing it is spend they
    // cannot attribute to anybody.
    let (_, body) = h.get("/v1/usage?limit=100", Some(&admin)).await;
    let page: serde_json::Value = serde_json::from_str(&body).expect("page");
    for entry in page["entries"].as_array().expect("entries") {
        assert_eq!(
            entry["account"], "shipper-northvale",
            "a row the session produced lost its account label: {entry}"
        );
        // Every row a session produced bills to that session's agent, whoever
        // started the call. A session cannot exist without one, so a null here
        // is spend nobody can explain rather than spend nobody owns -- and the
        // platform's own work (naming, compaction) is still done for one
        // agent's conversation.
        assert!(
            !entry["agent_id"].is_null(),
            "a row a session produced was left unattributed: {entry}"
        );
    }

    // Scope is what widens a summary, and it is not this admin's to ask for.
    let (status, _) = h.get("/v1/usage/summary?scope=all", Some(&admin)).await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a workspace administrator must not see every workspace"
    );

    // The operator may. Globex has no rows, so the platform total is still Acme's.
    let root = h
        .login_as(
            "root@example.com",
            Some(Role::SystemAdmin),
            Some((acme, "admin")),
        )
        .await;
    let (status, body) = h.get("/v1/usage/summary?scope=all", Some(&root)).await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    let platform: serde_json::Value = serde_json::from_str(&body).expect("summary");
    assert_eq!(platform["totals"]["calls"], 2, "body: {body}");

    // A window that does not close is refused rather than guessed at.
    let (status, _) = h
        .get(
            "/v1/usage/summary?from=2026-02-01T00:00:00Z&to=2026-01-01T00:00:00Z",
            Some(&admin),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    finish!(h);
}

/// Dates every ledger row an hour earlier, keeping their order, so the export
/// returns rows a test has just written without waiting out the settling delay.
async fn age_the_ledger(pool: &PgPool) {
    // The first 48 bits of a UUIDv7 are its time in milliseconds.
    sqlx::query(
        "update usage_ledger set id = ( \
             lpad(to_hex(('x' || left(replace(id::text, '-', ''), 12))::bit(48)::bigint \
                         - 3600000), 12, '0') \
             || substr(replace(id::text, '-', ''), 13))::uuid",
    )
    .execute(pool)
    .await
    .expect("age the ledger");
}

/// A session of a new agent's, untitled.
async fn a_session(h: &Harness, admin: &str) -> Uuid {
    let slug = format!("a-{}", Uuid::now_v7().simple());
    let agent = serde_json::json!({
        "name": "A", "slug": slug, "policy": { "model": "test-model" },
    });
    let (status, body) = h.post("/v1/agents", Some(admin), &agent.to_string()).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let agent: Value = serde_json::from_str(&body).unwrap();
    let session = serde_json::json!({ "agent_id": agent["id"], "title": "" });
    let (status, body) = h
        .post("/v1/agent-sessions", Some(admin), &session.to_string())
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let session: Value = serde_json::from_str(&body).unwrap();
    session["id"].as_str().unwrap().parse().unwrap()
}

/// Sends a message, which queues a turn.
async fn say(h: &Harness, admin: &str, session: Uuid, content: &str) {
    let (status, body) = h
        .post(
            &format!("/v1/agent-sessions/{session}/messages"),
            Some(admin),
            &serde_json::json!({ "content": content }).to_string(),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
}

/// A model call, as a caller would record it.
fn model_call(workspace_id: Uuid) -> outturn::api::usage::RecordUsage {
    outturn::api::usage::RecordUsage {
        call_key: Uuid::now_v7(),
        workspace_id,
        agent_id: None,
        session_id: None,
        user_id: None,
        account: None,
        reply_id: None,
        job_id: None,
        round: 0,
        traffic_type: "assistant".into(),
        endpoint: "openai:http://models.example.com".into(),
        model: "test-model".into(),
        credential_owner: "operator".into(),
        fallback: "none".into(),
        prompt_tokens: 4321,
        completion_tokens: 765,
        cache_read_tokens: 0,
        cache_write_tokens: 0,
        reasoning_tokens: 0,
        usage_source: outturn::api::usage::UsageSource::Reported,
        provider_usage: None,
        service_tier: None,
        reservation: None,
    }
}

/// The keys of a workspace's ledger rows, in id order.
async fn call_keys(pool: &PgPool, workspace_id: Uuid) -> Vec<Option<Uuid>> {
    sqlx::query_scalar("select call_key from usage_ledger where workspace_id = $1 order by id")
        .bind(workspace_id)
        .fetch_all(pool)
        .await
        .expect("read the ledger")
}

/// Two rows commit in the opposite order to their ids while a reader follows
/// the live end. The reader gets both, in id order.
#[tokio::test]
async fn a_row_that_commits_after_a_later_one_is_not_skipped() {
    use outturn::api::usage::{LedgerTiming, PostgresUsageStore, UsageStore};

    let h = harness_or_skip!();
    let acme = h.make_workspace("Acme", "acme").await;
    let pool = &h.db.pool;
    let settling = |secs| {
        PostgresUsageStore::with_timing(
            pool.clone(),
            LedgerTiming {
                settling_delay: std::time::Duration::from_secs(secs),
                ..LedgerTiming::default()
            },
        )
    };
    let insert = "insert into usage_ledger \
                      (workspace_id, id, round, traffic_type, endpoint, model, credential_owner) \
                  values ($1, uuidv7($2::interval), 0, 'assistant', 'e', 'm', 'operator') \
                  returning id";

    // Ids made ten and nine seconds ago. The earlier one has not committed.
    let mut late = pool.begin().await.unwrap();
    let earlier: Uuid = sqlx::query_scalar(insert)
        .bind(acme)
        .bind("-10 seconds")
        .fetch_one(&mut *late)
        .await
        .unwrap();
    let later: Uuid = sqlx::query_scalar(insert)
        .bind(acme)
        .bind("-9 seconds")
        .fetch_one(pool)
        .await
        .unwrap();
    assert!(earlier < later);

    // With no delay the reader would be handed a cursor past the earlier row,
    // which is what the delay is there to prevent.
    let page = settling(0)
        .export(acme, None, None, None, 10)
        .await
        .unwrap();
    assert_eq!(page.next, Some(later), "the case under test did not arise");

    // While both are younger than the delay, neither is returned and the
    // reader's cursor stays where it was.
    let page = settling(24 * 60 * 60)
        .export(acme, None, None, None, 10)
        .await
        .unwrap();
    assert!(page.entries.is_empty());
    assert_eq!(page.next, None);

    // Once they are older than the delay, both are. A delay both ids have
    // already outlived stands in for the wait.
    late.commit().await.unwrap();
    let page = settling(5)
        .export(acme, None, None, None, 10)
        .await
        .unwrap();
    let ids: Vec<Uuid> = page.entries.iter().map(|e| e.id).collect();
    assert_eq!(ids, [earlier, later]);

    finish!(h);
}

/// The API gives up on an insert whose commit is slow, and tries again. The
/// first one commits after all, and the call has one row.
#[tokio::test]
async fn an_insert_that_commits_after_its_client_gave_up_leaves_one_row() {
    use outturn::api::usage::{LedgerTiming, PostgresUsageStore, UsageStore};
    use std::time::Duration;

    let h = harness_or_skip!();
    let acme = h.make_workspace("Acme", "acme").await;
    // Holds every ledger insert in its commit for as long as the test holds
    // the lock. It turns `transaction_timeout` off because Postgres still
    // applies that to a deferred trigger, and does not apply it to the slow
    // write of a commit, which is what this stands in for.
    sqlx::raw_sql(
        "create function hold_commit() returns trigger language plpgsql as $$ begin \
             perform set_config('transaction_timeout', '0', true); \
             perform pg_advisory_xact_lock_shared(18); \
             return null; \
         end $$; \
         create constraint trigger hold_commit after insert on usage_ledger \
             deferrable initially deferred for each row execute function hold_commit();",
    )
    .execute(&h.db.pool)
    .await
    .unwrap();
    let mut watcher = h.db.pool.acquire().await.unwrap();
    sqlx::query("select pg_advisory_lock(18)")
        .execute(&mut *watcher)
        .await
        .unwrap();

    let store = PostgresUsageStore::with_timing(
        h.db.pool.clone(),
        LedgerTiming {
            statement_timeout: Duration::from_millis(400),
            transaction_timeout: Duration::from_millis(450),
            attempt_timeout: Duration::from_millis(500),
            // More than the test can use up, so it is the lock that decides
            // when an attempt succeeds.
            retry_waits: vec![Duration::from_millis(10); 10_000],
            ..LedgerTiming::default()
        },
    );
    let call = model_call(acme);
    let key = call.call_key;
    let recording = tokio::spawn(async move { store.record(call).await });

    // A second insert waiting on the first one's transaction shows that the
    // client gave up on the first and tried again.
    loop {
        let retrying: bool = sqlx::query_scalar(
            "select exists (select 1 from pg_locks l join pg_stat_activity a using (pid) \
                 where a.datname = current_database() \
                   and l.locktype = 'transactionid' and not l.granted)",
        )
        .fetch_one(&mut *watcher)
        .await
        .unwrap();
        if retrying {
            break;
        }
        assert!(!recording.is_finished(), "the insert was not held");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(call_keys(&h.db.pool, acme).await.is_empty());
    sqlx::query("select pg_advisory_unlock(18)")
        .execute(&mut *watcher)
        .await
        .unwrap();

    recording.await.unwrap().expect("a retry found the row");
    assert_eq!(call_keys(&h.db.pool, acme).await, [Some(key)]);

    drop(watcher);
    finish!(h);
}

/// Postgres ends an insert that takes too long, without the client's help: here
/// the client would wait an hour, so that the insert returns at all is the
/// proof.
#[tokio::test]
async fn postgres_ends_an_insert_that_takes_too_long() {
    use outturn::api::usage::{LedgerTiming, PostgresUsageStore, UsageStore};
    use std::time::Duration;

    let h = harness_or_skip!();
    let acme = h.make_workspace("Acme", "acme").await;
    let hour = Duration::from_secs(60 * 60);
    let store = |statement_timeout, transaction_timeout| {
        PostgresUsageStore::with_timing(
            h.db.pool.clone(),
            LedgerTiming {
                statement_timeout,
                transaction_timeout,
                attempt_timeout: hour,
                retry_waits: Vec::new(),
                ..LedgerTiming::default()
            },
        )
    };

    // The statement waits for the table.
    let mut holder = h.db.pool.begin().await.unwrap();
    sqlx::query("lock table usage_ledger")
        .execute(&mut *holder)
        .await
        .unwrap();
    let error = store(Duration::from_millis(50), hour)
        .record(model_call(acme))
        .await
        .expect_err("the table was locked");
    assert!(error.to_string().contains("statement timeout"), "{error}");
    holder.rollback().await.unwrap();

    // The statement finishes, and the transaction then waits in a deferred
    // trigger, which `statement_timeout` does not cover.
    sqlx::raw_sql(
        "create function hold_commit() returns trigger language plpgsql as $$ begin \
             perform pg_advisory_xact_lock_shared(18); \
             return null; \
         end $$; \
         create constraint trigger hold_commit after insert on usage_ledger \
             deferrable initially deferred for each row execute function hold_commit();",
    )
    .execute(&h.db.pool)
    .await
    .unwrap();
    let mut holder = h.db.pool.begin().await.unwrap();
    sqlx::query("select pg_advisory_xact_lock(18)")
        .execute(&mut *holder)
        .await
        .unwrap();
    store(hour, Duration::from_millis(500))
        .record(model_call(acme))
        .await
        .expect_err("the commit was held");
    holder.rollback().await.unwrap();

    assert!(call_keys(&h.db.pool, acme).await.is_empty());
    finish!(h);
}

/// A usage event is recorded once for its key. The same round called again has
/// another key and is another row, because both calls cost money.
#[tokio::test]
async fn a_call_made_again_is_a_second_row_and_a_repeated_report_is_not() {
    let h = harness_or_skip!();
    let acme = h.make_workspace("Acme", "acme").await;
    let admin = h
        .login_as("admin@acme.example", None, Some((acme, "admin")))
        .await;
    let session = a_session(&h, &admin).await;
    say(&h, &admin, session, "hello").await;
    let runtime = h.runtime_token(acme);
    let (job, lease, _) = take_assignment(&h).await;

    let (first, again) = (Uuid::now_v7(), Uuid::now_v7());
    let usage = |key: Uuid| {
        serde_json::json!({
            "kind": "usage", "call_key": key, "round": 0, "endpoint": "e", "model": "m",
            "paid_by": "operator", "prompt_tokens": 10, "completion_tokens": 2,
            "cache_read_tokens": 0, "cache_write_tokens": 0, "reasoning_tokens": 0,
        })
    };
    let done = serde_json::json!({
        "kind": "done", "content": "Hi", "prompt_tokens": 20, "completion_tokens": 4,
    });
    let lines = [usage(first), usage(first), usage(again), done]
        .map(|line| format!("{line}\n"))
        .concat();
    let req = Request::builder()
        .method("POST")
        .uri(format!("/v1/work/{job}/events"))
        .header("authorization", format!("Bearer {runtime}"))
        .header(outturn::api::work::LEASE_HEADER, lease.to_string())
        .body(Body::from(lines))
        .unwrap();
    let (status, body) = h.send(req).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");

    assert_eq!(
        call_keys(&h.db.pool, acme).await,
        [Some(first), Some(again)]
    );
    finish!(h);
}

/// Naming a session and compacting one are model calls outside any turn's
/// round. Each has a key of its own, so none is taken for another.
#[tokio::test]
async fn naming_and_compaction_each_get_a_key_of_their_own() {
    // Answers whole rather than streaming, which is how these two ask.
    let gateway = axum::Router::new().route(
        "/v1/chat/completions",
        axum::routing::post(|| async {
            axum::Json(serde_json::json!({
                "id": "c", "object": "chat.completion", "created": 0, "model": "test-model",
                "choices": [{
                    "index": 0,
                    "message": { "role": "assistant", "content": "Hellos" },
                    "finish_reason": "stop",
                }],
                "usage": { "prompt_tokens": 9, "completion_tokens": 1, "total_tokens": 10 },
            }))
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gateway_url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, gateway).await });

    let h = harness_or_skip!();
    let acme = h.make_workspace("Acme", "acme").await;
    let admin = h
        .login_as("admin@acme.example", None, Some((acme, "admin")))
        .await;
    let runtime = h.runtime_token(acme);
    let chat: Arc<dyn ChatStore> = Arc::new(PostgresChatStore::new(h.db.pool.clone()));

    // Two sessions named, by the same code twice.
    let mut last = Uuid::nil();
    for _ in 0..2 {
        last = a_session(&h, &admin).await;
        say(&h, &admin, last, "hello").await;
        let (job, lease, _) = take_assignment(&h).await;
        let (status, body) = super::leases::report_done(&h, &runtime, job, lease, "ok").await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
        let job = outturn::jobs::Job {
            id: Uuid::now_v7(),
            workspace_id: acme,
            kind: outturn::api::naming::NAME.into(),
            payload: serde_json::json!({ "session_id": last }),
            attempts: 1,
            max_attempts: 1,
            lease_token: None,
        };
        outturn::api::naming::run_one(
            &reqwest::Client::new(),
            &gateway_url,
            &h.db.pool,
            chat.as_ref(),
            &h.minter,
            &job,
        )
        .await
        .expect("name the session");
    }

    // One of them compacted, once it is long enough to have something before
    // the tail a summary leaves alone.
    for _ in 0..outturn::api::chat::summarize::TAIL_MESSAGES {
        say(
            &h,
            &admin,
            last,
            &"Another line of conversation. ".repeat(10),
        )
        .await;
        let (job, lease, _) = take_assignment(&h).await;
        let (status, body) = super::leases::report_done(&h, &runtime, job, lease, "ok").await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    }
    let pool = || h.db.pool.clone();
    let worker = outturn::api::worker::Worker {
        pool: pool(),
        agents: h.agents.clone(),
        templates: Arc::new(outturn::api::agent_template::PostgresAgentTemplateStore::new(pool())),
        skills: h.skills.clone(),
        chat,
        usage: Arc::new(outturn::api::usage::PostgresUsageStore::new(pool())),
        settings: Arc::new(outturn::api::settings::PostgresSettingsStore::new(pool())),
        inhibitors: Arc::new(outturn::inhibitor::PostgresInhibitorStore::new(pool())),
        actions: Arc::new(outturn::api::actions::PostgresActionStore::new(pool())),
        // The gateway above does not check who signed a token.
        minter: Some(Arc::new(TokenMinter::new(&[7; 32]).expect("minter"))),
        gateway_url: Some(gateway_url),
        storage: None,
    };
    worker.compact(acme, last).await.expect("compact");

    let traffic: Vec<String> = sqlx::query_scalar(
        "select traffic_type from usage_ledger where workspace_id = $1 order by id",
    )
    .bind(acme)
    .fetch_all(&h.db.pool)
    .await
    .unwrap();
    assert_eq!(traffic, ["session-name", "session-name", "compaction"]);
    let keys = call_keys(&h.db.pool, acme).await;
    let distinct: std::collections::HashSet<Uuid> =
        keys.iter().map(|k| k.expect("a key")).collect();
    assert_eq!(distinct.len(), 3, "{keys:?}");
    finish!(h);
}

/// When every attempt at an insert fails, the log has what is needed to add
/// the row by hand.
#[tokio::test]
async fn an_insert_that_never_succeeds_leaves_its_row_in_the_log() {
    use outturn::api::usage::{LedgerTiming, PostgresUsageStore, UsageStore};
    use std::time::Duration;

    let h = harness_or_skip!();
    let store = PostgresUsageStore::with_timing(
        h.db.pool.clone(),
        LedgerTiming {
            retry_waits: vec![Duration::ZERO; 2],
            ..LedgerTiming::default()
        },
    );
    // No such workspace, so the foreign key refuses every attempt.
    let call = model_call(Uuid::now_v7());
    let key = call.call_key;

    assert!(store.record(call).await.is_err());

    // Other tests write to the same log, so this one reads the lines that name
    // its own call.
    let log = ledger_log();
    let log = String::from_utf8(log.lock().unwrap().clone()).unwrap();
    let lines: Vec<&str> = log
        .lines()
        .filter(|l| l.contains(&key.to_string()))
        .collect();
    let errors: Vec<&&str> = lines.iter().filter(|l| l.contains("ERROR")).collect();
    assert_eq!(errors.len(), 1, "{lines:#?}");
    let retries = lines.iter().filter(|l| l.contains("trying again")).count();
    assert_eq!(retries, 2, "{lines:#?}");
    for part in [
        format!(r#""call_key":"{key}""#),
        r#""prompt_tokens":4321"#.into(),
        r#""completion_tokens":765"#.into(),
    ] {
        assert!(errors[0].contains(&part), "no {part} in: {}", errors[0]);
    }
    finish!(h);
}
