-- One open task in the case project with two session comments; the revoked session cookie must not
-- delete the first.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, created_at, updated_at)
VALUES
  ('c0c0e512-4a1b-4c2d-8e3f-000000001501', '7d887160-e25c-58aa-9dea-9aaa4d37d3bf', 'Synthetic revoked cookie commented task', 2, 'task', 'pending', 'docs', 0, 1, '1', NULL, '[]', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO task_comments (id, task_id, parent_comment_id, author, author_type, body, created_at, updated_at)
VALUES
  ('c0c0e513-4a1b-4c2d-8e3f-000000001501', 'c0c0e512-4a1b-4c2d-8e3f-000000001501', NULL, 'synthetic-author-one', 'session', 'Synthetic revoked cookie comment to keep.', '2026-01-02T00:00:00Z', '2026-01-02T00:00:00Z'),
  ('c0c0e513-4a1b-4c2d-8e3f-000000001502', 'c0c0e512-4a1b-4c2d-8e3f-000000001501', NULL, 'synthetic-author-two', 'session', 'Synthetic revoked cookie second comment.', '2026-01-03T00:00:00Z', '2026-01-03T00:00:00Z');
