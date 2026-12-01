-- A holder session of the case project with a fixed id (seq 2, no credential) and one open task it
-- has claimed; the seeded own-claim closer closes that task, which lies outside its close scope.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, had_edits, message_count, turn_count, tool_call_count)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3bf2f1', 'synthetic-holder', (SELECT machine_id FROM sessions WHERE external_id = 'tasks_mcp_authority_close_scope_out_close/closer'), 'claude', '367e2dfb-5490-5335-9716-f92f4ddd8561', 'active', 2, FALSE, 0, 0, 0);
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, claimed_by_session_id, created_at, updated_at)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3bf201', '367e2dfb-5490-5335-9716-f92f4ddd8561', 'Synthetic foreign held close task', 2, 'task', 'pending', 'code', 0, 1, '1', '7a0f3c51-1d2e-4b6a-8c90-5e1f2a3bf2f1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
