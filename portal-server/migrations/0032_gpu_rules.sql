-- Request rules, tags and the entitlement to ask for plans (DESIGN §11.2, v0.34).
--
-- The longest plan and the threshold for approving on its own become the request rules: items
-- team admins tick, each a number about what is asked for against a limit. What is over a ticked
-- reject item is turned down; else what is within every ticked accept item (at least one) is
-- approved on its own; else it waits. Each team gets the items that do what its settings did; a
-- plan with no end is neither too long nor short enough, as before. A new team gets the defaults.
-- {"reject": {"days": 28}, "accept": {"days": 2, "gpus": 2, "conflicts": 0}}
ALTER TABLE teams ADD COLUMN gpu_rules TEXT NOT NULL DEFAULT '{"reject":{"days":14},"accept":{}}';

UPDATE teams SET gpu_rules = json_object(
  'reject', json_object('days', gpu_max_days),
  'accept', CASE
    WHEN gpu_auto_gpus IS NULL OR gpu_auto_days IS NULL THEN json_object()
    ELSE json_object('days', gpu_auto_days, 'gpus', gpu_auto_gpus, 'conflicts', 0)
  END);

ALTER TABLE teams DROP COLUMN gpu_max_days;
ALTER TABLE teams DROP COLUMN gpu_auto_gpus;
ALTER TABLE teams DROP COLUMN gpu_auto_days;

-- Tags the rules count by (JSON arrays of names); none at first.
ALTER TABLE gpus ADD COLUMN tags TEXT NOT NULL DEFAULT '[]';
ALTER TABLE gpu_requests ADD COLUMN tags TEXT NOT NULL DEFAULT '[]';

-- What a member may do for the group besides what being a member gives: `plans`, asking for its
-- plans and looking after them as its owner and admins do. Only members: leaving takes it away.
CREATE TABLE group_entitlements (
  group_id     INTEGER NOT NULL,
  user_id      INTEGER NOT NULL,
  entitlement  TEXT NOT NULL CHECK (entitlement IN ('plans')),
  PRIMARY KEY (group_id, user_id, entitlement),
  FOREIGN KEY (group_id, user_id) REFERENCES group_members (group_id, user_id) ON DELETE CASCADE
) STRICT;
