-- A holder session (seq 3) claims a task (seq 2). The seeded seat's agent run is assigned
-- another task (seq 1), and the seat adds a label to the task the holder claims.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, had_edits, message_count, turn_count, tool_call_count)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3bc7f2', 'synthetic-holder-seat', (SELECT machine_id FROM sessions WHERE external_id = 'tasks_mcp_authority_team_seat_label_add_other/seat'), 'claude', '123d7354-e4ac-5b17-9aa7-ba88c1fc8a15', 'active', 3, FALSE, 0, 0, 0);
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, claimed_by_session_id, created_at, updated_at)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3bc711', '123d7354-e4ac-5b17-9aa7-ba88c1fc8a15', 'Synthetic seat task', 2, 'task', 'pending', 'code', 0, 1, '1', NULL, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3bc712', '123d7354-e4ac-5b17-9aa7-ba88c1fc8a15', 'Synthetic task held by another session', 2, 'task', 'pending', 'code', 0, 2, '2', '7a0f3c51-1d2e-4b6a-8c90-5e1f2a3bc7f2', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
UPDATE agent_runs SET task_id = '7a0f3c51-1d2e-4b6a-8c90-5e1f2a3bc711'
WHERE child_session_id = (SELECT id FROM sessions WHERE external_id = 'tasks_mcp_authority_team_seat_label_add_other/seat');
