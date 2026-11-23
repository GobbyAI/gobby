-- One task in the case project with a four-comment thread seeded one second apart: two top-level
-- comments, a reply to the first and a reply to that reply, inserted out of time order. Read with
-- limit=2&offset=1, so the page holds the second and third comments by created_at.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, created_at, updated_at)
VALUES
  ('d5f2a6c8-3b1e-4c7d-8e90-2b4c6d8e1601', '30d28cc9-aab0-50a4-95f5-f29e1a981353', 'Synthetic threaded task', 2, 'task', 'pending', 'code', 0, 1, '1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO task_comments (id, task_id, parent_comment_id, author, author_type, body, created_at, updated_at)
VALUES
  ('e6a3b7d9-4c2f-4d8e-9fa1-3c5d7e9f1604', 'd5f2a6c8-3b1e-4c7d-8e90-2b4c6d8e1601', 'e6a3b7d9-4c2f-4d8e-9fa1-3c5d7e9f1603', 'synthetic-author-one', 'session', 'Synthetic nested reply.', '2026-01-02T00:00:03Z', '2026-01-02T00:00:03Z'),
  ('e6a3b7d9-4c2f-4d8e-9fa1-3c5d7e9f1602', 'd5f2a6c8-3b1e-4c7d-8e90-2b4c6d8e1601', NULL, 'synthetic-author-two', 'session', 'Synthetic second comment.', '2026-01-02T00:00:01Z', '2026-01-02T00:00:01Z'),
  ('e6a3b7d9-4c2f-4d8e-9fa1-3c5d7e9f1603', 'd5f2a6c8-3b1e-4c7d-8e90-2b4c6d8e1601', 'e6a3b7d9-4c2f-4d8e-9fa1-3c5d7e9f1601', 'synthetic-author-two', 'session', 'Synthetic reply to the first.', '2026-01-02T00:00:02Z', '2026-01-02T00:00:02Z'),
  ('e6a3b7d9-4c2f-4d8e-9fa1-3c5d7e9f1601', 'd5f2a6c8-3b1e-4c7d-8e90-2b4c6d8e1601', NULL, 'synthetic-author-one', 'session', 'Synthetic first comment.', '2026-01-02T00:00:00Z', '2026-01-02T00:00:00Z');
