-- One open task in each project, with distinct titles and distinct update times for the ordering.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, created_at, updated_at)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b4cc1', 'f20958f8-d2cf-5f2f-817c-70220fe19c6f', 'Synthetic home project task', 2, 'task', 'pending', 'code', 0, 1, '1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b4cc2', '4f5968af-5650-5aa3-a186-82556bab850b', 'Synthetic peer project task', 2, 'task', 'pending', 'code', 0, 1, '1', '2026-01-01T00:00:00Z', '2026-01-02T00:00:00Z');
