INSERT INTO ingestion.file_versions
    (feed_id,logical_name,sha256,header,received_ns,available_ns,availability)
VALUES ('example','minute',sha256('sample'),'{price}',1,1,'observed');

INSERT INTO ref.backfill (reason, declared_by) VALUES ('initial facts', 'fixture');
INSERT INTO ref.source (source,kind,name)
VALUES ('example','feed','Example'), ('notice','venue','Market notice');
INSERT INTO ref.source_record (source, record_key, retrieved_at)
SELECT 'example', 'minute#' || line, '2024-01-01 00:00Z' FROM generate_series(1,20) line ORDER BY line;
INSERT INTO ref.source_record (source, record_key, retrieved_at)
VALUES ('notice','admission','2024-01-01 00:00Z'), ('notice','currency','2024-02-01 00:00Z');
INSERT INTO ref.resolution
    (subject_kind,subject,method,rule_name,rule_version,outcome,decided_at)
VALUES ('listing','{}','rule','notice','1','linked','2024-01-02 00:00Z'),
       ('series','{}','rule','convention','1','linked','2024-02-02 00:00Z');
INSERT INTO ref.resolution_evidence (resolution_id,source_record_id) VALUES (1,21),(2,22);

INSERT INTO ref.instrument (instrument_id,class) VALUES (10,'share_class'),(11,'share_class');
INSERT INTO ref.identifier (scheme,value,instrument_id,resolution_id)
VALUES ('isin','QZ4417020139',10,1);
INSERT INTO ref.venue (venue_id,mic,mic_type)
VALUES (1,'ZXAA','OPRT'),(2,'ZXAB','SGMT'),(3,'XOFF','OPRT'),(4,'XXXX','OPRT');
INSERT INTO ref.venue_detail (venue_id,mic_type,operating_venue_id,name,resolution_id)
SELECT venue_id,mic_type,CASE WHEN mic_type='SGMT' THEN 1 END,mic,1 FROM ref.venue;
INSERT INTO ref.listing (listing_id,instrument_id,venue_id,quote_currency,resolution_id)
VALUES (20,10,2,'EUR',1),(21,10,2,'USD',1),(22,11,2,'EUR',1);
INSERT INTO ref.listing_period (listing_id,valid,resolution_id)
SELECT listing_id,'[2024-02-01,2025-01-01)',1 FROM ref.listing;
INSERT INTO ref.feed_convention (feed,field,reported,means,resolution_id)
VALUES ('example','currency','GBX','EUR',2), ('example','notation','YIEL','share_class',2);
SET CONSTRAINTS ALL IMMEDIATE;
SET CONSTRAINTS ALL DEFERRED;
