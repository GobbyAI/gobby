-- An owner session of the case project with a fixed id (seq 2, no credential), and one open
-- task it has claimed; the seeded writer asks to set one of the task's artifact fields.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, had_edits, message_count, turn_count, tool_call_count)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b6f02', 'synthetic-owner', (SELECT machine_id FROM sessions WHERE external_id = 'tasks_ops_set_artifact_claim_authority_required/writer'), 'claude', '4a869538-1308-5b5f-9438-91f35a72168d', 'active', 2, FALSE, 0, 0, 0);
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, claimed_by_session_id, created_at, updated_at)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b6a61', '4a869538-1308-5b5f-9438-91f35a72168d', 'Synthetic owned task', 2, 'task', 'pending', 'code', 0, 1, '1', '7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b6f02', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
