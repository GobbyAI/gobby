-- Two open root tasks in the case project, the first blocked by the second; the delete removes
-- that edge. The dependent task's updated_at is the seed's clock reading, inside the run window,
-- so its bump is ranked.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, created_at, updated_at)
VALUES
  ('19c6eaf2-7f5d-4a01-82d4-6f8a0b2d1701', '4732ecbe-b0fc-51a3-9e76-588fbddfe1d9', 'Synthetic dependent task', 2, 'task', 'pending', 'docs', 0, 1, '1', NULL, '[]', '2026-01-01T00:00:00Z', now()),
  ('19c6eaf2-7f5d-4a01-82d4-6f8a0b2d1702', '4732ecbe-b0fc-51a3-9e76-588fbddfe1d9', 'Synthetic blocker task', 2, 'task', 'pending', 'docs', 0, 2, '2', NULL, '[]', '2026-01-02T00:00:00Z', '2026-01-02T00:00:00Z');
INSERT INTO task_dependencies (task_id, depends_on, dep_type, created_at)
VALUES
  ('19c6eaf2-7f5d-4a01-82d4-6f8a0b2d1701', '19c6eaf2-7f5d-4a01-82d4-6f8a0b2d1702', 'blocks', '2026-01-03T00:00:00Z');
