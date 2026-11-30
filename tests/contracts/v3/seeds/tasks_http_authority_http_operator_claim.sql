-- One open, unclaimed task in the case project. The operator claims it on behalf of the seeded
-- worker session, whose definition holds no claim capability. Its updated_at is the seed's clock
-- reading, inside the run window, so the claim's bump is ranked.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, created_at, updated_at)
VALUES
  ('b4d1e7a0-2c3f-4e5a-8b6c-11a0c0de0004', '8e3fce00-29a5-5e67-b583-8c896e5e7426', 'Synthetic claimable task', 2, 'task', 'pending', 'code', 0, 1, '1', NULL, '[]', '2026-01-01T00:00:00Z', now());
