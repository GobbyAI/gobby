-- One open task in the case project, claimed by the seeded holder session; the escalation clears
-- that claim. Its updated_at is the seed's clock reading, inside the run window, so the
-- escalation's bump is ranked.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, claimed_by_session_id, created_at, updated_at)
VALUES
  ('19c6eaf2-7f5d-4a01-82d4-6f8a0b2e0911', '371d339a-d4df-5be4-a86c-87a0e3d65f30', 'Synthetic stuck task', 2, 'task', 'pending', 'code', 0, 1, '1', NULL, '[]', (SELECT id FROM sessions WHERE external_id = 'tasks_http_escalate_ok/holder'), '2026-01-01T00:00:00Z', now());
