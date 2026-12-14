INSERT INTO tasks (
  id, project_id, title, description, priority, task_type, review_status, category,
  review_fail_count, seq_num, path_cache, parent_task_id, claimed_by_session_id, created_at, updated_at
)
VALUES
  ('45f4004f-be59-5c47-a8e5-0afa56b30001', '45f4004f-be59-5c47-a8e5-0afa56b3d292', 'Synthetic original task', 'Synthetic description', 2, 'task', 'pending', 'docs', 0,
   1, '1', NULL, (SELECT id FROM sessions WHERE external_id = 'tasks_mcp_update_context_absent/holder' AND project_id = '45f4004f-be59-5c47-a8e5-0afa56b3d292'),
   '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
