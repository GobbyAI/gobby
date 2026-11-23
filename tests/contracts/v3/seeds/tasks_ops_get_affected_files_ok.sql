-- One open task in the case project with a manual and an observed file; the rows carry fixed ids
-- far above the family's own identity range and fixed creation times, so the answer is stable.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, created_at, updated_at)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b6a21', 'fb45fe63-df56-53c7-9ef5-11066231c3f0', 'Synthetic scoped task', 2, 'task', 'pending', 'code', 0, 1, '1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO task_affected_files (id, task_id, file_path, annotation_source, created_at)
OVERRIDING SYSTEM VALUE
VALUES
  (907101, '7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b6a21', 'synthetic/a.py', 'manual', '2026-01-01T00:00:00Z'),
  (907102, '7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b6a21', 'synthetic/b.py', 'observed', '2026-01-01T00:00:00Z');
