-- Two open root tasks in the case project, the first with one comment; the confined browser cookie
-- must not delete the first.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, created_at, updated_at)
VALUES
  ('c0c0e512-4a1b-4c2d-8e3f-000000003801', '081d5446-ef49-53af-a5ca-1505668500f3', 'Synthetic browser leaf task', 2, 'task', 'pending', 'docs', 0, 1, '1', NULL, '[]', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
  ('c0c0e512-4a1b-4c2d-8e3f-000000003802', '081d5446-ef49-53af-a5ca-1505668500f3', 'Synthetic browser kept task', 2, 'task', 'pending', 'docs', 0, 2, '2', NULL, '[]', '2026-01-02T00:00:00Z', '2026-01-02T00:00:00Z');
INSERT INTO task_comments (id, task_id, parent_comment_id, author, author_type, body, created_at, updated_at)
VALUES
  ('c0c0e513-4a1b-4c2d-8e3f-000000003801', 'c0c0e512-4a1b-4c2d-8e3f-000000003801', NULL, 'synthetic-author', 'session', 'Synthetic comment on the browser leaf.', '2026-01-03T00:00:00Z', '2026-01-03T00:00:00Z');
