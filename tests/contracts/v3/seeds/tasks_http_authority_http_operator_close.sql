-- One open task in the case project claimed by the seeded holder session. The operator closes it
-- naming no session. Its updated_at is the seed's clock reading, inside the run window, so the
-- close's bump is ranked.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, claimed_by_session_id, created_at, updated_at)
SELECT 'b4d1e7a0-2c3f-4e5a-8b6c-11a0c0de0003', '88af8128-2b23-5911-b0ef-2db2352bc442', 'Synthetic task held by a session', 2, 'task', 'pending', 'code', 0, 1, '1', NULL, '[]', id, '2026-01-01T00:00:00Z', now()
  FROM sessions
 WHERE external_id = 'tasks_http_authority_http_operator_close/holder';
