# Copyright 2026 AsterSQL.
"""PG18 row xmin wire reference. Run with --pg-bin <installation>/bin."""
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
            probe = factory['Probe'](lib, False)
            ddl(writer, 'CREATE TABLE cat60_wire (a integer PRIMARY KEY,b integer,CONSTRAINT cat60_wire_uq UNIQUE(a,b))')
            for sql, origin in (
                ("SELECT xmin FROM pg_class WHERE relname='cat60_wire'", 1259),
                ("SELECT xmin FROM pg_class WHERE relname='cat60_wire_uq'", 1259),
                ("SELECT xmin FROM pg_attribute WHERE attrelid='cat60_wire'::regclass AND attname='b'", 1249),
                ("SELECT xmin FROM pg_constraint WHERE conname='cat60_wire_uq'", 2606),
            ):
                values = probe.xmin(reader, sql, (('xmin', 28, 4, -1, origin, -2),))
                assert len(values) == 1
            query(reader, "SELECT xmin::varchar::bigint FROM pg_class WHERE relname='cat60_wire'")
            sql = "SELECT c.xmin FROM pg_class t LEFT JOIN pg_class c ON c.oid=0 WHERE t.relname='cat60_wire'"
            result = query(reader, sql)
            lib['check'](result, [('xmin',28,4,-1,1259,-2,0)], [[None]])
            for value in (0, 2147483648, 4294967295):
                result = query(reader, f"SELECT '{value}'::xid")
                assert result[1] == [[str(value).encode()]]
            # A real server cursor materializes the sorted relation snapshot.
            portal_sql = "SELECT relname,xmin FROM pg_class WHERE relname IN ('cat60_wire','cat60_wire_uq') ORDER BY relname DESC"
            old = query(reader, portal_sql)[1]
            ddl(reader, 'BEGIN', 'T')
            ddl(reader, 'DECLARE held CURSOR FOR ' + portal_sql, 'T')
            assert query(reader, 'FETCH 1 FROM held', state='T')[1] == old[:1]
            ddl(writer, 'GRANT SELECT ON cat60_wire TO PUBLIC')
            assert query(reader, 'FETCH ALL FROM held', state='T')[1] == old[1:]
            ddl(reader, 'CLOSE held', 'T')
            ddl(reader, 'COMMIT')
            fresh = query(reader, portal_sql)[1]
            assert fresh[0] == old[0] and fresh[1][-1] != old[1][-1]
            ddl(writer, 'DROP TABLE cat60_wire')
            lib['record'](scenario='row xmin wire', version=version, passed=True)


if __name__ == '__main__':
    main()
