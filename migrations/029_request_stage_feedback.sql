-- Persist only bounded player-safe categories, never raw preparation errors.
ALTER TABLE mod_requests ADD COLUMN stage_failure_kind TEXT
    CHECK(stage_failure_kind IN ('fetch', 'prepare', 'installed_mismatch', 'conflict'));
