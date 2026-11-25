-- An admitted single-task team of the case project with fixed ids: its execution of the startup's
-- claim-flow pipeline, the completed admit step whose team record binds the team task (seq 1)
-- with a live tree, the pipeline session (seq 2) that launched its seats, and a holder seat
-- (seq 3) that has claimed the team task. The seeded seat's agent run is launched by the pipeline
-- session and assigned the team task, so the seat adds a label to its own team's task.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, had_edits, message_count, turn_count, tool_call_count)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3bc6f1', 'pipeline-7a0f3c51-1d2e-4b6a-8c90-5e1f2a3bc601', (SELECT machine_id FROM sessions WHERE external_id = 'tasks_mcp_authority_team_seat_label_add_team/seat'), 'pipeline', 'e60cc8ac-5158-5e6f-aa34-f76a354b9f00', 'deleted', 2, FALSE, 0, 0, 0);
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, parent_session_id, had_edits, message_count, turn_count, tool_call_count)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3bc6f2', 'synthetic-holder-seat', (SELECT machine_id FROM sessions WHERE external_id = 'tasks_mcp_authority_team_seat_label_add_team/seat'), 'claude', 'e60cc8ac-5158-5e6f-aa34-f76a354b9f00', 'active', 3, '7a0f3c51-1d2e-4b6a-8c90-5e1f2a3bc6f1', FALSE, 0, 0, 0);
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, claimed_by_session_id, created_at, updated_at)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3bc611', 'e60cc8ac-5158-5e6f-aa34-f76a354b9f00', 'Synthetic team task', 2, 'task', 'pending', 'code', 0, 1, '1', '7a0f3c51-1d2e-4b6a-8c90-5e1f2a3bc6f2', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
UPDATE sessions SET parent_session_id = '7a0f3c51-1d2e-4b6a-8c90-5e1f2a3bc6f1'
WHERE external_id = 'tasks_mcp_authority_team_seat_label_add_team/seat';
UPDATE agent_runs SET parent_session_id = '7a0f3c51-1d2e-4b6a-8c90-5e1f2a3bc6f1', task_id = '7a0f3c51-1d2e-4b6a-8c90-5e1f2a3bc611'
WHERE child_session_id = (SELECT id FROM sessions WHERE external_id = 'tasks_mcp_authority_team_seat_label_add_team/seat');
INSERT INTO worktrees (id, project_id, machine_id, task_id, branch_name, worktree_path, base_branch, status, created_at, updated_at)
SELECT '7a0f3c51-1d2e-4b6a-8c90-5e1f2a3bc6a1', c.project_id, c.machine_id, '7a0f3c51-1d2e-4b6a-8c90-5e1f2a3bc611', 'synthetic-team', c.root_path || '/synthetic-tree', 'main', 'active', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'
FROM project_checkouts c WHERE c.project_id = 'e60cc8ac-5158-5e6f-aa34-f76a354b9f00';
INSERT INTO pipeline_executions (id, pipeline_name, project_id, status, definition_json, created_at, updated_at)
SELECT '7a0f3c51-1d2e-4b6a-8c90-5e1f2a3bc601', d.name, 'e60cc8ac-5158-5e6f-aa34-f76a354b9f00', 'running', d.definition_json, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'
FROM pipeline_definitions d WHERE d.name = 'synthetic-claim-flow' AND d.deleted_at IS NULL;
INSERT INTO step_executions (execution_id, step_id, status, completed_at, output_json)
SELECT '7a0f3c51-1d2e-4b6a-8c90-5e1f2a3bc601', 'admit', 'completed', '2026-01-01T00:00:00Z',
       jsonb_build_object('team', jsonb_build_object(
         'team_id', '7a0f3c51-1d2e-4b6a-8c90-5e1f2a3bc601',
         'task_id', '7a0f3c51-1d2e-4b6a-8c90-5e1f2a3bc611',
         'project_id', 'e60cc8ac-5158-5e6f-aa34-f76a354b9f00',
         'branch', 'synthetic-team', 'base_branch', 'main',
         'worktree_id', w.id::text, 'worktree_path', w.worktree_path,
         'reviewers', '[]'::jsonb, 'mode', 'single', 'tab_title', NULL, 'parent_team_id', NULL))
FROM worktrees w WHERE w.id = '7a0f3c51-1d2e-4b6a-8c90-5e1f2a3bc6a1';
