-- An iPhone can change subscriber or address. Neither a stale logout nor a
-- rejection for a superseded binding may remove the current registration.
CREATE TABLE IF NOT EXISTS apns_installations (
    id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    project_id TEXT NOT NULL,
    subscriber_id TEXT NOT NULL,
    installation_id UUID NOT NULL,
    token TEXT NOT NULL,
    topic TEXT NOT NULL,
    sandbox BOOLEAN NOT NULL,
    sound BOOLEAN NOT NULL DEFAULT true,
    bound_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    refreshed_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    FOREIGN KEY (project_id, subscriber_id) REFERENCES subscribers(project_id, id) ON DELETE CASCADE,
    UNIQUE (project_id, installation_id),
    UNIQUE (project_id, token)
);

CREATE INDEX IF NOT EXISTS apns_installations_subscriber
    ON apns_installations (project_id, subscriber_id);
