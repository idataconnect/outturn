//! The usage ledger: one row per model call, with every dimension a bill
//! might be cut along.
//!
//! Append-only, tokens not prices, exported rather than summed. See
//! `migrations/0004_usage_ledger.sql` for why, and docs/routing.md for the
//! columns that routing will fill in once workspaces can bring their own keys.

mod postgres;

use async_trait::async_trait;
use outturn_core::time::Timestamp;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub use postgres::{LedgerTiming, PostgresUsageStore};

/// The workspace the platform's own work bills to.
pub const PLATFORM_WORKSPACE: Uuid = outturn_core::model_settings::PLATFORM_WORKSPACE;

/// How often the holds of daily token caps are looked at again: how long after
/// midnight, or after a cap is raised, a held conversation may wait.
const CAP_REVIEW_EVERY: std::time::Duration = std::time::Duration::from_secs(5);

/// Deletes the tokens set aside for a call, now that its row is in the ledger.
///
/// After the row rather than with it, so a call is briefly counted twice and
/// never not at all. Best effort: what is not deleted expires by itself.
///
/// Not for a row whose source is `Unknown`. Its zeros count for nothing, and
/// the reservation holds the gateway's estimate for the day.
pub async fn settle(pool: &sqlx::PgPool, workspace_id: Uuid, reservation: Option<Uuid>) {
    let Some(reservation) = reservation else {
        return;
    };
    if let Err(e) = outturn_core::caps::settle(pool, workspace_id, reservation).await {
        tracing::warn!(error = %e, "could not delete a recorded call's token reservation");
    }
}

/// Lifts the holds of daily token caps that no longer apply, and deletes
/// reservations nobody renewed. Every replica runs it; each hold is lifted
/// under its workspace's lock, so two at once lift it once.
pub fn spawn_cap_review(pool: sqlx::PgPool, shutdown: outturn_core::lifecycle::Shutdown) {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(CAP_REVIEW_EVERY);
        loop {
            tokio::select! {
                _ = shutdown.wait() => return,
                _ = ticker.tick() => {
                    if let Err(e) = outturn_core::caps::review(&pool, Timestamp::now()).await {
                        tracing::warn!(error = %e, "could not review the holds of daily token caps");
                    }
                }
            }
        }
    });
}

/// One model call, as it will appear on a bill.
#[derive(Debug, Clone, Serialize)]
pub struct UsageEntry {
    pub id: Uuid,
    pub workspace_id: Uuid,
    pub occurred_at: Timestamp,
    pub agent_id: Option<Uuid>,
    pub session_id: Option<Uuid>,
    pub user_id: Option<Uuid>,
    /// The workspace's own label for whose conversation this was.
    pub account: Option<String>,
    pub reply_id: Option<Uuid>,
    pub job_id: Option<Uuid>,
    pub round: i32,
    pub traffic_type: String,
    pub endpoint: String,
    pub model: String,
    pub credential_owner: String,
    pub fallback: String,
    pub prompt_tokens: i32,
    pub completion_tokens: i32,
    pub cache_read_tokens: i32,
    pub cache_write_tokens: i32,
    pub reasoning_tokens: i32,
    /// Where the counts above came from, so a reader of an export can tell a
    /// measured row from an estimated one without asking.
    pub usage_source: String,
    /// The provider's usage object as it came off the wire.
    pub provider_usage: Option<serde_json::Value>,
    pub service_tier: Option<String>,
}

/// Where a row's token counts came from.
///
/// Kept beside the counts because zeros are ambiguous without it: a round that
/// genuinely cost nothing and a round nobody measured are written the same way,
/// and the difference is exactly what a disputed bill turns on. It also cannot
/// be worked out later -- a row that did not record it never will -- so it is
/// written from the first row rather than added once somebody asks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UsageSource {
    /// The provider said so, and the call ran to its end.
    Reported,
    /// The provider said so, but the call was cut short: real numbers for a
    /// partial answer. Anthropic and Gemini both leave these behind when a
    /// stream stops, because they report as they go.
    ReportedPartial,
    /// Nothing was reported and the tokens were counted here. Arithmetic of
    /// ours, not a provider's figure, and marked so it is never mistaken for
    /// one.
    Estimated,
    /// Nothing was reported and nothing could be counted. The zeros mean "not
    /// measured" and say so, rather than looking like a free turn.
    Unknown,
}

impl UsageSource {
    /// The spelling the column checks against.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Reported => "reported",
            Self::ReportedPartial => "reported_partial",
            Self::Estimated => "estimated",
            Self::Unknown => "unknown",
        }
    }
}

/// What a caller records. The id and timestamp are the store's.
///
/// Serialized into the log when it cannot be written, so the usage can be
/// recovered from there.
#[derive(Debug, Clone, Serialize)]
pub struct RecordUsage {
    /// Identifies the model call. Recording the same key twice in a workspace
    /// leaves one row, so a call that is made again needs a new key.
    pub call_key: Uuid,
    pub workspace_id: Uuid,
    pub agent_id: Option<Uuid>,
    pub session_id: Option<Uuid>,
    pub user_id: Option<Uuid>,
    pub account: Option<String>,
    pub reply_id: Option<Uuid>,
    pub job_id: Option<Uuid>,
    pub round: i32,
    pub traffic_type: String,
    pub endpoint: String,
    pub model: String,
    pub credential_owner: String,
    pub fallback: String,
    pub prompt_tokens: i32,
    pub completion_tokens: i32,
    pub cache_read_tokens: i32,
    pub cache_write_tokens: i32,
    pub reasoning_tokens: i32,
    /// Where the counts above came from. See [`UsageSource`].
    pub usage_source: UsageSource,
    pub provider_usage: Option<serde_json::Value>,
    pub service_tier: Option<String>,
}

/// A page of the ledger.
#[derive(Debug, Serialize)]
pub struct UsagePage {
    pub entries: Vec<UsageEntry>,
    /// The last id in `entries`, to pass back as `after`. Absent when the page
    /// is empty, which is how a reader knows it has everything.
    pub next: Option<Uuid>,
}

/// What a dashboard asks for: sums, not rows.
///
/// The export is the product and stays the product -- this is a reading of it,
/// computed where the rows are. A browser folding the ledger itself would have
/// to page every row of the window down the wire to show one number, which is
/// fine at a dev machine's volumes and wrong at a real deployment's.
///
/// Every figure here is tokens. Nothing in this codebase knows a price, for the
/// reason the ledger gives: rate cards change and disputes happen.
#[derive(Debug, Clone, Serialize)]
pub struct UsageSummary {
    /// The window these figures cover, echoed back so a reader of the JSON
    /// knows what was asked rather than inferring it from the numbers.
    pub from: Timestamp,
    pub to: Timestamp,
    pub totals: UsageTotals,
    /// One entry per day in the window, including days nothing happened --
    /// see [`UsageStore::summarize`]. Ascending.
    pub daily: Vec<UsageBucket>,
    /// The dimensions a reader cuts by, each already ordered and capped.
    pub by_workspace: Vec<UsageSlice>,
    pub by_model: Vec<UsageSlice>,
    pub by_agent: Vec<UsageSlice>,
    pub by_account: Vec<UsageSlice>,
    /// How much of the window's tokens came from rows nobody measured. A
    /// dashboard that shows totals without this presents an estimate as a fact.
    pub by_source: Vec<UsageSlice>,
    /// What class of work spent the tokens: an agent answering somebody
    /// (`assistant`), against the platform's own naming and compaction. Those
    /// rows carry no agent, so without this cut they surface only as an
    /// unattributed row with nothing saying what they were.
    pub by_traffic: Vec<UsageSlice>,
}

/// The window's headline figures.
#[derive(Debug, Clone, Default, Serialize)]
pub struct UsageTotals {
    pub calls: i64,
    pub prompt_tokens: i64,
    pub completion_tokens: i64,
    pub cache_read_tokens: i64,
    pub cache_write_tokens: i64,
    pub reasoning_tokens: i64,
    /// Distinct sessions, agents and workspaces the window touched.
    pub sessions: i64,
    pub agents: i64,
    pub workspaces: i64,
}

/// One day of the window.
#[derive(Debug, Clone, Serialize)]
pub struct UsageBucket {
    /// Midnight UTC opening the day.
    pub at: Timestamp,
    pub calls: i64,
    pub prompt_tokens: i64,
    pub completion_tokens: i64,
    pub cache_read_tokens: i64,
    pub cache_write_tokens: i64,
    pub reasoning_tokens: i64,
}

/// One cut of the window along some dimension.
#[derive(Debug, Clone, Serialize)]
pub struct UsageSlice {
    /// The dimension's value: a model name, a workspace id, an account label.
    /// A null column -- an unattributed agent, a session with no account --
    /// comes back as `None` rather than as an invented label.
    pub key: Option<String>,
    /// What to call it on a page, where the key is an id. Absent where the key
    /// already reads as a name.
    pub label: Option<String>,
    pub calls: i64,
    pub tokens: i64,
}

#[derive(Debug, thiserror::Error)]
pub enum UsageError {
    #[error("usage store error: {0}")]
    Internal(String),
}

#[async_trait]
pub trait UsageStore: Send + Sync {
    /// Writes one row, trying again when an attempt fails. When every attempt
    /// has failed, the row is logged at error and the last failure returned.
    async fn record(&self, entry: RecordUsage) -> Result<(), UsageError>;

    /// A workspace's rows in id order -- which is time order, ids being UUIDv7 --
    /// within a window, from a cursor. Rows younger than the settling delay are
    /// left out, because a row with an earlier id may not have committed yet.
    /// Stable for a closed window that has settled: nothing is ever updated or
    /// deleted, so the same call returns the same rows.
    async fn export(
        &self,
        workspace_id: Uuid,
        from: Option<Timestamp>,
        to: Option<Timestamp>,
        after: Option<Uuid>,
        limit: i64,
    ) -> Result<UsagePage, UsageError>;

    /// The window summed, for a dashboard.
    ///
    /// `workspace_id` of `None` means every workspace, which only a system
    /// administrator ever gets -- the route is what enforces that, the same way
    /// the export's does.
    ///
    /// Days with no rows are filled in with zeros rather than omitted. A chart
    /// drawn from a series that skips its empty days draws a quiet day as no
    /// day at all, which reads as a shorter window rather than an idle one.
    async fn summarize(
        &self,
        workspace_id: Option<Uuid>,
        from: Timestamp,
        to: Timestamp,
    ) -> Result<UsageSummary, UsageError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The spellings are the ones the column checks against. A value the
    /// database refuses fails the insert, which loses the row rather than the
    /// provenance -- so these are pinned rather than trusted to stay in step.
    #[test]
    fn every_source_spells_itself_the_way_the_column_expects() {
        assert_eq!(UsageSource::Reported.as_str(), "reported");
        assert_eq!(UsageSource::ReportedPartial.as_str(), "reported_partial");
        assert_eq!(UsageSource::Estimated.as_str(), "estimated");
        assert_eq!(UsageSource::Unknown.as_str(), "unknown");
    }

    /// The names survive a round trip, since an export is read by whoever is
    /// arguing about the bill.
    #[test]
    fn a_source_survives_being_written_down_and_read_back() {
        for source in [
            UsageSource::Reported,
            UsageSource::ReportedPartial,
            UsageSource::Estimated,
            UsageSource::Unknown,
        ] {
            let json = serde_json::to_string(&source).expect("serialize");
            assert_eq!(
                json,
                format!("\"{}\"", source.as_str()),
                "the wire spelling and the column spelling must not drift apart"
            );
            let back: UsageSource = serde_json::from_str(&json).expect("deserialize");
            assert_eq!(back, source);
        }
    }
}
