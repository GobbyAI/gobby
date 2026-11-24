-- One open task in the case project, claimed by the seeded session; the escalation through a
-- signed-in session cookie, carrying a foreign Origin, targets it. Its updated_at is the seed's clock
-- reading, inside the run window, so an escalation's bump is ranked.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, claimed_by_session_id, created_at, updated_at)
VALUES
  ('c0c0e512-4a1b-4c2d-8e3f-000000006101', 'c35041b3-7b46-5e74-bd53-b795095dbdd5', 'Synthetic foreign origin stuck task', 2, 'task', 'pending', 'code', 0, 1, '1', NULL, '[]', (SELECT id FROM sessions WHERE external_id = 'tasks_http_escalate_cookie_foreign_origin/owner'), '2026-01-01T00:00:00Z', now());
