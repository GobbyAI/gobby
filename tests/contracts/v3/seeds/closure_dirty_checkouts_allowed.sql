-- An open task carrying the dirty_checkouts label. The closer's variables attribute
-- README.md to the task with its checkout pair, and the base checkout is clean.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, commits, closed_reason, closed_at, created_at, updated_at)
VALUES
  ('c1050a01-1d2e-4b6a-8c90-5e1f2a3b008b', 'a1d6b7d6-598c-5665-b6f4-6945566154ed', 'Synthetic closure vector task', 2, 'task', 'pending', 'code', 0, 1, '1', NULL, '["synthetic-dirty_checkouts"]', NULL, NULL, NULL, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
UPDATE session_variables SET variables = variables || jsonb_build_object(
  'task_edited_files', jsonb_build_object('c1050a01-1d2e-4b6a-8c90-5e1f2a3b008b', jsonb_build_array('README.md')),
  'task_edited_file_checkouts', jsonb_build_object('c1050a01-1d2e-4b6a-8c90-5e1f2a3b008b', jsonb_build_object((SELECT root_path FROM project_checkouts WHERE project_id = 'a1d6b7d6-598c-5665-b6f4-6945566154ed'), jsonb_build_array('README.md')))
)
WHERE session_id = (SELECT id FROM sessions WHERE external_id = 'closure_dirty_checkouts_allowed/closer');
