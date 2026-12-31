-- Copyright 2026 AsterSQL.
-- PG19 Task 10: psql active disconnect rollback fixture.
-- Requires psql variable :pg19_table (or rendered template substitution).
-- DDL statements remain outside explicit transactions (never use psql -1).
CREATE TABLE :pg19_table (id integer PRIMARY KEY, v text);
INSERT INTO :pg19_table (id, v) VALUES (1, 'base');
BEGIN;
INSERT INTO :pg19_table (id, v) VALUES (2, 'uncommitted_disconnect');
SELECT id, v FROM :pg19_table ORDER BY id;
\echo PG19_DISCONNECT_IN_TXN_READY
-- PG19_OUTER_BARRIER: disconnect_in_txn
