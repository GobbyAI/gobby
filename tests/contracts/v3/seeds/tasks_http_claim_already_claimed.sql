-- One open task in the case project and a holder session with a fixed id, so the refusal's text
-- names a literal owner. The case's http seed claims the task for the holder; the seeded claimer
-- then asks for it without force.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, created_at, updated_at)
VALUES
  ('19c6eaf2-7f5d-4a01-82d4-6f8a0b2e0902', 'f2f27a65-6777-5b24-8633-ebf2dbb83def', 'Synthetic held task', 2, 'task', 'pending', 'code', 0, 1, '1', NULL, '[]', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num)
SELECT '19c6eaf2-7f5d-4a01-82d4-6f8a0b2e09f2', 'tasks_http_claim_already_claimed/holder', machine_id, 'claude', project_id, 'active', 2
  FROM sessions
 WHERE external_id = 'tasks_http_claim_already_claimed/claimer';
