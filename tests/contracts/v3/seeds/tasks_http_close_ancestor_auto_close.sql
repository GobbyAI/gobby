-- An open parent in the case project with a closed child and an open child; closing the open child
-- leaves the parent with no open child. The two open rows carry the seed's clock reading as
-- updated_at, inside the run window, so both bumps are ranked.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, closed_reason, closed_at, created_at, updated_at)
VALUES
  ('3c8e5a21-6d4f-4b7a-9e02-1f3a5c7e9005', 'fc2775cd-c40e-5f6f-acb8-45ca4697047b', 'Synthetic parent task', 2, 'task', 'pending', 'code', 0, 1, '1', NULL, '[]', NULL, NULL, '2026-01-01T00:00:00Z', now()),
  ('3c8e5a21-6d4f-4b7a-9e02-1f3a5c7e9006', 'fc2775cd-c40e-5f6f-acb8-45ca4697047b', 'Synthetic finished child', 2, 'task', 'pending', 'code', 0, 2, '1.2', '3c8e5a21-6d4f-4b7a-9e02-1f3a5c7e9005', '[]', 'done', '2026-01-02T00:00:00Z', '2026-01-02T00:00:00Z', '2026-01-02T00:00:00Z'),
  ('3c8e5a21-6d4f-4b7a-9e02-1f3a5c7e9007', 'fc2775cd-c40e-5f6f-acb8-45ca4697047b', 'Synthetic last open child', 2, 'task', 'pending', 'code', 0, 3, '1.3', '3c8e5a21-6d4f-4b7a-9e02-1f3a5c7e9005', '[]', NULL, NULL, '2026-01-03T00:00:00Z', now());
