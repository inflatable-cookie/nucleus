-- Schema 29 drops the Spec 074 sequence tables. Children go first so the
-- foreign keys hold. The lane wake view is rebuilt from runway_loop.sql.
DROP VIEW IF EXISTS lane_wakeup_deliveries;
DROP TABLE IF EXISTS lane_step_leads;
DROP TABLE IF EXISTS checkpoint_checkins;
DROP TABLE IF EXISTS lane_step_wakeups;
DROP TABLE IF EXISTS lane_authorizations;
DROP TABLE IF EXISTS lane_steps;
DROP TABLE IF EXISTS lane_sequence_revisions;
