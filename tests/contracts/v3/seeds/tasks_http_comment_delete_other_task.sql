-- Two open tasks in the case project; the session comment belongs to the second, and the delete
-- names it under the first.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, created_at, updated_at)
VALUES
  ('19c6eaf2-7f5d-4a01-82d4-6f8a0b2d0701', 'e40fb493-f974-5fce-9e6f-fd5b99f94def', 'Synthetic addressed task', 2, 'task', 'pending', 'docs', 0, 1, '1', NULL, '[]', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
  ('19c6eaf2-7f5d-4a01-82d4-6f8a0b2d0702', 'e40fb493-f974-5fce-9e6f-fd5b99f94def', 'Synthetic owning task', 2, 'task', 'pending', 'docs', 0, 2, '2', NULL, '[]', '2026-01-02T00:00:00Z', '2026-01-02T00:00:00Z');
INSERT INTO task_comments (id, task_id, parent_comment_id, author, author_type, body, created_at, updated_at)
VALUES
  ('2ad7fb03-8a6e-4b12-93e5-7a9b1c3e0701', '19c6eaf2-7f5d-4a01-82d4-6f8a0b2d0702', NULL, 'synthetic-author', 'session', 'Synthetic comment on the other task.', '2026-01-03T00:00:00Z', '2026-01-03T00:00:00Z');
