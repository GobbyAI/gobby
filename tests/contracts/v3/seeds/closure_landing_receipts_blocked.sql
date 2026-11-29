-- An open task carrying the landing_receipts label, with one landing receipt row (a reserved-type task
-- comment) at a fixed id and time. The receipt names no version bump, so the snapshot admits it as is.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, closed_reason, closed_at, created_at, updated_at)
VALUES
  ('c1050a01-1d2e-4b6a-8c90-5e1f2a3b0038', 'a183168c-71fa-584d-b1eb-31824a255cc1', 'Synthetic closure vector task', 2, 'task', 'pending', 'code', 0, 1, '1', NULL, '["synthetic-landing_receipts"]', NULL, NULL, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO task_comments (id, task_id, author, author_type, body, created_at, updated_at)
VALUES
  ('c1050a01-1d2e-4b6a-8c90-5e1f2a3b5c01', 'c1050a01-1d2e-4b6a-8c90-5e1f2a3b0038', 'synthetic-lander', 'close_receipt', '{"commit_sha":"1111111111111111111111111111111111111111","facts":{},"kind":"landing"}', '2026-01-02T00:00:00Z', '2026-01-02T00:00:00Z');
