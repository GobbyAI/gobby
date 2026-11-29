-- One open, unclaimed, unlabelled task in the case project; the project policy names it as a
-- protected subtree root, and the operator's own unspawned terminal session closes it.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, created_at, updated_at)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3bf501', '8a33b725-c00e-5154-a8dc-d03b4e09472e', 'Synthetic protected root task', 2, 'task', 'pending', 'code', 0, 1, '1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
