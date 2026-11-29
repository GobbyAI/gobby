-- One open task in the case project, claimed by the seeded session; the escalation through a
-- signed-in session cookie clears that claim. Its updated_at is the seed's clock reading, inside the
-- run window, so the escalation's bump is ranked.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, claimed_by_session_id, created_at, updated_at)
VALUES
  ('c0c0e512-4a1b-4c2d-8e3f-000000002401', '87fe3086-cbed-5944-bd15-06efc4188b43', 'Synthetic cookie stuck task', 2, 'task', 'pending', 'code', 0, 1, '1', NULL, '[]', (SELECT id FROM sessions WHERE external_id = 'tasks_http_escalate_cookie/owner'), '2026-01-01T00:00:00Z', now());
