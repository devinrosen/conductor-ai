-- A run failed by a Claude usage limit and when it can resume (#3492).
ALTER TABLE workflow_runs ADD COLUMN resume_after TEXT;
ALTER TABLE workflow_runs ADD COLUMN resume_waiter_pid INTEGER;
ALTER TABLE workflow_runs ADD COLUMN usage_limit_resumes INTEGER NOT NULL DEFAULT 0;
