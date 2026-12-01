-- One open task in the case project with one close_receipt comment, which the delete targets.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, created_at, updated_at)
VALUES
  ('19c6eaf2-7f5d-4a01-82d4-6f8a0b2d0201', '8397c773-16a0-54b5-918e-ad455b311cf7', 'Synthetic protected task', 2, 'task', 'pending', 'docs', 0, 1, '1', NULL, '[]', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO task_comments (id, task_id, parent_comment_id, author, author_type, body, created_at, updated_at)
VALUES
  ('2ad7fb03-8a6e-4b12-93e5-7a9b1c3e0201', '19c6eaf2-7f5d-4a01-82d4-6f8a0b2d0201', NULL, 'synthetic-author', 'close_receipt', 'Synthetic close receipt.', '2026-01-02T00:00:00Z', '2026-01-02T00:00:00Z');
