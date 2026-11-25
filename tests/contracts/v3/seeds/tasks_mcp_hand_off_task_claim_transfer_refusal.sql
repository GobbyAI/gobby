-- Three sessions of the case project with fixed ids and no credential: the named holder (seq 2),
-- the recipient (seq 3) and the session that really holds the claim (seq 4), with one open task
-- claimed by the last. The seeded coordinator, an unspawned root session, names the holder that
-- no longer owns the task, so the locked transfer finds a stale holder and moves nothing.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, had_edits, message_count, turn_count, tool_call_count)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3bc5f1', 'synthetic-former-holder', (SELECT machine_id FROM sessions WHERE external_id = 'tasks_mcp_hand_off_task_claim_transfer_refusal/coordinator'), 'claude', 'f61d1d24-171b-5561-b6dc-ddfbd5f7e63d', 'active', 2, FALSE, 0, 0, 0),
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3bc5f2', 'synthetic-recipient', (SELECT machine_id FROM sessions WHERE external_id = 'tasks_mcp_hand_off_task_claim_transfer_refusal/coordinator'), 'claude', 'f61d1d24-171b-5561-b6dc-ddfbd5f7e63d', 'active', 3, FALSE, 0, 0, 0),
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3bc5f3', 'synthetic-holder', (SELECT machine_id FROM sessions WHERE external_id = 'tasks_mcp_hand_off_task_claim_transfer_refusal/coordinator'), 'claude', 'f61d1d24-171b-5561-b6dc-ddfbd5f7e63d', 'active', 4, FALSE, 0, 0, 0);
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, claimed_by_session_id, created_at, updated_at)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3bc511', 'f61d1d24-171b-5561-b6dc-ddfbd5f7e63d', 'Synthetic held task', 2, 'task', 'pending', 'code', 0, 1, '1', '7a0f3c51-1d2e-4b6a-8c90-5e1f2a3bc5f3', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
