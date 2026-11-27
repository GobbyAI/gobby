-- One closed task in the case project with a description; the reopen appends its reason to it. Its
-- updated_at is the seed's clock reading, inside the run window, so the reopen's bump is ranked.
INSERT INTO tasks (id, project_id, title, description, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, closed_reason, closed_at, created_at, updated_at)
VALUES
  ('3c8e5a21-6d4f-4b7a-9e02-1f3a5c7e900c', '5d874d58-d1c0-5fe9-87a5-4ac10cea25f2', 'Synthetic closed task', 'Synthetic description.', 2, 'task', 'pending', 'code', 0, 1, '1', NULL, '[]', 'done', '2026-01-02T00:00:00Z', '2026-01-01T00:00:00Z', now());
