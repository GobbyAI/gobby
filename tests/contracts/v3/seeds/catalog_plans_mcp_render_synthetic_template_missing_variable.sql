-- Root task in the case project.
INSERT INTO tasks (
  id, project_id, title, priority, task_type, review_status, category, review_fail_count,
  seq_num, path_cache, created_at, updated_at
)
VALUES (
  'd2c6dd25-db55-5a1c-8ac3-3020ab7f8a00', '22fdae0e-b7ed-5411-8b14-e0fc3617e9b7',
  'Synthetic expansion root', 2, 'epic', 'pending', 'code', 0, 1, '1',
  '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'
);

-- Expansion reads the synthetic overrides without a project context.
UPDATE prompts
SET scope = 'global', project_id = NULL
WHERE scope = 'project' AND name IN ('expansion/system', 'expansion/user');
