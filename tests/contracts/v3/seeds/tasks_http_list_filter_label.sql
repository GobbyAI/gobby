-- Five tasks in the case project, two labelled synthetic-red, one synthetic-blue and two with no
-- label; listed with label=synthetic-red.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, closed_reason, closed_at, created_at, updated_at)
VALUES
  ('b3d1e0a7-5c4f-4e2a-9f61-0c7d8e9a0701', 'f6a73ac6-583d-5dbd-9fa0-f915ff10491f', 'Synthetic alpha epic', 1, 'epic', 'pending', 'code', 0, 1, '1', NULL, '["synthetic-red"]', NULL, NULL, '2026-01-01T00:00:00Z', '2026-01-06T00:00:00Z'),
  ('b3d1e0a7-5c4f-4e2a-9f61-0c7d8e9a0702', 'f6a73ac6-583d-5dbd-9fa0-f915ff10491f', 'Synthetic beta child', 0, 'feature', 'pending', 'code', 0, 2, '1.2', 'b3d1e0a7-5c4f-4e2a-9f61-0c7d8e9a0701', '["synthetic-blue"]', NULL, NULL, '2026-01-02T00:00:00Z', '2026-01-02T00:00:00Z'),
  ('b3d1e0a7-5c4f-4e2a-9f61-0c7d8e9a0703', 'f6a73ac6-583d-5dbd-9fa0-f915ff10491f', 'Synthetic gamma closed', 2, 'bug', 'pending', 'code', 0, 3, '3', NULL, '["synthetic-red"]', 'done', '2026-01-07T00:00:00Z', '2026-01-03T00:00:00Z', '2026-01-07T00:00:00Z'),
  ('b3d1e0a7-5c4f-4e2a-9f61-0c7d8e9a0704', 'f6a73ac6-583d-5dbd-9fa0-f915ff10491f', 'Synthetic delta chore', 3, 'chore', 'pending', 'code', 0, 4, '4', NULL, '[]', NULL, NULL, '2026-01-04T00:00:00Z', '2026-01-04T00:00:00Z'),
  ('b3d1e0a7-5c4f-4e2a-9f61-0c7d8e9a0705', 'f6a73ac6-583d-5dbd-9fa0-f915ff10491f', 'Synthetic epsilon closed', 2, 'task', 'pending', 'code', 0, 5, '5', NULL, '[]', 'done', '2026-01-05T12:00:00Z', '2026-01-05T00:00:00Z', '2026-01-05T12:00:00Z');
