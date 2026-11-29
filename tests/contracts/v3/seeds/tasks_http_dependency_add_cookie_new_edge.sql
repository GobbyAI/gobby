-- Two open root tasks in the case project and no edge; the request through a signed-in session
-- cookie makes the first depend on the second. The new edge's identity id is the shared counter
-- and is ranked; the dependent task's updated_at is the seed's clock reading, inside the run
-- window, so its bump is ranked.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, created_at, updated_at)
VALUES
  ('c0c0e512-4a1b-4c2d-8e3f-000000006501', 'c82b75d0-4656-5619-aa8a-e722a5cf5c7d', 'Synthetic cookie new edge dependent task', 2, 'task', 'pending', 'docs', 0, 1, '1', NULL, '[]', '2026-01-01T00:00:00Z', now()),
  ('c0c0e512-4a1b-4c2d-8e3f-000000006502', 'c82b75d0-4656-5619-aa8a-e722a5cf5c7d', 'Synthetic cookie new edge blocker task', 2, 'task', 'pending', 'docs', 0, 2, '2', NULL, '[]', '2026-01-02T00:00:00Z', '2026-01-02T00:00:00Z');
