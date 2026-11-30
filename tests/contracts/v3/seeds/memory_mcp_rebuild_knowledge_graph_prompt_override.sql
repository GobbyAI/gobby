-- One graph-processed memory of the case project, answered with the pinned extraction pages,
-- and a global override of the relation prompt holding a conditional block, which the
-- rebuild renders for the extracted entities.
INSERT INTO memories (id, project_id, is_global, memory_type, content, source_type, tags, rationale, created_at, updated_at, deleted_at, dream_action, graph_processed, graph_status) VALUES ('3464ce2f-2f4f-5a00-8a06-061f284a74f0', '4c802f5e-50f9-5978-97dd-5fa9ecc68f3f', false, 'fact', 'Qdrant and FalkorDB hold the corpus memory stores.', 'user', '[]'::jsonb, 'Recorded by the memory corpus.', '2026-01-01 00:00:00+00', '2026-01-01 00:00:00+00', NULL, NULL, true, 'completed');
INSERT INTO prompts (id, name, description, content, scope, project_id) VALUES ('ef07e4b0-c421-5178-8ee3-cba5cb166748', 'memory/extract_relations', 'Corpus override', 'Corpus relation extraction override.
{% if entities %}Entities: {{ entities }}{% else %}No entities were extracted.{% endif %}
Content: {{ content }}
Return a JSON object holding a relations array.', 'global', NULL) ON CONFLICT DO NOTHING;
