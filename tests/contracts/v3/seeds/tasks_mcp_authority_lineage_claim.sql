-- One task claimed by the owner session, and the child's running agent run spawned by that owner
-- for this task: the delegation lineage that lets the child claim it on the owner's behalf.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, claimed_by_session_id, created_at, updated_at)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b4ce1', 'f3354a0b-fd10-5f00-8bf6-fc74377c55e9', 'Synthetic delegated task', 2, 'task', 'pending', 'code', 0, 1, '1', (SELECT id FROM sessions WHERE external_id = 'tasks_mcp_authority_lineage_claim/owner'), '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
UPDATE agent_runs
   SET parent_session_id = (SELECT id FROM sessions WHERE external_id = 'tasks_mcp_authority_lineage_claim/owner'),
       task_id = '7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b4ce1'
 WHERE child_session_id = (SELECT id FROM sessions WHERE external_id = 'tasks_mcp_authority_lineage_claim/child');
