#!/usr/bin/env bash
# Copyright 2026 AsterSQL.
set -euo pipefail
cd "$(dirname "$0")/../../../.."
exec python3 - <<'PY'
import json
import os
from pathlib import Path
import random
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import time
import urllib.request

root = Path.cwd()
locks = root / 'target/rust-slot-locks'
locks.mkdir(parents=True, exist_ok=True)
lock = None
while lock is None:
    for slot in range(1, 11):
        candidate = locks / f'slot-{slot}.lock'
        try:
            candidate.mkdir()
        except FileExistsError:
            continue
        lock = candidate
        break
    if lock is None:
        time.sleep(1)
(lock / 'owner.json').write_text(json.dumps(dict(plan='PG事务身份与DataGrip刷新', task=7,
    session=os.environ.get('CODEX_THREAD_ID', 'cat14_59_realtikv'), pid=os.getpid())))
env = os.environ.copy()
env['CARGO_TARGET_DIR'] = str(root / f'target/rust-slot-{slot}')
evidence = Path(tempfile.mkdtemp(prefix='cat14_59_realtikv_'))
tag = f'pg59-{os.getpid()}-{time.time_ns()}'
playground = cargo = None
ports = []

def interrupted(sig, frame):
    raise KeyboardInterrupt(f'signal {sig}')

for sig in (signal.SIGINT, signal.SIGTERM):
    signal.signal(sig, interrupted)

def terminate(proc, sig):
    if proc is not None:
        try:
            os.killpg(proc.pid, sig)
        except ProcessLookupError:
            pass
        try:
            proc.wait(timeout=30)
        except subprocess.TimeoutExpired:
            os.killpg(proc.pid, signal.SIGKILL)
            proc.wait()

try:
    print(json.dumps(dict(slot=slot, CARGO_TARGET_DIR=env['CARGO_TARGET_DIR'], evidence=str(evidence))), flush=True)
    if 'PG_LIBPQ_LIBRARY' not in env:
        candidates = [env.get('PG_CONFIG'), '/opt/homebrew/opt/postgresql@18/bin/pg_config',
                      '/usr/local/opt/postgresql@18/bin/pg_config', shutil.which('pg_config')]
        for config in filter(None, candidates):
            if not Path(config).is_file():
                continue
            version = subprocess.check_output([config, '--version'], text=True)
            if version.startswith('PostgreSQL 18.'):
                libdir = subprocess.check_output([config, '--libdir'], text=True).strip()
                env['PG_LIBPQ_LIBRARY'] = str(Path(libdir)/('libpq.dylib' if sys.platform == 'darwin' else 'libpq.so'))
                break
        else:
            raise RuntimeError('PG_LIBPQ_LIBRARY or PG_CONFIG must select libpq 18')
    subprocess.run(['cargo', 'fmt', '--all'], env=env, check=True)
    # Reserve a candidate set long enough to detect collisions before launch.
    for _ in range(100):
        offset = random.randrange(10000, 30000)
        ports = [2379+offset, 2380+offset, 20160+offset, 20180+offset,
                 9090+offset, 12020+offset, 3000+offset]
        reservations = []
        try:
            for port in ports:
                sock = socket.socket()
                reservations.append(sock)
                sock.bind(('127.0.0.1', port))
            break
        except OSError:
            pass
        finally:
            for sock in reservations:
                sock.close()
    else:
        raise RuntimeError('no free playground port set')
    pd = f'127.0.0.1:{2379+offset}'
    command = [env.get('TIUP_BIN', str(Path.home()/'.tiup/bin/tiup')), 'playground', 'v8.5.8',
               '--mode', 'tikv-slim', '--tag', tag, '--port-offset', str(offset)]
    print(json.dumps(dict(playground=command, pd=pd)), flush=True)
    with (evidence/'playground.log').open('w') as log:
        playground = subprocess.Popen(command, stdout=log, stderr=subprocess.STDOUT, start_new_session=True)
    deadline = time.monotonic()+180
    while True:
        try:
            with urllib.request.urlopen(f'http://{pd}/pd/api/v1/health', timeout=2) as reply:
                health = json.load(reply)
                assert all(member['health'] for member in health), health
            break
        except Exception:
            assert playground.poll() is None and time.monotonic()<deadline, (evidence/'playground.log').read_text()
            time.sleep(1)
    with urllib.request.urlopen(f'http://{pd}/pd/api/v1/version') as reply:
        print('PD_VERSION', reply.read().decode(), flush=True)
    # TiKV readiness is established by the real factory, not PD health alone.
    env.update(PG59_MODE='schedule', PG59_PD=pd, PG59_EVIDENCE=str(evidence))
    command = ['cargo', 'test', '-p', 'astersql-server', '--lib',
        'pg_client_integration_test::cat14_59_realtikv', '--', '--exact', '--nocapture', '--test-threads=1']
    cargo = subprocess.Popen(command, env=env, start_new_session=True)
    result = cargo.wait()
    print('CARGO_EXIT', result, flush=True)
    if result:
        raise SystemExit(result)
    with urllib.request.urlopen(f'http://{pd}/pd/api/v1/stores') as reply:
        stores = json.load(reply)['stores']
        print('TIKV_VERSIONS', json.dumps([store['store']['version'] for store in stores]), flush=True)
    subprocess.run(['cargo', 'fmt', '--all', '--', '--check'], env=env, check=True)
finally:
    for sig in (signal.SIGINT, signal.SIGTERM):
        signal.signal(sig, signal.SIG_IGN)
    # Cargo's process group contains the scheduler and both SQL workers.
    terminate(cargo, signal.SIGTERM)
    terminate(playground, signal.SIGINT)
    data = Path.home()/'.tiup/data'/tag
    if data.is_dir():
        shutil.rmtree(data)
    try:
        for port in ports:
            with socket.socket() as sock:
                assert sock.connect_ex(('127.0.0.1', port)) != 0, f'playground port {port} remains open'
    finally:
        (lock/'owner.json').unlink()
        lock.rmdir()
    print('CLEANUP_OK', tag, 'slot', slot, flush=True)
PY
