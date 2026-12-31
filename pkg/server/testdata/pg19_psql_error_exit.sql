-- Copyright 2026 AsterSQL.
-- PG19 Task 9: psql intentional error and ON_ERROR_STOP exit status 3 fixture.
-- Requires psql variable :pg19_table (or rendered template substitution).
-- DDL statements remain outside explicit transactions (never use psql -1).
CREATE TABLE :pg19_table (id integer PRIMARY KEY, v text);
INSERT INTO :pg19_table (id, v) VALUES (1, 'base');
BEGIN;
INSERT INTO :pg19_table (id, v) VALUES (2, 'discard');
INSERT INTO :pg19_table (id, v) VALUES (1, 'dup');
INSERT INTO :pg19_table (id, v) VALUES (3, 'must-not-run');
COMMIT;
\echo PG19_ERROR_EXIT_SHOULD_NOT_EXECUTE
