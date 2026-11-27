-- An open task carrying the unavailable_checkouts label. A worktree row registers a
-- directory beside the case checkout that does not exist, and the closer's variables
-- attribute README.md to the task in that registered root.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, commits, closed_reason, closed_at, created_at, updated_at)
VALUES
  ('c1050a01-1d2e-4b6a-8c90-5e1f2a3b008c', 'fb568c8f-17d4-582c-acbd-42b259df12d6', 'Synthetic closure vector task', 2, 'task', 'pending', 'code', 0, 1, '1', NULL, '["synthetic-unavailable_checkouts"]', NULL, NULL, NULL, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO worktrees (id, project_id, machine_id, task_id, branch_name, worktree_path, base_branch, status, created_at, updated_at)
SELECT 'c1050a01-1d2e-4b6a-8c90-5e1f2a3b5a01', c.project_id, c.machine_id, NULL, 'synthetic-gone', c.root_path || '-gone', 'trunk', 'active', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'
FROM project_checkouts c WHERE c.project_id = 'fb568c8f-17d4-582c-acbd-42b259df12d6';
UPDATE session_variables SET variables = variables || jsonb_build_object(
  'task_edited_files', jsonb_build_object('c1050a01-1d2e-4b6a-8c90-5e1f2a3b008c', jsonb_build_array('README.md')),
  'task_edited_file_checkouts', jsonb_build_object('c1050a01-1d2e-4b6a-8c90-5e1f2a3b008c', jsonb_build_object((SELECT root_path || '-gone' FROM project_checkouts WHERE project_id = 'fb568c8f-17d4-582c-acbd-42b259df12d6'), jsonb_build_array('README.md')))
)
WHERE session_id = (SELECT id FROM sessions WHERE external_id = 'closure_unavailable_checkouts_blocked/closer');
