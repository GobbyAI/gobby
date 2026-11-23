-- One open task in the case project, claimed by the seeded session; the revoked session cookie must
-- not escalate it.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, claimed_by_session_id, created_at, updated_at)
VALUES
  ('c0c0e512-4a1b-4c2d-8e3f-000000002501', '33762706-345a-5e55-955c-85255d56b65b', 'Synthetic revoked cookie stuck task', 2, 'task', 'pending', 'code', 0, 1, '1', NULL, '[]', (SELECT id FROM sessions WHERE external_id = 'tasks_http_escalate_cookie_revoked/owner'), '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
