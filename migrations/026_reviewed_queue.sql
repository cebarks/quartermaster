-- Source describes the artifact; origin and review policy describe authorization.
-- Old binaries must be stopped before this migration (they do not honor policy).
ALTER TABLE pending_operations ADD COLUMN origin TEXT NOT NULL DEFAULT 'legacy'
    CHECK (origin IN ('legacy', 'web', 'cli'));
ALTER TABLE pending_operations ADD COLUMN review_policy TEXT NOT NULL DEFAULT 'review_required'
    CHECK (review_policy IN ('review_required', 'cli_automatic'));
ALTER TABLE pending_operations ADD COLUMN subject_key TEXT NOT NULL DEFAULT '';
ALTER TABLE pending_operations ADD COLUMN artifact_sha256 TEXT
    CHECK (artifact_sha256 IS NULL OR (length(artifact_sha256) = 64 AND artifact_sha256 NOT GLOB '*[^0-9a-f]*'));
ALTER TABLE pending_operations ADD COLUMN artifact_size INTEGER
    CHECK (artifact_size IS NULL OR artifact_size >= 0);

-- Captured at admission, never replaced by a later dashboard read. Legacy rows
-- without a captured artifact remain blocked; execution must rehash the bytes.
CREATE TRIGGER pending_operation_artifact_immutable
BEFORE UPDATE OF artifact_sha256, artifact_size, archive_path ON pending_operations
WHEN OLD.artifact_sha256 IS NOT NULL AND (
    OLD.artifact_sha256 IS NOT NEW.artifact_sha256
    OR OLD.artifact_size IS NOT NEW.artifact_size
    OR OLD.archive_path IS NOT NEW.archive_path
)
BEGIN
    SELECT RAISE(ABORT, 'captured queue artifact is immutable; unstage first');
END;

-- Durable submissions are single-use, including failed and ambiguous submissions.
CREATE TABLE queue_attempts (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    scope TEXT NOT NULL,
    digest TEXT NOT NULL UNIQUE
);
CREATE TABLE queue_claims (
    attempt_id INTEGER NOT NULL REFERENCES queue_attempts(id),
    row_id INTEGER NOT NULL,
    ordinal INTEGER NOT NULL,
    subject_key TEXT NOT NULL,
    archive_path TEXT NOT NULL,
    frozen TEXT NOT NULL,
    required_rows TEXT NOT NULL,
    status TEXT NOT NULL CHECK(status IN ('claimed','started','uncertain','applied','failed','blocked')),
    reason TEXT NOT NULL DEFAULT '',
    evidence TEXT,
    PRIMARY KEY(attempt_id, row_id)
);
CREATE UNIQUE INDEX queue_active_row ON queue_claims(row_id)
    WHERE status IN ('claimed','started','uncertain');
CREATE UNIQUE INDEX queue_active_subject ON queue_claims(subject_key)
    WHERE status IN ('claimed','started','uncertain');
CREATE TRIGGER pending_active_update BEFORE UPDATE ON pending_operations
WHEN EXISTS (SELECT 1 FROM queue_claims WHERE row_id=OLD.id AND status IN ('claimed','started','uncertain'))
BEGIN SELECT RAISE(ABORT, 'queue row has an unresolved execution claim'); END;
CREATE TRIGGER pending_active_delete BEFORE DELETE ON pending_operations
WHEN EXISTS (SELECT 1 FROM queue_claims WHERE row_id=OLD.id AND status IN ('claimed','started','uncertain'))
BEGIN SELECT RAISE(ABORT, 'queue row has an unresolved execution claim'); END;
CREATE TRIGGER pending_active_insert AFTER INSERT ON pending_operations
WHEN EXISTS (SELECT 1 FROM queue_claims c WHERE c.status IN ('claimed','started','uncertain') AND
    (c.archive_path=NEW.archive_path OR c.subject_key=NEW.subject_key OR
     (NEW.item_type='mod' AND c.subject_key='mod:forge:' || NEW.forge_mod_id)))
BEGIN SELECT RAISE(ABORT, 'queue subject or artifact has an unresolved execution claim'); END;

-- NULL Forge IDs are not an identity. Preserve an opaque row identity whenever
-- legacy data does not supply a stable, sourced identity; never infer from names.
UPDATE pending_operations SET subject_key = CASE
    WHEN item_type = 'addon' AND forge_addon_id IS NOT NULL
        THEN 'addon:forge:' || forge_addon_id
    WHEN item_type = 'mod' AND forge_mod_id IS NOT NULL
        THEN 'mod:forge:' || forge_mod_id
    WHEN item_type = 'mod' AND source = 'url' AND source_url IS NOT NULL
        THEN 'mod:url:' || source_url
    ELSE 'legacy:row:' || id
END;

CREATE TRIGGER pending_operation_identity_immutable
BEFORE UPDATE OF origin, review_policy, subject_key, item_type, forge_mod_id, forge_addon_id, source, source_url ON pending_operations
WHEN OLD.origin IS NOT NEW.origin
  OR OLD.review_policy IS NOT NEW.review_policy
  OR (OLD.subject_key != '' AND OLD.subject_key IS NOT NEW.subject_key)
  OR OLD.item_type IS NOT NEW.item_type
  OR OLD.forge_mod_id IS NOT NEW.forge_mod_id
  OR OLD.forge_addon_id IS NOT NEW.forge_addon_id
  OR OLD.source IS NOT NEW.source
  OR OLD.source_url IS NOT NEW.source_url
BEGIN
    SELECT RAISE(ABORT, 'queue identity and review policy are immutable; unstage first');
END;

CREATE TRIGGER pending_operation_subject_insert
AFTER INSERT ON pending_operations
BEGIN
    UPDATE pending_operations SET subject_key = CASE
        WHEN NEW.item_type = 'addon' AND NEW.forge_addon_id IS NOT NULL
            THEN 'addon:forge:' || NEW.forge_addon_id
        WHEN NEW.item_type = 'mod' AND NEW.forge_mod_id IS NOT NULL
            THEN 'mod:forge:' || NEW.forge_mod_id
        WHEN NEW.item_type = 'mod' AND NEW.source = 'url' AND NEW.source_url IS NOT NULL
            THEN 'mod:url:' || NEW.source_url
        ELSE 'legacy:row:' || NEW.id
    END WHERE id = NEW.id;
    SELECT RAISE(ABORT, 'queue subject belongs to another review policy')
    WHERE EXISTS (
        SELECT 1 FROM pending_operations AS existing
        JOIN pending_operations AS added ON added.id = NEW.id
        WHERE existing.id != added.id
          AND existing.subject_key = added.subject_key
          AND existing.review_policy != added.review_policy
    );
END;

-- Removal ownership spans filesystem work without holding a SQLite transaction.
-- Reserved/uncertain records never expire; only the owning execution can retire one.
CREATE TABLE queue_removals (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    row_id INTEGER,
    status TEXT NOT NULL CHECK(status IN ('reserved','uncertain','applied')),
    reason TEXT NOT NULL DEFAULT 'removal reserved; interrupted work requires reconciliation'
);
CREATE TABLE queue_removal_subjects (
    removal_id INTEGER NOT NULL REFERENCES queue_removals(id),
    subject_key TEXT NOT NULL,
    PRIMARY KEY(removal_id, subject_key)
);
CREATE VIEW active_removal_subjects AS
SELECT s.removal_id,s.subject_key FROM queue_removal_subjects s
JOIN queue_removals r ON r.id=s.removal_id WHERE r.status IN ('reserved','uncertain');

-- Local IDs and Forge IDs (including mod vs addon) are separate namespaces.
CREATE VIEW installed_subjects AS
SELECT 'mod' AS kind,id,'mod:local:' || id AS subject_key FROM installed_mods
UNION SELECT 'mod',id,'mod:forge:' || forge_mod_id FROM installed_mods WHERE forge_mod_id IS NOT NULL
UNION SELECT 'mod',id,'mod:url:' || source_url FROM installed_mods WHERE source='url' AND source_url IS NOT NULL
UNION SELECT 'addon',id,'addon:local:' || id FROM installed_addons
UNION SELECT 'addon',id,'addon:forge:' || forge_addon_id FROM installed_addons;
CREATE VIEW installed_removal_mods AS
WITH RECURSIVE affected(root,id) AS (
    SELECT id,id FROM installed_mods
    UNION
    SELECT a.root,d.mod_id FROM affected a JOIN installed_mods m ON m.id=a.id
    JOIN mod_dependencies d ON d.depends_on_mod_id=m.id
        OR (m.forge_mod_id IS NOT NULL AND d.depends_on_forge_id=m.forge_mod_id)
)
SELECT root,id FROM affected;
CREATE VIEW installed_removal_subjects AS
SELECT a.root,s.subject_key FROM installed_removal_mods a
JOIN installed_subjects s ON s.kind='mod' AND s.id=a.id
UNION SELECT a.root,s.subject_key FROM installed_removal_mods a
JOIN installed_addons child ON child.parent_mod_id=a.id
JOIN installed_subjects s ON s.kind='addon' AND s.id=child.id;
CREATE VIEW pending_subjects AS
SELECT id AS row_id,CASE
    WHEN item_type='mod' AND forge_mod_id IS NOT NULL THEN 'mod:forge:' || forge_mod_id
    WHEN item_type='addon' AND forge_addon_id IS NOT NULL THEN 'addon:forge:' || forge_addon_id
    WHEN item_type='mod' AND source='url' AND source_url IS NOT NULL THEN 'mod:url:' || source_url
    ELSE 'legacy:row:' || id END AS subject_key FROM pending_operations;
CREATE VIEW pending_references AS
SELECT row_id,subject_key FROM pending_subjects
UNION SELECT p.id,'mod:forge:' || json_extract(d.value,'$.forge_mod_id')
FROM pending_operations p,json_each(CASE WHEN json_valid(p.metadata) THEN p.metadata ELSE '{}' END,'$.dependencies') d
WHERE d.type='object' AND json_type(d.value,'$.forge_mod_id')='integer'
UNION SELECT p.id,'mod:forge:' || d.value
FROM pending_operations p,json_each(CASE WHEN json_valid(p.metadata) THEN p.metadata ELSE '{}' END,'$.queued_for') d
WHERE d.type='integer'
UNION SELECT id,'mod:forge:' || json_extract(metadata,'$.parent_forge_mod_id') FROM pending_operations
WHERE json_valid(metadata) AND json_type(metadata,'$.parent_forge_mod_id')='integer';
CREATE VIEW pending_removal_subjects AS
SELECT p.id AS row_id,s.subject_key FROM pending_operations p
JOIN installed_mods m ON p.item_type='mod' AND p.forge_mod_id=m.forge_mod_id
JOIN installed_removal_subjects s ON s.root=m.id WHERE p.action='remove'
UNION SELECT p.id,s.subject_key FROM pending_operations p
JOIN installed_addons a ON p.item_type='addon' AND p.forge_addon_id=a.forge_addon_id
JOIN installed_subjects s ON s.kind='addon' AND s.id=a.id WHERE p.action='remove';
CREATE VIEW pending_policy_conflicts AS
SELECT DISTINCT a.id AS referencing_row,b.id AS subject_row
FROM pending_references ref JOIN pending_operations a ON a.id=ref.row_id
JOIN pending_subjects s ON s.subject_key=ref.subject_key
JOIN pending_operations b ON b.id=s.row_id
WHERE a.id!=b.id AND a.review_policy!=b.review_policy;
CREATE TRIGGER pending_policy_link_insert AFTER INSERT ON pending_operations
BEGIN
    SELECT RAISE(ABORT,'queue dependency belongs to another review policy') WHERE EXISTS(
        SELECT 1 FROM pending_policy_conflicts WHERE referencing_row=NEW.id OR subject_row=NEW.id);
END;
CREATE TRIGGER pending_policy_link_update AFTER UPDATE OF metadata ON pending_operations
BEGIN
    SELECT RAISE(ABORT,'queue dependency belongs to another review policy') WHERE EXISTS(
        SELECT 1 FROM pending_policy_conflicts WHERE referencing_row=NEW.id OR subject_row=NEW.id);
END;
CREATE VIEW queue_removal_conflicts AS
SELECT DISTINCT r.id AS removal_row,p.id AS protected_row FROM pending_operations r
JOIN pending_removal_subjects effects ON effects.row_id=r.id
JOIN pending_references refs ON refs.subject_key=effects.subject_key
JOIN pending_operations p ON p.id=refs.row_id AND p.id!=r.id
WHERE r.review_policy='cli_automatic' AND (p.review_policy='review_required'
    OR EXISTS(SELECT 1 FROM queue_claims c WHERE c.row_id=p.id AND c.status IN ('claimed','started','uncertain')));

CREATE TRIGGER pending_removal_insert AFTER INSERT ON pending_operations
BEGIN
    SELECT RAISE(ABORT,'removal conflicts with protected or claimed work') WHERE EXISTS(
        SELECT 1 FROM queue_removal_conflicts WHERE removal_row=NEW.id OR protected_row=NEW.id);
    SELECT RAISE(ABORT,'subject has an unresolved removal reservation') WHERE EXISTS(
        SELECT 1 FROM pending_references p JOIN active_removal_subjects s USING(subject_key) WHERE p.row_id=NEW.id);
END;
CREATE TRIGGER pending_removal_update BEFORE UPDATE ON pending_operations
BEGIN
    SELECT RAISE(ABORT,'subject has an unresolved removal reservation') WHERE EXISTS(
        SELECT 1 FROM pending_references p JOIN active_removal_subjects s USING(subject_key) WHERE p.row_id=OLD.id);
END;
CREATE TRIGGER pending_removal_updated AFTER UPDATE ON pending_operations
BEGIN
    SELECT RAISE(ABORT,'removal conflicts with protected or claimed work') WHERE EXISTS(
        SELECT 1 FROM queue_removal_conflicts WHERE removal_row=NEW.id OR protected_row=NEW.id);
    SELECT RAISE(ABORT,'subject has an unresolved removal reservation') WHERE EXISTS(
        SELECT 1 FROM pending_references p JOIN active_removal_subjects s USING(subject_key) WHERE p.row_id=NEW.id);
END;
CREATE TRIGGER pending_removal_delete BEFORE DELETE ON pending_operations
BEGIN
    SELECT RAISE(ABORT,'subject has an unresolved removal reservation') WHERE EXISTS(
        SELECT 1 FROM pending_references p JOIN active_removal_subjects s USING(subject_key) WHERE p.row_id=OLD.id);
END;
CREATE TRIGGER claim_removal_insert BEFORE INSERT ON queue_claims
BEGIN
    SELECT RAISE(ABORT,'subject has an unresolved removal reservation') WHERE EXISTS(
        SELECT 1 FROM pending_references p JOIN active_removal_subjects s USING(subject_key) WHERE p.row_id=NEW.row_id);
END;
CREATE TRIGGER claim_pending_removal AFTER INSERT ON queue_claims
WHEN NEW.status IN ('claimed','started','uncertain')
BEGIN
    SELECT RAISE(ABORT,'claim conflicts with pending automatic removal') WHERE EXISTS(
        SELECT 1 FROM queue_removal_conflicts WHERE protected_row=NEW.row_id);
END;
-- A new graph edge/addon cannot enlarge a committed footprint during deletion.
CREATE TRIGGER dependency_removal_insert BEFORE INSERT ON mod_dependencies
BEGIN
    SELECT RAISE(ABORT,'dependency has an unresolved removal reservation') WHERE EXISTS(
        SELECT 1 FROM active_removal_subjects WHERE subject_key IN
        ('mod:local:' || NEW.mod_id,'mod:local:' || NEW.depends_on_mod_id,'mod:forge:' || NEW.depends_on_forge_id));
END;
CREATE TRIGGER dependency_removal_update BEFORE UPDATE ON mod_dependencies
WHEN NEW.mod_id IS NOT OLD.mod_id OR NEW.depends_on_mod_id IS NOT OLD.depends_on_mod_id OR NEW.depends_on_forge_id IS NOT OLD.depends_on_forge_id
BEGIN
    SELECT RAISE(ABORT,'dependency has an unresolved removal reservation') WHERE EXISTS(
        SELECT 1 FROM active_removal_subjects WHERE subject_key IN
        ('mod:local:' || NEW.mod_id,'mod:local:' || NEW.depends_on_mod_id,'mod:forge:' || NEW.depends_on_forge_id))
        AND NOT (NEW.depends_on_mod_id IS NULL AND OLD.depends_on_mod_id IS NOT NULL
            AND NEW.mod_id IS OLD.mod_id AND NEW.depends_on_forge_id IS OLD.depends_on_forge_id);
END;
CREATE TRIGGER addon_removal_insert BEFORE INSERT ON installed_addons
BEGIN
    SELECT RAISE(ABORT,'parent has an unresolved removal reservation') WHERE EXISTS(
        SELECT 1 FROM active_removal_subjects WHERE subject_key IN ('mod:local:' || NEW.parent_mod_id,'addon:forge:' || NEW.forge_addon_id));
END;
CREATE TRIGGER addon_removal_identity BEFORE UPDATE OF parent_mod_id,forge_addon_id ON installed_addons
BEGIN
    SELECT RAISE(ABORT,'addon has an unresolved removal reservation') WHERE EXISTS(
        SELECT 1 FROM active_removal_subjects WHERE subject_key IN ('mod:local:' || NEW.parent_mod_id,'addon:local:' || OLD.id,'addon:forge:' || NEW.forge_addon_id));
END;
CREATE TRIGGER mod_removal_insert BEFORE INSERT ON installed_mods
BEGIN
    SELECT RAISE(ABORT,'mod has an unresolved removal reservation') WHERE EXISTS(
        SELECT 1 FROM active_removal_subjects WHERE subject_key IN ('mod:forge:' || NEW.forge_mod_id,'mod:url:' || NEW.source_url));
END;
CREATE TRIGGER mod_removal_identity BEFORE UPDATE OF forge_mod_id,source_url ON installed_mods
BEGIN
    SELECT RAISE(ABORT,'mod has an unresolved removal reservation') WHERE EXISTS(
        SELECT 1 FROM active_removal_subjects WHERE subject_key IN ('mod:local:' || OLD.id,'mod:forge:' || NEW.forge_mod_id,'mod:url:' || NEW.source_url));
END;
