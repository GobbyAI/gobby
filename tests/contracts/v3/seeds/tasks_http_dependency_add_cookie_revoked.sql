-- Two open root tasks in the case project with no edge between them; the revoked session cookie must
-- not add one.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, created_at, updated_at)
VALUES
  ('c0c0e512-4a1b-4c2d-8e3f-000000001701', '7490f6b9-955a-553a-aab9-1f63dfc3ec1f', 'Synthetic revoked cookie dependent task', 2, 'task', 'pending', 'docs', 0, 1, '1', NULL, '[]', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
  ('c0c0e512-4a1b-4c2d-8e3f-000000001702', '7490f6b9-955a-553a-aab9-1f63dfc3ec1f', 'Synthetic revoked cookie blocker task', 2, 'task', 'pending', 'docs', 0, 2, '2', NULL, '[]', '2026-01-02T00:00:00Z', '2026-01-02T00:00:00Z');
