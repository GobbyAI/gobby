-- Two open root tasks in the case project, the first already blocked by the second; the request
-- through a signed-in session cookie adds the same edge again. The existing edge carries a literal
-- identity id far above any value the shared daemon's identity counter reaches, so the answer's id
-- is this case's own (a new edge would answer a shared counter value). The dependent task's
-- updated_at is the seed's clock reading, inside the run window, so its bump is ranked.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, created_at, updated_at)
VALUES
  ('c0c0e512-4a1b-4c2d-8e3f-000000001601', '7286af33-095a-5b02-b1b1-288dab65f8e2', 'Synthetic cookie dependent task', 2, 'task', 'pending', 'docs', 0, 1, '1', NULL, '[]', '2026-01-01T00:00:00Z', now()),
  ('c0c0e512-4a1b-4c2d-8e3f-000000001602', '7286af33-095a-5b02-b1b1-288dab65f8e2', 'Synthetic cookie blocker task', 2, 'task', 'pending', 'docs', 0, 2, '2', NULL, '[]', '2026-01-02T00:00:00Z', '2026-01-02T00:00:00Z');
INSERT INTO task_dependencies (id, task_id, depends_on, dep_type, created_at)
OVERRIDING SYSTEM VALUE
VALUES
  (901601, 'c0c0e512-4a1b-4c2d-8e3f-000000001601', 'c0c0e512-4a1b-4c2d-8e3f-000000001602', 'blocks', '2026-01-03T00:00:00Z');
