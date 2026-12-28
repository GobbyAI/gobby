-- The recorder derives these project IDs from the list and search case names.
INSERT INTO memories (id, project_id, is_global, memory_type, content, source_type,
                      tags, rationale, created_at, updated_at)
SELECT test.memory_id, projects.id, false, 'fact',
       'Private memory belonging to the foreign project fixture', 'user',
       '[]'::jsonb, 'Recorded by the memory corpus.', '2026-01-01 00:00:00+00',
       '2026-01-01 00:00:00+00'
FROM (VALUES
    ('8d731912-e22e-593d-8669-961287f91480'::uuid, '00000000-0000-4000-8000-0000000000bd'::uuid),
    ('bae681b3-6b0d-5957-a43c-a928805864b6'::uuid, '00000000-0000-4000-8000-0000000000be'::uuid)
) AS test(project_id, memory_id)
JOIN projects ON projects.id = test.project_id;
