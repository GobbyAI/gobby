-- One open task with one comment in the case project; its comment list is read through a confined
-- browser cookie.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, created_at, updated_at)
VALUES
  ('c0c0e512-4a1b-4c2d-8e3f-000000003401', '6ae3ace5-1034-5b4a-b852-77610a67f6c1', 'Synthetic browser commented task', 2, 'task', 'pending', 'code', 0, 1, '1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO task_comments (id, task_id, parent_comment_id, author, author_type, body, created_at, updated_at)
VALUES
  ('c0c0e513-4a1b-4c2d-8e3f-000000003401', 'c0c0e512-4a1b-4c2d-8e3f-000000003401', NULL, 'synthetic-author', 'session', 'Synthetic comment read through a browser cookie.', '2026-01-02T00:00:00Z', '2026-01-02T00:00:00Z');
