INSERT INTO tasks (
  id, project_id, title, description, priority, task_type, review_status, category,
  review_fail_count, seq_num, path_cache, parent_task_id, claimed_by_session_id, created_at, updated_at
)
VALUES
  ('9c51aa15-51d5-5b2b-a44a-9ef94e580001', '9c51aa15-51d5-5b2b-a44a-9ef94e589895', 'Synthetic original task', 'Synthetic description', 2, 'task', 'pending', 'docs', 0,
   1, '1', NULL, (SELECT id FROM sessions WHERE external_id = 'tasks_mcp_update_context_spawned/holder' AND project_id = '9c51aa15-51d5-5b2b-a44a-9ef94e589895'),
   '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
