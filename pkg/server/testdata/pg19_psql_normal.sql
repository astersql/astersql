-- Copyright 2026 AsterSQL.
-- PG19 Task 8: psql non-interactive normal script fixture.
-- Requires psql variable :pg19_table (or rendered template substitution).
-- DDL statements remain outside explicit transactions (never use psql -1).
CREATE TABLE :pg19_table (id integer PRIMARY KEY, v text);
INSERT INTO :pg19_table (id, v) VALUES (1, 'base'), (2, NULL);
SELECT id, v FROM :pg19_table ORDER BY id;
BEGIN;
UPDATE :pg19_table SET v = 'temporary' WHERE id = 1;
SELECT id, v FROM :pg19_table ORDER BY id;
ROLLBACK;
SELECT id, v FROM :pg19_table ORDER BY id;
\echo PG19_BARRIER_AFTER_ROLLBACK
-- PG19_OUTER_BARRIER: after_rollback
BEGIN;
INSERT INTO :pg19_table (id, v) VALUES (3, 'committed');
COMMIT;
SELECT id, v FROM :pg19_table ORDER BY id;
\echo PG19_BARRIER_AFTER_COMMIT
-- PG19_OUTER_BARRIER: after_commit
DROP TABLE :pg19_table;
