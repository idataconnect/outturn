-- A key for each model call, so that writing a ledger row twice records the
-- call once. See docs/usage.md, "How rows get written".

-- An insert can commit after the API stopped waiting for it. The API then
-- tries again with a new id, because the export pages by id and the old one is
-- too old to use, and this key is what the two attempts have in common.
--
-- Null on every row written before this, and on rows an older API writes during
-- a rolling deploy. A unique index allows any number of nulls.
alter table usage_ledger add column call_key uuid;

-- A plain build, because `concurrently` is not supported on a partitioned
-- table. The ledger can be neither read nor written until this migration
-- commits.
create unique index usage_ledger_call_key_idx on usage_ledger (workspace_id, call_key);
