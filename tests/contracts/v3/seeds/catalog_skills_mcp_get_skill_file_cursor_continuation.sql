INSERT INTO skills (
    id, name, description, content, version, source_type, enabled, always_apply,
    injection_format, source, created_at, updated_at
) VALUES (
    '1ef0342b-c4a2-5c1e-8409-1cfc4ccd0031', 'syn-cursor-49', 'Synthetic skill for cursor replay.', E'# Synthetic cursor\n\nA synthetic step.\n',
    '1.0.0', 'local', true, false, 'summary', 'installed',
    '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'
);

INSERT INTO skill_files (
    id, skill_id, path, file_type, content, content_hash, size_bytes, created_at, updated_at
) VALUES (
    'ec408d30-f93c-549b-9444-e549e6d80031', '1ef0342b-c4a2-5c1e-8409-1cfc4ccd0031', 'references/area/guide.md', 'reference',
    E'# Synthetic reference\n\n' || repeat(E'A synthetic detail.\n', 1600),
    '2d3216c51e6b622ec8d7b3cb07d9a1a3d6dc12a134d1096deee38971f4b0dc9c', 32023, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'
);
