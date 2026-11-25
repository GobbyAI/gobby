-- A holder session of the case project with a fixed id (seq 2, no credential and no workspace
-- path) and one open task it has claimed; the holder's variables attribute one file to that task,
-- and the case checkout holds that file uncommitted, so the seeded coordinator's release is refused.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, had_edits, message_count, turn_count, tool_call_count)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3baf01', 'synthetic-holder', (SELECT machine_id FROM sessions WHERE external_id = 'tasks_mcp_release_task_claim_task_has_uncommitted_changes/coordinator'), 'claude', 'e3c8879a-27d3-56f5-9486-0defbcbc97c5', 'active', 2, TRUE, 0, 0, 0);
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, claimed_by_session_id, created_at, updated_at)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3ba011', 'e3c8879a-27d3-56f5-9486-0defbcbc97c5', 'Synthetic held task with edits', 2, 'task', 'pending', 'code', 0, 1, '1', '7a0f3c51-1d2e-4b6a-8c90-5e1f2a3baf01', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO session_variables (session_id, variables, updated_at)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3baf01', '{"task_edited_files": {"7a0f3c51-1d2e-4b6a-8c90-5e1f2a3ba011": ["synthetic/held.txt"]}}'::jsonb, '2026-01-01T00:00:00Z');
