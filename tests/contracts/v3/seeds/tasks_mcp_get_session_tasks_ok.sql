-- A second session of the case project with a fixed id (seq 2), two open tasks, and that
-- session's links to both at fixed, distinct times; the seeded reader reads them by "#2".
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, had_edits, message_count, turn_count, tool_call_count)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b5e03', 'synthetic-linked', (SELECT machine_id FROM sessions WHERE external_id = 'tasks_mcp_get_session_tasks_ok/reader'), 'claude', 'fe6174d8-2c4a-57f6-a867-6d14f5bbefed', 'active', 2, FALSE, 0, 0, 0);
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, created_at, updated_at)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b5c31', 'fe6174d8-2c4a-57f6-a867-6d14f5bbefed', 'Synthetic worked task', 2, 'task', 'pending', 'code', 0, 1, '1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b5c32', 'fe6174d8-2c4a-57f6-a867-6d14f5bbefed', 'Synthetic discovered task', 2, 'task', 'pending', 'code', 0, 2, '2', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO session_tasks (session_id, task_id, action, created_at)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b5e03', '7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b5c31', 'worked_on', '2026-01-01T00:00:00Z'),
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b5e03', '7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b5c32', 'discovered', '2026-01-02T00:00:00Z');
