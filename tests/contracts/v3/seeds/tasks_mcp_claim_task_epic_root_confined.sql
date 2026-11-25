-- An admitted epic-mode team of the case project with fixed ids: its execution of the startup's
-- claim-flow pipeline, the completed admit step whose team record binds the epic task (seq 1) in
-- epic mode with a live tree, and the pipeline session (seq 2) that launched its seats. The epic
-- task has one open leaf (seq 2). The seeded seat session becomes a seat of that team by naming
-- the pipeline session as its parent, and claims the epic task itself.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, had_edits, message_count, turn_count, tool_call_count)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3bc1f1', 'pipeline-7a0f3c51-1d2e-4b6a-8c90-5e1f2a3bc101', (SELECT machine_id FROM sessions WHERE external_id = 'tasks_mcp_claim_task_epic_root_confined/seat'), 'pipeline', '348376f5-fe0f-5134-92b0-e55025212996', 'deleted', 2, FALSE, 0, 0, 0);
UPDATE sessions SET parent_session_id = '7a0f3c51-1d2e-4b6a-8c90-5e1f2a3bc1f1'
WHERE external_id = 'tasks_mcp_claim_task_epic_root_confined/seat';
INSERT INTO tasks (id, project_id, parent_task_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, created_at, updated_at)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3bc111', '348376f5-fe0f-5134-92b0-e55025212996', NULL, 'Synthetic epic', 2, 'epic', 'pending', 'code', 0, 1, '1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3bc112', '348376f5-fe0f-5134-92b0-e55025212996', '7a0f3c51-1d2e-4b6a-8c90-5e1f2a3bc111', 'Synthetic open leaf', 2, 'task', 'pending', 'code', 0, 2, '1.2', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO worktrees (id, project_id, machine_id, task_id, branch_name, worktree_path, base_branch, status, created_at, updated_at)
SELECT '7a0f3c51-1d2e-4b6a-8c90-5e1f2a3bc1a1', c.project_id, c.machine_id, '7a0f3c51-1d2e-4b6a-8c90-5e1f2a3bc111', 'epic/1/main', c.root_path || '/synthetic-tree', 'main', 'active', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'
FROM project_checkouts c WHERE c.project_id = '348376f5-fe0f-5134-92b0-e55025212996';
INSERT INTO pipeline_executions (id, pipeline_name, project_id, status, definition_json, created_at, updated_at)
SELECT '7a0f3c51-1d2e-4b6a-8c90-5e1f2a3bc101', d.name, '348376f5-fe0f-5134-92b0-e55025212996', 'running', d.definition_json, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'
FROM pipeline_definitions d WHERE d.name = 'synthetic-claim-flow' AND d.deleted_at IS NULL;
INSERT INTO step_executions (execution_id, step_id, status, completed_at, output_json)
SELECT '7a0f3c51-1d2e-4b6a-8c90-5e1f2a3bc101', 'admit', 'completed', '2026-01-01T00:00:00Z',
       jsonb_build_object('team', jsonb_build_object(
         'team_id', '7a0f3c51-1d2e-4b6a-8c90-5e1f2a3bc101',
         'task_id', '7a0f3c51-1d2e-4b6a-8c90-5e1f2a3bc111',
         'project_id', '348376f5-fe0f-5134-92b0-e55025212996',
         'branch', 'epic/1/main', 'base_branch', 'main',
         'worktree_id', w.id::text, 'worktree_path', w.worktree_path,
         'reviewers', '[]'::jsonb, 'mode', 'epic', 'tab_title', NULL, 'parent_team_id', NULL))
FROM worktrees w WHERE w.id = '7a0f3c51-1d2e-4b6a-8c90-5e1f2a3bc1a1';
