# Copyright 2026 AsterSQL.
"""Frozen column/constraint descriptions: --pg-bin <bin>, or --host <host> --port <port>."""
import argparse
import json
import os
from pathlib import Path
import runpy
import signal
import struct

HERE = Path(__file__).resolve().parent
REQUESTS = json.loads((HERE.parent / 'cat14_58/requests.json').read_text())['requests']
DATABASE, READER = 'cat60_descriptions', 'cat60_descriptions_reader'


def probe(lib, endpoint, bootstrap):
    query, ddl, connect = (lib[k] for k in ('query', 'ddl', 'connection'))
    with connect(*endpoint, bootstrap, 'root') as admin:
        ddl(admin, f'CREATE ROLE {READER} LOGIN')
        try:
            ddl(admin, f'CREATE DATABASE {DATABASE}')
            try:
                ddl(admin, f'GRANT CONNECT ON DATABASE {DATABASE} TO {READER}')
                with (connect(*endpoint, DATABASE, 'root') as owner,
                      connect(*endpoint, DATABASE, READER) as reader):
                    ddl(owner, 'CREATE TABLE public.cat60_description (id integer PRIMARY KEY, note varchar(30), CONSTRAINT cat60_description_key UNIQUE(note,id))')
                    try:
                        query(reader, 'SELECT id FROM public.cat60_description', expected=lib['FATAL_ERROR'], code='42501')
                        namespace = int(query(reader, "SELECT oid FROM pg_namespace WHERE nspname='public'")[1][0][0])
                        table = query(reader, "SELECT oid FROM pg_class WHERE relname='cat60_description'")[1][0][0]
                        # Read the real persisted row versions independently of the templates.
                        xids = {row[0]: row[1] for row in query(reader, f'SELECT attnum,xmin FROM pg_attribute WHERE attrelid={int(table)} AND attnum>0')[1]}
                        constraint_xids = {row[0]: row[1] for row in query(reader, f'SELECT oid,xmin FROM pg_constraint WHERE conrelid={int(table)}')[1]}
                        for number in (48, 51):
                            request = next(r for r in REQUESTS if r['number'] == number)
                            sql = request['sql']
                            # Wire field order differs from libpq's accessor order.
                            fields = [(name, oid, size, mod, rel, attr, fmt)
                                      for name, rel, attr, oid, size, mod, fmt in request['response']['fields']]
                            params = [struct.pack('!q', namespace)] * len(request['params_hex'])
                            with lib['statement'](reader, 'description', sql, fields, request['parse_types']):
                                text = lib['run_prepared'](reader, 'description', sql, params, request['param_formats'])
                                lib['check_description'](text, fields)
                                rows = text[1]
                                assert len(rows) == 2, (number, rows)
                                for row in rows:
                                    assert row[0] == table
                                    if number == 48:
                                        assert row[3] == xids[row[1]]
                                        name, mod, spec, oid, mandatory = (
                                            (b'id', b'-1', b'integer', b'23', b't') if row[1] == b'1'
                                            else (b'note', b'34', b'character varying(30)', b'1043', b'f'))
                                        assert row == [table, row[1], name, xids[row[1]], mod, b'0', spec, oid, mandatory,
                                                       None, b'f', None, b'f', b'', b'']
                                    else:
                                        assert row[3] == constraint_xids[row[2]]
                                        assert row[1] == b'r'
                                        kind, keys = ((b'p', b'{1}') if row[4] == b'cat60_description_pkey'
                                                      else (b'u', b'{2,1}'))
                                        assert row[5:7] == [kind, keys] and int(row[7]) > 0
                                        assert row[8:] == [b'0', b'f', b'f', b' ', b' ', b't', None, None, None, b'{}']
                                binary = lib['run_prepared'](reader, 'description', sql, params, request['param_formats'], 1)
                                lib['check_description'](binary, [(*field[:-1], 1) for field in fields])
                                # Compare every NULL and every value using PG's declared wire types.
                                expected = []
                                for row in rows:
                                    encoded = []
                                    for cell, field in zip(row, fields, strict=True):
                                        oid = field[1]
                                        if cell is None:
                                            value = None
                                        elif oid in (20, 21, 23, 26, 28):
                                            value = int(cell).to_bytes(field[2], 'big', signed=oid in (20, 21, 23))
                                        elif oid == 16:
                                            value = bytes([cell == b't'])
                                        elif oid == 18:
                                            value = cell or b'\0'
                                        elif oid in (1005, 1015):
                                            element = 21 if oid == 1005 else 1043
                                            if cell == b'{}':
                                                value = struct.pack('!iii', 0, 0, element)
                                            else:
                                                values = cell[1:-1].split(b',')
                                                value = struct.pack('!iiiii', 1, 0, element, len(values), 1)
                                                value += b''.join(struct.pack('!ih', 2, int(v)) for v in values)
                                        else:
                                            value = cell
                                        encoded.append(value)
                                    expected.append(encoded)
                                assert binary[1] == expected, (number, binary[1], expected)
                            # Simple Query uses identical SQL and logical bindings.
                            simple = sql
                            for index in range(len(params), 0, -1):
                                simple = simple.replace(f'${index}', str(namespace))
                            simple_result = query(reader, simple)
                            lib['check'](simple_result, fields, rows)
                        # Alias-independent CTE propagation and LEFT JOIN NULLs.
                        sql = f'WITH renamed AS (SELECT oid AS identity FROM pg_class WHERE oid={int(table)}) SELECT renamed.identity,a.attndims,a.attfdwoptions FROM renamed LEFT JOIN pg_attribute a ON a.attrelid=0'
                        fields = lib['metadata'](('identity', 26, 4, 1259, 1), ('attndims', 21, 2, 1249, 7), ('attfdwoptions', 1009, -1, 1249, 24))
                        lib['check'](query(reader, sql), fields, [[table, None, None]])
                        # Both ARRAY(subquery) and the numeric UNNEST projection retain
                        # explicit varchar identity for nonempty values too.
                        for sql, expected, array_oid, element_oid in (
                            ("SELECT array(SELECT relname::varchar FROM pg_class WHERE relname='cat60_description') AS strings FROM pg_class WHERE relname='cat60_description'", [b'cat60_description'], 1015, 1043),
                            ("SELECT array(SELECT unnest::varchar FROM unnest(conkey)) AS strings FROM pg_constraint WHERE conname='cat60_description_key'", [b'2', b'1'], 1015, 1043),
                            ("SELECT array(SELECT unnest::text FROM unnest(conkey)) AS strings FROM pg_constraint WHERE conname='cat60_description_key'", [b'2', b'1'], 1009, 25),
                        ):
                            fields = lib['metadata'](('strings', array_oid, -1, 0, 0))
                            lib['check'](query(reader, sql), fields, [[b'{' + b','.join(expected) + b'}']])
                            with lib['statement'](reader, 'nonempty', sql, fields):
                                result = lib['run_prepared'](reader, 'nonempty', sql, result_format=1)
                                binary = struct.pack('!iiiii', 1, 0, element_oid, len(expected), 1)
                                binary += b''.join(struct.pack('!i', len(v)) + v for v in expected)
                                lib['check'](result, [(*fields[0][:-1], 1)], [[binary]])
                        sql = "SELECT relname::varchar AS v,relname::text AS t,atttypid::regtype::varchar AS rv,atttypid::regtype::text AS rt FROM pg_class JOIN pg_attribute ON attrelid=oid WHERE relname='cat60_description' AND attnum=1"
                        fields = lib['metadata'](('v', 1043, -1, 0, 0), ('t', 25, -1, 0, 0), ('rv', 1043, -1, 0, 0), ('rt', 25, -1, 0, 0))
                        lib['check'](query(reader, sql), fields, [[b'cat60_description', b'cat60_description', b'integer', b'integer']])
                        lib['record'](scenario='frozen column/constraint descriptions and text/binary NULLs', passed=True)
                    finally:
                        ddl(owner, 'DROP TABLE IF EXISTS public.cat60_description')
            finally:
                ddl(admin, f'DROP DATABASE {DATABASE}')
        finally:
            ddl(admin, f'DROP ROLE {READER}')


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--pg-bin', type=Path)
    parser.add_argument('--host')
    parser.add_argument('--port')
    args = parser.parse_args()
    factory = runpy.run_path(str(HERE.parent / 'cat14_59/xid_contract.py'))
    pg_bin = args.pg_bin or Path('/opt/homebrew/opt/postgresql@18/bin')
    os.environ['PG_LIBPQ_LIBRARY'] = str(Path(factory['command'](pg_bin / 'pg_config', '--libdir')) / 'libpq.dylib')
    lib = runpy.run_path(str(HERE.parent / 'cat14_50/libpq.py'))
    for sig in (signal.SIGINT, signal.SIGTERM):
        signal.signal(sig, lib['interrupted'])
    if args.pg_bin:
        with factory['reference_cluster'](pg_bin, lib['record']) as (endpoint, version):
            with lib['connection'](*endpoint, 'postgres', 'root') as admin:
                assert lib['server_version'](admin) == version
                for sql in ('SHOW server_version_num', 'SHOW server_encoding', 'SELECT datcollate,datctype FROM pg_database WHERE datname=current_database()'):
                    lib['query'](admin, sql)
            probe(lib, endpoint, 'postgres')
    else:
        assert args.host and args.port
        probe(lib, (args.host, args.port), 'test')


if __name__ == '__main__':
    main()
