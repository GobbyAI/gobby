-- One open task #1 carrying the planning lock label of the seat's fixed session id
-- (4972cdf8-..., recorder_v3_seeds.fixed_session_id), which the seat's session-end releases.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, created_at, updated_at)
VALUES
  ('a0816727-1da4-549f-8f0b-2605be0b85a4', '988587c0-adb9-52ff-96eb-2af4e4d73b6d', 'Synthetic locked task', 2, 'task', 'pending', 'code', 0, 1, '1', NULL, '["interactive:planning-in-progress:4972cdf8-a178-5384-9253-b77e397a7c30"]', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
