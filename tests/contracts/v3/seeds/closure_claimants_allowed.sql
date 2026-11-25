-- An open task carrying the claimants label, claimed by the closer alone.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, closed_reason, closed_at, created_at, updated_at)
VALUES
  ('c1050a01-1d2e-4b6a-8c90-5e1f2a3b0037', 'efe7ffe2-d5ff-5615-ad1d-df63f4cdb473', 'Synthetic closure vector task', 2, 'task', 'pending', 'code', 0, 1, '1', NULL, '["synthetic-claimants"]', NULL, NULL, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO session_tasks (id, session_id, task_id, action, created_at)
OVERRIDING SYSTEM VALUE
VALUES
  (905103, (SELECT id FROM sessions WHERE external_id = 'closure_claimants_allowed/closer'), 'c1050a01-1d2e-4b6a-8c90-5e1f2a3b0037', 'claimed', '2026-01-01T00:00:00Z');
