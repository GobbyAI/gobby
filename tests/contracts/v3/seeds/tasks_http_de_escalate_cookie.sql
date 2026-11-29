-- One escalated task in the case project with a description; the de-escalation through a signed-in
-- session cookie appends its decision to it. Its updated_at is the seed's clock reading, inside the
-- run window, so the de-escalation's bump is ranked.
INSERT INTO tasks (id, project_id, title, description, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, escalated_at, escalation_reason, is_escalated, created_at, updated_at)
VALUES
  ('c0c0e512-4a1b-4c2d-8e3f-000000003001', 'a9ecd285-715f-515f-b19f-a669a58f4d5d', 'Synthetic cookie escalated task', 'Synthetic description.', 2, 'task', 'pending', 'code', 0, 1, '1', NULL, '[]', '2026-01-02T00:00:00Z', 'Synthetic escalation reason.', TRUE, '2026-01-01T00:00:00Z', now());
