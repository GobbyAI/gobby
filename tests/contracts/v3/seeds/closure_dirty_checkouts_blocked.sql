-- An open task carrying the dirty_checkouts label. The closer's variables attribute
-- synthetic/untracked.txt to the task with its checkout pair, and the case checkout holds
-- that file untracked.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, commits, closed_reason, closed_at, created_at, updated_at)
VALUES
  ('c1050a01-1d2e-4b6a-8c90-5e1f2a3b008a', 'ffd84dc7-c221-5aaf-a77d-91bfd9f5a851', 'Synthetic closure vector task', 2, 'task', 'pending', 'code', 0, 1, '1', NULL, '["synthetic-dirty_checkouts"]', NULL, NULL, NULL, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
UPDATE session_variables SET variables = variables || jsonb_build_object(
  'task_edited_files', jsonb_build_object('c1050a01-1d2e-4b6a-8c90-5e1f2a3b008a', jsonb_build_array('synthetic/untracked.txt')),
  'task_edited_file_checkouts', jsonb_build_object('c1050a01-1d2e-4b6a-8c90-5e1f2a3b008a', jsonb_build_object((SELECT root_path FROM project_checkouts WHERE project_id = 'ffd84dc7-c221-5aaf-a77d-91bfd9f5a851'), jsonb_build_array('synthetic/untracked.txt')))
)
WHERE session_id = (SELECT id FROM sessions WHERE external_id = 'closure_dirty_checkouts_blocked/closer');
