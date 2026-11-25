-- An admitted single-task team of the case project with fixed ids: its execution of the startup's
-- claim-flow pipeline, the completed admit step whose team record binds the team task (seq 1)
-- with a live tree, the pipeline session (seq 2) that launched its seats, and a holder seat
-- (seq 3). A second task (seq 2) outside the team is claimed by the holder seat. The seeded
-- seat's agent run is launched by the pipeline session and assigned the team task, and the seat
-- adds a label to the task outside its team.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, had_edits, message_count, turn_count, tool_call_count)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3bc7f1', 'pipeline-7a0f3c51-1d2e-4b6a-8c90-5e1f2a3bc701', (SELECT machine_id FROM sessions WHERE external_id = 'tasks_mcp_authority_team_seat_label_add_other/seat'), 'pipeline', '123d7354-e4ac-5b17-9aa7-ba88c1fc8a15', 'deleted', 2, FALSE, 0, 0, 0);
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, parent_session_id, had_edits, message_count, turn_count, tool_call_count)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3bc7f2', 'synthetic-holder-seat', (SELECT machine_id FROM sessions WHERE external_id = 'tasks_mcp_authority_team_seat_label_add_other/seat'), 'claude', '123d7354-e4ac-5b17-9aa7-ba88c1fc8a15', 'active', 3, '7a0f3c51-1d2e-4b6a-8c90-5e1f2a3bc7f1', FALSE, 0, 0, 0);
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, claimed_by_session_id, created_at, updated_at)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3bc711', '123d7354-e4ac-5b17-9aa7-ba88c1fc8a15', 'Synthetic team task', 2, 'task', 'pending', 'code', 0, 1, '1', NULL, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3bc712', '123d7354-e4ac-5b17-9aa7-ba88c1fc8a15', 'Synthetic task outside the team', 2, 'task', 'pending', 'code', 0, 2, '2', '7a0f3c51-1d2e-4b6a-8c90-5e1f2a3bc7f2', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
UPDATE sessions SET parent_session_id = '7a0f3c51-1d2e-4b6a-8c90-5e1f2a3bc7f1'
WHERE external_id = 'tasks_mcp_authority_team_seat_label_add_other/seat';
UPDATE agent_runs SET parent_session_id = '7a0f3c51-1d2e-4b6a-8c90-5e1f2a3bc7f1', task_id = '7a0f3c51-1d2e-4b6a-8c90-5e1f2a3bc711'
WHERE child_session_id = (SELECT id FROM sessions WHERE external_id = 'tasks_mcp_authority_team_seat_label_add_other/seat');
INSERT INTO worktrees (id, project_id, machine_id, task_id, branch_name, worktree_path, base_branch, status, created_at, updated_at)
SELECT '7a0f3c51-1d2e-4b6a-8c90-5e1f2a3bc7a1', c.project_id, c.machine_id, '7a0f3c51-1d2e-4b6a-8c90-5e1f2a3bc711', 'synthetic-team', c.root_path || '/synthetic-tree', 'main', 'active', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'
FROM project_checkouts c WHERE c.project_id = '123d7354-e4ac-5b17-9aa7-ba88c1fc8a15';
INSERT INTO pipeline_executions (id, pipeline_name, project_id, status, definition_json, created_at, updated_at)
SELECT '7a0f3c51-1d2e-4b6a-8c90-5e1f2a3bc701', d.name, '123d7354-e4ac-5b17-9aa7-ba88c1fc8a15', 'running', d.definition_json, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'
FROM pipeline_definitions d WHERE d.name = 'synthetic-claim-flow' AND d.deleted_at IS NULL;
INSERT INTO step_executions (execution_id, step_id, status, completed_at, output_json)
SELECT '7a0f3c51-1d2e-4b6a-8c90-5e1f2a3bc701', 'admit', 'completed', '2026-01-01T00:00:00Z',
       jsonb_build_object('team', jsonb_build_object(
         'team_id', '7a0f3c51-1d2e-4b6a-8c90-5e1f2a3bc701',
         'task_id', '7a0f3c51-1d2e-4b6a-8c90-5e1f2a3bc711',
         'project_id', '123d7354-e4ac-5b17-9aa7-ba88c1fc8a15',
         'branch', 'synthetic-team', 'base_branch', 'main',
         'worktree_id', w.id::text, 'worktree_path', w.worktree_path,
         'reviewers', '[]'::jsonb, 'mode', 'single', 'tab_title', NULL, 'parent_team_id', NULL))
FROM worktrees w WHERE w.id = '7a0f3c51-1d2e-4b6a-8c90-5e1f2a3bc7a1';
