-- One escalated task in the case project; the de-escalation body carries a field the request model
-- forbids, so the request is refused before the task is read.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, escalated_at, escalation_reason, is_escalated, created_at, updated_at)
VALUES
  ('3c8e5a21-6d4f-4b7a-9e02-1f3a5c7e9012', 'd7a3124b-0e35-5d18-aee5-9836048a5d67', 'Synthetic escalated task', 2, 'task', 'pending', 'code', 0, 1, '1', NULL, '[]', '2026-01-02T00:00:00Z', 'Synthetic escalation reason.', TRUE, '2026-01-01T00:00:00Z', '2026-01-02T00:00:00Z');
