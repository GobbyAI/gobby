-- Pin the caller principal: a seq_num past the seeded rows, and fixed timestamps no
-- expiry sweep reaches, so its credential's session stays live.
UPDATE sessions SET seq_num = 900, created_at = '2100-01-01T00:00:00+00:00', updated_at = '2100-01-01T00:00:00+00:00', last_activity = '2100-01-01T00:00:00+00:00' WHERE id = 'c253d4c9-3221-5888-8351-3bf211dd9143';
-- One open task in the case project.
INSERT INTO tasks (id, project_id, title, description, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, created_at, updated_at)
VALUES ('9c64ba9e-b534-5ccf-8f51-5d3550caf739', '5ab7b140-b5af-5b7e-acaa-1fb271088c85', 'Synthetic spawn task', 'Synthetic description.', 2, 'task', 'pending', 'code', 0, 1, '1', '2100-01-01T00:00:00+00:00', '2100-01-01T00:00:00+00:00');
