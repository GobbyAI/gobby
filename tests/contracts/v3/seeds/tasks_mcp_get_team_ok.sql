-- An admitted treeless single-task team of the case project with fixed ids: the team task
-- (seq 1), an execution of the startup's claim-flow pipeline whose id is the team id, and its
-- completed admit step, whose team record binds the team task on a named branch with no tree.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, created_at, updated_at)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3bfa32', '5cacad22-2215-5735-9257-2624d7663651', 'Synthetic team task', 2, 'task', 'pending', 'code', 0, 1, '1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO pipeline_executions (id, pipeline_name, project_id, status, definition_json, created_at, updated_at)
SELECT '7a0f3c51-1d2e-4b6a-8c90-5e1f2a3bfa31', d.name, '5cacad22-2215-5735-9257-2624d7663651', 'running', d.definition_json, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'
FROM pipeline_definitions d WHERE d.name = 'synthetic-claim-flow' AND d.deleted_at IS NULL;
INSERT INTO step_executions (execution_id, step_id, status, completed_at, output_json)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3bfa31', 'admit', 'completed', '2026-01-01T00:00:00Z',
   jsonb_build_object('team', jsonb_build_object(
     'team_id', '7a0f3c51-1d2e-4b6a-8c90-5e1f2a3bfa31',
     'task_id', '7a0f3c51-1d2e-4b6a-8c90-5e1f2a3bfa32',
     'project_id', '5cacad22-2215-5735-9257-2624d7663651',
     'branch', 'synthetic-team', 'base_branch', 'trunk',
     'worktree_id', NULL, 'worktree_path', NULL, 'checkout_mode', 'none',
     'reviewers', '[]'::jsonb, 'mode', 'single', 'tab_title', NULL, 'parent_team_id', NULL)));
