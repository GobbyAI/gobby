-- One open task in the aliased peer project, read by UUID through a browser cookie confined to the
-- case project.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, created_at, updated_at)
VALUES
  ('c0c0e512-4a1b-4c2d-8e3f-000000003201', '004b28e0-e287-5e09-935e-9acac5e66015', 'Synthetic peer browser read task', 2, 'task', 'pending', 'code', 0, 1, '1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
