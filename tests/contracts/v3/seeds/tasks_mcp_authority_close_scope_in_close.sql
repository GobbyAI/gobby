-- One open task claimed by the seeded own-claim closer, which then closes it inside its close scope.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, claimed_by_session_id, created_at, updated_at)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3bf101', 'cb577301-f62c-5834-b53c-8a228a609bb8', 'Synthetic own claim close task', 2, 'task', 'pending', 'code', 0, 1, '1', (SELECT id FROM sessions WHERE external_id = 'tasks_mcp_authority_close_scope_in_close/closer'), '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
