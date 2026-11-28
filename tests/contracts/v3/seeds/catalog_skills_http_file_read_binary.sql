INSERT INTO skills (id, name, description, content, version, license, compatibility, allowed_tools, metadata, source_path, source_type, enabled, always_apply, injection_format, project_id, source, deleted_at, created_at, updated_at) VALUES ('bb5f9abe-26ba-5b95-b53a-4c322722badd', 'syn-a-20fd7bc8d6', 'Synthetic skill a for a corpus case.', '# Synthetic a

Step one.
', '1.0.0', NULL, NULL, NULL, NULL, NULL, 'local', true, false, 'summary', NULL, 'installed', NULL, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO skill_files (id, skill_id, path, file_type, content, content_hash, size_bytes, created_at, updated_at) VALUES ('994e2841-7e2c-5c0a-b6a4-663b348d8556', 'bb5f9abe-26ba-5b95-b53a-4c322722badd', 'pixel.bin', 'binary', 'AAECAwQ=', '700dfe4bfcc9437e7b5470ad8ee34eb0a42fbe85414b8fb011670e00995e505f', 8, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
