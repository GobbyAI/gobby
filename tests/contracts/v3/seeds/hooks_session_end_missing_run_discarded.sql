-- The hooks_session_end_lock_label seed for this case: one open task #1 carrying the planning
-- lock label of the seat's fixed session id (54f02e9b-..., recorder_v3_seeds.fixed_session_id).
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, created_at, updated_at)
VALUES
  ('1a777015-3f07-5acf-a0a9-d359b77ca559', '77954c15-32bd-59f6-838c-689871358e1e', 'Synthetic locked task', 2, 'task', 'pending', 'code', 0, 1, '1', NULL, '["interactive:planning-in-progress:54f02e9b-6348-5d19-938b-62d2d46f5a55"]', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
