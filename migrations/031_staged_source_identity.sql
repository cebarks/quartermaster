-- New producers supply server-derived stable subjects before INSERT triggers run.
-- Legacy/raw producers keep their original fallback namespace.
DROP TRIGGER pending_operation_subject_insert;
CREATE TRIGGER pending_operation_subject_insert AFTER INSERT ON pending_operations
BEGIN
    UPDATE pending_operations SET subject_key = CASE
        WHEN NEW.subject_key != '' THEN NEW.subject_key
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
        WHERE existing.id != added.id AND existing.subject_key = added.subject_key
          AND existing.review_policy != added.review_policy
    );
END;
DROP VIEW pending_references;
DROP VIEW pending_subjects;
CREATE VIEW pending_subjects AS
SELECT id AS row_id, CASE
    WHEN subject_key != '' THEN subject_key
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
WHERE json_valid(metadata) AND json_type(metadata,'$.parent_forge_mod_id')='integer'
UNION SELECT id,'mod:url:' || source_url FROM pending_operations WHERE item_type='mod' AND source='url' AND source_url IS NOT NULL
UNION SELECT id,'mod:url:' || json_extract(metadata,'$.installed_target.source_url') FROM pending_operations
WHERE json_valid(metadata) AND json_type(metadata,'$.installed_target.source_url')='text';
