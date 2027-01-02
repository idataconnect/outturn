-- Daily token caps, per workspace and per agent. See docs/usage.md, "Daily
-- caps". The caps themselves are settings (`setting_overrides`); these two
-- tables hold what enforcing them needs to remember.

-- Tokens counted for model calls that are not in the ledger. The gateway adds
-- a row before a call and renews it while the call runs, and when the call ends
-- puts what it cost there until midnight UTC; the API deletes the row in the
-- transaction that writes the call's ledger row. A row past `expires_at` counts
-- for nothing, so a gateway lost mid-call holds nothing back for longer than
-- that.
create table token_reservations (
    id           uuid        primary key,
    workspace_id uuid        not null references workspaces (id) on delete cascade,
    -- Null for a call in no agent's conversation, which counts against the
    -- workspace's cap alone.
    agent_id     uuid,
    tokens       bigint      not null check (tokens >= 0),
    expires_at   timestamptz not null
);

create index token_reservations_workspace_idx on token_reservations (workspace_id, expires_at);

-- The holds that caps have taken, beside `inhibitors` rather than in it: which
-- hold is a cap's, what the cap was when it was taken, and the midnight it
-- lifts at.
create table token_cap_holds (
    workspace_id uuid        not null references workspaces (id) on delete cascade,
    -- The agent whose cap it is, or nil for the workspace's own cap. Nil
    -- rather than null so the primary key allows one hold per cap.
    agent_id     uuid        not null default '00000000-0000-0000-0000-000000000000',
    inhibitor_id uuid        not null,
    cap          bigint      not null,
    lifts_at     timestamptz not null,
    -- Set in the transaction that deletes the hold. The turns it parked are
    -- given back after that commits, and then this row is deleted; a row
    -- still here with this set is one whose turns may not have been.
    lifted_at    timestamptz,
    primary key (workspace_id, agent_id)
);
