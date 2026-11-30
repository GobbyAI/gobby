-- Pin the caller principal: a seq_num past the seeded rows, and fixed timestamps no
-- expiry sweep reaches, so its credential's session stays live.
UPDATE sessions SET seq_num = 900, created_at = '2100-01-01T00:00:00+00:00', updated_at = '2100-01-01T00:00:00+00:00', last_activity = '2100-01-01T00:00:00+00:00' WHERE id = '26442153-d04e-53ac-8950-122242c89b89';
-- One open task in the case project.
INSERT INTO tasks (id, project_id, title, description, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, created_at, updated_at)
VALUES ('f504bc4a-73dc-521e-a436-9be6a76adf63', 'e0f78481-9e06-513e-a429-9c7ee25c1a69', 'Synthetic spawn task', 'Synthetic description.', 2, 'task', 'pending', 'code', 0, 1, '1', '2100-01-01T00:00:00+00:00', '2100-01-01T00:00:00+00:00');
