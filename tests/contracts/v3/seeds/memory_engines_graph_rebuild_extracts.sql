-- Four memories of the case project with disjoint entity sets, one per pinned extraction page.
-- The rebuild lists a project's memories by updated_at, newest first, so each memory's
-- updated_at fixes the page it is answered with: the newest takes page 0. Each memory is seeded
-- graph-processed, so it is not pending before the rebuild. The rebuild holds each memory
-- before marking it pending, and the background graph queue claims no held memory.
INSERT INTO memories (id, project_id, is_global, memory_type, content, source_type, tags, rationale, created_at, updated_at, deleted_at, dream_action, graph_processed, graph_status) VALUES
('a1e00000-0000-4000-8000-000000000101', '29be1895-0851-50fa-b65e-af3730f8ca97', false, 'fact', 'Qdrant, FalkorDB and PostgreSQL hold the corpus memory stores.', 'user', '[]'::jsonb, 'Recorded by the memory engine corpus.', '2026-01-01 00:00:04+00', '2026-01-01 00:00:04+00', NULL, NULL, true, 'completed'),
('a1e00000-0000-4000-8000-000000000102', '29be1895-0851-50fa-b65e-af3730f8ca97', false, 'fact', 'Redis and SQLite serve the corpus caches.', 'user', '[]'::jsonb, 'Recorded by the memory engine corpus.', '2026-01-01 00:00:03+00', '2026-01-01 00:00:03+00', NULL, NULL, true, 'completed'),
('a1e00000-0000-4000-8000-000000000103', '29be1895-0851-50fa-b65e-af3730f8ca97', false, 'fact', 'Lisbon, Porto and Braga are corpus cities.', 'user', '[]'::jsonb, 'Recorded by the memory engine corpus.', '2026-01-01 00:00:02+00', '2026-01-01 00:00:02+00', NULL, NULL, true, 'completed'),
('a1e00000-0000-4000-8000-000000000104', '29be1895-0851-50fa-b65e-af3730f8ca97', false, 'fact', 'Faro and Coimbra are further corpus cities.', 'user', '[]'::jsonb, 'Recorded by the memory engine corpus.', '2026-01-01 00:00:01+00', '2026-01-01 00:00:01+00', NULL, NULL, true, 'completed');
