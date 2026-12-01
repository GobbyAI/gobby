-- An open epic in the case project with one open child and no linked plan; closing the child leaves
-- the epic with no open child. Both rows carry the seed's clock reading as updated_at, inside the
-- run window, so both bumps are ranked.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, created_at, updated_at)
VALUES
  ('3c8e5a21-6d4f-4b7a-9e02-1f3a5c7e9008', '142f5424-e337-539b-83d8-f693b8b12c08', 'Synthetic epic', 2, 'epic', 'pending', 'code', 0, 1, '1', NULL, '[]', '2026-01-01T00:00:00Z', now()),
  ('3c8e5a21-6d4f-4b7a-9e02-1f3a5c7e9009', '142f5424-e337-539b-83d8-f693b8b12c08', 'Synthetic epic child', 2, 'task', 'pending', 'code', 0, 2, '1.2', '3c8e5a21-6d4f-4b7a-9e02-1f3a5c7e9008', '[]', '2026-01-02T00:00:00Z', now());
