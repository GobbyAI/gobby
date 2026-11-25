-- One closed task in the case project, assigned to the seeded principal's running agent run.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, closed_reason, closed_at, created_at, updated_at)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b4c91', 'b09f4934-a0c3-5036-a298-65c561575ee2', 'Synthetic closed task with a run', 2, 'task', 'pending', 'code', 0, 1, '1', 'done', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
UPDATE agent_runs
   SET task_id = '7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b4c91'
 WHERE child_session_id = (SELECT id FROM sessions WHERE external_id = 'tasks_http_reopen_active_run/runner');
