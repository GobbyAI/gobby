INSERT INTO projects (id, name)
VALUES ('7e000000-0000-4000-8000-000000000003', 'tasks-read-foreign-branch');

INSERT INTO tasks (
    id, project_id, title, priority, task_type, review_status, category,
    review_fail_count, seq_num, path_cache, created_at, updated_at
)
VALUES (
    '7e000000-0000-4000-8000-0000000000f3', '7e000000-0000-4000-8000-000000000003',
    'Synthetic foreign blocker', 2, 'task', 'pending', 'code', 0, 1, '1',
    '2026-01-05T00:00:00Z', '2026-01-05T00:00:00Z'
);

INSERT INTO task_dependencies (task_id, depends_on, dep_type, created_at)
VALUES (
    'c0c0e512-4a1b-4c2d-8e3f-000000003501', '7e000000-0000-4000-8000-0000000000f3',
    'blocks', '2026-01-05T00:00:00Z'
);
