-- Seed only the harness project. The sandboxed CLI runs as the isolated daemon's machine, which
-- registered the project's checkout at startup, so every row is that machine's and every path
-- derives from its checkout. It follows cli_v3_reset.sql, which removes every row an earlier case
-- or seed left, so no case inherits the path, branch, owner or session an earlier one gave a row.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status,
                      seq_num, model, created_at, updated_at)
VALUES ('a3110000-0000-4000-8000-000000000001', 'synthetic-cli-session',
        '21000000-0000-4000-8000-000000000002', 'codex',
        '00000000-0000-0000-0000-000000000e2e', 'completed',
        31, 'synthetic-cli-model', '2025-01-01T00:00:00Z', '2025-01-01T00:00:00Z')
ON CONFLICT (id) DO NOTHING;

INSERT INTO agent_runs (id, machine_id, parent_session_id, agent_name, provider, status, prompt,
                        created_at, updated_at)
VALUES ('a3110000-0000-4000-8000-000000000002', '21000000-0000-4000-8000-000000000002',
        'a3110000-0000-4000-8000-000000000001', 'synthetic-checkout-agent', 'codex',
        'completed', 'Inspect the synthetic checkout.', '2025-01-01T00:00:00Z',
        '2025-01-01T00:00:00Z')
ON CONFLICT (id) DO NOTHING;

INSERT INTO worktrees (id, machine_id, project_id, branch_name, base_branch, worktree_path,
                       agent_session_id, status, created_at, updated_at)
SELECT 'a3110000-0000-4000-8000-000000000003', machine_id, project_id,
       'synthetic-worktree', 'main', root_path || '/synthetic-worktree',
       'a3110000-0000-4000-8000-000000000001', 'active',
       '2025-01-01T00:00:00Z', '2025-01-01T00:00:00Z'
FROM project_checkouts WHERE machine_id = '21000000-0000-4000-8000-000000000002'
  AND project_id = '00000000-0000-0000-0000-000000000e2e'
ON CONFLICT (id) DO UPDATE SET agent_session_id = excluded.agent_session_id,
                               machine_id = excluded.machine_id,
                               status = excluded.status,
                               branch_name = excluded.branch_name,
                               base_branch = excluded.base_branch,
                               worktree_path = excluded.worktree_path;

INSERT INTO clones (id, machine_id, project_id, branch_name, clone_path, status,
                    created_at, updated_at)
SELECT 'a3110000-0000-4000-8000-000000000004', machine_id, project_id,
       'synthetic-clone', root_path || '/synthetic-clone', 'active',
       '2025-01-01T00:00:00Z', '2025-01-01T00:00:00Z'
FROM project_checkouts WHERE machine_id = '21000000-0000-4000-8000-000000000002'
  AND project_id = '00000000-0000-0000-0000-000000000e2e'
ON CONFLICT (id) DO NOTHING;
