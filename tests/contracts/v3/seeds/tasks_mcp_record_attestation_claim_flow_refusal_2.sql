-- The reviewer seat of the case project's team has ended: its agent run completed and its session
-- is gone, so the second stage has no live seat to take the claim.
UPDATE agent_runs SET status = 'completed'
WHERE child_session_id = (SELECT id FROM sessions WHERE external_id = 'tasks_mcp_record_attestation_claim_flow_refusal_2/reviewer');
UPDATE sessions SET status = 'deleted'
WHERE external_id = 'tasks_mcp_record_attestation_claim_flow_refusal_2/reviewer';
