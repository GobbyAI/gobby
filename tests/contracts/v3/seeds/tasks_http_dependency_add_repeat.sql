-- Two open root tasks in the case project, the first already blocked by the second; the request
-- adds the same edge again. The edge's identity id is fixed far above any value the shared
-- daemon's identity counter reaches, so the answer's id is this case's own; the dependent task's
-- updated_at is the seed's clock reading, inside the run window, so its bump is ranked.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, created_at, updated_at)
VALUES
  ('19c6eaf2-7f5d-4a01-82d4-6f8a0b2d1201', 'c4de3a1e-bf2e-5a4a-886d-1ee26eeb6d61', 'Synthetic dependent task', 2, 'task', 'pending', 'docs', 0, 1, '1', NULL, '[]', '2026-01-01T00:00:00Z', now()),
  ('19c6eaf2-7f5d-4a01-82d4-6f8a0b2d1202', 'c4de3a1e-bf2e-5a4a-886d-1ee26eeb6d61', 'Synthetic blocker task', 2, 'task', 'pending', 'docs', 0, 2, '2', NULL, '[]', '2026-01-02T00:00:00Z', '2026-01-02T00:00:00Z');
INSERT INTO task_dependencies (id, task_id, depends_on, dep_type, created_at)
OVERRIDING SYSTEM VALUE
VALUES
  (901201, '19c6eaf2-7f5d-4a01-82d4-6f8a0b2d1201', '19c6eaf2-7f5d-4a01-82d4-6f8a0b2d1202', 'blocks', '2026-01-03T00:00:00Z');
