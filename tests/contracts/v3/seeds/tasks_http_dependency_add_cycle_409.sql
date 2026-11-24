-- Two open root tasks in the case project, the second already blocked by the first; the request
-- would make the first blocked by the second, closing a cycle.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, created_at, updated_at)
VALUES
  ('19c6eaf2-7f5d-4a01-82d4-6f8a0b2d1301', '24fd0eac-432e-59d8-8887-054294eb88aa', 'Synthetic first cycle task', 2, 'task', 'pending', 'docs', 0, 1, '1', NULL, '[]', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
  ('19c6eaf2-7f5d-4a01-82d4-6f8a0b2d1302', '24fd0eac-432e-59d8-8887-054294eb88aa', 'Synthetic second cycle task', 2, 'task', 'pending', 'docs', 0, 2, '2', NULL, '[]', '2026-01-02T00:00:00Z', '2026-01-02T00:00:00Z');
INSERT INTO task_dependencies (task_id, depends_on, dep_type, created_at)
VALUES
  ('19c6eaf2-7f5d-4a01-82d4-6f8a0b2d1302', '19c6eaf2-7f5d-4a01-82d4-6f8a0b2d1301', 'blocks', '2026-01-03T00:00:00Z');
