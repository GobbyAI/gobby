-- The startup Discord channel verifies inbound interactions against its webhook secret, which a
-- startup channel row leaves unset. Point it at the run secret that holds the daemon's half of
-- the run's Ed25519 signer key, so the request the recorder signs as it leaves verifies.
UPDATE comms_channels
SET webhook_secret = '$secret:corpus_discord_public_key'
WHERE id = '5b0c7a1e-3f2d-4c8a-9e61-0c0a0c0a0003';
