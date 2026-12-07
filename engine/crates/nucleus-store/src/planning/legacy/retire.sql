-- Schema 29 drops the Spec 074 sequence tables. Children go first so the
-- foreign keys hold. The lane wake view is rebuilt from runway_loop.sql.
-- Unsent Spec 074 wake tells are superseded first, so they never send stale text.
UPDATE project_tell_deliveries SET state=json_quote('Superseded'), retry_at=NULL, command=NULL
WHERE id LIKE 'lane-wakeup-%' AND id NOT LIKE 'lane-wakeup-runway-%'
  AND state=json_quote('Pending');
DROP VIEW IF EXISTS lane_wakeup_deliveries;
DROP TABLE IF EXISTS lane_step_leads;
DROP TABLE IF EXISTS checkpoint_checkins;
DROP TABLE IF EXISTS lane_step_wakeups;
DROP TABLE IF EXISTS lane_authorizations;
DROP TABLE IF EXISTS lane_steps;
DROP TABLE IF EXISTS lane_sequence_revisions;
