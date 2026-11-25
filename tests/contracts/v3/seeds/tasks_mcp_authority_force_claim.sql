-- A live holder session of the case project with a fixed id (seq 2, no credential) and one open task
-- it has claimed; the seeded plain seat claims that task with force.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, had_edits, message_count, turn_count, tool_call_count)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3bf8f1', 'synthetic-holder', (SELECT machine_id FROM sessions WHERE external_id = 'tasks_mcp_authority_force_claim/claimer'), 'claude', '763f3461-a04e-56ed-9115-959aceb50489', 'active', 2, FALSE, 0, 0, 0);
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, claimed_by_session_id, created_at, updated_at)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3bf801', '763f3461-a04e-56ed-9115-959aceb50489', 'Synthetic forced claim task', 2, 'task', 'pending', 'code', 0, 1, '1', '7a0f3c51-1d2e-4b6a-8c90-5e1f2a3bf8f1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
