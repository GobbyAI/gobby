-- The cli_v1b secrets fixture with one synthetic global secret. Only its metadata is read by the
-- list, get and delete verbs, so its stored value is a placeholder and never a ciphertext.
DELETE FROM secrets WHERE name LIKE 'cli\_v1b\_%';
INSERT INTO secrets (id, name, encrypted_value, category, description, project_id, created_at, updated_at)
VALUES ('b1b00000-0000-4000-8000-000000000101', 'cli_v1b_seeded', 'synthetic-placeholder', 'general',
        'Synthetic CLI seeded entry', '00000000-0000-0000-0000-000000000002',
        '2026-01-01 00:00:00+00', '2026-01-01 00:00:00+00');
