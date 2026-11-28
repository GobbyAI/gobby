DELETE FROM memories WHERE id IN (
  'b4440000-0000-4000-8000-000000000001',
  'b4440000-0000-4000-8000-000000000002'
);
INSERT INTO memories (id, project_id, content, source_type, tags, rationale, created_at, updated_at)
VALUES ('b4440000-0000-4000-8000-000000000001', '00000000-0000-0000-0000-000000000e2e',
        'Synthetic orchard reference.', 'user', '["synthetic-orchard"]',
        'When checking the synthetic orchard inventory.', '2026-01-01 00:00:00+00',
        '2026-01-01 00:00:00+00');
