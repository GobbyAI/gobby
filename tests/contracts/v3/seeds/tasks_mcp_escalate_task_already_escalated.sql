-- One escalated, unclaimed task in the case project.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, escalated_at, escalation_reason, is_escalated, created_at, updated_at)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b5ae1', '40019ddf-48c5-50e9-8bc3-afaf18416571', 'Synthetic escalated task', 2, 'task', 'pending', 'code', 0, 1, '1', '2026-01-01T00:00:00Z', 'Synthetic earlier escalation', TRUE, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
