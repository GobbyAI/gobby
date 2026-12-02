INSERT INTO skills (
    id, name, description, content, version, source_type, enabled, always_apply,
    injection_format, source, created_at, updated_at
) VALUES (
    '08e1d53d-03c3-5746-ae63-84634f8196a1', 'syn-nested-file-1', 'Synthetic skill for nested file replay.',
    E'# Synthetic skill\n\nStep one.\n', '1.0.0', 'local', true, false, 'summary',
    'installed', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'
);

INSERT INTO skill_files (
    id, skill_id, path, file_type, content, content_hash, size_bytes, created_at, updated_at
) VALUES (
    'e8e37e59-57fe-5502-81b6-e49eba654222', '08e1d53d-03c3-5746-ae63-84634f8196a1', 'references/area/guide.md', 'reference', E'# Guide\n\nRead me.\n',
    '59b182de1d2f5d386513db1cf94ea313295b7ff54b7e334601c7425251d19505', 18,
    '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'
);
