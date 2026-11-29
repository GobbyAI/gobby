-- Seed for a1_config_secret_delete_referenced: a stored config value that references the
-- seeded secret by name, so the delete answers 409.
INSERT INTO config_store (key, value, source, is_secret, revision)
VALUES ('code_index.nightly_repair_timezone', '"$secret:corpus_a1_ref"', 'e2e-fixture', false, 0);
