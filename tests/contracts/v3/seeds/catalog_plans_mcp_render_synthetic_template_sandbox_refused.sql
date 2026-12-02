-- Root task in the case project.
INSERT INTO tasks (
  id, project_id, title, priority, task_type, review_status, category, review_fail_count,
  seq_num, path_cache, created_at, updated_at
)
VALUES (
  '2ce6e652-24b4-5395-92b8-230317d09ed4', 'a1eea54f-0539-5bbe-bccc-a279b51c653e',
  'Synthetic expansion root', 2, 'epic', 'pending', 'code', 0, 1, '1',
  '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'
);

-- Expansion reads the synthetic overrides without a project context.
UPDATE prompts
SET scope = 'global', project_id = NULL
WHERE scope = 'project' AND name IN ('expansion/system', 'expansion/user');
