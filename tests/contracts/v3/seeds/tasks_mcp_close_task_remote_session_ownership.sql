-- A second machine row of the same owner, the closer session moved onto it, and one open task in the
-- case project claimed by the closer, so its own-claim close scope admits the call. The case project
-- has a git checkout, so the task's repository resolves, but the closer's machine is not the daemon's.
INSERT INTO machines (id, owner_user_id)
SELECT '7a0f3c51-1d2e-4b6a-8c90-5e1f2a3bc0d1', owner_user_id FROM machines
WHERE id = (SELECT machine_id FROM sessions WHERE external_id = 'tasks_mcp_close_task_remote_session_ownership/closer');
UPDATE sessions SET machine_id = '7a0f3c51-1d2e-4b6a-8c90-5e1f2a3bc0d1'
WHERE external_id = 'tasks_mcp_close_task_remote_session_ownership/closer';
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, claimed_by_session_id, created_at, updated_at)
SELECT '7a0f3c51-1d2e-4b6a-8c90-5e1f2a3bc0e1', project_id, 'Synthetic remote close task', 2, 'task', 'pending', 'code', 0, 1, '1', id, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'
FROM sessions WHERE external_id = 'tasks_mcp_close_task_remote_session_ownership/closer';
