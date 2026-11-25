-- One open task with no gated label, claimed by the owner session, and the child's running agent
-- run spawned by that owner for this task: the delegation lineage under which the child closes it.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, claimed_by_session_id, created_at, updated_at)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3be401', '32572454-f6a3-529b-9a33-584ed4493d23', 'Synthetic delegated close task', 2, 'task', 'pending', 'code', 0, 1, '1', (SELECT id FROM sessions WHERE external_id = 'tasks_mcp_authority_lineage_close/owner'), '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
UPDATE agent_runs
   SET parent_session_id = (SELECT id FROM sessions WHERE external_id = 'tasks_mcp_authority_lineage_close/owner'),
       task_id = '7a0f3c51-1d2e-4b6a-8c90-5e1f2a3be401'
 WHERE child_session_id = (SELECT id FROM sessions WHERE external_id = 'tasks_mcp_authority_lineage_close/child');
