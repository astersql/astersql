# Copyright 2026 AsterSQL.
"""Explicit two-process real TiKV scheduler, never used by default unit runs."""
import base64
from contextlib import ExitStack, contextmanager
import json
import hashlib
import os
from pathlib import Path
import runpy
import socket
import subprocess
import time
from types import SimpleNamespace
import urllib.request

HERE = Path(__file__).resolve().parent
EVIDENCE = Path(os.environ['PG59_EVIDENCE'])
BINARY = os.environ['PG59_TEST_BINARY']
PD = os.environ['PG59_PD']
workers = {}
worker_ports = {}
logs = []


def record(**event):
    encoded = json.dumps(event)
    with (EVIDENCE/'events.jsonl').open('a') as output:
        output.write(encoded+'\n')
    print(encoded, flush=True)


def start(node, generation, pg_enabled=True):
    env = os.environ.copy()
    addresses = []
    reservations = []
    for _ in range(3):
        sock = socket.socket()
        sock.bind(('127.0.0.1', 0))
        reservations.append(sock)
        addresses.append(sock.getsockname()[1])
    pg, mysql, status = addresses
    ready = EVIDENCE / f'{node}-{generation}.json'
    env.update(PG59_MODE='worker', PG59_NODE=node, PG59_ENABLE_PG='1' if pg_enabled else '0', PG59_PG_PORT=str(pg),
               PG59_MYSQL_PORT=str(mysql), PG59_STATUS_PORT=str(status), PG59_READY=str(ready))
    for sock in reservations:
        sock.close()
    log = (EVIDENCE/f'{node}-{generation}.log').open('w')
    logs.append(log)
    proc = subprocess.Popen([BINARY, 'pg_client_integration_test::cat14_59_realtikv',
        '--exact', '--nocapture', '--test-threads=1'], env=env, stdin=subprocess.PIPE,
        stdout=log, stderr=subprocess.STDOUT, text=True)
    workers[node] = proc
    worker_ports[node] = (pg, mysql)
    deadline = time.monotonic()+180
    while not ready.exists():
        assert proc.poll() is None and time.monotonic()<deadline, ready.with_suffix('.log').read_text()
        time.sleep(.1)
    info = json.loads(ready.read_text())
    assert info['pid'] == proc.pid and info['pd'] == PD, info
    record(worker=info, generation=generation)
    return ('127.0.0.1', str(pg))


def stop(node, hard=False):
    proc = workers.pop(node)
    if proc.poll() is None:
        if hard:
            proc.kill()
        else:
            proc.stdin.write('stop\n')
            proc.stdin.flush()
        try:
            proc.wait(timeout=30)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait()
            raise
    for port in worker_ports.pop(node):
        with socket.socket() as sock:
            assert sock.connect_ex(('127.0.0.1', port)) != 0, f'worker port {port} remains open'
    record(stopped_pid=proc.pid, hard=hard, exit=proc.returncode)
    if not hard:
        assert proc.returncode == 0, proc.returncode


def mysql(node, generation, isolated=False):
    proc = workers[node]
    path = EVIDENCE/f'{node}-{generation}.log'
    prior = path.read_text().count('PG59_ACK ')
    proc.stdin.write('mysql-isolated\n' if isolated else 'mysql\n')
    proc.stdin.flush()
    deadline = time.monotonic()+60
    while True:
        content = path.read_text()
        if content.count('PG59_ACK ') > prior:
            reply = json.loads(content.rsplit('PG59_ACK ', 1)[1].splitlines()[0])
            record(mysql=reply, node=node)
            return reply
        assert proc.poll() is None and time.monotonic()<deadline, content
        time.sleep(.05)


def etcd(method, payload):
    request = urllib.request.Request(f'http://{PD}/v3/kv/{method}',
        json.dumps(payload).encode(), {'Content-Type':'application/json'})
    with urllib.request.urlopen(request, timeout=5) as reply:
        return json.load(reply)


def b64(value):
    return base64.b64encode(value.encode()).decode()


def main():
    start('a', 0, pg_enabled=False)
    mysql('a', 0)  # warm the table before timing the identical request sequence
    baseline = mysql('a', 0)
    assert baseline['pg_counter'] == 2 and baseline['active'] == [], baseline
    stop('a')
    a = start('a', 1)
    b = start('b', 1)
    assert a != b and workers['a'].pid != workers['b'].pid
    fixture = runpy.run_path(str(HERE/'xid_contract.py'))
    lib = runpy.run_path(str(HERE.parent/'cat14_50/libpq.py'))
    lib['observe'].__globals__['record'] = record
    lib['record'] = record
    assert 180000 <= lib['lib_version']() < 190000
    record(libpq=lib['lib_version'](), library_sha256=hashlib.sha256(Path(lib['library']).read_bytes()).hexdigest(),
           python=os.sys.version, test_binary=BINARY)
    original_connection = lib['connection']
    error_message = lib['api']('PQerrorMessage', lib['s'], lib['p'])
    original_status = lib['connected']
    def diagnostic_status(conn):
        status = original_status(conn)
        if status:
            record(connection_error=error_message(conn).decode())
        return status
    original_connection.__wrapped__.__globals__['connected'] = diagnostic_status
    @contextmanager
    def eventual_connection(*endpoint):
        deadline = time.monotonic()+60
        with ExitStack() as stack:
            while True:
                try:
                    conn = stack.enter_context(original_connection(*endpoint))
                    break
                except AssertionError:
                    if time.monotonic() >= deadline:
                        raise
                    time.sleep(1)
            yield conn
    lib['connection'] = eventual_connection
    probe = fixture['Probe'](lib, True)
    args = SimpleNamespace(writer=a, other_writer=b, reader=a, boot_db='cat14_59_boot',
        database='cat14_59_xid', reader_role='cat14_59_reader')
    os.environ['CAT14_59_STRICT'] = '1'
    probe.run(args)
    # Read B's older transaction from the true non-owner on A.
    with ExitStack() as stack:
        reader = stack.enter_context(lib['connection'](*a, args.database, args.reader_role))
        writer = stack.enter_context(lib['connection'](*b, args.database, 'root'))
        probe.ddl(writer, 'BEGIN', 'T')
        old = probe.current(writer)
        started = time.monotonic()
        for _ in range(10):
            assert probe.query(reader, 'SELECT 1')[1] == [[b'1']]
        baseline_us = int((time.monotonic()-started)*1e6)
        started = time.monotonic()
        for _ in range(10):
            assert probe.locks(reader) == old
        record(remote_reads=10, elapsed_us=int((time.monotonic()-started)*1e6),
               select_one_baseline_us=baseline_us, xid=old)
        probe.ddl(writer, 'ROLLBACK')
        assert probe.locks(reader) is None
        started = time.monotonic()
        allocated = []
        for _ in range(10):
            probe.ddl(writer, 'BEGIN', 'T')
            allocated.append(probe.current(writer))
            probe.ddl(writer, 'ROLLBACK')
        assert len(set(allocated)) == 10 and allocated == sorted(allocated)
        record(pg_allocations=10, sql_requests=30,
               elapsed_us=int((time.monotonic()-started)*1e6), allocated=allocated)
    after = mysql('a', 1)
    record(mysql_baseline_us=baseline['elapsed_us'], mysql_pg_enabled_us=after['elapsed_us'])
    # A malformed real etcd registration must surface XX000, never zero rows.
    key = '/astersql/pg-active-xids//999999'
    etcd('put', dict(key=b64(key), value=b64('unknown')))
    try:
        with lib['connection'](*a, args.database, args.reader_role) as reader:
            probe.query(reader, fixture['LOCKS'], expected=lib['FATAL_ERROR'], code='XX000')
        mysql('a', 1, isolated=True)
    finally:
        etcd('deleterange', dict(key=b64(key)))
    # Kill a process with an uncommitted schema, observe conservative retention
    # until the existing node lease expires, then restart against the same TiKV.
    with lib['connection'](*a, args.database, args.reader_role) as reader:
        with lib['connection'](*b, args.database, 'root') as writer:
            probe.ddl(writer, 'BEGIN', 'T')
            killed = probe.current(writer)
            probe.ddl(writer, 'CREATE SCHEMA killed_schema', 'T')
            assert probe.locks(reader) == killed
            stop('b', hard=True)
        started = time.monotonic()
        deadline = started+90
        while probe.locks(reader) is not None:
            assert time.monotonic()<deadline, 'dead worker XID lease did not expire'
            time.sleep(.5)
        record(killed_xid=killed, lease_cleanup_seconds=time.monotonic()-started)
        assert probe.query(reader, "SELECT oid FROM pg_namespace WHERE nspname='killed_schema'")[1] == []
        b = start('b', 2)
        with lib['connection'](*b, args.database, 'root') as writer:
            probe.ddl(writer, 'BEGIN', 'T')
            restarted = probe.current(writer)
            assert restarted > killed, (restarted, killed)
            assert probe.locks(reader) == restarted
            probe.ddl(writer, 'ROLLBACK')
        assert probe.locks(reader) is None
        record(killed=killed, restarted=restarted, uncommitted_schema_absent=True)
    mysql('b', 2)
    record(scenario='real TiKV two process transaction contract', passed=True)


try:
    main()
finally:
    cleanup_errors = []
    for node in list(workers):
        try:
            stop(node)
        except Exception as error:
            cleanup_errors.append(str(error))
    for log in logs:
        log.close()
    assert not cleanup_errors, cleanup_errors
