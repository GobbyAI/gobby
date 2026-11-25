-- Two open root tasks in the case project joined only by a related edge; the delete names that
-- pair.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, created_at, updated_at)
VALUES
  ('19c6eaf2-7f5d-4a01-82d4-6f8a0b2d1801', '341a34d5-eeca-5427-8915-9a544bbdcc4e', 'Synthetic first related task', 2, 'task', 'pending', 'docs', 0, 1, '1', NULL, '[]', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
  ('19c6eaf2-7f5d-4a01-82d4-6f8a0b2d1802', '341a34d5-eeca-5427-8915-9a544bbdcc4e', 'Synthetic second related task', 2, 'task', 'pending', 'docs', 0, 2, '2', NULL, '[]', '2026-01-02T00:00:00Z', '2026-01-02T00:00:00Z');
INSERT INTO task_dependencies (task_id, depends_on, dep_type, created_at)
VALUES
  ('19c6eaf2-7f5d-4a01-82d4-6f8a0b2d1801', '19c6eaf2-7f5d-4a01-82d4-6f8a0b2d1802', 'related', '2026-01-03T00:00:00Z');
