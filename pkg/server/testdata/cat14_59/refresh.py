# Copyright 2026 AsterSQL.
"""Strict replay of the frozen DG-DB/SCHEMA and auxiliary request contract."""
import argparse
from contextlib import ExitStack
from decimal import Decimal
import hashlib
import json
import os
from pathlib import Path
import runpy
import signal
import struct

HERE = Path(__file__).resolve().parent
FROZEN = HERE.parent / 'cat14_58/requests.json'
DIGEST = 'db8a53aae38ea612daa9921ce0d1219860642a2ff06cded3d77162c8f27d833a'
NUMBERS = (4, 5, 6, 7, 8, 9, 13, 14, 15, 16, 21, 22, 23, 32)
DB, READER, GROUP = 'cat14_59_refresh', 'cat14_59_refresh_reader', 'cat14_59_refresh_group'


class Replay:
    def __init__(self, lib, aster):
        self.l, self.aster = lib, aster
        assert hashlib.sha256(FROZEN.read_bytes()).hexdigest() == DIGEST
        frozen = json.loads(FROZEN.read_text())
        assert frozen['client'] == 'DataGrip 2025.1.3 DB-251.26094.87'
        assert frozen['driver'] == 'pgJDBC 42.7.13 (JDBC4.2)'
        self.requests = {r['number']: r for r in frozen['requests']}
        lib['record'](frozen_sha256=DIGEST, client=frozen['client'], driver=frozen['driver'],
                      driver_sha256=frozen['driver_sha256'], wire_sha256=frozen['wire_sha256'])
        self.params = lib['api']('PQexecParams', lib['p'], lib['p'], lib['s'], lib['i'],
            *[lib['c'].POINTER(lib[t]) for t in ('u', 's', 'i', 'i')], lib['i'])
        self.q, self.ddl = lib['query'], lib['ddl']

    def description(self, number, fmt=0):
        fields = [(n, oid, size, mod, table, attr, fmt)
                  for n, table, attr, oid, size, mod, _ in self.requests[number]['response']['fields']]
        # These view relations have no registered source identity in AsterSQL.
        # Keep the precise batch-6 deviation, rather than accepting arbitrary metadata.
        if self.aster and number in (13, 14, 23):
            fields = [(*f[:4], 0, 0, f[-1]) if f[4] in (12000, 1261, 12014) else f for f in fields]
        return fields

    def result(self, conn, number, mode):
        r = self.requests[number]
        assert not any(r[k] for k in ('parse_types', 'param_formats', 'params_hex', 'result_formats'))
        sql = r['sql']
        binary = mode == 'binary'
        code = '0A000' if self.aster and number == 15 else ('42883' if binary and number in (16, 32) else None)
        if mode == 'Q':
            result = self.q(conn, sql, expected=self.l['FATAL_ERROR'] if code else self.l['TUPLES_OK'], code=code)
        else:
            result = self.l['observe'](conn,
                self.params(conn, sql.encode(), 0, None, None, None, None, int(binary)),
                'PQexecParams', sql, expected=self.l['FATAL_ERROR'] if code else self.l['TUPLES_OK'],
                code=code, frozen_number=number, result_format=int(binary))
        self.l['record'](frozen_number=number, mode=mode, expected_sqlstate=code)
        if code:
            assert self.q(conn, 'SELECT 1')[1] == [[b'1']]
            return None
        self.l['check_description'](result, self.description(number, int(binary)))
        return result

    def binary_rows(self, fields, rows):
        def cell(field, value):
            if value is None:
                return None
            oid, size = field[1:3]
            if oid == 16:
                assert value in (b't', b'f')
                return bytes([value == b't'])
            if oid in (20, 21, 23, 26, 28):
                return int(value).to_bytes(size, 'big', signed=oid in (20, 21, 23))
            assert oid in (18, 19, 25) or value is None, (field, value)
            return value
        return [[cell(f, v) for f, v in zip(fields, row, strict=True)] for row in rows]

    def sequence(self, reader, names):
        baseline = {}
        # Each pass retains the original relative request order, including repeated schema refreshes.
        for mode in ('Q', 'text', 'binary'):
            seen = []
            for number in NUMBERS:
                seen.append(number)
                result = self.result(reader, number, mode)
                if result is None:
                    continue
                fields, rows, _ = result
                if mode == 'Q':
                    baseline[number] = result
                elif number not in (5, 7, 13):
                    expected = baseline[number][1]
                    if mode == 'binary':
                        expected = self.binary_rows(baseline[number][0], expected)
                    assert rows == expected, (number, mode, rows, expected)
                if number == 4:
                    assert rows == [[DB.encode(), b'public', READER.encode()]]
                elif number == 5:
                    assert len(rows) == 1 and rows[0][0] is not None
                    if mode != 'binary':
                        assert Decimal(rows[0][0].decode()) > 0
                        assert abs(Decimal(rows[0][0].decode()) - Decimal(baseline[5][1][0][0].decode())) <= 1
                    else:
                        count, weight, sign, scale = struct.unpack('!hhhh', rows[0][0][:8])
                        digits = struct.unpack(f'!{count}h', rows[0][0][8:])
                        actual = sum(Decimal(d) * Decimal(10000) ** (weight-i) for i, d in enumerate(digits))
                        assert sign == 0 and scale >= 0
                        assert actual == Decimal(baseline[5][1][0][0].decode())
                elif number == 7:
                    value = int.from_bytes(rows[0][0], 'big') if mode == 'binary' else int(rows[0][0])
                    assert 3 <= value <= 0xffffffff
                elif number == 8:
                    assert rows[0][1] == DB.encode()
                    assert {r[1].decode() for r in rows} == set(names)
                    assert all(r[2] is None and r[-1] == b'root' for r in rows if r[1] == DB.encode())
                elif number in (9, 21, 22):
                    assert rows[0][2] == b'public'
                    assert all(r[1] is not None and r[4] is not None for r in rows)
                    if mode != 'binary':
                        assert all(0 < int(r[0]) <= 0xffffffff and 0 < int(r[1]) <= 0xffffffff for r in rows)
                elif number == 13:
                    selected = [r for r in rows if r[1] == READER.encode()]
                    assert len(selected) == 1
                    expected = [selected[0][0], READER.encode(), b'f', b't', b'f', b'f', b't', b'f', b'-1', None, b'f', None, None]
                    if mode == 'binary':
                        expected[0] = str(int.from_bytes(expected[0], 'big')).encode()
                        expected = self.binary_rows(self.description(13), [expected])[0]
                    assert selected[0] == expected
                elif number == 14:
                    role_rows = baseline[13][1]
                    ids = {r[1]: int(r[0]) for r in role_rows}
                    edge = [str(ids[READER.encode()]).encode(), str(ids[GROUP.encode()]).encode(), b'f']
                    if mode == 'binary':
                        edge = self.binary_rows(self.description(14), [edge])[0]
                    assert edge in rows
                elif number == 23:
                    assert rows == [[b'\x00' if mode == 'binary' else b'f']]
            assert tuple(seen) == NUMBERS
        return baseline

    def refresh(self, reader, writer):
        schema, database = (self.requests[n]['sql'] for n in (9, 8))
        with (self.l['statement'](reader, 'schema_refresh', schema, self.description(9)),
              self.l['statement'](reader, 'db_refresh', database, self.description(8))):
            def rows():
                text = self.l['run_prepared'](reader, 'schema_refresh', schema)
                binary = self.l['run_prepared'](reader, 'schema_refresh', schema, result_format=1)
                self.l['check'](binary, self.description(9, 1), self.binary_rows(text[0], text[1]))
                return {r[2]: r for r in text[1]}
            initial = rows()
            assert b'dg59_refresh' not in initial
            self.ddl(writer, 'BEGIN', 'T')
            xid = self.q(writer, self.requests[7]['sql'], state='T')[1][0][0]
            self.ddl(writer, 'CREATE SCHEMA dg59_refresh', 'T')
            assert rows() == initial
            self.ddl(writer, 'COMMIT')
            created = rows()[b'dg59_refresh']
            assert created[1] == xid and created[3] is None and created[4] == b'root'
            privilege = "SELECT has_schema_privilege('dg59_refresh','USAGE')"
            assert self.q(reader, privilege)[1] == [[b'f']]
            previous = created
            for command, allowed in ((f'GRANT USAGE ON SCHEMA dg59_refresh TO {READER}', b't'),
                                     (f'REVOKE USAGE ON SCHEMA dg59_refresh FROM {READER}', b'f')):
                self.ddl(writer, 'BEGIN', 'T')
                xid = self.q(writer, self.requests[7]['sql'], state='T')[1][0][0]
                self.ddl(writer, command, 'T')
                assert rows()[b'dg59_refresh'] == previous
                self.ddl(writer, 'COMMIT')
                changed = rows()[b'dg59_refresh']
                assert changed[0] == created[0] and changed[1] == xid and int(xid) > int(previous[1])
                assert self.q(reader, privilege)[1] == [[allowed]]
                previous = changed
            self.ddl(writer, "COMMENT ON SCHEMA dg59_refresh IS 'schema é'")
            commented = rows()[b'dg59_refresh']
            assert commented[:3] == previous[:3] and commented[3] == 'schema é'.encode()
            self.ddl(writer, 'DROP SCHEMA dg59_refresh')
            assert rows() == initial
            before = self.l['run_prepared'](reader, 'db_refresh', database)[1]
            self.ddl(writer, 'CREATE DATABASE cat14_59_added')
            assert len(self.l['run_prepared'](reader, 'db_refresh', database)[1]) == len(before) + 1
            self.ddl(writer, 'DROP DATABASE cat14_59_added')
            assert self.l['run_prepared'](reader, 'db_refresh', database)[1] == before
            self.ddl(writer, f"COMMENT ON DATABASE {DB} IS 'database é'")
            assert self.l['run_prepared'](reader, 'db_refresh', database)[1][0][2] == 'database é'.encode()
            self.q(reader, f"COMMENT ON DATABASE {DB} IS 'denied'", expected=self.l['FATAL_ERROR'], code='42501')
            self.ddl(writer, f'COMMENT ON DATABASE {DB} IS NULL')
            assert self.l['run_prepared'](reader, 'db_refresh', database)[1] == before
            self.ddl(reader, 'BEGIN', 'T')
            self.q(reader, database, state='T')
            self.ddl(reader, 'ROLLBACK')

    def boundaries(self, reader):
        sql = 'SELECT n.oid, n.nspname FROM pg_catalog.pg_namespace n WHERE n.oid=$1::oid ORDER BY n.oid'
        description = [('oid', 26, 4, -1, 2615, 1, 0), ('nspname', 19, 64, -1, 2615, 2, 0)]
        oid = self.q(reader, "SELECT oid FROM pg_namespace WHERE nspname='public'")[1][0][0]
        with self.l['statement'](reader, 'oid_boundary', sql, description, (26,)):
            for value, expected in ((None, []), (b'4294967295', []), (oid, [[oid, b'public']])):
                for fmt in (0, 1):
                    param = value if value is None or fmt == 0 else int(value).to_bytes(4, 'big')
                    for result_fmt in (0, 1):
                        actual = self.l['run_prepared'](reader, 'oid_boundary', sql, (param,), (fmt,), result_format=result_fmt)
                        self.l['check'](actual, [(*f[:-1], result_fmt) for f in description],
                            self.binary_rows(description, expected) if result_fmt else expected)
            self.ddl(reader, 'BEGIN', 'T')
            with self.l['trace_sync'](reader):
                self.l['run_prepared'](reader, 'oid_boundary', sql, (b'4294967296',), (0,),
                    expected=self.l['FATAL_ERROR'], code='22003', state='E')
            self.q(reader, 'SELECT 1', expected=self.l['FATAL_ERROR'], code='25P02', state='E')
            self.ddl(reader, 'ROLLBACK')
            assert self.q(reader, 'SELECT 1')[1] == [[b'1']]

    def auxiliary_inventory(self, reader):
        # Register every remaining helper independently. These observations do
        # not turn unsupported object definitions into passing task-59 behavior.
        # Table/column/index/constraint and view/sequence/ownership belong to 60/61.
        deferred = {35, 37, 48, 49, 50, 51, 58, 61}
        namespace = int(self.q(reader, "SELECT oid FROM pg_namespace WHERE nspname='public'")[1][0][0])
        inventory = {}
        for number, request in self.requests.items():
            if number in NUMBERS or number in deferred:
                continue
            values = [bytes.fromhex(v) if v is not None else None for v in request['params_hex']]
            if number >= 35:
                # Only the captured namespace identity is rebound; SQL/types/formats stay frozen.
                assert all(int.from_bytes(v, 'big') == 2200 for v in values)
                values = [namespace.to_bytes(len(v), 'big') for v in values]
            count = len(values)
            types = (self.l['u'] * count)(*request['parse_types'])
            params = (self.l['s'] * count)(*values)
            lengths = (self.l['i'] * count)(*[len(v) if v is not None else 0 for v in values])
            formats = (self.l['i'] * count)(*request['param_formats'])
            sql = request['sql']
            result = self.params(reader, sql.encode(), count, types, params, lengths, formats, 0)
            status = self.l['status'](result)
            assert status in (self.l['TUPLES_OK'], self.l['COMMAND_OK'], self.l['FATAL_ERROR'])
            code = self.l['error_field'](result, ord('C'))
            code = code.decode() if code else None
            observed = self.l['observe'](reader, result, 'auxiliary inventory', sql,
                expected=status, code=code, frozen_number=number,
                input_oids=request['parse_types'], param_formats=request['param_formats'],
                param_values=[v.hex() if v is not None else None for v in values])
            if number == 10:
                # DataGrip discovers the xid codec immediately after DG-SCHEMA.
                assert code is None and observed[1] == [[b'f', b'b', b'xid', b'28']], observed
                self.l['check_description'](observed, self.description(10))
                facts_sql = ('SELECT oid,typname,typinput::oid,typcategory,typtype,typelem,typarray,typlen,typbyval '
                             'FROM pg_type WHERE oid IN (28,1011) ORDER BY oid')
                facts = self.q(reader, facts_sql)
                assert facts[1] == [[b'28', b'xid', b'50', b'U', b'b', b'0', b'1011', b'4', b't'],
                                    [b'1011', b'_xid', b'750', b'A', b'b', b'28', b'0', b'-1', b'f']]
                assert [f[1] for f in facts[0]] == [26, 19, 26, 18, 18, 26, 26, 21, 16]
                assert self.q(reader, 'SELECT pg_get_userbyid(typowner) FROM pg_type WHERE oid IN (28,1011) ORDER BY oid')[1] == [[b'root'], [b'root']]
                with self.l['statement'](reader, 'xid_type_facts', facts_sql, facts[0]):
                    binary = self.l['run_prepared'](reader, 'xid_type_facts', facts_sql, result_format=1)
                    self.l['check'](binary, [(*f[:-1], 1) for f in facts[0]], self.binary_rows(facts[0], facts[1]))
            inventory[number] = {'sqlstate': code, 'rows': len(observed[1])}
            if code:
                assert self.q(reader, 'SELECT 1')[1] == [[b'1']]
        self.l['record'](auxiliary_inventory=inventory, deferred_object_requests=sorted(deferred),
                         scope='observations only; no full-introspection compatibility claim')

    def run(self, endpoint, boot):
        with ExitStack() as stack:
            admin = stack.enter_context(self.l['connection'](*endpoint, boot, 'root'))
            if self.aster:
                self.ddl(admin, "ALTER ROLE root SET astersql.bootstrap_policy TO 'administrator'")
                self.ddl(admin, 'ALTER LANGUAGE internal OWNER TO root')
            for sql in (f'CREATE ROLE {READER} LOGIN', f'CREATE ROLE {GROUP}', f'GRANT {GROUP} TO {READER}',
                        f'CREATE DATABASE {DB}', f'GRANT CONNECT ON DATABASE {DB} TO {READER}'):
                self.ddl(admin, sql)
            names = [r[0].decode() for r in self.q(admin, 'SELECT datname FROM pg_database')[1]]
            if self.aster:
                for name in names:
                    quoted = '"' + name.replace('"', '""') + '"'
                    for sql in (f'ALTER DATABASE {quoted} OWNER TO root', f'ALTER DATABASE {quoted} IS_TEMPLATE false',
                                f'ALTER DATABASE {quoted} ALLOW_CONNECTIONS true', f'GRANT CONNECT ON DATABASE {quoted} TO PUBLIC',
                                f"ALTER DATABASE {quoted} SET astersql.legacy_acl_policy TO 'preserve_connect'"):
                        self.ddl(admin, sql)
            writer = stack.enter_context(self.l['connection'](*endpoint, DB, 'root'))
            reader = stack.enter_context(self.l['connection'](*endpoint, DB, READER))
            self.ddl(writer, 'ALTER SCHEMA public OWNER TO root')
            self.ddl(writer, f'GRANT USAGE ON SCHEMA public TO {READER}')
            self.sequence(reader, names)
            self.auxiliary_inventory(reader)
            self.refresh(reader, writer)
            self.boundaries(reader)
            self.l['record'](scenario='frozen DataGrip requests', passed=True, requests=42, boundaries=12)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--pg-bin', type=Path)
    parser.add_argument('--host')
    parser.add_argument('--port')
    args = parser.parse_args()
    assert bool(args.pg_bin) != bool(args.host and args.port)
    contract = runpy.run_path(str(HERE / 'xid_contract.py'))
    if args.pg_bin and 'PG_LIBPQ_LIBRARY' not in os.environ:
        libdir = contract['command'](args.pg_bin / 'pg_config', '--libdir')
        os.environ['PG_LIBPQ_LIBRARY'] = str(Path(libdir) / ('libpq.dylib' if os.uname().sysname == 'Darwin' else 'libpq.so'))
    lib = runpy.run_path(str(HERE.parent / 'cat14_50/libpq.py'))
    for sig in (signal.SIGINT, signal.SIGTERM):
        signal.signal(sig, lib['interrupted'])
    assert 180000 <= lib['lib_version']() < 190000
    lib['record'](libpq=lib['lib_version'](), library_sha256=hashlib.sha256(Path(lib['library']).read_bytes()).hexdigest(), side='postgresql' if args.pg_bin else 'astersql')
    probe = Replay(lib, aster=not args.pg_bin)
    if args.pg_bin:
        with contract['reference_cluster'](args.pg_bin, lib['record']) as (endpoint, version):
            with lib['connection'](*endpoint, 'postgres', 'root') as admin:
                assert lib['server_version'](admin) == version
                probe.q(admin, 'SELECT version()')
            probe.run(endpoint, 'postgres')
    else:
        probe.run((args.host, args.port), 'cat14_59_refresh_boot')


if __name__ == '__main__':
    main()
