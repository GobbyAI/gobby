-- An open root with a child and a grandchild, a second root that the first blocks, and an unrelated
-- third root, all in the case project; the cascade delete names the first root.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, created_at, updated_at)
VALUES
  ('19c6eaf2-7f5d-4a01-82d4-6f8a0b2c0301', '0445d882-3d40-5b0a-9603-9509ce971f9c', 'Synthetic cascade root', 2, 'task', 'pending', 'docs', 0, 1, '1', NULL, '[]', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
  ('19c6eaf2-7f5d-4a01-82d4-6f8a0b2c0302', '0445d882-3d40-5b0a-9603-9509ce971f9c', 'Synthetic cascade child', 2, 'task', 'pending', 'docs', 0, 2, '1.2', '19c6eaf2-7f5d-4a01-82d4-6f8a0b2c0301', '[]', '2026-01-02T00:00:00Z', '2026-01-02T00:00:00Z'),
  ('19c6eaf2-7f5d-4a01-82d4-6f8a0b2c0303', '0445d882-3d40-5b0a-9603-9509ce971f9c', 'Synthetic cascade grandchild', 2, 'task', 'pending', 'docs', 0, 3, '1.2.3', '19c6eaf2-7f5d-4a01-82d4-6f8a0b2c0302', '[]', '2026-01-03T00:00:00Z', '2026-01-03T00:00:00Z'),
  ('19c6eaf2-7f5d-4a01-82d4-6f8a0b2c0304', '0445d882-3d40-5b0a-9603-9509ce971f9c', 'Synthetic blocked dependent', 2, 'task', 'pending', 'docs', 0, 4, '4', NULL, '[]', '2026-01-04T00:00:00Z', '2026-01-04T00:00:00Z'),
  ('19c6eaf2-7f5d-4a01-82d4-6f8a0b2c0305', '0445d882-3d40-5b0a-9603-9509ce971f9c', 'Synthetic unrelated task', 2, 'task', 'pending', 'docs', 0, 5, '5', NULL, '[]', '2026-01-05T00:00:00Z', '2026-01-05T00:00:00Z');
INSERT INTO task_dependencies (task_id, depends_on, dep_type, created_at)
VALUES
  ('19c6eaf2-7f5d-4a01-82d4-6f8a0b2c0304', '19c6eaf2-7f5d-4a01-82d4-6f8a0b2c0301', 'blocks', '2026-01-06T00:00:00Z');
