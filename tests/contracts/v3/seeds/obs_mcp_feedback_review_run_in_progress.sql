-- One unreviewed feedback row of a session in the case project, and a run still running, so no batch is admitted.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, created_at, updated_at)
VALUES
  ('0b5f0000-0000-4000-8000-000000000e01', 'obs_mcp_feedback_review_run_in_progress/seeded', '21000000-0000-4000-8000-000000000002', 'claude', '4f03d852-b967-516e-b09e-3f2723bd3bf8', 'active', 7, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')
ON CONFLICT (id) DO NOTHING;
INSERT INTO session_feedback (id, session_id, source, kind, evidence, impact, frequency, reviewed, created_at)
VALUES
  ('0b5f0000-0000-4000-8000-000000000e11', '0b5f0000-0000-4000-8000-000000000e01', 'survey', 'friction', 'synthetic evidence e11', 'synthetic impact', 'repeated', false, '2026-08-01T12:00:00+00:00');
INSERT INTO feedback_review_runs (id, status, dry_run, rows_considered, created_at, observations)
VALUES ('0b5f0000-0000-4000-8000-000000000ea1', 'running', false, 0, '2026-08-01T13:00:00+00:00', '[]');
