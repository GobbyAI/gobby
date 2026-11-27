-- A holder session with a fixed id on the closer principal's machine, and one open task in the case
-- project claimed by that holder. The seeded closer, whose definition limits closes to its own
-- claim, is named as the closing session. The task's updated_at is the seed's clock reading, inside
-- the run window, so the close's bump is ranked.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num)
SELECT '3c8e5a21-6d4f-4b7a-9e02-1f3a5c7e90f4', 'tasks_http_close_skips_mcp_claim_gate/holder', machine_id, 'claude', project_id, 'active', 2
  FROM sessions
 WHERE external_id = 'tasks_http_close_skips_mcp_claim_gate/closer';
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, claimed_by_session_id, created_at, updated_at)
VALUES
  ('3c8e5a21-6d4f-4b7a-9e02-1f3a5c7e9004', '8e885094-9e5f-5448-9223-728fcd3c7a75', 'Synthetic task held by another session', 2, 'task', 'pending', 'code', 0, 1, '1', NULL, '[]', '3c8e5a21-6d4f-4b7a-9e02-1f3a5c7e90f4', '2026-01-01T00:00:00Z', now());
