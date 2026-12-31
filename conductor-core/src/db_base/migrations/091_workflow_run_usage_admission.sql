-- The usage admission decision (JSON) made when the run started or resumed (#3491).
ALTER TABLE workflow_runs ADD COLUMN usage_admission TEXT;
