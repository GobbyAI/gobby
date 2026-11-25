-- A second session of the case project with a fixed id (seq 2, no credential), and one open,
-- unclaimed task; the seeded caller asks to link the task to that other session.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, had_edits, message_count, turn_count, tool_call_count)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b5e02', 'synthetic-other', (SELECT machine_id FROM sessions WHERE external_id = 'tasks_mcp_link_task_to_session_claim_conflict/caller'), 'claude', '8d9b81a2-cc27-5d57-a975-ce10ee774e35', 'active', 2, FALSE, 0, 0, 0);
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, created_at, updated_at)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b5c21', '8d9b81a2-cc27-5d57-a975-ce10ee774e35', 'Synthetic unlinked task', 2, 'task', 'pending', 'code', 0, 1, '1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
