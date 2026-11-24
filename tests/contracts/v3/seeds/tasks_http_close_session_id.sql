-- One open, unclaimed task in the case project; the seeded closer session is named as the closing
-- session. Its updated_at is the seed's clock reading, inside the run window, so the close's bump
-- is ranked.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, created_at, updated_at)
VALUES
  ('3c8e5a21-6d4f-4b7a-9e02-1f3a5c7e9003', '5427c138-466d-5b63-91b8-02fffbee0152', 'Synthetic session close task', 2, 'task', 'pending', 'code', 0, 1, '1', NULL, '[]', '2026-01-01T00:00:00Z', now());
