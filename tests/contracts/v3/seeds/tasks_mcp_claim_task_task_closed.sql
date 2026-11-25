-- One closed, unclaimed task in the case project; the seeded claimer tries to claim it.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, closed_reason, closed_at, created_at, updated_at)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b5d91', '4be120f9-02de-580b-ad14-26a1126ac102', 'Synthetic finished task', 2, 'task', 'pending', 'code', 0, 1, '1', 'done', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
