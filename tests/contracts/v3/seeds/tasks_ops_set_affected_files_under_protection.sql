-- One open, unclaimed task in the case project with one manual file; the project policy names it
-- as a protected subtree root, and the protected seat replaces its declared files.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, created_at, updated_at)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3bd101', 'd7553859-bd95-533d-b548-8260a18d6b13', 'Synthetic protected root task', 2, 'task', 'pending', 'code', 0, 1, '1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO task_affected_files (task_id, file_path, annotation_source, created_at)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3bd101', 'synthetic/old.py', 'manual', '2026-01-01T00:00:00Z');
