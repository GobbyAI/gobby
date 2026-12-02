INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num)
VALUES ('a3110000-0000-4000-8000-000000000015', 'synthetic-worktree-session',
        '21000000-0000-4000-8000-000000000002', 'codex',
        '00000000-0000-0000-0000-000000000e2e', 'completed', 32)
ON CONFLICT (id) DO NOTHING;

UPDATE worktrees
SET machine_id = '21000000-0000-4000-8000-000000000002',
    agent_session_id = 'a3110000-0000-4000-8000-000000000015'
WHERE id = 'a3110000-0000-4000-8000-000000000003';
