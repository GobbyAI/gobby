INSERT INTO skills (id, name, description, content, version, license, compatibility, allowed_tools, metadata, source_path, source_type, enabled, always_apply, injection_format, project_id, source, deleted_at, created_at, updated_at) VALUES ('44053f56-6d2e-5f7a-9712-9efca97308dd', 'syn-a-3c872cbdcf', 'Synthetic skill a for a corpus case.', '# Synthetic a

Step one.
', '1.0.0', NULL, NULL, NULL, NULL, NULL, 'local', true, false, 'summary', NULL, 'installed', NULL, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO skill_files (id, skill_id, path, file_type, content, content_hash, size_bytes, created_at, updated_at) VALUES ('c685f99e-cfa1-56f9-8750-8c0a305b1196', '44053f56-6d2e-5f7a-9712-9efca97308dd', 'scripts/run.js', 'script', 'console.log(''ok'');
', '467ca0720ed2b19bc8810fa4b67f1afa14c81dee32defafdd2b827cb36edf734', 19, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO skill_files (id, skill_id, path, file_type, content, content_hash, size_bytes, created_at, updated_at) VALUES ('14243bbd-c074-5868-8920-afcd38453824', '44053f56-6d2e-5f7a-9712-9efca97308dd', 'scripts/package.json', 'script', '{"name": "synthetic", "version": "1.0.0"}
', '261447b666030e3998f7030a9a7e584da930d425aa8e0a3ff053120f0f6059e5', 42, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO skill_files (id, skill_id, path, file_type, content, content_hash, size_bytes, created_at, updated_at) VALUES ('9b0d2ebe-9ffc-5ea2-8e06-b4214fccbbe8', '44053f56-6d2e-5f7a-9712-9efca97308dd', 'scripts/package-lock.json', 'script', '{"name": "synthetic", "lockfileVersion": 3}
', '3d07885f944b339b5ba9757d3ac3de61147f2aa830e43bec97dceb2551c76d06', 44, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
