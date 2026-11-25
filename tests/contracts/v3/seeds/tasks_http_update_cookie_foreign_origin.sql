-- One open task in the case project, retitled by UUID through a signed-in session cookie on a request
-- that carries a foreign Origin.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, created_at, updated_at)
VALUES
  ('c0c0e512-4a1b-4c2d-8e3f-000000005301', '971ede4a-1154-5d19-bed5-0aa2ac53fe71', 'Synthetic foreign origin original title', 2, 'task', 'pending', 'docs', 0, 1, '1', NULL, '[]', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
