-- A synthetic machine other than the isolated daemon's, which the sandboxed CLI runs as, owns the
-- seeded worktree, so a worktree verb run against it meets the CLI's machine ownership refusal.
-- An assigned worktree moves to that machine's own session, since a worktree's session belongs
-- to the worktree's machine. Applied last; cli_v3_reset.sql removes the foreign machine, its
-- session and the worktree before the next case's seeds.
INSERT INTO machines (id, hostname, owner_user_id)
SELECT 'a3110000-0000-4000-8000-0000000000f1', 'synthetic-foreign-machine', owner_user_id
FROM machines WHERE id = '21000000-0000-4000-8000-000000000002'
ON CONFLICT (id) DO NOTHING;

INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num)
VALUES ('a3110000-0000-4000-8000-0000000000f2', 'synthetic-foreign-session',
        'a3110000-0000-4000-8000-0000000000f1', 'codex',
        '00000000-0000-0000-0000-000000000e2e', 'completed', 34)
ON CONFLICT (id) DO NOTHING;

UPDATE worktrees
SET machine_id = 'a3110000-0000-4000-8000-0000000000f1',
    agent_session_id = CASE WHEN agent_session_id IS NULL THEN NULL
                            ELSE 'a3110000-0000-4000-8000-0000000000f2'::uuid END
WHERE id = 'a3110000-0000-4000-8000-000000000003';
