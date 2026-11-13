# Copyright 2026 AsterSQL.
"""Five frozen requests: --pg-bin <bin>, or --host <host> --port <port>.

Only namespace bindings are substituted. Dynamic identities and xmin are checked
against independent local catalog rows; all remaining cells use frozen values.
CAT60_OUTPUT optionally saves the complete JSONL protocol receipt.
"""
import argparse
from contextlib import ExitStack, contextmanager, redirect_stdout
import hashlib
import json
import os
from pathlib import Path
import runpy
import signal
import socket
import struct
import tempfile

HERE = Path(__file__).resolve().parent
FROZEN = HERE.parent / 'cat14_58/requests.json'
assert hashlib.sha256(FROZEN.read_bytes()).hexdigest() == 'db8a53aae38ea612daa9921ce0d1219860642a2ff06cded3d77162c8f27d833a'
CAPTURE = json.loads(FROZEN.read_text())
REQUESTS = {r['number']: r for r in CAPTURE['requests'] if r['number'] in (37, 48, 49, 50, 51)}
DATABASE, OWNER, READER = 'cat60_frozen', 'cat60_frozen_owner', 'cat60_frozen_reader'
CREATE = "CREATE TABLE public.dg_doc (id integer PRIMARY KEY, note varchar(30) DEFAULT 'ready', CONSTRAINT dg_doc_note_id UNIQUE(note,id))"


def binary(cell, field):
    if cell is None:
        return None
    oid, size = field[1:3]
    if oid in (20, 21, 23, 26, 28):
        return int(cell).to_bytes(size, 'big', signed=oid in (20, 21, 23))
    if oid == 16:
        return bytes([cell == b't'])
    if oid == 18:
        return cell or b'\0'
    if oid in (1005, 1007, 1009, 1015):
        element = {1005: 21, 1007: 23, 1009: 25, 1015: 1043}[oid]
        if cell == b'{}':
            return struct.pack('!iii', 0, 0, element)
        values = cell[1:-1].split(b',')
        encoded = [int(v).to_bytes(2 if element == 21 else 4, 'big', signed=True)
                   if element in (21, 23) else v for v in values]
        return struct.pack('!iiiii', 1, 0, element, len(values), 1) + b''.join(struct.pack('!i', len(v)) + v for v in encoded)
    return cell


def simple(sql, params):
    for index in range(len(params), 0, -1):
        value = params[index - 1]
        sql = sql.replace(f'${index}', 'NULL' if value is None else f'({value}::bigint)')
    return sql


@contextmanager
def trace_sync(lib, conn):
    # Negative binary int8 parameters contain non-UTF8 bytes in libpq traces.
    c = lib['c']
    libc = c.CDLL(None)
    fdopen, fclose = libc.fdopen, libc.fclose
    fdopen.argtypes, fdopen.restype = (lib['i'], lib['s']), lib['p']
    fclose.argtypes, fclose.restype = (lib['p'],), lib['i']
    with tempfile.TemporaryFile() as log:
        duplicate = os.dup(log.fileno())
        stream = fdopen(duplicate, b'w')
        if not stream:
            os.close(duplicate)
            raise RuntimeError('fdopen for PQtrace failed')
        lib['trace'](conn, stream)
        try:
            yield
        finally:
            lib['untrace'](conn)
            assert fclose(stream) == 0
            log.seek(0)
            wire = log.read().decode(errors='backslashreplace')
            lib['record'](libpq_trace=wire)
            assert '\tSync\n' in wire and 'ReadyForQuery\t E' in wire, wire


@contextmanager
def held_columns(lib, conn, sql, namespace, fields, rows):
    # Reuse the existing libpq-authenticated connection, as in the repository's
    # pg06_portal_continuity_libpq probe. Only portal frames bypass libpq.
    fd = lib['api']('PQsocket', lib['i'], lib['p'])
    with socket.socket(fileno=os.dup(fd(conn))) as wire:
        wire.settimeout(15)
        def send(tag, body=b''):
            wire.sendall(tag + struct.pack('!I', len(body) + 4) + body)
        def exact(size):
            out = b''
            while len(out) < size:
                part = wire.recv(size - len(out))
                assert part, 'unexpected portal EOF'
                out += part
            return out
        def receive():
            tag = exact(1)
            body = exact(struct.unpack('!I', exact(4))[0] - 4)
            lib['record'](operation='portal receive', tag=tag.decode(), body_hex=body.hex())
            assert tag != b'E', body
            return tag, body
        def sync():
            send(b'S')
            assert receive() == (b'Z', b'T')
        def data(row, fmt):
            values = [binary(cell, field) if fmt else cell for cell, field in zip(row, fields, strict=True)]
            return struct.pack('!h', len(values)) + b''.join(struct.pack('!i', -1) if v is None else struct.pack('!i', len(v)) + v for v in values)
        lib['record'](operation='held portal Parse/Bind/Describe/Execute', sql=sql, parameter_oids=[20], params_hex=[struct.pack('!q', namespace).hex()], parameter_formats=[1], result_formats=[0, 1])
        send(b'P', b'held_stmt\0' + sql.encode() + b'\0' + struct.pack('!hI', 1, 20))
        send(b'H')
        assert receive() == (b'1', b'')
        try:
            for fmt in (0, 1):
                name = f'held{fmt}'.encode() + b'\0'
                send(b'B', name + b'held_stmt\0' + struct.pack('!hhhiqh', 1, 1, 1, 8, namespace, 1) + struct.pack('!h', fmt))
                send(b'D', b'P' + name)
                send(b'E', name + struct.pack('!i', 1))
                send(b'H')
                assert receive() == (b'2', b'')
                description = struct.pack('!h', len(fields)) + b''.join(f[0].encode() + b'\0' + struct.pack('!IhIhih', f[4], f[5], f[1], f[2], f[3], fmt) for f in fields)
                assert receive() == (b'T', description)
                assert receive() == (b'D', data(rows[0], fmt))
                assert receive() == (b's', b'')
            sync()
            yield
            for fmt in (0, 1):
                send(b'E', f'held{fmt}'.encode() + b'\0' + struct.pack('!i', 0))
                send(b'H')
                for row in rows[1:]:
                    assert receive() == (b'D', data(row, fmt))
                tag, body = receive()
                assert tag == b'C' and body.startswith(b'SELECT '), (tag, body)
            sync()
        finally:
            # Close protocol objects before returning this socket to libpq.
            for kind, name in ((b'P', b'held0'), (b'P', b'held1'), (b'S', b'held_stmt')):
                send(b'C', kind + name + b'\0')
            send(b'H')
            for _ in range(3):
                assert receive() == (b'3', b'')
            sync()


def workflow(lib, endpoint, bootstrap):
    query, ddl, connect = (lib[k] for k in ('query', 'ddl', 'connection'))
    with connect(*endpoint, bootstrap, 'root') as admin:
        with ExitStack() as cleanup:
            for role in (OWNER, READER):
                ddl(admin, f'CREATE ROLE {role} LOGIN')
                cleanup.callback(ddl, admin, f'DROP ROLE {role}')
            ddl(admin, f'CREATE DATABASE {DATABASE}')
            cleanup.callback(ddl, admin, f'DROP DATABASE {DATABASE}')
            ddl(admin, f'ALTER DATABASE {DATABASE} OWNER TO {OWNER}')
            with connect(*endpoint, DATABASE, 'root') as setup:
                ddl(setup, 'ALTER SCHEMA public OWNER TO root')
                ddl(setup, f'GRANT USAGE,CREATE ON SCHEMA public TO {OWNER}')
                ddl(setup, f'GRANT USAGE ON SCHEMA public TO {READER}')
                ddl(setup, f'GRANT CONNECT ON DATABASE {DATABASE} TO {READER}')
            with (connect(*endpoint, DATABASE, OWNER) as owner,
                  connect(*endpoint, DATABASE, READER) as reader):
                try:
                    ddl(owner, CREATE)
                    ddl(owner, 'CREATE INDEX dg_doc_note ON public.dg_doc(note)')
                    query(reader, 'SELECT id FROM public.dg_doc', expected=lib['FATAL_ERROR'], code='42501')
                    ddl(owner, f'GRANT SELECT ON TABLE public.dg_doc TO {READER}')
                    assert query(reader, 'SELECT id FROM public.dg_doc')[1] == []
                    namespace = int(query(reader, "SELECT oid FROM pg_namespace WHERE nspname='public'")[1][0][0])
                    fields = {n: [(name, oid, size, mod, rel, attr, fmt) for name, rel, attr, oid, size, mod, fmt in r['response']['fields']] for n, r in REQUESTS.items()}

                    def expected(renamed=False):
                        classes = {name: (oid, xid) for oid, name, xid in query(reader, "SELECT oid,relname,xmin FROM pg_class WHERE relnamespace=" + str(namespace))[1]}
                        table = classes[b'dg_doc'][0]
                        attrs = {num: xid for num, xid in query(reader, f'SELECT attnum,xmin FROM pg_attribute WHERE attrelid={int(table)} AND attnum>0')[1]}
                        constraints = {name: (oid, xid) for oid, name, xid in query(reader, f'SELECT oid,conname,xmin FROM pg_constraint WHERE conrelid={int(table)}')[1]}
                        result = {}
                        for n, r in REQUESTS.items():
                            rows = [[None if c is None else bytes.fromhex(c) for c in row] for row in r['response']['rows']]
                            if n == 37:
                                rows = [rows[0]]
                                rows[0][2:4] = classes[b'dg_doc']
                                rows[0][14] = OWNER.encode()
                            elif n == 48:
                                rows = rows[:2]
                                for row in rows:
                                    row[0], row[3] = table, attrs[row[1]]
                                    if renamed and row[1] == b'2':
                                        row[2] = b'label'
                            elif n == 49:
                                for row in rows:
                                    row[0] = table
                                    row[3:5] = classes[row[2]]
                            elif n == 50:
                                old_names = {b'16392': b'dg_doc_pkey', b'16394': b'dg_doc_note_id', b'16396': b'dg_doc_note'}
                                for row in rows:
                                    row[0] = classes[old_names[row[0]]][0]
                            else:
                                for row in rows:
                                    row[0] = table
                                    row[2:4] = constraints[row[4]]
                                    row[7] = classes[row[4]][0]
                            for row in rows:
                                version = row[3] if n in (37, 48, 51) else row[4] if n == 49 else None
                                if version is not None:
                                    assert 3 <= int(version) <= 0xffffffff
                            if n == 50:
                                rows.sort(key=lambda row: (int(row[0]), int(row[1])))
                            result[n] = rows
                        return table, result

                    def same(n, actual, wanted):
                        # Queries 49/51 have no ORDER BY. Preserve duplicates.
                        if n in (37, 48, 50):
                            assert actual == wanted, (n, actual, wanted)
                            return
                        key = lambda row: json.dumps([None if x is None else x.hex() for x in row])
                        assert sorted(actual, key=key) == sorted(wanted, key=key), (actual, wanted)

                    with ExitStack() as statements:
                        for n, r in REQUESTS.items():
                            statements.enter_context(lib['statement'](reader, f'frozen{n}', r['sql'], fields[n], r['parse_types']))

                        def execute(n, values=None, fmt=0, parameter_format=1, **kwargs):
                            r = REQUESTS[n]
                            values = [namespace] * len(r['parse_types']) if values is None else values
                            params = [None if v is None else struct.pack('!q', v) if parameter_format else str(v).encode() for v in values]
                            return lib['run_prepared'](reader, f'frozen{n}', r['sql'], params, [parameter_format] * len(params), fmt, **kwargs)

                        def replay(wanted):
                            for n, r in REQUESTS.items():
                                for fmt in (0, 1):
                                    encoded = [[binary(c, f) for c, f in zip(row, fields[n], strict=True)] for row in wanted[n]] if fmt else wanted[n]
                                    for pf in (0, 1):
                                        result = execute(n, fmt=fmt, parameter_format=pf)
                                        lib['check_description'](result, [(*f[:-1], fmt) for f in fields[n]])
                                        same(n, result[1], encoded)
                                result = query(reader, simple(r['sql'], [namespace] * len(r['parse_types'])))
                                lib['check_description'](result, fields[n])
                                same(n, result[1], wanted[n])

                        old_table, initial = expected()
                        replay(initial)
                        for n, r in REQUESTS.items():
                            count = len(r['parse_types'])
                            bindings = [[v] * count for v in (None, 0xffffffff)]
                            if count == 2:
                                bindings += [[namespace, None], [None, namespace], [namespace, 0xffffffff], [0xffffffff, namespace]]
                            for values in bindings:
                                for fmt in (0, 1):
                                    lib['check'](execute(n, values, fmt), [(*f[:-1], fmt) for f in fields[n]], [])
                                lib['check'](query(reader, simple(r['sql'], values)), fields[n], [])
                            for bad in (-1, 0x100000000):
                                # Independently exercise both CONSTRAINT parameters.
                                for index in range(count):
                                    values = [namespace] * count
                                    values[index] = bad
                                    for extended in (False, True):
                                        ddl(reader, 'BEGIN', 'T')
                                        if extended:
                                            with trace_sync(lib, reader):
                                                execute(n, values, expected=lib['FATAL_ERROR'], code='22003', state='E')
                                        else:
                                            query(reader, simple(r['sql'], values), expected=lib['FATAL_ERROR'], code='22003', state='E')
                                        query(reader, 'SELECT 1', expected=lib['FATAL_ERROR'], code='25P02', state='E')
                                        ddl(reader, 'ROLLBACK')
                                        assert query(reader, 'SELECT 1')[1] == [[b'1']]
                        # A materialized portal keeps all pre-rename cells and XIDs.
                        ddl(reader, 'BEGIN', 'T')
                        with held_columns(lib, reader, REQUESTS[48]['sql'], namespace, fields[48], initial[48]):
                            ddl(owner, 'ALTER TABLE public.dg_doc RENAME COLUMN note TO label')
                        ddl(reader, 'COMMIT')
                        table, renamed = expected(True)
                        assert table == old_table and renamed[48][1][3] != initial[48][1][3]
                        replay(renamed)
                        ddl(owner, f'REVOKE SELECT ON TABLE public.dg_doc FROM {READER}')
                        query(reader, 'SELECT id FROM public.dg_doc', expected=lib['FATAL_ERROR'], code='42501')
                        _, revoked = expected(True)
                        replay(revoked)
                        ddl(owner, 'DROP TABLE public.dg_doc')
                        replay({n: [] for n in REQUESTS})
                        ddl(owner, CREATE)
                        ddl(owner, 'CREATE INDEX dg_doc_note ON public.dg_doc(note)')
                        new_table, rebuilt = expected()
                        assert new_table != old_table
                        old_indexes = {row[3] for row in initial[49]}
                        assert old_indexes.isdisjoint({row[3] for row in rebuilt[49]})
                        replay(rebuilt)
                        query(reader, 'SELECT id FROM public.dg_doc', expected=lib['FATAL_ERROR'], code='42501')
                    lib['record'](scenario='five frozen requests, bindings, permissions, recovery, prepared refresh and portal snapshot', passed=True)
                finally:
                    if lib['transaction'](reader) in (2, 3):
                        ddl(reader, 'ROLLBACK')
                    ddl(owner, 'DROP TABLE IF EXISTS public.dg_doc')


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
    with ExitStack() as output:
        if os.environ.get('CAT60_OUTPUT'):
            stream = output.enter_context(open(os.environ['CAT60_OUTPUT'], 'w'))
            output.enter_context(redirect_stdout(stream))
        lib['record'](capture={k: v for k, v in CAPTURE.items() if k != 'requests'}, frozen_sha256=hashlib.sha256(FROZEN.read_bytes()).hexdigest(), libpq_version=lib['lib_version']())
        if args.pg_bin:
            with factory['reference_cluster'](pg_bin, lib['record']) as (endpoint, version):
                with lib['connection'](*endpoint, 'postgres', 'root') as admin:
                    assert lib['server_version'](admin) == version
                    for sql in ('SHOW server_version_num', 'SHOW server_encoding', 'SELECT datcollate,datctype FROM pg_database WHERE datname=current_database()'):
                        lib['query'](admin, sql)
                workflow(lib, endpoint, 'postgres')
        else:
            assert args.host and args.port
            workflow(lib, (args.host, args.port), 'test')
        lib['record'](exit_code=0)


if __name__ == '__main__':
    main()
