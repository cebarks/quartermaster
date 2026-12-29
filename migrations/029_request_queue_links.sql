-- A request's actual target is recorded at admission, never inferred from an
-- installed row or from the latest Forge version during historical migration.
ALTER TABLE mod_requests ADD COLUMN target_version_id INTEGER;
ALTER TABLE mod_requests ADD COLUMN target_version TEXT;
ALTER TABLE mod_requests ADD COLUMN stage_failed INTEGER NOT NULL DEFAULT 0 CHECK(stage_failed IN (0,1));
CREATE TABLE request_queue_links (
    request_id INTEGER PRIMARY KEY REFERENCES mod_requests(id) ON DELETE CASCADE,
    operation_id INTEGER REFERENCES pending_operations(id) ON DELETE SET NULL
);
CREATE INDEX request_queue_operation ON request_queue_links(operation_id);

INSERT INTO request_queue_links(request_id, operation_id)
SELECT r.id, p.id FROM pending_operations p JOIN mod_requests r
    ON r.id = json_extract(CASE WHEN json_valid(p.metadata) THEN p.metadata ELSE '{}' END, '$.request_id')
    AND r.forge_mod_id = p.forge_mod_id
WHERE p.item_type = 'mod' AND p.action = 'install' AND p.source = 'forge'
    AND p.forge_version_id IS NOT NULL
    AND r.status IN ('approved', 'queued')
    AND json_type(CASE WHEN json_valid(p.metadata) THEN p.metadata ELSE '{}' END, '$.request_id') = 'integer'
    AND json_type(CASE WHEN json_valid(p.metadata) THEN p.metadata ELSE '{}' END, '$.version') = 'text'
    AND length(json_extract(CASE WHEN json_valid(p.metadata) THEN p.metadata ELSE '{}' END, '$.version')) > 0;
UPDATE mod_requests SET
    target_version_id = (SELECT p.forge_version_id FROM request_queue_links l JOIN pending_operations p ON p.id=l.operation_id WHERE l.request_id=mod_requests.id),
    target_version = (SELECT json_extract(p.metadata, '$.version') FROM request_queue_links l JOIN pending_operations p ON p.id=l.operation_id WHERE l.request_id=mod_requests.id)
WHERE id IN (SELECT request_id FROM request_queue_links);
INSERT INTO request_status_log(request_id,from_status,to_status,comment)
SELECT id,status,'queued','Recovered identifiable staged target' FROM mod_requests
WHERE status='approved' AND id IN (SELECT request_id FROM request_queue_links);
UPDATE mod_requests SET status='queued'
WHERE status='approved' AND id IN (SELECT request_id FROM request_queue_links);

CREATE TRIGGER request_target_linked BEFORE UPDATE OF target_version_id,target_version,forge_mod_id ON mod_requests
WHEN EXISTS (SELECT 1 FROM request_queue_links WHERE request_id=OLD.id AND operation_id IS NOT NULL)
    AND (OLD.target_version_id IS NOT NEW.target_version_id OR OLD.target_version IS NOT NEW.target_version OR OLD.forge_mod_id IS NOT NEW.forge_mod_id)
BEGIN SELECT RAISE(ABORT, 'unstage before changing a linked request target'); END;

-- Changing the recipients of claimed work changes its fulfillment meaning.
CREATE TRIGGER request_link_claim_insert BEFORE INSERT ON request_queue_links
WHEN EXISTS (SELECT 1 FROM queue_claims WHERE row_id=NEW.operation_id AND status IN ('claimed','started','uncertain'))
BEGIN SELECT RAISE(ABORT, 'request work has an unresolved execution claim'); END;
CREATE TRIGGER request_link_claim_update BEFORE UPDATE ON request_queue_links
WHEN EXISTS (SELECT 1 FROM queue_claims WHERE row_id IN (OLD.operation_id, NEW.operation_id) AND status IN ('claimed','started','uncertain'))
BEGIN SELECT RAISE(ABORT, 'request work has an unresolved execution claim'); END;
CREATE TRIGGER request_link_claim_delete BEFORE DELETE ON request_queue_links
WHEN EXISTS (SELECT 1 FROM queue_claims WHERE row_id=OLD.operation_id AND status IN ('claimed','started','uncertain'))
BEGIN SELECT RAISE(ABORT, 'request work has an unresolved execution claim'); END;
