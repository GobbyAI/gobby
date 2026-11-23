-- One open, unclaimed code task in the case project that links the candidate commit; the seeded
-- worker reads the first page of its diff.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, commits, created_at, updated_at)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b8a31', '6dfde12a-d036-56df-8059-bff769a689a9', 'Synthetic diff task', 2, 'task', 'pending', 'code', 0, 1, '1', '["427e27558468"]', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
