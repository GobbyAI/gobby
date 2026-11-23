-- One open task in the case project that is already escalated; a second escalation is asked for.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, escalated_at, escalation_reason, is_escalated, created_at, updated_at)
VALUES
  ('19c6eaf2-7f5d-4a01-82d4-6f8a0b2e0912', '11488aab-e6b9-5de9-b0a2-e2815e71b257', 'Synthetic raised task', 2, 'task', 'pending', 'code', 0, 1, '1', NULL, '[]', '2026-01-02T00:00:00Z', 'Synthetic first reason.', TRUE, '2026-01-01T00:00:00Z', '2026-01-02T00:00:00Z');
