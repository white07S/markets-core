-- Each file version's original goes to object storage as a second copy, verified there
-- (market-originals). One row per file version, written with the version in the commit that
-- claims it, so a version never lacks one:
--   landed_on    the landing area's day folder of the original (`<feed>/<landed_on>/<name>`);
--                NULL for a version committed before this migration, until the uploader has
--                found it there
--   put_ns       when the uploader claimed the first PUT, recorded before any PUT is sent: an
--                object found under the key after that must carry the digest in its metadata
--                unless the store returns a SHA-256
--   uploaded_ns  when the remote checksum was verified; object_key is where, set with it
-- A verified upload is final, and so are the landing day and the first PUT once recorded: a
-- landing area's copy may be removed only once its upload is verified, so nothing may
-- unverify it.
CREATE TABLE ingestion.original_uploads (
    file_version_id bigint PRIMARY KEY REFERENCES ingestion.file_versions,
    landed_on date,
    put_ns bigint,
    uploaded_ns bigint,
    object_key text,
    CHECK ((uploaded_ns IS NULL) = (object_key IS NULL)),
    CHECK (uploaded_ns IS NULL OR (put_ns IS NOT NULL AND landed_on IS NOT NULL))
);
CREATE INDEX original_uploads_pending ON ingestion.original_uploads (file_version_id)
    WHERE uploaded_ns IS NULL;

INSERT INTO ingestion.original_uploads (file_version_id)
    SELECT file_version_id FROM ingestion.file_versions;

CREATE FUNCTION ingestion.original_upload_is_final() RETURNS trigger
LANGUAGE plpgsql SET search_path = pg_catalog, pg_temp
AS $$
BEGIN
    IF OLD.uploaded_ns IS NOT NULL
       OR (OLD.put_ns IS NOT NULL AND NEW.put_ns IS DISTINCT FROM OLD.put_ns)
       OR (OLD.landed_on IS NOT NULL AND NEW.landed_on IS DISTINCT FROM OLD.landed_on)
       OR NEW.file_version_id <> OLD.file_version_id THEN
        RAISE EXCEPTION 'the upload of file version % is recorded and does not change', OLD.file_version_id
            USING ERRCODE = 'check_violation';
    END IF;
    RETURN NEW;
END $$;
CREATE TRIGGER original_upload_is_final BEFORE UPDATE ON ingestion.original_uploads
    FOR EACH ROW EXECUTE FUNCTION ingestion.original_upload_is_final();

GRANT SELECT ON ingestion.original_uploads
    TO markets_ingest, markets_read, markets_publish, markets_evict;
GRANT INSERT, UPDATE (landed_on, put_ns, uploaded_ns, object_key) ON ingestion.original_uploads
    TO markets_ingest;
