-- One open task in each of the case project and its aliased peer project, so the all-projects
-- reindex runs over more than one project on its own daemon.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, created_at, updated_at)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b6b01', '00f4de97-d3d8-533d-9414-aac8ce07ae04', 'Synthetic home indexed task', 2, 'task', 'pending', 'code', 0, 1, '1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b6b02', '05849832-cc1e-599f-a738-960b4d06d102', 'Synthetic peer indexed task', 2, 'task', 'pending', 'code', 0, 1, '1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
