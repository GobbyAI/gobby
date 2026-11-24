-- One open, unclaimed task in the case project; the request through a signed-in session cookie
-- claims it for the seeded session. Its updated_at is the seed's clock reading, inside the run
-- window, so the claim's bump is ranked.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, created_at, updated_at)
VALUES
  ('c0c0e512-4a1b-4c2d-8e3f-000000002001', '1eca4e50-e47b-501c-a7df-fc6391f5efb0', 'Synthetic cookie claimable task', 2, 'task', 'pending', 'code', 0, 1, '1', NULL, '[]', '2026-01-01T00:00:00Z', now());
