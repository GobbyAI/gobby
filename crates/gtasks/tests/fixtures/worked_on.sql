INSERT INTO users (id, email, name, password_hash)
VALUES ('76244000-0000-4000-8000-000000000001', 'worked-on@example.invalid', 'Fixture user', 'unused');
INSERT INTO machines (id, hostname, owner_user_id)
VALUES ('76244000-0000-4000-8000-000000000002', 'worked-on-host', '76244000-0000-4000-8000-000000000001');
INSERT INTO projects (id, name)
VALUES ('76244000-0000-4000-8000-000000000003', 'Worked-on fixture');
INSERT INTO sessions
    (id, external_id, machine_id, source, project_id, status, seq_num,
     had_edits, message_count, turn_count, tool_call_count)
SELECT id::uuid, external_id, '76244000-0000-4000-8000-000000000002', 'claude',
       '76244000-0000-4000-8000-000000000003', 'active', seq_num, FALSE, 0, 0, 0
FROM (VALUES
    ('76244000-0000-4000-8000-000000000011', 'no-worked-on', 1),
    ('76244000-0000-4000-8000-000000000012', 'one-worked-on', 2),
    ('76244000-0000-4000-8000-000000000013', 'many-worked-on', 3)
) AS fixture(id, external_id, seq_num);
INSERT INTO tasks (id, project_id, title, seq_num, created_at, updated_at)
SELECT id::uuid, '76244000-0000-4000-8000-000000000003', title, seq_num,
       created_at::timestamptz, created_at::timestamptz
FROM (VALUES
    ('76244000-0000-4000-8000-000000000021', 'Earlier link', 1, '2026-01-02T00:00:00Z'),
    ('76244000-0000-4000-8000-000000000022', 'Later link', 2, '2026-01-01T00:00:00Z'),
    ('76244000-0000-4000-8000-000000000023', 'Other session task', 3, '2026-01-03T00:00:00Z')
) AS fixture(id, title, seq_num, created_at);
INSERT INTO session_tasks (session_id, task_id, action, created_at)
VALUES
    ('76244000-0000-4000-8000-000000000011', '76244000-0000-4000-8000-000000000021', 'discovered', '2026-01-04T00:00:00Z'),
    ('76244000-0000-4000-8000-000000000012', '76244000-0000-4000-8000-000000000023', 'worked_on', '2026-01-08T00:00:00Z'),
    ('76244000-0000-4000-8000-000000000013', '76244000-0000-4000-8000-000000000021', 'worked_on', '2026-01-05T00:00:00Z'),
    ('76244000-0000-4000-8000-000000000013', '76244000-0000-4000-8000-000000000022', 'worked_on', '2026-01-06T00:00:00Z'),
    ('76244000-0000-4000-8000-000000000013', '76244000-0000-4000-8000-000000000023', 'discovered', '2026-01-07T00:00:00Z');
