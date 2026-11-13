# Copyright 2026 AsterSQL.
"""PG18 row mutation reference. Run with --pg-bin <installation>/bin."""
import argparse
import os
import json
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

            ddl(writer, 'CREATE TABLE cat60_first (a integer PRIMARY KEY,b integer,CONSTRAINT cat60_first_uq UNIQUE(a,b))')
            base = catalog(reader)
            def changed(before, after):
                return [[r[:-1] for r in new
                         if {tuple(s[:-1]): s[-1] for s in old}.get(tuple(r[:-1])) != r[-1]]
                        for old, new in zip(before, after)]
            for sql in ('GRANT SELECT ON cat60_first TO cat60_reader',
                        'GRANT SELECT ON cat60_first TO cat60_reader',
                        'ALTER TABLE cat60_first RENAME COLUMN b TO renamed',
                        'CREATE INDEX cat60_added ON cat60_first(renamed)'):
                ddl(writer, 'BEGIN', 'T')
                xid = int(rows(writer, 'SELECT txid_current()', 'T')[0][0])
                ddl(writer, sql, 'T')
                pending = catalog(writer, 'T')
                assert catalog(reader) == base
                ddl(writer, 'COMMIT')
                after = catalog(reader)
                assert after == pending
                delta = changed(base, after)
                if sql.startswith('GRANT'):
                    assert [len(part) for part in delta] == [1, 0, 0]
                    assert delta[0][0][1] == b'cat60_first'
                elif sql.startswith('ALTER'):
                    assert [len(part) for part in delta] == [0, 1, 0]
                    assert delta[1][0][2] == b'renamed'
                else:
                    assert [len(part) for part in delta] == [1, 0, 0]
                    assert delta[0][0][1] == b'cat60_added'
                assert all(int(r[-1]) == xid for part, changes in zip(after, delta)
                           for r in part if r[:-1] in changes)
                lib['record'](mutation=sql, xid=xid, details=json.loads(json.dumps(dict(before=base, after=after, changed=changed(base, after)), default=lambda x:x.decode())))
                base = after
            ddl(writer, 'BEGIN', 'T')
            ddl(writer, 'REVOKE SELECT ON cat60_first FROM cat60_reader', 'T')
            assert catalog(reader) == base
            ddl(writer, 'ROLLBACK')
            assert catalog(reader) == base
            old = base
            ddl(writer, 'DROP TABLE cat60_first')
            ddl(writer, 'CREATE TABLE cat60_first (a integer PRIMARY KEY,b integer,CONSTRAINT cat60_first_uq UNIQUE(a,b))')
            base = catalog(reader)
            assert {r[0] for r in old[0]}.isdisjoint(r[0] for r in base[0])
            lib['record'](scenario='row mutation', version=version, passed=True)


if __name__ == '__main__':
    main()
