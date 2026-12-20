-- Synthetic seed for the backup_tasks cross-lane replay (#26997).
-- Literal rows only: no real names, paths, emails or secrets. Each case loads the blocks
-- it names; a block starts at its "-- block: <name>" line and runs to the next one.

-- block: projects
INSERT INTO projects (id, name) VALUES
    ('5e000000-0000-4000-8000-000000000001', 'replay-primary'),
    ('5e000000-0000-4000-8000-000000000002', 'replay-foreign');

-- block: sessions
INSERT INTO users (id, email, name, password_hash) VALUES
    ('5e000000-0000-4000-8000-0000000000f1', 'replay-owner@example.invalid', 'replay owner', 'unused');
INSERT INTO machines (id, owner_user_id) VALUES
    ('5e000000-0000-4000-8000-0000000000f2', '5e000000-0000-4000-8000-0000000000f1');
INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num, status) VALUES
    ('5e000000-0000-4000-8000-00000000c001', 'replay-creator', '5e000000-0000-4000-8000-0000000000f2', 'claude', '5e000000-0000-4000-8000-000000000001', 1, 'expired'),
    ('5e000000-0000-4000-8000-00000000c002', 'replay-closer', '5e000000-0000-4000-8000-0000000000f2', 'claude', '5e000000-0000-4000-8000-000000000001', 2, 'expired'),
    ('5e000000-0000-4000-8000-00000000c003', 'replay-claimer', '5e000000-0000-4000-8000-0000000000f2', 'claude', '5e000000-0000-4000-8000-000000000001', 3, 'active');

-- block: tasks
INSERT INTO tasks (id, project_id, parent_task_id, title, description, priority, task_type,
                   labels, category, validation_criteria, seq_num, path_cache,
                   created_in_session_id, created_at, updated_at) VALUES
    ('5e000000-0000-4000-8000-0000000a0001', '5e000000-0000-4000-8000-000000000001', NULL,
     'Seed task 1', 'Seed epic', 1, 'epic', '["alpha", "beta"]', NULL, NULL, 1, '1',
     '5e000000-0000-4000-8000-00000000c001',
     TIMESTAMPTZ '2026-03-01 10:00:00+00', TIMESTAMPTZ '2026-03-01 10:00:00.250000+00'),
    ('5e000000-0000-4000-8000-0000000a0002', '5e000000-0000-4000-8000-000000000001',
     '5e000000-0000-4000-8000-0000000a0001',
     'Seed task 2', 'Seed child', 2, 'task', NULL, 'code', 'Child criteria', 2, '1.2',
     '5e000000-0000-4000-8000-00000000c001',
     TIMESTAMPTZ '2026-03-01 10:01:00+00', TIMESTAMPTZ '2026-03-02 09:00:00.123456+00'),
    ('5e000000-0000-4000-8000-0000000a0003', '5e000000-0000-4000-8000-000000000001',
     '5e000000-0000-4000-8000-0000000a0002',
     'Seed task 3', NULL, 3, 'task', '["gamma"]', NULL, 'Grandchild criteria', 3, '1.2.3',
     NULL,
     TIMESTAMPTZ '2026-03-01 10:02:00+00', TIMESTAMPTZ '2026-03-01 10:02:00+00');

INSERT INTO tasks (id, project_id, title, description, priority, task_type, category,
                   validation_criteria, seq_num, path_cache, created_in_session_id,
                   closed_at, closed_reason, closed_in_session_id, closed_commit_sha, commits,
                   review_status, review_feedback, review_fail_count, review_epoch,
                   validation_override_reason, created_at, updated_at) VALUES
    ('5e000000-0000-4000-8000-0000000a0004', '5e000000-0000-4000-8000-000000000001',
     'Seed task 4', 'Seed closed task', 2, 'task', 'code', 'Closed criteria', 5, '5',
     '5e000000-0000-4000-8000-00000000c001',
     TIMESTAMPTZ '2026-03-05 12:30:00.000001+00', 'done',
     '5e000000-0000-4000-8000-00000000c002', '3333333333333333333333333333333333333333',
     '["1111111111111111111111111111111111111111", "2222222222222222222222222222222222222222", "3333333333333333333333333333333333333333"]',
     'valid', 'Seed review feedback', 1, 2, 'Seed override reason',
     TIMESTAMPTZ '2026-03-02 08:00:00+00', TIMESTAMPTZ '2026-03-05 12:30:00.000001+00');

INSERT INTO tasks (id, project_id, title, priority, task_type, validation_criteria, seq_num,
                   path_cache, escalated_at, escalation_reason, is_escalated, created_at,
                   updated_at) VALUES
    ('5e000000-0000-4000-8000-0000000a0005', '5e000000-0000-4000-8000-000000000001',
     'Seed task 5', 1, 'bug', 'Escalated criteria', 6, '6',
     TIMESTAMPTZ '2026-03-06 07:15:30.500000+00', 'Seed escalation reason', true,
     TIMESTAMPTZ '2026-03-03 08:00:00+00', TIMESTAMPTZ '2026-03-06 07:15:30.500000+00');

INSERT INTO tasks (id, project_id, title, priority, task_type, labels, validation_criteria,
                   seq_num, path_cache, hold_state, follow_up_at, created_at, updated_at) VALUES
    ('5e000000-0000-4000-8000-0000000a0006', '5e000000-0000-4000-8000-000000000001',
     'Seed task 6', 4, 'chore', '["deferred-by-user"]', 'Deferred criteria', 8, '8', 'deferred',
     TIMESTAMPTZ '2026-04-01 00:00:00+00',
     TIMESTAMPTZ '2026-03-04 08:00:00+00', TIMESTAMPTZ '2026-03-04 08:00:00.999999+00');

INSERT INTO tasks (id, project_id, title, description, priority, task_type, category,
                   validation_criteria, seq_num, path_cache, created_in_session_id,
                   claimed_by_session_id, start_date, due_date, created_at, updated_at) VALUES
    ('5e000000-0000-4000-8000-0000000a0007', '5e000000-0000-4000-8000-000000000001',
     'Seed task 7', 'Seed claimed task', 2, 'feature', 'code', 'Claimed criteria', 9, '9',
     '5e000000-0000-4000-8000-00000000c003', '5e000000-0000-4000-8000-00000000c003',
     DATE '2026-03-10', DATE '2026-03-20',
     TIMESTAMPTZ '2026-03-07 08:00:00+00', TIMESTAMPTZ '2026-03-08 08:00:00.654321+00'),
    ('5e000000-0000-4000-8000-0000000a0008', '5e000000-0000-4000-8000-000000000001',
     'Seed task 8', 'Seed attested task', 2, 'task', NULL, 'Attested criteria', 10, '10',
     NULL, NULL, NULL, NULL,
     TIMESTAMPTZ '2026-03-08 09:00:00.000007+00', TIMESTAMPTZ '2026-03-09 09:00:00.000007+00'),
    ('5e000000-0000-4000-8000-0000000b0001', '5e000000-0000-4000-8000-000000000002',
     'Foreign task', 'Foreign project task', 2, 'task', NULL, 'Foreign criteria', 1, '1',
     NULL, NULL, NULL, NULL,
     TIMESTAMPTZ '2026-03-01 00:00:00+00', TIMESTAMPTZ '2026-03-01 00:00:00+00');

INSERT INTO task_dependencies (task_id, depends_on, dep_type, created_at) VALUES
    ('5e000000-0000-4000-8000-0000000a0007', '5e000000-0000-4000-8000-0000000a0004', 'blocks',
     TIMESTAMPTZ '2026-03-07 08:00:01+00'),
    ('5e000000-0000-4000-8000-0000000a0007', '5e000000-0000-4000-8000-0000000a0005', 'blocks',
     TIMESTAMPTZ '2026-03-07 08:00:02+00');

INSERT INTO task_comments (id, task_id, author, author_type, body, created_at) VALUES
    ('5e000000-0000-4000-8000-0000000e0001', '5e000000-0000-4000-8000-0000000a0008',
     '5e000000-0000-4000-8000-00000000c001', 'task_attestation',
     '{"kind":"implementation","result":"approved","summary":"Seed attestation","evidence":{"note":"synthetic"},"reference":{"scheme":"git","value":"1111111111111111111111111111111111111111"},"supersedes_id":null,"idempotency_key":null,"id":"5e000000-0000-4000-8000-0000000e0001","task_id":"5e000000-0000-4000-8000-0000000a0008","sequence":1,"session_id":"5e000000-0000-4000-8000-00000000c001","agent_definition":"synthetic-definition","agent_definition_hash":"seed-hash","agent_capabilities":["code"],"created_at":"2026-03-09T09:00:00.000007Z"}',
     TIMESTAMPTZ '2026-03-09 09:00:00.000007+00');

-- block: lww
-- Task 2 is older locally, with its own payload and sequence metadata: the backup payload
-- wins and the local seq_num and path_cache stay. Its local-only edge witnesses how each
-- restore treats edges of a task it rewrites.
UPDATE tasks SET title = 'Local task 2', description = 'Local child', priority = 4,
                 seq_num = 20, path_cache = '1.20',
                 updated_at = TIMESTAMPTZ '2026-03-01 11:00:00+00'
 WHERE id = '5e000000-0000-4000-8000-0000000a0002';
INSERT INTO task_dependencies (task_id, depends_on, dep_type, created_at) VALUES
    ('5e000000-0000-4000-8000-0000000a0002', '5e000000-0000-4000-8000-0000000a0005', 'blocks',
     TIMESTAMPTZ '2026-03-01 11:00:01+00');
-- Task 8 is newer locally with its own payload: the local row wins entirely.
UPDATE tasks SET title = 'Local task 8', description = 'Local attested task', priority = 0,
                 updated_at = TIMESTAMPTZ '2026-12-01 00:00:00+00'
 WHERE id = '5e000000-0000-4000-8000-0000000a0008';
