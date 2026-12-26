-- 0086: saved funnels keep their rules, not just their steps.
--
-- `options` holds the step order, conversion window, exclusions, filter and
-- breakdown (`sauron_db::funnel::def::FunnelOptions`). `{}` means every
-- default, which is what funnels saved before this get.
--
-- `steps` keeps its column: an element may now be an object as well as a plain
-- event name, and both spellings are read.
ALTER TABLE saved_funnels ADD COLUMN options JSONB NOT NULL DEFAULT '{}'::jsonb;
