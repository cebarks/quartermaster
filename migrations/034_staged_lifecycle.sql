-- Exact lifecycle footprints extend (not replace) migration-032 admission.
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
WHERE json_valid(metadata) AND json_type(metadata,'$.installed_target.source_url')='text'
UNION SELECT p.id,d.value FROM pending_operations p,
json_each(CASE WHEN json_valid(p.metadata) THEN p.metadata ELSE '{}' END,'$.affected_subjects') d WHERE d.type='text';

DROP VIEW active_queue_references;
CREATE VIEW active_queue_references AS
WITH claims AS (SELECT attempt_id,row_id,subject_key,CASE WHEN json_valid(frozen) THEN frozen ELSE '{}' END AS data
 FROM queue_claims WHERE status IN ('claimed','started','uncertain'))
SELECT attempt_id,row_id,subject_key FROM claims
UNION SELECT c.attempt_id,c.row_id,'mod:forge:' || r.key
FROM claims c,json_each(c.data,'$.related_installed') r
UNION SELECT c.attempt_id,c.row_id,'addon:forge:' || r.value
FROM claims c,json_each(CASE WHEN json_valid(json_extract(c.data,'$.metadata')) THEN json_extract(c.data,'$.metadata') ELSE '{}' END,'$.queued_for_addons') r
WHERE r.type='integer'
UNION SELECT c.attempt_id,c.row_id,r.value FROM claims c,json_each(c.data,'$.affected_subjects') r WHERE r.type='text';

-- A dependent add-on affects removal exclusion, NOT its unaffected owning mod.
DROP VIEW installed_removal_subjects;
CREATE VIEW installed_removal_subjects AS
SELECT a.root,s.subject_key FROM installed_removal_mods a
JOIN installed_subjects s ON s.kind='mod' AND s.id=a.id
UNION SELECT a.root,s.subject_key FROM installed_removal_mods a
JOIN installed_addons child ON child.parent_mod_id=a.id
JOIN installed_subjects s ON s.kind='addon' AND s.id=child.id
UNION SELECT a.root,s.subject_key FROM installed_removal_mods a
JOIN installed_mods m ON m.id=a.id
JOIN addon_dependencies d ON d.depends_on_mod_id=m.id OR d.depends_on_forge_id=m.forge_mod_id
JOIN installed_subjects s ON s.kind='addon' AND s.id=d.addon_id;

-- Even within one policy, no other queued operation may cross a frozen lifecycle footprint.
CREATE VIEW pending_lifecycle_conflicts AS
SELECT DISTINCT a.id AS lifecycle_row,b.row_id AS other_row FROM pending_operations a
JOIN pending_references ar ON ar.row_id=a.id JOIN pending_references b USING(subject_key)
WHERE a.action IN ('remove','enable','disable') AND a.review_policy='review_required'
 AND json_valid(a.metadata) AND json_type(a.metadata,'$.lifecycle_root')='object' AND a.id!=b.row_id;
CREATE TRIGGER pending_lifecycle_insert AFTER INSERT ON pending_operations BEGIN
 SELECT RAISE(ABORT,'staged lifecycle conflicts with pending work; explicitly unstage first') WHERE EXISTS(
 SELECT 1 FROM pending_lifecycle_conflicts WHERE lifecycle_row=NEW.id OR other_row=NEW.id);
END;
CREATE TRIGGER pending_lifecycle_update AFTER UPDATE ON pending_operations BEGIN
 SELECT RAISE(ABORT,'staged lifecycle conflicts with pending work; explicitly unstage first') WHERE EXISTS(
 SELECT 1 FROM pending_lifecycle_conflicts WHERE lifecycle_row=NEW.id OR other_row=NEW.id);
END;
