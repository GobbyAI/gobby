-- One open, unclaimed task in the case project; the seeded session claims it. Its updated_at is
-- the seed's clock reading, inside the run window, so the claim's bump is ranked.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, created_at, updated_at)
VALUES
  ('19c6eaf2-7f5d-4a01-82d4-6f8a0b2e0901', 'fccd3704-7d30-5584-96db-e5fee7c67396', 'Synthetic claimable task', 2, 'task', 'pending', 'code', 0, 1, '1', NULL, '[]', '2026-01-01T00:00:00Z', now());
