-- The cli_v5b fixture rows, all with fixed ids and times:
-- - projects for the projects cases: one that show and the refusals read, a rename target and
--   the name it collides with, one each for delete and purge, the project the plan cwd fixture's
--   marker names (rebind and repair), and a source project for mcp-proxy import-server holding
--   one disabled synthetic server;
-- - the CLI sandbox machine, which the rebind case gives a checkout;
-- - one synthetic MCP server template in the family project, which list-templates and
--   show-template read.
-- Every insert skips a row that exists, so each case that names this seed applies it again
-- without effect. A renamed or soft-deleted row keeps its id, so it is not inserted again.
INSERT INTO projects (id, name, created_at, updated_at)
VALUES
  ('c5b00000-0000-4000-8000-000000000001', 'cli-v5b-project', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
  ('c5b00000-0000-4000-8000-000000000002', 'cli-v5b-other', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
  ('c5b00000-0000-4000-8000-000000000003', 'cli-v5b-rename', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
  ('c5b00000-0000-4000-8000-000000000004', 'cli-v5b-delete', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
  ('c5b00000-0000-4000-8000-000000000005', 'cli-v5b-purge', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
  ('c5b00000-0000-4000-8000-000000000006', 'cli-v5b-source', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
  ('5a4db0c5-0000-4000-8000-00000000c11b', 'cli-v5b-plan-project', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')
ON CONFLICT (id) DO NOTHING;
INSERT INTO machines (id, hostname, owner_user_id)
SELECT '5a4db0c5-0000-4000-8000-00000000c11a', 'cli-sandbox', owner_user_id
FROM machines WHERE id = '21000000-0000-4000-8000-000000000002'
ON CONFLICT (id) DO NOTHING;
INSERT INTO mcp_servers (id, name, project_id, transport, command, args, enabled, description, created_at, updated_at)
VALUES ('c5b00000-0000-4000-8000-000000000010', 'cli-v5b-imported', 'c5b00000-0000-4000-8000-000000000006', 'stdio', 'cli-v5b-absent-command', '[]', FALSE, 'Synthetic imported server.', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')
ON CONFLICT (id) DO NOTHING;
INSERT INTO mcp_server_templates (id, name, project_id, owner, definition, definition_hash, enabled, created_at, updated_at)
VALUES ('c5b00000-0000-4000-8000-000000000020', 'cli-v5b-template', '00000000-0000-0000-0000-000000000e2e', 'user', '{"name": "cli-v5b-template", "description": "Synthetic template.", "version": 1, "transport": "stdio", "command": "cli-v5b-absent-command", "params": [{"name": "region", "description": "Synthetic region.", "choices": ["north", "south"]}]}', 'cli-v5b-template-hash', TRUE, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')
ON CONFLICT (id) DO NOTHING;
