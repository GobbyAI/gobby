-- One open epic in the case project, the parent the create attaches its child to.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, created_at, updated_at)
VALUES
  ('f7a4c8e0-5d3b-4e9f-a0b2-4d6e8f0a0301', '77201e33-2b8a-5d6a-a947-e45ea9ab4548', 'Synthetic open parent epic', 2, 'epic', 'pending', 'code', 0, 1, '1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
