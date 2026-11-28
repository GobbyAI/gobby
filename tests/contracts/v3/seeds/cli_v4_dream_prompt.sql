INSERT INTO prompts (id, name, content, scope, project_id)
VALUES ('b4440000-0000-4000-8000-000000000006', 'memory/dream',
        '{% if candidates %}Review the synthetic orchard memory.{% else %}Review the orchard.{% endif %}',
        'project', '00000000-0000-0000-0000-000000000e2e')
ON CONFLICT (id) DO NOTHING;
