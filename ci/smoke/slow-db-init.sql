-- Run by the PostgreSQL image against its temporary, socket-only server on the first start
-- (slow-db-init.yaml): it holds that server up for 30 seconds.
SELECT pg_sleep(30);
