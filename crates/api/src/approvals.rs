//! Asking a person to say yes before an agent acts.
//!
//! See `docs/approvals.md`. Three things happen together and must not come
//! apart: a suspended hold stops the work, a queue item says who is being
//! asked, and the item names the hold so answering one resolves the other.
//!
//! The hold is the truth of whether the request is still open -- `action_items`
//! carries no second copy of that (`docs/action-queue.md`), so releasing the
//! hold is what answering *is*, and the queue row is a read model over it.
//!
//! Two endpoints, for the two ways an approval comes to be. `gated::raise` is
//! the automatic one: the gateway refuses a request a skill declared as needing
//! approval, the runtime relays the shape, and the API decides whether it really
//! was gated before asking anybody. `request` below is the by-hand one, for a
//! person who wants a conversation held on something no skill declared.
//!
//! They are authorized differently on purpose. Asking and answering are
//! different acts, so the authority that gates one must not gate the other --
//! otherwise anybody who may approve a payment may also park any conversation in
//! the workspace.
//!
//! Answering is where a grant is minted (`api::grant`), which is what stops the
//! resumed turn hitting the same gate and being refused a second time. The
//! settle, the release, the grant and the resume commit together or not at all:
//! separately, a release that failed after the settle left the item answered and
//! the turn parked with no way back.

use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use outturn_core::auth::Authority;

use super::actions::{NewItem, Target};
use super::grant::GateRecord;
use super::inhibitor::{InhibitorStore, Scope, Strength, TakeInhibitor};
use super::router::{ApiError, ApiState, authenticate, authorize, require_in};

#[derive(Debug, Deserialize)]
pub struct RequestApproval {
    /// The conversation whose turn is waiting. Scoped to the session rather
    /// than the agent: what is held is this piece of work, and holding the
    /// agent would stop every other conversation it is having.
    pub session_id: Uuid,
    /// The act being asked about, in a word -- the `requires` of
    /// `docs/approvals.md`. Compared rather than read, so the queue can group
    /// by it and a grant can say what it covered.
    pub requires: String,
    /// Why, for the person deciding. Shown in the queue row and on the hold.
    pub reason: String,
    /// Who is being asked. Roles, not people: who may approve a charge is a
    /// question about the workspace's organization, and it changes without the
    /// pending request changing.
    #[serde(default)]
    pub roles: Vec<Uuid>,
    /// Named individuals, where the request really is one person's.
    #[serde(default)]
    pub users: Vec<Uuid>,
    /// What the row renders without a second fetch. Only what every target may
    /// see: the queue applies no agent narrowing, so what an agent said belongs
    /// behind the event rather than in here. See `NewItem`.
    #[serde(default)]
    pub payload: serde_json::Value,
}

#[derive(Debug, Serialize)]
pub struct PendingApproval {
    /// The queue item. What a person answers is this.
    pub id: Uuid,
    /// The hold it is waiting on, which is what actually stops the work.
    pub inhibitor_id: Uuid,
}

/// Raises an approval: holds the work, and asks somebody.
///
/// `AgentsInhibit` rather than `ApprovalsAnswer`, because this stops work rather
/// than releasing it. Asking and answering are different acts and the authority
/// that gates one must not gate the other -- otherwise anybody who may approve a
/// payment may also park any conversation in the workspace.
pub async fn request(
    State(state): State<Arc<ApiState>>,
    headers: axum::http::HeaderMap,
    Json(input): Json<RequestApproval>,
) -> Result<(StatusCode, Json<PendingApproval>), ApiError> {
    let claims = authorize(&state, &headers, Authority::AgentsInhibit).await?;

    if input.requires.trim().is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            "an approval has to say what it is asking about".to_string(),
        ));
    }
    if input.reason.trim().is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            "an approval has to say why, or nobody can answer it".to_string(),
        ));
    }

    let targets: Vec<Target> = input
        .roles
        .iter()
        .map(|id| Target::Role(*id))
        .chain(input.users.iter().map(|id| Target::User(*id)))
        .collect();
    if targets.is_empty() {
        // An approval nobody is asked is a turn parked for ever. Refused here
        // rather than raised and orphaned, because the orphan is only findable
        // by somebody who thinks to look.
        return Err((
            StatusCode::BAD_REQUEST,
            "an approval has to be addressed to a role or a person".to_string(),
        ));
    }

    // The session has to be this workspace's, or a caller could park somebody
    // else's conversation by id. Read before anything is written.
    state
        .chat
        .get_session(claims.workspace_id, input.session_id)
        .await
        .map_err(|_| (StatusCode::NOT_FOUND, "no such conversation".to_string()))?;

    let inhibitors = super::inhibitor::PostgresInhibitorStore::new(state.pool.clone());
    let held = inhibitors
        .take(TakeInhibitor {
            scope: Scope::Session {
                workspace_id: claims.workspace_id,
                session_id: input.session_id,
            },
            // The first thing in this codebase to take one. Suspended parks the
            // turn and resumes it when the hold lifts; stopped would end it and
            // latch the session, which is the opposite of what an approval
            // means -- nobody has decided anything yet.
            strength: Strength::Suspended,
            reason: input.reason.clone(),
            held_by: claims.subject.to_string(),
        })
        .await?;

    let payload = match input.payload {
        serde_json::Value::Null => serde_json::json!({}),
        other => other,
    };
    let mut payload = payload;
    if let Some(object) = payload.as_object_mut() {
        // Written by this tier rather than taken from the caller, so a row
        // cannot claim to be about a hold that is not the one holding it.
        object.insert("requires".into(), input.requires.clone().into());
        object.insert("reason".into(), input.reason.clone().into());
        object.insert("inhibitor_id".into(), held.id.to_string().into());
        object.insert("session_id".into(), input.session_id.to_string().into());
    }

    let item = state
        .actions
        .raise(
            claims.workspace_id,
            NewItem {
                kind: format!("approval.{}", input.requires.trim()),
                // Not the hold: `event_id` names an event, and
                // docs/action-queue.md records that this should become
                // `inhibitor_id` once the state columns beside it go. Until
                // then the hold travels in the payload, where the reader can
                // find it and nothing depends on the column's name.
                event_id: None,
                inhibitor_id: Some(held.id),
                payload,
                targets,
                expires_at: None,
            },
        )
        .await;

    let item = match item {
        Ok(id) => id,
        Err(e) => {
            // The hold is already taken and nothing is going to ask anybody
            // about it, so it would park this conversation for ever. Released
            // rather than left, and the failure is reported rather than
            // swallowed.
            let _ = inhibitors.release(held.id).await;
            return Err((StatusCode::INTERNAL_SERVER_ERROR, e.to_string()));
        }
    };

    tracing::info!(
        workspace_id = %claims.workspace_id,
        session_id = %input.session_id,
        requires = %input.requires,
        inhibitor_id = %held.id,
        item_id = %item,
        "an approval was raised and the conversation was held"
    );

    Ok((
        StatusCode::CREATED,
        Json(PendingApproval {
            id: item,
            inhibitor_id: held.id,
        }),
    ))
}

#[derive(Debug, Deserialize)]
pub struct AnswerApproval {
    /// True approves, false declines. Both settle the item; only one lets the
    /// work proceed.
    pub approved: bool,
    /// What the answerer wants recorded, kept on the item beside who settled it
    /// and when. Optional: "yes" needs no explanation, and a decline without one
    /// leaves the agent unable to say why -- worth encouraging, not worth
    /// refusing over, since an answer nobody could give for want of a sentence is
    /// worse than an answer with no sentence.
    #[serde(default)]
    pub note: Option<String>,
    /// Whether the answerer ticked the wider extent the request offered.
    ///
    /// Ignored unless the item actually carried a `covers` offer. The offer is
    /// never the grant: a person approves the instance they were shown and not
    /// the class it belongs to, so this has to be a separate act from saying
    /// yes -- see `docs/approvals.md`.
    #[serde(default)]
    pub covers_unit: bool,
    /// How many requests the answerer was shown. Refused where the approval
    /// covers a different number, since it then covers one they did not see.
    /// Absent from a client that does not say, which is answered as before.
    #[serde(default)]
    pub requests: Option<usize>,
}

#[derive(Debug, Serialize)]
pub struct Answered {
    /// How many parked turns were given back. Zero on a decline, and zero on an
    /// approval whose turn had already been cancelled.
    pub resumed: u64,
}

/// Answers one. Releasing the hold is what lets the turn run again.
pub async fn answer(
    State(state): State<Arc<ApiState>>,
    headers: axum::http::HeaderMap,
    Path(item_id): Path<Uuid>,
    Json(input): Json<AnswerApproval>,
) -> Result<Json<Answered>, ApiError> {
    // Authenticated here and authorized below, once the item is known, because
    // the queue reads across workspaces: the authority has to be resolved in the
    // *item's* workspace rather than the token's. Checked against the token it
    // would mean approvals:answer in one workspace authorized payments in every
    // other one the person belongs to -- which it did, until a test said so.
    let claims = authenticate(&state, &headers)?;

    // Read through the caller's own queue rather than by id alone: an item
    // addressed to a role they do not hold is not theirs to answer, and reading
    // it any other way would make the targeting decorative.
    let mine = state
        .actions
        .queue_for_user_everywhere(claims.subject, None, MAX_QUEUE_SCAN)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let item = match mine.into_iter().find(|i| i.id == item_id) {
        Some(item) => item,
        None => {
            // The queue holds only what is still open, so an item that was
            // answered a moment ago is absent from it -- and "not yours" and
            // "already decided" are different things to be told. The second is
            // what two people answering at once produces, and reporting it as
            // not-found would have the loser looking for an id they watched
            // somebody else act on.
            //
            // Told apart by asking whether it was ever theirs, which needs the
            // same targeting rule rather than a bare read by id.
            let answered = state
                .actions
                .settled_for_user(claims.subject, item_id)
                .await
                .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
            return Err(match answered {
                Some(state) => (
                    StatusCode::CONFLICT,
                    format!("this approval was already {}", state.as_str()),
                ),
                // Not-found rather than forbidden: an item somebody was never
                // asked about is one they have no business knowing exists.
                None => (StatusCode::NOT_FOUND, "no such approval".to_string()),
            });
        }
    };

    // Only approvals are answered here. A sleep sits in the same queue but ends
    // through `wake::wake_now`, which writes the note the agent wakes to in the
    // same transaction; settled here, the hold would lift with no note, and each
    // message sent meanwhile would get a turn of its own.
    if !item.kind.starts_with("approval.") {
        return Err((StatusCode::CONFLICT, "this is not an approval".to_string()));
    }

    // Now that the item is known, and before anything is written.
    require_in(
        &state,
        &claims,
        item.workspace_id,
        Authority::ApprovalsAnswer,
    )
    .await?;

    // Not while the turn that raised it is still running: until it parks, the
    // rest of its gated calls may yet join the approval (docs/approvals.md,
    // "Approval sets"), and a yes now would answer only the part shown so far.
    // Too early rather than a conflict, so a client can say it is waiting for
    // the agent to finish its step and offer the question again once it has.
    if super::gated::gathering(&state.pool, &item)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
    {
        return Err((
            StatusCode::TOO_EARLY,
            "the agent is still finishing the step this approval is for".to_string(),
        ));
    }

    // An answer is to the requests the person was shown. One read before the
    // rest of its turn's calls joined is refused, so it cannot approve what was
    // not on screen.
    let requests = super::gated::requests_of(&item.payload).count();
    if input.requests.is_some_and(|shown| shown != requests) {
        return Err((
            StatusCode::CONFLICT,
            format!(
                "this approval now covers {requests} requests, which is not what was shown. \
                 Reload to see all of them"
            ),
        ));
    }

    let held: Option<Uuid> = item
        .payload
        .get("inhibitor_id")
        .and_then(|v| v.as_str())
        .and_then(|s| s.parse().ok());

    // Settled, the hold lifted and the parked turn given back, in one
    // transaction. Separately, a release that failed after the settle committed
    // left the item answered and the turn parked with no way back: nothing can
    // answer it again, no queue offers it, and nothing else moves a job out of
    // `parked`. The conversation stayed silent and only an operator releasing the
    // hold by id could free it, with nothing saying so.
    //
    // A decline lifts the hold too, and mints nothing. Those are different
    // jobs: the *grant* is what lets the work proceed, and without one the gate
    // refuses the same call again -- grants are scoped to a job and a decline
    // creates none, so a retry raises a fresh approval rather than slipping
    // through. The hold only decides whether the conversation can carry on.
    //
    // Holding it up was the first shape and it was wrong. The hold is
    // session-scoped, so a declined approval suspended every later turn in that
    // conversation -- and the item was `Cancelled`, so nobody could answer it
    // again and nothing else moves a job out of `parked`. Declining one charge
    // ended the conversation, recoverable only by an operator releasing the hold
    // by id, with nothing on screen saying so. That is the same dead end the
    // paragraph above describes for a failed release, reached by the ordinary
    // path.
    //
    // What stops the agent trying again immediately is being told, in the
    // transcript, that a person said no and to talk to them before re-attempting.
    // See `chat::DECLINED_GUIDANCE`.
    // An item raised about a held request that did not go asks a different
    // question -- send it again, or is it done -- and answers it differently.
    if item.payload.get("followup").is_some() {
        let decision = if input.approved {
            super::held::Decision::Resend
        } else {
            super::held::Decision::Done
        };
        return settle_followup(&state, &claims, &item, decision, input.note.as_deref())
            .await
            .map(|resumed| Json(Answered { resumed }));
    }

    // Whether the refused request was held. Then the yes is the request's: it
    // is sent, as it was, by the turn the release gives back, and the grant
    // that lets it out travels only with that send. A grant for the turn as
    // well would let the guest make the same call again under it.
    let holds_request = super::held::held_for_item(&state.pool, item.workspace_id, item.id)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    // What the yes is worth, built before the settle so it commits with it.
    // Only on an approval: a decline grants nothing. For a held request, only
    // the wider extent where it was offered and ticked -- the one thing a held
    // request does not carry.
    let grant = if input.approved {
        grant_from(&item, &claims, input.covers_unit)
            .filter(|g| !holds_request || g.extent == super::grant::Extent::Unit)
    } else {
        None
    };

    let resumed = state
        .actions
        .settle_and_release(super::actions::Settle {
            workspace_id: item.workspace_id,
            item_id: item.id,
            state: if input.approved {
                super::actions::State::Resolved
            } else {
                super::actions::State::Cancelled
            },
            resolved_by: Some(claims.subject),
            note: input.note.as_deref(),
            hold: held,
            grant,
            wake: None,
            held: holds_request.then_some(if input.approved {
                super::held::Decision::Approve
            } else {
                super::held::Decision::Decline
            }),
        })
        .await
        .map_err(|e| match e {
            super::actions::ActionError::NotPending(state) => (
                StatusCode::CONFLICT,
                format!("this approval was already {state}"),
            ),
            other => (StatusCode::INTERNAL_SERVER_ERROR, other.to_string()),
        })?;

    // Recorded in the conversation it was about. Best effort and after the
    // settle: the decision is already made and the turn already resuming, so
    // failing the request over the telling would leave the answerer thinking
    // nothing happened when the money is already moving.
    //
    // Which makes this the one thing here that can fail quietly, so it is logged
    // at warn rather than swallowed -- the visible symptom is a conversation
    // that paused and carried on with nothing saying why.
    if let Some(requires) = item.payload.get("requires").and_then(|v| v.as_str())
        && let Some(session_id) = item
            .payload
            .get("session_id")
            .and_then(|v| v.as_str())
            .and_then(|s| s.parse::<Uuid>().ok())
    {
        let who = state.users.get(claims.subject).await.ok();
        let recorded = state
            .chat
            .record_approval(
                session_id,
                super::chat::ApprovalAnswer {
                    requires,
                    approved: input.approved,
                    answered_by: Some(claims.subject),
                    answered_by_name: who.as_ref().map(|u| u.display_name.as_str()),
                    note: input.note.as_deref(),
                    requests,
                },
            )
            .await;

        match recorded {
            // Announced, so a tab that is already open shows it rather than
            // waiting for a reload. The record is written outside the turn's own
            // event stream -- it is the answer endpoint that writes it, not the
            // runtime -- so without this the only thing that ever delivered it
            // was the next page load.
            Ok(message) => {
                if let Ok(payload) = serde_json::to_value(&message) {
                    let _ = outturn_core::events::append(
                        &state.pool,
                        item.workspace_id,
                        Some(session_id),
                        "chat.message",
                        payload,
                    )
                    .await;
                }
            }
            Err(e) => tracing::warn!(
                item_id = %item.id,
                error = %e,
                "an approval was answered but the conversation does not say so"
            ),
        }
    }

    tracing::info!(
        workspace_id = %item.workspace_id,
        actor = %claims.subject,
        approved = input.approved,
        note = input.note.as_deref().unwrap_or(""),
        resumed,
        "an approval was answered"
    );

    Ok(Json(Answered { resumed }))
}

/// Answers an item asking about an approved request that did not go: send it
/// again, or it needs nothing more.
///
/// Nothing is parked on it, so nothing resumes; a resend starts a turn of its
/// own to send it (`held::resend_now`), counted as the one turn given back.
async fn settle_followup(
    state: &ApiState,
    claims: &outturn_core::auth::SessionClaims,
    item: &super::actions::ActionItem,
    decision: super::held::Decision,
    note: Option<&str>,
) -> Result<u64, ApiError> {
    state
        .actions
        .settle_and_release(super::actions::Settle {
            workspace_id: item.workspace_id,
            item_id: item.id,
            state: super::actions::State::Resolved,
            resolved_by: Some(claims.subject),
            note,
            hold: None,
            grant: None,
            wake: None,
            held: Some(decision),
        })
        .await
        .map_err(|e| match e {
            super::actions::ActionError::NotPending(state) => {
                (StatusCode::CONFLICT, format!("this was already {state}"))
            }
            other => (StatusCode::INTERNAL_SERVER_ERROR, other.to_string()),
        })?;
    tracing::info!(
        workspace_id = %item.workspace_id,
        actor = %claims.subject,
        item_id = %item.id,
        resend = decision == super::held::Decision::Resend,
        "an approved request that did not go was answered"
    );
    // After the settle, which is the decision. A turn that failed to start
    // leaves the request approved, and the conversation's next turn sends it.
    if decision != super::held::Decision::Resend {
        return Ok(0);
    }
    match super::held::resend_now(state, item.workspace_id, item.id, claims.subject).await {
        Ok(started) => Ok(u64::from(started)),
        Err(e) => {
            tracing::warn!(item_id = %item.id, error = %e, "a resend was decided but no turn was started to send it");
            Ok(0)
        }
    }
}

#[derive(Debug, Deserialize, Default)]
pub struct FollowUp {
    #[serde(default)]
    pub note: Option<String>,
}

/// Sends an approved request again that could not be sent, or whose outcome is
/// not known -- once a person has checked that a second send is what they want.
pub async fn resend(
    state: State<Arc<ApiState>>,
    headers: axum::http::HeaderMap,
    path: Path<Uuid>,
    body: axum::body::Bytes,
) -> Result<Json<Answered>, ApiError> {
    follow_up(state, headers, path, body, super::held::Decision::Resend).await
}

/// Marks an approved request that did not go, or may not have, as needing
/// nothing more: the person checked, and it happened or no longer matters.
pub async fn done(
    state: State<Arc<ApiState>>,
    headers: axum::http::HeaderMap,
    path: Path<Uuid>,
    body: axum::body::Bytes,
) -> Result<Json<Answered>, ApiError> {
    follow_up(state, headers, path, body, super::held::Decision::Done).await
}

async fn follow_up(
    State(state): State<Arc<ApiState>>,
    headers: axum::http::HeaderMap,
    Path(item_id): Path<Uuid>,
    body: axum::body::Bytes,
    decision: super::held::Decision,
) -> Result<Json<Answered>, ApiError> {
    let claims = authenticate(&state, &headers)?;
    // Through the caller's own queue, as `answer` reads it, and for the same
    // reasons: targeting is not decorative, and the authority is the item's
    // workspace's.
    let mine = state
        .actions
        .queue_for_user_everywhere(claims.subject, None, MAX_QUEUE_SCAN)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let Some(item) = mine.into_iter().find(|i| i.id == item_id) else {
        // Already settled reads as a conflict, as it does in `answer`: two
        // people choosing at once is the ordinary way to get here.
        let settled = state
            .actions
            .settled_for_user(claims.subject, item_id)
            .await
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        return Err(match settled {
            Some(state) => (
                StatusCode::CONFLICT,
                format!("this approval was already {}", state.as_str()),
            ),
            None => (StatusCode::NOT_FOUND, "no such approval".to_string()),
        });
    };
    if item.payload.get("followup").is_none() {
        return Err((
            StatusCode::CONFLICT,
            "this asks whether to approve, not what to do about a request that did not go"
                .to_string(),
        ));
    }
    require_in(
        &state,
        &claims,
        item.workspace_id,
        Authority::ApprovalsAnswer,
    )
    .await?;
    // A note is optional, and so is a body to carry one.
    let note = if body.is_empty() {
        None
    } else {
        serde_json::from_slice::<FollowUp>(&body)
            .map_err(|e| (StatusCode::BAD_REQUEST, format!("that is not a note: {e}")))?
            .note
    };
    let resumed = settle_followup(&state, &claims, &item, decision, note.as_deref()).await?;
    Ok(Json(Answered { resumed }))
}

/// How far into the caller's queue an answer will look for its item.
///
/// The read is bounded, so a person with more waiting than this could not answer
/// the oldest of it. Generous enough that it is not reachable in practice, and
/// bounded because an unbounded read here is one somebody else's backlog sets
/// the cost of.
const MAX_QUEUE_SCAN: i64 = 2_000;

/// What an approval is worth, from the item that recorded the request.
///
/// Everything it needs was put in the payload by `gated::raise`, which is the
/// tier that decided the request really was gated. Reading it back rather than
/// recomputing keeps the grant keyed on the shape that was actually refused.
///
/// `None` for an approval raised by hand through `/v1/approvals`: it holds a
/// conversation rather than standing for one request, so there is nothing to
/// grant.
fn grant_from(
    item: &super::actions::ActionItem,
    claims: &outturn_core::auth::SessionClaims,
    covers_unit: bool,
) -> Option<super::grant::NewGrant> {
    let record: GateRecord = serde_json::from_value(item.payload.clone()).ok()?;

    // The wider extent only where one was offered and the answerer ticked it.
    // Both conditions, because an offer nobody ticked is not a grant, and a tick
    // against an item that offered nothing asks for an extent the gate never
    // declared.
    let (extent, keyed_on) = match (covers_unit, record.covers.as_ref()) {
        (true, Some(covers)) => (super::grant::Extent::Unit, covers.unit.clone()),
        _ => (super::grant::Extent::Call, record.shape),
    };

    Some(super::grant::NewGrant {
        workspace_id: item.workspace_id,
        session_id: record.session_id,
        job_id: record.job_id,
        requires: record.requires,
        extent,
        keyed_on,
        granted_by: Some(claims.subject),
    })
}
