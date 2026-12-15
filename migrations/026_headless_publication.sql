-- Durable source publication state. This is distinct from convoy_publication:
-- headless publication changes include exclusions, baselines and file-only edits.
CREATE TABLE headless_publication (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    lineage TEXT NOT NULL CHECK (length(lineage) = 32),
    revision INTEGER NOT NULL CHECK (typeof(revision) = 'integer' AND revision >= 0),
    active_id TEXT,
    active_kind TEXT,
    boot_fence TEXT,
    pending_fika_id TEXT,
    activated_fika_id TEXT,
    CHECK ((active_id IS NULL) = (active_kind IS NULL))
);

INSERT INTO headless_publication (id, lineage, revision)
VALUES (1, lower(hex(randomblob(16))), 0);

-- Async update markers are linked to the exact active publication intent that
-- authorized their filesystem effect. NULL is retained only for legacy markers.
ALTER TABLE pending_updates ADD COLUMN publication_id TEXT;
ALTER TABLE pending_updates ADD COLUMN target_constraint_known INTEGER CHECK (target_constraint_known IN (1));
ALTER TABLE pending_updates ADD COLUMN target_mod_version_constraint TEXT;
CREATE UNIQUE INDEX pending_updates_publication_id
    ON pending_updates (publication_id) WHERE publication_id IS NOT NULL;

-- A write intent is deliberately not foreign-keyed to the source rows. It must
-- survive a crash, a rollback, and a partially applied file operation.
CREATE TABLE headless_publication_intents (
    id TEXT PRIMARY KEY,
    lineage TEXT NOT NULL,
    predecessor_revision INTEGER NOT NULL CHECK (predecessor_revision >= 0),
    predecessor_active_id TEXT,
    predecessor_active_kind TEXT,
    target_id TEXT NOT NULL,
    target_kind TEXT NOT NULL,
    before_facts TEXT NOT NULL,
    affected_facts TEXT NOT NULL,
    boot_requirement TEXT,
    stage_path TEXT NOT NULL,
    final_path TEXT NOT NULL,
    stage_identity TEXT NOT NULL,
    receipt_identity TEXT NOT NULL,
    receipt_sha256 TEXT NOT NULL,
    metadata_before TEXT NOT NULL,
    metadata_after TEXT NOT NULL,
    final_facts TEXT,
    retirements TEXT NOT NULL DEFAULT '[]',
    phase TEXT NOT NULL CHECK (phase IN ('intent', 'active', 'sealed')),
    created_at TEXT NOT NULL DEFAULT (datetime('now'))
);

CREATE INDEX headless_publication_intents_phase
    ON headless_publication_intents (phase);

CREATE TABLE headless_retirements (
    lineage TEXT NOT NULL,
    source_path TEXT NOT NULL,
    prior_sha256 TEXT NOT NULL,
    sealed_revision INTEGER NOT NULL CHECK (sealed_revision >= 0),
    role TEXT NOT NULL,
    reason TEXT NOT NULL,
    PRIMARY KEY (lineage, source_path, prior_sha256, sealed_revision)
);

-- The guards intentionally compare every relevant old/new value with IS NOT.
-- Queue/log/notification changes do not advance this source clock.
CREATE TRIGGER headless_mod_insert
AFTER INSERT ON installed_mods
BEGIN
    UPDATE headless_publication SET revision = revision + 1 WHERE id = 1;
END;
CREATE TRIGGER headless_mod_delete
AFTER DELETE ON installed_mods
BEGIN
    UPDATE headless_publication SET revision = revision + 1 WHERE id = 1;
END;
CREATE TRIGGER headless_mod_update
AFTER UPDATE OF id, forge_mod_id, forge_version_id, name, slug, version,
    disabled, installed_at, updated_at, source, source_url, guid, group_id
ON installed_mods
WHEN OLD.id IS NOT NEW.id
  OR OLD.forge_mod_id IS NOT NEW.forge_mod_id
  OR OLD.forge_version_id IS NOT NEW.forge_version_id
  OR OLD.name IS NOT NEW.name
  OR OLD.slug IS NOT NEW.slug
  OR OLD.version IS NOT NEW.version
  OR OLD.disabled IS NOT NEW.disabled
  OR OLD.installed_at IS NOT NEW.installed_at
  OR OLD.updated_at IS NOT NEW.updated_at
  OR OLD.source IS NOT NEW.source
  OR OLD.source_url IS NOT NEW.source_url
  OR OLD.guid IS NOT NEW.guid
  OR OLD.group_id IS NOT NEW.group_id
BEGIN
    UPDATE headless_publication SET revision = revision + 1 WHERE id = 1;
END;

CREATE TRIGGER headless_file_insert
AFTER INSERT ON installed_files
BEGIN
    UPDATE headless_publication SET revision = revision + 1 WHERE id = 1;
END;
CREATE TRIGGER headless_file_delete
AFTER DELETE ON installed_files
BEGIN
    UPDATE headless_publication SET revision = revision + 1 WHERE id = 1;
END;
CREATE TRIGGER headless_file_update
AFTER UPDATE OF id, mod_id, addon_id, file_path, file_hash, file_size, source
ON installed_files
WHEN OLD.id IS NOT NEW.id
  OR OLD.mod_id IS NOT NEW.mod_id
  OR OLD.addon_id IS NOT NEW.addon_id
  OR OLD.file_path IS NOT NEW.file_path
  OR OLD.file_hash IS NOT NEW.file_hash
  OR OLD.file_size IS NOT NEW.file_size
  OR OLD.source IS NOT NEW.source
BEGIN
    UPDATE headless_publication SET revision = revision + 1 WHERE id = 1;
END;

CREATE TRIGGER headless_addon_insert
AFTER INSERT ON installed_addons
BEGIN
    UPDATE headless_publication SET revision = revision + 1 WHERE id = 1;
END;
CREATE TRIGGER headless_addon_delete
AFTER DELETE ON installed_addons
BEGIN
    UPDATE headless_publication SET revision = revision + 1 WHERE id = 1;
END;
CREATE TRIGGER headless_addon_update
AFTER UPDATE OF id, forge_addon_id, parent_mod_id, forge_version_id, name, slug,
    version, disabled, installed_at, updated_at, mod_version_constraint
ON installed_addons
WHEN OLD.id IS NOT NEW.id
  OR OLD.forge_addon_id IS NOT NEW.forge_addon_id
  OR OLD.parent_mod_id IS NOT NEW.parent_mod_id
  OR OLD.forge_version_id IS NOT NEW.forge_version_id
  OR OLD.name IS NOT NEW.name
  OR OLD.slug IS NOT NEW.slug
  OR OLD.version IS NOT NEW.version
  OR OLD.disabled IS NOT NEW.disabled
  OR OLD.installed_at IS NOT NEW.installed_at
  OR OLD.updated_at IS NOT NEW.updated_at
  OR OLD.mod_version_constraint IS NOT NEW.mod_version_constraint
BEGIN
    UPDATE headless_publication SET revision = revision + 1 WHERE id = 1;
END;

CREATE TRIGGER headless_group_insert
AFTER INSERT ON mod_groups
BEGIN
    UPDATE headless_publication SET revision = revision + 1 WHERE id = 1;
END;
CREATE TRIGGER headless_group_delete
AFTER DELETE ON mod_groups
BEGIN
    UPDATE headless_publication SET revision = revision + 1 WHERE id = 1;
END;
CREATE TRIGGER headless_group_update
AFTER UPDATE OF id, name, slug, tier, exclude_headless
ON mod_groups
WHEN OLD.id IS NOT NEW.id
  OR OLD.name IS NOT NEW.name
  OR OLD.slug IS NOT NEW.slug
  OR OLD.tier IS NOT NEW.tier
  OR OLD.exclude_headless IS NOT NEW.exclude_headless
BEGIN
    UPDATE headless_publication SET revision = revision + 1 WHERE id = 1;
END;

CREATE TRIGGER headless_dependency_insert
AFTER INSERT ON mod_dependencies
BEGIN
    UPDATE headless_publication SET revision = revision + 1 WHERE id = 1;
END;
CREATE TRIGGER headless_dependency_delete
AFTER DELETE ON mod_dependencies
BEGIN
    UPDATE headless_publication SET revision = revision + 1 WHERE id = 1;
END;
CREATE TRIGGER headless_dependency_update
AFTER UPDATE OF id, mod_id, depends_on_mod_id, depends_on_forge_id,
    depends_on_name, version_constraint
ON mod_dependencies
WHEN OLD.id IS NOT NEW.id
  OR OLD.mod_id IS NOT NEW.mod_id
  OR OLD.depends_on_mod_id IS NOT NEW.depends_on_mod_id
  OR OLD.depends_on_forge_id IS NOT NEW.depends_on_forge_id
  OR OLD.depends_on_name IS NOT NEW.depends_on_name
  OR OLD.version_constraint IS NOT NEW.version_constraint
BEGIN
    UPDATE headless_publication SET revision = revision + 1 WHERE id = 1;
END;

CREATE TRIGGER headless_rehash_insert
AFTER INSERT ON pending_file_rehashes
BEGIN
    UPDATE headless_publication SET revision = revision + 1 WHERE id = 1;
END;
CREATE TRIGGER headless_rehash_delete
AFTER DELETE ON pending_file_rehashes
BEGIN
    UPDATE headless_publication SET revision = revision + 1 WHERE id = 1;
END;
CREATE TRIGGER headless_rehash_update
AFTER UPDATE OF file_id ON pending_file_rehashes
WHEN OLD.file_id IS NOT NEW.file_id
BEGIN
    UPDATE headless_publication SET revision = revision + 1 WHERE id = 1;
END;

CREATE TRIGGER headless_legacy_hash_insert
AFTER INSERT ON legacy_file_hashes
BEGIN
    UPDATE headless_publication SET revision = revision + 1 WHERE id = 1;
END;
CREATE TRIGGER headless_legacy_hash_delete
AFTER DELETE ON legacy_file_hashes
BEGIN
    UPDATE headless_publication SET revision = revision + 1 WHERE id = 1;
END;
CREATE TRIGGER headless_legacy_hash_update
AFTER UPDATE OF file_id, algorithm, hash ON legacy_file_hashes
WHEN OLD.file_id IS NOT NEW.file_id
  OR OLD.algorithm IS NOT NEW.algorithm
  OR OLD.hash IS NOT NEW.hash
BEGIN
    UPDATE headless_publication SET revision = revision + 1 WHERE id = 1;
END;
