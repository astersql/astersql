#!/usr/bin/env bash
# Copyright 2026 AsterSQL.
set -euo pipefail
bin="$1"
version="$("$bin/postgres" --version)"
if [[ ! "$version" =~ [[:space:]]18\.(4|6)($|[[:space:]]) ]]; then
    echo "Expected PostgreSQL 18.4 or 18.6, got: $version" >&2
    exit 1
fi
work="$(mktemp -d)"
here="$(cd "$(dirname "$0")" && pwd)"
started=
cleanup() {
    if [[ -n "$started" ]]; then
        "$bin/pg_ctl" -D "$work/data" -m immediate -w stop
    fi
    python3 -c 'import shutil,sys; shutil.rmtree(sys.argv[1])' "$work"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
port="$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1])')"
"$bin/initdb" -D "$work/data" -U root -A trust --no-locale -E UTF8
"$bin/pg_ctl" -D "$work/data" -l "$work/server.log" -o "-k $work -p $port -c listen_addresses=127.0.0.1" -w start
started=1
"$bin/pg_config"
shasum -a 256 "$bin/postgres"
python3 "$here/workflow.py" 127.0.0.1 "$port" postgres setup
python3 "$here/workflow.py" 127.0.0.1 "$port" postgres "${CAT14_64_REFERENCE_PHASE:-workflow}"
"$bin/psql" -X -w -h 127.0.0.1 -p "$port" -U root -d postgres -v ON_ERROR_STOP=1 \
    -c 'DROP DATABASE cat14_64' -c 'DROP ROLE cat14_64_reader, cat14_64_owner'
