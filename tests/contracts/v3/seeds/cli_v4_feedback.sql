-- Every review run goes first, so the seeded run is the only and latest one.
DELETE FROM feedback_review_runs;
INSERT INTO feedback_review_runs (id, status, dry_run, rows_considered, findings, actions, digest_md, created_at, completed_at)
VALUES ('b4440000-0000-4000-8000-000000000004', 'completed', true, 1, '{}', '{}',
        '# Synthetic orchard feedback', '2026-01-01 00:00:00+00', '2026-01-01 00:00:01+00');
