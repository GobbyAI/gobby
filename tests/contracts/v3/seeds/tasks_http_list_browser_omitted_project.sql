-- One open task in the case project and one in the aliased peer project, listed with no
-- project selector through a browser cookie confined to the case project.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, created_at, updated_at)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b4e31', 'c21b430f-d17d-54ce-b54c-57d76c2a34c6', 'Synthetic browser local task', 2, 'task', 'pending', 'code', 0, 1, '1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
  ('c0c0e512-4a1b-4c2d-8e3f-000000003301', 'f9722aaa-f2e0-5195-b03b-67fb4ab1005f', 'Synthetic peer browser task', 2, 'task', 'pending', 'code', 0, 1, '1', '2026-01-01T00:00:01Z', '2026-01-01T00:00:01Z');
