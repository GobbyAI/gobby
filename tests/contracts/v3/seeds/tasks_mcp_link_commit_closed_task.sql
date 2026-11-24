-- One closed, unclaimed code task in the case project with no linked commit; the seeded worker
-- asks to link the candidate commit to it.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, closed_reason, closed_at, created_at, updated_at)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b7a21', '359bf0c9-42fe-5f6c-ab11-ba5584918ed5', 'Synthetic finished link task', 2, 'task', 'pending', 'code', 0, 1, '1', 'done', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
