INSERT INTO skills (
    id, name, description, content, version, source_type, enabled, always_apply,
    injection_format, source, created_at, updated_at
) VALUES (
    '1ef0342b-c4a2-5c1e-8409-1cfc4ccd0033', 'syn-cursor-51', 'Synthetic skill for cursor replay.', E'# Synthetic cursor\n\nA synthetic step.\n',
    '1.0.0', 'local', true, false, 'summary', 'installed',
    '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'
);

INSERT INTO skill_files (
    id, skill_id, path, file_type, content, content_hash, size_bytes, created_at, updated_at
) VALUES (
    'ec408d30-f93c-549b-9444-e549e6d80033', '1ef0342b-c4a2-5c1e-8409-1cfc4ccd0033', 'references/area/guide.md', 'reference',
    E'# Synthetic reference\n\nA synthetic detail.\n',
    'a1db19631a81b326226558063d274fdf4b5ea31903c13a49c611f2cabdfa0141', 43, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'
);
