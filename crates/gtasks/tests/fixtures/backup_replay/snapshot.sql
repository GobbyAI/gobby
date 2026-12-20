SELECT jsonb_build_object(
    'tasks', (
        SELECT coalesce(jsonb_agg(to_jsonb(t) ORDER BY t.id), '[]'::jsonb)
          FROM tasks t WHERE t.project_id = $1::text::uuid),
    'dependencies', (
        SELECT coalesce(jsonb_agg(jsonb_build_object(
                   'id', d.id, 'task_id', d.task_id, 'depends_on', d.depends_on,
                   'dep_type', d.dep_type, 'created_at', d.created_at,
                   'after_start', d.created_at >= $2::text::timestamptz)
                 ORDER BY d.task_id, d.depends_on, d.dep_type), '[]'::jsonb)
          FROM task_dependencies d JOIN tasks t ON t.id = d.task_id
         WHERE t.project_id = $1::text::uuid),
    'attestations', (
        SELECT coalesce(jsonb_agg(jsonb_build_object(
                   'id', c.id, 'task_id', c.task_id, 'author', c.author,
                   'author_type', c.author_type, 'body', c.body::jsonb)
                 ORDER BY c.id), '[]'::jsonb)
          FROM task_comments c JOIN tasks t ON t.id = c.task_id
         WHERE t.project_id = $1::text::uuid AND c.author_type = 'task_attestation'))::text
