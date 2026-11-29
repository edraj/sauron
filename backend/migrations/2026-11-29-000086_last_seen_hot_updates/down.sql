-- Restores the three indexes up.sql dropped, with their original definitions
-- and names (migrations 0004, 0056, 0059), and the default fillfactor.
--
-- Plain CREATE INDEX, NOT CONCURRENTLY: diesel runs this file in one
-- transaction and sends it as one multi-statement query, and Postgres refuses
-- CONCURRENTLY in either (see up.sql). Each build therefore holds a SHARE lock
-- -- every write to that table waits -- for the whole build, which on
-- production's tables is minutes, not milliseconds. To revert there, build
-- them by hand first, outside any transaction:
--
--   CREATE INDEX CONCURRENTLY devices_app_last_seen_idx
--       ON devices (app_id, last_seen DESC);
--   CREATE INDEX CONCURRENTLY event_user_env_last_seen_idx
--       ON event_user_environments (app_id, environment_id, last_seen DESC);
--   CREATE INDEX CONCURRENTLY device_env_app_env_idx
--       ON device_environments (app_id, environment_id, last_seen DESC);
--
-- and IF NOT EXISTS below turns each build into a no-op. (Migration 0020's
-- warning about IF NOT EXISTS silently keeping a DIFFERENT index under a taken
-- name applies: check that a hand-built index is valid and has exactly this
-- definition.)
--
-- RESET only changes what new pages get; pages already written at 80% stay
-- that way until the table is rewritten.

ALTER TABLE event_users             RESET (fillfactor);
ALTER TABLE devices                 RESET (fillfactor);
ALTER TABLE event_user_environments RESET (fillfactor);
ALTER TABLE person_releases         RESET (fillfactor);
ALTER TABLE device_environments     RESET (fillfactor);

CREATE INDEX IF NOT EXISTS devices_app_last_seen_idx
    ON devices (app_id, last_seen DESC);
CREATE INDEX IF NOT EXISTS event_user_env_last_seen_idx
    ON event_user_environments (app_id, environment_id, last_seen DESC);
CREATE INDEX IF NOT EXISTS device_env_app_env_idx
    ON device_environments (app_id, environment_id, last_seen DESC);
