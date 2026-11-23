-- A closed parent in the case project with one closed child; reopening the child reopens the
-- parent. Both rows carry the seed's clock reading as updated_at, inside the run window, so both
-- bumps are ranked.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, closed_reason, closed_at, created_at, updated_at)
VALUES
  ('3c8e5a21-6d4f-4b7a-9e02-1f3a5c7e900e', 'a0a700fa-4246-5200-8e1e-998dd8f7a3c9', 'Synthetic closed parent', 2, 'task', 'pending', 'code', 0, 1, '1', NULL, '[]', 'done', '2026-01-03T00:00:00Z', '2026-01-01T00:00:00Z', now()),
  ('3c8e5a21-6d4f-4b7a-9e02-1f3a5c7e900f', 'a0a700fa-4246-5200-8e1e-998dd8f7a3c9', 'Synthetic closed child', 2, 'task', 'pending', 'code', 0, 2, '1.2', '3c8e5a21-6d4f-4b7a-9e02-1f3a5c7e900e', '[]', 'done', '2026-01-02T00:00:00Z', '2026-01-02T00:00:00Z', now());
