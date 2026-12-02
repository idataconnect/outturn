-- Several held requests under one approval. See docs/approvals.md, "Approval sets".

-- An agent that makes several gated calls in one turn has them all held under
-- the one approval the first raised, and a person approves or declines them
-- together. Until this an item held one request, and the second and third
-- calls of the turn were told they were waiting on a person while nothing held
-- them.
drop index held_requests_item_idx;
create index held_requests_item_idx on held_requests (workspace_id, item_id);
