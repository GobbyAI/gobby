-- A parent task in the case project and one completed expansion run of it; the seeded writer
-- names a different, well-formed run id that no row holds.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, created_at, updated_at)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b6af1', 'f602a0b8-0393-5b42-89b2-748a87c76d83', 'Synthetic expanded parent', 2, 'task', 'pending', 'code', 0, 1, '1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO expansion_runs (id, parent_task_id, project_id, status, input_source, compiled_spec_json, task_id_map_json, created_at, updated_at)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b6e02', '7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b6af1', 'f602a0b8-0393-5b42-89b2-748a87c76d83', 'completed', 'task', '{"tasks": [{"id": "synthetic-bare"}]}', '{}', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
