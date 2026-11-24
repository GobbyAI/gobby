-- Two open root tasks in the case project, the first with one comment; the delete removes the
-- first, which has no parent, child or dependent, so its comment goes with it and the second stays.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, created_at, updated_at)
VALUES
  ('19c6eaf2-7f5d-4a01-82d4-6f8a0b2c0101', '56587e69-a42f-5643-9e1d-b5cff0743c31', 'Synthetic leaf task', 2, 'task', 'pending', 'docs', 0, 1, '1', NULL, '[]', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
  ('19c6eaf2-7f5d-4a01-82d4-6f8a0b2c0102', '56587e69-a42f-5643-9e1d-b5cff0743c31', 'Synthetic kept task', 2, 'task', 'pending', 'docs', 0, 2, '2', NULL, '[]', '2026-01-02T00:00:00Z', '2026-01-02T00:00:00Z');
INSERT INTO task_comments (id, task_id, parent_comment_id, author, author_type, body, created_at, updated_at)
VALUES
  ('2ad7fb03-8a6e-4b12-93e5-7a9b1c3d0101', '19c6eaf2-7f5d-4a01-82d4-6f8a0b2c0101', NULL, 'synthetic-author', 'session', 'Synthetic comment on the leaf.', '2026-01-03T00:00:00Z', '2026-01-03T00:00:00Z');
