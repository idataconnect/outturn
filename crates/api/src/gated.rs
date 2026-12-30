//! Turning a gateway refusal into somebody being asked.
//!
//! See `docs/approvals.md`. The gate is enforced in the gateway, because that is
//! the tier that makes the request, holds the credential and can refuse before
//! money moves. But the gateway holds a method, a URL and a token: it does not
//! own the job or the queue, and giving it a write path to either would put
//! policy in the tier `egress/mod.rs` is careful to keep free of it. So it
//! refuses, in words the guest can read, and stops there.
//!
//! This is what carries the refusal the rest of the way. The runtime host
//! relays the shape of the request that was refused; this tier decides whether
//! that shape really is gated for this turn, and only then writes the hold and
//! the queue item.
//!
//! **The relay is not trusted.** The runtime executes workspace code, so a claim
//! it makes about what was refused is a claim from the tier being defended
//! against. If this took the host's word, a compromised runtime could raise
//! approvals naming a `requires` nobody declared -- parking sessions at will and
//! filling somebody's queue with questions about acts that do not exist. So the
//! gates are re-derived here from the turn's own skills, exactly as
//! `worker::prepare_turn` derived them, and a shape that matches none is refused
//! and logged rather than raised. What a compromised runtime can do is decline
//! to ask, which it could do anyway by not making the call.
//!
//! The turn parks at its next round boundary rather than here. A round cut
//! partway has its tool calls refused wholesale -- see the truncation guard in
//! `agents/default/src/lib.rs` -- so parking mid-round would open exactly the
//! window `docs/idempotency.md` is about. The refusal goes back as a tool result,
//! the guest finishes the round, and the hold takes effect at the boundary. That
//! also leaves the agent free to finish other work it can still do before it
//! stops.

use std::sync::Arc;

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use outturn_core::auth::Authority;

use super::actions::{NewItem, Target};
use super::inhibitor::{InhibitorStore, Scope, Strength, TakeInhibitor};
use super::router::{ApiError, ApiState};

/// Who takes a gate's hold: the platform, as a rule, rather than a person.
pub const GATE_HOLDER: &str = "gate";

/// What the runtime says was refused.
///
/// The shape of a request rather than a conclusion about it: this tier decides
/// what it means. `requires` is deliberately absent -- naming the act is the
/// decision being taken away from the runtime.
#[derive(Debug, Deserialize)]
pub struct Refused {
    pub session_id: Uuid,
    pub job_id: Uuid,
    pub method: String,
    pub host: String,
    pub path: String,
    /// The body the request would have carried, for reading a `covers` unit out
    /// of. Read here rather than accepted as a named unit, because a guest that
    /// could name its own unit could name the one already approved.
    #[serde(default)]
    pub body: Option<String>,
    /// The whole URL, with its query, so the request can be held and sent as
    /// it was once somebody approves. Absent from a runtime that relays only
    /// the shape, whose approval then mints a grant for its turn as before.
    #[serde(default)]
    pub url: Option<String>,
    /// The headers the guest set, with any idempotency key its host added.
    #[serde(default)]
    pub headers: Vec<(String, String)>,
    /// The skill operation the request was, where the guest said.
    #[serde(default)]
    pub operation: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct Raised {
    /// The queue item, when one was raised. Absent when this turn already holds
    /// a grant covering the request, which is what a resumed turn looks like.
    pub item_id: Option<Uuid>,
    /// Whether the turn should park at its next boundary.
    pub park: bool,
    /// Whether this request is held, to be sent once the item is answered.
    /// False where another approval is open in the conversation that it could
    /// not join, so nothing will send it: the guest is told to make it again
    /// once that one is answered rather than that it is waiting.
    pub held: bool,
}

/// Raises an approval for a refused request, if it really is gated.
pub async fn raise(
    State(state): State<Arc<ApiState>>,
    headers: axum::http::HeaderMap,
    Json(input): Json<Refused>,
) -> Result<Json<Raised>, ApiError> {
    // The same authority `/v1/work` takes, because this is the runtime tier
    // talking and no workspace role may reach it. A workspace Admin raising an
    // approval does it through `/v1/approvals`, which is authorized differently
    // and says who asked.
    // And the lease, as `work::report` and `work::abandon` require it. Without
    // it `WorkTake` alone is enough to raise an approval against *any* job, so
    // a runtime holding one turn could park other tenants' conversations and
    // fill their approvers' queues -- docs/invariants.md calls the lease "the
    // only thing joining a claim to the runtime running it", and this endpoint
    // was taking the runtime's word for which turn it was speaking about.
    let (_, payload) = super::work::leased_turn(&state, &headers, input.job_id).await?;

    // The session the runtime named has to be the one the job is actually for.
    // Otherwise a runtime holding one turn's token could raise an approval
    // against another conversation.
    if payload.session_id != input.session_id {
        return Err((
            StatusCode::FORBIDDEN,
            "that turn is not for that conversation".to_string(),
        ));
    }

    // Re-derived rather than taken from the caller. This is the whole of why the
    // endpoint exists: what is gated for this turn is a statement this tier
    // makes, and the runtime relaying a refusal does not get to decide what it
    // was a refusal of.
    // With the grants this turn carries, so the question is about the gate the
    // gateway actually refused on: of two covering one request, the one nobody
    // has approved yet. Asking about the first instead would ask again about a
    // gate already answered, and the turn would park on it for ever.
    let granted = super::grant::live_for(&state.pool, payload.workspace_id, input.job_id)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let gates = super::worker::gates_for(&state.pool, &payload)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .with_grants(granted);

    let method = input.method.to_ascii_uppercase();

    // What is held has to be what was judged. The gate is matched on the host
    // and path and the bound fields of the body, so a URL naming anywhere else
    // would be a request approved under one description and sent under
    // another. And a body larger than the platform carries is refused rather
    // than held, as the call itself would be.
    if let Some(url) = &input.url {
        let parsed = reqwest::Url::parse(url)
            .map_err(|e| (StatusCode::BAD_REQUEST, format!("that URL is not one: {e}")))?;
        if parsed.host_str() != Some(input.host.as_str()) || parsed.path() != input.path {
            return Err((
                StatusCode::BAD_REQUEST,
                "the URL relayed is not the request described".to_string(),
            ));
        }
    }
    if input
        .body
        .as_ref()
        .is_some_and(|b| b.len() > outturn_core::egress::held::BODY_LIMIT)
    {
        return Err((
            StatusCode::PAYLOAD_TOO_LARGE,
            format!(
                "that request's body is larger than {} bytes, so it cannot be held for approval",
                outturn_core::egress::held::BODY_LIMIT
            ),
        ));
    }

    let Some(gate) = gates.unpermitted(&input.host, &method, &input.path, input.body.as_deref())
    else {
        // Not gated, so there is nothing to approve. Logged at warn because the
        // only ways here are a runtime that is confused and a runtime that is
        // lying, and both are worth seeing.
        tracing::warn!(
            workspace_id = %payload.workspace_id,
            session_id = %payload.session_id,
            method = %method,
            host = %input.host,
            "a refusal was relayed for a request no gate covers"
        );
        return Err((
            StatusCode::FORBIDDEN,
            "that request is not one this turn has to have approved".to_string(),
        ));
    };

    // A path whose named segments cannot be read is one the gateway refuses
    // outright rather than as gated, so a relay of it is not a question anybody
    // can answer: what they would be shown is not what would be sent.
    if let Err(why) = gate.path_values(&input.path) {
        return Err((StatusCode::BAD_REQUEST, why));
    }

    // What a grant would be keyed on, recorded on the item so answering it can
    // mint one without re-deriving any of this.
    let shape = outturn_core::egress::grant::digest(
        gate,
        &method,
        &input.host,
        &input.path,
        input.body.as_deref(),
    );
    let unit = outturn_core::egress::grant::unit(gate, &input.path, input.body.as_deref());

    let request = Request {
        method: &method,
        shape: &shape,
        input: &input,
    };

    // One pending approval per conversation, covering every gated call its
    // turn made (docs/approvals.md, "Approval sets"). A second call of the same
    // turn joins the open approval rather than raising a question of its own,
    // and a person approves or declines them together; a retry of a call
    // already held under it is the same request, and is not held twice. Asked
    // through the hold, which is what says a request is still open.
    if let Some(existing) = state
        .actions
        .approval_on_session(payload.workspace_id, payload.session_id)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
    {
        let held = join(&state, &payload, &existing, gate, request).await?;
        return Ok(Json(Raised {
            item_id: Some(existing.id),
            park: true,
            held,
        }));
    }

    // The request itself, held beside the item rather than in it: the payload
    // is what every target may see, and a body can carry more than a person
    // deciding needs.
    let holding = request.held(&state, &payload, gate).await?;

    let inhibitors = super::inhibitor::PostgresInhibitorStore::new(state.pool.clone());
    let reason = format!("{} {} on {} needs approval", method, input.path, input.host);
    let held = inhibitors
        .take(TakeInhibitor {
            scope: Scope::Session {
                workspace_id: payload.workspace_id,
                session_id: payload.session_id,
            },
            strength: Strength::Suspended,
            reason: reason.clone(),
            // Recorded as the platform rather than as a person: nobody asked for
            // this hold, a rule did. `docs/triggers.md` draws the same line for a
            // turn nobody is waiting on.
            held_by: GATE_HOLDER.to_string(),
        })
        .await?;

    // What the request's risk works out to. Read here rather than from the token
    // because it lets nothing out: it decides only who is asked, and what they
    // are shown.
    let judged = judge(&state, &payload, gate, &input).await;
    let risk = judged.risk;

    // Who gets asked. The workspace's approvers, resolved as a role rather than
    // as the people in it, for the reason `action_targets` exists: membership
    // outlives the moment -- and of them, for a high-risk request, the roles
    // the workspace named for it, where it named any. Named roles that cannot
    // be read fail the raise rather than ask everyone, which would be the
    // question going wider than the workspace said.
    let targets = {
        let answerers = state
            .roles
            .roles_with(payload.workspace_id, Authority::ApprovalsAnswer)
            .await;
        let named = match risk {
            outturn_core::egress::policy::Risk::High => {
                super::auto_approval::routes::named(&state.pool, payload.workspace_id)
                    .await
                    .map_err(|e| e.to_string())
            }
            _ => Ok(Vec::new()),
        };
        match (answerers, named) {
            (Ok(answerers), Ok(named)) => {
                super::auto_approval::routes::targets(risk, &named, &answerers)
            }
            (Err(e), _) => {
                let _ = inhibitors.release(held.id).await;
                return Err((StatusCode::INTERNAL_SERVER_ERROR, e.to_string()));
            }
            (_, Err(why)) => {
                let _ = inhibitors.release(held.id).await;
                tracing::warn!(
                    workspace_id = %payload.workspace_id,
                    session_id = %payload.session_id,
                    error = %why,
                    "a high-risk request needed approval but who is asked could not be read"
                );
                return Err((
                    StatusCode::SERVICE_UNAVAILABLE,
                    "who is asked about that request could not be read, so it stays refused"
                        .to_string(),
                ));
            }
        }
    };
    if targets.is_empty() {
        // Nobody can answer, so the turn would park for ever. The hold is given
        // back and the request stays refused -- which is the safe direction, and
        // the agent already has words saying so.
        let _ = inhibitors.release(held.id).await;
        tracing::warn!(
            workspace_id = %payload.workspace_id,
            "a request needed approval but the workspace has nobody who may approve"
        );
        return Err((
            StatusCode::FORBIDDEN,
            "that request needs approval and nobody in this workspace may give it".to_string(),
        ));
    }

    let mut payload_json = describe(&state, &payload, gate, request, &judged).await;
    payload_json["requires"] = serde_json::json!(gate.requires);
    payload_json["reason"] = serde_json::json!(reason);
    payload_json["inhibitor_id"] = serde_json::json!(held.id.to_string());
    payload_json["session_id"] = serde_json::json!(payload.session_id.to_string());
    payload_json["job_id"] = serde_json::json!(input.job_id.to_string());
    // Who it was routed to, as a risk, so a request joining it later is joined
    // only where it would have been asked of the same people.
    payload_json["routed"] = serde_json::json!(risk);

    // Offered, never granted. The approver ticks it; it is never inferred from
    // what was asked, because a person approves the instance they were shown and
    // not the class it belongs to.
    if let (Some(field), Some(value)) = (gate.identified_by.as_deref(), unit.as_deref()) {
        payload_json["covers"] = serde_json::json!({ "field": field, "unit": value });
    }

    let item = state
        .actions
        .raise_holding(
            payload.workspace_id,
            NewItem {
                kind: format!("approval.{}", gate.requires),
                event_id: None,
                inhibitor_id: Some(held.id),
                payload: payload_json,
                targets,
                expires_at: None,
            },
            holding,
        )
        .await;

    let item = match item {
        Ok(id) => id,
        Err(e) => {
            // Nothing is going to ask anybody, so the hold would park this
            // conversation for ever.
            let _ = inhibitors.release(held.id).await;

            // Losing the race is not a failure. The check above and this write
            // are two statements, so a second refusal arriving between them --
            // a guest making two gated calls in one round does exactly that --
            // gets here with somebody else's approval already pending. The
            // unique index is what makes that impossible rather than unlikely,
            // and this is the loser reading its own violation: the question was
            // asked, which is all this caller wanted.
            if let Some(existing) = state
                .actions
                .approval_on_session(payload.workspace_id, payload.session_id)
                .await
                .ok()
                .flatten()
            {
                // Not joined: another call raised the question between the
                // check above and this write, and this request is held under
                // nothing. Said as not held, so the guest makes it again once
                // that question is answered rather than believing it waits.
                return Ok(Json(Raised {
                    item_id: Some(existing.id),
                    park: true,
                    held: false,
                }));
            }
            return Err((StatusCode::INTERNAL_SERVER_ERROR, e.to_string()));
        }
    };

    tracing::info!(
        workspace_id = %payload.workspace_id,
        session_id = %payload.session_id,
        requires = %gate.requires,
        inhibitor_id = %held.id,
        item_id = %item,
        "a gated request raised an approval"
    );

    Ok(Json(Raised {
        item_id: Some(item),
        park: true,
        held: true,
    }))
}

/// The requests an approval covers, in the order they were made: the first is
/// described by the item's own payload, and the rest by its `also`.
pub fn requests_of(payload: &serde_json::Value) -> impl Iterator<Item = &serde_json::Value> {
    std::iter::once(payload).chain(
        payload
            .get("also")
            .and_then(|a| a.as_array())
            .into_iter()
            .flatten(),
    )
}

/// The turn that raised an approval, where one did.
fn raised_by(item: &super::actions::ActionItem) -> Option<Uuid> {
    item.payload.get("job_id")?.as_str()?.parse().ok()
}

/// Whether an approval's turn is still running, so more of its gated calls
/// may yet join it and it cannot be answered. False once the turn has parked,
/// and for an item no turn raised.
pub async fn gathering(
    pool: &sqlx::PgPool,
    item: &super::actions::ActionItem,
) -> Result<bool, sqlx::Error> {
    match raised_by(item) {
        Some(job) => Ok(!running(pool, &[job]).await?.is_empty()),
        None => Ok(false),
    }
}

/// Which of these turns are running.
async fn running(pool: &sqlx::PgPool, jobs: &[Uuid]) -> Result<Vec<Uuid>, sqlx::Error> {
    sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "select id from jobs where id = any($1) and state = {}",
        outturn_core::jobs::JobState::Running.quoted()
    )))
    .bind(jobs)
    .fetch_all(pool)
    .await
}

/// Marks the approvals among these items whose turn is still running, as
/// `gathering` on the payload, so whoever shows one can say it is waiting
/// rather than offer an answer the API would refuse.
pub async fn mark_gathering(
    pool: &sqlx::PgPool,
    items: &mut [super::actions::ActionItem],
) -> Result<(), sqlx::Error> {
    let jobs: Vec<Uuid> = items
        .iter()
        .filter(|i| i.kind.starts_with("approval."))
        .filter_map(raised_by)
        .collect();
    if jobs.is_empty() {
        return Ok(());
    }
    let running = running(pool, &jobs).await?;
    for item in items.iter_mut() {
        if raised_by(item).is_some_and(|j| running.contains(&j))
            && let Some(object) = item.payload.as_object_mut()
        {
            object.insert("gathering".into(), serde_json::json!(true));
        }
    }
    Ok(())
}

/// A refused request, with what was worked out from it.
#[derive(Clone, Copy)]
struct Request<'a> {
    method: &'a str,
    shape: &'a str,
    input: &'a Refused,
}

impl Request<'_> {
    /// The request as it is held. `None` from a runtime that relays only the
    /// shape, whose approval mints a grant for its turn instead.
    async fn held(
        &self,
        state: &ApiState,
        payload: &super::worker::ChatTurnPayload,
        gate: &outturn_core::egress::gate::Gate,
    ) -> Result<Option<super::held::NewHeld>, ApiError> {
        let input = self.input;
        let Some(url) = input.url.clone() else {
            return Ok(None);
        };
        Ok(Some(super::held::NewHeld {
            workspace_id: payload.workspace_id,
            session_id: payload.session_id,
            job_id: input.job_id,
            requires: gate.requires.clone(),
            shape: self.shape.to_string(),
            operation: input.operation.clone(),
            method: self.method.to_string(),
            url,
            headers: input.headers.clone(),
            body: input.body.clone(),
            asker: super::worker::asker_for(&state.pool, payload)
                .await
                .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?,
        }))
    }
}

/// What a refused request was worked out to be.
struct Judged {
    skills: Result<Vec<super::skill::ResolvedSkill>, String>,
    assessed: Option<Assessed>,
    /// The risk it is routed as.
    risk: outturn_core::egress::policy::Risk,
}

/// Works out a refused request's risk, from the bands this workspace runs the
/// operation under, and its amount as money where it carries one.
async fn judge(
    state: &ApiState,
    payload: &super::worker::ChatTurnPayload,
    gate: &outturn_core::egress::gate::Gate,
    input: &Refused,
) -> Judged {
    let skills = {
        use super::skill::SkillStore as _;
        super::skill::PostgresSkillStore::new(state.pool.clone())
            .resolve_for_agent(payload.workspace_id, payload.agent_id)
            .await
            .map_err(|e| e.to_string())
    };
    let assessed = match &skills {
        Ok(skills) => {
            assess(
                state,
                payload.workspace_id,
                skills,
                gate,
                input.body.as_deref(),
            )
            .await
        }
        Err(why) => Err(format!("the agent's skills: {why}")),
    };
    if let Err(why) = &assessed {
        tracing::warn!(
            workspace_id = %payload.workspace_id,
            session_id = %payload.session_id,
            error = %why,
            "a refused request's risk could not be worked out, so it is asked as high"
        );
    }
    let risk = route_risk(&assessed, gate);
    Judged {
        skills,
        assessed: assessed.ok().flatten(),
        risk,
    }
}

/// What an approver is shown of one request, and what the history of approvals
/// is read from: the item's own payload for the first request of an approval,
/// and its entry in `also` for each one after.
async fn describe(
    state: &ApiState,
    payload: &super::worker::ChatTurnPayload,
    gate: &outturn_core::egress::gate::Gate,
    request: Request<'_>,
    judged: &Judged,
) -> serde_json::Value {
    let input = request.input;
    let mut described = serde_json::json!({
        "method": request.method,
        "host": input.host,
        "path": input.path,
        "shape": request.shape,
    });
    // What the approver is actually approving: the fields the grant will be
    // keyed on, with the values this request carries. Without them a person was
    // asked to approve a charge and never shown its amount -- only the path it
    // was posted to. Just these fields rather than the body, because these are
    // what a yes is worth and anything else in it is not being approved; in the
    // order the skill declared them, and as the body had them, so a number stays
    // a number. A path parameter is shown as the text the path carried, since
    // `DELETE /invoices/{id}` is about nothing but its id.
    described["binds"] = bound_values(gate, &input.path, input.body.as_deref());
    // The risk it worked out to, and the amount as money, so the question says
    // "£50.00" rather than a field and a number -- and so the offer of a policy
    // can be drawn from what was approved.
    if let Some(a) = &judged.assessed {
        described["risk"] = serde_json::json!(a.risk);
        if let Some(money) = &a.money {
            described["money"] = serde_json::to_value(money).unwrap_or_default();
            described["money"]["field"] = serde_json::json!(a.field);
        }
    }
    // A policy in trial asks a person exactly as before, and the question says
    // it would have said yes -- which is what the evidence counts its
    // disagreements with people from. Decided here, from the request as
    // refused, by the same test the gateway would apply; it lets nothing
    // through, so a failure to decide only leaves the question unmarked.
    let verdict = match &judged.skills {
        Ok(skills) => trial_verdict(state, payload, skills, gate, input).await,
        Err(_) => None,
    };
    if let Some(policy_id) = verdict {
        described["would_auto_approve"] = serde_json::json!(policy_id.to_string());
    }
    described
}

/// Holds a refused request under the approval already open in its
/// conversation, where it belongs there; true if it is held under it, then or
/// already.
///
/// It belongs where the open approval was raised by the same turn, for the
/// same `requires`, and routed to the same people -- so whoever answers may
/// answer for it too. Otherwise it is held under nothing and the guest is told
/// to make the call again once the open one is answered: the old answer, which
/// told it the request was waiting, sent nobody anything and left the model
/// waiting on an approval nobody had been asked for.
///
/// A runtime that relays only the shape has nothing to hold, and its approval
/// grants for the turn as before, so it is answered as held.
async fn join(
    state: &ApiState,
    payload: &super::worker::ChatTurnPayload,
    existing: &super::actions::ActionItem,
    gate: &outturn_core::egress::gate::Gate,
    request: Request<'_>,
) -> Result<bool, ApiError> {
    let internal = |e: String| (StatusCode::INTERNAL_SERVER_ERROR, e);
    let input = request.input;
    let Some(url) = &input.url else {
        return Ok(true);
    };
    let same_turn = existing.payload.get("job_id").and_then(|v| v.as_str())
        == Some(input.job_id.to_string().as_str());
    if !same_turn || existing.kind != format!("approval.{}", gate.requires) {
        return Ok(false);
    }

    // The same request held twice would be sent twice. Compared as it would
    // be sent, not by its shape alone: two charges of one amount to one
    // booking are one shape, and a guest making both meant both.
    let already: bool = sqlx::query_scalar(
        "select exists (select 1 from held_requests \
         where workspace_id = $1 and item_id = $2 and method = $3 and url = $4 \
           and body is not distinct from $5)",
    )
    .bind(payload.workspace_id)
    .bind(existing.id)
    .bind(request.method)
    .bind(url)
    .bind(&input.body)
    .fetch_one(&state.pool)
    .await
    .map_err(|e| internal(e.to_string()))?;
    if already {
        return Ok(true);
    }

    let judged = judge(state, payload, gate, input).await;
    // An approval raised before it recorded who it was routed to is not
    // joined: whether the same people would be asked cannot be told.
    if existing.payload.get("routed") != Some(&serde_json::json!(judged.risk)) {
        return Ok(false);
    }

    let Some(held) = request.held(state, payload, gate).await? else {
        return Ok(true);
    };
    let entry = describe(state, payload, gate, request, &judged).await;
    let joined = state
        .actions
        .join_approval(payload.workspace_id, existing.id, entry, held)
        .await
        .map_err(|e| internal(e.to_string()))?;
    if joined {
        tracing::info!(
            workspace_id = %payload.workspace_id,
            session_id = %payload.session_id,
            item_id = %existing.id,
            "a gated request joined the approval its turn had already raised"
        );
    }
    Ok(joined)
}

/// The policy in trial that would have approved this request, if one would.
async fn trial_verdict(
    state: &ApiState,
    payload: &super::worker::ChatTurnPayload,
    skills: &[super::skill::ResolvedSkill],
    gate: &outturn_core::egress::gate::Gate,
    input: &Refused,
) -> Option<Uuid> {
    let query = input
        .url
        .as_deref()
        .and_then(|u| reqwest::Url::parse(u).ok())
        .and_then(|u| u.query().map(str::to_string));
    super::auto_approval::would_approve(
        &state.pool,
        payload.workspace_id,
        payload.agent_id,
        skills,
        gate,
        &input.path,
        query.as_deref(),
        input.body.as_deref(),
    )
    .await
}

/// A refused request, as its risk is worked out.
struct Assessed {
    risk: outturn_core::egress::policy::Risk,
    /// The amount field, where the operation declares one.
    field: Option<String>,
    /// The amount as money, where the request carried one to trust.
    money: Option<super::auto_approval::money::Money>,
}

/// What a refused request's risk works out to: the gate's base risk, or for a
/// money operation the band its amount falls in under this workspace's bands.
/// `Ok(None)` where the gate is not one the turn's skills declare; an error
/// where the declarations could not be read.
async fn assess(
    state: &ApiState,
    workspace_id: Uuid,
    skills: &[super::skill::ResolvedSkill],
    gate: &outturn_core::egress::gate::Gate,
    body: Option<&str>,
) -> Result<Option<Assessed>, String> {
    let declared = super::auto_approval::declared_in(&state.pool, workspace_id, skills)
        .await
        .map_err(|e| format!("the declared gates: {e}"))?;
    let Some(d) = declared.iter().find(|d| d.gate == *gate) else {
        return Ok(None);
    };
    let (Some(banding), Some(amount)) = (&d.banding, &d.amount) else {
        return Ok(Some(Assessed {
            risk: d.risk,
            field: None,
            money: None,
        }));
    };
    let parsed = body
        .and_then(|b| serde_json::from_str::<serde_json::Value>(b).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();
    let (risk, value) = banding.assess(&parsed);
    Ok(Some(Assessed {
        risk,
        field: Some(amount.amount.field.clone()),
        money: value.map(|v| {
            super::auto_approval::money::Money::of(
                v,
                &amount.amount.currency,
                amount.amount.minor_units,
            )
        }),
    }))
}

/// The risk a question is routed as. What was worked out, where it was; a
/// host gate, which no skill declares, as every answerer, as before risks
/// routed anything; and anything that could not be worked out as high, the
/// narrowest, so a failure never asks more people than the workspace said.
fn route_risk(
    assessed: &Result<Option<Assessed>, String>,
    gate: &outturn_core::egress::gate::Gate,
) -> outturn_core::egress::policy::Risk {
    use outturn_core::egress::policy::Risk;
    match assessed {
        Ok(Some(a)) => a.risk,
        Ok(None) if gate.binds.is_empty() => Risk::Medium,
        Ok(None) | Err(_) => Risk::High,
    }
}

/// The roles in this workspace whose holders may answer an approval.
///
/// Resolved from the authority rather than from a named role, so a workspace
/// that made its own role with `approvals:answer` in it is asked too. A role is
/// what is stored, never its members.
pub(super) async fn approvers(
    state: &ApiState,
    workspace_id: Uuid,
) -> Result<Vec<Target>, ApiError> {
    let roles = state
        .roles
        .roles_with(workspace_id, Authority::ApprovalsAnswer)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(roles.into_iter().map(Target::Role).collect())
}

/// What a reader needs to answer an approval from the conversation it holds.
///
/// Only what the row already carries, and only what every target of it may see:
/// the queue applies no agent narrowing, so what an agent said stays behind the
/// event rather than traveling on a held banner.
pub fn answerable(item: &super::actions::ActionItem) -> serde_json::Value {
    serde_json::json!({
        "item_id": item.id,
        "requires": item.payload.get("requires"),
        "reason": item.payload.get("reason"),
        "binds": item.payload.get("binds"),
        // The offer, so the client can show the tickbox. Never a grant: it is
        // the approver's act that widens the extent, not the request's.
        "covers": item.payload.get("covers"),
        // What the request's amount worked out to, so the prompt in the
        // conversation says what the inbox says.
        "risk": item.payload.get("risk"),
        "money": item.payload.get("money"),
        // The rest of an approval set, and the first request's own address to
        // list it beside them.
        "method": item.payload.get("method"),
        "host": item.payload.get("host"),
        "path": item.payload.get("path"),
        "also": item.payload.get("also"),
        // Set by `mark_gathering`, where the reader asked before the turn
        // stopped.
        "gathering": item.payload.get("gathering"),
    })
}

/// The declared fields of a request, each with its value, in order: a path
/// parameter from the path by the gate's pattern, the rest from the body, read
/// as the grant digest reads them (`Gate::bound`).
///
/// A field the body lacks is listed with a null value rather than left out, so
/// an approver sees that the request is missing something the skill said it
/// must carry. A body that is not JSON has nothing to read, and where a body
/// field is bound that lists nothing -- as does a path that cannot be read.
fn bound_values(
    gate: &outturn_core::egress::gate::Gate,
    path: &str,
    body: Option<&str>,
) -> serde_json::Value {
    let from_path = gate.path_params();
    let wants_body = gate.binds.iter().any(|b| !from_path.contains(&b.as_str()));
    let readable = body.is_some_and(|b| serde_json::from_str::<serde_json::Value>(b).is_ok());
    let Ok(bound) = gate.bound(path, body) else {
        return serde_json::json!([]);
    };
    if wants_body && !readable {
        return serde_json::json!([]);
    }
    serde_json::Value::Array(
        gate.binds
            .iter()
            .map(|field| {
                serde_json::json!({
                    "field": field,
                    "value": bound.get(field).cloned().unwrap_or(serde_json::Value::Null),
                })
            })
            .collect(),
    )
}

#[cfg(test)]
mod bound_tests {
    use super::{Assessed, route_risk};
    use outturn_core::egress::gate::Gate;

    fn bound_values(fields: &[String], body: Option<&str>) -> serde_json::Value {
        super::bound_values(&charge(fields), "/charges", body)
    }

    fn charge(fields: &[String]) -> Gate {
        Gate {
            requires: "charge".into(),
            host: "api.example.com".into(),
            method: "POST".into(),
            path: "/charges".into(),
            identified_by: None,
            binds: fields.to_vec(),
        }
    }

    /// `DELETE /invoices/{id}` sends nothing but its id, and the approver is
    /// shown it.
    #[test]
    fn a_path_parameter_is_shown_with_the_value_the_path_carried() {
        let gate = Gate {
            requires: "delete".into(),
            host: "books.example.com".into(),
            method: "DELETE".into(),
            path: "/invoices/{id}".into(),
            identified_by: None,
            binds: vec!["id".into()],
        };
        assert_eq!(
            super::bound_values(&gate, "/invoices/inv%2042", None),
            serde_json::json!([{"field": "id", "value": "inv 42"}])
        );
        assert_eq!(
            super::bound_values(&gate, "/invoices/a%2Fb", None),
            serde_json::json!([])
        );
    }

    #[test]
    fn each_declared_field_is_listed_with_its_value_in_order() {
        let body = r#"{"amount_pence":78000,"booking_id":"bk_1","note":"not bound"}"#;
        let fields = vec!["booking_id".to_string(), "amount_pence".to_string()];
        assert_eq!(
            bound_values(&fields, Some(body)),
            serde_json::json!([
                {"field": "booking_id", "value": "bk_1"},
                {"field": "amount_pence", "value": 78000},
            ])
        );
    }

    #[test]
    fn a_missing_field_is_shown_missing() {
        let fields = vec!["payment_account_id".to_string()];
        assert_eq!(
            bound_values(&fields, Some("{}")),
            serde_json::json!([{"field": "payment_account_id", "value": null}])
        );
    }

    #[test]
    fn a_body_that_is_not_json_lists_nothing() {
        let fields = vec!["x".to_string()];
        assert_eq!(bound_values(&fields, Some("x=1")), serde_json::json!([]));
        assert_eq!(bound_values(&fields, None), serde_json::json!([]));
    }

    #[test]
    fn a_risk_nobody_could_work_out_is_asked_as_high() {
        use outturn_core::egress::gate::Gate;
        use outturn_core::egress::policy::Risk;
        let gate = |binds: &[&str]| Gate {
            requires: "charge".into(),
            host: "api.example.com".into(),
            method: "POST".into(),
            path: "/charges".into(),
            identified_by: None,
            binds: binds.iter().map(|b| b.to_string()).collect(),
        };
        let charge = gate(&["amount_pence"]);
        let low = Ok(Some(Assessed {
            risk: Risk::Low,
            field: None,
            money: None,
        }));
        assert_eq!(route_risk(&low, &charge), Risk::Low);
        assert_eq!(route_risk(&Err("gone".into()), &charge), Risk::High);
        // Bound fields but no declaration found: nobody knows its risk.
        assert_eq!(route_risk(&Ok(None), &charge), Risk::High);
        // A host gate is declared by no skill, and asks every answerer.
        assert_eq!(route_risk(&Ok(None), &gate(&[])), Risk::Medium);
        assert_eq!(route_risk(&Err("gone".into()), &gate(&[])), Risk::High);
    }
}
