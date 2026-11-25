-- One open, unclaimed task in the case project with a one-line description; the seeded writer
-- appends a new section to it.
INSERT INTO tasks (id, project_id, title, description, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, created_at, updated_at)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b6ab1', '99160da7-b5ad-5e61-84a3-20844daa6ffb', 'Synthetic described task', 'Synthetic description.', 2, 'task', 'pending', 'code', 0, 1, '1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
