-- An open task carrying the task_files_clean label. The closer's variables attribute
-- README.md to the task with its checkout pair; the base history committed it and the
-- checkout is clean.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, commits, closed_reason, closed_at, created_at, updated_at)
VALUES
  ('c1050a01-1d2e-4b6a-8c90-5e1f2a3b0089', '5e319520-b5b9-5d09-bcd5-f1b1e06d4495', 'Synthetic closure vector task', 2, 'task', 'pending', 'code', 0, 1, '1', NULL, '["synthetic-task_files_clean"]', NULL, NULL, NULL, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
UPDATE session_variables SET variables = variables || jsonb_build_object(
  'task_edited_files', jsonb_build_object('c1050a01-1d2e-4b6a-8c90-5e1f2a3b0089', jsonb_build_array('README.md')),
  'task_edited_file_checkouts', jsonb_build_object('c1050a01-1d2e-4b6a-8c90-5e1f2a3b0089', jsonb_build_object((SELECT root_path FROM project_checkouts WHERE project_id = '5e319520-b5b9-5d09-bcd5-f1b1e06d4495'), jsonb_build_array('README.md')))
)
WHERE session_id = (SELECT id FROM sessions WHERE external_id = 'closure_task_files_clean_allowed/closer');
