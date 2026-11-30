-- Pin the runner principal: a seq_num past the seeded rows, and fixed timestamps no
-- expiry sweep reaches, so its credential's session stays live.
UPDATE sessions SET seq_num = 900, created_at = '2100-01-01T00:00:00+00:00', updated_at = '2100-01-01T00:00:00+00:00', last_activity = '2100-01-01T00:00:00+00:00' WHERE id = 'f39926eb-6a58-52a6-9a88-fe2f699be360';
-- One open task in the case project.
INSERT INTO tasks (id, project_id, title, description, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, created_at, updated_at)
VALUES ('a93eeba4-4a6d-5d40-a07e-03a55fc27895', '5ea5e044-eb44-5fa6-a377-eebbbba3d0c8', 'Synthetic spawn task', 'Synthetic description.', 2, 'task', 'pending', 'code', 0, 1, '1', '2100-01-01T00:00:00+00:00', '2100-01-01T00:00:00+00:00');
