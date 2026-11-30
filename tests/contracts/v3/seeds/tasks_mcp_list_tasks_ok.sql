-- Two open tasks in the case project with distinct priorities and creation times.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, created_at, updated_at)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b5a31', 'b29d0556-695b-5d07-9e33-1f4c9a30a270', 'Synthetic first listed task', 1, 'task', 'pending', 'code', 0, 1, '1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b5a32', 'b29d0556-695b-5d07-9e33-1f4c9a30a270', 'Synthetic second listed task', 3, 'task', 'pending', 'code', 0, 2, '2', '2026-01-02T00:00:00Z', '2026-01-02T00:00:00Z');
