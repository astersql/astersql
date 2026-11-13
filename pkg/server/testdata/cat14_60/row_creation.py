# Copyright 2026 AsterSQL.
"""Independent PG18 catalog creation-XID reference; private disposable cluster."""
import argparse
import os
from pathlib import Path
import runpy
import signal

HERE = Path(__file__).resolve().parent


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--pg-bin', type=Path, required=True)
    args = parser.parse_args()
    factory = runpy.run_path(str(HERE.parent / 'cat14_59/xid_contract.py'))
    libdir = factory['command'](args.pg_bin / 'pg_config', '--libdir')
    os.environ['PG_LIBPQ_LIBRARY'] = str(Path(libdir) / 'libpq.dylib')
    lib = runpy.run_path(str(HERE.parent / 'cat14_50/libpq.py'))
    for sig in (signal.SIGINT, signal.SIGTERM):
        signal.signal(sig, lib['interrupted'])
    query, ddl, connect = (lib[k] for k in ('query', 'ddl', 'connection'))
    with factory['reference_cluster'](args.pg_bin, lib['record']) as (endpoint, version):
        with connect(*endpoint, 'postgres', 'root') as admin:
            assert lib['server_version'](admin) == version
            for sql in ('SHOW server_version_num', 'SHOW server_encoding',
                        'SELECT datcollate,datctype FROM pg_database WHERE datname=current_database()',
                        'SELECT version()'):
                query(admin, sql)
            ddl(admin, 'CREATE ROLE cat60_reader LOGIN')
        with (connect(*endpoint, 'postgres', 'root') as writer,
              connect(*endpoint, 'postgres', 'cat60_reader') as reader):
            def rows(connection, sql, state='I'):
                return query(connection, sql, state=state)[1]

            def catalog(connection, state='I'):
                return [rows(connection, sql, state) for sql in (
                    "SELECT oid,relname,xmin FROM pg_class WHERE relname LIKE 'cat60_%' ORDER BY relname",
                    "SELECT attrelid,attnum,attname,xmin FROM pg_attribute WHERE attrelid IN "
                    "(SELECT oid FROM pg_class WHERE relname IN ('cat60_first','cat60_second')) "
                    "AND attnum>0 ORDER BY attrelid,attnum",
                    "SELECT oid,conrelid,conname,contype,conindid,xmin FROM pg_constraint WHERE conname LIKE 'cat60_%' ORDER BY conname",
                )]

            ddl(writer, 'BEGIN', 'T')
            xid = int(rows(writer, 'SELECT txid_current()', 'T')[0][0])
            for name in ('cat60_first', 'cat60_second'):
                ddl(writer, f'CREATE TABLE {name} (a integer PRIMARY KEY,b integer,CONSTRAINT {name}_uq UNIQUE(a,b))', 'T')
            assert catalog(reader) == [[], [], []]
            pending = catalog(writer, 'T')
            assert [len(part) for part in pending] == [6, 4, 6]
            assert all(int(row[-1]) == xid for part in pending for row in part)
            ddl(writer, 'COMMIT')
            assert catalog(reader) == pending
            # Authenticated nonowner has catalog access but no table SELECT grant.
            query(reader, 'SELECT a,b FROM cat60_first', expected=lib['FATAL_ERROR'], code='42501')
            ddl(writer, 'BEGIN', 'T')
            later = int(rows(writer, 'SELECT txid_current()', 'T')[0][0])
            assert later > xid
            ddl(writer, 'CREATE TABLE cat60_rollback (a integer)', 'T')
            ddl(writer, 'ROLLBACK')
            assert catalog(reader) == pending
            with connect(*endpoint, 'postgres', 'root') as disconnected:
                ddl(disconnected, 'BEGIN', 'T')
                ddl(disconnected, 'CREATE TABLE cat60_disconnect (a integer)', 'T')
            assert catalog(reader) == pending
            ddl(writer, 'BEGIN', 'T')
            query(writer, 'CREATE TABLE cat60_first (a integer)', expected=lib['FATAL_ERROR'], code='42P07', state='E')
            ddl(writer, 'ROLLBACK')
            assert rows(writer, 'SELECT 1') == [[b'1']]
            assert catalog(reader) == pending
            lib['record'](scenario='catalog initial row XIDs', version=version, xid=xid,
                          later=later, row_counts=[len(part) for part in pending], passed=True)


if __name__ == '__main__':
    main()
