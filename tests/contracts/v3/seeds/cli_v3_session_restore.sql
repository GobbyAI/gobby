-- A session of the isolated daemon's machine, which the sandboxed CLI runs as, whose external id
-- names the transcript archive the CLI home fixture stages.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status,
                      seq_num, model, created_at, updated_at)
VALUES ('a3110000-0000-4000-8000-000000000016', 'cli-fixture-transcript',
        '21000000-0000-4000-8000-000000000002', 'codex',
        '00000000-0000-0000-0000-000000000e2e', 'completed',
        33, 'synthetic-cli-model', '2025-01-01T00:00:00Z', '2025-01-01T00:00:00Z')
ON CONFLICT (id) DO NOTHING;
