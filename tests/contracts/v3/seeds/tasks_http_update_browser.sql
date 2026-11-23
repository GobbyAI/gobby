-- One open task in the case project; the confined browser cookie must not retitle it.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, created_at, updated_at)
VALUES
  ('c0c0e512-4a1b-4c2d-8e3f-000000003701', '8150867d-c67a-5d6e-9e89-c1ce4c0971b0', 'Synthetic browser original title', 2, 'task', 'pending', 'docs', 0, 1, '1', NULL, '[]', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
