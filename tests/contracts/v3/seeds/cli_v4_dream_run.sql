INSERT INTO memory_dream_runs (id, project_id, status, dry_run, summary, created_at, updated_at)
VALUES ('b4440000-0000-4000-8000-000000000005', '00000000-0000-0000-0000-000000000e2e',
        'completed', true, '{}', '2026-01-01 00:00:00+00', '2026-01-01 00:00:01+00')
ON CONFLICT (id) DO UPDATE SET status = EXCLUDED.status, reverted_at = NULL;
