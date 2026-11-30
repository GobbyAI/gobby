-- One open task #1 in the case project, as in the applied twin; the guard is unset, so the
-- synthetic mcp_call rule does not read it.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, created_at, updated_at)
VALUES
  ('3aab90d5-73dd-5711-8aa3-e01b5b1f2248', '575034e2-9d6a-5618-a4d5-b6ce3ff45527', 'Synthetic open task', 2, 'task', 'pending', 'code', 0, 1, '1', NULL, '[]', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
