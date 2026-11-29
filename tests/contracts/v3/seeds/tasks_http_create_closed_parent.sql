-- One closed epic in the case project; the create names it as the parent and is refused.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, closed_reason, closed_at, created_at, updated_at)
VALUES
  ('f7a4c8e0-5d3b-4e9f-a0b2-4d6e8f0a0601', 'fcd2f578-e9c4-5423-baa6-038d3f9c487c', 'Synthetic closed parent epic', 2, 'epic', 'pending', 'code', 0, 1, '1', 'done', '2026-01-02T00:00:00Z', '2026-01-01T00:00:00Z', '2026-01-02T00:00:00Z');
