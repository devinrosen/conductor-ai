-- Claude usage-window readings parsed from `rate_limit_event`s in agent streams (#3489).
-- agent_run_id is SET NULL on delete: a reading is account-wide and outlives its run.
CREATE TABLE IF NOT EXISTS usage_readings (
    id                     TEXT PRIMARY KEY,
    observed_at            TEXT NOT NULL,
    agent_run_id           TEXT REFERENCES agent_runs(id) ON DELETE SET NULL,
    five_hour_utilization  REAL,
    five_hour_resets_at    TEXT,
    seven_day_utilization  REAL,
    seven_day_resets_at    TEXT,
    status                 TEXT,
    raw                    TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_usage_readings_observed_at ON usage_readings(observed_at);
CREATE INDEX IF NOT EXISTS idx_usage_readings_agent_run ON usage_readings(agent_run_id, observed_at);
