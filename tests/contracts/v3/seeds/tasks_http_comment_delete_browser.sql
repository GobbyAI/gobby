-- One open task in the case project with two session comments; the confined browser cookie must not
-- delete the first.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, created_at, updated_at)
VALUES
  ('c0c0e512-4a1b-4c2d-8e3f-000000004001', '5c5de881-dff4-53ae-bea9-97522ee5fe40', 'Synthetic browser commented task', 2, 'task', 'pending', 'docs', 0, 1, '1', NULL, '[]', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO task_comments (id, task_id, parent_comment_id, author, author_type, body, created_at, updated_at)
VALUES
  ('c0c0e513-4a1b-4c2d-8e3f-000000004001', 'c0c0e512-4a1b-4c2d-8e3f-000000004001', NULL, 'synthetic-author-one', 'session', 'Synthetic browser comment to keep.', '2026-01-02T00:00:00Z', '2026-01-02T00:00:00Z'),
  ('c0c0e513-4a1b-4c2d-8e3f-000000004002', 'c0c0e512-4a1b-4c2d-8e3f-000000004001', NULL, 'synthetic-author-two', 'session', 'Synthetic browser second comment.', '2026-01-03T00:00:00Z', '2026-01-03T00:00:00Z');
