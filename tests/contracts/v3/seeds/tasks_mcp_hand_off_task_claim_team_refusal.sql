-- A holder session (seq 2) and a recipient session (seq 3) of the case project with fixed ids and
-- no credential, and one open task the holder has claimed. The seeded coordinator is a spawned
-- agent run that no admitted team launched, so it manages no team the task belongs to.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, had_edits, message_count, turn_count, tool_call_count)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3bc4f1', 'synthetic-holder', (SELECT machine_id FROM sessions WHERE external_id = 'tasks_mcp_hand_off_task_claim_team_refusal/coordinator'), 'claude', '910b37f8-9cf8-5b21-a73b-27b30cb050f7', 'active', 2, FALSE, 0, 0, 0),
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3bc4f2', 'synthetic-recipient', (SELECT machine_id FROM sessions WHERE external_id = 'tasks_mcp_hand_off_task_claim_team_refusal/coordinator'), 'claude', '910b37f8-9cf8-5b21-a73b-27b30cb050f7', 'active', 3, FALSE, 0, 0, 0);
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, claimed_by_session_id, created_at, updated_at)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3bc411', '910b37f8-9cf8-5b21-a73b-27b30cb050f7', 'Synthetic held task', 2, 'task', 'pending', 'code', 0, 1, '1', '7a0f3c51-1d2e-4b6a-8c90-5e1f2a3bc4f1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
