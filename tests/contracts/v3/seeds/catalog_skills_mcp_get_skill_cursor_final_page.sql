INSERT INTO skills (
    id, name, description, content, version, source_type, enabled, always_apply,
    injection_format, source, created_at, updated_at
) VALUES (
    '1ef0342b-c4a2-5c1e-8409-1cfc4ccd0020', 'syn-cursor-32', 'Synthetic skill for cursor replay.', E'# Synthetic cursor\n\n' || repeat(E'A synthetic step.\n', 2000),
    '1.0.0', 'local', true, false, 'summary', 'installed',
    '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'
);
