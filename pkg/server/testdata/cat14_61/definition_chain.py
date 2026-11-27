# Copyright 2026 AsterSQL.
"""Replay four frozen DataGrip definition requests against PostgreSQL or AsterSQL."""
import argparse
from contextlib import ExitStack
import hashlib
import json
import os
from pathlib import Path
import re
import runpy
import signal
import socket
import struct

HERE = Path(__file__).resolve().parent
TESTDATA = HERE.parent
FROZEN_SHA256 = 'db8a53aae38ea612daa9921ce0d1219860642a2ff06cded3d77162c8f27d833a'
REFERENCE_LIBPQ = Path('/Users/Shared/work/dir/data/software/postgresql-18.6-reference/install/lib/libpq.dylib')
MAX_OID = 0xffffffff
CURRENT_NAMESPACE = object()
CREATE_VIEW = 'CREATE VIEW public.dg_doc_v AS SELECT {} FROM public.dg_doc'
CREATE_SEQUENCE = 'CREATE SEQUENCE public.dg_doc_s START WITH 7 INCREMENT BY 3 MINVALUE 1 MAXVALUE 100 CACHE 5 CYCLE'
CREATE_FUNCTION = "CREATE FUNCTION public.cat61_add(a integer) RETURNS integer LANGUAGE SQL AS 'SELECT a + 1'"
SEQUENCE_OPTIONS = [b'7', b'3', b'1', b'100', b'5', b't']
CASE_REQUESTS = {'view_own': (58, 61), 'sequence': (35,), 'functions': (60,)}


class Replay:
    def __init__(self, lib, reader, frozen, requests, common):
        self.lib = lib
        self.reader = reader
        self.requests = {n: frozen[n] for n in requests}
        self.fields = {
            n: [(name, oid, size, mod, table, col, fmt)
                for name, table, col, oid, size, mod, fmt in r['response']['fields']]
            for n, r in self.requests.items()
        }
        # The freeze and PostgreSQL report name/19 for pg_get_userbyid.
        # The roadmap had annotated this field as text/25.
        if 35 in self.fields:
            assert self.fields[35][-1] == ('owner', 19, 64, -1, 0, 0, 0)
        self.common = common
        self.default_bind_checked = set()
        self.namespace = int(self.scalar("SELECT oid FROM pg_catalog.pg_namespace WHERE nspname='public'"))
        assert 0 < self.namespace < MAX_OID

    def query(self, sql, **kwargs):
        return self.lib['query'](self.reader, sql, **kwargs)[1]

    def scalar(self, sql):
        [[value]] = self.query(sql)
        return value

    def prepare(self, n):
        r = self.requests[n]
        return self.lib['statement'](self.reader, f'frozen{n}', r['sql'],
                                     self.fields[n], r['parse_types'])

    def execute(self, n, value, fmt=0, parameter_format=1, **kwargs):
        r = self.requests[n]
        param = None
        if value is not None:
            param = struct.pack('!q', value) if parameter_format else str(value).encode()
        return self.lib['run_prepared'](self.reader, f'frozen{n}', r['sql'], [param],
                                        [parameter_format], fmt, **kwargs)

    def simple(self, n, value, **kwargs):
        sql = self.common['simple'](self.requests[n]['sql'], [value])
        return self.lib['query'](self.reader, sql, **kwargs)

    def check_default_bind(self, n, row_count):
        # PQexecPrepared sends an explicit result format. Send the captured
        # empty format list over the already authenticated test connection.
        parameter = struct.pack('!q', self.namespace)
        bind = b'\0' + f'frozen{n}'.encode() + b'\0'
        bind += struct.pack('!hhhi', 1, 1, 1, len(parameter)) + parameter + b'\0\0'
        frames = ((b'B', bind), (b'D', b'P\0'), (b'E', b'\0' + struct.pack('!i', 0)), (b'S', b''))
        fd = self.lib['api']('PQsocket', self.lib['i'], self.lib['p'])(self.reader)
        with socket.socket(fileno=os.dup(fd)) as wire, wire.makefile('rb') as response:
            wire.settimeout(15)
            wire.sendall(b''.join(tag + struct.pack('!I', len(body) + 4) + body
                                  for tag, body in frames))
            received = []
            while True:
                tag = response.read(1)
                assert tag, 'unexpected DataGrip replay EOF'
                size, = struct.unpack('!I', response.read(4))
                body = response.read(size - 4)
                assert len(body) == size - 4
                received.append((tag, body))
                if tag == b'Z':
                    break
        self.lib['record'](operation='frozen default Bind', request=n, param_formats=[1],
                           params_hex=[parameter.hex()], result_formats=[],
                           response=[(tag.decode(), body.hex()) for tag, body in received])
        assert [tag for tag, _ in received] == [b'2', b'T', *([b'D'] * row_count), b'C', b'Z'], received
        assert received[-2:] == [(b'C', f'SELECT {row_count}\0'.encode()), (b'Z', b'I')]
        return [body for _, body in received[1:-2]]

    def rows(self, n, expected, value=CURRENT_NAMESPACE, *, normalize=None):
        if value is CURRENT_NAMESPACE:
            value = self.namespace
        fields = self.fields[n]

        def check(result, description, wanted):
            self.lib['check_description'](result, description)
            observed = normalize(result[1]) if normalize is not None else result[1]
            assert observed == wanted, (n, observed, wanted)

        check(self.simple(n, value), fields, expected)
        if expected and n not in self.default_bind_checked and value == self.namespace:
            description = struct.pack('!h', len(fields)) + b''.join(
                name.encode() + b'\0' + struct.pack('!IhIhih', table, col, oid, size, mod, fmt)
                for name, oid, size, mod, table, col, fmt in fields)
            raw_description, *raw_rows = self.check_default_bind(n, len(expected))
            assert raw_description == description, (n, raw_description, description)
            observed = []
            for raw in raw_rows:
                count, = struct.unpack_from('!h', raw)
                assert count == len(fields)
                offset = 2
                row = []
                for _ in fields:
                    length, = struct.unpack_from('!i', raw, offset)
                    offset += 4
                    row.append(None if length == -1 else raw[offset:offset + length])
                    offset += max(0, length)
                assert offset == len(raw)
                observed.append(row)
            assert (normalize(observed) if normalize else observed) == expected, (n, observed, expected)
            self.default_bind_checked.add(n)
        for fmt in (0, 1):
            described = [(*field[:-1], fmt) for field in fields]
            rows = expected
            if fmt:
                # cat14_60's encoder leaves name_send's unpadded bytes unchanged.
                rows = [[self.common['binary'](cell, field)
                         for cell, field in zip(row, fields, strict=True)]
                        for row in expected]
            for param_format in (1, 0):
                check(self.execute(n, value, fmt, param_format), described, rows)

    def boundaries(self, n):
        for value in (None, MAX_OID):
            self.rows(n, [], value)
        # Run with an existing matching candidate. With no candidates PostgreSQL
        # may avoid evaluating the oid cast at all.
        for bad in (-1, MAX_OID + 1):
            for extended in (False, True):
                ddl = self.lib['ddl']
                ddl(self.reader, 'BEGIN', 'T')
                failure = dict(expected=self.lib['FATAL_ERROR'], code='22003', state='E')
                if extended:
                    with self.common['trace_sync'](self.lib, self.reader):
                        self.execute(n, bad, **failure)
                else:
                    self.simple(n, bad, **failure)
                self.query('SELECT 1', expected=self.lib['FATAL_ERROR'], code='25P02', state='E')
                ddl(self.reader, 'ROLLBACK')
                assert self.query('SELECT 1') == [[b'1']]

    def relation(self, name, kind):
        sql = ("SELECT oid FROM pg_catalog.pg_class "
               f"WHERE relname='{name}' AND relkind='{kind}' AND relnamespace={self.namespace}")
        return checked_oid(self.scalar(sql))


def checked_oid(value):
    assert value is not None and 0 < int(value) <= MAX_OID, value
    return value


def create(cleanup, lib, conn, statement, drop):
    lib['ddl'](conn, statement)
    cleanup.callback(lib['ddl'], conn, drop)


def view_rows(rows, columns):
    # Both servers emit the same projection. PostgreSQL uses an unqualified
    # relation and unaliased columns under this search_path. AsterSQL qualifies
    # the table and emits explicit aliases. Keep the original bytes in evidence.
    projection = ', '.join(columns)
    postgres = f'SELECT {projection} FROM dg_doc'.encode()
    aster_projection = ', '.join(f'"{name}" AS "{name}"' for name in columns)
    aster = f'SELECT {aster_projection} FROM "public"."dg_doc"'.encode()
    normalized = []
    for kind, oid, source in rows:
        assert source is not None
        collapsed = re.sub(rb'\s+', b' ', source.strip().removesuffix(b';'))
        assert collapsed in (postgres, aster), source
        normalized.append([kind, oid, postgres])
    return normalized


def view_own(replay, owner, reader_role, cleanup):
    lib = replay.lib
    ddl = lib['ddl']
    create(cleanup, lib, owner, 'CREATE TABLE public.dg_doc (id integer, note text)',
           'DROP TABLE public.dg_doc')
    ddl(owner, "INSERT INTO public.dg_doc VALUES (7, 'ready')")
    create(cleanup, lib, owner, CREATE_SEQUENCE, 'DROP SEQUENCE public.dg_doc_s')
    with replay.prepare(58), replay.prepare(61):
        replay.rows(58, [])
        replay.rows(61, [])
        old_oid = None
        for columns in (('id', 'note'), ('id',)):
            with ExitStack() as view:
                create(view, lib, owner, CREATE_VIEW.format(', '.join(columns)),
                       'DROP VIEW public.dg_doc_v')
                current_oid = replay.relation('dg_doc_v', 'v')
                assert current_oid != old_oid
                select = 'SELECT id FROM public.dg_doc'
                ddl(owner, f'GRANT SELECT ON TABLE public.dg_doc TO {reader_role}')
                assert replay.query(select) == [[b'7']]
                source = f"SELECT {', '.join(columns)} FROM dg_doc".encode()
                rows = [[b'v', current_oid, source]]
                normalize = lambda observed: view_rows(observed, columns)
                replay.rows(58, rows, normalize=normalize)
                ddl(owner, f'REVOKE SELECT ON TABLE public.dg_doc FROM {reader_role}')
                replay.query(select, expected=lib['FATAL_ERROR'], code='42501')
                replay.rows(58, rows, normalize=normalize)
                if old_oid is None:
                    replay.boundaries(58)
                old_oid = current_oid
            replay.rows(58, [])

        with ExitStack() as identity:
            create(identity, lib, owner,
                   'CREATE TABLE public.cat61_identity (id bigint GENERATED ALWAYS AS IDENTITY)',
                   'DROP TABLE public.cat61_identity')
            table = replay.relation('cat61_identity', 'r')
            serial = "SELECT pg_catalog.pg_get_serial_sequence('public.cat61_identity','id')"
            name = replay.scalar(serial)
            # Resolve the actual sequence name in this catalog. The generated
            # physical name can differ, but must lead back to the identity edge.
            qualified = re.fullmatch(rb'public\.([a-z_][a-z_0-9]*)', name or b'')
            assert qualified is not None, name
            sequence = replay.relation(qualified[1].decode(), 'S')
            assert sequence != replay.relation('dg_doc_s', 'S')
            assert replay.query(
                f"SELECT attnum,attidentity FROM pg_catalog.pg_attribute WHERE attrelid={int(table)} AND attname='id'"
            ) == [[b'1', b'a']]
            assert replay.query(
                f"SELECT refobjid,refobjsubid,deptype FROM pg_catalog.pg_depend WHERE objid={int(sequence)} AND deptype='i'"
            ) == [[table, b'1', b'i']]
            assert replay.query(
                "SELECT seqtypid,seqstart,seqincrement,seqmin,seqmax,seqcache,seqcycle "
                f"FROM pg_catalog.pg_sequence WHERE seqrelid={int(sequence)}"
            ) == [[b'20', b'1', b'1', b'1', b'9223372036854775807', b'1', b'f']]
            replay.rows(61, [[sequence, table, b'1']])
            replay.boundaries(61)
        replay.rows(61, [])
        assert replay.query(f'SELECT seqrelid FROM pg_catalog.pg_sequence WHERE seqrelid={int(sequence)}') == []


def sequence(replay, owner, reader_role, cleanup, reference):
    versions = runpy.run_path(str(HERE / 'sequence_versions.py'))
    versions['run'](replay, owner, reader_role, cleanup, reference,
                    CREATE_SEQUENCE, SEQUENCE_OPTIONS)


def functions(replay, owner, reader_role, cleanup):
    lib = replay.lib
    ddl = lib['ddl']
    create(cleanup, lib, owner, 'CREATE TABLE public.cat61_function_table (id integer)',
           'DROP TABLE public.cat61_function_table')
    ddl(owner, 'INSERT INTO public.cat61_function_table VALUES (7)')
    select = 'SELECT id FROM public.cat61_function_table'
    with replay.prepare(60):
        replay.rows(60, [])
        assert replay.query(
            'SELECT pg_get_function_arguments(NULL::oid), pg_get_function_result(NULL::oid), '
            'pg_get_function_sqlbody(NULL::oid) FROM pg_catalog.pg_language WHERE oid=14'
        ) == [[None, None, None]]
        previous_oid = None
        for increment, (statement, arguments, argument_names, source) in enumerate((
            (CREATE_FUNCTION, b'a integer', b'{a}', b'SELECT a + 1'),
            ("CREATE FUNCTION public.cat61_add(integer) RETURNS integer LANGUAGE SQL AS 'SELECT $1 + 2'",
             b'integer', None, b'SELECT $1 + 2'),
            ('CREATE FUNCTION public.cat61_add("a$" integer) '
             "RETURNS integer LANGUAGE SQL AS 'SELECT $1 + 3'",
             b'"a$" integer', b'{a$}', b'SELECT $1 + 3'),
        ), start=1):
            with ExitStack() as routine:
                create(routine, lib, owner, statement, 'DROP FUNCTION public.cat61_add(integer)')
                observed = replay.execute(60, replay.namespace)[1]
                assert len(observed) == 1, ('frozen request 60 after CREATE FUNCTION', observed)
                oid = checked_oid(observed[0][0])
                assert oid != previous_oid
                assert replay.query(
                    "SELECT p.oid, p.prolang, l.lanname, pg_get_userbyid(p.proowner), "
                    "p.proargtypes, p.prorettype, p.pronargs, p.pronargdefaults, "
                    "p.proargnames, pg_get_function_identity_arguments(p.oid), "
                    "pg_get_function_arg_default(p.oid, 1), pg_function_is_visible(p.oid) "
                    "FROM pg_catalog.pg_proc p JOIN pg_catalog.pg_language l ON p.prolang=l.oid "
                    f"WHERE p.pronamespace={replay.namespace} AND p.proname='cat61_add'"
                ) == [[oid, b'14', b'sql', b'cat61_functions_owner', b'23', b'23',
                       b'1', b'0', argument_names, arguments, None, b't']]
                assert replay.query(
                    'SELECT public.cat61_add(7), public.cat61_add(NULL::integer)'
                ) == [[str(7 + increment).encode(), None]]
                rows = [[oid, arguments, b'integer', None, source]]
                ddl(owner, f'GRANT SELECT ON TABLE public.cat61_function_table TO {reader_role}')
                assert replay.query(select) == [[b'7']]
                replay.rows(60, rows)
                ddl(owner, f'REVOKE SELECT ON TABLE public.cat61_function_table FROM {reader_role}')
                replay.query(select, expected=lib['FATAL_ERROR'], code='42501')
                replay.rows(60, rows)
                if previous_oid is None:
                    replay.boundaries(60)
                previous_oid = oid
            replay.rows(60, [])


def workflow(lib, endpoint, bootstrap, case, frozen, common, precreated_view_owner=False, *, reference=False):
    database = f'cat61_{case}'
    owner = f'{database}_owner'
    reader = f'{database}_reader'
    connect = lib['connection']
    ddl = lib['ddl']
    lib['record'](case=case, phase='start')
    with connect(*endpoint, bootstrap, 'root') as admin, ExitStack() as cleanup:
        roles = (reader,) if case == 'view_own' and precreated_view_owner else (owner, reader)
        for role in roles:
            create(cleanup, lib, admin, f'CREATE ROLE {role} LOGIN', f'DROP ROLE {role}')
        create(cleanup, lib, admin, f'CREATE DATABASE {database}', f'DROP DATABASE {database}')
        ddl(admin, f'ALTER DATABASE {database} OWNER TO {owner}')
        with connect(*endpoint, database, 'root') as setup:
            ddl(setup, 'ALTER SCHEMA public OWNER TO root')
            ddl(setup, f'GRANT USAGE,CREATE ON SCHEMA public TO {owner}')
            ddl(setup, f'GRANT USAGE ON SCHEMA public TO {reader}')
            ddl(setup, f'GRANT CONNECT ON DATABASE {database} TO {reader}')
        with (connect(*endpoint, database, owner) as writer,
              connect(*endpoint, database, reader) as observer,
              ExitStack() as objects):
            replay = Replay(lib, observer, frozen, CASE_REQUESTS[case], common)
            if case == 'sequence':
                sequence(replay, writer, reader, objects, reference)
            else:
                {'view_own': view_own, 'functions': functions}[case](
                    replay, writer, reader, objects)
            assert replay.default_bind_checked == set(CASE_REQUESTS[case])
    lib['record'](case=case, passed=True, cleanup='objects, connections, database and case-created roles')


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--pg-bin', type=Path)
    parser.add_argument('--host')
    parser.add_argument('--port')
    parser.add_argument('--case', choices=(*CASE_REQUESTS, 'all'), default='all')
    parser.add_argument('--precreated-view-owner', action='store_true',
                        help='reuse the LOGIN role provisioned by the AsterSQL test runner')
    args = parser.parse_args()
    if args.pg_bin is not None:
        if args.host is not None or args.port is not None or args.precreated_view_owner:
            parser.error('--pg-bin cannot be combined with a product endpoint or provisioned role')
    elif not args.host or not args.port:
        parser.error('supply --pg-bin or both --host and --port')

    if not __debug__:
        raise RuntimeError('this replay requires Python assertions')
    os.environ.setdefault('PG_LIBPQ_LIBRARY', str(REFERENCE_LIBPQ))
    lib = runpy.run_path(str(TESTDATA / 'cat14_50/libpq.py'))
    common = runpy.run_path(str(TESTDATA / 'cat14_60/frozen_chain.py'))
    factory = runpy.run_path(str(TESTDATA / 'cat14_59/xid_contract.py'))
    for sig in (signal.SIGINT, signal.SIGTERM):
        signal.signal(sig, lib['interrupted'])

    contents = (TESTDATA / 'cat14_58/requests.json').read_bytes()
    assert hashlib.sha256(contents).hexdigest() == FROZEN_SHA256
    capture = json.loads(contents)
    numbers = {n for requests in CASE_REQUESTS.values() for n in requests}
    frozen = {r['number']: r for r in capture.pop('requests') if r['number'] in numbers}
    assert frozen.keys() == numbers
    library_version = lib['lib_version']()
    assert 180000 <= library_version < 190000, library_version
    lib['record'](capture=capture, frozen_sha256=FROZEN_SHA256, libpq_version=library_version)
    for r in frozen.values():
        assert r['parse_types'] == [20] and r['param_formats'] == [1]
        assert len(r['params_hex']) == 1 and len(bytes.fromhex(r['params_hex'][0])) == 8
        assert r['result_formats'] == []
        lib['record'](frozen_request=r)
    cases = tuple(CASE_REQUESTS) if args.case == 'all' else (args.case,)
    if args.pg_bin is not None:
        with factory['reference_cluster'](args.pg_bin, lib['record']) as (endpoint, version):
            with lib['connection'](*endpoint, 'postgres', 'root') as admin:
                assert lib['server_version'](admin) == version
                for sql in ('SELECT version()', 'SHOW server_version_num', 'SHOW server_encoding',
                            'SELECT datcollate,datctype FROM pg_database WHERE datname=current_database()'):
                    lib['query'](admin, sql)
            for case in cases:
                workflow(lib, endpoint, 'postgres', case, frozen, common, reference=True)
    else:
        for case in cases:
            workflow(lib, (args.host, args.port), 'test', case, frozen, common,
                     args.precreated_view_owner)
    lib['record'](exit_code=0)


if __name__ == '__main__':
    main()
