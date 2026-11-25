-- Two open tasks in the case project and one comment on the second; the new comment on the first
-- names that comment as its parent.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, created_at, updated_at)
VALUES
  ('19c6eaf2-7f5d-4a01-82d4-6f8a0b2c0901', '2fa7de65-ce09-5522-aac3-2e1f98b4829a', 'Synthetic commented task', 2, 'task', 'pending', 'docs', 0, 1, '1', NULL, '[]', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
  ('19c6eaf2-7f5d-4a01-82d4-6f8a0b2c0902', '2fa7de65-ce09-5522-aac3-2e1f98b4829a', 'Synthetic other task', 2, 'task', 'pending', 'docs', 0, 2, '2', NULL, '[]', '2026-01-02T00:00:00Z', '2026-01-02T00:00:00Z');
INSERT INTO task_comments (id, task_id, parent_comment_id, author, author_type, body, created_at, updated_at)
VALUES
  ('2ad7fb03-8a6e-4b12-93e5-7a9b1c3d0901', '19c6eaf2-7f5d-4a01-82d4-6f8a0b2c0902', NULL, 'synthetic-author-one', 'session', 'Synthetic comment on the other task.', '2026-01-03T00:00:00Z', '2026-01-03T00:00:00Z');
