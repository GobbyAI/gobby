-- An owner session of the case project with a fixed id (seq 2, no credential), and one open
-- code task (seq 1) it has claimed with no linked commit; the autolink history's trunk carries
-- one commit whose subject names this case project's task #1, and the seeded plain session,
-- which holds no claim on the task, asks to auto-link.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, had_edits, message_count, turn_count, tool_call_count)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3bfa21', 'synthetic-owner', (SELECT machine_id FROM sessions WHERE external_id = 'tasks_mcp_auto_link_commits_without_claim_authority/plain'), 'claude', '1fff3b04-a183-50af-a74e-ef2310411cb8', 'active', 2, FALSE, 0, 0, 0);
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, claimed_by_session_id, created_at, updated_at)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3bfa22', '1fff3b04-a183-50af-a74e-ef2310411cb8', 'Synthetic owned auto-link task', 2, 'task', 'pending', 'code', 0, 1, '1', '7a0f3c51-1d2e-4b6a-8c90-5e1f2a3bfa21', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
