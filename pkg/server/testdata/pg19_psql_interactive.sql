-- Copyright 2026 AsterSQL.
-- PG19 Task 11: psql real PTY interactive recovery statement sequence.
-- Executed line-by-line over a real PTY (never via psql -f).
-- DDL statements remain outside explicit transactions (never use psql -1).
CREATE TABLE :pg19_table (id integer PRIMARY KEY, v text);
INSERT INTO :pg19_table (id, v) VALUES (1, 'base'), (2, NULL);
SELECT id, v FROM :pg19_table ORDER BY id;
BEGIN;
UPDATE :pg19_table SET v = 'temporary' WHERE id = 1;
SELECT id, v FROM :pg19_table ORDER BY id;
ROLLBACK;
SELECT id, v FROM :pg19_table ORDER BY id;
BEGIN;
INSERT INTO :pg19_table (id, v) VALUES (3, 'committed');
COMMIT;
SELECT id, v FROM :pg19_table ORDER BY id;
BEGIN;
INSERT INTO :pg19_table (id, v) VALUES (4, 'aborted_interactive');
INSERT INTO :pg19_table (id, v) VALUES (1, 'dup_interactive');
ROLLBACK;
SELECT id, v FROM :pg19_table ORDER BY id;
DROP TABLE :pg19_table;
\q
