-- One open task in the case project; the revoked session cookie must not read it by UUID.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, created_at, updated_at)
VALUES
  ('c0c0e512-4a1b-4c2d-8e3f-000000000101', 'b60d01c7-227f-5827-818c-6d523c087ccc', 'Synthetic revoked cookie read task', 2, 'task', 'pending', 'code', 0, 1, '1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
