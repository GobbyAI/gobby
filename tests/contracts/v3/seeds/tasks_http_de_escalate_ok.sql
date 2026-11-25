-- One escalated task in the case project with a description; the de-escalation appends its
-- decision to it. Its updated_at is the seed's clock reading, inside the run window, so the
-- de-escalation's bump is ranked.
INSERT INTO tasks (id, project_id, title, description, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, escalated_at, escalation_reason, is_escalated, created_at, updated_at)
VALUES
  ('3c8e5a21-6d4f-4b7a-9e02-1f3a5c7e9010', '4577c205-89dc-5733-8397-81372deb010e', 'Synthetic escalated task', 'Synthetic description.', 2, 'task', 'pending', 'code', 0, 1, '1', NULL, '[]', '2026-01-02T00:00:00Z', 'Synthetic escalation reason.', TRUE, '2026-01-01T00:00:00Z', now());
