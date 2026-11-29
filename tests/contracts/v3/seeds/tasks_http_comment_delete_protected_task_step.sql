-- One open task in the case project with one task_step comment, which the delete targets.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, created_at, updated_at)
VALUES
  ('19c6eaf2-7f5d-4a01-82d4-6f8a0b2d0401', '5e2d1a5e-ed5d-5786-a118-98f6b61563cb', 'Synthetic protected task', 2, 'task', 'pending', 'docs', 0, 1, '1', NULL, '[]', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO task_comments (id, task_id, parent_comment_id, author, author_type, body, created_at, updated_at)
VALUES
  ('2ad7fb03-8a6e-4b12-93e5-7a9b1c3e0401', '19c6eaf2-7f5d-4a01-82d4-6f8a0b2d0401', NULL, 'synthetic-author', 'task_step', 'Synthetic step record.', '2026-01-02T00:00:00Z', '2026-01-02T00:00:00Z');
