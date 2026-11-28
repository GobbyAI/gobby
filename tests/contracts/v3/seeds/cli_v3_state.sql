-- Seed only the harness project. Paths derive from its registered checkout.
INSERT INTO machines (id, hostname, owner_user_id)
SELECT '5a4db0c5-0000-4000-8000-00000000c11a', 'cli-sandbox', owner_user_id
FROM machines WHERE id = '21000000-0000-4000-8000-000000000002'
ON CONFLICT (id) DO NOTHING;

INSERT INTO project_checkouts (machine_id, project_id, root_path)
SELECT '5a4db0c5-0000-4000-8000-00000000c11a', project_id, root_path
FROM project_checkouts
WHERE machine_id = '21000000-0000-4000-8000-000000000002'
  AND project_id = '00000000-0000-0000-0000-000000000e2e'
ON CONFLICT (machine_id, project_id) DO NOTHING;

INSERT INTO sessions (id, external_id, machine_id, source, project_id, status,
                      seq_num, model, created_at, updated_at)
VALUES ('a3110000-0000-4000-8000-000000000001', 'synthetic-cli-session',
        '5a4db0c5-0000-4000-8000-00000000c11a', 'codex',
        '00000000-0000-0000-0000-000000000e2e', 'completed',
        31, 'synthetic-cli-model', '2025-01-01T00:00:00Z', '2025-01-01T00:00:00Z')
ON CONFLICT (id) DO NOTHING;

INSERT INTO agent_runs (id, machine_id, parent_session_id, agent_name, provider, status, prompt,
                        created_at, updated_at)
VALUES ('a3110000-0000-4000-8000-000000000002', '5a4db0c5-0000-4000-8000-00000000c11a',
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
FROM project_checkouts WHERE machine_id = '5a4db0c5-0000-4000-8000-00000000c11a'
  AND project_id = '00000000-0000-0000-0000-000000000e2e'
ON CONFLICT (id) DO UPDATE SET agent_session_id = excluded.agent_session_id,
                               machine_id = excluded.machine_id,
                               status = excluded.status;

INSERT INTO clones (id, machine_id, project_id, branch_name, clone_path, status,
                    created_at, updated_at)
SELECT 'a3110000-0000-4000-8000-000000000004', machine_id, project_id,
       'synthetic-clone', root_path || '/synthetic-clone', 'active',
       '2025-01-01T00:00:00Z', '2025-01-01T00:00:00Z'
FROM project_checkouts WHERE machine_id = '5a4db0c5-0000-4000-8000-00000000c11a'
  AND project_id = '00000000-0000-0000-0000-000000000e2e'
ON CONFLICT (id) DO NOTHING;
