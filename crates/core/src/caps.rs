//! Daily token caps: how many tokens a workspace, or one agent, may spend in
//! a UTC day. See docs/usage.md, "Daily caps".
//!
//! What counts is input, output and cache writes, from the ledger, plus what
//! is set aside for calls in flight. Cache reads are left out: they are most
//! of the tokens of a long conversation and cost a fraction of the rest.
//!
//! In core because two tiers need it. The gateway asks before every model call
//! (`admit`), and the API asks before it hands out a turn (`enforce`), deletes
//! a call's reservation once its ledger row is written (`settle`), and lifts
//! the holds that no longer apply (`review`). In between, when a call ends, the
//! gateway puts what it cost in the reservation (`measured`).
//!
//! A call is admitted while what is spent and set aside is under the cap, not
//! only when its own estimate would fit. So each turn can take the total past
//! the cap by the one call it has in flight, and no more, however wrong the
//! estimates are; and a cap smaller than one call still allows one.

use serde_json::Value;
use sqlx::{PgPool, Postgres, Transaction};
use uuid::Uuid;

use crate::egress::amount::grouped;
use crate::inhibitor::{Inhibitor, Scope, Strength};
use crate::llm::{ChatCompletionRequest, ContentPart, MessageContent, Usage, estimated_tokens};
use crate::model_settings::{PLATFORM_WORKSPACE, WORKSPACE_RANK};
use crate::time::{SignedDuration, Timestamp};

/// The setting that caps a workspace. Zero, or no row, is no cap.
pub const WORKSPACE_KEY: &str = "workspace_daily_tokens";
/// The setting that caps one agent.
pub const AGENT_KEY: &str = "agent_daily_tokens";

/// Who holds a cap's hold, as `inhibitors.held_by` records it.
pub const HOLDER: &str = "daily-token-cap";

/// How long a reservation counts without being renewed, in seconds.
///
/// Counted from and judged by the database's clock, as a job's lease is: the
/// pod that writes an expiry is not the one that reads it, and their clocks
/// differ.
const RESERVED_SECS: f64 = 120.0;

/// How often a call in flight renews its reservation: often enough that one
/// failed renewal does not let it lapse.
pub const RENEW_EVERY: std::time::Duration = std::time::Duration::from_secs(40);

/// Output tokens set aside for a call, or the request's own limit where that
/// is less. A typical round rather than the model's maximum, which would stop
/// work long before a cap was reached.
const OUTPUT_ESTIMATE: u64 = 2_048;

/// Input tokens set aside for an image, whatever its size in bytes.
const IMAGE_ESTIMATE: u64 = 1_600;

/// How long a statement here may wait, in milliseconds. The gateway makes a
/// person's model call wait on these, and carries on without them.
const STATEMENT_TIMEOUT: &str = "5000";

/// What was decided about one model call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Admission {
    /// No cap applies, and nothing was set aside.
    Uncapped,
    /// Under every cap, with this reservation made for the call.
    Reserved(Uuid),
    /// A cap is reached. The hold is taken, and this is its reason.
    Held(String),
}

/// What a request looks like it will cost, before it is made.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Estimate {
    pub input: u64,
    pub output: u64,
}

impl Estimate {
    /// Four characters to a token, the rule the runtime uses for a call whose
    /// provider never said. An image counts as a fixed number, since its
    /// base64 is no guide to its tokens.
    pub fn of(request: &ChatCompletionRequest) -> Self {
        let mut chars = 0usize;
        let mut images = 0u64;
        for message in &request.messages {
            match &message.content {
                MessageContent::Text(text) => chars += text.chars().count(),
                MessageContent::Parts(parts) => {
                    for part in parts {
                        match part {
                            ContentPart::Text { text } => chars += text.chars().count(),
                            ContentPart::ImageUrl { .. } => images += 1,
                        }
                    }
                }
            }
            for call in message.tool_calls.iter().flatten() {
                chars += call.function.arguments.chars().count();
            }
        }
        for tool in request.tools.iter().flatten() {
            chars += tool.function.description.as_deref().map_or(0, str::len);
            chars += tool
                .function
                .parameters
                .as_ref()
                .map_or(0, |p| p.to_string().len());
        }
        Self {
            input: u64::from(estimated_tokens(chars)) + images * IMAGE_ESTIMATE,
            output: request
                .max_tokens
                .map_or(OUTPUT_ESTIMATE, |most| u64::from(most).min(OUTPUT_ESTIMATE)),
        }
    }
}

/// What a reported usage counts for: input, output and cache writes.
pub fn counted(usage: &Usage) -> u64 {
    let written = usage
        .prompt_tokens_details
        .as_ref()
        .map_or(0, |d| d.cache_creation_tokens);
    u64::from(usage.prompt_tokens) + u64::from(usage.completion_tokens) + u64::from(written)
}

/// The caps that apply to a piece of work; zero is none.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Caps {
    workspace: u64,
    agent: u64,
}

impl Caps {
    fn none(self) -> bool {
        self.workspace == 0 && self.agent == 0
    }
}

/// Tokens counted against one cap.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Spent {
    /// In the ledger today.
    used: u64,
    /// Set aside for calls in flight.
    reserved: u64,
}

impl Spent {
    fn reaches(self, cap: u64) -> bool {
        cap > 0 && self.used.saturating_add(self.reserved) >= cap
    }
}

/// The caps on `workspace` and on `agent`, where there is one.
///
/// The workspace's own row, else the operator's. An agent's is its template's
/// fixed value, else its own row, else the workspace's default for its agents,
/// else the operator's -- the order every setting is resolved in.
async fn caps_on(pool: &PgPool, workspace: Uuid, agent: Option<Uuid>) -> Result<Caps, sqlx::Error> {
    // The platform's rows are the defaults for workspaces. Its own work, such
    // as an operator testing a model, is not capped by them.
    if workspace == PLATFORM_WORKSPACE {
        return Ok(Caps::default());
    }
    let nil = Uuid::nil();
    let (rows, fixed) =
        crate::model_settings::chosen(pool, workspace, agent, None, &[WORKSPACE_KEY, AGENT_KEY])
            .await?;
    // The nearest level's value, leaving out levels nearer than `from`.
    let nearest = |key: &str, from: i32| {
        rows.iter()
            .filter(|(k, _, rank)| k == key && *rank >= from)
            .min_by_key(|(_, _, rank)| *rank)
            .and_then(|(_, value, _)| value.as_u64())
            .unwrap_or(0)
    };
    Ok(Caps {
        // Set for a workspace and never for an agent.
        workspace: nearest(WORKSPACE_KEY, WORKSPACE_RANK),
        agent: match agent {
            Some(agent) if agent != nil => fixed
                .as_ref()
                .and_then(|f| f.get(AGENT_KEY))
                .and_then(Value::as_u64)
                .unwrap_or_else(|| nearest(AGENT_KEY, 0)),
            // Work in no agent's conversation has no agent's cap.
            _ => 0,
        },
    })
}

/// The caps in force on `workspace` and on one of its agents; zero is none.
pub async fn in_force(
    pool: &PgPool,
    workspace: Uuid,
    agent: Uuid,
) -> Result<(u64, u64), sqlx::Error> {
    let caps = caps_on(pool, workspace, Some(agent)).await?;
    Ok((caps.workspace, caps.agent))
}

/// Midnight UTC opening the day `now` is in, and the one closing it.
fn day(now: Timestamp) -> (Timestamp, Timestamp) {
    let opens = Timestamp::utc_midnight(now.utc_date()).unwrap_or(now);
    (opens, opens + SignedDuration::from_hours(24))
}

/// The midnight UTC that closes the day `now` is in.
pub fn midnight_after(now: Timestamp) -> Timestamp {
    day(now).1
}

/// Starts a transaction holding the workspace's lock, so two calls starting at
/// once cannot both be admitted on what the other had not set aside yet.
async fn locked(
    pool: &PgPool,
    workspace: Uuid,
) -> Result<Transaction<'static, Postgres>, sqlx::Error> {
    let mut tx = pool.begin().await?;
    sqlx::query("select set_config('statement_timeout', $1, true)")
        .bind(STATEMENT_TIMEOUT)
        .execute(&mut *tx)
        .await?;
    // A statement of its own: the ones after it then read what the last holder
    // of the lock committed.
    sqlx::query("select pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("token-caps:{workspace}"))
        .execute(&mut *tx)
        .await?;
    Ok(tx)
}

/// What the workspace and the agent have spent and set aside.
///
/// The ledger and the reservations in one statement. `settle` deletes a
/// reservation after its ledger row is committed, so one snapshot sees a
/// finished call in at least one of the two, and never in neither.
async fn spent(
    tx: &mut Transaction<'_, Postgres>,
    workspace: Uuid,
    agent: Option<Uuid>,
    now: Timestamp,
) -> Result<(Spent, Spent), sqlx::Error> {
    let (used, agent_used, reserved, agent_reserved): (i64, i64, i64, i64) = sqlx::query_as(
        "select ledger.*, held.* from \
           (select coalesce(sum(n), 0)::bigint, \
                   coalesce(sum(n) filter (where agent_id = $2), 0)::bigint \
              from (select agent_id, prompt_tokens::bigint + completion_tokens \
                           + cache_write_tokens as n \
                      from usage_ledger \
                     where workspace_id = $1 and occurred_at >= $3) calls) ledger, \
           (select coalesce(sum(tokens), 0)::bigint, \
                   coalesce(sum(tokens) filter (where agent_id = $2), 0)::bigint \
              from token_reservations \
             where workspace_id = $1 and expires_at > now()) held",
    )
    .bind(workspace)
    .bind(agent)
    .bind(day(now).0)
    .fetch_one(&mut **tx)
    .await?;
    let whole = |n: i64| u64::try_from(n).unwrap_or(0);
    Ok((
        Spent {
            used: whole(used),
            reserved: whole(reserved),
        },
        Spent {
            used: whole(agent_used),
            reserved: whole(agent_reserved),
        },
    ))
}

/// What a cap's hold says: which cap, the figure, and when it lifts.
///
/// No full stop: the page showing it goes on with what happens next.
fn reason(whose: &str, cap: u64, spent: Spent, lifts_at: Timestamp) -> String {
    let figure = if spent.used >= cap {
        format!("{} tokens used today", grouped(spent.used))
    } else {
        format!(
            "{} tokens used today and {} set aside for calls in progress",
            grouped(spent.used),
            grouped(spent.reserved)
        )
    };
    format!(
        "The daily token cap for this {whose} is reached: {figure}, of {} allowed. It lifts at \
         00:00 UTC on {}",
        grouped(cap),
        lifts_at.as_jiff().strftime("%A %-d %B")
    )
}

/// Takes the hold of each cap that is reached, and says why; none where
/// neither is.
async fn hold_where_reached(
    tx: &mut Transaction<'_, Postgres>,
    workspace: Uuid,
    agent: Option<Uuid>,
    caps: Caps,
    now: Timestamp,
) -> Result<Option<String>, sqlx::Error> {
    let (whole, own) = spent(tx, workspace, agent, now).await?;
    let mut why = Vec::new();
    if whole.reaches(caps.workspace) {
        why.push(hold(tx, workspace, None, caps.workspace, whole, now).await?);
    }
    if agent.is_some() && own.reaches(caps.agent) {
        why.push(hold(tx, workspace, agent, caps.agent, own, now).await?);
    }
    Ok((!why.is_empty()).then(|| why.join("; ")))
}

/// Takes one cap's hold, or finds the one already taken. Returns its reason.
///
/// Where what it says has changed -- another cap, another day, or calls in
/// flight since recorded for what they cost -- the standing hold is reworded
/// rather than taken again.
async fn hold(
    tx: &mut Transaction<'_, Postgres>,
    workspace: Uuid,
    agent: Option<Uuid>,
    cap: u64,
    spent: Spent,
    now: Timestamp,
) -> Result<String, sqlx::Error> {
    let whose = if agent.is_some() {
        "agent"
    } else {
        "workspace"
    };
    let lifts_at = day(now).1;
    let stored_cap = i64::try_from(cap).unwrap_or(i64::MAX);
    let standing: Option<(Uuid, String, i64, Timestamp)> = sqlx::query_as(
        "select i.id, i.reason, h.cap, h.lifts_at \
           from token_cap_holds h join inhibitors i on i.id = h.inhibitor_id \
          where h.workspace_id = $1 and h.agent_id = $2",
    )
    .bind(workspace)
    .bind(agent.unwrap_or(Uuid::nil()))
    .fetch_optional(&mut **tx)
    .await?;

    let why = reason(whose, cap, spent, lifts_at);
    let id = match standing {
        Some((_, said, was, until)) if said == why && was == stored_cap && until == lifts_at => {
            return Ok(said);
        }
        Some((id, ..)) => {
            sqlx::query("update inhibitors set reason = $2 where id = $1")
                .bind(id)
                .bind(&why)
                .execute(&mut **tx)
                .await?;
            id
        }
        None => {
            let id = Uuid::now_v7();
            sqlx::query(
                "insert into inhibitors \
                     (id, level, workspace_id, agent_id, strength, reason, held_by) \
                 values ($1, $2, $3, $4, $5, $6, $7)",
            )
            .bind(id)
            .bind(whose)
            .bind(workspace)
            .bind(agent)
            // Suspended, not stopped: it lifts without a person, so a turn it
            // refuses is parked and carries on when it does.
            .bind(Strength::Suspended.as_str())
            .bind(&why)
            .bind(HOLDER)
            .execute(&mut **tx)
            .await?;
            tracing::warn!(
                workspace_id = %workspace,
                agent_id = ?agent,
                cap,
                used = spent.used,
                reserved = spent.reserved,
                "a daily token cap was reached"
            );
            id
        }
    };
    sqlx::query(
        "insert into token_cap_holds (workspace_id, agent_id, inhibitor_id, cap, lifts_at) \
         values ($1, $2, $3, $4, $5) \
         on conflict (workspace_id, agent_id) do update \
             set inhibitor_id = excluded.inhibitor_id, cap = excluded.cap, \
                 lifts_at = excluded.lifts_at, lifted_at = null",
    )
    .bind(workspace)
    .bind(agent.unwrap_or(Uuid::nil()))
    .bind(id)
    .bind(stored_cap)
    .bind(lifts_at)
    .execute(&mut **tx)
    .await?;
    Ok(why)
}

/// Decides whether a model call may start, and sets its estimate aside.
///
/// The agent is the session's own, looked up rather than taken from the
/// caller: the gateway's token names a session and no agent.
pub async fn admit(
    pool: &PgPool,
    workspace: Uuid,
    session: Uuid,
    traffic: &str,
    estimate: Estimate,
    now: Timestamp,
) -> Result<Admission, sqlx::Error> {
    let agent: Option<Uuid> = sqlx::query_scalar(
        "select agent_id from agent_sessions where id = $1 and workspace_id = $2",
    )
    .bind(session)
    .bind(workspace)
    .fetch_optional(pool)
    .await?;
    let caps = caps_on(pool, workspace, agent).await?;
    if caps.none() {
        return Ok(Admission::Uncapped);
    }

    // What this conversation's last call of the same kind read from the cache
    // or wrote to it is likely to be read from it again, and a cache read does
    // not count. Without this a long cached conversation sets its whole length
    // aside on every call.
    let cached: Option<i64> = sqlx::query_scalar(
        "select cache_read_tokens::bigint + cache_write_tokens from usage_ledger \
         where workspace_id = $1 and session_id = $2 and traffic_type = $3 \
         order by id desc limit 1",
    )
    .bind(workspace)
    .bind(session)
    .bind(traffic)
    .fetch_optional(pool)
    .await?;
    let cached = u64::try_from(cached.unwrap_or(0)).unwrap_or(0);
    let tokens = estimate.input.saturating_sub(cached) + estimate.output;

    let mut tx = locked(pool, workspace).await?;
    if let Some(why) = hold_where_reached(&mut tx, workspace, agent, caps, now).await? {
        tx.commit().await?;
        return Ok(Admission::Held(why));
    }
    let id = Uuid::now_v7();
    sqlx::query(
        "insert into token_reservations (id, workspace_id, agent_id, tokens, expires_at) \
         values ($1, $2, $3, $4, now() + make_interval(secs => $5))",
    )
    .bind(id)
    .bind(workspace)
    .bind(agent)
    .bind(i64::try_from(tokens).unwrap_or(i64::MAX))
    .bind(RESERVED_SECS)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Admission::Reserved(id))
}

/// Takes the holds of any cap already reached, for a turn about to be prepared.
///
/// A turn whose last call reached the cap asks for nothing more, so without
/// this the next turn would be prepared and handed out before the gateway
/// refused its first call.
pub async fn enforce(
    pool: &PgPool,
    workspace: Uuid,
    agent: Uuid,
    now: Timestamp,
) -> Result<(), sqlx::Error> {
    let caps = caps_on(pool, workspace, Some(agent)).await?;
    if caps.none() {
        return Ok(());
    }
    let mut tx = locked(pool, workspace).await?;
    hold_where_reached(&mut tx, workspace, Some(agent), caps, now).await?;
    tx.commit().await
}

/// Keeps a reservation counting while its call runs.
///
/// Never sooner than it already would expire: a renewal can arrive after the
/// call has ended and been given longer.
pub async fn renew(pool: &PgPool, reservation: Uuid) -> Result<(), sqlx::Error> {
    sqlx::query(
        "update token_reservations \
         set expires_at = greatest(expires_at, now() + make_interval(secs => $2)) \
         where id = $1",
    )
    .bind(reservation)
    .bind(RESERVED_SECS)
    .execute(pool)
    .await?;
    Ok(())
}

/// Puts what a call turned out to cost in its reservation, in place of the
/// estimate. The ledger has the same figure only once the runtime has reported
/// it and the API has written it, and the turn may ask for its next call before
/// then.
///
/// `until` is how long it counts where nothing will settle it, or `None` for as
/// long as a renewal gives.
pub async fn measured(
    pool: &PgPool,
    reservation: Uuid,
    tokens: u64,
    until: Option<Timestamp>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "update token_reservations \
         set tokens = $2, \
             expires_at = coalesce($4, \
                 greatest(expires_at, now() + make_interval(secs => $3))) \
         where id = $1",
    )
    .bind(reservation)
    .bind(i64::try_from(tokens).unwrap_or(i64::MAX))
    .bind(RESERVED_SECS)
    .bind(until)
    .execute(pool)
    .await?;
    Ok(())
}

/// Deletes a call's reservation: its ledger row is written, or the call was
/// never answered and nothing will be. Only one of `workspace`'s, since the id
/// is what a runtime reported.
pub async fn settle(pool: &PgPool, workspace: Uuid, reservation: Uuid) -> Result<(), sqlx::Error> {
    sqlx::query("delete from token_reservations where id = $1 and workspace_id = $2")
        .bind(reservation)
        .bind(workspace)
        .execute(pool)
        .await?;
    Ok(())
}

/// Lifts every cap's hold that no longer applies -- the day is over, the cap
/// was raised or removed, or the calls in flight cost less than was set aside
/// -- and gives back the turns it parked. Returns how many were lifted.
///
/// Only the cap's own row in `inhibitors` is deleted. A turn another hold
/// still covers is given back too, evaluates every hold again and parks again.
pub async fn review(pool: &PgPool, now: Timestamp) -> Result<usize, sqlx::Error> {
    sqlx::query("delete from token_reservations where expires_at <= now()")
        .execute(pool)
        .await?;
    let standing: Vec<(Uuid, Uuid)> =
        sqlx::query_as("select workspace_id, agent_id from token_cap_holds")
            .fetch_all(pool)
            .await?;
    let mut lifted = 0;
    for (workspace, agent) in standing {
        let agent = (!agent.is_nil()).then_some(agent);
        // One workspace that cannot be read does not keep the rest held.
        match lift_if_over(pool, workspace, agent, now).await {
            Ok(true) => lifted += 1,
            Ok(false) => {}
            Err(e) => tracing::warn!(
                workspace_id = %workspace,
                error = %e,
                "could not review a daily token cap's hold"
            ),
        }
    }
    Ok(lifted)
}

async fn lift_if_over(
    pool: &PgPool,
    workspace: Uuid,
    agent: Option<Uuid>,
    now: Timestamp,
) -> Result<bool, sqlx::Error> {
    let caps = caps_on(pool, workspace, agent).await?;
    let mut tx = locked(pool, workspace).await?;
    // Read again under the lock: another replica may have lifted it.
    let row: Option<(Uuid, bool)> = sqlx::query_as(
        "select h.inhibitor_id, h.lifted_at is null and i.id is not null \
           from token_cap_holds h left join inhibitors i on i.id = h.inhibitor_id \
          where h.workspace_id = $1 and h.agent_id = $2",
    )
    .bind(workspace)
    .bind(agent.unwrap_or(Uuid::nil()))
    .fetch_optional(&mut *tx)
    .await?;
    let Some((inhibitor, standing)) = row else {
        return Ok(false);
    };
    if standing {
        let (whole, own) = spent(&mut tx, workspace, agent, now).await?;
        let (spent, cap) = match agent {
            Some(_) => (own, caps.agent),
            None => (whole, caps.workspace),
        };
        if spent.reaches(cap) {
            // Still reached; what it says may have changed.
            hold(&mut tx, workspace, agent, cap, spent, now).await?;
            tx.commit().await?;
            return Ok(false);
        }
        sqlx::query("delete from inhibitors where id = $1")
            .bind(inhibitor)
            .execute(&mut *tx)
            .await?;
        sqlx::query("update token_cap_holds set lifted_at = $2 where inhibitor_id = $1")
            .bind(inhibitor)
            .bind(now)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;

    // After the commit, and not in it. A turn parking right now looks for its
    // hold once it has parked, and gives itself back where there is none; so
    // the hold has to be gone before this looks for parked turns, or a turn
    // could park between the two and be missed by both.
    let scope = match agent {
        Some(agent_id) => Scope::Agent {
            workspace_id: workspace,
            agent_id,
        },
        None => Scope::Workspace {
            workspace_id: workspace,
        },
    };
    let resumed = crate::jobs::resume_for_scope(pool, &scope)
        .await
        .map_err(|e| sqlx::Error::Protocol(e.to_string()))?;
    sqlx::query("delete from token_cap_holds where inhibitor_id = $1")
        .bind(inhibitor)
        .execute(pool)
        .await?;
    tracing::info!(
        workspace_id = %workspace,
        agent_id = ?agent,
        resumed,
        "a daily token cap's hold was lifted"
    );
    Ok(true)
}

/// Gives back the turns a cap parked in `scope`, where a stop has just been
/// taken over it. Returns how many.
///
/// Each is then refused by the stop and latches its session, as a turn waiting
/// in the queue does. Left parked, it would be missed by a stop released before
/// the cap's hold lifts, and would carry on by itself afterwards. A turn in a
/// conversation that is also waiting on an approval or a sleep is left: a stop
/// does not latch that one.
pub async fn give_back_to_a_stop(pool: &PgPool, scope: &Scope) -> Result<u64, sqlx::Error> {
    use crate::jobs::JobState;
    let (workspace, agent) = match scope {
        Scope::Workspace { workspace_id } => (*workspace_id, None),
        Scope::Agent {
            workspace_id,
            agent_id,
        } => (*workspace_id, Some(*agent_id)),
        // Nothing takes a stop at these.
        Scope::Platform | Scope::Session { .. } => return Ok(0),
    };
    let sql = format!(
        "update jobs j set state = {pending}, run_after = now(), last_error = null, \
                updated_at = now() \
         where j.state = {parked} and j.workspace_id = $1 \
           and ($2::uuid is null or (j.payload->>'agent_id')::uuid = $2) \
           and exists (select 1 from token_cap_holds h \
                        where h.workspace_id = $1 and h.lifted_at is null \
                          and h.agent_id in ($3, (j.payload->>'agent_id')::uuid)) \
           and not exists (select 1 from inhibitors i \
                            where i.level = 'session' and i.strength = 'suspended' \
                              and i.session_id = (j.payload->>'session_id')::uuid)",
        pending = JobState::Pending.quoted(),
        parked = JobState::Parked.quoted()
    );
    Ok(sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(workspace)
        .bind(agent)
        .bind(Uuid::nil())
        .execute(pool)
        .await?
        .rows_affected())
}

/// Whether daily token caps are all that holds a piece of work, so that it
/// carries on once there are tokens again. False where nothing holds it.
pub fn only_caps(holds: &[Inhibitor]) -> bool {
    !holds.is_empty() && holds.iter().all(|hold| hold.held_by == HOLDER)
}

/// What a cap's hold says, for a conversation with a turn parked under it;
/// none where no turn is waiting or no cap's hold covers it.
pub async fn holding(
    pool: &PgPool,
    workspace: Uuid,
    session: Uuid,
) -> Result<Option<String>, sqlx::Error> {
    // Any parked turn, not `live_turn`: that names a message sent since as
    // queued, over the turn still parked in front of it.
    let sql = format!(
        "select i.reason from token_cap_holds h \
           join inhibitors i on i.id = h.inhibitor_id \
          where h.workspace_id = $1 \
            and (h.agent_id = $3 \
                 or h.agent_id = (select agent_id from agent_sessions where id = $2)) \
            and exists (select 1 from jobs where state = {parked} \
                         and (payload->>'session_id')::uuid = $2) \
          order by h.agent_id",
        parked = crate::jobs::JobState::Parked.quoted()
    );
    let why: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(workspace)
        .bind(session)
        .bind(Uuid::nil())
        .fetch_all(pool)
        .await?;
    Ok((!why.is_empty()).then(|| why.join("; ")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(body: Value) -> ChatCompletionRequest {
        serde_json::from_value(body).expect("a request")
    }

    #[test]
    fn an_estimate_counts_words_and_not_an_images_bytes() {
        let plain = Estimate::of(&request(serde_json::json!({
            "model": "m",
            "messages": [{"role": "user", "content": "x".repeat(400)}],
        })));
        assert_eq!(plain.input, 100);
        assert_eq!(plain.output, OUTPUT_ESTIMATE);

        let picture = Estimate::of(&request(serde_json::json!({
            "model": "m",
            "max_tokens": 32,
            "messages": [{"role": "user", "content": [
                {"type": "text", "text": "what is this"},
                {"type": "image_url", "image_url": {
                    "url": format!("data:image/png;base64,{}", "A".repeat(1_000_000))
                }},
            ]}],
        })));
        assert_eq!(picture.input, 3 + IMAGE_ESTIMATE);
        assert_eq!(picture.output, 32, "the request's own limit where lower");
    }

    #[test]
    fn a_day_is_utc_midnight_to_midnight() {
        let at = Timestamp::parse_rfc3339("2026-12-31T23:59:59Z").unwrap();
        let (opens, closes) = day(at);
        assert_eq!(
            opens,
            Timestamp::parse_rfc3339("2026-12-31T00:00:00Z").unwrap()
        );
        assert_eq!(
            closes,
            Timestamp::parse_rfc3339("2027-01-01T00:00:00Z").unwrap()
        );
    }

    #[test]
    fn a_reason_names_the_cap_the_figure_and_the_midnight() {
        let lifts = Timestamp::parse_rfc3339("2027-01-01T00:00:00Z").unwrap();
        let over = Spent {
            used: 1_204_512,
            reserved: 900,
        };
        assert_eq!(
            reason("workspace", 1_000_000, over, lifts),
            "The daily token cap for this workspace is reached: 1,204,512 tokens used today, of \
             1,000,000 allowed. It lifts at 00:00 UTC on Friday 1 January"
        );
        let pending = Spent {
            used: 900,
            reserved: 2_100,
        };
        assert_eq!(
            reason("agent", 3_000, pending, lifts),
            "The daily token cap for this agent is reached: 900 tokens used today and 2,100 set \
             aside for calls in progress, of 3,000 allowed. It lifts at 00:00 UTC on Friday 1 January"
        );
    }

    #[test]
    fn no_cap_is_never_reached() {
        let lots = Spent {
            used: u64::MAX,
            reserved: 1,
        };
        assert!(!lots.reaches(0));
        assert!(lots.reaches(1));
        assert!(!Spent::default().reaches(1));
    }
}
