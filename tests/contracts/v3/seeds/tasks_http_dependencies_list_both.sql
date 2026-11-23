-- A root task blocked by two tasks and blocking two others in the case project, plus a related
-- edge that the blocks-only tree leaves out. Edges are inserted against title order, so the
-- recorded children are in title order only because the case sorts them.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, created_at, updated_at)
VALUES
  ('d5f2a6c8-3b1e-4c7d-8e90-2b4c6d8e1901', 'de430985-2bdf-5fe3-95c5-e390df1482e6', 'Synthetic root task', 2, 'task', 'pending', 'code', 0, 1, '1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
  ('d5f2a6c8-3b1e-4c7d-8e90-2b4c6d8e1902', 'de430985-2bdf-5fe3-95c5-e390df1482e6', 'Synthetic blocker alpha', 2, 'bug', 'pending', 'code', 0, 2, '2', '2026-01-02T00:00:00Z', '2026-01-02T00:00:00Z'),
  ('d5f2a6c8-3b1e-4c7d-8e90-2b4c6d8e1903', 'de430985-2bdf-5fe3-95c5-e390df1482e6', 'Synthetic blocker beta', 2, 'chore', 'pending', 'code', 0, 3, '3', '2026-01-03T00:00:00Z', '2026-01-03T00:00:00Z'),
  ('d5f2a6c8-3b1e-4c7d-8e90-2b4c6d8e1904', 'de430985-2bdf-5fe3-95c5-e390df1482e6', 'Synthetic blocked delta', 2, 'feature', 'pending', 'code', 0, 4, '4', '2026-01-04T00:00:00Z', '2026-01-04T00:00:00Z'),
  ('d5f2a6c8-3b1e-4c7d-8e90-2b4c6d8e1905', 'de430985-2bdf-5fe3-95c5-e390df1482e6', 'Synthetic blocked gamma', 2, 'task', 'pending', 'code', 0, 5, '5', '2026-01-05T00:00:00Z', '2026-01-05T00:00:00Z'),
  ('d5f2a6c8-3b1e-4c7d-8e90-2b4c6d8e1906', 'de430985-2bdf-5fe3-95c5-e390df1482e6', 'Synthetic related epsilon', 2, 'task', 'pending', 'code', 0, 6, '6', '2026-01-06T00:00:00Z', '2026-01-06T00:00:00Z');
INSERT INTO task_dependencies (task_id, depends_on, dep_type, created_at)
VALUES
  ('d5f2a6c8-3b1e-4c7d-8e90-2b4c6d8e1901', 'd5f2a6c8-3b1e-4c7d-8e90-2b4c6d8e1903', 'blocks', '2026-01-06T00:00:00Z'),
  ('d5f2a6c8-3b1e-4c7d-8e90-2b4c6d8e1901', 'd5f2a6c8-3b1e-4c7d-8e90-2b4c6d8e1902', 'blocks', '2026-01-06T00:00:01Z'),
  ('d5f2a6c8-3b1e-4c7d-8e90-2b4c6d8e1905', 'd5f2a6c8-3b1e-4c7d-8e90-2b4c6d8e1901', 'blocks', '2026-01-06T00:00:02Z'),
  ('d5f2a6c8-3b1e-4c7d-8e90-2b4c6d8e1904', 'd5f2a6c8-3b1e-4c7d-8e90-2b4c6d8e1901', 'blocks', '2026-01-06T00:00:03Z'),
  ('d5f2a6c8-3b1e-4c7d-8e90-2b4c6d8e1901', 'd5f2a6c8-3b1e-4c7d-8e90-2b4c6d8e1906', 'related', '2026-01-06T00:00:04Z');
