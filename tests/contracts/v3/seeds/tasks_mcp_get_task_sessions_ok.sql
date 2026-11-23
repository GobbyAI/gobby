-- Two more sessions of the case project with fixed ids (seq 2 and 3), one open task, and a link
-- from each at fixed, distinct times and fixed link ids far above the family's own serial range,
-- so the answer's link ids are the same on every run; the seeded reader asks which sessions touched
-- the task.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, had_edits, message_count, turn_count, tool_call_count)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b5e04', 'synthetic-worker', (SELECT machine_id FROM sessions WHERE external_id = 'tasks_mcp_get_task_sessions_ok/reader'), 'claude', '5a56f158-f4a5-59da-97f4-4f7e5811570a', 'active', 2, FALSE, 0, 0, 0),
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b5e05', 'synthetic-finder', (SELECT machine_id FROM sessions WHERE external_id = 'tasks_mcp_get_task_sessions_ok/reader'), 'claude', '5a56f158-f4a5-59da-97f4-4f7e5811570a', 'active', 3, FALSE, 0, 0, 0);
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, created_at, updated_at)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b5c41', '5a56f158-f4a5-59da-97f4-4f7e5811570a', 'Synthetic touched task', 2, 'task', 'pending', 'code', 0, 1, '1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO session_tasks (id, session_id, task_id, action, created_at)
OVERRIDING SYSTEM VALUE
VALUES
  (904101, '7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b5e04', '7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b5c41', 'worked_on', '2026-01-01T00:00:00Z'),
  (904102, '7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b5e05', '7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b5c41', 'discovered', '2026-01-02T00:00:00Z');
