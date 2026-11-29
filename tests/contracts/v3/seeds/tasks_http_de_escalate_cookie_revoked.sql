-- One escalated task in the case project with a description; the revoked session cookie must not
-- de-escalate it.
INSERT INTO tasks (id, project_id, title, description, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, escalated_at, escalation_reason, is_escalated, created_at, updated_at)
VALUES
  ('c0c0e512-4a1b-4c2d-8e3f-000000003101', 'd5e2b04d-0610-53ca-8b3d-a0f3c4b1eb10', 'Synthetic revoked cookie escalated task', 'Synthetic description.', 2, 'task', 'pending', 'code', 0, 1, '1', NULL, '[]', '2026-01-02T00:00:00Z', 'Synthetic escalation reason.', TRUE, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
