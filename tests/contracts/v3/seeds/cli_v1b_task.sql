-- One synthetic task in the family daemon's e2e project, so the token ledger has a task scope.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, commits, closed_reason, closed_at, escalated_at, escalation_reason, is_escalated, created_at, updated_at)
VALUES ('b1b00000-0000-4000-8000-000000000201', '00000000-0000-0000-0000-000000000e2e', 'Synthetic token ledger task', 2, 'task', 'pending', 'code', 0, 9201, '9201', NULL, '[]', NULL, NULL, NULL, NULL, NULL, FALSE, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')
ON CONFLICT (id) DO NOTHING;
