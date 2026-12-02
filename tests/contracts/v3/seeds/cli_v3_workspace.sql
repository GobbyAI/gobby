DELETE FROM workspaces
WHERE machine_id = '21000000-0000-4000-8000-000000000002'
  AND name IN ('synthetic-cli-workspace', 'synthetic-workspace');

INSERT INTO workspaces (id, machine_id, ref, name, created_at, updated_at)
VALUES ('a3110000-0000-4000-8000-000000000011', '21000000-0000-4000-8000-000000000002',
        21, 'synthetic-cli-workspace', '2025-01-01T00:00:00Z', '2025-01-01T00:00:00Z');
