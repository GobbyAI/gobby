-- Two open root tasks in the case project, the first with one comment; the delete through a signed-in
-- session cookie on a request that carries a foreign Origin targets the first, which has no parent,
-- child or dependent, and the second is a bystander.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, created_at, updated_at)
VALUES
  ('c0c0e512-4a1b-4c2d-8e3f-000000005401', 'c8c2dd13-5a67-56ce-a891-24bfcb51c3bf', 'Synthetic foreign origin leaf task', 2, 'task', 'pending', 'docs', 0, 1, '1', NULL, '[]', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
  ('c0c0e512-4a1b-4c2d-8e3f-000000005402', 'c8c2dd13-5a67-56ce-a891-24bfcb51c3bf', 'Synthetic foreign origin kept task', 2, 'task', 'pending', 'docs', 0, 2, '2', NULL, '[]', '2026-01-02T00:00:00Z', '2026-01-02T00:00:00Z');
INSERT INTO task_comments (id, task_id, parent_comment_id, author, author_type, body, created_at, updated_at)
VALUES
  ('c0c0e513-4a1b-4c2d-8e3f-000000005401', 'c0c0e512-4a1b-4c2d-8e3f-000000005401', NULL, 'synthetic-author', 'session', 'Synthetic comment on the foreign origin leaf.', '2026-01-03T00:00:00Z', '2026-01-03T00:00:00Z');
