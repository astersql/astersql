# Copyright 2026 AsterSQL.
"""PG18 reloptions source/NULL/description reference; run with --pg-bin from repository root."""
import argparse
import os
from pathlib import Path
import runpy
import signal

HERE = Path(__file__).resolve().parent
SQL = "SELECT reloptions FROM pg_class WHERE relname='cat60_options'"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--pg-bin', type=Path, required=True)
    args = parser.parse_args()
    factory = runpy.run_path(str(HERE.parent / 'cat14_59/xid_contract.py'))
    os.environ['PG_LIBPQ_LIBRARY'] = str(Path(factory['command'](args.pg_bin / 'pg_config', '--libdir')) / 'libpq.dylib')
    lib = runpy.run_path(str(HERE.parent / 'cat14_50/libpq.py'))
    for sig in (signal.SIGINT, signal.SIGTERM):
        signal.signal(sig, lib['interrupted'])
    query, ddl, connect = (lib[k] for k in ('query', 'ddl', 'connection'))
    with factory['reference_cluster'](args.pg_bin, lib['record']) as (endpoint, version):
        with connect(*endpoint, 'postgres', 'root') as owner:
            ddl(owner, 'CREATE ROLE cat60_options_reader LOGIN')
            try:
                with connect(*endpoint, 'postgres', 'cat60_options_reader') as reader:
                    for sql in ('SHOW server_version_num', 'SHOW server_encoding',
                                'SELECT datcollate,datctype FROM pg_database WHERE datname=current_database()'):
                        query(owner, sql)
                    assert query(reader, "SELECT attnum,atttypid,attnotnull FROM pg_attribute WHERE attrelid=1259 AND attname='reloptions'")[1] == [[b'33', b'1009', b'f']]
                    def check(expected):
                        description = lib['metadata'](('reloptions', 1009, -1, 1259, 33))
                        lib['check'](query(reader, SQL), description, [[expected]])
                        lib['observe'](reader, lib['prepare'](reader, b'options', SQL.encode(), 0, None), 'PQprepare', SQL, expected=lib['COMMAND_OK'])
                        try:
                            lib['check_description'](lib['observe'](reader, lib['describe'](reader, b'options'), 'PQdescribePrepared', SQL, expected=lib['COMMAND_OK']), description)
                            for fmt in (0, 1):
                                result = lib['observe'](reader, lib['prepared'](reader, b'options', 0, None, None, None, fmt), 'PQexecPrepared', SQL, expected=lib['TUPLES_OK'], param_values=[], param_formats=[], result_format=fmt)
                                assert result[0] == [(*description[0][:-1], fmt)]
                                if fmt == 0 or expected is None:
                                    assert result[1] == [[expected]]
                                else:
                                    # Binary text[]: ndim, hasnull, element OID, dimension, lower bound, values.
                                    import struct
                                    values = [b'fillfactor=70', b'autovacuum_enabled=false']
                                    binary = struct.pack('!iiiii', 1, 0, 25, 2, 1) + b''.join(struct.pack('!i', len(v)) + v for v in values)
                                    assert result[1] == [[binary]]
                        finally:
                            lib['observe'](reader, lib['close_prepared'](reader, b'options'), 'PQclosePrepared', SQL, expected=lib['COMMAND_OK'])
                    ddl(owner, 'CREATE TABLE cat60_options (id integer)')
                    oid = query(owner, "SELECT oid FROM pg_class WHERE relname='cat60_options'")[1]
                    check(None)
                    ddl(owner, 'CREATE INDEX cat60_options_idx ON cat60_options(id)')
                    namespace = int(query(reader, "SELECT relnamespace FROM pg_class WHERE relname='cat60_options'")[1][0][0])
                    assert query(reader, f"SELECT reloptions FROM pg_class WHERE relnamespace={namespace} AND relkind IN ('r','m','v','f','p')")[1] == [[None]]
                    query(reader, 'SELECT id FROM cat60_options', expected=lib['FATAL_ERROR'], code='42501')
                    ddl(owner, 'ALTER TABLE cat60_options RENAME TO cat60_options_renamed')
                    ddl(owner, 'ALTER TABLE cat60_options_renamed RENAME TO cat60_options')
                    check(None)
                    ddl(owner, 'ALTER TABLE cat60_options SET (fillfactor=70,autovacuum_enabled=false)')
                    check(b'{fillfactor=70,autovacuum_enabled=false}')
                    ddl(owner, 'DROP TABLE cat60_options')
                    ddl(owner, 'CREATE TABLE cat60_options (id integer)')
                    assert query(owner, "SELECT oid FROM pg_class WHERE relname='cat60_options'")[1] != oid
                    check(None)
                    ddl(owner, 'DROP TABLE cat60_options')
                    lib['record'](scenario='reloptions NULL/text/binary/origin/rename/recreate/reader', version=version, passed=True)
            finally:
                ddl(owner, 'DROP TABLE IF EXISTS cat60_options')
                ddl(owner, 'DROP TABLE IF EXISTS cat60_options_renamed')
                ddl(owner, 'DROP ROLE cat60_options_reader')


if __name__ == '__main__':
    main()
