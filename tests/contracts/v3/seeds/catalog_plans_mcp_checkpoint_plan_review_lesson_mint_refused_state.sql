-- Finalize the bound round as an approval, the state a lesson-mint checkpoint needs.
UPDATE plan_review_evidence SET finalized_at = '2026-01-03T00:00:00Z', lease_expires_at = NULL, round_result = '{"verdict": "approved", "findings": []}'::jsonb, lesson_mint_status = 'pending' WHERE evidence_id = 'e0b543bd-0a7d-53e3-a743-965f5d3ea289';
