# Copyright 2026 AsterSQL.
"""Replay the CLI-LIBPQ contract from chapter 6 using a real libpq."""
from contextlib import contextmanager
import ctypes as c
import json
import os
import signal
import sys
import tempfile


library = os.environ['PG_LIBPQ_LIBRARY']
pq = c.CDLL(library)
p, s, i, u = c.c_void_p, c.c_char_p, c.c_int, c.c_uint
COMMAND_OK, TUPLES_OK, FATAL_ERROR = 1, 2, 7
DATABASE, OWNER, READER = 'cli_catalog', 'cat14_50_owner', 'cat14_50_reader'

L = "SELECT oid,datname FROM pg_catalog.pg_database WHERE datname='cli_catalog';"
R = "SELECT c.oid,n.nspname,c.relname,c.relkind FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid=c.relnamespace WHERE n.nspname='public' AND c.relname='cli_probe';"
C = "SELECT a.attrelid,a.attnum,a.attname,a.atttypid,a.atttypmod,a.attnotnull FROM pg_catalog.pg_attribute a JOIN pg_catalog.pg_class c ON c.oid=a.attrelid JOIN pg_catalog.pg_namespace n ON n.oid=c.relnamespace WHERE n.nspname='public' AND c.relname='cli_probe' AND a.attnum>0 AND NOT a.attisdropped ORDER BY a.attnum;"
P = "SELECT oid,relname FROM pg_catalog.pg_class WHERE oid=$1::oid;"
CREATE = "CREATE TABLE public.cli_probe (id integer NOT NULL, label varchar(7));"
DROP = "DROP TABLE public.cli_probe;"
MISSING = "SELECT oid FROM pg_catalog.pg_missing;"


def api(name, result, *args):
    function = getattr(pq, name)
    function.restype, function.argtypes = result, args
    return function


connect = api('PQconnectdbParams', p, c.POINTER(s), c.POINTER(s), i)
connected = api('PQstatus', i, p)
finish = api('PQfinish', None, p)
execute = api('PQexec', p, p, s)
prepare = api('PQprepare', p, p, s, s, i, c.POINTER(u))
describe = api('PQdescribePrepared', p, p, s)
prepared = api('PQexecPrepared', p, p, s, i, c.POINTER(s), c.POINTER(i), c.POINTER(i), i)
close_prepared = api('PQclosePrepared', p, p, s)
trace = api('PQtrace', None, p, p)
untrace = api('PQuntrace', None, p)
status = api('PQresultStatus', i, p)
command = api('PQcmdStatus', s, p)
error_field = api('PQresultErrorField', s, p, i)
tuples = api('PQntuples', i, p)
fields = api('PQnfields', i, p)
param_count = api('PQnparams', i, p)
param_type = api('PQparamtype', u, p, i)
value = api('PQgetvalue', p, p, i, i)
length = api('PQgetlength', i, p, i, i)
is_null = api('PQgetisnull', i, p, i, i)
clear = api('PQclear', None, p)
lib_version = api('PQlibVersion', i)
server_version = api('PQserverVersion', i, p)
transaction = api('PQtransactionStatus', i, p)
field_api = [
    api('PQfname', s, p, i), api('PQftype', u, p, i), api('PQfsize', i, p, i),
    api('PQfmod', i, p, i), api('PQftable', u, p, i), api('PQftablecol', i, p, i),
    api('PQfformat', i, p, i),
]
param_status = api('PQparameterStatus', s, p, s)


def metadata(*columns):
    return [(name, oid, size, -1, table, attribute, 0)
            for name, oid, size, table, attribute in columns]


L_FIELDS = metadata(('oid', 26, 4, 1262, 1), ('datname', 19, 64, 1262, 2))
R_FIELDS = metadata(('oid', 26, 4, 1259, 1), ('nspname', 19, 64, 2615, 2),
                    ('relname', 19, 64, 1259, 2), ('relkind', 18, 1, 1259, 18))
C_FIELDS = metadata(('attrelid', 26, 4, 1249, 1), ('attnum', 21, 2, 1249, 5),
                    ('attname', 19, 64, 1249, 2), ('atttypid', 26, 4, 1249, 3),
                    ('atttypmod', 23, 4, 1249, 6), ('attnotnull', 16, 1, 1249, 12))
P_FIELDS = [R_FIELDS[0], R_FIELDS[2]]


def record(**event):
    print(json.dumps(event, ensure_ascii=False), flush=True)


@contextmanager
def connection(host, port, database, user):
    options = {'host': host, 'port': str(port), 'dbname': database, 'user': user,
               'sslmode': 'disable', 'gssencmode': 'disable', 'connect_timeout': '5'}
    keys = (s * (len(options) + 1))(*(key.encode() for key in options))
    values = (s * (len(options) + 1))(*(val.encode() for val in options.values()))
    conn = connect(keys, values, 0)
    try:
        assert conn and connected(conn) == 0, f'failed to connect as {user} to {database}'
        assert param_status(conn, b'client_encoding') == b'UTF8'
        yield conn
    finally:
        if conn:
            finish(conn)


def observe(conn, result, operation, sql, *, expected, state='I', code=None, **request):
    assert result, (operation, sql, 'libpq returned no PGresult')
    try:
        description = []
        for col in range(fields(result)):
            name, *attributes = [fn(result, col) for fn in field_api]
            description.append((name.decode(), *attributes))
        rows = [
            [None if is_null(result, row, col) else c.string_at(
                value(result, row, col), length(result, row, col))
             for col in range(fields(result))]
            for row in range(tuples(result))
        ]
        parameter_oids = [param_type(result, n) for n in range(param_count(result))]
        diagnostics = {key: detail.decode() for key in 'SVCMDHPFLR'
                       if (detail := error_field(result, ord(key))) is not None}
        ready = {0: 'I', 2: 'T', 3: 'E'}.get(transaction(conn))
        record(operation=operation, sql=sql, **request, status=status(result),
               tag=command(result).decode(), diagnostics=diagnostics, ready=ready,
               parameter_oids=parameter_oids, fields=description, tuple_count=tuples(result),
               rows_hex=[[None if cell is None else cell.hex() for cell in row] for row in rows])
        assert (status(result), diagnostics.get('C'), ready) == (expected, code, state), sql
        if expected == FATAL_ERROR:
            assert not description and not rows, sql
        return description, rows, parameter_oids
    finally:
        clear(result)


def query(conn, sql, expected=TUPLES_OK, **kwargs):
    return observe(conn, execute(conn, sql.encode()), 'PQexec', sql, expected=expected,
                   param_values=[], param_lengths=[], param_formats=[], result_format=0, **kwargs)


def ddl(conn, sql, state='I'):
    query(conn, sql, COMMAND_OK, state=state)


def check_description(result, description, oids=()):
    actual, _, parameters = result
    assert actual == description, (actual, description)
    assert parameters == list(oids), (parameters, oids)


def check(result, description, rows):
    check_description(result, description)
    assert result[1] == rows, (result[1], rows)


@contextmanager
def statement(conn, name, sql, description, oids=()):
    encoded = name.encode()
    observe(conn, prepare(conn, encoded, sql.encode(), len(oids), (u * len(oids))(*oids)),
            'PQprepare', sql, expected=COMMAND_OK, statement=name, input_oids=oids)
    try:
        described = observe(conn, describe(conn, encoded), 'PQdescribePrepared', sql,
                            expected=COMMAND_OK, statement=name)
        check_description(described, description, oids)
        assert not described[1]
        yield
    finally:
        if transaction(conn) in (2, 3):
            ddl(conn, 'ROLLBACK;')
        observe(conn, close_prepared(conn, encoded), 'PQclosePrepared', sql,
                expected=COMMAND_OK, statement=name)


def run_prepared(conn, name, sql, params=(), formats=(), result_format=0,
                 expected=TUPLES_OK, **kwargs):
    lengths = [0 if param is None else len(param) for param in params]
    result = prepared(conn, name.encode(), len(params), (s * len(params))(*params),
                      (i * len(lengths))(*lengths), (i * len(formats))(*formats),
                      result_format)
    return observe(conn, result, 'PQexecPrepared', sql, expected=expected, statement=name,
                   param_values=[None if param is None else param.hex() for param in params],
                   param_lengths=lengths, param_formats=formats, result_format=result_format,
                   **kwargs)


def setup(admin):
    for role in [OWNER, READER]:
        ddl(admin, f'CREATE ROLE {role} LOGIN;')
    ddl(admin, f'CREATE DATABASE {DATABASE};')


def authorize(admin):
    ddl(admin, 'ALTER SCHEMA public OWNER TO CURRENT_USER;' if side == 'reference'
        else 'ALTER SCHEMA public OWNER TO root;')
    for role in [OWNER, READER]:
        ddl(admin, f'GRANT CONNECT ON DATABASE {DATABASE} TO {role};')
    ddl(admin, f'GRANT USAGE,CREATE ON SCHEMA public TO {OWNER};')
    ddl(admin, f'GRANT USAGE ON SCHEMA public TO {READER};')


@contextmanager
def trace_sync(conn):
    # Start tracing after authentication. The trace contains only the error probe.
    libc = c.CDLL(None)
    fdopen = libc.fdopen
    fdopen.argtypes, fdopen.restype = (i, s), p
    fclose = libc.fclose
    fclose.argtypes, fclose.restype = (p,), i
    with tempfile.TemporaryFile() as log:
        duplicate = os.dup(log.fileno())
        stream = fdopen(duplicate, b'w')
        if not stream:
            os.close(duplicate)
            raise RuntimeError('fdopen for PQtrace failed')
        trace(conn, stream)
        try:
            yield
        finally:
            untrace(conn)
            assert fclose(stream) == 0
            log.seek(0)
            wire = log.read().decode()
            record(libpq_trace=wire)
            assert '\tSync\n' in wire and "ReadyForQuery\t E" in wire, wire


@contextmanager
def cleanup_table(conn):
    try:
        yield
    finally:
        if transaction(conn) in (2, 3):
            ddl(conn, 'ROLLBACK;')
        ddl(conn, 'DROP TABLE IF EXISTS public.cli_probe;')


def workflow(conn, reader, admin):
    for session in (conn, reader):
        ddl(session, 'SET search_path TO public,pg_catalog;')
    database_result = query(conn, L)
    check_description(database_result, L_FIELDS)
    [[database_oid, database_name]] = database_result[1]
    assert 0 < int(database_oid) <= 0xffffffff and database_name == b'cli_catalog'

    def live(relation_rows, attribute_rows):
        check(query(conn, L), L_FIELDS, [[database_oid, b'cli_catalog']])
        check(query(conn, R), R_FIELDS, relation_rows)
        check(query(conn, C), C_FIELDS, attribute_rows)

    def prepared_rows(relation_rows, attribute_rows):
        check(run_prepared(conn, 'relation', R), R_FIELDS, relation_rows)
        check(run_prepared(conn, 'columns', C), C_FIELDS, attribute_rows)

    live([], [])
    with (cleanup_table(conn),
          statement(conn, 'relation', R, R_FIELDS),
          statement(conn, 'columns', C, C_FIELDS),
          statement(conn, 'by_oid', P, P_FIELDS, (26,))):
        prepared_rows([], [])
        previous_oid = None
        for cycle in (1, 2):
            record(cycle=cycle, phase='create')
            ddl(conn, CREATE)
            relation = query(conn, R)
            [[oid, *_]] = relation[1]
            assert 0 < int(oid) <= 0xffffffff and oid != previous_oid
            relation_rows = [[oid, b'public', b'cli_probe', b'r']]
            attribute_rows = [[oid, b'1', b'id', b'23', b'-1', b't'],
                              [oid, b'2', b'label', b'1043', b'11', b'f']]
            live(relation_rows, attribute_rows)
            prepared_rows(relation_rows, attribute_rows)
            binary_oid = int(oid).to_bytes(4, 'big')
            for input_value, fmt in ((oid, 0), (binary_oid, 1), (None, 0), (None, 1)):
                expected_rows = [] if input_value is None else [[oid, b'cli_probe']]
                check(run_prepared(conn, 'by_oid', P, (input_value,), (fmt,)),
                      P_FIELDS, expected_rows)

            if previous_oid is not None:
                check(run_prepared(conn, 'by_oid', P, (previous_oid,), (0,)), P_FIELDS, [])
            if cycle == 1:
                for boundary in (0, 0xffffffff):
                    for parameter, fmt in ((str(boundary).encode(), 0),
                                           (boundary.to_bytes(4, 'big'), 1)):
                        check(run_prepared(conn, 'by_oid', P, (parameter,), (fmt,)), P_FIELDS, [])
                ddl(conn, "INSERT INTO public.cli_probe VALUES (50, NULL), (51, '');")
                read = 'SELECT id,label FROM public.cli_probe ORDER BY id;'
                check(query(reader, R), R_FIELDS, relation_rows)
                query(reader, read, FATAL_ERROR, code='42501')
                ddl(admin, f'GRANT SELECT ON public.cli_probe TO {READER};')
                actual, rows, _ = query(reader, read)
                assert [col[:4] for col in actual] == [
                    ('id', 23, 4, -1), ('label', 1043, -1, 11)]
                assert rows == [[b'50', None], [b'51', b'']], rows
                ddl(admin, f'REVOKE SELECT ON public.cli_probe FROM {READER};')
                query(reader, read, FATAL_ERROR, code='42501')
                check(query(reader, C), C_FIELDS, attribute_rows)

            ddl(conn, DROP)
            live([], [])
            prepared_rows([], [])
            check(run_prepared(conn, 'by_oid', P, (oid,), (0,)), P_FIELDS, [])
            previous_oid = oid

        query(conn, MISSING, FATAL_ERROR, code='42P01')
        assert query(conn, 'SELECT 1;')[1] == [[b'1']]
        ddl(conn, 'BEGIN;', 'T')
        assert run_prepared(conn, 'by_oid', P, (previous_oid,), (0,), state='T')[1] == []
        with trace_sync(conn):
            run_prepared(conn, 'by_oid', P, (b'not_oid',), (0,),
                         expected=FATAL_ERROR, state='E', code='22P02')
        query(conn, 'SELECT 1;', FATAL_ERROR, state='E', code='25P02')
        ddl(conn, 'ROLLBACK;')
        assert query(conn, 'SELECT 1;')[1] == [[b'1']]
        prepared_rows([], [])


def interrupted(signum, _frame):
    raise SystemExit(128 + signum)


if __name__ == '__main__':
    side, phase, host, port, bootstrap_db, administrator = sys.argv[1:]
    signal.signal(signal.SIGTERM, interrupted)
    signal.signal(signal.SIGINT, interrupted)
    actual_libpq = lib_version()
    assert 180000 <= actual_libpq < 190000, actual_libpq
    record(side=side, libpq=actual_libpq, library=os.path.realpath(library))
    with connection(host, port, bootstrap_db, administrator) as bootstrap:
        if phase == 'setup':
            setup(bootstrap)
        else:
            try:
                if side == 'reference':
                    setup(bootstrap)
                with connection(host, port, DATABASE, administrator) as admin:
                    if side == 'reference':
                        record(reference_server_version=server_version(admin))
                        assert server_version(admin) == int(os.environ['CAT14_50_REFERENCE_VERSION'])
                        assert query(admin, 'SELECT version();')[1][0][0].startswith(b'PostgreSQL 18.')
                    authorize(admin)
                    with (connection(host, port, DATABASE, OWNER) as owner,
                          connection(host, port, DATABASE, READER) as reader):
                        workflow(owner, reader, admin)
            finally:
                ddl(bootstrap, f'DROP DATABASE IF EXISTS {DATABASE};')
                # The AsterSQL fixture removes its roles via the existing native cleanup.
                if side == 'reference':
                    for role in [READER, OWNER]:
                        ddl(bootstrap, f'DROP ROLE IF EXISTS {role};')
    record(side=side, phase=phase, passed=True)
