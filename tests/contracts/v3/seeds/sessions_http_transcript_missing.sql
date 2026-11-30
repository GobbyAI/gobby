-- A local session with no transcript path and no archive.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT 'e6b935ad-2925-551f-ab3c-cedde7200ab8', 'sessions_http_transcript_missing/subject', '21000000-0000-4000-8000-000000000002', 'claude', 'a705aab2-7df1-5d45-8b47-41bed66f858e', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
