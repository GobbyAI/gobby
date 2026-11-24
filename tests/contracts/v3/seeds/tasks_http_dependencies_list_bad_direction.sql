-- One task in the case project, so the only reason the tree read is refused is direction=sideways.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, created_at, updated_at)
VALUES
  ('d5f2a6c8-3b1e-4c7d-8e90-2b4c6d8e2401', 'eed5d72b-74a7-559d-a3d1-6f536abc9e19', 'Synthetic misdirected task', 2, 'task', 'pending', 'code', 0, 1, '1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
