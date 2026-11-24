-- One open task with one comment in the case project; the revoked session cookie must not list it.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, created_at, updated_at)
VALUES
  ('c0c0e512-4a1b-4c2d-8e3f-000000000301', 'a4a1039a-6de4-5fce-805e-9f0498d45aa2', 'Synthetic revoked cookie commented task', 2, 'task', 'pending', 'code', 0, 1, '1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO task_comments (id, task_id, parent_comment_id, author, author_type, body, created_at, updated_at)
VALUES
  ('c0c0e513-4a1b-4c2d-8e3f-000000000301', 'c0c0e512-4a1b-4c2d-8e3f-000000000301', NULL, 'synthetic-author', 'session', 'Synthetic comment behind a revoked cookie.', '2026-01-02T00:00:00Z', '2026-01-02T00:00:00Z');
