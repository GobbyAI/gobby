-- Two open root tasks in the case project with no edge between them; the confined browser cookie
-- must not add one.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, created_at, updated_at)
VALUES
  ('c0c0e512-4a1b-4c2d-8e3f-000000004101', '7f7d73e7-8bf0-59c9-94cc-c75e840e9c9b', 'Synthetic browser dependent task', 2, 'task', 'pending', 'docs', 0, 1, '1', NULL, '[]', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
  ('c0c0e512-4a1b-4c2d-8e3f-000000004102', '7f7d73e7-8bf0-59c9-94cc-c75e840e9c9b', 'Synthetic browser blocker task', 2, 'task', 'pending', 'docs', 0, 2, '2', NULL, '[]', '2026-01-02T00:00:00Z', '2026-01-02T00:00:00Z');
