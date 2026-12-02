INSERT INTO config_store (key, value, source, is_secret, revision)
VALUES (
    'voice.openai_compatible_audio',
    '[{"provider":"synthetic-audio","model":"synthetic-audio-model","url":"http://127.0.0.1:9/v1","transcription_enabled":true,"translation_enabled":false,"timeout_seconds":3}]',
    'e2e-fixture', false, 0
);
