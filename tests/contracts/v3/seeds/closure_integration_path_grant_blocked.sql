-- One open code task in the case project carrying the integration_path_grant label and linking
-- the candidate commit of the outside history; its docs/outside.txt lies outside the seat's synthetic/* grant.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, commits, closed_reason, closed_at, created_at, updated_at)
VALUES
  ('c1050a01-1d2e-4b6a-8c90-5e1f2a3b0020', '2d0b6c68-0589-5646-9d09-9f60311c25fd', 'Synthetic landing vector task', 2, 'task', 'pending', 'code', 0, 1, '1', NULL, '["synthetic-integration_path_grant"]', '["86885e8bc287"]', NULL, NULL, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
