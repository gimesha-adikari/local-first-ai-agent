-- Stage 06-B1b: the person's saved cloud voice settings (server address, model
-- identifier, declared retention, mode, session length and whether the feature
-- is on). No key, audio, reply text or receipt is stored here.
CREATE TABLE cloud_voice_settings (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    settings TEXT NOT NULL CHECK (json_valid(settings))
) STRICT;
