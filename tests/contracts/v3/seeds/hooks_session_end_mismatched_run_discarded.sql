-- The hooks_session_end_lock_label seed for this case: one open task #1 carrying the planning
-- lock label of the seat's fixed session id (8a647037-..., recorder_v3_seeds.fixed_session_id).
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, created_at, updated_at)
VALUES
  ('12a405ae-5078-5a7d-8da6-ca76f9f2fcb1', 'ae346563-31a9-5f0e-8808-72ab097de93c', 'Synthetic locked task', 2, 'task', 'pending', 'code', 0, 1, '1', NULL, '["interactive:planning-in-progress:8a647037-91a3-554e-bfec-98ba28584c1c"]', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
