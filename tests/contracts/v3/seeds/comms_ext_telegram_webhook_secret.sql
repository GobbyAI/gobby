-- The startup Telegram channel verifies inbound updates against its webhook secret, which a
-- startup channel row leaves unset. Point it at the run secret that holds the run's static
-- secret token, so the update the recorder signs as it leaves verifies.
UPDATE comms_channels
SET webhook_secret = '$secret:corpus_telegram_webhook_secret'
WHERE id = '5b0c7a1e-3f2d-4c8a-9e61-0c0a0c0a0002';
