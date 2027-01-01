CREATE TABLE blocked_attempts_by_block (
    date TEXT NOT NULL,
    network_block_id TEXT NOT NULL REFERENCES network_blocks(id) ON DELETE CASCADE,
    attempts_count INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (date, network_block_id)
);

CREATE TABLE blocked_attempts_hourly (
    date TEXT NOT NULL,
    hour INTEGER NOT NULL CHECK (hour >= 0 AND hour <= 23),
    attempts_count INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (date, hour)
);

CREATE TABLE resistance_interventions (
    date TEXT PRIMARY KEY NOT NULL,
    interventions_count INTEGER NOT NULL DEFAULT 0
);
