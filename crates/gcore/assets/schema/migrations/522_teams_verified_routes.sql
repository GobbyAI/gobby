-- The current observation made by authenticated Teams ingress for one destination.
-- A NULL root invalidates the route. Secret revisions carry no credential material.
CREATE TABLE comms_teams_verified_routes (
    channel_id uuid NOT NULL REFERENCES comms_channels(id) ON DELETE CASCADE,
    app_id text NOT NULL,
    conversation_id text NOT NULL,
    service_root text,
    app_secret_id uuid NOT NULL,
    app_secret_updated_at timestamptz NOT NULL,
    password_secret_id uuid NOT NULL,
    password_secret_updated_at timestamptz NOT NULL,
    PRIMARY KEY (channel_id, app_id, conversation_id)
);
