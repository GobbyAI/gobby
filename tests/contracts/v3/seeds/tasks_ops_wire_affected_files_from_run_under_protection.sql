-- A parent task and its one child in the case project, and a completed expansion run of the
-- parent whose compiled spec gives the mapped child one affected file; the project policy names
-- the parent as a protected subtree root, so the child sits inside a protected subtree, and the
-- protected seat wires the run's files onto the child.
INSERT INTO tasks (id, project_id, parent_task_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, created_at, updated_at)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3bd601', '1a6da0e7-1f01-56a6-b710-bd61260937b6', NULL, 'Synthetic protected root task', 2, 'task', 'pending', 'code', 0, 1, '1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3bd602', '1a6da0e7-1f01-56a6-b710-bd61260937b6', '7a0f3c51-1d2e-4b6a-8c90-5e1f2a3bd601', 'Synthetic protected child task', 2, 'task', 'pending', 'code', 0, 2, '1.2', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO expansion_runs (id, parent_task_id, project_id, status, input_source, compiled_spec_json, task_id_map_json, created_at, updated_at)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3bd6e1', '7a0f3c51-1d2e-4b6a-8c90-5e1f2a3bd601', '1a6da0e7-1f01-56a6-b710-bd61260937b6', 'completed', 'task', '{"tasks": [{"id": "synthetic-child", "affected_files": ["synthetic/wired.py"]}]}', '{"synthetic-child": "7a0f3c51-1d2e-4b6a-8c90-5e1f2a3bd602"}', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
