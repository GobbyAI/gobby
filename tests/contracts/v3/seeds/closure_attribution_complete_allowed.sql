-- An open task carrying the attribution_complete label. The closer's variables attribute
-- one path to the task with its checkout pair in the case checkout, so the attribution is
-- complete.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, commits, closed_reason, closed_at, created_at, updated_at)
VALUES
  ('c1050a01-1d2e-4b6a-8c90-5e1f2a3b0087', '1a84d081-7adf-5485-b524-7e76a6fc844b', 'Synthetic closure vector task', 2, 'task', 'pending', 'code', 0, 1, '1', NULL, '["synthetic-attribution_complete"]', NULL, NULL, NULL, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
UPDATE session_variables SET variables = variables || jsonb_build_object(
  'task_edited_files', jsonb_build_object('c1050a01-1d2e-4b6a-8c90-5e1f2a3b0087', jsonb_build_array('synthetic/change.txt')),
  'task_edited_file_checkouts', jsonb_build_object('c1050a01-1d2e-4b6a-8c90-5e1f2a3b0087', jsonb_build_object((SELECT root_path FROM project_checkouts WHERE project_id = '1a84d081-7adf-5485-b524-7e76a6fc844b'), jsonb_build_array('synthetic/change.txt')))
)
WHERE session_id = (SELECT id FROM sessions WHERE external_id = 'closure_attribution_complete_allowed/closer');
