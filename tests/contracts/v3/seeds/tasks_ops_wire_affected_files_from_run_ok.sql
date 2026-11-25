-- A parent task and one child task in the case project, and a completed expansion run of the
-- parent whose compiled spec gives the mapped child one affected file and lists a second spec
-- task with no files; the seeded writer wires the run's files onto the created task.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, created_at, updated_at)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b6ae1', 'c463d22a-adfb-5e56-ad07-2957652ad92b', 'Synthetic expanded parent', 2, 'task', 'pending', 'code', 0, 1, '1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b6ae2', 'c463d22a-adfb-5e56-ad07-2957652ad92b', 'Synthetic expanded child', 2, 'task', 'pending', 'code', 0, 2, '2', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO expansion_runs (id, parent_task_id, project_id, status, input_source, compiled_spec_json, task_id_map_json, created_at, updated_at)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b6e01', '7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b6ae1', 'c463d22a-adfb-5e56-ad07-2957652ad92b', 'completed', 'task', '{"tasks": [{"id": "synthetic-child", "affected_files": ["synthetic/wired.py"]}, {"id": "synthetic-bare"}]}', '{"synthetic-child": "7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b6ae2"}', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
