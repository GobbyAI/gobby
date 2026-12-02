DELETE FROM skills WHERE name = 'synthetic-orchard';
INSERT INTO skills (id, name, description, content, version, enabled, metadata, source_type)
VALUES ('b4440000-0000-4000-8000-000000000003', 'synthetic-orchard',
        'Inspect a synthetic orchard.', 'Check the fixture trees.', '1.0.0', true,
        '{"category":"fixture","tags":["synthetic-orchard"]}', 'local');
