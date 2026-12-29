-- Keep execution/exclusion footprints distinct from installed direct edges.
-- Existing rows retain their original direct evidence; no pins are invented.
DROP VIEW pending_policy_conflicts;
DROP VIEW pending_references;
CREATE VIEW pending_references AS
SELECT row_id,subject_key FROM pending_subjects
UNION SELECT p.id,'mod:forge:' || json_extract(d.value,'$.forge_mod_id')
FROM pending_operations p,json_each(CASE WHEN json_valid(p.metadata) THEN p.metadata ELSE '{}' END,'$.dependencies') d
WHERE d.type='object' AND json_type(d.value,'$.forge_mod_id')='integer'
UNION SELECT p.id,'mod:forge:' || json_extract(d.value,'$.forge_mod_id')
FROM pending_operations p,json_each(CASE WHEN json_valid(p.metadata) THEN p.metadata ELSE '{}' END,'$.dependency_footprint') d
WHERE d.type='object' AND json_type(d.value,'$.forge_mod_id')='integer'
UNION SELECT p.id,'mod:forge:' || d.value
FROM pending_operations p,json_each(CASE WHEN json_valid(p.metadata) THEN p.metadata ELSE '{}' END,'$.queued_for') d
WHERE d.type='integer'
UNION SELECT p.id,'addon:forge:' || d.value
FROM pending_operations p,json_each(CASE WHEN json_valid(p.metadata) THEN p.metadata ELSE '{}' END,'$.queued_for_addons') d
WHERE d.type='integer'
UNION SELECT id,'mod:forge:' || json_extract(metadata,'$.parent_forge_mod_id') FROM pending_operations
WHERE json_valid(metadata) AND json_type(metadata,'$.parent_forge_mod_id')='integer'
UNION SELECT id,'mod:url:' || source_url FROM pending_operations WHERE item_type='mod' AND source='url' AND source_url IS NOT NULL
UNION SELECT id,'mod:url:' || json_extract(metadata,'$.installed_target.source_url') FROM pending_operations
WHERE json_valid(metadata) AND json_type(metadata,'$.installed_target.source_url')='text';

-- References intersect even when the shared mod is already installed and has
-- no pending subject row. Existing insert/update policy triggers use this view.
CREATE VIEW pending_policy_conflicts AS
SELECT DISTINCT a.id AS referencing_row,b.id AS subject_row
FROM pending_references ar JOIN pending_references br USING(subject_key)
JOIN pending_operations a ON a.id=ar.row_id
JOIN pending_operations b ON b.id=br.row_id
WHERE a.id!=b.id AND a.review_policy!=b.review_policy;

CREATE VIEW pending_mod_requirements AS
WITH docs AS (SELECT id,CASE WHEN json_valid(metadata) THEN metadata ELSE '{}' END AS data FROM pending_operations),
pins AS (
 SELECT p.id,CASE WHEN d.type='object' THEN d.value ELSE '{}' END AS data
 FROM docs p,json_each(p.data,'$.dependencies') d
 UNION
 SELECT p.id,CASE WHEN d.type='object' THEN d.value ELSE '{}' END AS data
 FROM docs p,json_each(p.data,'$.dependency_footprint') d
)
SELECT id AS row_id,json_extract(data,'$.forge_mod_id') AS forge_mod_id,
       json_extract(data,'$.version_id') AS version_id,0 AS installed_parent
FROM pins WHERE json_type(data,'$.forge_mod_id')='integer'
UNION SELECT id,json_extract(data,'$.parent_forge_mod_id'),json_extract(data,'$.parent_target.forge_version_id'),1
FROM docs WHERE json_type(data,'$.parent_forge_mod_id')='integer';

CREATE VIEW pending_requirement_conflicts AS
SELECT DISTINCT r.row_id AS requiring_row,t.id AS target_row
FROM pending_mod_requirements r JOIN pending_operations t
 ON t.item_type='mod' AND t.forge_mod_id=r.forge_mod_id AND t.id!=r.row_id
LEFT JOIN installed_mods m ON m.forge_mod_id=r.forge_mod_id AND m.forge_version_id=r.version_id
WHERE r.installed_parent=1 OR t.action='remove' OR r.version_id IS NULL OR t.forge_version_id IS NOT r.version_id
 OR (m.id IS NOT NULL AND json_extract(CASE WHEN json_valid(t.metadata) THEN t.metadata ELSE '{}' END,'$.version') IS NOT m.version);

-- Frozen references remain authoritative if an unsettled claim's pending row
-- is no longer present. The map keys are Forge mod IDs, never add-on IDs.
CREATE VIEW active_queue_references AS
WITH claims AS (SELECT attempt_id,row_id,subject_key,CASE WHEN json_valid(frozen) THEN frozen ELSE '{}' END AS data
 FROM queue_claims WHERE status IN ('claimed','started','uncertain'))
SELECT attempt_id,row_id,subject_key FROM claims
UNION SELECT c.attempt_id,c.row_id,'mod:forge:' || r.key
FROM claims c,json_each(c.data,'$.related_installed') r
UNION SELECT c.attempt_id,c.row_id,'addon:forge:' || r.value
FROM claims c,json_each(CASE WHEN json_valid(json_extract(c.data,'$.metadata')) THEN json_extract(c.data,'$.metadata') ELSE '{}' END,'$.queued_for_addons') r
WHERE r.type='integer';

CREATE TRIGGER pending_requirement_insert AFTER INSERT ON pending_operations
BEGIN
 SELECT RAISE(ABORT,'queued target conflicts with a pending prerequisite or installed parent') WHERE EXISTS(
  SELECT 1 FROM pending_requirement_conflicts WHERE requiring_row=NEW.id OR target_row=NEW.id);
 SELECT RAISE(ABORT,'queued graph overlaps an unresolved execution claim') WHERE EXISTS(
  SELECT 1 FROM pending_references r JOIN active_queue_references c USING(subject_key) WHERE r.row_id=NEW.id);
END;
-- Retiring owners cannot introduce an existing legacy conflict. Still refuse
-- new requirements/owners, changed targets/policies, and any unsettled claim.
DROP TRIGGER pending_policy_link_update;
CREATE TRIGGER pending_policy_link_update AFTER UPDATE OF metadata,action,forge_mod_id,forge_addon_id,forge_version_id,subject_key,item_type,review_policy,source,source_url ON pending_operations
WHEN NEW.review_policy IS NOT OLD.review_policy
 OR NEW.item_type IS NOT OLD.item_type
 OR NEW.action IS NOT OLD.action
 OR NEW.forge_mod_id IS NOT OLD.forge_mod_id
 OR NEW.forge_addon_id IS NOT OLD.forge_addon_id
 OR NEW.forge_version_id IS NOT OLD.forge_version_id
 OR NEW.subject_key IS NOT OLD.subject_key
 OR NEW.source IS NOT OLD.source
 OR NEW.source_url IS NOT OLD.source_url
 OR json_remove(CASE WHEN json_valid(NEW.metadata) THEN NEW.metadata ELSE '{}' END,'$.queued_for','$.queued_for_addons') IS NOT json_remove(CASE WHEN json_valid(OLD.metadata) THEN OLD.metadata ELSE '{}' END,'$.queued_for','$.queued_for_addons')
 OR EXISTS (
  SELECT 'mod',value,type FROM json_each(CASE WHEN json_valid(NEW.metadata) THEN NEW.metadata ELSE '{}' END,'$.queued_for')
  UNION SELECT 'addon',value,type FROM json_each(CASE WHEN json_valid(NEW.metadata) THEN NEW.metadata ELSE '{}' END,'$.queued_for_addons')
  EXCEPT SELECT 'mod',value,type FROM json_each(CASE WHEN json_valid(OLD.metadata) THEN OLD.metadata ELSE '{}' END,'$.queued_for')
  EXCEPT SELECT 'addon',value,type FROM json_each(CASE WHEN json_valid(OLD.metadata) THEN OLD.metadata ELSE '{}' END,'$.queued_for_addons'))
BEGIN
 SELECT RAISE(ABORT,'queue dependency belongs to another review policy') WHERE EXISTS(
  SELECT 1 FROM pending_policy_conflicts WHERE referencing_row=NEW.id OR subject_row=NEW.id);
END;
CREATE TRIGGER pending_requirement_update AFTER UPDATE OF metadata,action,forge_mod_id,forge_addon_id,forge_version_id,subject_key,item_type,review_policy,source,source_url ON pending_operations
BEGIN
 SELECT RAISE(ABORT,'queued target conflicts with a pending prerequisite or installed parent') WHERE (NEW.review_policy IS NOT OLD.review_policy
 OR NEW.item_type IS NOT OLD.item_type
 OR NEW.action IS NOT OLD.action
 OR NEW.forge_mod_id IS NOT OLD.forge_mod_id
 OR NEW.forge_addon_id IS NOT OLD.forge_addon_id
 OR NEW.forge_version_id IS NOT OLD.forge_version_id
 OR NEW.subject_key IS NOT OLD.subject_key
 OR NEW.source IS NOT OLD.source
 OR NEW.source_url IS NOT OLD.source_url
 OR json_remove(CASE WHEN json_valid(NEW.metadata) THEN NEW.metadata ELSE '{}' END,'$.queued_for','$.queued_for_addons') IS NOT json_remove(CASE WHEN json_valid(OLD.metadata) THEN OLD.metadata ELSE '{}' END,'$.queued_for','$.queued_for_addons')
 OR EXISTS (
  SELECT 'mod',value,type FROM json_each(CASE WHEN json_valid(NEW.metadata) THEN NEW.metadata ELSE '{}' END,'$.queued_for')
  UNION SELECT 'addon',value,type FROM json_each(CASE WHEN json_valid(NEW.metadata) THEN NEW.metadata ELSE '{}' END,'$.queued_for_addons')
  EXCEPT SELECT 'mod',value,type FROM json_each(CASE WHEN json_valid(OLD.metadata) THEN OLD.metadata ELSE '{}' END,'$.queued_for')
  EXCEPT SELECT 'addon',value,type FROM json_each(CASE WHEN json_valid(OLD.metadata) THEN OLD.metadata ELSE '{}' END,'$.queued_for_addons'))) AND EXISTS(
  SELECT 1 FROM pending_requirement_conflicts WHERE requiring_row=NEW.id OR target_row=NEW.id);
 SELECT RAISE(ABORT,'queued graph overlaps an unresolved execution claim') WHERE EXISTS(
  SELECT 1 FROM pending_references r JOIN active_queue_references c USING(subject_key) WHERE r.row_id=NEW.id);
END;
