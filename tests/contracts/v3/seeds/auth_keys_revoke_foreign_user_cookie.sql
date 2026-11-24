-- One live API key of the case's second user, which the machine owner's session cookie tries to revoke.
-- The user id is the fixed id of the case's user principal seed labelled other.
-- The key hash is the sha256 of a label, not of a key: no plaintext key exists for this row.
INSERT INTO api_keys (id, user_id, machine_id, key_hash, key_hint, label, created_at)
VALUES
  ('6f1d0b2a-7c3e-4a51-9b8d-0a0a0a0a0201', '0e0875f6-b842-5518-911b-ba465da71c08', '21000000-0000-4000-8000-000000000002', '04e1ec605a4acbf950e94579be3a9a550771965ae2ff3a0bc64a02454d76223a', 'frn1', 'Synthetic other user key', '2026-01-01T00:00:00Z');
