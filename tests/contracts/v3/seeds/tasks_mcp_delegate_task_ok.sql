-- One open, unclaimed task in the case project, filed by the seeded filer session.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, created_in_session_id, created_at, updated_at)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b5b11', '429a68f5-7ca5-57a3-ad3d-f42679ba8a5b', 'Synthetic delegated task', 2, 'task', 'pending', 'code', 0, 1, '1', (SELECT id FROM sessions WHERE external_id = 'tasks_mcp_delegate_task_ok/filer'), '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
