# Copyright 2026 AsterSQL.
"""PG18 bounded btree registration reference; run from repository root with --pg-bin."""
import argparse
import os
from pathlib import Path
import runpy
import signal

HERE = Path(__file__).resolve().parent
REGISTRY = """SELECT c.oid,c.opcname,c.opcmethod,c.opcintype,c.opckeytype,c.opcdefault,
c.opcfamily,c.opcowner,c.opcnamespace,f.opfname,f.opfmethod,f.opfowner,f.opfnamespace,
a.amname,pg_indexam_has_property(a.oid,'can_order')
FROM pg_opclass c JOIN pg_opfamily f ON c.opcfamily=f.oid
JOIN pg_am a ON c.opcmethod=a.oid
WHERE c.oid IN (1978,1979,3124,3126) ORDER BY c.oid"""
INDEX = """SELECT c.relname,i.indkey,i.indclass,i.indcollation FROM pg_index i
JOIN pg_class c ON c.oid=i.indexrelid WHERE i.indrelid='public.cat60_registration'::regclass::oid
ORDER BY c.relname"""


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
        with connect(*endpoint, 'postgres', 'root') as boot:
            ddl(boot, 'CREATE ROLE cat60_registration_reader LOGIN')
            ddl(boot, 'CREATE DATABASE cat60_registration_db')
        with (connect(*endpoint, 'cat60_registration_db', 'root') as owner,
              connect(*endpoint, 'cat60_registration_db', 'cat60_registration_reader') as reader):
            assert lib['server_version'](owner) == version
            for sql in ('SHOW server_version_num', 'SHOW server_encoding',
                        'SELECT datcollate,datctype FROM pg_database WHERE datname=current_database()'):
                query(owner, sql)
            actual = query(reader, REGISTRY)[1]
            expected = []
            for oid, name, typ, family, fname in ((1978, 'int4_ops', 23, 1976, 'integer_ops'),
                    (1979, 'int2_ops', 21, 1976, 'integer_ops'), (3124, 'int8_ops', 20, 1976, 'integer_ops'),
                    (3126, 'text_ops', 25, 1994, 'text_ops')):
                expected.append([str(v).encode() for v in (oid, name, 403, typ, 0, 't', family, 10, 11,
                                                           fname, 403, 10, 11, 'btree', 't')])
            assert actual == expected, actual
            for cycle in range(2):
                ddl(owner, 'CREATE TABLE public.cat60_registration (id integer PRIMARY KEY,note varchar(30),CONSTRAINT cat60_registration_key UNIQUE(note,id))')
                ddl(owner, 'INSERT INTO cat60_registration VALUES (1,\'a\'),(2,\'a \')')
                ddl(owner, 'CREATE INDEX cat60_registration_note ON cat60_registration(note)')
                ddl(owner, 'GRANT SELECT ON cat60_registration TO cat60_registration_reader')
                def indexes():
                    assert query(reader, INDEX)[1] == [
                        [b'cat60_registration_key', b'2 1', b'3126 1978', b'100 0'],
                        [b'cat60_registration_note', b'2', b'3126', b'100'],
                        [b'cat60_registration_pkey', b'1', b'1978', b'0']]
                indexes()
                query(reader, "INSERT INTO cat60_registration VALUES (99,'forbidden')", expected=lib['FATAL_ERROR'], code='42501')
                for slot, oid, typ, family, collation in ((0, b'3126', b'25', b'1994', b'100'), (1, b'1978', b'23', b'1976', b'0')):
                    sql = f"SELECT o.oid,o.opcintype,f.oid,a.amname,i.indcollation[{slot}] FROM pg_index i JOIN pg_class c ON i.indexrelid=c.oid JOIN pg_opclass o ON o.oid=i.indclass[{slot}] JOIN pg_opfamily f ON f.oid=o.opcfamily JOIN pg_am a ON a.oid=f.opfmethod WHERE c.relname='cat60_registration_key'"
                    assert query(reader, sql)[1] == [[oid, typ, family, b'btree', collation]]
                ddl(owner, 'ALTER TABLE cat60_registration RENAME COLUMN note TO label')
                indexes()
                assert query(reader, 'SELECT id FROM cat60_registration WHERE label=\'a\'')[1] == [[b'1']]
                ddl(owner, 'DROP INDEX cat60_registration_note')
                ddl(owner, 'CREATE INDEX cat60_registration_note ON cat60_registration(label)')
                indexes()
                ddl(owner, 'DROP TABLE cat60_registration')
            lib['record'](scenario='btree classes/families/method/key slots/rename/recreate', version=version, passed=True)
        with connect(*endpoint, 'postgres', 'root') as boot:
            ddl(boot, 'DROP DATABASE cat60_registration_db')
            ddl(boot, 'DROP ROLE cat60_registration_reader')


if __name__ == '__main__':
    main()
