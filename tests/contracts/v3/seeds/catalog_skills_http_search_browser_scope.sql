INSERT INTO skills (id, name, description, content, version, metadata, source_type, enabled,
                    always_apply, injection_format, project_id, source, created_at, updated_at)
VALUES
  ('9786b2b2-f06d-576a-963e-94ebc4b0fe48', 'synzscope-search-caller', 'Synthetic scope skill', '# Synthetic scope skill', '1.0.0',
   '{"category":"synthetic-scope-search-caller"}'::jsonb, 'local', TRUE, FALSE, 'summary', 'd0b22cac-d14d-5d14-9904-5fab0eda9c8a', 'project',
   '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
  ('528b7624-603c-5c96-9b50-f5732111c394', 'synzscope-search-global', 'Synthetic scope skill', '# Synthetic scope skill', '1.0.0',
   '{"category":"synthetic-scope-search-global"}'::jsonb, 'local', TRUE, FALSE, 'summary', NULL, 'installed',
   '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
  ('5d9663d9-d6be-5448-b25b-35094a08fa78', 'synzscope-search-peer', 'Synthetic scope skill', '# Synthetic scope skill', '1.0.0',
   '{"category":"synthetic-scope-search-peer"}'::jsonb, 'local', TRUE, FALSE, 'summary', '491e32ae-8afc-5d77-997e-81a26d78c833', 'project',
   '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
