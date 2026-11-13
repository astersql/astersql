# Copyright 2026 AsterSQL.
"""PG18 C/UTF8 varchar key reference. Run from repository root with --pg-bin."""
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
        with connect(*endpoint, 'postgres', 'root') as boot:
            ddl(boot, 'CREATE ROLE cat60_order_reader LOGIN')
            ddl(boot, 'CREATE DATABASE cat60_order')
        with (connect(*endpoint, 'cat60_order', 'root') as owner,
              connect(*endpoint, 'cat60_order', 'cat60_order_reader') as reader):
            assert lib['server_version'](owner) == version
            def rows(connection, sql):
                return query(connection, sql)[1]
            for sql in ('SHOW server_version_num', 'SHOW server_encoding',
                        'SELECT datcollate,datctype FROM pg_database WHERE datname=current_database()',
                        "SELECT oid,collname,collprovider,collcollate,collctype FROM pg_collation WHERE oid IN (100,950,951) ORDER BY oid"):
                rows(owner, sql)
            assert rows(owner, 'SHOW server_encoding') == [[b'UTF8']]
            assert rows(owner, 'SELECT datcollate,datctype FROM pg_database WHERE datname=current_database()') == [[b'C', b'C']]
            assert rows(owner, "SELECT 'A'::varchar='a'::varchar,'a'::varchar='a '::varchar,'é'::varchar='é'::varchar") == [[b'f', b'f', b'f']]
            ddl(owner, 'GRANT USAGE ON SCHEMA public TO cat60_order_reader')
            for table, inline in (('cat60_inline', True), ('cat60_backfill', False)):
                constraint = f', CONSTRAINT {table}_key UNIQUE(note,id)' if inline else ''
                ddl(owner, f"CREATE TABLE public.{table} (id integer PRIMARY KEY,note varchar(30) DEFAULT 'ready'{constraint})")
                ddl(owner, f"INSERT INTO {table} VALUES (1,'A'),(2,'a'),(3,'a '),(4,'é'),(5,'é'),(6,''),(7,NULL)")
                if not inline:
                    ddl(owner, f'CREATE UNIQUE INDEX {table}_key ON {table}(note,id)')
                ddl(owner, f'GRANT SELECT ON {table} TO cat60_order_reader')
                query(reader, f"INSERT INTO {table} VALUES (99,'forbidden')", expected=lib['FATAL_ERROR'], code='42501')
                ddl(owner, f'CREATE UNIQUE INDEX {table}_text ON {table}(note)')
                def ids(sql):
                    return [row[0] for row in rows(reader, sql)]
                assert ids(f'SELECT id FROM {table} ORDER BY note NULLS LAST') == [b'6', b'1', b'2', b'3', b'5', b'4', b'7']
                assert ids(f"SELECT id FROM {table} WHERE note='a'") == [b'2']
                assert ids(f"SELECT id FROM {table} WHERE note='a '") == [b'3']
                for value, expected in (('A', b'1'), ('é', b'4'), ('é', b'5'), ('', b'6')):
                    assert ids(f"SELECT id FROM {table} WHERE note='{value}'") == [expected]

                assert ids(f"SELECT id FROM {table} WHERE note >= 'a' AND note < 'é' ORDER BY note") == [b'2', b'3', b'5']
                ddl(reader, 'SET enable_seqscan=off')
                plan = rows(reader, f"EXPLAIN (COSTS OFF) SELECT id FROM {table} WHERE note >= 'a' AND note < 'é' ORDER BY note")
                assert any(b'Index' in part[0] for part in plan), plan
                query(owner, f"INSERT INTO {table} VALUES (90,'a')", expected=lib['FATAL_ERROR'], code='23505')
                ddl(owner, f"INSERT INTO {table} VALUES (8,'a  '),(9,NULL)")
                ddl(owner, f"UPDATE {table} SET note='B' WHERE id=2")
                assert ids(f"SELECT id FROM {table} WHERE note='B'") == [b'2']
                assert ids(f"SELECT id FROM {table} WHERE note='a'") == []
                assert ids(f"SELECT id FROM {table} WHERE note >= 'a' AND note < 'é' ORDER BY note") == [b'3', b'8', b'5']
                assert ids(f'SELECT id FROM {table} WHERE id >= 1 ORDER BY id,note') == [str(n).encode() for n in range(1, 10)]
                rows(reader, f'SELECT id,note FROM {table}')
                ddl(owner, f'DROP TABLE {table}')
            lib['record'](scenario='C UTF8 varchar write/backfill/range/unique mixed keys', version=version, passed=True)
        with connect(*endpoint, 'postgres', 'root') as boot:
            ddl(boot, 'DROP DATABASE cat60_order')
            ddl(boot, 'DROP ROLE cat60_order_reader')


if __name__ == '__main__':
    main()
