-- Outcome history does not acquire execution ownership. Keep the guard on active claims.
DROP TRIGGER claim_removal_insert;
CREATE TRIGGER claim_removal_insert BEFORE INSERT ON queue_claims
WHEN NEW.status IN ('claimed','started','uncertain')
BEGIN
    SELECT RAISE(ABORT,'subject has an unresolved removal reservation') WHERE EXISTS(
        SELECT 1 FROM pending_references p JOIN active_removal_subjects s USING(subject_key) WHERE p.row_id=NEW.row_id);
END;
