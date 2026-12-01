-- Pin the runner principal: a seq_num past the seeded rows, and fixed timestamps no
-- expiry sweep reaches, so its credential's session stays live.
UPDATE sessions SET seq_num = 900, created_at = '2100-01-01T00:00:00+00:00', updated_at = '2100-01-01T00:00:00+00:00', last_activity = '2100-01-01T00:00:00+00:00' WHERE id = '7651c70b-072f-5d92-9b25-cad72bd680e9';
-- One open task in the case project.
INSERT INTO tasks (id, project_id, title, description, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, created_at, updated_at)
VALUES ('fa0fa239-1c2b-57fd-808e-b856b81644fc', '970d9d4d-c24a-5c46-b33f-798b4ef46f5b', 'Synthetic spawn task', 'Synthetic description.', 2, 'task', 'pending', 'code', 0, 1, '1', '2100-01-01T00:00:00+00:00', '2100-01-01T00:00:00+00:00');
