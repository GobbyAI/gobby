-- One open, unclaimed task in the case project with one manual and one observed file; the seeded
-- writer replaces the declared files, so the manual file goes and the observed file stays.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, created_at, updated_at)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b6a01', 'df324a7b-a647-5082-b5c2-d0eda19e11f0', 'Synthetic scoped task', 2, 'task', 'pending', 'code', 0, 1, '1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO task_affected_files (task_id, file_path, annotation_source, created_at)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b6a01', 'synthetic/old.py', 'manual', '2026-01-01T00:00:00Z'),
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b6a01', 'synthetic/seen.py', 'observed', '2026-01-01T00:00:00Z');
