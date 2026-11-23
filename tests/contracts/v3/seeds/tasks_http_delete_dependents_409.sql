-- Two open root tasks in the case project, the second blocked by the first; the delete names the
-- blocker without cascade.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, created_at, updated_at)
VALUES
  ('19c6eaf2-7f5d-4a01-82d4-6f8a0b2c0401', '2f4b1ff1-873e-580a-ba44-c2af5d65052e', 'Synthetic blocker task', 2, 'task', 'pending', 'docs', 0, 1, '1', NULL, '[]', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
  ('19c6eaf2-7f5d-4a01-82d4-6f8a0b2c0402', '2f4b1ff1-873e-580a-ba44-c2af5d65052e', 'Synthetic dependent task', 2, 'task', 'pending', 'docs', 0, 2, '2', NULL, '[]', '2026-01-02T00:00:00Z', '2026-01-02T00:00:00Z');
INSERT INTO task_dependencies (task_id, depends_on, dep_type, created_at)
VALUES
  ('19c6eaf2-7f5d-4a01-82d4-6f8a0b2c0402', '19c6eaf2-7f5d-4a01-82d4-6f8a0b2c0401', 'blocks', '2026-01-03T00:00:00Z');
