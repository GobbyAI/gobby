-- Three open tasks in the case project: #1 and #2 share one file, #3 touches only its own file.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, created_at, updated_at)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b6a31', '85086757-20f0-5af7-aee5-6f888a95d90c', 'Synthetic first task', 2, 'task', 'pending', 'code', 0, 1, '1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b6a32', '85086757-20f0-5af7-aee5-6f888a95d90c', 'Synthetic second task', 2, 'task', 'pending', 'code', 0, 2, '2', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b6a33', '85086757-20f0-5af7-aee5-6f888a95d90c', 'Synthetic third task', 2, 'task', 'pending', 'code', 0, 3, '3', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO task_affected_files (task_id, file_path, annotation_source, created_at)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b6a31', 'synthetic/shared.py', 'manual', '2026-01-01T00:00:00Z'),
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b6a31', 'synthetic/first.py', 'manual', '2026-01-01T00:00:00Z'),
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b6a32', 'synthetic/shared.py', 'manual', '2026-01-01T00:00:00Z'),
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b6a33', 'synthetic/third.py', 'manual', '2026-01-01T00:00:00Z');
